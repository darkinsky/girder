//! Automation-only Agent Client Protocol methods.
//!
//! The session table is real: create, list, resume, close, and cancel update it. A prompt is admitted
//! with the upstream content rules first. A mounted provider then runs one agent turn on that
//! session's log and returns its stop reason. Without a provider the admitted prompt still refuses,
//! and no turn is invented.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use tokio_util::sync::CancellationToken;

use serde_json::{Value, json};

use super::jsonrpc::Fault;

/// The one protocol version this bridge speaks.
pub const PROTOCOL_VERSION: u64 = 1;

const PAGE_SIZE: usize = 100;

struct Record {
    id: String,
    cwd: String,
    created_at: u64,
    active: bool,
    /// The model this session will request. Empty when no provider is mounted.
    model: Option<String>,
    reasoning_effort: Option<String>,
    mcp_servers: Value,
    mcp: Option<Arc<crate::McpRegistry>>,
    /// Durable log for prompts this session has actually run.
    log: Arc<crate::MemorySession>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredSession {
    id: String,
    cwd: String,
    #[serde(rename = "createdAt")]
    created_at: u64,
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    mcp_servers: Value,
    events: Vec<crate::SessionEvent>,
}

struct Runner {
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
}

struct PermissionReply {
    approved: bool,
}

type PermissionWaiters =
    Arc<Mutex<BTreeMap<String, tokio::sync::oneshot::Sender<PermissionReply>>>>;

struct AcpApprover {
    sink: mpsc::Sender<String>,
    waiters: PermissionWaiters,
    ids: Arc<AtomicU64>,
}

/// In-process ACP session table.
pub struct Server {
    records: Mutex<BTreeMap<String, Record>>,
    /// The turn currently inside `session/prompt`, keyed by session id.
    flights: Mutex<BTreeMap<String, CancellationToken>>,
    runner: Option<Runner>,
    /// Directory of closed and resumable session files. Absent for an in-memory bridge.
    root: Option<std::path::PathBuf>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    notifications: Mutex<Option<mpsc::Sender<String>>>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
    /// How many known sessions have received `session/cancel`.
    cancelled: AtomicU64,
    clock: AtomicU64,
    page_size: usize,
}

impl Server {
    /// An empty, open bridge.
    #[must_use]
    pub fn new() -> Self {
        Self::with_page_size(PAGE_SIZE)
    }

    fn with_page_size(page_size: usize) -> Self {
        Self {
            records: Mutex::new(BTreeMap::new()),
            flights: Mutex::new(BTreeMap::new()),
            runner: None,
            root: None,
            image_store: None,
            notifications: Mutex::new(None),
            permission_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            permission_ids: Arc::new(AtomicU64::new(1)),
            cancelled: AtomicU64::new(0),
            clock: AtomicU64::new(1),
            page_size: page_size.max(1),
        }
    }

    /// A bridge whose admitted prompts run on `provider`.
    ///
    /// A missing provider stays on [`Self::new`]: this constructor is the only way a prompt becomes
    /// a turn. `model` is the id sent with each request.
    #[must_use]
    pub fn with_provider(provider: Arc<dyn crate::LlmProvider>, model: impl Into<String>) -> Self {
        let mut server = Self::new();
        server.runner = Some(Runner {
            provider,
            model: model.into(),
        });
        server
    }

    /// Remembers sessions under `root` so a later bridge can list and resume them.
    ///
    /// The directory is created when it is missing. A session file is written at creation, after
    /// every prompt, and when the session closes. Listing hides sessions this process still has
    /// active; a restarted process therefore sees every session the previous process created.
    #[must_use]
    pub fn persist_under(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        let root = root.into();
        let _ = std::fs::create_dir_all(&root);
        if let Ok(entries) = std::fs::read_dir(&root) {
            for entry in entries.flatten() {
                if let Some(stored) = read_stored(&entry.path()) {
                    self.clock
                        .fetch_max(stored.created_at.saturating_add(1), Ordering::Relaxed);
                }
            }
        }
        self.root = Some(root);
        self.image_store =
            crate::attachment::FileStore::open(crate::attachment::file::environment_root())
                .ok()
                .map(Arc::new);
        self
    }

    /// Sends ACP `session/update` notifications to the transport when one is attached.
    pub(crate) fn attach_notification_sink(&self, sink: mpsc::Sender<String>) {
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    pub(crate) fn resolve_permission(
        &self,
        id: &Value,
        result: Option<&Value>,
        _error: Option<&Value>,
    ) {
        let Some(id) = id.as_str() else {
            return;
        };
        let sender = self
            .permission_waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        let Some(sender) = sender else {
            return;
        };
        let option_id = result
            .and_then(|value| value.get("outcome"))
            .and_then(|value| value.get("optionId").or_else(|| value.get("optionID")))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let approved = matches!(
            option_id,
            "allow_once" | "allow_always" | "approve" | "approved"
        ) || result
            .and_then(|value| value.get("outcome"))
            .and_then(Value::as_str)
            .is_some_and(|outcome| matches!(outcome, "approved" | "allow"));
        let _ = sender.send(PermissionReply { approved });
    }

    /// Dispatches one ACP method.
    ///
    /// # Errors
    ///
    /// Invalid parameters are `-32602`. A missing agent runner, or a turn that fails, is `-32603`.
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        match method {
            "initialize" => Ok(self.initialize()),
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(params),
            "session/list" => self.list_sessions(params),
            "session/resume" => self.resume_session(params),
            "session/close" => self.close_session(params),
            "session/set_config_option" | "session/setConfigOption" => self.set_config(params),
            "session/prompt" => self.prompt(params),
            "session/cancel" => {
                self.cancel(params);
                Ok(json!({}))
            }
            _ => Err(Fault::internal(format!("unknown ACP method: {method}"))),
        }
    }

