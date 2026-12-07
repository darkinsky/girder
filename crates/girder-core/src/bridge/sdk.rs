//! DeepSeek Harness SDK JSON-RPC methods.
//!
//! `initialize` records the working directory and model route. `session/prompt` and `session/query`
//! enqueue a text prompt and return its id immediately. When a provider is mounted, the prompt runs
//! on that provider; `session/wait` returns after the session's queued turns finish. Without a
//! provider the prompt stays queued and `session/wait` returns immediately. A mounted session
//! catalog writes that turn into the same store the rest of this build reads, and `session/resume`
//! opens it again. A subagent session is refused. A permission override is refused until a
//! permission-presets catalogue is mounted; a mounted catalogue accepts only a preset it offers
//! and writes that preset, sandbox mode, and approval policy into the restored session. When the
//! stdio transport is attached, completed turn
//! events are emitted as `session.event` notifications and approval requests use JSON-RPC
//! `approval/request` with a correlated response. `session/query` executes `/goal` against that
//! session's goal state and reports `/compact` as unconfigured until a compaction policy is
//! mounted. Any other slash line stays a prompt. An encoded image is written to the attachment
//! store before it is queued, and the queue keeps only the content-addressed id. A child inserted
//! with its parent emits `subagent.started`; the same child reports `subagent.finished` only with
//! the outcome, stop reason, and provider the turn actually observed. A child with no parent emits
//! neither.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::jsonrpc::Fault;
use crate::api::remote::canonical_client_time_zone;

struct PermissionChoice {
    preset: String,
    sandbox: String,
    approval: String,
}

struct Session {
    cwd: PathBuf,
    queued: Vec<(String, Vec<crate::ContentBlock>)>,
    lane: Option<Arc<Lane>>,
    /// Durable log when a catalog is mounted. Absent only for an in-memory runtime.
    log: Option<Arc<dyn crate::Session>>,
    /// Goal state owned by native `/goal` commands. A later query on this session sees it.
    goal: Mutex<crate::goal::GoalState>,
}

struct Runner {
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
}

struct Lane {
    gate: Mutex<Gate>,
    cv: Condvar,
    log: Arc<dyn crate::Session>,
    cancel: CancellationToken,
}

struct Gate {
    queue: VecDeque<Vec<crate::ContentBlock>>,
    phase: Phase,
}

enum Phase {
    Idle,
    Running,
    Failed(String),
}

/// One SDK runtime.
pub struct Server {
    initialized: AtomicBool,
    shut_down: AtomicBool,
    cwd: Mutex<PathBuf>,
    sessions: Mutex<BTreeMap<String, Session>>,
    messages: AtomicU64,
    runner: Option<Runner>,
    lanes: Mutex<Vec<Arc<Lane>>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    stop: Arc<AtomicBool>,
    catalog: Option<Arc<dyn crate::SessionCatalog>>,
    presets: Option<Arc<crate::credentials::permissions::Catalogue>>,
    approval_requests: AtomicBool,
    notifications: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    permission_waiters: Arc<
        Mutex<
            BTreeMap<String, tokio::sync::oneshot::Sender<crate::interaction::approval::Decision>>,
        >,
    >,
    permission_ids: Arc<AtomicU64>,
    commands: AtomicU64,
    attachments: Option<Arc<crate::attachment::FileStore>>,
    /// Provider name from `initialize`. Finished-child notifications use this route and no other.
    route: Mutex<Option<String>>,
    bus: Arc<crate::EventBus>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    parents: Arc<crate::LiveParents>,
    subagents: Arc<crate::SubagentRegistry>,
}

impl Server {
    /// A runtime that still needs `initialize`.
    #[must_use]
    pub fn new() -> Self {
        let bus = Arc::new(crate::EventBus::new());
        let children = Arc::new(crate::subagent::rpc::RunningChildren::new());
        children.bind_bus(Arc::clone(&bus));
        let server = Self {
            initialized: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            cwd: Mutex::new(PathBuf::new()),
            sessions: Mutex::new(BTreeMap::new()),
            messages: AtomicU64::new(1),
            runner: None,
            lanes: Mutex::new(Vec::new()),
            workers: Mutex::new(Vec::new()),
            stop: Arc::new(AtomicBool::new(false)),
            catalog: None,
            presets: None,
            approval_requests: AtomicBool::new(false),
            notifications: Arc::new(Mutex::new(None)),
            permission_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            permission_ids: Arc::new(AtomicU64::new(1)),
            commands: AtomicU64::new(1),
            attachments: None,
            route: Mutex::new(None),
            bus,
            children,
            parents: Arc::new(crate::LiveParents::new()),
            subagents: Arc::new(crate::SubagentRegistry::new()),
        };
        server.watch_subagents();
        server
    }

    /// Stores encoded SDK images before a prompt is queued.
    ///
    /// Without this, an image block is refused. The log receives the content-addressed id, not the
    /// base64 bytes.
    #[must_use]
    pub fn attachments(mut self, store: Arc<crate::attachment::FileStore>) -> Self {
        self.attachments = Some(store);
        self
    }

    /// Stores prompts in `catalog`, the same session store a later process resumes.
    ///
    /// Without this, resume keeps answering that the session is not resumable: the turn lived only
    /// in this process.
    #[must_use]
    pub fn persist(mut self, catalog: Arc<dyn crate::SessionCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// Accepts `session/resume` `permissionMode` values from `catalogue`.
    ///
    /// Without this, resume refuses every permission override. A mounted catalogue still refuses a
    /// name it does not offer, and it does not open the session in that case.
    #[must_use]
    pub fn with_permission_presets(
        mut self,
        catalogue: Arc<crate::credentials::permissions::Catalogue>,
    ) -> Self {
        self.presets = Some(catalogue);
        self
    }

    /// A runtime whose prompts run on `provider`.
    ///
    /// `session/prompt` still returns as soon as the message is queued. `session/wait` is what
    /// observes the turn. A server without this constructor keeps the prompt queued and does not
    /// invent an assistant message.
    #[must_use]
    pub fn with_provider(provider: Arc<dyn crate::LlmProvider>, model: impl Into<String>) -> Self {
        let mut server = Self::new();
        server.runner = Some(Runner {
            provider,
            model: model.into(),
        });
        server
    }

    /// Dispatches one SDK method.
    ///
    /// # Errors
    ///
    /// Returns a client-safe message. The SDK transport reports every failure as `-32603`.
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        if self.shut_down.load(Ordering::Relaxed) && method != "shutdown" {
            return Err(Fault::internal("SDK server is shutting down"));
        }
        match method {
            "initialize" => self.initialize(params),
            "session/prompt" => self.prompt(params),
            "session/query" => self.query(params),
            "session/resume" => self.resume(params),
            "session/wait" => self.wait(params),
            "session/working-directory/get" => self.working_directory(params, None),
            "session/working-directory/set" => {
                let path = params.get("path").and_then(Value::as_str).ok_or_else(|| {
                    Fault::internal("working-directory set requires a path string")
                })?;
                self.working_directory(params, Some(path))
            }
            "shutdown" => {
                self.shut_down.store(true, Ordering::Relaxed);
                self.finish();
                Ok(json!({}))
            }
            _ => Err(Fault::internal(format!(
                "unknown DeepSeek Harness SDK runtime method: {method}"
            ))),
        }
    }

