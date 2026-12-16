//! `account.*`: what a client needs to know about the signed-in user.
//!
//! # What upstream has
//!
//! `packages/credentials/deepseek-account/src/index.ts` marks twelve methods across three kinds:
//!
//! | Kind | Methods | Needs |
//! | --- | --- | --- |
//! | Local | `getState`, `startSignIn`, `cancelSignIn`, `signOut`, `hasRunningAccountTasks` | A credential store |
//! | Remote reads | `getProfile`, `getBalance`, `getNotifications`, `getNotificationContent`, `reportNotificationEvent` | A Platform endpoint |
//! | Streams | `watchState`, `watch` | Both, plus a carrier |
//!
//! # What this port serves, and what it refuses
//!
//! `getState` is answered from the credential store: whether a grant is stored, and the usage links.
//! With `GIRDER_PLATFORM_ORIGIN` set, profile, balance, notification, and sign-out calls use the
//! stored grant. A signed-out read returns `null`, which is upstream's "not signed in". Without an
//! origin those methods return `no_platform` instead, because `null` would tell the client to sign
//! in on a deployment where signing in cannot succeed.
//!
//! `startSignIn` publishes an `initializing` attempt and returns immediately. `auth_init` then moves
//! it to `waiting-browser` or `failed`. With no origin it
//! returns [`RemoteError::Failed`] naming `no_platform`: the official dialog only paints a failure
//! when the RPC rejects. A resolved body would be read as an attempt and the dialog would return
//! to "Get started". `signOut` removes the local grant and posts `auth-api/v0/users/logout`; a
//! remote failure does not put the grant back.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

pub use super::account_signin::{
    CallbackHttp, http_callback, parse_configured_origin, parse_inference_origin,
    parse_platform_origin,
};
use crate::api::remote::{RemoteCall, RemoteRegistry};

use crate::credentials::account::{ACCOUNT_GRANT_KEY, CredentialSource};

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "account";

/// Record key of the stored account grant.
///
/// Upstream's `credentialKey('deepseek-account-platform', 'default')`.
pub const CREDENTIAL_KEY: &str = ACCOUNT_GRANT_KEY;

/// The origin the usage links point at when a deployment sets none.
pub const ORIGIN: &str = "https://platform.deepseek.com";

/// Default harness origin for notification HTTP calls.
pub const DEFAULT_HARNESS_ORIGIN: &str = "https://harness.deepseek.com";

/// Default inference origin that may receive an account token.
pub const DEFAULT_INFERENCE_ORIGIN: &str = "https://api.deepseek.com";

/// Every method upstream marks, so a client can see the surface even where it is not served.
pub const METHODS: &[&str] = &[
    "getState",
    "getProfile",
    "getBalance",
    "getNotifications",
    "getNotificationContent",
    "reportNotificationEvent",
    "startSignIn",
    "cancelSignIn",
    "signOut",
    "hasRunningAccountTasks",
    "watchState",
    "watch",
];

/// The methods that need a Platform endpoint rather than the local credential store.
pub const NEEDS_PLATFORM: &[&str] = &[
    "getProfile",
    "getBalance",
    "getNotifications",
    "getNotificationContent",
    "reportNotificationEvent",
    "startSignIn",
    "cancelSignIn",
    "signOut",
];

/// Renders the refusal a Platform-dependent method answers.
///
/// `null` is what upstream answers when signed out, and it is the wrong answer here: a client that
/// read it would show a sign-in prompt for a deployment where signing in cannot succeed.
pub(super) fn no_platform(method: &str) -> Value {
    json!({
        "ok": false,
        "code": "no_platform",
        "message": format!(
            "`account.{method}` needs a Platform endpoint; this deployment has none configured"
        ),
    })
}

/// Usage links for the default public Platform origin.
#[must_use]
pub fn links() -> Value {
    links_for(ORIGIN)
}

/// Usage links for one configured Platform origin.
///
/// A function rather than two inline `format!` calls because the two must agree on the origin: a
/// usage link pointing somewhere the top-up link does not is a client that sends a person to two
/// different sites.
#[must_use]
pub fn links_for(origin: &str) -> Value {
    json!({
        "usageUrl": format!("{origin}/usage"),
        "topUpUrl": format!("{origin}/top_up"),
    })
}

/// Deployment headers, origins, and deadlines for Platform and notification requests.
pub struct AccountTransport {
    /// Host headers for authorization (`auth_init`, `auth_exchange`, logout).
    pub headers: Vec<(String, String)>,
    /// Host headers for profile, balance, and notifications. Starts as a copy of [`Self::headers`].
    pub account_headers: Vec<(String, String)>,
    /// `web`, `desktop-win`, or `desktop-mac`.
    pub client_platform: String,
    /// Notification API origin. `None` selects [`DEFAULT_HARNESS_ORIGIN`].
    pub harness_origin: Option<String>,
    /// Inference origin that may receive the account token. `None` selects [`DEFAULT_INFERENCE_ORIGIN`].
    pub inference_origin: Option<String>,
    /// Rewrite validated browser pages onto the configured Platform origin.
    pub rewrite_browser_origin: bool,
    /// Allow HTTP Platform and harness origins on loopback.
    pub allow_loopback_http: bool,
    /// Upper bound for one local sign-in attempt.
    pub attempt_timeout: Duration,
    /// Deadline for one Platform or notification HTTP call.
    pub request_timeout: Duration,
    /// Deadline for a balance query.
    pub balance_timeout: Duration,
    /// Optional `dist` selector for embedded Platform pages.
    pub embedded_page_dist: String,
    /// Extra logout attempts after the first failure.
    pub logout_max_retries: u32,
    /// Delay before the first logout retry. Later delays double.
    pub logout_retry_delay: Duration,
}

impl Default for AccountTransport {
    fn default() -> Self {
        Self {
            headers: Vec::new(),
            account_headers: Vec::new(),
            client_platform: "web".to_owned(),
            harness_origin: None,
            inference_origin: None,
            rewrite_browser_origin: false,
            allow_loopback_http: false,
            attempt_timeout: Duration::from_millis(600_000),
            request_timeout: Duration::from_millis(30_000),
            balance_timeout: Duration::from_millis(30_000),
            embedded_page_dist: String::new(),
            logout_max_retries: 5,
            logout_retry_delay: Duration::from_secs(1),
        }
    }
}

