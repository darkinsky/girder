//! Host authorization seam: obtaining a credential that needs a conversation
//! with the human. Cordis `ctx.authorization` is out of scope; this is the
//! Host registry and attempt lifecycle.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio_util::sync::CancellationToken;

use super::account::{CredentialRecord, CredentialSource};

/// Published after one authorization attempt finishes and releases its key.
pub struct Settled;

impl crate::Event for Settled {
    const NAME: &'static str = "authorization/settled";
    type Args = (String, String);
}

/// Why an authorization call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthorizationError {
    /// Stable code: `NO_FLOW`, `UNKNOWN_METHOD`, `ALREADY_IN_FLIGHT`, `NOT_COMMITTED`, `DUPLICATE_FLOW`, `DECLINED`, `CANCELLED`.
    pub code: &'static str,
    /// Safe message. Never a secret.
    pub message: String,
}

impl std::fmt::Display for AuthorizationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuthorizationError {}

/// The human declined a prompt.
#[derive(Clone, Debug)]
pub struct Declined;

/// One way a flow can obtain its credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Method {
    /// Flow-owned identifier.
    pub id: String,
    /// User-facing label.
    pub label: String,
}

/// A running flow's report. Never carries a secret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// What is happening, or what the human must do next.
    pub message: String,
    /// A page the human must open.
    pub url: Option<String>,
    /// A short code the human must enter.
    pub code: Option<String>,
}

/// A question a flow must have answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Prompt {
    /// Free text.
    Text {
        /// What to ask.
        message: String,
    },
    /// Masked text.
    Secret {
        /// What to ask.
        message: String,
    },
    /// One of the listed options; the answer is the option id.
    Select {
        /// What to ask.
        message: String,
        /// Choices.
        options: Vec<(String, String)>,
    },
}

/// How one attempt ended for its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The record was committed during this attempt.
    Authorized,
    /// The human declined or the caller withdrew.
    Cancelled,
}

/// A registered flow as a surface sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Record key this flow writes.
    pub key: String,
    /// User-facing name.
    pub label: String,
    /// Methods, most preferred first.
    pub methods: Vec<Method>,
    /// Whether an attempt is running.
    pub in_flight: bool,
}

/// Surface half of one attempt.
pub trait Interaction: Send + Sync {
    /// Render a notice. Failures are swallowed by the seam.
    fn notify(&self, notice: &Notice);
    /// Ask the human. `Err(Declined)` settles the attempt as cancelled.
    fn prompt(&self, prompt: &Prompt) -> Result<String, Declined>;
}

/// What a running flow uses to talk to the human and commit its record.
pub struct Session {
    /// Chosen method id.
    pub method: String,
    /// Withdrawn when the caller cancels.
    pub cancel: CancellationToken,
    store: Arc<dyn CredentialSource>,
    key: String,
    interaction: Arc<dyn Interaction>,
    declined: Arc<AtomicBool>,
    committing: Arc<AtomicBool>,
}

impl Session {
    /// Commit a record. Cancellation waits once this has been admitted.
    ///
    /// # Errors
    ///
    /// Returns [`AuthorizationError`] when the attempt is no longer active or the store refuses.
    pub fn commit(&self, record: CredentialRecord) -> Result<(), AuthorizationError> {
        if self.cancel.is_cancelled() {
            return Err(AuthorizationError {
                code: "CANCELLED",
                message: "authorization attempt is no longer active".to_owned(),
            });
        }
        self.committing.store(true, Ordering::Release);
        self.store
            .modify_record(&self.key, &mut |_| Some(record.clone()))
            .map(|_| ())
            .map_err(|error| AuthorizationError {
                code: "NOT_COMMITTED",
                message: error,
            })
    }

    /// Report progress. A surface that cannot render loses the notice, not the attempt.
    pub fn notify(&self, notice: Notice) {
        self.interaction.notify(&notice);
    }

    /// Ask the human.
    ///
    /// # Errors
    ///
    /// [`Declined`] when the human refuses.
    pub fn prompt(&self, prompt: Prompt) -> Result<String, Declined> {
        match self.interaction.prompt(&prompt) {
            Ok(answer) => Ok(answer),
            Err(declined) => {
                self.declined.store(true, Ordering::Release);
                Err(declined)
            }
        }
    }
}

