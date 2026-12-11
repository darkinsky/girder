//! PKCE sign-in against a configured Platform origin.
//!
//! `start` posts `auth_init` and returns the browser URL. `complete` accepts one
//! `/oauth/callback`, posts `auth_exchange`, and stores the grant. No system browser is opened,
//! and a missing origin never invents an authorize URL. The official dialog only shows a failure
//! when the RPC rejects, so a protocol or network failure is [`RemoteError::Failed`] rather than
//! a resolved body.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::account::CredentialSource;
use super::account_rpc::{CREDENTIAL_KEY, links};
use crate::api::remote::RemoteError;

const DEVICE_KEY: &str = "deepseek-account-device";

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
    fn is_running(&self) -> bool {
        matches!(self.phase, "waiting-browser" | "exchanging")
    }
}

/// The process's Platform origin and the latest sign-in attempt.
pub struct Hub {
    origin: Option<String>,
    attempt: Mutex<Option<Attempt>>,
    store: std::sync::Arc<dyn CredentialSource>,
    deployment: super::account_platform::HeaderPairs,
    client_platform: String,
    profile_cache: Mutex<Option<(String, Value)>>,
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
    /// `origin` is a validated Platform origin. `None` keeps the unconfigured refusals.
    #[cfg(test)]
    #[must_use]
    pub fn new(origin: Option<String>, store: std::sync::Arc<dyn CredentialSource>) -> Self {
        Self::with_transport(origin, store, Vec::new(), "web")
    }

    /// `headers` are deployment headers. `client_platform` is `web`, `desktop-win`, or `desktop-mac`.
    #[must_use]
    pub fn with_transport(
        origin: Option<String>,
        store: std::sync::Arc<dyn CredentialSource>,
        deployment: super::account_platform::HeaderPairs,
        client_platform: impl Into<String>,
    ) -> Self {
        Self {
            origin,
            attempt: Mutex::new(None),
            store,
            deployment,
            client_platform: client_platform.into(),
            profile_cache: Mutex::new(None),
        }
    }

    /// The account snapshot, including the latest attempt when one exists.
    #[must_use]
    pub fn state(&self, store: &dyn CredentialSource) -> Value {
        let configured = store.describe(CREDENTIAL_KEY).configured;
        let attempt = self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        json!({
            "status": if configured { "credential-stored" } else { "signed-out" },
            "attempt": attempt.as_ref().map(attempt_json).unwrap_or(Value::Null),
            "links": links(),
        })
    }

    /// Starts a browser login, or joins one already waiting for or exchanging the callback.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when no origin is configured, the callback origin is not a loopback
    /// HTTP origin, or the Platform rejects the initialization.
    pub async fn start(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        let Some(origin) = self.origin.clone() else {
            return Err(RemoteError::Failed(
                "no_platform: `account.startSignIn` needs a Platform endpoint; this deployment has none configured"
                    .to_owned(),
            ));
        };
        if self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(Attempt::is_running)
        {
            return Ok(self.state(store));
        }
        let callback = callback_origin(field(args, &["callbackOrigin", "1"]))?;
        let login_source = login_source(field(args, &["loginSource", "2"]));
        let locale = locale_of(field(args, &["client", "0"]));
        let client_headers = super::account_platform::client_headers(
            args,
            "0",
            &self.client_platform,
            &self.deployment,
        )
        .map_err(|()| failed("protocol"))?;
        let verifier = base64url(&random_bytes(32)?);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        let state = base64url(&random_bytes(32)?);
        let redirect_uri = format!("{callback}/oauth/callback");
        let body = json!({
            "code_challenge": challenge,
            "code_challenge_method": "S256",
            "state": state,
            "redirect_uri": redirect_uri,
            "locale": locale,
            "login_source": login_source,
        });
        let init = request_init(&origin, &body, &client_headers).await?;
        let authorize_url = authorize_url(&init, &origin)?;
        let authorize_id = init
            .get("authorize_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let expires_in = init
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|seconds| *seconds > 0)
            .ok_or_else(|| failed("protocol"))?;
        let expires_at = crate::now_millis().saturating_add(expires_in.saturating_mul(1000));
        let attempt = Attempt {
            id: uuid_v4()?,
            phase: "waiting-browser",
            authorize_url: Some(authorize_url),
            expires_at: Some(expires_at),
            error_code: None,
            verifier,
            oauth_state: state,
            redirect_uri,
            authorize_id,
            login_source,
            locale,
            client_headers,
        };
        *self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(attempt);
        Ok(self.state(store))
    }