/// Builds the transport from `GIRDER_PLATFORM_HEADERS`, `GIRDER_PLATFORM_COOKIE`, and
/// `GIRDER_PLATFORM_CLIENT`. An invalid header set is dropped.
#[must_use]
pub fn account_transport(
    headers_json: Option<&str>,
    cookie: Option<&str>,
    client: Option<&str>,
) -> AccountTransport {
    let mut headers = headers_json
        .and_then(super::account_platform::parse_deployment_headers)
        .unwrap_or_default();
    if let Some(cookie) =
        cookie.filter(|value| value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)))
    {
        super::account_platform::merge_cookie(&mut headers, cookie);
    }
    AccountTransport {
        account_headers: headers.clone(),
        headers,
        client_platform: super::account_platform::client_platform_name(client.unwrap_or(""))
            .to_owned(),
        ..AccountTransport::default()
    }
}

/// Reads account deployment settings from the process environment.
///
/// `GIRDER_PLATFORM_ORIGIN` is rejected unless it is HTTPS, or HTTP on loopback when
/// `GIRDER_ALLOW_LOOPBACK_HTTP` is set. Notification calls use `GIRDER_HARNESS_ORIGIN`.
#[must_use]
pub fn account_config_from_env() -> (Option<String>, AccountTransport) {
    let allow_loopback = env_flag("GIRDER_ALLOW_LOOPBACK_HTTP");
    let platform = std::env::var("GIRDER_PLATFORM_ORIGIN")
        .ok()
        .and_then(|value| parse_configured_origin(&value, allow_loopback));
    let mut transport = account_transport(
        std::env::var("GIRDER_PLATFORM_HEADERS").ok().as_deref(),
        std::env::var("GIRDER_PLATFORM_COOKIE").ok().as_deref(),
        std::env::var("GIRDER_PLATFORM_CLIENT").ok().as_deref(),
    );
    if let Some(raw) = std::env::var("GIRDER_ACCOUNT_REQUEST_HEADERS")
        .ok()
        .filter(|value| !value.is_empty())
        && let Some(extra) = super::account_platform::parse_deployment_headers(&raw)
    {
        transport.account_headers = merge_account_headers(&transport.headers, &extra);
    }
    transport.harness_origin = std::env::var("GIRDER_HARNESS_ORIGIN")
        .ok()
        .and_then(|value| parse_configured_origin(&value, allow_loopback));
    transport.inference_origin = std::env::var("GIRDER_INFERENCE_ORIGIN")
        .ok()
        .and_then(|value| parse_inference_origin(&value));
    transport.rewrite_browser_origin = env_flag("GIRDER_REWRITE_BROWSER_ORIGIN");
    transport.allow_loopback_http = allow_loopback;
    transport.attempt_timeout =
        env_bounded_duration("GIRDER_ATTEMPT_TIMEOUT_MS", 600_000, 1, 3_600_000);
    transport.request_timeout =
        env_bounded_duration("GIRDER_REQUEST_TIMEOUT_MS", 30_000, 1, 120_000);
    transport.balance_timeout =
        env_bounded_duration("GIRDER_BALANCE_TIMEOUT_MS", 30_000, 1, 120_000);
    transport.embedded_page_dist = std::env::var("GIRDER_EMBEDDED_PAGE_DIST").unwrap_or_default();
    (platform, transport)
}

fn merge_account_headers(
    base: &[(String, String)],
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut headers = base.to_vec();
    for (name, value) in extra {
        if name.eq_ignore_ascii_case("cookie") {
            super::account_platform::merge_cookie(&mut headers, value);
            continue;
        }
        if let Some(slot) = headers
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            slot.1.clone_from(value);
        } else {
            headers.push((name.clone(), value.clone()));
        }
    }
    headers
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref().map(str::trim),
        Some("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

fn env_bounded_duration(name: &str, default_ms: u64, min: u64, max: u64) -> Duration {
    let millis = std::env::var(name)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|value| (min..=max).contains(value))
        .unwrap_or(default_ms);
    Duration::from_millis(millis)
}

pub use super::account_signin::unpublish;

/// Installs account inference auth for a process that does not serve `account.*`.
///
/// Prompt, ACP, and SDK builds use this so a stored grant can authenticate DeepSeek requests.
pub fn bind_inference_auth(
    store: Arc<dyn CredentialSource>,
    origin: Option<String>,
    transport: AccountTransport,
) {
    let hub = Arc::new(super::account_signin::Hub::with_transport(
        origin,
        Arc::clone(&store),
        transport,
    ));
    super::account_signin::publish(Arc::clone(&hub));
    super::deepseek_auth::install(Arc::new(super::deepseek_auth::DeepSeekAuth::new(
        store,
        Some(hub),
    )));
}

/// Registers the twelve `account` methods.
pub fn register_account_methods(
    registry: &mut RemoteRegistry,
    credentials: &Arc<dyn CredentialSource>,
    platform_origin: Option<String>,
) {
    register_account_methods_with(
        registry,
        credentials,
        platform_origin,
        AccountTransport::default(),
    );
}

