//! PKCE sign-in against a configured Platform origin.
//!
//! `start` posts `auth_init` and returns the browser URL. `complete` accepts one
//! `/oauth/callback`, posts `auth_exchange`, and stores the grant. No system browser is opened,
//! and a missing origin never invents an authorize URL. The official dialog only shows a failure
//! when the RPC rejects, so a protocol or network failure is [`RemoteError::Failed`] rather than
//! a resolved body.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::account::{
    ACCOUNT_DEVICE_KEY, ACCOUNT_GRANT_KEY, CredentialRecord, CredentialSource,
    DEEPSEEK_ACCOUNT_REFERENCE,
};
use super::account_platform::HeaderPairs;
use super::account_rpc::{
    AccountTransport, DEFAULT_HARNESS_ORIGIN, DEFAULT_INFERENCE_ORIGIN, ORIGIN, links_for,
};
use crate::api::remote::RemoteError;

const LEGACY_DEVICE_REF: &str = "deepseek-account-device";
const TOKEN_HEADER: &str = "x-dsh-auth-token";

/// Published after an explicit account sign-out removes the local grant.
pub struct SignedOut;

impl crate::Event for SignedOut {
    const NAME: &'static str = "deepseek-account/signed-out";
    type Args = ();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    Profile,
    Balance,
    Notifications,
    Content,
    Event,
}

/// One in-flight browser login. The verifier and OAuth state stay off the client snapshot.
#[derive(Clone, Debug)]
struct Attempt {
    id: String,
    phase: &'static str,
    authorize_url: Option<String>,
    expires_at: Option<u64>,
    error_code: Option<&'static str>,
    verifier: String,
    oauth_state: String,
    redirect_uri: String,
    authorize_id: String,
    login_source: &'static str,
    locale: &'static str,
    client_headers: super::account_platform::HeaderPairs,
}

impl Attempt {
    fn is_active(&self) -> bool {
        matches!(
            self.phase,
            "initializing" | "waiting-browser" | "exchanging" | "committing"
        )
    }
}

struct Grant {
    token: String,
    issuer: String,
}

/// Headers and revocation for one inference request that carries the account token.
pub struct AccountRequestCredential {
    /// Request headers. The token is `x-dsh-auth-token`.
    pub headers: Vec<(String, String)>,
    /// Set when the sign-in that issued this token is signed out or rejected.
    pub revoked: Arc<AtomicBool>,
    /// Wakes waiters after [`Self::revoked`] becomes true.
    revoked_wake: Arc<tokio::sync::Notify>,
    token: String,
    hub: Arc<Hub>,
}

impl AccountRequestCredential {
    /// Whether sign-out or rejection has withdrawn this token.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    /// Resolves when [`Self::revoked`] is set. Dropping the future does not clear the flag.
    pub async fn until_revoked(&self) {
        loop {
            if self.is_revoked() {
                return;
            }
            let notified = self.revoked_wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_revoked() {
                return;
            }
            notified.await;
        }
    }

    /// Removes the stored grant when it is still this token.
    pub async fn reject(&self) {
        self.hub.expire_token(&self.token);
    }
}

/// Host-only snapshot for an embedded Platform page. The token stays off the Remote.
#[derive(Clone, Debug)]
pub struct PlatformSession {
    /// Configured Platform origin.
    pub origin: String,
    /// Stored account token.
    pub token: String,
    /// Stable user id from the last ready profile for this token.
    pub user_id: Option<String>,
    /// Frontend deployment selector, when configured.
    pub embedded_page_dist: Option<String>,
    /// Deployment headers. The caller adds its own client identity.
    pub request_headers: HeaderPairs,
}

/// Device and account ids without a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceIdentity {
    /// Stored device id, when one has been created.
    pub device_id: Option<String>,
    /// Account id from the last ready profile.
    pub user_id: Option<String>,
    /// `{platform} {release}`, matching Node's `os.platform()` and `os.release()`.
    pub os_version: String,
}

/// The process's Platform origin and the latest sign-in attempt.
pub struct Hub {
    origin: Option<String>,
    harness_origin: String,
    inference_origin: String,
    rewrite_browser_origin: bool,
    attempt_timeout: Duration,
    request_timeout: Duration,
    balance_timeout: Duration,
    embedded_page_dist: String,
    logout_max_retries: u32,
    logout_retry_delay: Duration,
    attempt: Mutex<Option<Attempt>>,
    store: Arc<dyn CredentialSource>,
    request_headers: HeaderPairs,
    account_headers: HeaderPairs,
    client_platform: String,
    profile_cache: Mutex<Option<(String, Value)>>,
    initial_profile: Mutex<Option<(String, Value)>>,
    snapshot_gen: AtomicU64,
    snapshot_wake: Arc<tokio::sync::Notify>,
    /// Bumped when a ready profile's stable id appears or changes. Host watch reads it.
    identity_gen: AtomicU64,
    identity_wake: Arc<tokio::sync::Notify>,
    reports: Mutex<Vec<(u64, Arc<dyn Fn() -> bool + Send + Sync>)>>,
    next_report: AtomicU64,
    revoked: Mutex<Arc<AtomicBool>>,
    revoked_wake: Arc<tokio::sync::Notify>,
    removing: AtomicBool,
    /// Set by [`unpublish`] or when a newer hub replaces this one.
    closed: AtomicBool,
}