    fn initialize(&self) -> Value {
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentInfo": { "name": "deepseek-harness-acp", "version": "0.0.1" },
            "agentCapabilities": {
                "mcpCapabilities": { "http": true },
                "promptCapabilities": {
                    "image": self.runner.is_some() && self.image_store.is_some(),
                    "audio": false,
                    "embeddedContext": false
                },
                "sessionCapabilities": { "close": {}, "list": {}, "resume": {} }
            },
            "authMethods": []
        })
    }

    fn new_session(&self, params: &Value) -> Result<Value, Fault> {
        let cwd = workspace_cwd(params)?;
        let mcp_servers = params
            .get("mcpServers")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mcp = start_mcp(&mcp_servers, &cwd)?;
        let id = uuid_v4()?;
        let created_at = self.clock.fetch_add(1, Ordering::Relaxed);
        let model = self.runner.as_ref().map(|runner| runner.model.clone());
        let reasoning_effort = model
            .as_deref()
            .and_then(default_reasoning_effort)
            .map(str::to_owned);
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id.clone(),
                Record {
                    id: id.clone(),
                    cwd,
                    created_at,
                    active: true,
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    mcp_servers,
                    mcp,
                    log: Arc::new(crate::MemorySession::new()),
                },
            );
        self.save_record(&id)?;
        Ok(json!({
            "sessionId": id,
            "configOptions": config_options(model.as_deref(), reasoning_effort.as_deref())
        }))
    }

    fn list_sessions(&self, params: &Value) -> Result<Value, Fault> {
        let filter = match params.get("cwd") {
            None | Some(Value::Null) => None,
            Some(value) => Some(absolute_cwd(value.as_str())?),
        };
        let cursor = decode_cursor(params.get("cursor"))?;
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live: std::collections::BTreeSet<_> = records.keys().cloned().collect();
        let mut entries: Vec<_> = records
            .values()
            .filter(|record| !record.active)
            .filter(|record| filter.as_ref().is_none_or(|cwd| record.cwd == *cwd))
            .map(|record| (record.created_at, record.id.clone(), record.cwd.clone()))
            .collect();
        drop(records);
        if let Some(root) = &self.root
            && let Ok(dir) = std::fs::read_dir(root)
        {
            for entry in dir.flatten() {
                let Some(stored) = read_stored(&entry.path()) else {
                    continue;
                };
                if live.contains(&stored.id) {
                    continue;
                }
                if filter.as_ref().is_some_and(|cwd| stored.cwd != *cwd) {
                    continue;
                }
                entries.push((stored.created_at, stored.id, stored.cwd));
            }
        }
        entries.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        let remaining: Vec<_> = entries
            .into_iter()
            .filter(|entry| {
                cursor
                    .as_ref()
                    .is_none_or(|cursor| after_cursor(entry, cursor))
            })
            .collect();
        let page: Vec<_> = remaining.iter().take(self.page_size).cloned().collect();
        let mut body = json!({
            "sessions": page.iter().map(|(_, id, cwd)| json!({
                "sessionId": id,
                "cwd": cwd
            })).collect::<Vec<_>>()
        });
        if remaining.len() > page.len()
            && let Some((created, id, _)) = page.last()
        {
            body["nextCursor"] = json!(encode_cursor(*created, id));
        }
        Ok(body)
    }

    fn resume_session(&self, params: &Value) -> Result<Value, Fault> {
        let cwd = workspace_cwd(params)?;
        let id = required_id(params, "sessionId")?;
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = records.get_mut(&id) {
            if record.active {
                return Err(Fault::invalid(format!("session is already active: {id}")));
            }
            if record.cwd != cwd {
                return Err(Fault::invalid(format!("session cwd does not match: {cwd}")));
            }
            record.active = true;
            let model = record.model.clone();
            let reasoning_effort = record.reasoning_effort.clone();
            drop(records);
            self.save_record(&id)?;
            return Ok(json!({
                "configOptions": config_options(model.as_deref(), reasoning_effort.as_deref())
            }));
        }
        drop(records);
        let Some(stored) = self.stored_session(&id) else {
            return Err(Fault::invalid(format!("session is not resumable: {id}")));
        };
        if stored.cwd != cwd {
            return Err(Fault::invalid(format!("session cwd does not match: {cwd}")));
        }
        let mcp_servers = params
            .get("mcpServers")
            .cloned()
            .unwrap_or_else(|| stored.mcp_servers.clone());
        let mcp = start_mcp(&mcp_servers, &stored.cwd)?;
        let log = Arc::new(crate::MemorySession::new());
        for event in stored.events {
            remember(&log, event);
        }
        let model = stored
            .model
            .or_else(|| self.runner.as_ref().map(|runner| runner.model.clone()));
        let reasoning_effort = stored.reasoning_effort.or_else(|| {
            model
                .as_deref()
                .and_then(default_reasoning_effort)
                .map(str::to_owned)
        });
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id.clone(),
                Record {
                    id: id.clone(),
                    cwd: stored.cwd,
                    created_at: stored.created_at,
                    active: true,
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    mcp_servers,
                    mcp,
                    log,
                },
            );
        self.save_record(&id)?;
        Ok(json!({
            "configOptions": config_options(model.as_deref(), reasoning_effort.as_deref())
        }))
    }

    fn close_session(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(&id) else {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        };
        if !record.active {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        }
        record.active = false;
        drop(records);
        self.save_record(&id)?;
        Ok(json!({}))
    }

    fn set_config(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let config_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
        let value = params.get("value").and_then(Value::as_str);
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(&id).filter(|record| record.active) else {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        };
        let Some(model) = record.model.clone() else {
            return Err(Fault::invalid(
                "ACP config options are not available in this deployment",
            ));
        };
        let Some(value) = value else {
            return Err(Fault::invalid(format!(
                "{config_id} requires a select value"
            )));
        };
        match config_id {
            "model" => {
                let Some(selected) = parse_model_option(value) else {
                    return Err(Fault::invalid(format!("unknown model option: {value}")));
                };
                if !offered_models(&model)
                    .iter()
                    .any(|model| model == &selected)
                {
                    return Err(Fault::invalid(format!("unknown model option: {value}")));
                }
                record.model = Some(selected);
            }
            "reasoning_effort" => {
                if !reasoning_efforts().iter().any(|(id, _)| *id == value) {
                    return Err(Fault::invalid(format!("unknown reasoning effort: {value}")));
                }
                record.reasoning_effort = Some(value.to_owned());
            }
            _ => {
                return Err(Fault::invalid(format!(
                    "unknown session config option: {config_id}"
                )));
            }
        }
        let model = record.model.clone().unwrap_or(model);
        let reasoning_effort = record.reasoning_effort.clone();
        drop(records);
        self.save_record(&id)?;
        Ok(json!({
            "configOptions": config_options(Some(&model), reasoning_effort.as_deref())
        }))
    }

    fn prompt(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let (log, model, reasoning_effort, mcp) = {
            let records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(record) = records.get(&id) else {
                return Err(Fault::invalid(format!("unknown session: {id}")));
            };
            if !record.active {
                return Err(Fault::invalid(format!("unknown session: {id}")));
            }
            (
                Arc::clone(&record.log),
                record.model.clone(),
                record.reasoning_effort.clone(),
                record.mcp.clone(),
            )
        };
        let admitted = admit_prompt_blocks(
            params.get("prompt").unwrap_or(&Value::Null),
            self.image_store.as_deref(),
        )?;
        let Some(runner) = &self.runner else {
            return Err(Fault::internal(
                "ACP prompt needs an agent runner; this deployment does not run a model turn",
            ));
        };
        let cancel = CancellationToken::new();
        let notifications = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        {
            let mut flights = self
                .flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if flights.contains_key(&id) {
                return Err(Fault::invalid(
                    "a prompt is already in flight for this session",
                ));
            }
            flights.insert(id.clone(), cancel.clone());
        }
        let _flight = FlightGuard {
            flights: &self.flights,
            id: id.clone(),
        };
        let outcome = drive_turn(
            Arc::clone(&runner.provider),
            model.unwrap_or_else(|| runner.model.clone()),
            id.clone(),
            log,
            admitted,
            cancel,
            notifications,
            mcp,
            self.image_store.clone(),
            reasoning_effort,
            Arc::clone(&self.permission_waiters),
            Arc::clone(&self.permission_ids),
        );
        let saved = self.save_record(&id);
        match outcome {
            Ok(value) => saved.map(|()| value),
            Err(error) => Err(error),
        }
    }

    fn cancel(&self, params: &Value) {
        let Some(id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let known = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id);
        if known {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
            if let Some(cancel) = self
                .flights
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(id)
            {
                cancel.cancel();
            }
        }
    }
}