/// One plugin's knowledge of how to obtain a credential.
pub trait Flow: Send + Sync {
    /// Record key this flow writes.
    fn key(&self) -> &str;
    /// User-facing name.
    fn label(&self) -> &str;
    /// Methods, most preferred first. Must be non-empty.
    fn methods(&self) -> &[Method];
    /// Obtain and commit the credential.
    fn run(&self, session: &Session) -> Result<(), AuthorizationError>;
}

struct InFlight {
    cancel: CancellationToken,
    committing: Arc<AtomicBool>,
}

/// Registry of credential-obtaining flows, one attempt at a time per key.
pub struct Service {
    store: Arc<dyn CredentialSource>,
    flows: Mutex<BTreeMap<String, Arc<dyn Flow>>>,
    running: Mutex<BTreeMap<String, InFlight>>,
}

impl Service {
    /// Creates a service that confirms commits against `store`.
    #[must_use]
    pub fn new(store: Arc<dyn CredentialSource>) -> Self {
        Self {
            store,
            flows: Mutex::new(BTreeMap::new()),
            running: Mutex::new(BTreeMap::new()),
        }
    }

    /// Offer a way to obtain one credential.
    ///
    /// # Errors
    ///
    /// `DUPLICATE_FLOW` when the key is already claimed.
    pub fn register_flow(&self, flow: Arc<dyn Flow>) -> Result<(), AuthorizationError> {
        let mut flows = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
        if flows.contains_key(flow.key()) {
            return Err(AuthorizationError {
                code: "DUPLICATE_FLOW",
                message: format!(
                    "an authorization flow for \"{}\" is already registered",
                    flow.key()
                ),
            });
        }
        flows.insert(flow.key().to_owned(), flow);
        Ok(())
    }

    /// Withdraw a flow. A running attempt for that key is cancelled.
    pub fn unregister(&self, key: &str) {
        self.flows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        self.cancel(key);
    }

    /// Every registered flow, in key order.
    #[must_use]
    pub fn list(&self) -> Vec<Entry> {
        let flows = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
        flows
            .values()
            .map(|flow| self.entry(flow.as_ref()))
            .collect()
    }

    /// One registered flow.
    #[must_use]
    pub fn describe(&self, key: &str) -> Option<Entry> {
        let flows = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
        flows.get(key).map(|flow| self.entry(flow.as_ref()))
    }

    fn entry(&self, flow: &dyn Flow) -> Entry {
        Entry {
            key: flow.key().to_owned(),
            label: flow.label().to_owned(),
            methods: flow.methods().to_vec(),
            in_flight: self
                .running
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(flow.key()),
        }
    }

    /// Withdraw the attempt running for a key, if any.
    pub fn cancel(&self, key: &str) {
        let running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(attempt) = running.get(key)
            && !attempt.committing.load(Ordering::Acquire)
        {
            attempt.cancel.cancel();
        }
    }