/// The HTTP answer for one `/oauth/callback` request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallbackHttp {
    /// Status sent to the browser.
    pub status: u16,
    /// Response headers. Values are header text, never the grant.
    pub headers: Vec<(&'static str, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

impl Hub {
    /// `origin` is a validated Platform origin. `None` keeps sign-in refused and still drops a local grant on sign-out.
    #[cfg(test)]
    #[must_use]
    pub fn new(origin: Option<String>, store: Arc<dyn CredentialSource>) -> Self {
        Self::with_transport(origin, store, AccountTransport::default())
    }

    /// `transport` carries deployment headers, the harness origin, and the attempt deadline.
    #[must_use]
    pub fn with_transport(
        origin: Option<String>,
        store: Arc<dyn CredentialSource>,
        transport: AccountTransport,
    ) -> Self {
        let hub = Self {
            origin,
            harness_origin: transport
                .harness_origin
                .unwrap_or_else(|| DEFAULT_HARNESS_ORIGIN.to_owned()),
            inference_origin: transport
                .inference_origin
                .unwrap_or_else(|| DEFAULT_INFERENCE_ORIGIN.to_owned()),
            rewrite_browser_origin: transport.rewrite_browser_origin,
            attempt_timeout: transport.attempt_timeout,
            request_timeout: transport.request_timeout,
            balance_timeout: transport.balance_timeout,
            embedded_page_dist: transport.embedded_page_dist,
            logout_max_retries: transport.logout_max_retries,
            logout_retry_delay: transport.logout_retry_delay,
            attempt: Mutex::new(None),
            store,
            request_headers: transport.headers,
            account_headers: transport.account_headers,
            client_platform: transport.client_platform,
            profile_cache: Mutex::new(None),
            initial_profile: Mutex::new(None),
            snapshot_gen: AtomicU64::new(0),
            snapshot_wake: Arc::new(tokio::sync::Notify::new()),
            identity_gen: AtomicU64::new(0),
            identity_wake: Arc::new(tokio::sync::Notify::new()),
            reports: Mutex::new(Vec::new()),
            next_report: AtomicU64::new(1),
            revoked: Mutex::new(Arc::new(AtomicBool::new(false))),
            revoked_wake: Arc::new(tokio::sync::Notify::new()),
            removing: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        };
        hub.scrub_issuer();
        hub
    }

    /// Monotonic counter bumped when an attempt phase changes.
    #[must_use]
    pub fn snapshot_generation(&self) -> u64 {
        self.snapshot_gen.load(Ordering::Relaxed)
    }

    /// Wakes `account.watch` after [`Self::snapshot_generation`] advances.
    #[must_use]
    pub fn snapshot_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.snapshot_wake))
    }

    /// Origin that may receive the account token on inference requests.
    #[must_use]
    pub fn inference_origin(&self) -> &str {
        &self.inference_origin
    }

    /// How many times a ready profile's stable id has appeared or changed.
    #[must_use]
    pub fn identity_generation(&self) -> u64 {
        self.identity_gen.load(Ordering::Relaxed)
    }

    /// Wakes a host watch that asked for profile-identity changes.
    #[must_use]
    pub fn identity_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.identity_wake)
    }

    /// Stored token when its issuer is this hub's Platform origin.
    #[must_use]
    pub fn current_grant_token(&self) -> Option<String> {
        let origin = self.origin.as_deref()?;
        let grant = read_grant(self.store.as_ref()).ok()??;
        if grant.issuer != origin || grant.token.starts_with("dsh_mock_") {
            return None;
        }
        Some(grant.token)
    }

    /// Drops a cached profile so the next read cannot answer for a replaced grant.
    pub fn invalidate_profile(&self) {
        self.clear_profile();
    }

    /// The account snapshot. A stored grant is presence, not the token.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the stored record is not a version-1 grant.
    pub fn state(&self, store: &dyn CredentialSource) -> Result<Value, RemoteError> {
        let configured = match read_grant(store) {
            Ok(grant) => grant.is_some(),
            Err(code) => return Err(failed(code)),
        };
        let attempt = self.attempt_lock().clone();
        let attempt = match attempt.as_ref() {
            Some(attempt) if !configured && attempt.phase == "succeeded" => Value::Null,
            Some(attempt) => attempt_json(attempt),
            None => Value::Null,
        };
        let origin = self.origin.as_deref().unwrap_or(ORIGIN);
        Ok(json!({
            "status": if configured { "credential-stored" } else { "signed-out" },
            "attempt": attempt,
            "links": links_for(origin),
        }))
    }

    /// Whether [`unpublish`] has retired this hub.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Stops new sign-in on this hub. In-flight `auth_init` records a failed attempt.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        withdraw_authorization();
    }

    /// Current attempt phase, if an attempt exists.
    #[must_use]
    pub fn attempt_phase(&self) -> Option<&'static str> {
        self.attempt_lock().as_ref().map(|attempt| attempt.phase)
    }

    /// How long one sign-in attempt may run.
    #[must_use]
    pub fn attempt_timeout(&self) -> Duration {
        self.attempt_timeout
    }

    /// Starts a browser login, or joins one that is still in progress.
    ///
    /// Matches upstream order: wait out an in-flight sign-out, validate `callbackOrigin`, then join
    /// an active attempt or create one at `initializing`. `auth_init` continues in the background.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when no origin is configured, this hub is closed, or `callbackOrigin`
    /// is not a loopback HTTP origin.
    pub async fn start(
        self: &Arc<Self>,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.wait_while_removing().await;
        if self.is_closed() {
            return Err(failed("protocol"));
        }
        let Some(origin) = self.origin.clone() else {
            return Err(RemoteError::Failed(
                "no_platform: `account.startSignIn` needs a Platform endpoint; this deployment has none configured"
                    .to_owned(),
            ));
        };
        // Upstream runs `loginOrigin` before the join check, so a bad callback rejects even when
        // an attempt is already active.
        let callback = callback_origin(field(args, &["callbackOrigin", "1"]))?;
        if self.attempt_lock().as_ref().is_some_and(Attempt::is_active) {
            return self.state(store);
        }
        let login_source = login_source(field(args, &["loginSource", "2"]));
        let locale = locale_of(field(args, &["client", "0"]));
        let client_headers = super::account_platform::client_headers(
            args,
            "0",
            &self.client_platform,
            &self.request_headers,
        )
        .map_err(|()| failed("protocol"))?;
        let verifier = base64url(&random_bytes(32)?);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        let oauth_state = base64url(&random_bytes(32)?);
        let redirect_uri = format!("{callback}/oauth/callback");
        let id = uuid_v4()?;
        *self.attempt_lock() = Some(Attempt {
            id: id.clone(),
            phase: "initializing",
            authorize_url: None,
            expires_at: None,
            error_code: None,
            verifier: verifier.clone(),
            oauth_state: oauth_state.clone(),
            redirect_uri: redirect_uri.clone(),
            authorize_id: String::new(),
            login_source,
            locale,
            client_headers: client_headers.clone(),
        });
        self.note_snapshot();
        let body = json!({
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "state": oauth_state,
            "redirect_uri": redirect_uri,
            "locale": locale,
            "login_source": login_source,
        });
        let hub = Arc::clone(self);
        tokio::spawn(async move {
            hub.settle_auth_init(origin, id, body, client_headers).await;
        });
        if let Some(service) = super::authorization::installed() {
            std::thread::spawn(move || {
                let _ = service.begin(
                    ACCOUNT_GRANT_KEY,
                    None,
                    Arc::new(super::authorization::SilentInteraction),
                    None,
                );
            });
        }
        self.state(store)
    }

    async fn wait_while_removing(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while self.removing.load(Ordering::Acquire) {
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Applies `auth_init` to the attempt created by [`Self::start`].
    async fn settle_auth_init(
        &self,
        origin: String,
        id: String,
        body: Value,
        client_headers: HeaderPairs,
    ) {
        if self.is_closed() {
            self.finish_id(&id, "failed", Some("protocol"));
            return;
        }
        let init = match request_platform(
            &origin,
            "auth_init",
            &body,
            &client_headers,
            self.request_timeout,
        )
        .await
        {
            Ok(value) => value,
            Err(error) => {
                let code = error_code(&error);
                let phase = if code == "expired" {
                    "expired"
                } else {
                    "failed"
                };
                self.finish_id(&id, phase, Some(code));
                return;
            }
        };
        let authorize_url = match authorize_url(&init, &origin, self.rewrite_browser_origin) {
            Ok(value) => value,
            Err(error) => {
                self.finish_id(&id, "failed", Some(error_code(&error)));
                return;
            }
        };
        let authorize_id = init
            .get("authorize_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if authorize_id.is_empty() {
            self.finish_id(&id, "failed", Some("protocol"));
            return;
        }
        let Some(expires_in) = init
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds > 0)
        else {
            self.finish_id(&id, "failed", Some("protocol"));
            return;
        };
        let now = crate::now_millis();
        let cap = now.saturating_add(duration_millis(self.attempt_timeout));
        let expires_at = cap.min(now.saturating_add(expires_in.saturating_mul(1_000)));
        if expires_at <= now {
            self.finish_id(&id, "expired", Some("expired"));
            return;
        }
        let cancelled = {
            let mut guard = self.attempt_lock();
            let Some(attempt) = guard.as_mut().filter(|attempt| attempt.id == id) else {
                return;
            };
            if self.is_closed() {
                if attempt.phase != "cancelled" && attempt.phase != "committing" {
                    attempt.phase = "failed";
                    attempt.error_code = Some("protocol");
                    attempt.authorize_url = None;
                }
                drop(guard);
                self.note_snapshot();
                return;
            }
            if attempt.phase == "cancelled" {
                true
            } else if attempt.phase == "initializing" {
                attempt.phase = "waiting-browser";
                attempt.authorize_url = Some(authorize_url);
                attempt.expires_at = Some(expires_at);
                attempt.authorize_id = authorize_id;
                false
            } else {
                return;
            }
        };
        if cancelled {
            self.cancel_remote_from_init(&origin, &init, &client_headers);
            return;
        }
        self.note_snapshot();
    }

    /// Cancels any non-committing phase of the named attempt. `auth_cancel` runs in the background.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the stored grant record cannot be described.
    pub async fn cancel(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        let id = field(args, &["attemptId", "0"])
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if let Some((authorize_id, verifier, headers)) = self.cancel_local(&id) {
            withdraw_authorization();
            if let Some(origin) = self.origin.clone() {
                let timeout = self.request_timeout;
                tokio::spawn(async move {
                    let _ = request_platform(
                        &origin,
                        "auth_cancel",
                        &json!({
                            "authorize_id": authorize_id,
                            "code_verifier": verifier,
                        }),
                        &headers,
                        timeout,
                    )
                    .await;
                });
            }
        }
        self.state(store)
    }

    /// Drops the local grant. A configured origin revokes it afterwards; a missing origin still deletes it.
    ///
    /// Remote failure does not write the grant back. This emits `deepseek-account/signed-out` and does
    /// not emit `session-expired`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the record is unreadable, or its issuer is not this origin.
    pub async fn sign_out(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.removing.store(true, Ordering::Release);
        let result = self.sign_out_inner(store, args).await;
        self.removing.store(false, Ordering::Release);
        result
    }

    /// Reads the Platform profile. Signed out is `null`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the stored grant cannot be interpreted.
    pub async fn profile(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "getProfile", "0", Read::Profile)
            .await
    }

    /// Reads recharge and bonus balances. Signed out is `null`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the stored grant cannot be interpreted.
    pub async fn balance(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "getBalance", "0", Read::Balance)
            .await
    }

    /// Reads unconsumed notifications from the harness origin. Signed out is `null`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the harness rejects the list or the grant cannot be read.
    pub async fn notifications(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "getNotifications", "0", Read::Notifications)
            .await
    }

    /// Reads one notification, including one already consumed.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the id is unusable or the harness rejects the content.
    pub async fn notification_content(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "getNotificationContent", "1", Read::Content)
            .await
    }

    /// Reports one notification interaction. Signed out is `false`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the event is unknown or the harness rejects it.
    pub async fn report_notification(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "reportNotificationEvent", "2", Read::Event)
            .await
    }

    /// Registers a report of work that signing out would interrupt.
    ///
    /// `hasRunningAccountTasks` is true when any registered report returns true.
    pub fn register_running_task_report(
        &self,
        report: impl Fn() -> bool + Send + Sync + 'static,
    ) -> u64 {
        let id = self.next_report.fetch_add(1, Ordering::Relaxed);
        self.reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((id, Arc::new(report)));
        id
    }

    /// Removes a report returned by [`Self::register_running_task_report`].
    pub fn unregister_running_task_report(&self, id: u64) {
        self.reports
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(existing, _)| *existing != id);
    }

    /// Whether a registered report says account-billed work is running.
    ///
    /// A deployment with no Platform origin still answers `false`.
    #[must_use]
    pub fn running_tasks(&self) -> Value {
        let reports = self.reports.lock().unwrap_or_else(PoisonError::into_inner);
        json!(reports.iter().any(|(_, report)| report()))
    }

    /// Releases the account token for `url` when that URL is the configured inference origin.
    pub async fn resolve_request_credential(
        self: &Arc<Self>,
        url: &str,
    ) -> Option<AccountRequestCredential> {
        self.release_for(url, None).await
    }

    /// Like [`Self::resolve_request_credential`], and also allows `also_origin`.
    ///
    /// `also_origin` is the unconnected account deployment (`DEEPSEEK_BASE_URL`). A request whose
    /// origin is that deployment receives the account token even when it is not `inferenceOrigin`.
    pub(crate) async fn release_for(
        self: &Arc<Self>,
        url: &str,
        also_origin: Option<&str>,
    ) -> Option<AccountRequestCredential> {
        if self.is_closed() || self.removing.load(Ordering::Acquire) {
            return None;
        }
        let destination = reqwest::Url::parse(url).ok()?;
        if !destination.username().is_empty() || destination.password().is_some() {
            return None;
        }
        let destination_origin = destination.origin().ascii_serialization();
        let allowed = destination_origin == self.inference_origin
            || also_origin == Some(destination_origin.as_str());
        if !allowed {
            return None;
        }
        let grant = read_grant(self.store.as_ref()).ok()??;
        if grant.token.starts_with("dsh_mock_") {
            return None;
        }
        let issuer = reqwest::Url::parse(&grant.issuer).ok()?;
        if destination_origin == DEFAULT_INFERENCE_ORIGIN {
            if matches!(issuer.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
                return None;
            }
        } else {
            let issuer_origin = issuer.origin().ascii_serialization();
            if self.origin.as_deref() != Some(issuer_origin.as_str()) {
                return None;
            }
        }
        let revoked = {
            let guard = self.revoked.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(&guard)
        };
        Some(AccountRequestCredential {
            headers: vec![(TOKEN_HEADER.to_owned(), grant.token.clone())],
            revoked,
            revoked_wake: Arc::clone(&self.revoked_wake),
            token: grant.token,
            hub: Arc::clone(self),
        })
    }

    /// Embedded-page credentials for the configured origin. No profile request is made.
    #[must_use]
    pub fn get_platform_session(&self) -> Option<PlatformSession> {
        let origin = self.origin.clone()?;
        let grant = read_grant(self.store.as_ref()).ok()??;
        if grant.issuer != origin {
            return None;
        }
        let user_id = self
            .profile_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|(token, _)| token == &grant.token)
            .and_then(|(_, profile)| {
                profile
                    .pointer("/value/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        Some(PlatformSession {
            origin,
            token: grant.token,
            user_id,
            embedded_page_dist: (!self.embedded_page_dist.is_empty())
                .then(|| self.embedded_page_dist.clone()),
            request_headers: self.account_headers.clone(),
        })
    }

    /// Device id, account id, and OS version. Does not create a device.
    #[must_use]
    pub fn get_device_identity(&self) -> DeviceIdentity {
        let device_id = self
            .store
            .read_record(ACCOUNT_DEVICE_KEY)
            .ok()
            .flatten()
            .and_then(|record| device_from_record(&record).ok());
        let user_id = self
            .get_platform_session()
            .and_then(|session| session.user_id);
        DeviceIdentity {
            device_id,
            user_id,
            os_version: device_os_version(),
        }
    }

    /// Exchanges one browser callback for a stored grant record.
    pub async fn complete(&self, code: &str, oauth_state: &str) -> CallbackHttp {
        let Some(origin) = self.origin.clone() else {
            return callback_status(404);
        };
        let pending = match self.claim(code, oauth_state) {
            Ok(attempt) => attempt,
            Err(response) => return response,
        };
        let device = match self.device_id() {
            Ok(value) => value,
            Err(code) => {
                self.finish(
                    if code == "storage" {
                        "failed"
                    } else {
                        "failed"
                    },
                    Some(code),
                );
                return failure_page(&pending);
            }
        };
        let exchanged =
            match request_exchange(&origin, &pending, code, &device, self.request_timeout).await {
                Ok(value) => value,
                Err(error) => {
                    let code = error_code(&error);
                    self.finish(
                        if code == "expired" {
                            "expired"
                        } else {
                            "failed"
                        },
                        Some(code),
                    );
                    return failure_page(&pending);
                }
            };
        let Some(token) = exchanged
            .get("token")
            .and_then(Value::as_str)
            .filter(|token| visible_ascii(token))
        else {
            self.finish("failed", Some("protocol"));
            return failure_page(&pending);
        };
        let Some(location) = completion_url(
            exchanged.get("authorized_url").and_then(Value::as_str),
            &origin,
            pending.login_source,
            self.rewrite_browser_origin,
        ) else {
            self.finish("failed", Some("protocol"));
            return failure_page(&pending);
        };
        if let Some(user) = exchanged.get("user")
            && let Some(profile) = super::account_platform::profile_from_user(user)
        {
            *self
                .initial_profile
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some((token.to_owned(), profile));
        }
        self.set_phase("committing");
        let record =
            CredentialRecord::grant(json!({"version": 1, "token": token, "issuer": origin}));
        if self.store.write_record(ACCOUNT_GRANT_KEY, &record).is_err() {
            self.finish("failed", Some("storage"));
            return failure_page(&pending);
        }
        self.finish("succeeded", None);
        CallbackHttp {
            status: 302,
            headers: vec![
                ("location", location),
                ("cache-control", "no-store".to_owned()),
            ],
            body: Vec::new(),
        }
    }

    fn scrub_issuer(&self) {
        let Some(origin) = self.origin.clone() else {
            return;
        };
        let Ok(Some(grant)) = read_grant(self.store.as_ref()) else {
            return;
        };
        if grant.issuer == origin {
            return;
        }
        let _ = self.store.delete_record(ACCOUNT_GRANT_KEY);
        let _ = self.store.unset(DEEPSEEK_ACCOUNT_REFERENCE);
    }

    async fn sign_out_inner(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.clear_profile();
        if let Some(id) = self
            .attempt_lock()
            .as_ref()
            .map(|attempt| attempt.id.clone())
        {
            let _ = self.cancel_local(&id);
        }
        match read_grant(store) {
            Err(code) => return Err(failed(code)),
            Ok(Some(grant)) => {
                if let Some(origin) = &self.origin
                    && grant.issuer != *origin
                {
                    return Err(failed("protocol"));
                }
                store
                    .delete_record(ACCOUNT_GRANT_KEY)
                    .map_err(RemoteError::Failed)?;
                let _ = store.unset(DEEPSEEK_ACCOUNT_REFERENCE);
                self.publish_signed_out();
                if let Some(origin) = self.origin.clone() {
                    self.spawn_logout(&origin, &grant.token, args);
                }
            }
            Ok(None) => self.publish_signed_out(),
        }
        *self.attempt_lock() = None;
        self.note_snapshot();
        self.state(store)
    }

    fn spawn_logout(&self, origin: &str, token: &str, args: &Value) {
        let headers = super::account_platform::client_headers(
            args,
            "0",
            &self.client_platform,
            &self.request_headers,
        )
        .unwrap_or_default();
        let origin = origin.to_owned();
        let token = token.to_owned();
        let timeout = self.request_timeout;
        let retries = self.logout_max_retries;
        let delay = self.logout_retry_delay;
        tokio::spawn(async move {
            if super::account_platform::logout(&origin, &token, &headers, timeout)
                .await
                .is_err()
            {
                super::account_platform::revoke_again(
                    &origin, &token, &headers, retries, delay, timeout,
                )
                .await;
            }
        });
    }

    async fn account_read(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
        method: &str,
        client_index: &str,
        kind: Read,
    ) -> Result<Value, RemoteError> {
        let Some(origin) = self.origin.clone() else {
            return Ok(super::account_rpc::no_platform(method));
        };
        let Some(grant) = self.current_grant(store, &origin)? else {
            return Ok(if kind == Read::Event {
                json!(false)
            } else {
                Value::Null
            });
        };
        let headers = super::account_platform::client_headers(
            args,
            client_index,
            &self.client_platform,
            &self.account_headers,
        )
        .map_err(|()| failed("protocol"))?;
        let endpoint = if matches!(kind, Read::Notifications | Read::Content | Read::Event) {
            self.harness_origin.as_str()
        } else {
            origin.as_str()
        };
        let timeout = if kind == Read::Balance {
            self.balance_timeout
        } else {
            self.request_timeout
        };
        let result = match kind {
            Read::Profile => {
                return self
                    .profile_result(endpoint, &grant.token, &headers, store, timeout)
                    .await;
            }
            Read::Balance => {
                super::account_platform::read_balance(endpoint, &grant.token, &headers, timeout)
                    .await
            }
            Read::Notifications => {
                super::account_platform::read_notifications(
                    endpoint,
                    &grant.token,
                    &headers,
                    timeout,
                )
                .await
            }
            Read::Content => {
                let id = text_arg(args, &["id", "0"]).ok_or_else(|| failed("protocol"))?;
                super::account_platform::read_notification_content(
                    endpoint,
                    &grant.token,
                    &id,
                    &headers,
                    timeout,
                )
                .await
            }
            Read::Event => {
                let id = text_arg(args, &["id", "0"]).ok_or_else(|| failed("protocol"))?;
                let event = text_arg(args, &["event", "1"]).ok_or_else(|| failed("protocol"))?;
                super::account_platform::report_event(
                    endpoint,
                    &grant.token,
                    &id,
                    &event,
                    &headers,
                    timeout,
                )
                .await
                .map(|()| json!(true))
            }
        };
        match result {
            Ok(value) => Ok(value),
            Err(super::account_platform::PlatformError::Unauthorized) => {
                self.expire_token(&grant.token);
                Ok(if kind == Read::Event {
                    json!(false)
                } else {
                    Value::Null
                })
            }
            Err(super::account_platform::PlatformError::Failed(_))
                if matches!(kind, Read::Profile | Read::Balance) =>
            {
                Ok(json!({ "status": "failed" }))
            }
            Err(super::account_platform::PlatformError::Failed(code)) => Err(failed(code)),
        }
    }

    async fn profile_result(
        &self,
        origin: &str,
        token: &str,
        headers: &HeaderPairs,
        _store: &dyn CredentialSource,
        timeout: Duration,
    ) -> Result<Value, RemoteError> {
        if let Some(initial) = self.take_initial_profile(token) {
            self.remember_profile(token, &initial);
            return Ok(initial);
        }
        match super::account_platform::read_profile(origin, token, headers, timeout).await {
            Ok(value) => {
                self.remember_profile(token, &value);
                Ok(value)
            }
            Err(super::account_platform::PlatformError::Unauthorized) => {
                self.expire_token(token);
                Ok(Value::Null)
            }
            Err(super::account_platform::PlatformError::Failed(_)) => Ok(self
                .profile_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
                .filter(|(cached, _)| cached == token)
                .map(|(_, profile)| profile.clone())
                .unwrap_or_else(|| json!({ "status": "failed" }))),
        }
    }

    fn current_grant(
        &self,
        store: &dyn CredentialSource,
        origin: &str,
    ) -> Result<Option<Grant>, RemoteError> {
        match read_grant(store) {
            Ok(None) => Ok(None),
            Ok(Some(grant)) if grant.issuer == origin => Ok(Some(grant)),
            Ok(Some(_)) => Err(failed("protocol")),
            Err(code) => Err(failed(code)),
        }
    }

    fn take_initial_profile(&self, token: &str) -> Option<Value> {
        let mut guard = self
            .initial_profile
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some((cached, _)) if cached == token => guard.take().map(|(_, profile)| profile),
            _ => None,
        }
    }

    fn remember_profile(&self, token: &str, profile: &Value) {
        if profile.get("status").and_then(Value::as_str) != Some("ready") {
            return;
        }
        let next = profile_identity(profile);
        let mut guard = self
            .profile_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let previous = guard
            .as_ref()
            .and_then(|(_, cached)| profile_identity(cached));
        let changed = previous.as_deref() != next.as_deref();
        *guard = Some((token.to_owned(), profile.clone()));
        drop(guard);
        if changed {
            self.note_identity();
        }
    }

    /// Records a ready profile. Tests use this to move the identity generation without HTTP.
    #[cfg(test)]
    pub fn testing_cache_profile(&self, token: &str, profile: &Value) {
        self.remember_profile(token, profile);
    }

    fn clear_profile(&self) {
        *self
            .profile_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *self
            .initial_profile
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Removes the grant when the server rejected `token`, and emits `session-expired`.
    pub fn expire_token(&self, token: &str) {
        if self.removing.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(origin) = self.origin.clone()
            && let Ok(Some(grant)) = read_grant(self.store.as_ref())
            && grant.token == token
            && grant.issuer == origin
            && self.store.delete_record(ACCOUNT_GRANT_KEY).is_ok()
        {
            let _ = self.store.unset(DEEPSEEK_ACCOUNT_REFERENCE);
            self.store.notify_session_expired();
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<super::account::SessionExpired>(());
            }
            *self.attempt_lock() = None;
            self.publish_signed_out();
            self.clear_profile();
            self.note_snapshot();
        }
        self.removing.store(false, Ordering::Release);
    }

    fn publish_signed_out(&self) {
        let previous = {
            let mut guard = self.revoked.lock().unwrap_or_else(PoisonError::into_inner);
            let previous = Arc::clone(&guard);
            *guard = Arc::new(AtomicBool::new(false));
            previous
        };
        previous.store(true, Ordering::Release);
        self.revoked_wake.notify_waiters();
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<SignedOut>(());
        }
    }

    fn note_snapshot(&self) {
        self.snapshot_gen.fetch_add(1, Ordering::Relaxed);
        self.snapshot_wake.notify_waiters();
    }

    fn note_identity(&self) {
        self.identity_gen.fetch_add(1, Ordering::Relaxed);
        self.identity_wake.notify_waiters();
    }

    fn attempt_lock(&self) -> std::sync::MutexGuard<'_, Option<Attempt>> {
        self.attempt.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn finish_id(&self, id: &str, phase: &'static str, error: Option<&'static str>) {
        let mut guard = self.attempt_lock();
        let mut updated = false;
        if let Some(attempt) = guard.as_mut().filter(|attempt| attempt.id == id) {
            if attempt.phase == "cancelled" || attempt.phase == "committing" {
                return;
            }
            attempt.phase = phase;
            attempt.error_code = error;
            if !matches!(
                phase,
                "initializing" | "waiting-browser" | "exchanging" | "committing"
            ) {
                attempt.authorize_url = None;
                attempt.verifier.clear();
                attempt.oauth_state.clear();
            }
            updated = true;
        }
        drop(guard);
        if updated && matches!(phase, "failed" | "expired" | "cancelled") {
            withdraw_authorization();
        }
        self.note_snapshot();
    }

    fn set_phase(&self, phase: &'static str) {
        if let Some(attempt) = self.attempt_lock().as_mut() {
            attempt.phase = phase;
        }
        self.note_snapshot();
    }

    fn cancel_local(&self, id: &str) -> Option<(String, String, HeaderPairs)> {
        let mut guard = self.attempt_lock();
        let attempt = guard.as_mut()?;
        if attempt.id != id || attempt.phase == "committing" || !attempt.is_active() {
            return None;
        }
        let remote = if attempt.authorize_id.is_empty() {
            None
        } else {
            Some((
                attempt.authorize_id.clone(),
                attempt.verifier.clone(),
                attempt.client_headers.clone(),
            ))
        };
        attempt.phase = "cancelled";
        attempt.authorize_url = None;
        attempt.error_code = None;
        drop(guard);
        self.note_snapshot();
        remote
    }

    fn cancel_remote_from_init(&self, origin: &str, init: &Value, headers: &HeaderPairs) {
        let Some(authorize_id) = init
            .get("authorize_id")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        else {
            return;
        };
        let verifier = self
            .attempt_lock()
            .as_ref()
            .map(|attempt| attempt.verifier.clone())
            .unwrap_or_default();
        if verifier.is_empty() {
            return;
        }
        let origin = origin.to_owned();
        let authorize_id = authorize_id.to_owned();
        let headers = headers.clone();
        let timeout = self.request_timeout;
        tokio::spawn(async move {
            let _ = request_platform(
                &origin,
                "auth_cancel",
                &json!({
                    "authorize_id": authorize_id,
                    "code_verifier": verifier,
                }),
                &headers,
                timeout,
            )
            .await;
        });
    }

    fn claim(&self, code: &str, oauth_state: &str) -> Result<Attempt, CallbackHttp> {
        let mut guard = self.attempt_lock();
        let Some(attempt) = guard.as_mut() else {
            return Err(callback_status(410));
        };
        if attempt.phase != "waiting-browser" {
            return Err(callback_status(410));
        }
        if code.is_empty() || !same_secret(&attempt.oauth_state, oauth_state) {
            return Err(callback_status(400));
        }
        if attempt
            .expires_at
            .is_some_and(|expires| crate::now_millis() >= expires)
        {
            attempt.phase = "expired";
            attempt.error_code = Some("expired");
            attempt.verifier.clear();
            attempt.oauth_state.clear();
            attempt.authorize_url = None;
            return Err(failure_page(attempt));
        }
        attempt.phase = "exchanging";
        let cloned = attempt.clone();
        drop(guard);
        self.note_snapshot();
        Ok(cloned)
    }

    fn finish(&self, phase: &'static str, error: Option<&'static str>) {
        let mut guard = self.attempt_lock();
        let Some(attempt) = guard.as_mut() else {
            return;
        };
        attempt.phase = phase;
        attempt.error_code = error;
        if phase != "exchanging" && phase != "committing" {
            attempt.verifier.clear();
            attempt.oauth_state.clear();
            attempt.authorize_url = None;
        }
        drop(guard);
        if matches!(phase, "failed" | "expired" | "cancelled") {
            withdraw_authorization();
        }
        self.note_snapshot();
    }

    fn device_id(&self) -> Result<String, &'static str> {
        match self.store.read_record(ACCOUNT_DEVICE_KEY) {
            Ok(Some(record)) => return device_from_record(&record),
            Ok(None) => {}
            Err(_) => return Err("storage"),
        }
        if let Some(existing) = self
            .store
            .reveal(LEGACY_DEVICE_REF)
            .filter(|value| uuid_text(value))
        {
            self.store_device(&existing)?;
            let _ = self.store.unset(LEGACY_DEVICE_REF);
            return Ok(existing);
        }
        let id = uuid_v4().map_err(|_| "protocol")?;
        self.store_device(&id)?;
        Ok(id)
    }

    fn store_device(&self, id: &str) -> Result<(), &'static str> {
        self.store
            .write_record(
                ACCOUNT_DEVICE_KEY,
                &CredentialRecord::grant(json!({ "id": id })),
            )
            .map_err(|_| "storage")
    }
}