/// Removes the in-flight mark however the prompt returns, including a panic in the caller.
struct FlightGuard<'a> {
    flights: &'a Mutex<BTreeMap<String, CancellationToken>>,
    id: String,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        self.flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

impl crate::interaction::approval::Approver for AcpApprover {
    fn ask(
        &self,
        request: crate::interaction::approval::Request,
    ) -> crate::core::scope::BoxFut<
        Result<crate::interaction::approval::Decision, crate::interaction::approval::ApprovalError>,
    > {
        let sink = self.sink.clone();
        let waiters = Arc::clone(&self.waiters);
        let id = format!(
            "acp-permission-{}",
            self.ids.fetch_add(1, Ordering::Relaxed)
        );
        Box::pin(async move {
            let Some(session_id) = request.session_id.filter(|id| !id.trim().is_empty()) else {
                return Err(crate::interaction::approval::ApprovalError::NoApprover);
            };
            let (sender, receiver) = tokio::sync::oneshot::channel();
            waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(id.clone(), sender);
            let sent = sink
                .send(format!(
                    "{}\n",
                    json!({
                        "jsonrpc": "2.0",
                        "id": id.clone(),
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": session_id,
                            "toolCall": {
                                "toolCallId": request.call_id,
                                "title": request.description,
                                "kind": "execute",
                                "status": "pending",
                                "rawInput": request.detail
                            },
                            "options": [
                                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "allow_always", "name": "Allow always", "kind": "allow_always" },
                                { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                            ]
                        }
                    })
                ))
                .is_ok();
            if !sent {
                waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&id);
                return Err(crate::interaction::approval::ApprovalError::NoApprover);
            }
            match tokio::time::timeout(request.timeout, receiver).await {
                Ok(Ok(reply)) if reply.approved => {
                    Ok(crate::interaction::approval::Decision::approved())
                }
                Ok(Ok(_)) => Ok(crate::interaction::approval::Decision::denied()),
                Ok(Err(_)) => Err(crate::interaction::approval::ApprovalError::NoApprover),
                Err(_) => {
                    waiters
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&id);
                    Ok(crate::interaction::approval::Decision::Denied {
                        by: crate::interaction::approval::DecidedBy::TimedOut,
                        reason: Some("the ACP permission request timed out".to_owned()),
                    })
                }
            }
        })
    }
}

fn drive_turn(
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
    session_id: String,
    session: Arc<crate::MemorySession>,
    admitted: Vec<crate::ContentBlock>,
    cancel: CancellationToken,
    notifications: Option<mpsc::Sender<String>>,
    mcp: Option<Arc<crate::McpRegistry>>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    reasoning_effort: Option<String>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
) -> Result<Value, Fault> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("acp-prompt".to_owned())
        .spawn(move || {
            let _ = sender.send(run_turn_blocking(
                provider,
                model,
                session_id,
                session,
                admitted,
                cancel,
                notifications,
                mcp,
                image_store,
                reasoning_effort,
                permission_waiters,
                permission_ids,
            ));
        })
        .map_err(|_| Fault::internal("turn failed: the agent runner could not start"))?;
    receiver
        .recv()
        .unwrap_or_else(|_| Err(Fault::internal("turn failed: the agent runner stopped")))
}

fn run_turn_blocking(
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
    session_id: String,
    session: Arc<crate::MemorySession>,
    admitted: Vec<crate::ContentBlock>,
    cancel: CancellationToken,
    notifications: Option<mpsc::Sender<String>>,
    mcp: Option<Arc<crate::McpRegistry>>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    reasoning_effort: Option<String>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
) -> Result<Value, Fault> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Fault::internal("turn failed: the agent runner could not start"))?;
    runtime.block_on(finish_turn(
        provider,
        model,
        session_id,
        session,
        admitted,
        cancel,
        notifications,
        mcp,
        image_store,
        reasoning_effort,
        permission_waiters,
        permission_ids,
    ))
}

async fn finish_turn(
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
    session_id: String,
    session: Arc<crate::MemorySession>,
    admitted: Vec<crate::ContentBlock>,
    cancel: CancellationToken,
    notifications: Option<mpsc::Sender<String>>,
    mcp: Option<Arc<crate::McpRegistry>>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    reasoning_effort: Option<String>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
) -> Result<Value, Fault> {
    use crate::Session as _;
    use futures::StreamExt as _;

    let agent_id = crate::AgentId::new(session_id.clone())
        .map_err(|_| Fault::internal("turn failed: the session id cannot name an agent"))?;
    let local_tools = Arc::new(crate::ToolRegistry::new());
    if let Some(mcp) = &mcp {
        crate::register_mcp_tools(&local_tools, mcp);
        crate::register_mcp_load_tools(&local_tools, mcp);
        crate::register_mcp_resource_tools(&local_tools, mcp);
    }
    let tools: Arc<dyn crate::ToolRegistryView> = local_tools;
    let selected_model = model.clone();
    let mut loop_context = crate::LoopContext::new(
        provider,
        tools,
        Arc::clone(&session) as Arc<dyn crate::Session>,
        Arc::new(crate::EventBus::new()),
        model,
        agent_id,
    );
    loop_context.accepts_images = image_store.is_some();
    loop_context.attachments = image_store;
    if let Some(sink) = notifications.clone() {
        let approver = Arc::new(AcpApprover {
            sink,
            waiters: permission_waiters,
            ids: permission_ids,
        });
        loop_context = loop_context
            .with_approver(approver)
            .with_approval_rules(crate::interaction::approval_rules::Rules::new());
    }
    let context = Arc::new(loop_context);
    let selection = crate::core::agent::ModelSelection::new("acp", selected_model);
    let selection = reasoning_effort
        .as_deref()
        .map_or(selection.clone(), |effort| selection.with_reasoning(effort));
    session
        .append(crate::SessionEvent::model_selection(selection))
        .await
        .map_err(|error| Fault::internal(format!("turn failed: {error}")))?;
    let mut saw_cancel = cancel.is_cancelled();
    let mut failure: Option<String> = None;
    let mut stream = std::pin::pin!(crate::core::agent_loop::run_blocks(
        context,
        admitted,
        cancel.clone()
    ));
    while let Some(step) = stream.next().await {
        match step {
            Ok(step) => {
                emit_step_update(notifications.as_ref(), &session_id, &session, &step).await;
            }
            Err(crate::LoopError::Cancelled)
            | Err(crate::LoopError::Llm(crate::LlmError::Cancelled)) => {
                saw_cancel = true;
            }
            Err(error) => {
                if failure.is_none() {
                    failure = Some(error.to_string());
                }
            }
        }
    }
    if cancel.is_cancelled() || saw_cancel {
        return Ok(json!({ "stopReason": "cancelled" }));
    }
    if let Some(message) = failure {
        return Err(Fault::internal(format!("turn failed: {message}")));
    }
    let events = session.replay().await.unwrap_or_default();
    let reason = events.iter().rev().find_map(|event| match event {
        crate::SessionEvent::TurnEnd { reason, .. } => Some(reason.clone()),
        _ => None,
    });
    match reason {
        None => Ok(json!({ "stopReason": "cancelled" })),
        Some(crate::TurnEndReason::Failed { message, code }) if code != "MAX_TOKENS" => {
            Err(Fault::internal(format!("turn failed: {message}")))
        }
        Some(reason) => Ok(json!({ "stopReason": stop_reason(&reason) })),
    }
}