/// Registers account methods with deployment headers and a client platform.
pub fn register_account_methods_with(
    registry: &mut RemoteRegistry,
    credentials: &Arc<dyn CredentialSource>,
    platform_origin: Option<String>,
    transport: AccountTransport,
) {
    let hub = Arc::new(super::account_signin::Hub::with_transport(
        platform_origin,
        Arc::clone(credentials),
        transport,
    ));
    super::account_signin::publish(Arc::clone(&hub));
    // Library tests register many hubs in one process. Installing each into the process auth
    // slot would make a parallel DeepSeek request send another test's grant. `girder serve`
    // and the CLI are built without `cfg(test)` and still install. Tests that need the provider
    // to see a hub call `deepseek_auth::scope`.
    #[cfg(not(test))]
    super::deepseek_auth::install(Arc::new(super::deepseek_auth::DeepSeekAuth::new(
        Arc::clone(credentials),
        Some(Arc::clone(&hub)),
    )));
    let store = Arc::clone(credentials);
    let state_hub = Arc::clone(&hub);
    registry.register(NAMESPACE, "getState", move |_call: RemoteCall| {
        let store = Arc::clone(&store);
        let hub = Arc::clone(&state_hub);
        Box::pin(async move { hub.state(store.as_ref()) })
    });

    // The Platform-dependent ten. Registered rather than omitted, so a client discovers the
    // refusal from the method rather than from a 404 it would read as a typo.
    for method in [
        "startSignIn",
        "cancelSignIn",
        "signOut",
        "hasRunningAccountTasks",
    ] {
        let method = (*method).to_owned();
        let hub = Arc::clone(&hub);
        let store = Arc::clone(credentials);
        let wire = method.clone();
        registry.register(NAMESPACE, &wire, move |call: RemoteCall| {
            let method = method.clone();
            let hub = Arc::clone(&hub);
            let store = Arc::clone(&store);
            Box::pin(async move {
                match method.as_str() {
                    "startSignIn" => hub.start(store.as_ref(), &call.args).await,
                    "cancelSignIn" => hub.cancel(store.as_ref(), &call.args).await,
                    "signOut" => hub.sign_out(store.as_ref(), &call.args).await,
                    _ => Ok(hub.running_tasks()),
                }
            })
        });
    }

    for method in NEEDS_PLATFORM {
        if matches!(
            *method,
            "startSignIn" | "cancelSignIn" | "signOut" | "hasRunningAccountTasks"
        ) {
            continue;
        }
        let method = (*method).to_owned();
        let wire = method.clone();
        let hub = Arc::clone(&hub);
        let store = Arc::clone(credentials);
        registry.register(NAMESPACE, &wire, move |call: RemoteCall| {
            let method = method.clone();
            let hub = Arc::clone(&hub);
            let store = Arc::clone(&store);
            Box::pin(async move {
                let store = store.as_ref();
                match method.as_str() {
                    "getProfile" => hub.profile(store, &call.args).await,
                    "getBalance" => hub.balance(store, &call.args).await,
                    "getNotifications" => hub.notifications(store, &call.args).await,
                    "getNotificationContent" => hub.notification_content(store, &call.args).await,
                    _ => hub.report_notification(store, &call.args).await,
                }
            })
        });
    }

    // Upstream's wire name is `watch`.
    for method in ["watch"] {
        let store = Arc::clone(credentials);
        let hub = Arc::clone(&hub);
        registry.register_stream(NAMESPACE, method, move |open| {
            let store = Arc::clone(&store);
            let hub = Arc::clone(&hub);
            // Remote `watch` is upstream `watchState`: identity changes stay off this stream.
            Box::pin(async move { watch_account(open, store, hub, false).await })
        });
        registry.declare(
            NAMESPACE,
            method,
            crate::guard::access::Declaration::read("account"),
        );
    }

    // Expiry has no replay: the stream emits `session-expired` only for a removal that happens
    // after it opens. Removing the account credential is that signal in this build.
    let expiry = Arc::clone(credentials);
    registry.register_stream(NAMESPACE, "watchExpiry", move |open| {
        let store = Arc::clone(&expiry);
        Box::pin(async move { watch_expiry(open, store).await })
    });
    registry.declare(
        NAMESPACE,
        "watchExpiry",
        crate::guard::access::Declaration::read("account"),
    );
}

/// Host-side account watch.
///
/// `include_identity` also emits a `snapshot` when the cached profile id appears or changes, which
/// is upstream `watch(signal, true)`. Remote `account.watch` keeps this false, matching
/// `watchState`. The frame type stays `snapshot` or `credentials-changed`; upstream's
/// `AccountUpdate` has no `identity` variant. A credential change still wins when both land together.
pub struct AccountWatch {
    cancel: tokio_util::sync::CancellationToken,
    frames: tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
}

impl AccountWatch {
    /// Stops the watch task.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The next frame, or `None` after cancel once the task has exited.
    pub async fn recv(&mut self) -> Option<serde_json::Value> {
        self.frames.recv().await
    }
}

/// Subscribes to account updates on the host. See [`AccountWatch`].
#[must_use]
pub fn subscribe_account_watch(
    store: Arc<dyn CredentialSource>,
    hub: Arc<super::account_signin::Hub>,
    include_identity: bool,
) -> AccountWatch {
    let cancel = tokio_util::sync::CancellationToken::new();
    let (sender, frames) = tokio::sync::mpsc::unbounded_channel();
    let task_cancel = cancel.clone();
    tokio::spawn(async move {
        drive_watch(
            store,
            hub,
            include_identity,
            task_cancel,
            None,
            move |frame| sender.send(frame).is_ok(),
        )
        .await;
    });
    AccountWatch { cancel, frames }
}

async fn watch_account(
    open: crate::api::remote::StreamOpen,
    store: Arc<dyn CredentialSource>,
    hub: Arc<super::account_signin::Hub>,
    include_identity: bool,
) {
    let cancel = open.cancel.clone();
    drive_watch(store, hub, include_identity, cancel, Some(open), |_| true).await;
}

async fn drive_watch(
    store: Arc<dyn CredentialSource>,
    hub: Arc<super::account_signin::Hub>,
    include_identity: bool,
    cancel: tokio_util::sync::CancellationToken,
    mut open: Option<crate::api::remote::StreamOpen>,
    mut host_push: impl FnMut(Value) -> bool,
) {
    let Ok(state) = hub.state(store.as_ref()) else {
        return;
    };
    if !push_frame(
        &mut open,
        &mut host_push,
        json!({ "type": "snapshot", "state": state }),
    )
    .await
    {
        return;
    }
    let mut grant_rev = store.grant_revision();
    let mut snap = hub.snapshot_generation();
    let mut identity = hub.identity_generation();
    let mut uplink_open = true;
    loop {
        let grant_wake = store.grant_wake();
        let snap_wake = hub.snapshot_wake();
        let identity_wake = include_identity.then(|| hub.identity_wake());
        let idle = grant_wake.is_none() && snap_wake.is_none() && identity_wake.is_none();
        let parked = Arc::new(tokio::sync::Notify::new());
        let grant_wait = grant_wake.unwrap_or_else(|| Arc::clone(&parked));
        let snap_wait = snap_wake.unwrap_or_else(|| Arc::clone(&parked));
        let identity_wait = identity_wake.unwrap_or_else(|| Arc::clone(&parked));
        let grant_notified = grant_wait.notified();
        let snap_notified = snap_wait.notified();
        let identity_notified = identity_wait.notified();
        tokio::pin!(grant_notified);
        tokio::pin!(snap_notified);
        tokio::pin!(identity_notified);
        grant_notified.as_mut().enable();
        snap_notified.as_mut().enable();
        identity_notified.as_mut().enable();
        if let Some(kind) = take_watch_kind(
            store.as_ref(),
            &hub,
            include_identity,
            &mut grant_rev,
            &mut snap,
            &mut identity,
        ) {
            let Ok(state) = hub.state(store.as_ref()) else {
                return;
            };
            if !push_frame(
                &mut open,
                &mut host_push,
                json!({ "type": kind, "state": state }),
            )
            .await
            {
                return;
            }
            continue;
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            incoming = async {
                match open.as_mut() {
                    Some(open) if uplink_open => open.uplink.recv().await,
                    _ => std::future::pending().await,
                }
            } => {
                match incoming {
                    Ok(Some(_)) => {}
                    Ok(None) => uplink_open = false,
                    Err(_) => return,
                }
            }
            () = &mut grant_notified => {}
            () = &mut snap_notified => {}
            () = &mut identity_notified, if include_identity => {}
            () = tokio::time::sleep(std::time::Duration::from_millis(50)), if idle => {}
        }
    }
}

