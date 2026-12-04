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
//! `startSignIn` posts the PKCE challenge and returns the browser authorize URL. With no origin it
//! returns [`RemoteError::Failed`] naming `no_platform`: the official dialog only paints a failure
//! when the RPC rejects. A resolved body would be read as an attempt and the dialog would return
//! to "Get started". `signOut` removes the local grant and posts `auth-api/v0/users/logout`; a
//! remote failure does not put the grant back.

use std::sync::Arc;

use serde_json::{Value, json};

pub use super::account_signin::{CallbackHttp, http_callback, parse_platform_origin};
use crate::api::remote::{RemoteCall, RemoteRegistry};

use crate::credentials::account::CredentialSource;

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "account";

/// The credential reference a stored grant lives under.
///
/// Upstream's `KEY`. One name because a deployment stores one account: a client with two would need
/// two roots, not two references.
pub const CREDENTIAL_KEY: &str = super::account::DEEPSEEK_ACCOUNT_REFERENCE;

/// The origin the usage links point at.
///
/// Upstream derives these from its configured origin. Here it is the Platform's public site, which
/// is where a person checks usage regardless of which deployment they signed in through.
pub const ORIGIN: &str = "https://platform.deepseek.com";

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

/// The usage links every state carries.
///
/// A function rather than two inline `format!` calls because the two must agree on the origin: a
/// usage link pointing somewhere the top-up link does not is a client that sends a person to two
/// different sites.
#[must_use]
pub fn links() -> Value {
    json!({
        "usageUrl": format!("{ORIGIN}/usage"),
        "topUpUrl": format!("{ORIGIN}/top_up"),
    })
}

/// Deployment headers and the client platform sent with Platform requests.
pub struct AccountTransport {
    /// Headers configured for this deployment. Client identity headers replace matching names.
    pub headers: Vec<(String, String)>,
    /// `web`, `desktop-win`, or `desktop-mac`.
    pub client_platform: String,
}