async fn emit_step_update(
    sink: Option<&mpsc::Sender<String>>,
    session_id: &str,
    session: &crate::MemorySession,
    step: &crate::LoopStep,
) {
    use crate::Session as _;

    let Some(sink) = sink else {
        return;
    };
    let update = match step {
        crate::LoopStep::AssistantMessage(message) => {
            let message_id = session
                .replay()
                .await
                .ok()
                .and_then(|events| {
                    events.into_iter().rev().find_map(|event| match event {
                        crate::SessionEvent::AssistantMessage { message } => {
                            Some(message.id.to_string())
                        }
                        _ => None,
                    })
                })
                .unwrap_or_else(|| "assistant-message".to_owned());
            let mut updates = Vec::new();
            for block in &message.content {
                let Some((kind, text)) = (match block {
                    crate::ContentBlock::Text { text } if !text.is_empty() => {
                        Some(("agent_message_chunk", text.clone()))
                    }
                    crate::ContentBlock::Reasoning { text } if !text.is_empty() => {
                        Some(("agent_thought_chunk", text.clone()))
                    }
                    _ => None,
                }) else {
                    continue;
                };
                updates.push(json!({
                    "sessionUpdate": kind,
                    "messageId": message_id,
                    "content": { "type": "text", "text": text },
                }));
            }
            send_updates(sink, session_id, updates);
            return;
        }
        crate::LoopStep::ToolStarted { id, name } => json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": name,
            "kind": "other",
            "status": "in_progress",
            "rawInput": null,
        }),
        crate::LoopStep::ToolFinished {
            id,
            is_error,
            content,
        } => {
            let content = content
                .iter()
                .filter_map(|block| match block {
                    crate::ContentBlock::Text { text } => Some(json!({
                        "type": "content",
                        "content": { "type": "text", "text": text },
                    })),
                    _ => None,
                })
                .collect::<Vec<_>>();
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "status": if *is_error { "failed" } else { "completed" },
                "content": content,
            })
        }
        _ => return,
    };
    send_updates(sink, session_id, vec![update]);
}

fn send_updates(sink: &mpsc::Sender<String>, session_id: &str, updates: Vec<Value>) {
    for update in updates {
        let line = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            },
        });
        let _ = sink.send(format!("{line}\n"));
    }
}

/// Upstream `turnEndToStopReason`, for the endings this loop actually records.
///
/// `cancelled` is not produced here. Explicit `session/cancel` settles that reason before the
/// durable ending is read. A failed turn other than the output ceiling is rejected by the caller.
fn stop_reason(reason: &crate::TurnEndReason) -> &'static str {
    match reason {
        crate::TurnEndReason::Failed { code, .. } if code == "MAX_TOKENS" => "max_tokens",
        crate::TurnEndReason::Completed
        | crate::TurnEndReason::Aborted { .. }
        | crate::TurnEndReason::Blocked
        | crate::TurnEndReason::Budget
        | crate::TurnEndReason::Failed { .. } => "end_turn",
    }
}

fn workspace_cwd(params: &Value) -> Result<String, Fault> {
    let cwd = absolute_cwd(params.get("cwd").and_then(Value::as_str))?;
    match params.get("additionalDirectories") {
        None | Some(Value::Null) => Ok(cwd),
        Some(Value::Array(entries)) if entries.is_empty() => Ok(cwd),
        Some(Value::Array(_)) => Err(Fault::invalid("additionalDirectories is not supported")),
        Some(_) => Err(Fault::invalid("additionalDirectories is not supported")),
    }
}