fn read_grant(store: &dyn CredentialSource) -> Result<Option<Grant>, &'static str> {
    match store.read_record(ACCOUNT_GRANT_KEY) {
        Ok(Some(record)) => return grant_from_record(&record).map(Some),
        Ok(None) => {}
        Err(_) => return Err("storage"),
    }
    let Some(raw) = store.reveal(DEEPSEEK_ACCOUNT_REFERENCE) else {
        return Ok(None);
    };
    let grant = grant_from_payload(&serde_json::from_str::<Value>(&raw).map_err(|_| "storage")?)?;
    let record = CredentialRecord::grant(
        json!({"version": 1, "token": grant.token, "issuer": grant.issuer}),
    );
    if store.write_record(ACCOUNT_GRANT_KEY, &record).is_ok() {
        let _ = store.unset(DEEPSEEK_ACCOUNT_REFERENCE);
    }
    Ok(Some(grant))
}

fn grant_from_record(record: &CredentialRecord) -> Result<Grant, &'static str> {
    if record.kind != "grant" {
        return Err("storage");
    }
    grant_from_payload(&record.payload)
}

fn grant_from_payload(payload: &Value) -> Result<Grant, &'static str> {
    if payload.get("version").and_then(Value::as_u64) != Some(1) {
        return Err("storage");
    }
    let token = payload
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| visible_ascii(token))
        .ok_or("storage")?;
    let issuer = payload
        .get("issuer")
        .and_then(Value::as_str)
        .filter(|issuer| !issuer.is_empty())
        .ok_or("storage")?;
    Ok(Grant {
        token: token.to_owned(),
        issuer: issuer.to_owned(),
    })
}