    /// Cancels the named attempt. An unknown id leaves the current state alone.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] is not used. Without an origin the structured `no_platform` body is
    /// returned, matching the other unsigned methods.
    pub async fn cancel(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        let Some(origin) = self.origin.clone() else {
            return Ok(super::account_rpc::no_platform("cancelSignIn"));
        };
        let id = field(args, &["attemptId", "0"])
            .and_then(Value::as_str)
            .unwrap_or("");
        let pending = {
            let mut guard = self
                .attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let pending = guard.as_mut().and_then(|attempt| {
                if attempt.id == id && attempt.phase == "waiting-browser" {
                    attempt.phase = "cancelled";
                    attempt.authorize_url = None;
                    let verifier = std::mem::take(&mut attempt.verifier);
                    let authorize_id = std::mem::take(&mut attempt.authorize_id);
                    Some((authorize_id, verifier, attempt.client_headers.clone()))
                } else {
                    None
                }
            });
            pending
        };
        if let Some((authorize_id, verifier, headers)) = pending {
            if !authorize_id.is_empty() && !verifier.is_empty() {
                let _ = request_platform(
                    &origin,
                    "auth_cancel",
                    &json!({
                        "authorize_id": authorize_id,
                        "code_verifier": verifier,
                    }),
                    &headers,
                )
                .await;
            }
        }
        Ok(self.state(store))
    }