/// Admit one ACP prompt into the single text block a runner would queue.
///
/// Upstream `admitAcpPrompt` for the baseline this bridge can actually check: adjacent text is
/// concatenated, a resource link becomes the bracketed reference, and audio, embedded resources,
/// images, and unknown blocks are invalid parameters. Images stay refused because `initialize`
/// advertises `promptCapabilities.image: false` and no attachment store is mounted. An admitted
/// body that is only whitespace is `empty prompt`.
#[cfg_attr(not(test), allow(dead_code))]
fn admit_prompt(prompt: &Value) -> Result<String, Fault> {
    let Some(blocks) = prompt.as_array() else {
        return Err(Fault::invalid("prompt must be an array"));
    };
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {}
            Some("resource_link")
                if block.get("name").is_some_and(Value::is_string)
                    && block.get("uri").is_some_and(Value::is_string) => {}
            Some("image") => {
                return Err(Fault::invalid(
                    "inline image prompts were not advertised by this connection",
                ));
            }
            Some("audio") => {
                return Err(Fault::invalid("audio prompt content is not supported"));
            }
            Some("resource") => {
                return Err(Fault::invalid(
                    "embedded resource prompt content is not supported",
                ));
            }
            _ => return Err(Fault::invalid("unsupported ACP prompt content")),
        }
    }
    let mut pending = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => pending.push_str(block["text"].as_str().unwrap_or("")),
            Some("resource_link") => {
                let name = serde_json::to_string(block["name"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                let uri = serde_json::to_string(block["uri"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                pending.push_str(&format!("\n[resource_link name={name} uri={uri}]\n"));
            }
            _ => {}
        }
    }
    if pending.trim().is_empty() {
        return Err(Fault::invalid("empty prompt"));
    }
    Ok(pending)
}

/// Admit ACP text, resource links, and inline images into model-facing core blocks.
///
/// Every image is decoded and checked before the first one is stored. The durable log receives
/// only content-addressed references, never the wire's base64 bytes.
fn admit_prompt_blocks(
    prompt: &Value,
    store: Option<&crate::attachment::FileStore>,
) -> Result<Vec<crate::ContentBlock>, Fault> {
    use crate::attachment::ImageShelf as _;

    let Some(blocks) = prompt.as_array() else {
        return Err(Fault::invalid("prompt must be an array"));
    };
    let mut images = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {
                images.push(None);
            }
            Some("resource_link")
                if block.get("name").is_some_and(Value::is_string)
                    && block.get("uri").is_some_and(Value::is_string) =>
            {
                images.push(None);
            }
            Some("image") => {
                let Some(store) = store else {
                    return Err(Fault::invalid(
                        "inline image prompts were not advertised by this connection",
                    ));
                };
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::invalid("image data must be canonical base64"))?;
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::invalid("image mimeType must be a string"))?;
                let image = crate::attachment::EncodedImage {
                    data: data.to_owned(),
                    media_type: mime_type.to_owned(),
                    name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                };
                let decoded =
                    crate::attachment::admit_image(&image, &crate::attachment::Limits::default())
                        .map_err(|error| Fault::invalid(error.to_string()))?;
                let _ = store;
                images.push(Some(decoded));
            }
            Some("audio") => {
                return Err(Fault::invalid("audio prompt content is not supported"));
            }
            Some("resource") => {
                return Err(Fault::invalid(
                    "embedded resource prompt content is not supported",
                ));
            }
            _ => return Err(Fault::invalid("unsupported ACP prompt content")),
        }
    }

    let mut output = Vec::new();
    let mut pending = String::new();
    let flush = |output: &mut Vec<crate::ContentBlock>, pending: &mut String| {
        if !pending.is_empty() {
            output.push(crate::ContentBlock::Text {
                text: std::mem::take(pending),
            });
        }
    };
    for (index, block) in blocks.iter().enumerate() {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => pending.push_str(block["text"].as_str().unwrap_or("")),
            Some("resource_link") => {
                let name = serde_json::to_string(block["name"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                let uri = serde_json::to_string(block["uri"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                pending.push_str(&format!("\n[resource_link name={name} uri={uri}]\n"));
            }
            Some("image") => {
                flush(&mut output, &mut pending);
                let Some(store) = store else {
                    return Err(Fault::invalid(
                        "inline image prompts were not advertised by this connection",
                    ));
                };
                let decoded = images[index]
                    .take()
                    .ok_or_else(|| Fault::internal("image admission lost its decoded payload"))?;
                let reference = store.insert("", decoded).map_err(|error| {
                    Fault::internal(format!("image persistence failed: {error}"))
                })?;
                output.push(crate::ContentBlock::Image {
                    attachment: reference.id,
                });
            }
            _ => {}
        }
    }
    flush(&mut output, &mut pending);
    if !output.iter().any(|block| match block {
        crate::ContentBlock::Text { text } => !text.trim().is_empty(),
        crate::ContentBlock::Image { .. } => true,
        _ => false,
    }) {
        return Err(Fault::invalid("empty prompt"));
    }
    Ok(output)
}

fn remember(log: &crate::MemorySession, event: crate::SessionEvent) {
    use crate::Session as _;
    drop(log.append(event));
}

fn config_options(model: Option<&str>, reasoning_effort: Option<&str>) -> Value {
    let Some(model) = model else {
        return json!([]);
    };
    let value = model_value(model);
    let mut options = vec![json!({
        "id": "model",
        "name": "Model",
        "category": "model",
        "type": "select",
        "currentValue": value,
        "options": [{
            "group": "girder",
            "name": "girder",
            "options": offered_models(model).into_iter().map(|name| json!({
                "value": model_value(&name),
                "name": name
            })).collect::<Vec<_>>()
        }]
    })];
    if let Some(reasoning_effort) = reasoning_effort {
        options.push(json!({
            "id": "reasoning_effort",
            "name": "Reasoning effort",
            "category": "thought_level",
            "type": "select",
            "currentValue": reasoning_effort,
            "options": reasoning_efforts().into_iter().map(|(id, name)| {
                json!({ "value": id, "name": name })
            }).collect::<Vec<_>>()
        }));
    }
    Value::Array(options)
}

fn reasoning_efforts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("off", "Off"),
        ("low", "Low"),
        ("high", "High"),
        ("max", "Max"),
    ]
}

fn default_reasoning_effort(model: &str) -> Option<&'static str> {
    model.contains("deepseek").then_some("high")
}

fn model_value(model: &str) -> String {
    serde_json::to_string(&json!(["girder", model])).unwrap_or_else(|_| "[]".to_owned())
}

/// Models the ACP selector may name.
///
/// The mounted model is always offered. A DeepSeek deployment also offers the two stable model ids,
/// because those are the ids this build's provider actually sends. Other providers stay on the
/// mounted id until a live provider catalogue is attached.
fn offered_models(model: &str) -> Vec<String> {
    let mut models = vec![model.to_owned()];
    if model.to_ascii_lowercase().contains("deepseek") {
        for extra in ["deepseek-chat", "deepseek-reasoner"] {
            if !models.iter().any(|known| known == extra) {
                models.push(extra.to_owned());
            }
        }
    }
    models
}

fn parse_model_option(value: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(value).ok()?;
    let pair = parsed.as_array()?;
    if pair.len() != 2 || pair.first().and_then(Value::as_str) != Some("girder") {
        return None;
    }
    pair.get(1)
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}

fn session_file(root: &Path, id: &str) -> std::path::PathBuf {
    let safe = !id.is_empty()
        && id.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        });
    let name = if safe {
        id.to_owned()
    } else {
        format!("{:016x}", simple_id_hash(id))
    };
    root.join(format!("{name}.json"))
}

fn simple_id_hash(id: &str) -> u64 {
    id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        hash.wrapping_mul(0x0000_0100_0000_01b3) ^ u64::from(byte)
    })
}

fn read_stored(path: &Path) -> Option<StoredSession> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

impl Server {
    fn stored_session(&self, id: &str) -> Option<StoredSession> {
        let root = self.root.as_ref()?;
        read_stored(&session_file(root, id))
    }

    fn save_record(&self, id: &str) -> Result<(), Fault> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get(id) else {
            return Ok(());
        };
        let stored = StoredSession {
            id: record.id.clone(),
            cwd: record.cwd.clone(),
            created_at: record.created_at,
            model: record.model.clone(),
            reasoning_effort: record.reasoning_effort.clone(),
            mcp_servers: record.mcp_servers.clone(),
            events: record.log.events(),
        };
        drop(records);
        let _ = std::fs::create_dir_all(root);
        let body = serde_json::to_vec(&stored)
            .map_err(|_| Fault::internal("session persistence failed"))?;
        let path = session_file(root, id);
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, body)
            .map_err(|_| Fault::internal("session persistence failed"))?;
        std::fs::rename(&temporary, &path)
            .map_err(|_| Fault::internal("session persistence failed"))
    }
}

/// Validate and start the MCP servers attached to one ACP session.
///
/// Stdio servers run through [`crate::McpSubprocess`]. HTTP servers run through [`crate::McpHttp`].
fn http_headers(
    value: Option<&Value>,
    index: usize,
) -> Result<std::collections::BTreeMap<String, String>, Fault> {
    match value {
        None | Some(Value::Null) => Ok(std::collections::BTreeMap::new()),
        Some(Value::Array(entries)) => {
            let mut headers = std::collections::BTreeMap::new();
            for entry in entries {
                let Some(entry) = entry.as_object() else {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}].headers must contain name/value entries"
                    )));
                };
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let value = entry.get("value").and_then(Value::as_str).unwrap_or("");
                if headers.insert(name.to_owned(), value.to_owned()).is_some() {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}].headers contains a duplicate entry"
                    )));
                }
            }
            Ok(headers)
        }
        Some(_) => Err(Fault::invalid(format!(
            "mcpServers[{index}].headers must be an array"
        ))),
    }
}