    fn initialize(&self, params: &Value) -> Result<Value, Fault> {
        if params
            .get("approvalRequests")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(Fault::internal(
                "initialize approvalRequests must be a boolean",
            ));
        }
        if params
            .get("reasoningEffort")
            .is_some_and(|value| value.as_str().is_none_or(str::is_empty))
        {
            return Err(Fault::internal(
                "initialize reasoningEffort must be a non-empty string",
            ));
        }
        if let Some(max_tokens) = params.get("maxTokens")
            && max_tokens.as_u64().is_none_or(|value| value == 0)
        {
            return Err(Fault::internal(
                "initialize maxTokens must be a positive safe integer",
            ));
        }
        let cwd = required_string(params, "cwd")?;
        let cwd = resolve_directory(&cwd)?;
        let provider = required_string(params, "provider")?;
        let _model = required_string(params, "model")?;
        self.approval_requests.store(
            params
                .get("approvalRequests")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            Ordering::Relaxed,
        );
        *self
            .cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cwd;
        *self
            .route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(provider);
        self.initialized.store(true, Ordering::Relaxed);
        Ok(json!({ "serverInfo": { "name": "deepseek-harness-sdk-runtime", "version": "0.0.1" } }))
    }

    fn watch_subagents(&self) {
        let sink = Arc::clone(&self.notifications);
        self.bus.on::<crate::core::agent_loop::SubagentStart, _>(
            "sdk-subagent",
            crate::Order::Append,
            {
                let sink = Arc::clone(&sink);
                move |args| {
                    let Some(parent) = args.parent_session_id else {
                        return;
                    };
                    notify(
                        &sink,
                        "subagent.started",
                        json!({
                            "parentSessionId": parent,
                            "childSessionId": args.child_session_id,
                        }),
                    );
                }
            },
        );
        self.bus.on::<crate::core::agent_loop::SubagentEnd, _>(
            "sdk-subagent",
            crate::Order::Append,
            move |args| {
                let Some(parent) = args.parent_session_id else {
                    return;
                };
                let Some(status) = args.status else {
                    return;
                };
                let Some(stop_reason) = args.stop_reason else {
                    return;
                };
                let Some(provider) = args.provider else {
                    return;
                };
                if status != "ok" && status != "error" {
                    return;
                }
                if !matches!(
                    stop_reason.as_str(),
                    "completed" | "aborted" | "error" | "max-tokens" | "refusal"
                ) {
                    return;
                }
                notify(
                    &sink,
                    "subagent.finished",
                    json!({
                        "provider": provider,
                        "agentId": args.child_session_id,
                        "parentSessionId": parent,
                        "childSessionId": args.child_session_id,
                        "status": status,
                        "stopReason": stop_reason,
                    }),
                );
            },
        );
    }

    pub(crate) fn attach_notification_sink(&self, sink: mpsc::Sender<String>) {
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    pub(crate) fn resolve_response(
        &self,
        id: &Value,
        result: Option<&Value>,
        _error: Option<&Value>,
    ) {
        let Some(id) = id.as_str() else {
            return;
        };
        let outcome = result
            .and_then(|value| value.get("outcome").or(Some(value)))
            .and_then(Value::as_str);
        let Some(outcome) = outcome else {
            return;
        };
        let decision = match outcome {
            "allowed-once" | "allowed_once" | "allow" | "approved" => {
                crate::interaction::approval::Decision::approved()
            }
            "rejected" | "denied" | "cancelled" | "canceled" => {
                crate::interaction::approval::Decision::denied()
            }
            _ => return,
        };
        if let Some(sender) = self
            .permission_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
        {
            let _ = sender.send(decision);
        }
    }

    fn prompt(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("timeZone")
            .is_some_and(|value| !value.is_string())
        {
            return Err(Fault::internal("session/prompt timeZone must be a string"));
        }
        admit_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        let session_id = required_string(params, "sessionId")?;
        let blocks = admit_sdk_blocks(params.get("contentBlocks"), self.attachments.as_deref())?;
        let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
        self.enqueue(&session_id, message_id.clone(), blocks)?;
        Ok(json!({ "messageId": message_id }))
    }

    fn query(&self, params: &Value) -> Result<Value, Fault> {
        if let Some(object) = params.as_object() {
            for key in object.keys() {
                if key != "sessionId" && key != "contentBlocks" && key != "timeZone" {
                    return Err(Fault::internal(
                        "session/query requires a non-empty sessionId and contentBlocks, with an optional timeZone",
                    ));
                }
            }
        }
        if params
            .get("timeZone")
            .is_some_and(|value| !value.is_string())
        {
            return Err(Fault::internal("session/query timeZone must be a string"));
        }
        query_content(params.get("contentBlocks"))?;
        admit_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        if let Some(command) = native_query(params.get("contentBlocks"))? {
            return self.run_native(params, command);
        }
        let receipt = self.prompt(params)?;
        Ok(json!({ "kind": "prompt", "messageId": receipt["messageId"] }))
    }

    fn run_native(
        &self,
        params: &Value,
        command: crate::core::commands::Command,
    ) -> Result<Value, Fault> {
        self.ensure_ready()?;
        let session_id = required_string(params, "sessionId")?;
        let blocks = params
            .get("contentBlocks")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Fault::internal("session/query requires a non-empty contentBlocks array")
            })?;
        let command_id = format!("cmd-{}", self.commands.fetch_add(1, Ordering::Relaxed));
        if blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("image"))
        {
            let text = match command {
                crate::core::commands::Command::Compact(_) => {
                    "/compact does not accept attachments"
                }
                _ => "/goal does not accept attachments",
            };
            return Ok(command_receipt(&command_id, "error", text));
        }
        let (kind, text) = match command {
            crate::core::commands::Command::Compact(_) => (
                "error",
                "Compaction is not configured for this session.".to_owned(),
            ),
            crate::core::commands::Command::Goal(line) => {
                let text = self.with_goal(&session_id, |state| {
                    crate::core::commands::apply_goal(state, line, crate::now_millis())
                })?;
                ("success", text)
            }
            _ => {
                return Err(Fault::internal(
                    "this native command is not served by this SDK runtime",
                ));
            }
        };
        Ok(command_receipt(&command_id, kind, &text))
    }

    fn with_goal<T>(
        &self,
        session_id: &str,
        body: impl FnOnce(&mut crate::goal::GoalState) -> T,
    ) -> Result<T, Fault> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.contains_key(session_id) {
            let cwd = self
                .cwd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let log = self.durable_log(session_id, &cwd)?;
            sessions.insert(session_id.to_owned(), blank_session(cwd, None, log));
        }
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        let mut goal = session
            .goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(body(&mut goal))
    }

    fn resume(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("sessionId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(Fault::internal(
                "session/resume requires a non-empty sessionId string",
            ));
        }
        if let Some(object) = params.as_object()
            && let Some(unknown) = object
                .keys()
                .find(|key| key.as_str() != "sessionId" && key.as_str() != "permissionMode")
        {
            return Err(Fault::internal(format!(
                "unknown session/resume parameter {unknown:?}; expected sessionId and optional permissionMode"
            )));
        }
        let session_id = required_string(params, "sessionId")?;
        if params
            .get("permissionMode")
            .is_some_and(|value| value.as_str().is_none_or(str::is_empty))
        {
            return Err(Fault::internal(
                "session/resume permissionMode must be a non-empty string",
            ));
        }
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.contains_key(&session_id) {
            return Err(Fault::internal(format!(
                "SDK session is already open or opening: {session_id}"
            )));
        }
        drop(sessions);
        let preset = params
            .get("permissionMode")
            .and_then(Value::as_str)
            .map(|mode| self.accepted_preset(mode))
            .transpose()?;
        let restored = self.restore(&session_id)?;
        if let Some(preset) = preset
            && let Err(error) = self.record_preset(&session_id, preset)
        {
            self.forget_session(&session_id);
            return Err(error);
        }
        Ok(restored)
    }

    fn accepted_preset(&self, mode: &str) -> Result<PermissionChoice, Fault> {
        let Some(catalogue) = &self.presets else {
            return Err(Fault::internal(
                "session/resume permissionMode requires the permission-presets service",
            ));
        };
        let Some(entry) = catalogue.get(mode) else {
            return Err(Fault::internal(format!(
                "unknown permission preset `{mode}`"
            )));
        };
        if !entry.available {
            return Err(Fault::internal(format!(
                "permission preset `{mode}` is not available in this deployment"
            )));
        }
        Ok(PermissionChoice {
            preset: entry.preset.name.clone(),
            sandbox: entry.preset.knobs.sandbox.as_str().to_owned(),
            approval: match entry.preset.knobs.approval {
                crate::credentials::permissions::Approval::Always
                | crate::credentials::permissions::Approval::OutsideWorkspace => "ask",
                crate::credentials::permissions::Approval::Never => "never",
            }
            .to_owned(),
        })
    }

    fn record_preset(&self, session_id: &str, choice: PermissionChoice) -> Result<(), Fault> {
        let log = {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions
                .get(session_id)
                .and_then(|session| session.log.clone())
        };
        let Some(log) = log else {
            return Err(Fault::internal(
                "session/resume permissionMode requires a persistent session",
            ));
        };
        let events = drive(log.replay())
            .and_then(|read| read.map_err(|error| error.to_string()))
            .map_err(|error| {
                Fault::internal(format!(
                    "session/resume could not read permission state: {error}"
                ))
            })?;
        let mut current_preset = None;
        let mut current_sandbox = None;
        let mut current_approval = None;
        for event in &events {
            match event {
                crate::SessionEvent::PermissionPreset { preset } => {
                    current_preset = Some(preset.clone());
                }
                crate::SessionEvent::SandboxMode { mode, .. } => {
                    current_sandbox = Some(mode.clone());
                }
                crate::SessionEvent::ApprovalPolicy { policy } => {
                    current_approval = Some(policy.clone());
                }
                _ => {}
            }
        }
        let write_preset = current_preset.as_deref() != Some(choice.preset.as_str());
        let write_sandbox = current_sandbox.as_deref() != Some(choice.sandbox.as_str());
        let write_approval = current_approval.as_deref() != Some(choice.approval.as_str());
        drive(async move {
            if write_preset {
                log.append(crate::SessionEvent::PermissionPreset {
                    preset: choice.preset,
                })
                .await?;
            }
            if write_sandbox {
                log.append(crate::SessionEvent::SandboxMode {
                    mode: choice.sandbox,
                    source: Some("sdk".to_owned()),
                })
                .await?;
            }
            if write_approval {
                log.append(crate::SessionEvent::ApprovalPolicy {
                    policy: choice.approval,
                })
                .await?;
            }
            Ok::<(), crate::SessionError>(())
        })
        .and_then(|written| written.map_err(|error| error.to_string()))
        .map_err(|error| {
            Fault::internal(format!(
                "session/resume could not record permission preset: {error}"
            ))
        })
    }

    fn forget_session(&self, session_id: &str) {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = sessions.remove(session_id)
            && let Some(lane) = session.lane
        {
            lane.cancel.cancel();
        }
    }

    fn restore(&self, session_id: &str) -> Result<Value, Fault> {
        let Some(catalog) = &self.catalog else {
            return Err(Fault::internal(format!(
                "session is not resumable: {session_id}"
            )));
        };
        let Some(header) = catalog.session_header(session_id) else {
            return Err(Fault::internal(format!(
                "session is not resumable: {session_id}"
            )));
        };
        if header.origin.as_deref() == Some("subagent") {
            return Err(Fault::internal(format!(
                "subagent session \"{session_id}\" cannot be resumed directly; resume its root session instead"
            )));
        }
        let Some(log) = catalog.open(session_id) else {
            return Err(Fault::internal(format!(
                "session is not resumable: {session_id}"
            )));
        };
        let cwd = header
            .cwd
            .as_deref()
            .filter(|cwd| Path::new(cwd).is_dir())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                self.cwd
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            });
        let lane = self
            .runner
            .is_some()
            .then(|| self.open_lane(session_id, Arc::clone(&log)));
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.contains_key(session_id) {
            return Err(Fault::internal(format!(
                "SDK session is already open or opening: {session_id}"
            )));
        }
        sessions.insert(session_id.to_owned(), blank_session(cwd, lane, Some(log)));
        Ok(json!({}))
    }

    fn wait(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| Fault::internal("session/wait requires a sessionId string"))?;
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(session) = sessions.get(session_id) else {
            return Err(Fault::internal(format!(
                "unknown SDK session: {session_id}"
            )));
        };
        let lane = session.lane.clone();
        drop(sessions);
        let Some(lane) = lane else {
            return Ok(json!({}));
        };
        let mut gate = lane
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Phase::Failed(message) = &gate.phase {
                let message = message.clone();
                gate.phase = Phase::Idle;
                lane.cv.notify_all();
                return Err(Fault::internal(message));
            }
            if matches!(gate.phase, Phase::Idle) && gate.queue.is_empty() {
                return Ok(json!({}));
            }
            gate = lane
                .cv
                .wait(gate)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn working_directory(&self, params: &Value, path: Option<&str>) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("sessionId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(Fault::internal(
                "working-directory requests require a non-empty sessionId",
            ));
        }
        let session_id = required_string(params, "sessionId")?;
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.contains_key(&session_id) {
            let cwd = self
                .cwd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            sessions.insert(session_id.clone(), blank_session(cwd, None, None));
        }
        let session = sessions
            .get_mut(&session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        if let Some(path) = path {
            let next = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                session.cwd.join(path)
            };
            let next = normalize_path(&next);
            if !next.is_dir() {
                return Err(Fault::internal(format!(
                    "working directory is not a directory: {}",
                    next.display()
                )));
            }
            session.cwd = next.clone();
            if let Some(catalog) = &self.catalog {
                let _ = catalog.set_working_directory(&session_id, &next.display().to_string());
            }
        }
        Ok(json!({ "cwd": session.cwd.display().to_string() }))
    }

    fn enqueue(
        &self,
        session_id: &str,
        message_id: String,
        blocks: Vec<crate::ContentBlock>,
    ) -> Result<(), Fault> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.contains_key(session_id) {
            let cwd = self
                .cwd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let log = self.durable_log(session_id, &cwd)?;
            sessions.insert(session_id.to_owned(), blank_session(cwd, None, log));
        }
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        session.queued.push((message_id, blocks.clone()));
        let existing = session.lane.clone();
        let log = session.log.clone();
        drop(sessions);
        if self.runner.is_some() {
            let lane = existing.unwrap_or_else(|| {
                let log = log.unwrap_or_else(|| Arc::new(crate::MemorySession::new()));
                let lane = self.open_lane(session_id, log);
                let mut sessions = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(session) = sessions.get_mut(session_id) {
                    if let Some(existing) = session.lane.clone() {
                        return existing;
                    }
                    session.lane = Some(Arc::clone(&lane));
                }
                lane
            });
            lane.gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queue
                .push_back(blocks);
            lane.cv.notify_all();
        }
        Ok(())
    }

    fn durable_log(
        &self,
        session_id: &str,
        cwd: &Path,
    ) -> Result<Option<Arc<dyn crate::Session>>, Fault> {
        let Some(catalog) = &self.catalog else {
            return Ok(None);
        };
        if let Some(header) = catalog.session_header(session_id) {
            if header.origin.as_deref() == Some("subagent") {
                return Err(Fault::internal(format!(
                    "subagent session \"{session_id}\" cannot be resumed directly; resume its root session instead"
                )));
            }
        } else {
            let header = crate::SessionHeaderMeta {
                created_at: crate::now_millis(),
                cwd: Some(cwd.display().to_string()),
                ..crate::SessionHeaderMeta::default()
            };
            futures::executor::block_on(catalog.create_with_header(session_id, header))
                .map_err(|error| Fault::internal(format!("session persistence failed: {error}")))?;
        }
        catalog
            .open(session_id)
            .map(Some)
            .ok_or_else(|| Fault::internal("session persistence failed"))
    }

    fn open_lane(&self, session_id: &str, log: Arc<dyn crate::Session>) -> Arc<Lane> {
        let lane = Arc::new(Lane {
            gate: Mutex::new(Gate {
                queue: VecDeque::new(),
                phase: Phase::Idle,
            }),
            cv: Condvar::new(),
            log,
            cancel: CancellationToken::new(),
        });
        let Some(runner) = &self.runner else {
            return lane;
        };
        let worker_lane = Arc::clone(&lane);
        let provider = Arc::clone(&runner.provider);
        let model = runner.model.clone();
        let stop = Arc::clone(&self.stop);
        let owned_session = session_id.to_owned();
        let approver = self.approval_requests.load(Ordering::Relaxed).then(|| {
            Arc::new(SdkApprover {
                sink: Arc::clone(&self.notifications),
                waiters: Arc::clone(&self.permission_waiters),
                ids: Arc::clone(&self.permission_ids),
            })
        });
        let notifications = Arc::clone(&self.notifications);
        let attachments = self.attachments.clone();
        let bus = Arc::clone(&self.bus);
        let parents = Arc::clone(&self.parents);
        let children = Arc::clone(&self.children);
        let subagents = Arc::clone(&self.subagents);
        let provider_name = self
            .route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let worker = std::thread::Builder::new()
            .name(format!("sdk-{owned_session}"))
            .spawn(move || {
                drive_lane(
                    worker_lane,
                    provider,
                    model,
                    owned_session,
                    stop,
                    approver,
                    notifications,
                    attachments,
                    bus,
                    parents,
                    children,
                    subagents,
                    provider_name,
                )
            })
            .ok();
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::clone(&lane));
        if let Some(worker) = worker {
            self.workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(worker);
        }
        lane
    }

    fn finish(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let lanes = self
            .lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for lane in lanes {
            lane.cancel.cancel();
            let _gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lane.cv.notify_all();
        }
        let workers = std::mem::take(
            &mut *self
                .workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for worker in workers {
            let _ = worker.join();
        }
    }

    fn ensure_ready(&self) -> Result<(), Fault> {
        if self.initialized.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(Fault::internal("SDK server is not initialized"))
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.finish();
    }
}