fn device_from_record(record: &CredentialRecord) -> Result<String, &'static str> {
    if record.kind != "grant" {
        return Err("storage");
    }
    record
        .payload
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| uuid_text(id))
        .map(str::to_owned)
        .ok_or("storage")
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// `{platform} {release}`. Linux reads `/proc/sys/kernel/osrelease`, then `uname -r`.
/// Stable profile id. An empty id is the same as a missing one: neither wakes identity watch.
fn profile_identity(profile: &Value) -> Option<String> {
    profile
        .pointer("/value/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn device_os_version() -> String {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .or_else(|| {
            std::process::Command::new("uname")
                .arg("-r")
                .output()
                .ok()
                .filter(|output| output.status.success())
                .and_then(|output| String::from_utf8(output.stdout).ok())
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_owned());
    format!("{} {release}", std::env::consts::OS)
}

/// Accepts an HTTPS origin, or loopback HTTP when `allow_loopback_http` is set.
///
/// Userinfo, a path, a query, and a fragment are rejected: an origin is a site, not a request.
#[must_use]
pub fn parse_configured_origin(value: &str, allow_loopback_http: bool) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.path() != "/" && !url.path().is_empty() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    match url.scheme() {
        "https" => Some(url.origin().ascii_serialization()),
        "http" if allow_loopback_http && loopback(&url) => Some(url.origin().ascii_serialization()),
        _ => None,
    }
}