async fn push_frame(
    open: &mut Option<crate::api::remote::StreamOpen>,
    host_push: &mut impl FnMut(Value) -> bool,
    frame: Value,
) -> bool {
    if let Some(open) = open.as_mut() {
        open.push(frame).await
    } else {
        host_push(frame)
    }
}

/// Credential writes win when an attempt update lands in the same wake.
///
/// An identity change becomes `snapshot` only when `include_identity` is set. Remote watch passes
/// false, so a profile-id change does not emit there.
fn take_watch_kind(
    store: &dyn CredentialSource,
    hub: &super::account_signin::Hub,
    include_identity: bool,
    grant_rev: &mut u64,
    snap: &mut u64,
    identity: &mut u64,
) -> Option<&'static str> {
    let mut kind = None;
    let grant = store.grant_revision();
    if grant != *grant_rev {
        *grant_rev = grant;
        hub.invalidate_profile();
        kind = Some("credentials-changed");
    }
    let generation = hub.snapshot_generation();
    if generation != *snap {
        *snap = generation;
        if kind.is_none() {
            kind = Some("snapshot");
        }
    }
    let identity_generation = hub.identity_generation();
    if identity_generation != *identity {
        *identity = identity_generation;
        if include_identity && kind.is_none() {
            kind = Some("snapshot");
        }
    }
    kind
}