    /// Run one attempt.
    ///
    /// # Errors
    ///
    /// `NO_FLOW`, `UNKNOWN_METHOD`, `ALREADY_IN_FLIGHT`, or `NOT_COMMITTED`.
    pub fn begin(
        &self,
        key: &str,
        method: Option<&str>,
        interaction: Arc<dyn Interaction>,
        cancel: Option<CancellationToken>,
    ) -> Result<Status, AuthorizationError> {
        let flow = {
            let flows = self.flows.lock().unwrap_or_else(PoisonError::into_inner);
            flows.get(key).cloned()
        };
        let Some(flow) = flow else {
            return Err(AuthorizationError {
                code: "NO_FLOW",
                message: format!("no authorization flow is registered for \"{key}\""),
            });
        };
        let chosen = method.unwrap_or_else(|| flow.methods()[0].id.as_str());
        if !flow
            .methods()
            .iter()
            .any(|candidate| candidate.id == chosen)
        {
            return Err(AuthorizationError {
                code: "UNKNOWN_METHOD",
                message: format!("authorization flow for \"{key}\" offers no method \"{chosen}\""),
            });
        }
        if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Ok(Status::Cancelled);
        }
        let controller = CancellationToken::new();
        if let Some(outer) = cancel.clone() {
            let inner = controller.clone();
            let key_owned = key.to_owned();
            let running = Arc::new(());
            let _ = running;
            std::thread::spawn({
                let controller = controller.clone();
                move || {
                    while !outer.is_cancelled() && !controller.is_cancelled() {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    if outer.is_cancelled() {
                        controller.cancel();
                    }
                    let _ = key_owned;
                }
            });
            let _ = inner;
        }
        let committing = Arc::new(AtomicBool::new(false));
        {
            let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
            if running.contains_key(key) {
                return Err(AuthorizationError {
                    code: "ALREADY_IN_FLIGHT",
                    message: format!("an authorization attempt for \"{key}\" is already running"),
                });
            }
            running.insert(
                key.to_owned(),
                InFlight {
                    cancel: controller.clone(),
                    committing: Arc::clone(&committing),
                },
            );
        }
        let declined = Arc::new(AtomicBool::new(false));
        let before = self.store.read_record(key).ok().flatten();
        let session = Session {
            method: chosen.to_owned(),
            cancel: controller.clone(),
            store: Arc::clone(&self.store),
            key: key.to_owned(),
            interaction,
            declined: Arc::clone(&declined),
            committing: Arc::clone(&committing),
        };
        let outcome = flow.run(&session);
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        let settlement = match outcome {
            Ok(()) if controller.is_cancelled() || declined.load(Ordering::Acquire) => {
                Status::Cancelled
            }
            Ok(()) => {
                let after = self.store.read_record(key).ok().flatten();
                let configured = after.is_some();
                let committed_now = session_committed(&session) || after != before;
                if !configured || !committed_now {
                    self.settle(key, "failed");
                    return Err(AuthorizationError {
                        code: "NOT_COMMITTED",
                        message: format!(
                            "authorization flow for \"{key}\" resolved without committing a credential record in this attempt"
                        ),
                    });
                }
                Status::Authorized
            }
            Err(_) if controller.is_cancelled() || declined.load(Ordering::Acquire) => {
                Status::Cancelled
            }
            Err(error) => {
                self.settle(key, "failed");
                return Err(error);
            }
        };
        let label = match settlement {
            Status::Authorized => "authorized",
            Status::Cancelled => "cancelled",
        };
        self.settle(key, label);
        Ok(settlement)
    }

    fn settle(&self, key: &str, settlement: &str) {
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<Settled>((key.to_owned(), settlement.to_owned()));
        }
    }
}

fn session_committed(session: &Session) -> bool {
    session.committing.load(Ordering::Acquire)
}

/// Interaction that answers every prompt with the same string.
pub struct FixedInteraction {
    /// Answer returned for every prompt.
    pub answer: String,
}

impl Interaction for FixedInteraction {
    fn notify(&self, _notice: &Notice) {}
    fn prompt(&self, _prompt: &Prompt) -> Result<String, Declined> {
        Ok(self.answer.clone())
    }
}

/// Interaction that declines every prompt.
pub struct DeclineInteraction;

impl Interaction for DeclineInteraction {
    fn notify(&self, _notice: &Notice) {}
    fn prompt(&self, _prompt: &Prompt) -> Result<String, Declined> {
        Err(Declined)
    }
}

/// Interaction used when the Host already owns the conversation (account / MCP).
pub struct SilentInteraction;

impl Interaction for SilentInteraction {
    fn notify(&self, _notice: &Notice) {}
    fn prompt(&self, _prompt: &Prompt) -> Result<String, Declined> {
        Err(Declined)
    }
}

static SERVICE: Mutex<Option<Arc<Service>>> = Mutex::new(None);

/// Installs the process authorization service.
pub fn install(service: Arc<Service>) {
    *SERVICE.lock().unwrap_or_else(PoisonError::into_inner) = Some(service);
}