fn start_mcp(value: &Value, session_cwd: &str) -> Result<Option<Arc<crate::McpRegistry>>, Fault> {
    if value.is_null() {
        return Ok(None);
    }
    let Some(entries) = value.as_array() else {
        return Err(Fault::invalid("mcpServers must be an array"));
    };
    if entries.is_empty() {
        return Ok(None);
    }
    {
        let mut names = std::collections::BTreeSet::new();
        let registry = Arc::new(crate::McpRegistry::new());
        for (index, entry) in entries.iter().enumerate() {
            let Some(server) = entry.as_object() else {
                return Err(Fault::invalid(format!(
                    "mcpServers[{index}] is not an object"
                )));
            };
            let name = server.get("name").and_then(Value::as_str).unwrap_or("");
            if name.trim().is_empty() || name.chars().any(|character| character.is_control()) {
                return Err(Fault::invalid("mcpServers contains an invalid server name"));
            }
            if !names.insert(name.to_owned()) {
                return Err(Fault::invalid(format!(
                    "mcpServers contains duplicate normalized name: {name}"
                )));
            }
            match server.get("type").and_then(Value::as_str) {
                None => {
                    let command = server.get("command").and_then(Value::as_str).unwrap_or("");
                    if command.is_empty() || !Path::new(command).is_absolute() {
                        return Err(Fault::invalid(format!(
                            "mcpServers[{index}].command must be an absolute path"
                        )));
                    }
                    let args = match server.get("args") {
                        None | Some(Value::Null) => Vec::new(),
                        Some(Value::Array(args)) => args
                            .iter()
                            .map(|arg| {
                                arg.as_str().map(str::to_owned).ok_or_else(|| {
                                    Fault::invalid(format!(
                                        "mcpServers[{index}].args must contain only strings"
                                    ))
                                })
                            })
                            .collect::<Result<Vec<_>, _>>()?,
                        Some(_) => {
                            return Err(Fault::invalid(format!(
                                "mcpServers[{index}].args must be an array"
                            )));
                        }
                    };
                    let environment = match server.get("env") {
                        None | Some(Value::Null) => std::collections::BTreeMap::new(),
                        Some(Value::Array(entries)) => {
                            let mut environment = std::collections::BTreeMap::new();
                            for entry in entries {
                                let Some(entry) = entry.as_object() else {
                                    return Err(Fault::invalid(format!(
                                        "mcpServers[{index}].env must contain name/value entries"
                                    )));
                                };
                                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                                let value =
                                    entry.get("value").and_then(Value::as_str).unwrap_or("");
                                if name.is_empty()
                                    || name.contains('=')
                                    || name.contains('\0')
                                    || value.contains('\0')
                                    || environment
                                        .insert(name.to_owned(), value.to_owned())
                                        .is_some()
                                {
                                    return Err(Fault::invalid(format!(
                                        "mcpServers[{index}].env contains an invalid or duplicate entry"
                                    )));
                                }
                            }
                            environment
                        }
                        Some(_) => {
                            return Err(Fault::invalid(format!(
                                "mcpServers[{index}].env must be an array"
                            )));
                        }
                    };
                    registry
                        .add(
                            name.to_owned(),
                            Arc::new(
                                crate::McpSubprocess::new(command, args)
                                    .with_environment(environment)
                                    .with_current_dir(session_cwd),
                            ),
                        )
                        .map_err(|_| {
                            Fault::invalid(format!(
                                "mcpServers contains duplicate normalized name: {name}"
                            ))
                        })?;
                }
                Some("http" | "streamable-http") => {
                    let url = server.get("url").and_then(Value::as_str).unwrap_or("");
                    let headers = http_headers(server.get("headers"), index)?;
                    let transport = crate::McpHttp::new(name, url, headers).map_err(|error| {
                        Fault::invalid(format!("mcpServers[{index}].url is not usable: {error}"))
                    })?;
                    registry
                        .add(name.to_owned(), Arc::new(transport))
                        .map_err(|_| {
                            Fault::invalid(format!(
                                "mcpServers contains duplicate normalized name: {name}"
                            ))
                        })?;
                }
                Some(transport) => {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}] transport {transport} is not supported"
                    )));
                }
            }
        }
        for name in names {
            futures::executor::block_on(registry.start(&name)).map_err(|error| {
                Fault::internal(format!("MCP server `{name}` failed to start: {error}"))
            })?;
        }
        Ok(Some(registry))
    }
}

fn absolute_cwd(value: Option<&str>) -> Result<String, Fault> {
    let raw = value.unwrap_or("");
    let path = Path::new(raw);
    if raw.is_empty() || !path.is_absolute() {
        return Err(Fault::invalid(format!(
            "cwd must be an absolute path: {raw}"
        )));
    }
    Ok(raw.to_owned())
}

fn required_id(params: &Value, name: &str) -> Result<String, Fault> {
    match params.get(name).and_then(Value::as_str) {
        Some(id)
            if !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) =>
        {
            Ok(id.to_owned())
        }
        _ => Err(Fault::invalid(format!("{name} must be a non-empty string"))),
    }
}