fn drive<T: Send + 'static>(
    future: impl std::future::Future<Output = T> + Send + 'static,
) -> Result<T, String> {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("sdk-permission".to_owned())
        .spawn(move || {
            let built = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let _ = sender.send(match built {
                Ok(runtime) => Ok(runtime.block_on(future)),
                Err(error) => Err(error.to_string()),
            });
        })
        .map_err(|error| error.to_string())?;
    receiver.recv().map_err(|error| error.to_string())?
}

fn drive_lane(
    lane: Arc<Lane>,
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
    session_id: String,
    stop: Arc<AtomicBool>,
    approver: Option<Arc<SdkApprover>>,
    notifications: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    attachments: Option<Arc<crate::attachment::FileStore>>,
    bus: Arc<crate::EventBus>,
    parents: Arc<crate::LiveParents>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    subagents: Arc<crate::SubagentRegistry>,
    provider_name: Option<String>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            let mut gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.phase = Phase::Failed("turn failed: the agent runner could not start".to_owned());
            lane.cv.notify_all();
            return;
        }
    };
    loop {
        let blocks = {
            let mut gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                let stopping = stop.load(Ordering::SeqCst) || lane.cancel.is_cancelled();
                if stopping {
                    gate.phase = Phase::Idle;
                    lane.cv.notify_all();
                    return;
                }
                if matches!(gate.phase, Phase::Failed(_)) {
                    gate = lane
                        .cv
                        .wait(gate)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                }
                if let Some(blocks) = gate.queue.pop_front() {
                    gate.phase = Phase::Running;
                    break blocks;
                }
                gate.phase = Phase::Idle;
                lane.cv.notify_all();
                gate = lane
                    .cv
                    .wait(gate)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let result = runtime.block_on(run_sdk_prompt(
            Arc::clone(&provider),
            model.clone(),
            session_id.clone(),
            Arc::clone(&lane.log),
            blocks,
            lane.cancel.clone(),
            approver.clone(),
            notifications.clone(),
            attachments.clone(),
            Arc::clone(&bus),
            Arc::clone(&parents),
            Arc::clone(&children),
            Arc::clone(&subagents),
            provider_name.clone(),
        ));
        if lane.cancel.is_cancelled() || stop.load(Ordering::SeqCst) {
            let mut gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.phase = Phase::Idle;
            lane.cv.notify_all();
            return;
        }
        if let Err(error) = result {
            let mut gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.phase = Phase::Failed(error);
            lane.cv.notify_all();
        }
    }
}