/// Accepts an HTTP or HTTPS origin with no credentials, path, query, or fragment.
#[must_use]
pub fn parse_inference_origin(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.path() != "/" && !url.path().is_empty() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    if url.scheme() != "https" && url.scheme() != "http" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// Accepts an HTTPS origin, or an HTTP origin only on loopback.
///
/// Userinfo, a path, a query, and a fragment are rejected: an origin is a site, not a request.
#[must_use]
pub fn parse_platform_origin(value: &str) -> Option<String> {
    parse_configured_origin(value, true)
}

fn loopback(url: &reqwest::Url) -> bool {
    matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn attempt_json(attempt: &Attempt) -> Value {
    let mut value = json!({
        "id": attempt.id,
        "phase": attempt.phase,
    });
    if let Some(url) = &attempt.authorize_url {
        value["authorizeUrl"] = json!(url);
    }
    if let Some(expires) = attempt.expires_at {
        value["expiresAt"] = json!(expires);
    }
    if let Some(code) = attempt.error_code {
        value["errorCode"] = json!(code);
    }
    value
}

fn text_arg(args: &Value, names: &[&str]) -> Option<String> {
    field(args, names)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn field<'a>(args: &'a Value, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = args.get(*name) {
            if !value.is_null() {
                return Some(value);
            }
        }
    }
    None
}

fn callback_origin(value: Option<&Value>) -> Result<String, RemoteError> {
    let raw = value.and_then(Value::as_str).unwrap_or("");
    let url = reqwest::Url::parse(raw).map_err(|_| failed("protocol"))?;
    let port = url.port().filter(|port| *port != 0);
    if url.scheme() != "http"
        || !loopback(&url)
        || port.is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || (url.path() != "/" && !url.path().is_empty())
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(failed("protocol"));
    }
    Ok(format!(
        "http://{}:{}",
        url.host_str().unwrap_or("127.0.0.1"),
        port.unwrap_or(0)
    ))
}