fn decode_cursor(value: Option<&Value>) -> Result<Option<(u64, String)>, Fault> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(bytes) = b64url_decode(text) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let Ok(decoded) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let Some(pair) = decoded.as_array() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if pair.len() != 2 {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(created) = pair[0].as_u64() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if created > 9_007_199_254_740_991 {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(id) = pair[1].as_str().filter(|id| !id.is_empty()) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let canonical = encode_cursor(created, id);
    if canonical != text {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    Ok(Some((created, id.to_owned())))
}

fn encode_cursor(created: u64, id: &str) -> String {
    let payload = serde_json::to_vec(&json!([created, id])).unwrap_or_default();
    b64url_encode(&payload)
}

fn after_cursor(entry: &(u64, String, String), cursor: &(u64, String)) -> bool {
    entry.0 < cursor.0 || (entry.0 == cursor.0 && entry.1.as_str() > cursor.1.as_str())
}

fn b64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let packed = ((bytes[index] as u32) << 16)
            | ((bytes[index + 1] as u32) << 8)
            | (bytes[index + 2] as u32);
        out.push(TABLE[((packed >> 18) & 63) as usize] as char);
        out.push(TABLE[((packed >> 12) & 63) as usize] as char);
        out.push(TABLE[((packed >> 6) & 63) as usize] as char);
        out.push(TABLE[(packed & 63) as usize] as char);
        index += 3;
    }
    if index < bytes.len() {
        let first = bytes[index] as u32;
        let second = if index + 1 < bytes.len() {
            bytes[index + 1] as u32
        } else {
            0
        };
        let packed = (first << 16) | (second << 8);
        out.push(TABLE[((packed >> 18) & 63) as usize] as char);
        out.push(TABLE[((packed >> 12) & 63) as usize] as char);
        if index + 1 < bytes.len() {
            out.push(TABLE[((packed >> 6) & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() % 4 == 1 {
        return None;
    }
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        values.push(value);
    }
    let mut out = Vec::new();
    let mut index = 0;
    while index + 4 <= values.len() {
        let packed = ((values[index] as u32) << 18)
            | ((values[index + 1] as u32) << 12)
            | ((values[index + 2] as u32) << 6)
            | (values[index + 3] as u32);
        out.push((packed >> 16) as u8);
        out.push((packed >> 8) as u8);
        out.push(packed as u8);
        index += 4;
    }
    let rest = values.len() - index;
    if rest == 2 {
        let packed = ((values[index] as u32) << 18) | ((values[index + 1] as u32) << 12);
        out.push((packed >> 16) as u8);
    } else if rest == 3 {
        let packed = ((values[index] as u32) << 18)
            | ((values[index + 1] as u32) << 12)
            | ((values[index + 2] as u32) << 6);
        out.push((packed >> 16) as u8);
        out.push((packed >> 8) as u8);
    }
    Some(out)
}

fn uuid_v4() -> Result<String, Fault> {
    let mut bytes = [0_u8; 16];
    let mut file = std::fs::File::open("/dev/urandom").map_err(|_| Fault::internal("protocol"))?;
    file.read_exact(&mut bytes)
        .map_err(|_| Fault::internal("protocol"))?;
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
    fn initialize_advertises_only_the_session_controls_this_build_runs() {
        let server = Server::new();
        let response = server.handle("initialize", &json!({})).expect("init");
        assert_eq!(response["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(response["agentInfo"]["name"], "deepseek-harness-acp");
        assert_eq!(
            response["agentCapabilities"]["mcpCapabilities"]["http"],
            true
        );
        assert_eq!(
            response["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        assert!(response["authMethods"].as_array().unwrap().is_empty());
    }

    #[test]
    fn sessions_can_be_created_listed_closed_and_resumed() {
        let server = Server::new();
        let created = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id").to_owned();
        assert!(created["configOptions"].as_array().unwrap().is_empty());
        assert!(
            server
                .handle("session/new", &json!({ "cwd": "relative" }))
                .is_err()
        );
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let listed = server.handle("session/list", &json!({})).expect("list");
        assert_eq!(listed["sessions"][0]["sessionId"], id);
        let resumed = server
            .handle("session/resume", &json!({ "sessionId": id, "cwd": "/tmp" }))
            .expect("resume");
        assert!(resumed["configOptions"].as_array().unwrap().is_empty());
        let prompt = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hello" }] }),
            )
            .expect_err("prompt");
        assert!(prompt.message.contains("agent runner"));
        assert_eq!(prompt.code, -32603);
        let audio = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "audio", "data": "AQ==" }] }),
            )
            .expect_err("audio");
        assert_eq!(audio.code, -32602);
        assert!(audio.message.contains("audio prompt"));
        let empty = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": " \n " }] }),
            )
            .expect_err("empty");
        assert_eq!(empty.code, -32602);
        assert_eq!(empty.message, "empty prompt");
        server
            .handle("session/cancel", &json!({ "sessionId": id }))
            .expect("cancel");
        assert_eq!(server.cancelled.load(Ordering::Relaxed), 1);
        let hidden = server
            .handle("session/list", &json!({}))
            .expect("active hidden");
        assert!(hidden["sessions"].as_array().expect("sessions").is_empty());
        assert!(
            server
                .handle(
                    "session/new",
                    &json!({ "cwd": "/tmp", "mcpServers": [{ "type": "http" }] }),
                )
                .is_err()
        );
        assert!(
            server
                .handle("session/list", &json!({ "cursor": "not a cursor" }))
                .is_err()
        );
    }

    #[test]
    fn admits_text_and_resource_links_before_refusing_to_run_a_turn() {
        let admitted = admit_prompt(&json!([
            { "type": "text", "text": "before" },
            { "type": "resource_link", "name": "Guide", "uri": "https://example.test/guide" },
            { "type": "text", "text": "after" }
        ]))
        .expect("admit");
        assert_eq!(
            admitted,
            "before\n[resource_link name=\"Guide\" uri=\"https://example.test/guide\"]\nafter"
        );
        let quoted = admit_prompt(&json!([
            { "type": "resource_link", "name": "a\"b", "uri": "file:///tmp/a b" }
        ]))
        .expect("quoted");
        assert_eq!(
            quoted,
            "\n[resource_link name=\"a\\\"b\" uri=\"file:///tmp/a b\"]\n"
        );
        for (prompt, message) in [
            (
                json!([{ "type": "image", "data": "AQ==", "mimeType": "image/png" }]),
                "not advertised",
            ),
            (
                json!([{ "type": "resource", "resource": { "text": "a" } }]),
                "embedded resource",
            ),
            (
                json!([{ "type": "thought", "text": "hidden" }]),
                "unsupported",
            ),
            (json!("hello"), "prompt must be an array"),
        ] {
            let error = admit_prompt(&prompt).expect_err("rejected");
            assert_eq!(error.code, -32602);
            assert!(
                error.message.contains(message),
                "{} does not contain {message}",
                error.message
            );
        }
    }

    #[test]
    fn admits_an_inline_image_into_the_content_addressed_store() {
        let root = std::env::temp_dir().join(format!("girder-acp-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = crate::attachment::FileStore::open(&root).expect("store");
        let blocks = admit_prompt_blocks(
            &json!([{
                "type": "image",
                "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                "mimeType": "image/png"
            }]),
            Some(&store),
        )
        .expect("image");
        assert!(matches!(
            blocks.as_slice(),
            [crate::ContentBlock::Image { attachment }] if attachment.starts_with("sha256:")
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mounted_provider_returns_the_turn_stop_reason_and_cancel_wins() {
        let answered = Arc::new(ScriptedProvider {
            finish: crate::FinishReason::Stop,
            fail: None,
            users: Mutex::new(0),
            last_user: Mutex::new(String::new()),
        });
        let server = Server::with_provider(
            Arc::clone(&answered) as Arc<dyn crate::LlmProvider>,
            "test-model",
        );
        let (updates, received) = mpsc::channel();
        server.attach_notification_sink(updates);
        let id = session_id(&server);
        let result = server
        .handle(
            "session/prompt",
            &json!({
                "sessionId": id,
                "prompt": [
                    { "type": "text", "text": "before" },
                    { "type": "resource_link", "name": "Guide", "uri": "https://example.test/guide" },
                    { "type": "text", "text": "after" }
                ]
            }),
        )
        .expect("prompt");
        assert_eq!(result["stopReason"], "end_turn");
        let update: Value = serde_json::from_str(
            &received
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("session update"),
        )
        .expect("update json");
        assert_eq!(update["method"], "session/update");
        assert_eq!(update["params"]["sessionId"], id);
        assert_eq!(
            update["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert!(
            answered
                .last_user
                .lock()
                .expect("user")
                .contains("[resource_link name=\"Guide\" uri=\"https://example.test/guide\"]")
        );
        server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "second" }] }),
            )
            .expect("second");
        assert!(
            *answered.users.lock().expect("users") >= 2,
            "the second prompt continues the same session log"
        );

        let limited = Server::with_provider(
            Arc::new(ScriptedProvider {
                finish: crate::FinishReason::Length,
                fail: None,
                users: Mutex::new(0),
                last_user: Mutex::new(String::new()),
            }),
            "test-model",
        );
        let limited_id = session_id(&limited);
        let ceiling = limited
        .handle(
            "session/prompt",
            &json!({ "sessionId": limited_id, "prompt": [{ "type": "text", "text": "bound" }] }),
        )
        .expect("ceiling");
        assert_eq!(ceiling["stopReason"], "max_tokens");

        let broken = Server::with_provider(
            Arc::new(ScriptedProvider {
                finish: crate::FinishReason::Stop,
                fail: Some("boom".to_owned()),
                users: Mutex::new(0),
                last_user: Mutex::new(String::new()),
            }),
            "test-model",
        );
        let broken_id = session_id(&broken);
        let failed = broken
            .handle(
                "session/prompt",
                &json!({ "sessionId": broken_id, "prompt": [{ "type": "text", "text": "fail" }] }),
            )
            .expect_err("provider");
        assert_eq!(failed.code, -32603);
        assert!(failed.message.contains("boom"), "{}", failed.message);

        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let holding = Server::with_provider(
            Arc::new(HoldingProvider {
                started: Arc::clone(&started),
            }),
            "test-model",
        );
        let holding = Arc::new(holding);
        let holding_id = session_id(&holding);
        let worker = {
            let holding = Arc::clone(&holding);
            let holding_id = holding_id.clone();
            std::thread::spawn(move || {
                holding.handle(
                "session/prompt",
                &json!({ "sessionId": holding_id, "prompt": [{ "type": "text", "text": "hold" }] }),
            )
            })
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !started.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the provider never started"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let occupied = holding
        .handle(
            "session/prompt",
            &json!({ "sessionId": holding_id, "prompt": [{ "type": "text", "text": "again" }] }),
        )
        .expect_err("occupied");
        assert_eq!(occupied.code, -32602);
        assert!(occupied.message.contains("already in flight"));
        holding
            .handle("session/cancel", &json!({ "sessionId": holding_id }))
            .expect("cancel");
        let cancelled = worker.join().expect("worker").expect("cancelled prompt");
        assert_eq!(cancelled["stopReason"], "cancelled");
    }

    fn session_id(server: &Server) -> String {
        server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new")["sessionId"]
            .as_str()
            .expect("id")
            .to_owned()
    }

    struct ScriptedProvider {
        finish: crate::FinishReason,
        fail: Option<String>,
        users: Mutex<usize>,
        last_user: Mutex<String>,
    }

    impl crate::LlmProvider for ScriptedProvider {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let mut users = 0;
            let mut last = String::new();
            for message in &request.messages {
                if message.role != crate::Role::User {
                    continue;
                }
                users += 1;
                for block in &message.content {
                    if let crate::ContentBlock::Text { text } = block {
                        last.push_str(text);
                    }
                }
            }
            *self.users.lock().expect("users") = users;
            *self.last_user.lock().expect("last") = last;
            if let Some(message) = self.fail.clone() {
                return Box::pin(async move { Err(crate::LlmError::Provider(message)) });
            }
            let finish = self.finish.clone();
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
                    crate::StreamChunk::Finish { reason: finish },
                ];
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct HoldingProvider {
        started: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::LlmProvider for HoldingProvider {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    if cancel.is_cancelled() {
                        return Err(crate::LlmError::Cancelled);
                    }
                    if std::time::Instant::now() >= deadline {
                        return Err(crate::LlmError::Provider(
                            "cancel was not observed".to_owned(),
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
        }
    }

    #[test]
    fn a_restarted_bridge_lists_resumes_and_keeps_the_model_selection() {
        let root = std::env::temp_dir().join(format!(
            "girder-acp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let provider = Arc::new(ScriptedProvider {
            finish: crate::FinishReason::Stop,
            fail: None,
            users: Mutex::new(0),
            last_user: Mutex::new(String::new()),
        });
        let server = Server::with_provider(provider, "test-model").persist_under(&root);
        let created = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id").to_owned();
        assert_eq!(created["configOptions"][0]["id"], "model");
        let selected = created["configOptions"][0]["currentValue"]
            .as_str()
            .expect("value")
            .to_owned();
        let updated = server
            .handle(
                "session/set_config_option",
                &json!({ "sessionId": id, "configId": "model", "value": selected }),
            )
            .expect("config");
        assert_eq!(updated["configOptions"][0]["currentValue"], selected);
        assert!(
            server
                .handle(
                    "session/set_config_option",
                    &json!({ "sessionId": id, "configId": "model", "value": "missing" }),
                )
                .is_err()
        );
        server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "remember" }] }),
            )
            .expect("prompt");
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        drop(server);

        let resumed_provider = Arc::new(ScriptedProvider {
            finish: crate::FinishReason::Stop,
            fail: None,
            users: Mutex::new(0),
            last_user: Mutex::new(String::new()),
        });
        let restarted = Server::with_provider(
            Arc::clone(&resumed_provider) as Arc<dyn crate::LlmProvider>,
            "test-model",
        )
        .persist_under(&root);
        let listed = restarted.handle("session/list", &json!({})).expect("list");
        assert_eq!(listed["sessions"][0]["sessionId"], id);
        restarted
            .handle("session/resume", &json!({ "sessionId": id, "cwd": "/tmp" }))
            .expect("resume");
        restarted
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "again" }] }),
            )
            .expect("again");
        assert!(
            *resumed_provider.users.lock().expect("users") >= 2,
            "resume restores the persisted turn"
        );
        let relative = restarted
            .handle(
                "session/new",
                &json!({ "cwd": "/tmp", "mcpServers": [{ "name": "local", "command": "tool" }] }),
            )
            .expect_err("relative command");
        assert!(relative.message.contains("absolute path"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_closed_session_page_uses_an_opaque_cursor() {
        let server = Server::with_page_size(1);
        let mut ids = Vec::new();
        for _ in 0..2 {
            let created = server
                .handle("session/new", &json!({ "cwd": "/tmp", "mcpServers": [] }))
                .expect("new");
            let id = created["sessionId"].as_str().expect("id").to_owned();
            server
                .handle("session/close", &json!({ "sessionId": id }))
                .expect("close");
            ids.push(id);
        }
        let first = server.handle("session/list", &json!({})).expect("first");
        assert_eq!(first["sessions"].as_array().expect("page").len(), 1);
        assert!(first["sessions"][0].get("createdAt").is_none());
        let cursor = first["nextCursor"].as_str().expect("cursor").to_owned();
        let second = server
            .handle("session/list", &json!({ "cursor": cursor }))
            .expect("second");
        assert!(second.get("nextCursor").is_none());
        let seen = [
            first["sessions"][0]["sessionId"].as_str().expect("id"),
            second["sessions"][0]["sessionId"].as_str().expect("id"),
        ];
        assert!(ids.iter().any(|id| id == seen[0]));
        assert!(ids.iter().any(|id| id == seen[1]));
        assert_ne!(seen[0], seen[1]);
    }
}