async fn run_sdk_prompt(
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
    session_id: String,
    session: Arc<dyn crate::Session>,
    blocks: Vec<crate::ContentBlock>,
    cancel: CancellationToken,
    approver: Option<Arc<SdkApprover>>,
    notifications: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    attachments: Option<Arc<crate::attachment::FileStore>>,
    bus: Arc<crate::EventBus>,
    parents: Arc<crate::LiveParents>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    subagents: Arc<crate::SubagentRegistry>,
    provider_name: Option<String>,
) -> Result<(), String> {
    use futures::StreamExt as _;

    let before = session
        .replay()
        .await
        .map_err(|error| format!("turn failed: {error}"))?
        .len();
    let agent_id = crate::AgentId::new(session_id.clone())
        .map_err(|_| "turn failed: the session id cannot name an agent".to_owned())?;
    let tools = crate::ToolRegistry::new();
    crate::register_live_subagent_tools(&tools, subagents, Arc::clone(&parents), children, 2);
    let tools = Arc::new(tools);
    let mut loop_context = crate::LoopContext::new(
        provider,
        tools,
        Arc::clone(&session) as Arc<dyn crate::Session>,
        bus,
        model.clone(),
        agent_id.clone(),
    );
    loop_context.provider_name = provider_name;
    loop_context.live_parents = Some(Arc::clone(&parents));
    if let Some(approver) = approver {
        loop_context = loop_context
            .with_approver(approver)
            .with_approval_rules(crate::interaction::approval_rules::Rules::new());
    }
    loop_context.accepts_images = attachments.is_some();
    loop_context.attachments = attachments;
    let context = Arc::new(loop_context);
    let _parent = parents.publish(agent_id.as_str(), Arc::clone(&context));
    session
        .append(crate::SessionEvent::model_selection(
            crate::core::agent::ModelSelection::new("sdk", model),
        ))
        .await
        .map_err(|error| format!("turn failed: {error}"))?;
    let mut failure = None;
    let mut stream = std::pin::pin!(crate::core::agent_loop::run_blocks(
        context,
        blocks,
        cancel.clone()
    ));
    while let Some(step) = stream.next().await {
        if let Err(error) = step
            && !matches!(
                error,
                crate::LoopError::Cancelled | crate::LoopError::Llm(crate::LlmError::Cancelled)
            )
            && failure.is_none()
        {
            failure = Some(error.to_string());
        }
    }
    if cancel.is_cancelled() {
        return Ok(());
    }
    if let Some(message) = failure {
        emit_new_session_events(&session, &session_id, before, &notifications).await;
        return Err(format!("turn failed: {message}"));
    }
    emit_new_session_events(&session, &session_id, before, &notifications).await;
    Ok(())
}