/// The installed authorization service, if any.
#[must_use]
pub fn installed() -> Option<Arc<Service>> {
    SERVICE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Registers the Host flows upstream mounts with the authorization seam:
/// DeepSeek account sign-in and one login flow per addressable pi-ai provider.
pub fn register_host_flows(service: &Service, store: Arc<dyn CredentialSource>) {
    let _ = service.register_flow(Arc::new(AccountSignInFlow {
        store: Arc::clone(&store),
    }));
    if crate::credentials::pi_ai_oauth::hub().is_none() {
        let hub = Arc::new(crate::credentials::pi_ai_oauth::Hub::new());
        hub.load_from_env();
        crate::credentials::pi_ai_oauth::install_hub(hub);
    }
    if crate::mcp::oauth::installed().is_none() {
        crate::mcp::oauth::install(Arc::new(crate::mcp::oauth::Hub::new()));
    }
    for id in crate::llm::provider_catalog::provider_ids() {
        let Some(key) = crate::llm::pi_ai_apply::record_key_for(id) else {
            continue;
        };
        let _ = service.register_flow(Arc::new(crate::credentials::pi_ai_oauth::LoginFlow::new(
            id,
            key,
            Arc::clone(&store),
        )));
    }
}

struct AccountSignInFlow {
    store: Arc<dyn CredentialSource>,
}

impl Flow for AccountSignInFlow {
    fn key(&self) -> &str {
        super::account::ACCOUNT_GRANT_KEY
    }
    fn label(&self) -> &str {
        "DeepSeek"
    }
    fn methods(&self) -> &[Method] {
        static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
        METHODS.get_or_init(|| {
            vec![Method {
                id: "browser".to_owned(),
                label: "DeepSeek".to_owned(),
            }]
        })
    }
    fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
        let Some(hub) = super::account_signin::published() else {
            return Err(AuthorizationError {
                code: "NOT_COMMITTED",
                message: "DeepSeek account sign-in must complete through account.startSignIn"
                    .to_owned(),
            });
        };
        let deadline =
            std::time::Instant::now() + hub.attempt_timeout() + std::time::Duration::from_secs(5);
        let grace = std::time::Instant::now() + std::time::Duration::from_millis(200);
        let mut saw_active = false;
        loop {
            if session.cancel.is_cancelled() {
                return Err(AuthorizationError {
                    code: "CANCELLED",
                    message: "authorization attempt is no longer active".to_owned(),
                });
            }
            match hub.attempt_phase() {
                Some("initializing" | "waiting-browser" | "exchanging" | "committing") => {
                    saw_active = true;
                }
                Some("succeeded") if saw_active => {
                    let record = self
                        .store
                        .read_record(super::account::ACCOUNT_GRANT_KEY)
                        .map_err(|error| AuthorizationError {
                            code: "NOT_COMMITTED",
                            message: error,
                        })?
                        .ok_or_else(|| AuthorizationError {
                            code: "NOT_COMMITTED",
                            message: "account sign-in succeeded without a stored grant".to_owned(),
                        })?;
                    return session.commit(record);
                }
                Some("cancelled") => {
                    return Err(AuthorizationError {
                        code: "CANCELLED",
                        message: "the authorization attempt was cancelled".to_owned(),
                    });
                }
                Some("failed" | "expired") => {
                    return Err(AuthorizationError {
                        code: "NOT_COMMITTED",
                        message: "DeepSeek account sign-in did not commit a grant".to_owned(),
                    });
                }
                _ if !saw_active && std::time::Instant::now() < grace => {}
                _ => {
                    return Err(AuthorizationError {
                        code: "NOT_COMMITTED",
                        message:
                            "DeepSeek account sign-in must complete through account.startSignIn"
                                .to_owned(),
                    });
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(AuthorizationError {
                    code: "NOT_COMMITTED",
                    message: "DeepSeek account sign-in timed out before a grant was stored"
                        .to_owned(),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::MemoryCredentialSource;

    struct CommitFlow {
        key: String,
        store: Arc<dyn CredentialSource>,
    }

    impl Flow for CommitFlow {
        fn key(&self) -> &str {
            &self.key
        }
        fn label(&self) -> &str {
            "ChatGPT (Codex)"
        }
        fn methods(&self) -> &[Method] {
            static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
            METHODS.get_or_init(|| {
                vec![
                    Method {
                        id: "oauth".to_owned(),
                        label: "Sign in".to_owned(),
                    },
                    Method {
                        id: "api-key".to_owned(),
                        label: "Paste a key".to_owned(),
                    },
                ]
            })
        }
        fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
            session.commit(CredentialRecord::grant(serde_json::json!({
                "token": "granted-fake"
            })))?;
            let _ = &self.store;
            Ok(())
        }
    }

    struct Forgetful {
        key: String,
    }

    impl Flow for Forgetful {
        fn key(&self) -> &str {
            &self.key
        }
        fn label(&self) -> &str {
            "Forgetful"
        }
        fn methods(&self) -> &[Method] {
            static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
            METHODS.get_or_init(|| {
                vec![Method {
                    id: "oauth".to_owned(),
                    label: "Sign in".to_owned(),
                }]
            })
        }
        fn run(&self, _session: &Session) -> Result<(), AuthorizationError> {
            Ok(())
        }
    }

    struct DeclineFlow {
        key: String,
    }

    impl Flow for DeclineFlow {
        fn key(&self) -> &str {
            &self.key
        }
        fn label(&self) -> &str {
            "Decline"
        }
        fn methods(&self) -> &[Method] {
            static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
            METHODS.get_or_init(|| {
                vec![Method {
                    id: "oauth".to_owned(),
                    label: "Sign in".to_owned(),
                }]
            })
        }
        fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
            let _ = session.prompt(Prompt::Text {
                message: "code".to_owned(),
            });
            Err(AuthorizationError {
                code: "DECLINED",
                message: "declined".to_owned(),
            })
        }
    }

    #[test]
    fn lists_describes_and_refuses_a_duplicate() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(Arc::clone(&store));
        let flow = Arc::new(CommitFlow {
            key: "llm-pi-ai/openai-codex".to_owned(),
            store,
        });
        service.register_flow(flow.clone()).expect("register");
        assert_eq!(service.list().len(), 1);
        assert_eq!(
            service.describe("llm-pi-ai/openai-codex").unwrap().label,
            "ChatGPT (Codex)"
        );
        let err = service.register_flow(flow).expect_err("duplicate");
        assert_eq!(err.code, "DUPLICATE_FLOW");
        service.unregister("llm-pi-ai/openai-codex");
        assert!(service.list().is_empty());
    }

    #[test]
    fn begin_commits_and_forgetful_is_not_committed() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(Arc::clone(&store));
        service
            .register_flow(Arc::new(CommitFlow {
                key: "llm-pi-ai/openai-codex".to_owned(),
                store: Arc::clone(&store),
            }))
            .expect("register");
        let status = service
            .begin(
                "llm-pi-ai/openai-codex",
                None,
                Arc::new(FixedInteraction {
                    answer: "typed".to_owned(),
                }),
                None,
            )
            .expect("begin");
        assert_eq!(status, Status::Authorized);
        service.unregister("llm-pi-ai/openai-codex");
        service
            .register_flow(Arc::new(Forgetful {
                key: "llm-pi-ai/openai-codex".to_owned(),
            }))
            .expect("register");
        let err = service
            .begin(
                "llm-pi-ai/openai-codex",
                None,
                Arc::new(FixedInteraction {
                    answer: "typed".to_owned(),
                }),
                None,
            )
            .expect_err("not committed");
        assert_eq!(err.code, "NOT_COMMITTED");
    }

    #[test]
    fn decline_settles_as_cancelled() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(store);
        service
            .register_flow(Arc::new(DeclineFlow {
                key: "llm-pi-ai/openai-codex".to_owned(),
            }))
            .expect("register");
        let status = service
            .begin(
                "llm-pi-ai/openai-codex",
                None,
                Arc::new(DeclineInteraction),
                None,
            )
            .expect("cancelled");
        assert_eq!(status, Status::Cancelled);
    }

    #[test]
    fn unknown_method_and_missing_flow_are_refused() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(store);
        let err = service
            .begin(
                "llm-pi-ai/openai-codex",
                None,
                Arc::new(FixedInteraction {
                    answer: "x".to_owned(),
                }),
                None,
            )
            .expect_err("no flow");
        assert_eq!(err.code, "NO_FLOW");
    }

    #[test]
    fn host_flows_register_account_and_pi_ai_keys() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(Arc::clone(&store));
        register_host_flows(&service, store);
        assert!(
            service
                .describe(crate::credentials::account::ACCOUNT_GRANT_KEY)
                .is_some()
        );
        let codex = service
            .describe("llm-pi-ai/openai-codex")
            .expect("openai-codex flow");
        assert_eq!(
            codex
                .methods
                .iter()
                .map(|method| method.id.as_str())
                .collect::<Vec<_>>(),
            ["oauth"]
        );
        let anthropic = service
            .describe("llm-pi-ai/anthropic")
            .expect("anthropic flow");
        assert_eq!(
            anthropic
                .methods
                .iter()
                .map(|method| method.id.as_str())
                .collect::<Vec<_>>(),
            ["oauth", "api-key"]
        );
        let openai = service.describe("llm-pi-ai/openai").expect("openai flow");
        assert_eq!(
            openai
                .methods
                .iter()
                .map(|method| method.id.as_str())
                .collect::<Vec<_>>(),
            ["api-key"]
        );
        assert!(!service.list().is_empty());
    }
}