    /// Drops the local grant, then asks Platform to revoke it.
    ///
    /// The local grant is removed before the logout request. A network or protocol failure leaves
    /// the account signed out; the token is not written back.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the stored grant cannot be read or the credential store cannot
    /// forget it. A missing origin returns the `no_platform` body.
    pub async fn sign_out(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        let Some(origin) = self.origin.clone() else {
            return Ok(super::account_rpc::no_platform("signOut"));
        };
        self.clear_profile();
        if let Some(raw) = store.reveal(CREDENTIAL_KEY) {
            let token = super::account_platform::grant_token(&raw, &origin).map_err(failed)?;
            store.unset(CREDENTIAL_KEY).map_err(RemoteError::Failed)?;
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<SignedOut>(());
            }
            let headers = super::account_platform::client_headers(
                args,
                "0",
                &self.client_platform,
                &self.deployment,
            )
            .unwrap_or_default();
            if super::account_platform::logout(&origin, &token, &headers)
                .await
                .is_err()
            {
                let origin = origin.clone();
                let token = token.clone();
                let headers = headers.clone();
                tokio::spawn(async move {
                    super::account_platform::revoke_again(
                        &origin,
                        &token,
                        &headers,
                        5,
                        std::time::Duration::from_secs(1),
                    )
                    .await;
                });
            }
        }
        *self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(self.state(store))
    }

    /// Reads the Platform profile. Signed out is `null`; a query failure is `{status: failed}`.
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

    /// Reads recharge and bonus balances. Signed out is `null`; a query failure is `{status: failed}`.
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

    /// Reads unconsumed notifications. Signed out is `null`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when Platform rejects the list or the stored grant cannot be read.
    pub async fn notifications(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "getNotifications", "0", Read::Notifications)
            .await
    }

    /// Reads one notification, including one that was already consumed. Signed out is `null`.
    ///
    /// # Errors
    ///
    /// [`RemoteError::Failed`] when the id is unusable or Platform rejects the content.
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
    /// [`RemoteError::Failed`] when the event is unknown or Platform rejects it.
    pub async fn report_notification(
        &self,
        store: &dyn CredentialSource,
        args: &Value,
    ) -> Result<Value, RemoteError> {
        self.account_read(store, args, "reportNotificationEvent", "2", Read::Event)
            .await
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
        let Some(raw) = store.reveal(CREDENTIAL_KEY) else {
            return Ok(if kind == Read::Event {
                json!(false)
            } else {
                Value::Null
            });
        };
        let token = super::account_platform::grant_token(&raw, &origin).map_err(failed)?;
        let headers = super::account_platform::client_headers(
            args,
            client_index,
            &self.client_platform,
            &self.deployment,
        )
        .map_err(|()| failed("protocol"))?;
        let result = match kind {
            Read::Profile => {
                return self
                    .profile_result(&origin, &token, &headers, store, &raw)
                    .await;
            }
            Read::Balance => super::account_platform::read_balance(&origin, &token, &headers).await,
            Read::Notifications => {
                super::account_platform::read_notifications(&origin, &token, &headers).await
            }
            Read::Content => {
                let id = text_arg(args, &["id", "0"]).ok_or_else(|| failed("protocol"))?;
                super::account_platform::read_notification_content(&origin, &token, &id, &headers)
                    .await
            }
            Read::Event => {
                let id = text_arg(args, &["id", "0"]).ok_or_else(|| failed("protocol"))?;
                let event = text_arg(args, &["event", "1"]).ok_or_else(|| failed("protocol"))?;
                super::account_platform::report_event(&origin, &token, &id, &event, &headers)
                    .await
                    .map(|()| json!(true))
            }
        };
        match result {
            Ok(value) => Ok(value),
            Err(super::account_platform::PlatformError::Unauthorized) => {
                self.expire(store, &raw);
                self.clear_profile();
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
        headers: &super::account_platform::HeaderPairs,
        store: &dyn CredentialSource,
        raw: &str,
    ) -> Result<Value, RemoteError> {
        match super::account_platform::read_profile(origin, token, headers).await {
            Ok(value) => {
                if value.get("status").and_then(Value::as_str) == Some("ready") {
                    *self
                        .profile_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some((token.to_owned(), value.clone()));
                }
                Ok(value)
            }
            Err(super::account_platform::PlatformError::Unauthorized) => {
                self.expire(store, raw);
                self.clear_profile();
                Ok(Value::Null)
            }
            Err(super::account_platform::PlatformError::Failed(_)) => Ok(self
                .profile_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .filter(|(cached, _)| cached == token)
                .map(|(_, profile)| profile.clone())
                .unwrap_or_else(|| json!({ "status": "failed" }))),
        }
    }

    fn clear_profile(&self) {
        *self
            .profile_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn expire(&self, store: &dyn CredentialSource, raw: &str) {
        if store.reveal(CREDENTIAL_KEY).as_deref() == Some(raw) {
            let _ = store.unset(CREDENTIAL_KEY);
            *self
                .attempt
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
    }

    /// Whether a browser sign-in is waiting for its callback or exchanging the code.
    #[must_use]
    pub fn running_tasks(&self) -> Value {
        if self.origin.is_none() {
            return super::account_rpc::no_platform("hasRunningAccountTasks");
        }
        let attempt = self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        json!(attempt.as_ref().is_some_and(Attempt::is_running))
    }

    /// Exchanges a browser callback for a stored grant.
    ///
    /// A mismatched `state` leaves the attempt waiting. A second callback, or one that arrives
    /// after cancel, is gone. The grant is stored only after Platform returns a token.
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
            Err(()) => {
                self.finish("failed", Some("protocol"));
                return failure_page(&pending);
            }
        };
        let exchanged = match request_exchange(&origin, &pending, code, &device).await {
            Ok(value) => value,
            Err(error) => {
                self.finish("failed", Some(error_code(&error)));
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
        ) else {
            self.finish("failed", Some("protocol"));
            return failure_page(&pending);
        };
        let grant = json!({"version": 1, "token": token, "issuer": origin}).to_string();
        if self
            .store
            .set(super::account_rpc::CREDENTIAL_KEY, &grant)
            .is_err()
        {
            self.finish("failed", Some("failed"));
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

    fn claim(&self, code: &str, oauth_state: &str) -> Result<Attempt, CallbackHttp> {
        let mut guard = self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        Ok(attempt.clone())
    }

    fn finish(&self, phase: &'static str, error: Option<&'static str>) {
        let mut guard = self
            .attempt
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(attempt) = guard.as_mut() else {
            return;
        };
        attempt.phase = phase;
        attempt.error_code = error;
        if phase != "exchanging" {
            attempt.verifier.clear();
            attempt.oauth_state.clear();
            attempt.authorize_url = None;
        }
    }

    fn device_id(&self) -> Result<String, ()> {
        if let Some(existing) = self
            .store
            .reveal(DEVICE_KEY)
            .filter(|value| uuid_text(value))
        {
            return Ok(existing);
        }
        let id = uuid_v4().map_err(|_| ())?;
        self.store.set(DEVICE_KEY, &id).map_err(|_| ())?;
        Ok(id)
    }
}

/// Accepts an HTTPS origin, or an HTTP origin only on loopback with an explicit port.
///
/// Userinfo, a path, a query, and a fragment are rejected: an origin is a site, not a request.
#[must_use]
pub fn parse_platform_origin(value: &str) -> Option<String> {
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
        "http" if loopback(&url) && url.port().is_some() => {
            Some(url.origin().ascii_serialization())
        }
        _ => None,
    }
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

async fn request_init(
    origin: &str,
    body: &Value,
    headers: &super::account_platform::HeaderPairs,
) -> Result<Value, RemoteError> {
    request_platform(origin, "auth_init", body, headers).await
}

async fn request_exchange(
    origin: &str,
    pending: &Attempt,
    code: &str,
    device: &str,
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
            "os_version": std::env::consts::OS,
        }),
        &pending.client_headers,
    )
    .await
}

async fn request_platform(
    origin: &str,
    method: &str,
    body: &Value,
    headers: &super::account_platform::HeaderPairs,
) -> Result<Value, RemoteError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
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

fn authorize_url(init: &Value, origin: &str) -> Result<String, RemoteError> {
    let raw = init
        .get("authorize_url")
        .and_then(Value::as_str)
        .ok_or_else(|| failed("protocol"))?;
    let url = reqwest::Url::parse(raw).map_err(|_| failed("protocol"))?;
    let expected = reqwest::Url::parse(origin).map_err(|_| failed("protocol"))?;
    if url.origin() != expected.origin()
        || url.path() != "/dsh/authorize"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(failed("protocol"));
    }
    if init
        .get("authorize_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .is_empty()
    {
        return Err(failed("protocol"));
    }
    Ok(url.to_string())
}

fn failed(code: &str) -> RemoteError {
    RemoteError::Failed(format!("account sign-in failed: {code}"))
}

fn error_code(error: &RemoteError) -> &'static str {
    let RemoteError::Failed(message) = error else {
        return "failed";
    };
    match message.as_str() {
        "account sign-in failed: network" => "network",
        "account sign-in failed: protocol" => "protocol",
        "account sign-in failed: no-response" => "no-response",
        _ => "failed",
    }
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
    CallbackHttp {
        status: 200,
        headers: vec![
            ("content-type", "text/html; charset=utf-8".to_owned()),
            ("cache-control", "no-store".to_owned()),
            ("referrer-policy", "no-referrer".to_owned()),
        ],
        body: format!("<!doctype html><html><meta charset=\"utf-8\"><title>{message}</title><body><p>{message}</p></body></html>").into_bytes(),
    }
}