fn notify(sink: &Arc<Mutex<Option<mpsc::Sender<String>>>>, method: &str, params: Value) {
    let sender = sink
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(sender) = sender else {
        return;
    };
    let frame = json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
    });
    let _ = sender.send(format!("{frame}\n"));
}

async fn emit_new_session_events(
    session: &Arc<dyn crate::Session>,
    session_id: &str,
    before: usize,
    notifications: &Arc<Mutex<Option<mpsc::Sender<String>>>>,
) {
    let Ok(events) = session.replay().await else {
        return;
    };
    let sink = notifications
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let Some(sink) = sink else {
        return;
    };
    for event in events.into_iter().skip(before) {
        let Ok(event) = serde_json::to_value(event) else {
            continue;
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session.event",
            "params": { "sessionId": session_id, "event": event },
        });
        let _ = sink.send(format!("{frame}\n"));
    }
}

struct SdkApprover {
    sink: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    waiters: Arc<
        Mutex<
            BTreeMap<String, tokio::sync::oneshot::Sender<crate::interaction::approval::Decision>>,
        >,
    >,
    ids: Arc<AtomicU64>,
}

impl crate::interaction::approval::Approver for SdkApprover {
    fn ask(
        &self,
        request: crate::interaction::approval::Request,
    ) -> crate::core::scope::BoxFut<
        Result<crate::interaction::approval::Decision, crate::interaction::approval::ApprovalError>,
    > {
        let sink = self
            .sink
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(sink) = sink else {
            return Box::pin(async {
                Err(crate::interaction::approval::ApprovalError::NoApprover)
            });
        };
        let id = format!("sdk-approval-{}", self.ids.fetch_add(1, Ordering::Relaxed));
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone(), sender);
        let params = json!({
            "sessionId": request.session_id,
            "toolName": request.action,
            "callId": request.call_id,
            "reason": request.detail.or(Some(request.description)),
        });
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "approval/request",
            "params": params,
        });
        if sink.send(format!("{frame}\n")).is_err() {
            let _ = self
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return Box::pin(async {
                Err(crate::interaction::approval::ApprovalError::NoApprover)
            });
        }
        let waiters = Arc::clone(&self.waiters);
        let timeout = request.timeout;
        Box::pin(async move {
            match tokio::time::timeout(timeout, receiver).await {
                Ok(Ok(decision)) => Ok(decision),
                Ok(Err(_)) => Err(crate::interaction::approval::ApprovalError::NoApprover),
                Err(_) => {
                    let _ = waiters
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&id);
                    Ok(crate::interaction::approval::Decision::denied_because(
                        "the approval prompt timed out",
                    ))
                }
            }
        })
    }
}

fn required_string(params: &Value, name: &str) -> Result<String, Fault> {
    match params.get(name).and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => Err(Fault::internal(format!(
            "{name} must be a non-empty string"
        ))),
    }
}

fn admit_time_zone(value: Option<&str>) -> Result<(), Fault> {
    let Some(value) = value else {
        return Ok(());
    };
    if canonical_client_time_zone(value).is_none() {
        return Err(Fault::internal(format!(
            "timeZone must be UTC or a valid IANA Area/Location name: {value:?}"
        )));
    }
    Ok(())
}

fn resolve_directory(raw: &str) -> Result<PathBuf, Fault> {
    let path = PathBuf::from(raw);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|_| Fault::internal("protocol"))?
            .join(path)
    };
    Ok(normalize_path(&absolute))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn query_content(value: Option<&Value>) -> Result<(), Fault> {
    let Some(blocks) = value.and_then(Value::as_array) else {
        return Err(Fault::internal(
            "session/query requires a non-empty contentBlocks array",
        ));
    };
    if blocks.is_empty() {
        return Err(Fault::internal(
            "session/query requires a non-empty contentBlocks array",
        ));
    }
    let mut saw_content = false;
    for block in blocks {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            return Err(Fault::internal("SDK content blocks require a string type"));
        };
        if kind == "text" {
            let Some(object) = block.as_object() else {
                return Err(Fault::internal(
                    "SDK text blocks require only type and string text",
                ));
            };
            if object.get("text").and_then(Value::as_str).is_none()
                || object.keys().any(|key| key != "type" && key != "text")
            {
                return Err(Fault::internal(
                    "SDK text blocks require only type and string text",
                ));
            }
            if object
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                saw_content = true;
            }
            continue;
        }
        if kind == "image" && block.get("data").is_some() {
            let mime = block.get("mimeType").and_then(Value::as_str);
            let supported = matches!(
                mime,
                Some("image/png" | "image/jpeg" | "image/webp" | "image/gif")
            );
            let name_ok = block.get("name").is_none_or(|name| name.is_string());
            let keys_ok = block.as_object().is_some_and(|object| {
                object
                    .keys()
                    .all(|key| matches!(key.as_str(), "type" | "data" | "mimeType" | "name"))
            });
            if !block.get("data").is_some_and(Value::is_string)
                || !supported
                || !name_ok
                || !keys_ok
            {
                return Err(Fault::internal(
                    "SDK encoded images require string data, a supported mimeType and an optional string name",
                ));
            }
            saw_content = true;
            continue;
        }
        if kind == "image"
            && block
                .get("attachment")
                .is_none_or(|value| !value.is_object())
        {
            return Err(Fault::internal(
                "SDK image blocks require encoded data or a durable attachment reference",
            ));
        }
        saw_content = true;
    }
    if !saw_content {
        return Err(Fault::internal(
            "session/query requires non-blank text or non-text content",
        ));
    }
    Ok(())
}

