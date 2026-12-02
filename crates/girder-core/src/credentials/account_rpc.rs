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
//! The rest answer a structured refusal naming what is missing, which is the honest option twice over:
//!
//! - **A Platform read** (`getProfile`, `getBalance`, …) needs an endpoint this build has no
//!   configured URL or token exchange for. Answering `null` -- which is what upstream returns when
//!   signed out -- would tell a client "you are not signed in" when the truth is "this deployment
//!   cannot ask".
//! - **A sign-in flow** (`startSignIn`) needs the PKCE exchange upstream performs against the Platform
//!   origin. This build has the *shape* of an attempt but no origin to exchange with. The official
//!   sign-in dialog only paints a failure when the RPC rejects, so this method returns
//!   [`RemoteError::Failed`] whose message names `no_platform`. A successful body would be read as an
//!   attempt and the dialog would return to "Get started" with no error. The other nine methods still
//!   answer the structured `no_platform` body.
//!
//! The distinction matters because the two are indistinguishable to a client that only sees `null`:
//! one means "ask the user to sign in", the other means "signing in here will not help".

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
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
fn no_platform(method: &str) -> Value {
    json!({
        "ok": false,
        "code": "no_platform",
        "message": format!(
            "`account.{method}` needs a Platform endpoint; this deployment has none configured"
        ),
    })
}

fn account_state(store: &Arc<dyn CredentialSource>) -> Value {
    let info = store.describe(CREDENTIAL_KEY);
    json!({
        "status": if info.configured { "credential-stored" } else { "signed-out" },
        "attempt": Value::Null,
        "links": links(),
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

/// Registers the twelve `account` methods.
pub fn register_account_methods(
    registry: &mut RemoteRegistry,
    credentials: &Arc<dyn CredentialSource>,
    platform_configured: bool,
) {
    let store = Arc::clone(credentials);
    registry.register(NAMESPACE, "getState", move |_call: RemoteCall| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            // A stored grant is a presence check, not a read of the secret: the store's `describe`
            // answers whether a value exists without returning it, which is what a state snapshot
            // needs and what keeps the token out of a reply.
            Ok(account_state(&store))
        })
    });

    // The Platform-dependent ten. Registered rather than omitted, so a client discovers the
    // refusal from the method rather than from a 404 it would read as a typo.
    for method in NEEDS_PLATFORM {
        let method = (*method).to_owned();
        let configured = platform_configured;
        let wire = method.clone();
        registry.register(NAMESPACE, &wire, move |_call: RemoteCall| {
            let method = method.clone();
            Box::pin(async move {
                if configured {
                    // Configured but not implemented: a deployment that set an endpoint expects these
                    // to work, and saying so is better than a refusal that blames configuration.
                    return Ok(json!({
                        "ok": false,
                        "code": "not_implemented",
                        "message": format!("`account.{method}` is not implemented in this build"),
                    }));
                }
                if method == "startSignIn" {
                    // The official dialog treats a resolved RPC as an attempt. Rejecting here is what
                    // makes it show "Could not sign in" instead of returning to the start screen.
                    return Err(RemoteError::Failed(format!(
                        "no_platform: `account.{method}` needs a Platform endpoint; this deployment has none configured"
                    )));
                }
                Ok(no_platform(&method))
            })
        });
    }

    // Upstream's wire name is `watch`. `watchState` is the TypeScript method name, kept as the same
    // stream so an existing caller still receives the opening snapshot.
    for method in ["watch", "watchState"] {
        let store = Arc::clone(credentials);
        registry.register_stream(NAMESPACE, method, move |open| {
            let store = Arc::clone(&store);
            Box::pin(async move {
                let state = account_state(&store);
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
                                "state": account_state(&store),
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
        register_account_methods(&mut registry, &source, false);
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
        register_account_methods(&mut registry, &source, false);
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
        register_account_methods(&mut registry, &source, false);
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
        register_account_methods(&mut registry, &source, false);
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