fn login_source(value: Option<&Value>) -> &'static str {
    match value.and_then(Value::as_str) {
        Some("desktop") => "desktop",
        _ => "web",
    }
}

fn locale_of(value: Option<&Value>) -> &'static str {
    let locale = value
        .and_then(|client| client.get("locale"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if locale.to_ascii_lowercase().starts_with("zh") {
        "zh_CN"
    } else {
        "en_US"
    }
}

async fn request_exchange(
    origin: &str,
    pending: &Attempt,
    code: &str,
    device: &str,
    timeout: Duration,
) -> Result<Value, RemoteError> {
    request_platform(
        origin,
        "auth_exchange",
        &json!({
            "code": code,
            "code_verifier": pending.verifier,
            "redirect_uri": pending.redirect_uri,
            "device_id": device,
            "device_model": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "os_version": device_os_version(),
        }),
        &pending.client_headers,
        timeout,
    )
    .await
}

async fn request_platform(
    origin: &str,
    method: &str,
    body: &Value,
    headers: &super::account_platform::HeaderPairs,
    timeout: Duration,
) -> Result<Value, RemoteError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| failed("network"))?;
    let mut request = client
        .post(format!("{origin}/auth-api/v0/dsh/{method}"))
        .header("content-type", "application/json");
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let response = request
        .json(body)
        .send()
        .await
        .map_err(|_| failed("no-response"))?;
    if !response.status().is_success() {
        return Err(failed("network"));
    }
    let bytes = response.bytes().await.map_err(|_| failed("protocol"))?;
    if bytes.len() > 65_536 {
        return Err(failed("protocol"));
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| failed("protocol"))?;
    if payload.get("code").and_then(Value::as_i64) != Some(0) {
        return Err(failed("protocol"));
    }
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    if data.get("biz_code").and_then(Value::as_i64) != Some(0) {
        return Err(failed("protocol"));
    }
    data.get("biz_data")
        .cloned()
        .ok_or_else(|| failed("protocol"))
}