async fn watch_expiry(open: crate::api::remote::StreamOpen, store: Arc<dyn CredentialSource>) {
    let mut seen = store.expiry_seq();
    let mut uplink_open = true;
    loop {
        let wake = store.expiry_wake();
        if let Some(wake) = wake {
            let notified = wake.notified();
            tokio::pin!(notified);
            let current = store.expiry_seq();
            while seen < current {
                seen = seen.saturating_add(1);
                if !open.push(Value::String("session-expired".to_owned())).await {
                    return;
                }
            }
            tokio::select! {
                () = open.cancel.cancelled() => return,
                incoming = open.uplink.recv(), if uplink_open => {
                    match incoming {
                        Ok(Some(_)) => {}
                        Ok(None) => uplink_open = false,
                        Err(_) => return,
                    }
                }
                () = &mut notified => {}
            }
        } else {
            tokio::select! {
                () = open.cancel.cancelled() => return,
                incoming = open.uplink.recv(), if uplink_open => {
                    match incoming {
                        Ok(Some(_)) => {}
                        Ok(None) => uplink_open = false,
                        Err(_) => return,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::remote::RemoteError;
    use crate::credentials::account::{CredentialRecord, MemoryCredentialSource};

    fn put_grant(store: &MemoryCredentialSource, token: &str, issuer: &str) {
        store
            .write_record(
                CREDENTIAL_KEY,
                &CredentialRecord {
                    kind: "grant".to_owned(),
                    payload: serde_json::json!({
                        "version": 1,
                        "token": token,
                        "issuer": issuer,
                    }),
                },
            )
            .expect("grant record");
    }

    async fn account_phase(registry: &RemoteRegistry, phase: &str) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let state = registry
                .dispatch(
                    NAMESPACE,
                    "getState",
                    RemoteCall {
                        args: serde_json::json!({}),
                        peer: "browser".to_owned(),
                    },
                )
                .await
                .expect("state");
            if state["attempt"]["phase"] == phase || std::time::Instant::now() > deadline {
                return state;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    fn transport_on(origin: &str) -> AccountTransport {
        AccountTransport {
            harness_origin: Some(origin.to_owned()),
            ..AccountTransport::default()
        }
    }

    #[test]
    fn the_links_agree_on_their_origin() {
        // A usage link pointing somewhere the top-up link does not is a client that sends a person
        // to two different sites.
        let links = links();
        let usage = links["usageUrl"].as_str().expect("usage");
        let top_up = links["topUpUrl"].as_str().expect("top up");
        assert!(usage.starts_with(ORIGIN), "{usage}");
        assert!(top_up.starts_with(ORIGIN), "{top_up}");
        let custom = links_for("https://platform.example");
        assert_eq!(custom["usageUrl"], "https://platform.example/usage");
        assert_eq!(custom["topUpUrl"], "https://platform.example/top_up");
    }

    #[test]
    fn a_stored_grant_record_round_trips() {
        let store = MemoryCredentialSource::new();
        put_grant(&store, "tok_visible", ORIGIN);
        let record = store
            .read_record(CREDENTIAL_KEY)
            .expect("read")
            .expect("present");
        assert_eq!(record.kind, "grant");
        assert_eq!(record.payload["token"], "tok_visible");
        assert_eq!(record.payload["issuer"], ORIGIN);
        assert!(!store.describe("DEEPSEEK_API_KEY").configured);
    }

    #[test]
    fn an_empty_store_reads_as_signed_out() {
        let store = MemoryCredentialSource::new();
        assert!(store.read_record(CREDENTIAL_KEY).expect("read").is_none());
    }

    #[test]
    fn a_platform_read_refuses_rather_than_answering_null() {
        // `null` is upstream's "signed out" and the wrong answer here: a client that read it would
        // show a sign-in prompt for a deployment where signing in cannot succeed.
        let refusal = no_platform("getProfile");
        assert_eq!(refusal["code"], "no_platform");
        assert!(refusal.get("ok").is_some());
    }

    #[tokio::test]
    async fn watch_opens_with_the_stored_account_snapshot() {
        use std::sync::Arc;

        use crate::api::extra::UplinkInbox;
        use crate::api::remote::{RemoteCall, StreamOpen};

        let store = Arc::new(MemoryCredentialSource::new());
        put_grant(&store, "tok_visible", ORIGIN);
        let source: Arc<dyn CredentialSource> = store;
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, None);
        let call = RemoteCall {
            args: serde_json::json!({}),
            peer: "browser".to_owned(),
        };
        let handler = registry
            .stream_method(NAMESPACE, "watch", &call)
            .expect("watch is a stream");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (open, mut frames) = StreamOpen::pair(
            call,
            Arc::new(UplinkInbox::new(1024, "account/watch")),
            cancel.clone(),
        );
        let running = tokio::spawn(async move {
            handler(open).await;
        });
        let frame = frames.recv().await.expect("snapshot").expect("ok");
        assert_eq!(frame["type"], "snapshot");
        assert_eq!(frame["state"]["status"], "credential-stored");
        cancel.cancel();
        let _ = running.await;
    }

    #[tokio::test]
    async fn host_watch_emits_a_snapshot_when_profile_identity_changes() {
        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store;
        let hub = Arc::new(crate::credentials::account_signin::Hub::new(
            None,
            source.clone(),
        ));
        let mut host = subscribe_account_watch(source.clone(), Arc::clone(&hub), true);
        let mut remote = subscribe_account_watch(source, Arc::clone(&hub), false);
        assert_eq!(host.recv().await.expect("host")["type"], "snapshot");
        assert_eq!(remote.recv().await.expect("remote")["type"], "snapshot");
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        hub.testing_cache_profile(
            "tok",
            &json!({ "status": "ready", "value": { "id": "user-1" } }),
        );
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), host.recv())
            .await
            .expect("identity wake")
            .expect("frame");
        assert_eq!(frame["type"], "snapshot");
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(200), remote.recv()).await;
        assert!(
            quiet.is_err(),
            "remote watch matches watchState and ignores identity"
        );
        hub.testing_cache_profile(
            "tok",
            &json!({ "status": "ready", "value": { "id": "user-1" } }),
        );
        let repeat = tokio::time::timeout(std::time::Duration::from_millis(200), host.recv()).await;
        assert!(repeat.is_err(), "the same profile id must not wake again");
        host.cancel();
        remote.cancel();
    }

    #[tokio::test]
    async fn watch_replays_a_snapshot_after_the_credential_changes() {
        use crate::api::extra::UplinkInbox;
        use crate::api::remote::{RemoteCall, StreamOpen};

        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, None);
        let call = RemoteCall {
            args: serde_json::json!({}),
            peer: "browser".to_owned(),
        };
        let handler = registry
            .stream_method(NAMESPACE, "watch", &call)
            .expect("watch is a stream");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (open, mut frames) = StreamOpen::pair(
            call,
            Arc::new(UplinkInbox::new(1024, "account/watch")),
            cancel.clone(),
        );
        let running = tokio::spawn(async move {
            handler(open).await;
        });
        let first = frames.recv().await.expect("snapshot").expect("ok");
        assert_eq!(first["state"]["status"], "signed-out");

        put_grant(&store, "tok_visible", ORIGIN);
        let second = tokio::time::timeout(std::time::Duration::from_secs(1), frames.recv())
            .await
            .expect("updated snapshot")
            .expect("stream")
            .expect("ok");
        assert_eq!(second["type"], "credentials-changed");
        assert_eq!(second["state"]["status"], "credential-stored");
        cancel.cancel();
        let _ = running.await;
    }

    #[tokio::test]
    async fn watch_expiry_stays_quiet_when_the_grant_is_removed_locally() {
        use crate::api::extra::UplinkInbox;
        use crate::api::remote::{RemoteCall, StreamOpen};

        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        put_grant(&store, "tok_visible", ORIGIN);
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, None);
        let call = RemoteCall {
            args: serde_json::json!({}),
            peer: "browser".to_owned(),
        };
        let handler = registry
            .stream_method(NAMESPACE, "watchExpiry", &call)
            .expect("watchExpiry is a stream");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (open, mut frames) = StreamOpen::pair(
            call,
            Arc::new(UplinkInbox::new(1024, "account/watchExpiry")),
            cancel.clone(),
        );
        let running = tokio::spawn(async move {
            handler(open).await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        store.set("OTHER_SECRET", "x").expect("set");
        store.unset("OTHER_SECRET").expect("other");
        store.delete_record(CREDENTIAL_KEY).expect("removed");
        let frame =
            tokio::time::timeout(std::time::Duration::from_millis(200), frames.recv()).await;
        assert!(
            frame.is_err(),
            "removing a grant without a server rejection must not emit session-expired"
        );
        assert_eq!(store.expiry_seq(), 0);

        cancel.cancel();
        let _ = running.await;
    }

    #[tokio::test]
    async fn start_sign_in_rejects_so_the_dialog_can_show_a_failure() {
        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store;
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, None);
        let call = RemoteCall {
            args: serde_json::json!({}),
            peer: "browser".to_owned(),
        };
        let error = registry
            .dispatch(NAMESPACE, "startSignIn", call)
            .await
            .expect_err("startSignIn must reject");
        let RemoteError::Failed(message) = error else {
            panic!("expected Failed, got {error:?}");
        };
        assert!(message.contains("no_platform"), "{message}");

        let profile = registry
            .dispatch(
                NAMESPACE,
                "getProfile",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("profile stays a body");
        assert_eq!(profile["code"], "no_platform");
    }

    #[tokio::test]
    async fn start_sign_in_returns_initializing_and_join_still_validates_callback() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let release = Arc::new(Mutex::new(false));
        let gate = Arc::clone(&release);
        let advertised = origin.clone();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(2)));
            let mut buffer = [0_u8; 2048];
            let _ = Read::read(&mut socket, &mut buffer);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !*gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                if std::time::Instant::now() > deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let payload = format!(
                r#"{{"code":0,"data":{{"biz_code":0,"biz_data":{{"authorize_url":"{advertised}/dsh/authorize?login=1","authorize_id":"auth-held","expires_in":60}}}}}}"#
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = Write::write_all(&mut socket, response.as_bytes());
        });
        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store;
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, Some(origin));
        let started = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({
                        "callbackOrigin": "http://127.0.0.1:9",
                        "loginSource": "web"
                    }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("start");
        assert_eq!(started["attempt"]["phase"], "initializing");
        assert!(started["attempt"].get("authorizeUrl").is_none());
        let id = started["attempt"]["id"].as_str().expect("id");
        // Upstream validates callbackOrigin before joining; a bad origin must not join.
        let bad = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({ "callbackOrigin": "not a url" }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect_err("join still validates callbackOrigin");
        assert!(matches!(bad, RemoteError::Failed(_)), "{bad:?}");
        let joined = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({
                        "callbackOrigin": "http://127.0.0.1:9",
                        "loginSource": "web"
                    }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("valid join");
        assert_eq!(joined["attempt"]["id"], id);
        assert_eq!(joined["attempt"]["phase"], "initializing");
        *release
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        let ready = account_phase(&registry, "waiting-browser").await;
        assert_eq!(ready["attempt"]["phase"], "waiting-browser");
        assert!(
            ready["attempt"]["authorizeUrl"]
                .as_str()
                .unwrap_or("")
                .contains("/dsh/authorize")
        );
    }

    #[tokio::test]
    async fn start_sign_in_returns_the_platform_authorize_url() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let origin = format!("http://127.0.0.1:{port}");
        let payload = serde_json::json!({
            "code": 0,
            "data": {
                "biz_code": 0,
                "biz_data": {
                    "authorize_url": format!("{origin}/dsh/authorize?login=1"),
                    "authorize_id": "auth-1",
                    "expires_in": 60
                }
            }
        })
        .to_string();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            let mut buffer = [0_u8; 8192];
            let _ = std::io::Read::read(&mut socket, &mut buffer);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = std::io::Write::write_all(&mut socket, header.as_bytes());
            let _ = std::io::Write::write_all(&mut socket, payload.as_bytes());
        });
        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store;
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, Some(origin));
        let started = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({
                        "client": { "locale": "zh" },
                        "callbackOrigin": "http://127.0.0.1:9",
                        "loginSource": "web"
                    }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("sign-in starts");
        assert_eq!(started["status"], "signed-out");
        let id = started["attempt"]["id"].as_str().expect("id").to_owned();
        let started = account_phase(&registry, "waiting-browser").await;
        assert_eq!(started["attempt"]["phase"], "waiting-browser");
        assert!(
            started["attempt"]["authorizeUrl"]
                .as_str()
                .unwrap_or("")
                .contains("/dsh/authorize")
        );
        let joined = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({
                        "callbackOrigin": "http://127.0.0.1:9",
                        "loginSource": "web"
                    }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("joins the waiting attempt");
        assert_eq!(joined["attempt"]["id"], id);
        let cancelled = registry
            .dispatch(
                NAMESPACE,
                "cancelSignIn",
                RemoteCall {
                    args: serde_json::json!({ "attemptId": id }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("cancel");
        assert_eq!(cancelled["attempt"]["phase"], "cancelled");
        assert!(cancelled["attempt"].get("authorizeUrl").is_none());
    }

    #[tokio::test]
    async fn platform_reads_use_the_grant_and_sign_out_revokes_it() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let token = "tok_visible";
        std::thread::spawn(move || {
            for _ in 0..6 {
                let Ok((mut socket, _)) = listener.accept() else {
                    break;
                };
                let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let request = loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break String::new(),
                        Ok(count) => {
                            bytes.extend_from_slice(&chunk[..count]);
                            if let Some(split) =
                                bytes.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                let header = String::from_utf8_lossy(&bytes[..split]).to_string();
                                let length = header
                                    .lines()
                                    .find_map(|line| {
                                        line.split_once(':').and_then(|(name, value)| {
                                            name.eq_ignore_ascii_case("content-length")
                                                .then(|| value.trim().parse::<usize>().ok())
                                                .flatten()
                                        })
                                    })
                                    .unwrap_or(0);
                                if bytes.len() >= split + 4 + length {
                                    break format!(
                                        "{header}\r\n\r\n{}",
                                        String::from_utf8_lossy(
                                            &bytes[split + 4..split + 4 + length]
                                        )
                                    );
                                }
                            }
                        }
                    }
                };
                recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request.clone());
                if request.contains("POST /auth-api/v0/users/logout") {
                    continue;
                }
                let payload = if request.contains("GET /auth-api/v0/users/current") {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"id":"user-1","email":"a***@example.com","id_profile":{"name":"Ada","picture":""}}}}"#
                } else if request.contains("GET /api/v0/users/get_user_summary") {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"normal_wallets":[{"currency":"USD","balance":"1.50"}],"bonus_wallets":[{"currency":"CNY","balance":"0E-16"}]}}}"#
                } else if request.contains("GET /api/v0/users/notifications/list") {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"next_poll_after":300,"notifications":[{"id":"n1","created_at":"2026-10-21T08:00:00Z","display_until":null,"title":"Hi","body":"There","actions":[]},{"id":1}]}}}"#
                } else if request.contains("GET /api/v0/users/notifications/content") {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"id":"n1","created_at":"2026-10-21T08:00:00.5Z","display_until":"2026-12-01T00:00:00+08:00","title":"Hi","body":"There","actions":[{"label":"Open","style":"primary","target":{"type":"app_route","name":"account"}}]}}}"#
                } else {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"acked":true}}}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        let store = Arc::new(MemoryCredentialSource::new());
        put_grant(&store, token, &origin);
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods_with(
            &mut registry,
            &source,
            Some(origin.clone()),
            transport_on(&origin),
        );
        let client = serde_json::json!({"version": "1.2.3", "locale": "zh-CN", "timezoneOffsetSeconds": 28800});
        let profile = registry
            .dispatch(
                NAMESPACE,
                "getProfile",
                RemoteCall {
                    args: serde_json::json!({"0": client}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("profile");
        assert_eq!(profile["status"], "ready");
        assert_eq!(profile["value"]["name"], "Ada");
        assert!(profile["value"]["avatarUrl"].is_null());
        assert!(!profile.to_string().contains(token));
        let balance = registry
            .dispatch(NAMESPACE, "getBalance", RemoteCall { args: serde_json::json!({"client": {"locale": "en", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("balance");
        assert_eq!(balance["value"][0]["balance"], "1.50");
        assert_eq!(balance["bonusWallets"][0]["balance"], "0E-16");
        let notes = registry
            .dispatch(NAMESPACE, "getNotifications", RemoteCall { args: serde_json::json!({"0": {"locale": "zh", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("notes");
        assert_eq!(notes["nextPollAfterSeconds"], 300);
        assert_eq!(notes["notifications"].as_array().expect("list").len(), 1);
        let content = registry
            .dispatch(NAMESPACE, "getNotificationContent", RemoteCall { args: serde_json::json!({"0": "n1", "1": {"locale": "en", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("content");
        assert_eq!(content["id"], "n1");
        assert_eq!(content["actions"][0]["target"]["name"], "account");
        let reported = registry
            .dispatch(NAMESPACE, "reportNotificationEvent", RemoteCall { args: serde_json::json!({"0": "n1", "1": "displayed", "2": {"locale": "en", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("event");
        assert_eq!(reported, true);
        let signed_out = registry
            .dispatch(NAMESPACE, "signOut", RemoteCall { args: serde_json::json!({"0": {"locale": "en", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("sign out");
        assert_eq!(signed_out["status"], "signed-out");
        assert!(!signed_out.to_string().contains(token));
        assert!(store.read_record(CREDENTIAL_KEY).expect("read").is_none());
        assert_eq!(store.expiry_seq(), 0);
        let started = std::time::Instant::now();
        let traffic = loop {
            let traffic = seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if traffic
                .iter()
                .any(|item| item.contains("POST /auth-api/v0/users/logout"))
                || started.elapsed() > std::time::Duration::from_secs(2)
            {
                break traffic;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert!(
            traffic
                .iter()
                .any(|item| item.contains("GET /auth-api/v0/users/current")
                    && item.contains("x-dsh-auth-token: tok_visible")
                    && item.contains("x-client-locale: zh_CN"))
        );
        assert!(
            traffic
                .iter()
                .any(|item| item.contains("POST /auth-api/v0/users/logout")
                    && item.contains("x-dsh-auth-token: tok_visible"))
        );
        assert!(
            traffic
                .iter()
                .any(|item| item.contains("\"notification_id\":\"n1\"")
                    && item.contains("\"type\":\"displayed\""))
        );
    }

    #[tokio::test]
    async fn an_expired_grant_is_removed_and_a_bad_issuer_is_kept() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let Ok((mut socket, _)) = listener.accept() else {
                return;
            };
            let _ = std::io::Read::read(&mut socket, &mut [0_u8; 2048]);
            let body = "{\"code\":40003}";
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = std::io::Write::write_all(&mut socket, response.as_bytes());
        });
        let store = Arc::new(MemoryCredentialSource::new());
        put_grant(&store, "tok_visible", &origin);
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, Some(origin.clone()));
        let profile = registry
            .dispatch(
                NAMESPACE,
                "getProfile",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("expired");
        assert!(profile.is_null());
        assert!(store.read_record(CREDENTIAL_KEY).expect("read").is_none());
        assert_eq!(store.expiry_seq(), 1);

        put_grant(&store, "tok_visible", "https://other.example");
        let error = registry
            .dispatch(
                NAMESPACE,
                "getBalance",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect_err("issuer");
        let RemoteError::Failed(message) = error else {
            panic!("expected Failed");
        };
        assert!(message.contains("protocol"), "{message}");
        assert!(store.read_record(CREDENTIAL_KEY).expect("read").is_some());
    }

    #[tokio::test]
    async fn cancel_posts_auth_cancel_and_a_failed_refresh_keeps_the_profile() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let origin = format!("http://{}", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = Arc::clone(&seen);
        let advertised = origin.clone();
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut socket, _)) = listener.accept() else {
                    break;
                };
                let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 4096];
                let request = loop {
                    match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break String::from_utf8_lossy(&bytes).to_string(),
                        Ok(count) => {
                            bytes.extend_from_slice(&chunk[..count]);
                            if let Some(split) =
                                bytes.windows(4).position(|window| window == b"\r\n\r\n")
                            {
                                let header = String::from_utf8_lossy(&bytes[..split]);
                                let length = header
                                    .lines()
                                    .find_map(|line| {
                                        line.split_once(':').and_then(|(name, value)| {
                                            name.eq_ignore_ascii_case("content-length")
                                                .then(|| value.trim().parse::<usize>().ok())
                                                .flatten()
                                        })
                                    })
                                    .unwrap_or(0);
                                if bytes.len() >= split + 4 + length {
                                    break String::from_utf8_lossy(&bytes).to_string();
                                }
                            }
                        }
                    }
                };
                recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request.clone());
                let payload = if request.contains("auth_init") {
                    format!(
                        r#"{{"code":0,"data":{{"biz_code":0,"biz_data":{{"authorize_url":"{advertised}/dsh/authorize?login=1","authorize_id":"aid-1","expires_in":60}}}}}}"#
                    )
                } else if request.contains("auth_cancel") {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{}}}"#.to_owned()
                } else if recorded
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .iter()
                    .filter(|item| item.contains("users/current"))
                    .count()
                    == 1
                {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"id":"user-1","email":"a***@example.com","id_profile":{"name":"Ada","picture":""}}}}"#.to_owned()
                } else {
                    r#"{"code":0,"data":{"biz_code":17,"biz_data":{}}}"#.to_owned()
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes());
            }
        });
        let store = Arc::new(MemoryCredentialSource::new());
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods_with(
            &mut registry,
            &source,
            Some(origin.clone()),
            account_transport(
                Some(r#"{"x-deployment":"gate","x-client-locale":"deployment","cookie":"gate=1"}"#),
                Some("extra=2"),
                Some("darwin"),
            ),
        );
        let started = registry
            .dispatch(
                NAMESPACE,
                "startSignIn",
                RemoteCall {
                    args: serde_json::json!({
                        "0": {"locale": "zh-CN", "version": "1.2.3", "timezoneOffsetSeconds": 28800},
                        "1": "http://127.0.0.1:9",
                        "2": "web"
                    }),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("start");
        let id = started["attempt"]["id"].as_str().expect("id").to_owned();
        let cancelled = registry
            .dispatch(
                NAMESPACE,
                "cancelSignIn",
                RemoteCall {
                    args: serde_json::json!({"0": id}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("cancel");
        assert_eq!(cancelled["attempt"]["phase"], "cancelled");
        put_grant(&store, "tok_visible", &origin);
        let first = registry
            .dispatch(NAMESPACE, "getProfile", RemoteCall { args: serde_json::json!({"0": {"locale": "zh-CN", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("profile");
        assert_eq!(first["value"]["name"], "Ada");
        let second = registry
            .dispatch(NAMESPACE, "getProfile", RemoteCall { args: serde_json::json!({"0": {"locale": "zh-CN", "version": "1.2.3", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("cached");
        assert_eq!(second["value"]["name"], "Ada");
        assert_eq!(second["status"], "ready");
        let started_wait = std::time::Instant::now();
        let traffic = loop {
            let traffic = seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            if traffic.iter().any(|item| item.contains("auth_cancel"))
                || started_wait.elapsed() > std::time::Duration::from_secs(2)
            {
                break traffic;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert!(traffic.iter().any(|item| item.contains("auth_cancel")
            && item.contains("aid-1")
            && item.contains("code_verifier")));
        assert!(
            traffic
                .iter()
                .any(|item| item.contains("x-client-platform: desktop-mac")
                    && item.contains("x-client-locale: zh_CN")
                    && item.contains("cookie: ")
                    && item.contains("gate=1")
                    && item.contains("extra=2")
                    && item.contains("x-deployment: gate"))
        );
        assert!(!second.to_string().contains("tok_visible"));
    }

    #[test]
    fn every_upstream_method_is_named() {
        // A client can see the surface even where it is not served.
        for method in [
            "getState",
            "getProfile",
            "getBalance",
            "getNotifications",
            "getNotificationContent",
            "reportNotificationEvent",
            "startSignIn",
            "cancelSignIn",
            "signOut",
            "hasRunningAccountTasks",
            "watchState",
            "watch",
        ] {
            assert!(METHODS.contains(&method), "`{method}` must be listed");
        }
    }

    #[tokio::test]
    async fn tasks_are_false_without_a_platform_and_a_foreign_issuer_is_scrubbed() {
        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        store
            .set(
                "deepseek-account",
                &serde_json::json!({
                    "version": 1,
                    "token": "tok_visible",
                    "issuer": "https://other.example"
                })
                .to_string(),
            )
            .expect("legacy");
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(
            &mut registry,
            &source,
            Some("https://platform.deepseek.com".to_owned()),
        );
        let tasks = registry
            .dispatch(
                NAMESPACE,
                "hasRunningAccountTasks",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("tasks");
        assert_eq!(tasks, false);
        let state = registry
            .dispatch(
                NAMESPACE,
                "getState",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("state");
        assert_eq!(state["status"], "signed-out");
        assert_eq!(
            state["links"]["usageUrl"],
            "https://platform.deepseek.com/usage"
        );
        assert!(store.read_record(CREDENTIAL_KEY).expect("read").is_none());
        assert!(store.reveal("deepseek-account").is_none());
        assert_eq!(store.expiry_seq(), 0);
    }

    #[tokio::test]
    async fn a_legacy_ref_migrates_into_the_grant_record() {
        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        let issuer = "https://platform.deepseek.com";
        store
            .set(
                "deepseek-account",
                &serde_json::json!({"version": 1, "token": "tok_visible", "issuer": issuer})
                    .to_string(),
            )
            .expect("legacy");
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, Some(issuer.to_owned()));
        let state = registry
            .dispatch(
                NAMESPACE,
                "getState",
                RemoteCall {
                    args: serde_json::json!({}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("state");
        assert_eq!(state["status"], "credential-stored");
        let record = store
            .read_record(CREDENTIAL_KEY)
            .expect("read")
            .expect("migrated");
        assert_eq!(record.payload["token"], "tok_visible");
        assert!(store.reveal("deepseek-account").is_none());
    }

    #[tokio::test]
    async fn notifications_use_the_harness_origin() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let platform = std::net::TcpListener::bind("127.0.0.1:0").expect("platform");
        let harness = std::net::TcpListener::bind("127.0.0.1:0").expect("harness");
        let platform_origin = format!("http://{}", platform.local_addr().expect("addr"));
        let harness_origin = format!("http://{}", harness.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let spawn = |listener: std::net::TcpListener,
                     label: String,
                     seen: Arc<Mutex<Vec<String>>>| {
            std::thread::spawn(move || {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let _ = socket.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                let mut bytes = [0_u8; 2048];
                let _ = socket.read(&mut bytes);
                let request = String::from_utf8_lossy(&bytes).to_string();
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!("{label} {request}"));
                let payload = if label == "platform" {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"id":"user-1","email":"a@example.com"}}}"#
                } else {
                    r#"{"code":0,"data":{"biz_code":0,"biz_data":{"next_poll_after":30,"notifications":[]}}}"#
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = socket.write_all(response.as_bytes());
            });
        };
        spawn(platform, "platform".to_owned(), Arc::clone(&seen));
        spawn(harness, "harness".to_owned(), Arc::clone(&seen));
        let store = Arc::new(MemoryCredentialSource::new());
        put_grant(&store, "tok_visible", &platform_origin);
        let source: Arc<dyn CredentialSource> = store;
        let mut registry = RemoteRegistry::new();
        register_account_methods_with(
            &mut registry,
            &source,
            Some(platform_origin),
            AccountTransport {
                harness_origin: Some(harness_origin),
                ..AccountTransport::default()
            },
        );
        let client =
            serde_json::json!({"version": "1.2.3", "locale": "en", "timezoneOffsetSeconds": 0});
        let _profile = registry
            .dispatch(
                NAMESPACE,
                "getProfile",
                RemoteCall {
                    args: serde_json::json!({"0": client}),
                    peer: "browser".to_owned(),
                },
            )
            .await
            .expect("profile");
        let notes = registry
            .dispatch(NAMESPACE, "getNotifications", RemoteCall { args: serde_json::json!({"0": {"version": "1.2.3", "locale": "en", "timezoneOffsetSeconds": 0}}), peer: "browser".to_owned() })
            .await
            .expect("notes");
        assert_eq!(notes["nextPollAfterSeconds"], 30);
        let traffic = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert!(traffic.iter().any(
            |item| item.starts_with("platform") && item.contains("/auth-api/v0/users/current")
        ));
        assert!(
            traffic.iter().any(|item| item.starts_with("harness")
                && item.contains("/api/v0/users/notifications/list"))
        );
    }
}