fn blank_session(
    cwd: PathBuf,
    lane: Option<Arc<Lane>>,
    log: Option<Arc<dyn crate::Session>>,
) -> Session {
    Session {
        cwd,
        queued: Vec::new(),
        lane,
        log,
        goal: Mutex::new(crate::goal::GoalState::new()),
    }
}

fn command_receipt(command_id: &str, kind: &str, text: &str) -> Value {
    json!({
        "kind": "command",
        "execution": {
            "commandId": command_id,
            "result": { "kind": kind, "text": text }
        }
    })
}

/// `/compact` with no arguments and `/goal` are the native commands this runtime executes.
///
/// Any other slash line stays a prompt. Upstream does the same when the command registry does not
/// claim the text.
fn native_query(blocks: Option<&Value>) -> Result<Option<crate::core::commands::Command>, Fault> {
    let Some(blocks) = blocks.and_then(Value::as_array) else {
        return Ok(None);
    };
    let Some(text) = blocks.iter().find_map(|block| {
        (block.get("type").and_then(Value::as_str) == Some("text"))
            .then(|| block.get("text").and_then(Value::as_str))
            .flatten()
    }) else {
        return Ok(None);
    };
    if !text.trim().starts_with('/') {
        return Ok(None);
    }
    let Some(command) = crate::core::commands::parse(text) else {
        return Ok(None);
    };
    let claimed = match &command {
        crate::core::commands::Command::Compact(rest) if rest.is_empty() => true,
        crate::core::commands::Command::Goal(_) => true,
        _ => false,
    };
    if !claimed {
        return Ok(None);
    }
    let text_blocks = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .count();
    if text_blocks != 1 {
        return Err(Fault::internal(
            "Native SDK commands require one text block and optional encoded image blocks",
        ));
    }
    Ok(Some(command))
}