impl Default for AccountTransport {
    fn default() -> Self {
        Self {
            headers: Vec::new(),
            client_platform: "web".to_owned(),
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
        headers,
        client_platform: super::account_platform::client_platform_name(client.unwrap_or(""))
            .to_owned(),
    }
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
        transport.headers,
        transport.client_platform,
    ));
    super::account_signin::publish(Arc::clone(&hub));
    let store = Arc::clone(credentials);
    let state_hub = Arc::clone(&hub);
    registry.register(NAMESPACE, "getState", move |_call: RemoteCall| {
        let store = Arc::clone(&store);
        let hub = Arc::clone(&state_hub);
        Box::pin(async move {
            // A stored grant is a presence check, not a read of the secret: the store's `describe`
            // answers whether a value exists without returning it, which is what a state snapshot
            // needs and what keeps the token out of a reply.
            Ok(hub.state(store.as_ref()))
        })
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

    // Upstream's wire name is `watch`. `watchState` is the TypeScript method name, kept as the same
    // stream so an existing caller still receives the opening snapshot.
    for method in ["watch", "watchState"] {
        let store = Arc::clone(credentials);
        let hub = Arc::clone(&hub);
        registry.register_stream(NAMESPACE, method, move |open| {
            let store = Arc::clone(&store);
            let hub = Arc::clone(&hub);
            Box::pin(async move {
                let state = hub.state(store.as_ref());
                if !open.push(json!({ "type": "snapshot", "state": state })) {
                    return;
                }
                let mut revision = store.revision();
                let wake = store.revision_wake();
                let mut uplink_open = true;
                loop {
                    let changed = if let Some(wake) = wake.as_ref() {
                        let notified = wake.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        if store.revision() != revision {
                            true
                        } else {
                            tokio::select! {
                                () = open.cancel.cancelled() => return,
                                incoming = open.uplink.recv(), if uplink_open => {
                                    match incoming {
                                        Ok(Some(_)) => {}
                                        Ok(None) => uplink_open = false,
                                        Err(_) => return,
                                    }
                                    false
                                }
                                () = notified => true,
                            }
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
                                false
                            }
                            () = tokio::time::sleep(std::time::Duration::from_millis(50)) => true,
                        }
                    };
                    if changed {
                        let current = store.revision();
                        if current != revision {
                            revision = current;
                            if !open.push(json!({
                                "type": "snapshot",
                                "state": hub.state(store.as_ref()),
                            })) {
                                return;
                            }
                        }
                    }
                }
            })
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

    // `hasRunningAccountTasks` answers false rather than refusing: no sign-in attempt this build
    // runs can be in flight, so "no tasks" is a fact rather than a gap.
    registry.register(
        NAMESPACE,
        "hasRunningAccountTasks",
        move |_call: RemoteCall| Box::pin(async move { Ok(json!({ "running": false })) }),
    );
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
                if !open.push(Value::String("session-expired".to_owned())) {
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
    use crate::credentials::account::MemoryCredentialSource;

    #[test]
    fn the_links_agree_on_their_origin() {
        // A usage link pointing somewhere the top-up link does not is a client that sends a person
        // to two different sites.
        let links = links();
        let usage = links["usageUrl"].as_str().expect("usage");
        let top_up = links["topUpUrl"].as_str().expect("top up");
        assert!(usage.starts_with(ORIGIN), "{usage}");
        assert!(top_up.starts_with(ORIGIN), "{top_up}");
    }

    #[test]
    fn a_stored_credential_reads_as_stored() {
        let store = MemoryCredentialSource::new();
        store.set(CREDENTIAL_KEY, "token").expect("set");
        let info = store.describe(CREDENTIAL_KEY);
        assert!(info.configured);
    }

    #[test]
    fn an_empty_store_reads_as_signed_out() {
        let store = MemoryCredentialSource::new();
        assert!(!store.describe(CREDENTIAL_KEY).configured);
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
        store.set(CREDENTIAL_KEY, "token").expect("set");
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

        store.set(CREDENTIAL_KEY, "token").expect("set");
        let second = tokio::time::timeout(std::time::Duration::from_secs(1), frames.recv())
            .await
            .expect("updated snapshot")
            .expect("stream")
            .expect("ok");
        assert_eq!(second["state"]["status"], "credential-stored");
        cancel.cancel();
        let _ = running.await;
    }

    #[tokio::test]
    async fn watch_expiry_emits_when_the_account_credential_is_removed() {
        use crate::api::extra::UplinkInbox;
        use crate::api::remote::{RemoteCall, StreamOpen};

        use std::sync::Arc;

        let store = Arc::new(MemoryCredentialSource::new());
        store.set(CREDENTIAL_KEY, "token").expect("set");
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
        store.unset(CREDENTIAL_KEY).expect("removed");
        let frame = tokio::time::timeout(std::time::Duration::from_secs(1), frames.recv())
            .await
            .expect("expiry")
            .expect("stream")
            .expect("ok");
        assert_eq!(frame, "session-expired");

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
        assert_eq!(started["attempt"]["phase"], "waiting-browser");
        assert!(
            started["attempt"]["authorizeUrl"]
                .as_str()
                .unwrap_or("")
                .contains("/dsh/authorize")
        );
        let id = started["attempt"]["id"].as_str().expect("id").to_owned();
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
        let grant = serde_json::json!({"version": 1, "token": token, "issuer": origin}).to_string();
        store.set(CREDENTIAL_KEY, &grant).expect("grant");
        let source: Arc<dyn CredentialSource> = store.clone();
        let mut registry = RemoteRegistry::new();
        register_account_methods(&mut registry, &source, Some(origin));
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
        assert!(!store.describe(CREDENTIAL_KEY).configured);
        let traffic = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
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
        store.set(CREDENTIAL_KEY, "tok_visible").expect("token");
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
        assert!(!store.describe(CREDENTIAL_KEY).configured);

        let foreign = serde_json::json!({"version": 1, "token": "tok_visible", "issuer": "https://other.example"}).to_string();
        store.set(CREDENTIAL_KEY, &foreign).expect("foreign");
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
        assert!(store.describe(CREDENTIAL_KEY).configured);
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
        store
            .set(
                CREDENTIAL_KEY,
                &serde_json::json!({"version": 1, "token": "tok_visible", "issuer": origin})
                    .to_string(),
            )
            .expect("grant");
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
        let traffic = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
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
}