fn completion_url(raw: Option<&str>, origin: &str, login_source: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw?).ok()?;
    let expected = reqwest::Url::parse(origin).ok()?;
    if url.origin() != expected.origin()
        || url.path() != "/dsh/authorized"
        || url.fragment().is_some()
    {
        return None;
    }
    let mut next = url;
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

static PROCESS: std::sync::OnceLock<std::sync::Arc<Hub>> = std::sync::OnceLock::new();

/// Keeps the hub that `girder serve` should answer `/oauth/callback` with.
pub fn publish(hub: std::sync::Arc<Hub>) {
    let _ = PROCESS.set(hub);
}

/// Answers `GET /oauth/callback`. A missing hub is 404; a repeated parameter is 400.
pub async fn http_callback(query: &str) -> CallbackHttp {
    let Some((code, state)) = callback_query(query) else {
        return callback_status(400);
    };
    let Some(hub) = PROCESS.get() else {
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
        let hub = Hub::new(
            Some(origin),
            Arc::clone(&store) as Arc<dyn CredentialSource>,
        );
        assert_eq!(hub.running_tasks(), false);
        assert_eq!(
            Hub::new(None, store.clone()).running_tasks()["code"],
            "no_platform"
        );
        let started = hub
            .start(
                store.as_ref(),
                &json!({"callbackOrigin": "http://127.0.0.1:9", "client": {"locale": "en"}}),
            )
            .await
            .expect("init");
        assert_eq!(started["attempt"]["phase"], "waiting-browser");
        assert_eq!(hub.running_tasks(), true);
        let body = captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let init: Value = serde_json::from_str(&body).expect("init body");
        let oauth_state = init["state"].as_str().expect("state").to_owned();
        let rejected = hub.complete("one-code", "not-the-state").await;
        assert_eq!(rejected.status, 400);
        assert!(!store.describe(CREDENTIAL_KEY).configured);
        let (accepted, ()) = tokio::join!(hub.complete("one-code", &oauth_state), async {
            exchanging.await.expect("exchange reached the platform");
            assert_eq!(hub.running_tasks(), true);
            let joined = hub.start(store.as_ref(), &json!({})).await.expect("join");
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
        assert!(store.describe(CREDENTIAL_KEY).configured);
        assert_eq!(hub.running_tasks(), false);
        let grant = store.reveal(CREDENTIAL_KEY).expect("grant");
        assert!(grant.contains("\"version\":1"));
        assert!(grant.contains("tok_visible"));
        let snapshot = hub.state(store.as_ref()).to_string();
        assert!(snapshot.contains("credential-stored"));
        assert!(!snapshot.contains("tok_visible"));
        assert!(!snapshot.contains(&oauth_state));
        let replay = hub.complete("one-code", &oauth_state).await;
        assert_eq!(replay.status, 410);
    }
}