fn authorize_url(init: &Value, origin: &str, rewrite: bool) -> Result<String, RemoteError> {
    let raw = init
        .get("authorize_url")
        .and_then(Value::as_str)
        .ok_or_else(|| failed("protocol"))?;
    browser_page(raw, origin, "/dsh/authorize", rewrite)
}

fn failed(code: &str) -> RemoteError {
    RemoteError::Failed(format!("account sign-in failed: {code}"))
}

fn error_code(error: &RemoteError) -> &'static str {
    let RemoteError::Failed(message) = error else {
        return "protocol";
    };
    for code in ["network", "protocol", "no-response", "expired", "storage"] {
        if message.ends_with(code) {
            return code;
        }
    }
    "protocol"
}

fn browser_page(raw: &str, origin: &str, path: &str, rewrite: bool) -> Result<String, RemoteError> {
    let url = reqwest::Url::parse(raw).map_err(|_| failed("protocol"))?;
    let expected = reqwest::Url::parse(origin).map_err(|_| failed("protocol"))?;
    let allowed = url.origin() == expected.origin() || (rewrite && url.scheme() == "https");
    if !allowed
        || url.path() != path
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(failed("protocol"));
    }
    if !rewrite {
        return Ok(url.to_string());
    }
    let mut next = expected;
    next.set_path(path);
    next.set_query(url.query());
    Ok(next.to_string())
}

fn callback_status(status: u16) -> CallbackHttp {
    CallbackHttp {
        status,
        headers: vec![("cache-control", "no-store".to_owned())],
        body: Vec::new(),
    }
}

fn failure_page(pending: &Attempt) -> CallbackHttp {
    if pending.login_source != "web" {
        return callback_status(204);
    }
    let message = if pending.locale == "zh_CN" {
        "登录失败，请关闭此标签页并在原页面重试。"
    } else {
        "Sign-in failed. Close this tab and try again in the original tab."
    };
    let lang = if pending.locale == "zh_CN" {
        "zh-CN"
    } else {
        "en"
    };
    let nonce = random_bytes(16)
        .map(|bytes| base64url(&bytes))
        .unwrap_or_else(|_| "signin".to_owned());
    CallbackHttp {
        status: 200,
        headers: vec![
            ("content-type", "text/html; charset=utf-8".to_owned()),
            ("cache-control", "no-store".to_owned()),
            (
                "content-security-policy",
                format!("default-src 'none'; script-src 'nonce-{nonce}'; frame-ancestors 'none'"),
            ),
            ("referrer-policy", "no-referrer".to_owned()),
        ],
        body: format!(
            "<!doctype html><html lang=\"{lang}\"><meta charset=\"utf-8\"><title>{message}</title><body><p>{message}</p><script nonce=\"{nonce}\">window.close()</script></body></html>"
        )
        .into_bytes(),
    }
}

fn completion_url(
    raw: Option<&str>,
    origin: &str,
    login_source: &str,
    rewrite: bool,
) -> Option<String> {
    let mut next =
        reqwest::Url::parse(&browser_page(raw?, origin, "/dsh/authorized", rewrite).ok()?).ok()?;
    next.query_pairs_mut()
        .append_pair("login_source", login_source);
    Some(next.to_string())
}

fn visible_ascii(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn uuid_text(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || *byte == b'-')
}

fn same_secret(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.bytes()
        .zip(right.bytes())
        .fold(0_u8, |diff, (one, other)| diff | (one ^ other))
        == 0
}

static PROCESS: Mutex<Option<std::sync::Arc<Hub>>> = Mutex::new(None);

/// Keeps the hub that `girder serve` should answer `/oauth/callback` with.
///
/// A later registration replaces the previous hub. The first one no longer owns the callback.
pub fn publish(hub: std::sync::Arc<Hub>) {
    *PROCESS.lock().unwrap_or_else(PoisonError::into_inner) = Some(hub);
}

/// The hub published for `/oauth/callback`, if any.
#[must_use]
pub fn published() -> Option<std::sync::Arc<Hub>> {
    PROCESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn withdraw_authorization() {
    if let Some(service) = super::authorization::installed() {
        service.cancel(ACCOUNT_GRANT_KEY);
    }
}

/// Closes the published hub and drops it. Later callbacks are 404.
pub fn unpublish() {
    if let Some(hub) = PROCESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
    {
        hub.close();
    }
}

/// Answers `GET /oauth/callback`. A missing hub is 404; a repeated parameter is 400.
pub async fn http_callback(query: &str) -> CallbackHttp {
    let Some((code, state)) = callback_query(query) else {
        return callback_status(400);
    };
    let Some(hub) = PROCESS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    else {
        return callback_status(404);
    };
    hub.complete(&code, &state).await
}

fn callback_query(query: &str) -> Option<(String, String)> {
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(value)?;
        match name {
            "code" if code.is_none() => code = Some(value),
            "state" if state.is_none() => state = Some(value),
            "code" | "state" => return None,
            _ => {}
        }
    }
    Some((code?, state?))
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 2;
            }
            b'%' => return None,
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8(out).ok()
}

fn random_bytes(len: usize) -> Result<Vec<u8>, RemoteError> {
    let mut bytes = vec![0_u8; len];
    let mut file = std::fs::File::open("/dev/urandom").map_err(|_| failed("protocol"))?;
    std::io::Read::read_exact(&mut file, &mut bytes).map_err(|_| failed("protocol"))?;
    Ok(bytes)
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let chunk = u32::from(bytes[index]) << 16
            | u32::from(bytes[index + 1]) << 8
            | u32::from(bytes[index + 2]);
        for shift in [18, 12, 6, 0] {
            out.push(TABLE[((chunk >> shift) & 0x3f) as usize] as char);
        }
        index += 3;
    }
    if index < bytes.len() {
        let remain = bytes.len() - index;
        let chunk = if remain == 1 {
            u32::from(bytes[index]) << 16
        } else {
            u32::from(bytes[index]) << 16 | u32::from(bytes[index + 1]) << 8
        };
        out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        if remain == 2 {
            out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        }
    }
    out
}