fn admit_sdk_blocks(
    blocks: Option<&Value>,
    store: Option<&crate::attachment::FileStore>,
) -> Result<Vec<crate::ContentBlock>, Fault> {
    use crate::attachment::ImageShelf as _;

    let Some(blocks) = blocks.and_then(Value::as_array) else {
        return Err(Fault::internal("contentBlocks must be an array"));
    };
    if blocks.is_empty() {
        return Err(Fault::internal("contentBlocks must not be empty"));
    }
    let mut admitted = Vec::new();
    let mut saw_content = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    saw_content = true;
                }
                admitted.push(crate::ContentBlock::Text {
                    text: text.to_owned(),
                });
            }
            Some("image") => {
                let Some(store) = store else {
                    return Err(Fault::internal(
                        "SDK image prompt requires an attachment store",
                    ));
                };
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::internal("image data must be canonical base64"))?;
                let media_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::internal("image mimeType must be a string"))?;
                let image = crate::attachment::EncodedImage {
                    data: data.to_owned(),
                    media_type: media_type.to_owned(),
                    name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                };
                let decoded =
                    crate::attachment::admit_image(&image, &crate::attachment::Limits::default())
                        .map_err(|error| Fault::internal(error.to_string()))?;
                let reference = store.insert("", decoded).map_err(|error| {
                    Fault::internal(format!("image persistence failed: {error}"))
                })?;
                admitted.push(crate::ContentBlock::Image {
                    attachment: reference.id,
                });
                saw_content = true;
            }
            _ => return Err(Fault::internal("unsupported content block")),
        }
    }
    if !saw_content {
        return Err(Fault::internal(
            "session/prompt requires non-blank text or non-text content",
        ));
    }
    Ok(admitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walk_contains(root: &std::path::Path, name: &str) -> bool {
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .file_name()
                    .and_then(|file| file.to_str())
                    .is_some_and(|file| file.contains(name))
                {
                    return true;
                }
            }
        }
        false
    }

    #[test]
    fn an_image_prompt_is_stored_before_it_is_queued() {
        let server = Server::new();
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let image = json!({
            "sessionId": "pic",
            "contentBlocks": [{
                "type": "image",
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                "mimeType": "image/png"
            }]
        });
        let missing = server.handle("session/prompt", &image).expect_err("store");
        assert!(missing.message.contains("attachment store"));

        let root = std::env::temp_dir().join(format!("girder-sdk-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(crate::attachment::FileStore::open(&root).expect("store"));
        let server = Server::new().attachments(Arc::clone(&store));
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        server.handle("session/prompt", &image).expect("image");
        let blocks = server
            .sessions
            .lock()
            .expect("sessions")
            .get("pic")
            .expect("session")
            .queued
            .first()
            .expect("queued")
            .1
            .clone();
        let attachment = match blocks.as_slice() {
            [crate::ContentBlock::Image { attachment }] => attachment.clone(),
            other => panic!("expected one image block, got {other:?}"),
        };
        assert!(attachment.starts_with("sha256:"));
        let hex = attachment.trim_start_matches("sha256:");
        let stored = walk_contains(&root, hex);
        assert!(stored, "the image bytes must be in the attachment store");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_goal_command_changes_session_state_and_compact_stays_unconfigured() {
        let server = Server::new();
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let created = server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "goal",
                    "contentBlocks": [{ "type": "text", "text": "/goal Verify the change." }]
                }),
            )
            .expect("create");
        assert_eq!(created["kind"], "command");
        assert_eq!(created["execution"]["result"]["kind"], "success");
        assert!(
            created["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Verify the change.")
        );
        let shown = server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "goal",
                    "contentBlocks": [{ "type": "text", "text": "/goal" }]
                }),
            )
            .expect("show");
        assert!(
            shown["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("Verify the change.")
        );
        let compact = server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "goal",
                    "contentBlocks": [{ "type": "text", "text": "/compact" }]
                }),
            )
            .expect("compact");
        assert_eq!(compact["kind"], "command");
        assert_eq!(compact["execution"]["result"]["kind"], "error");
        assert!(
            compact["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("not configured")
        );
        let attached = server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "goal",
                    "contentBlocks": [
                        { "type": "text", "text": "/compact" },
                        { "type": "image", "data": "AQ==", "mimeType": "image/png" }
                    ]
                }),
            )
            .expect("attachment");
        assert_eq!(
            attached["execution"]["result"]["text"],
            "/compact does not accept attachments"
        );
        let queued = server
            .sessions
            .lock()
            .expect("sessions")
            .get("goal")
            .expect("session")
            .queued
            .len();
        assert_eq!(queued, 0);
    }

    #[test]
    fn initialize_then_prompt_returns_a_receipt_without_an_assistant_message() {
        let server = Server::new();
        assert!(server.handle("session/prompt", &json!({})).is_err());
        let ready = server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        assert_eq!(ready["serverInfo"]["name"], "deepseek-harness-sdk-runtime");
        let receipt = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "hello" }] }),
            )
            .expect("prompt");
        assert!(
            receipt["messageId"]
                .as_str()
                .unwrap_or("")
                .starts_with("msg-")
        );
        assert!(!receipt.to_string().contains("assistant"));
        let queued = server
            .sessions
            .lock()
            .expect("sessions")
            .get("s1")
            .expect("session")
            .queued
            .len();
        assert_eq!(queued, 1);
        let query = server
            .handle(
                "session/query",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "/help" }] }),
            )
            .expect("unclaimed slash stays a prompt");
        assert_eq!(query["kind"], "prompt");
        let zone = server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "s1",
                    "contentBlocks": [{ "type": "text", "text": "zoned" }],
                    "timeZone": "Not/A_Real_Zone"
                }),
            )
            .expect_err("zone");
        assert!(zone.message.contains("Area/Location"));
        let resume = server
            .handle(
                "session/resume",
                &json!({ "sessionId": "missing", "extra": true }),
            )
            .expect_err("resume");
        assert!(resume.message.contains("unknown session/resume parameter"));
        server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect("idle");
        let cwd = server
            .handle(
                "session/working-directory/get",
                &json!({ "sessionId": "fresh" }),
            )
            .expect("cwd");
        assert_eq!(cwd["cwd"], "/tmp");
        assert!(
            server
                .handle(
                    "session/working-directory/set",
                    &json!({ "sessionId": "fresh", "path": "/no/such/girder-sdk-dir" }),
                )
                .is_err()
        );
        assert!(
            server
                .handle("session/resume", &json!({ "sessionId": "missing" }))
                .is_err()
        );
        server.handle("shutdown", &json!({})).expect("shutdown");
        assert!(
            server
                .handle("session/wait", &json!({ "sessionId": "s1" }))
                .is_err()
        );
    }

    #[test]
    fn a_mounted_provider_answers_before_wait_returns() {
        let server = Server::with_provider(Arc::new(ScriptedProvider), "test-model");
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let receipt = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "hello" }] }),
            )
            .expect("prompt");
        assert!(
            receipt["messageId"]
                .as_str()
                .unwrap_or("")
                .starts_with("msg-")
        );
        server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect("wait");
        let log = Arc::clone(
            &server
                .sessions
                .lock()
                .expect("sessions")
                .get("s1")
                .expect("session")
                .lane
                .as_ref()
                .expect("lane")
                .log,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let text = runtime.block_on(async {
            log.replay()
                .await
                .expect("replay")
                .into_iter()
                .filter_map(|event| match event {
                    crate::SessionEvent::AssistantMessage { message } => Some(
                        message
                            .content
                            .into_iter()
                            .filter_map(|block| match block {
                                crate::ContentBlock::Text { text } => Some(text),
                                _ => None,
                            })
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect::<String>()
        });
        assert_eq!(text, "answer");
    }

    #[test]
    fn a_mounted_provider_publishes_session_events() {
        let server = Server::with_provider(Arc::new(ScriptedProvider), "test-model");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "hello" }] }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect("wait");
        let mut saw_session_event = false;
        for _ in 0..8 {
            let Ok(line) = receiver.recv_timeout(std::time::Duration::from_secs(1)) else {
                break;
            };
            let frame: Value = serde_json::from_str(line.trim()).expect("notification");
            if frame["method"] == "session.event" && frame["params"]["sessionId"] == "s1" {
                saw_session_event = true;
                break;
            }
        }
        assert!(saw_session_event);
    }

    #[test]
    fn an_sdk_approval_response_settles_its_waiter() {
        let server = Server::new();
        let (sender, _receiver) = tokio::sync::oneshot::channel();
        server
            .permission_waiters
            .lock()
            .expect("waiters")
            .insert("sdk-approval-1".to_owned(), sender);
        server.resolve_response(
            &json!("sdk-approval-1"),
            Some(&json!({ "outcome": "allowed-once" })),
            None,
        );
        assert!(
            server
                .permission_waiters
                .lock()
                .expect("waiters")
                .is_empty()
        );
    }

    #[test]
    fn wait_reports_a_provider_failure() {
        let server = Server::with_provider(Arc::new(FailingProvider), "test-model");
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "hello" }] }),
            )
            .expect("prompt");
        let error = server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect_err("failure");
        assert!(
            error.message.contains("provider failed"),
            "{}",
            error.message
        );
    }

    #[test]
    fn resume_reopens_a_persisted_turn() {
        let root = std::env::temp_dir().join(format!("girder-sdk-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let catalog = Arc::new(crate::DirectoryCatalog::new(&root));
        let first = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(Arc::clone(&catalog) as Arc<dyn crate::SessionCatalog>);
        first
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        first
            .handle(
                "session/prompt",
                &json!({ "sessionId": "saved-turn", "contentBlocks": [{ "type": "text", "text": "remember" }] }),
            )
            .expect("prompt");
        first
            .handle("session/wait", &json!({ "sessionId": "saved-turn" }))
            .expect("wait");
        drop(first);

        let second =
            Server::with_provider(Arc::new(ScriptedProvider), "test-model").persist(catalog);
        second
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        second
            .handle("session/resume", &json!({ "sessionId": "saved-turn" }))
            .expect("resume");
        let log = Arc::clone(
            &second
                .sessions
                .lock()
                .expect("sessions")
                .get("saved-turn")
                .expect("session")
                .lane
                .as_ref()
                .expect("lane")
                .log,
        );
        assert_eq!(assistant_text(&log), "answer");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_rejects_a_subagent_session_and_a_permission_override() {
        let root =
            std::env::temp_dir().join(format!("girder-sdk-resume-child-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let catalog = crate::DirectoryCatalog::new(&root);
        use crate::SessionCatalog as _;
        futures::executor::block_on(catalog.create_with_header(
            "saved-child",
            crate::SessionHeaderMeta {
                created_at: 1,
                cwd: Some(root.display().to_string()),
                origin: Some("subagent".to_owned()),
                parent_session: Some("creator".to_owned()),
                ..crate::SessionHeaderMeta::default()
            },
        ))
        .expect("child");
        let server = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(Arc::new(catalog));
        server
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let child = server
            .handle("session/resume", &json!({ "sessionId": "saved-child" }))
            .expect_err("subagent");
        assert!(
            child.message.contains("resume its root session instead"),
            "{}",
            child.message
        );
        assert!(
            !server
                .sessions
                .lock()
                .expect("sessions")
                .contains_key("saved-child")
        );
        let mode = server
            .handle(
                "session/resume",
                &json!({ "sessionId": "saved-turn", "permissionMode": "workspace-write" }),
            )
            .expect_err("permission");
        assert!(
            mode.message.contains("permission-presets service"),
            "{}",
            mode.message
        );
        assert!(
            !server
                .sessions
                .lock()
                .expect("sessions")
                .contains_key("saved-turn")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_records_an_offered_permission_preset() {
        let root =
            std::env::temp_dir().join(format!("girder-sdk-resume-preset-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let catalog = crate::DirectoryCatalog::new(&root);
        use crate::SessionCatalog as _;
        futures::executor::block_on(catalog.create_with_header(
            "saved-mode",
            crate::SessionHeaderMeta {
                created_at: 1,
                cwd: Some(root.display().to_string()),
                ..crate::SessionHeaderMeta::default()
            },
        ))
        .expect("session");
        let catalog: Arc<dyn crate::SessionCatalog> = Arc::new(catalog);
        let init = json!({ "cwd": root, "provider": "deepseek", "model": "test-model" });

        let unknown = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(Arc::clone(&catalog))
            .with_permission_presets(
                crate::credentials::permission_presets_rpc::default_catalogue(),
            );
        unknown.handle("initialize", &init).expect("init");
        let rejected = unknown
            .handle(
                "session/resume",
                &json!({ "sessionId": "saved-mode", "permissionMode": "not-a-preset" }),
            )
            .expect_err("unknown preset");
        assert!(
            rejected.message.contains("unknown permission preset"),
            "{}",
            rejected.message
        );
        assert!(
            !unknown
                .sessions
                .lock()
                .expect("sessions")
                .contains_key("saved-mode")
        );

        let mut held_back = crate::credentials::permissions::Catalogue::builtin();
        held_back.set_available("danger-full-access", false);
        let unavailable = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(Arc::clone(&catalog))
            .with_permission_presets(Arc::new(held_back));
        unavailable.handle("initialize", &init).expect("init");
        let denied = unavailable
            .handle(
                "session/resume",
                &json!({ "sessionId": "saved-mode", "permissionMode": "danger-full-access" }),
            )
            .expect_err("unavailable preset");
        assert!(
            denied.message.contains("not available"),
            "{}",
            denied.message
        );
        assert!(
            !unavailable
                .sessions
                .lock()
                .expect("sessions")
                .contains_key("saved-mode")
        );

        let server = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(Arc::clone(&catalog))
            .with_permission_presets(
                crate::credentials::permission_presets_rpc::default_catalogue(),
            );
        server.handle("initialize", &init).expect("init");
        server
            .handle(
                "session/resume",
                &json!({ "sessionId": "saved-mode", "permissionMode": "workspace-write" }),
            )
            .expect("resume");
        let log = Arc::clone(
            server
                .sessions
                .lock()
                .expect("sessions")
                .get("saved-mode")
                .expect("session")
                .log
                .as_ref()
                .expect("log"),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let events = runtime.block_on(log.replay()).expect("replay");
        assert!(events.iter().any(|event| matches!(
            event,
            crate::SessionEvent::PermissionPreset { preset } if preset == "workspace-write"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            crate::SessionEvent::SandboxMode { mode, source }
                if mode == "workspace-write" && source.as_deref() == Some("sdk")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            crate::SessionEvent::ApprovalPolicy { policy } if policy == "ask"
        )));

        let again = Server::with_provider(Arc::new(ScriptedProvider), "test-model")
            .persist(catalog)
            .with_permission_presets(
                crate::credentials::permission_presets_rpc::default_catalogue(),
            );
        again.handle("initialize", &init).expect("init");
        again
            .handle(
                "session/resume",
                &json!({ "sessionId": "saved-mode", "permissionMode": "workspace-write" }),
            )
            .expect("resume again");
        let again_log = Arc::clone(
            again
                .sessions
                .lock()
                .expect("sessions")
                .get("saved-mode")
                .expect("session")
                .log
                .as_ref()
                .expect("log"),
        );
        let replayed = runtime.block_on(again_log.replay()).expect("replay");
        assert_eq!(
            replayed
                .iter()
                .filter(|event| matches!(event, crate::SessionEvent::PermissionPreset { .. }))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_child_with_a_parent_notifies_start_and_its_real_outcome() {
        let server = Server::new();
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let child = child_agent("child-1");
        server
            .children
            .insert_for("parent-1", "child-1", Arc::clone(&child));
        let started: Value = serde_json::from_str(
            receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("started")
                .trim(),
        )
        .expect("started json");
        assert_eq!(started["method"], "subagent.started");
        assert_eq!(started["params"]["parentSessionId"], "parent-1");
        assert_eq!(started["params"]["childSessionId"], "child-1");

        server
            .children
            .finish("parent-1", "child-1", "ok", "completed", Some("deepseek"));
        let finished: Value = serde_json::from_str(
            receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("finished")
                .trim(),
        )
        .expect("finished json");
        assert_eq!(finished["method"], "subagent.finished");
        assert_eq!(finished["params"]["status"], "ok");
        assert_eq!(finished["params"]["stopReason"], "completed");
        assert_eq!(finished["params"]["provider"], "deepseek");
        assert_eq!(finished["params"]["parentSessionId"], "parent-1");
        assert_eq!(finished["params"]["childSessionId"], "child-1");

        server
            .children
            .insert("orphan", child_agent("orphan"));
        assert!(
            receiver.try_recv().is_err(),
            "a child with no parent does not emit a start notification"
        );
        server
            .children
            .finish("parent-1", "orphan", "ok", "completed", None);
        assert!(
            receiver.try_recv().is_err(),
            "a finish without a provider does not invent one"
        );
    }

    fn child_agent(id: &str) -> Arc<crate::Agent> {
        Arc::new(crate::Agent::new(crate::AgentSpec::root(
            crate::SessionId::new(id).expect("session id"),
            crate::AgentOptions::new("deepseek", "test"),
        )))
    }

    fn assistant_text(log: &Arc<dyn crate::Session>) -> String {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            log.replay()
                .await
                .expect("replay")
                .into_iter()
                .filter_map(|event| match event {
                    crate::SessionEvent::AssistantMessage { message } => Some(
                        message
                            .content
                            .into_iter()
                            .filter_map(|block| match block {
                                crate::ContentBlock::Text { text } => Some(text),
                                _ => None,
                            })
                            .collect::<String>(),
                    ),
                    _ => None,
                })
                .collect::<String>()
        })
    }

    struct ScriptedProvider;

    impl crate::LlmProvider for ScriptedProvider {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            Box::pin(async move {
                let chunks = vec![
                    crate::StreamChunk::BlockStart {
                        index: 0,
                        block_type: "text".to_owned(),
                    },
                    crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "answer".to_owned(),
                    },
                    crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "answer".to_owned(),
                        },
                    },
                    crate::StreamChunk::Finish {
                        reason: crate::FinishReason::Stop,
                    },
                ];
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct FailingProvider;

    impl crate::LlmProvider for FailingProvider {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            Box::pin(async { Err(crate::LlmError::Provider("provider failed".to_owned())) })
        }
    }
}