fn uuid_v4() -> Result<String, RemoteError> {
    let mut bytes = random_bytes(16)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::{ACCOUNT_DEVICE_KEY, ACCOUNT_GRANT_KEY};

    #[tokio::test]
    async fn a_closed_hub_refuses_a_new_sign_in() {
        let store = Arc::new(crate::credentials::account::MemoryCredentialSource::new());
        let hub = Arc::new(Hub::new(
            Some("http://127.0.0.1:9".to_owned()),
            Arc::clone(&store) as Arc<dyn CredentialSource>,
        ));
        hub.close();
        let error = hub
            .start(
                store.as_ref(),
                &json!({ "callbackOrigin": "http://127.0.0.1:9" }),
            )
            .await
            .expect_err("closed");
        match error {
            RemoteError::Failed(message) => assert!(message.contains("protocol"), "{message}"),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn a_new_profile_id_wakes_identity_and_a_repeat_does_not() {
        let store = Arc::new(crate::credentials::account::MemoryCredentialSource::new());
        let hub = Hub::new(None, store);
        assert_eq!(hub.identity_generation(), 0);
        hub.testing_cache_profile("tok", &json!({ "status": "failed" }));
        assert_eq!(hub.identity_generation(), 0);
        hub.testing_cache_profile(
            "tok",
            &json!({ "status": "ready", "value": { "id": "user-1" } }),
        );
        assert_eq!(hub.identity_generation(), 1);
        hub.testing_cache_profile(
            "tok",
            &json!({ "status": "ready", "value": { "id": "user-1", "name": "Ada" } }),
        );
        assert_eq!(hub.identity_generation(), 1);
        hub.testing_cache_profile(
            "other",
            &json!({ "status": "ready", "value": { "id": "user-2" } }),
        );
        assert_eq!(hub.identity_generation(), 2);
    }

    #[test]
    fn an_origin_rejects_credentials_and_plain_http() {
        assert_eq!(
            parse_platform_origin("https://platform.deepseek.com"),
            Some("https://platform.deepseek.com".to_owned())
        );
        assert!(parse_platform_origin("https://user:pw@platform.deepseek.com").is_none());
        assert!(parse_platform_origin("http://example.com").is_none());
        assert_eq!(
            parse_platform_origin("http://127.0.0.1:9"),
            Some("http://127.0.0.1:9".to_owned())
        );
    }

    #[test]
    fn pkce_challenge_is_url_safe_and_unpadded() {
        let digest = Sha256::digest(b"verifier");
        let encoded = base64url(&digest);
        assert!(!encoded.contains('+') && !encoded.contains('/') && !encoded.contains('='));
        assert_eq!(encoded.len(), 43);
    }

    #[tokio::test]
    async fn callback_stores_the_grant_and_rejects_a_bad_state() {
        use std::io::{Read, Write};
        use std::sync::Arc;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        let origin = format!("http://{address}");
        let captured = Arc::new(Mutex::new(String::new()));
        let recorded = Arc::clone(&captured);
        let advertised = origin.clone();
        let (exchange_started, exchanging) = tokio::sync::oneshot::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut exchange_started = Some(exchange_started);
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().expect("accept");
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .expect("timeout");
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 2048];
                loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            bytes.extend_from_slice(&chunk[..count]);
                            if let Some(split) =
                                bytes.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                let header = String::from_utf8_lossy(&bytes[..split]).to_string();
                                let length = header
                                    .lines()
                                    .find_map(|line| {
                                        line.split_once(':')
                                            .filter(|(name, _)| {
                                                name.eq_ignore_ascii_case("content-length")
                                            })
                                            .and_then(|(_, value)| {
                                                value.trim().parse::<usize>().ok()
                                            })
                                    })
                                    .unwrap_or(0);
                                if bytes.len() >= split + 4 + length {
                                    let body = String::from_utf8_lossy(
                                        &bytes[split + 4..split + 4 + length],
                                    )
                                    .to_string();
                                    let path_is_exchange = header.contains("auth_exchange");
                                    if !path_is_exchange {
                                        *recorded
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                            body.clone();
                                    }
                                    let payload = if path_is_exchange {
                                        exchange_started.take().unwrap().send(()).unwrap();
                                        wait.recv_timeout(Duration::from_secs(5)).unwrap();
                                        format!(
                                            r#"{{"code":0,"data":{{"biz_code":0,"biz_data":{{"token":"tok_visible","authorized_url":"{advertised}/dsh/authorized"}}}}}}"#
                                        )
                                    } else {
                                        format!(
                                            r#"{{"code":0,"data":{{"biz_code":0,"biz_data":{{"authorize_url":"{advertised}/dsh/authorize?login=1","authorize_id":"aid","expires_in":600}}}}}}"#
                                        )
                                    };
                                    let response = format!(
                                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                                        payload.len()
                                    );
                                    let _ = socket.write_all(response.as_bytes());
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });
        let store = Arc::new(super::super::account::MemoryCredentialSource::new());
        let hub = Arc::new(Hub::new(
            Some(origin.clone()),
            Arc::clone(&store) as Arc<dyn CredentialSource>,
        ));
        assert_eq!(hub.running_tasks(), false);
        assert_eq!(
            Hub::new(None, store.clone() as Arc<dyn CredentialSource>).running_tasks(),
            false
        );
        let report = Hub::new(None, store.clone() as Arc<dyn CredentialSource>);
        let id = report.register_running_task_report(|| true);
        assert_eq!(report.running_tasks(), true);
        report.unregister_running_task_report(id);
        assert_eq!(report.running_tasks(), false);
        let started = hub
            .start(
                store.as_ref(),
                &json!({"callbackOrigin": "http://127.0.0.1:9", "client": {"locale": "en"}}),
            )
            .await
            .expect("init");
        assert_eq!(started["attempt"]["id"].as_str().is_some(), true);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let body = loop {
            let phase = hub.state(store.as_ref()).expect("state")["attempt"]["phase"].clone();
            let body = captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if phase == "waiting-browser" && !body.is_empty() {
                break body;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "auth_init did not reach waiting-browser: {phase}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(hub.running_tasks(), false);
        let init: Value = serde_json::from_str(&body).expect("init body");
        let oauth_state = init["state"].as_str().expect("state").to_owned();
        let rejected = hub.complete("one-code", "not-the-state").await;
        assert_eq!(rejected.status, 400);
        assert!(store.read_record(ACCOUNT_GRANT_KEY).unwrap().is_none());
        let (accepted, ()) = tokio::join!(hub.complete("one-code", &oauth_state), async {
            exchanging.await.expect("exchange reached the platform");
            assert_eq!(
                hub.state(store.as_ref()).expect("state")["attempt"]["phase"],
                "exchanging"
            );
            let joined = hub
                .start(
                    store.as_ref(),
                    &json!({"callbackOrigin": "http://127.0.0.1:9"}),
                )
                .await
                .expect("join");
            assert_eq!(joined["attempt"]["id"], started["attempt"]["id"]);
            resume.send(()).expect("resume exchange");
        });
        assert_eq!(accepted.status, 302);
        let location = accepted
            .headers
            .iter()
            .find(|(name, _)| *name == "location")
            .map(|(_, value)| value.clone())
            .unwrap_or_default();
        assert!(location.contains("/dsh/authorized"));
        assert!(location.contains("login_source=web"));
        let stored = store
            .read_record(ACCOUNT_GRANT_KEY)
            .expect("record")
            .expect("grant");
        assert_eq!(stored.kind, "grant");
        assert_eq!(stored.payload["token"], "tok_visible");
        assert_eq!(stored.payload["version"], 1);
        assert_eq!(stored.payload["issuer"], origin);
        let snapshot = hub.state(store.as_ref()).expect("stored").to_string();
        assert!(snapshot.contains("credential-stored"));
        assert!(!snapshot.contains("tok_visible"));
        assert!(!snapshot.contains(&oauth_state));
        assert_eq!(hub.running_tasks(), false);
        let device = store
            .read_record(ACCOUNT_DEVICE_KEY)
            .expect("device read")
            .expect("device");
        assert_eq!(device.kind, "grant");
        assert!(device.payload["id"].as_str().is_some_and(uuid_text));
        store.delete_record(ACCOUNT_GRANT_KEY).expect("drop grant");
        let signed_out = hub.state(store.as_ref()).expect("signed out");
        assert_eq!(signed_out["status"], "signed-out");
        assert!(signed_out["attempt"].is_null());
        let replay = hub.complete("one-code", &oauth_state).await;
        assert_eq!(replay.status, 410);
    }
}
