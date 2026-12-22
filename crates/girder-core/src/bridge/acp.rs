//! Automation-only Agent Client Protocol methods.
//!
//! The session table is real: create, list, resume, close, and cancel update it. A prompt is admitted
//! with the upstream content rules first. A mounted provider then runs one agent turn on that
//! session's log and returns its stop reason. Without a provider the admitted prompt still refuses,
//! and no turn is invented.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use tokio_util::sync::CancellationToken;

use serde_json::{Value, json};

thread_local! {
    static REQUEST_CANCEL: std::cell::RefCell<Option<CancellationToken>> =
        const { std::cell::RefCell::new(None) };
}

use super::jsonrpc::Fault;

/// The one protocol version this bridge speaks.
pub const PROTOCOL_VERSION: u64 = 1;

const PAGE_SIZE: usize = 100;

struct Record {
    id: String,
    cwd: String,
    created_at: u64,
    active: bool,
    /// Route name paired with [`Self::model`]. `"girder"` when no catalogue is mounted.
    provider: String,
    /// The model this session will request. Empty when no provider is mounted.
    model: Option<String>,
    reasoning_effort: Option<String>,
    /// `subagent` sessions stay out of `session/list`.
    origin: Option<String>,
    mcp_servers: Value,
    mcp: Option<Arc<crate::McpRegistry>>,
    /// Durable log for prompts this session has actually run.
    log: Arc<crate::MemorySession>,
    /// Selection the next model step reads. A mid-turn change lands here.
    agent: Arc<crate::Agent>,
    /// Parent of prompt cancellation. Replaced when `session/cancel` finds no prompt, so the next
    /// prompt is not born already cancelled.
    autonomous: CancellationToken,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredSession {
    id: String,
    cwd: String,
    #[serde(rename = "createdAt")]
    created_at: u64,
    #[serde(default = "default_provider")]
    provider: String,
    model: Option<String>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    #[serde(default)]
    mcp_servers: Value,
    events: Vec<crate::SessionEvent>,
}

struct Runner {
    provider: Arc<dyn crate::LlmProvider>,
    model: String,
}

#[derive(Debug)]
enum PermissionAnswer {
    AllowedOnce,
    Rejected,
    Cancelled,
    Unavailable,
}

fn default_provider() -> String {
    "girder".to_owned()
}

type PermissionWaiters =
    Arc<Mutex<BTreeMap<String, tokio::sync::oneshot::Sender<PermissionAnswer>>>>;

struct AcpApprover {
    sink: mpsc::Sender<String>,
    waiters: PermissionWaiters,
    ids: Arc<AtomicU64>,
    /// The in-flight prompt. Client silence is not a denial; this is how cancel ends the wait.
    cancel: CancellationToken,
}

/// In-process ACP session table.
pub struct Server {
    records: Mutex<BTreeMap<String, Record>>,
    /// The turn currently inside `session/prompt`, keyed by session id.
    flights: Mutex<BTreeMap<String, CancellationToken>>,
    /// JSON-RPC request ids whose `session/prompt` can still be aborted by `$/cancel_request`.
    request_cancels: Mutex<BTreeMap<String, CancellationToken>>,
    /// Session ids inside `session/resume` before the record is published.
    activating: Mutex<BTreeSet<String>>,
    runner: Option<Runner>,
    /// Live provider/model catalogue. Absent until a deployment attaches one.
    routes: Mutex<Option<Arc<crate::RouteRegistry>>>,
    /// Directory of closed and resumable session files. Absent for an in-memory bridge.
    root: Option<std::path::PathBuf>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    /// Set by `initialize` from the attachment store and the configured route's image modality.
    image_advertised: AtomicBool,
    /// Descendant table. Absent means this process has no subagent tree to wait on.
    children: Option<Arc<crate::subagent::rpc::RunningChildren>>,
    /// How deep a subagent spawn may go. Matches the CLI default of 2.
    max_depth: u32,
    /// Last `configOptions` JSON sent or returned for a session, so a catalogue refresh emits only
    /// when the selector actually changed.
    published_options: Mutex<BTreeMap<String, String>>,
    notifications: Mutex<Option<mpsc::Sender<String>>>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
    /// How many known sessions have received `session/cancel`.
    cancelled: AtomicU64,
    /// Set when the stdio connection ends. Later session methods refuse.
    closed: AtomicBool,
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
            request_cancels: Mutex::new(BTreeMap::new()),
            activating: Mutex::new(BTreeSet::new()),
            runner: None,
            routes: Mutex::new(None),
            root: None,
            image_store: None,
            image_advertised: AtomicBool::new(false),
            children: None,
            max_depth: 2,
            published_options: Mutex::new(BTreeMap::new()),
            notifications: Mutex::new(None),
            permission_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            permission_ids: Arc::new(AtomicU64::new(1)),
            cancelled: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            clock: AtomicU64::new(1),
            page_size: page_size.max(1),
        }
    }

    /// Attaches the live provider catalogue `configOptions` and image admission read.
    #[must_use]
    pub fn with_routes(self, routes: Arc<crate::RouteRegistry>) -> Self {
        *self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(routes);
        self
    }

    /// Mounts the content-addressed store image admission and assistant image updates read.
    #[cfg_attr(not(test), allow(dead_code))]
    #[must_use]
    pub fn with_image_store(mut self, store: Arc<crate::attachment::FileStore>) -> Self {
        self.image_store = Some(store);
        self
    }

    /// Attaches the descendant table prompt settlement and close wait on.
    ///
    /// Without one, ACP does not register subagent tools and does not pretend a tree was drained.
    #[must_use]
    pub fn with_children(mut self, children: Arc<crate::subagent::rpc::RunningChildren>) -> Self {
        self.children = Some(children);
        self
    }

    /// Caps subagent delegation depth for sessions on this bridge.
    #[must_use]
    pub fn with_max_depth(mut self, max_depth: u32) -> Self {
        self.max_depth = max_depth.max(1);
        self
    }

    /// Replaces the model catalogue and notifies open sessions whose options changed.
    ///
    /// This is the `llm/adapters-updated` reaction: upstream's `topologyChanged` re-reads options
    /// and sends `config_option_update` when the selector moved.
    pub(crate) fn replace_routes(&self, routes: Arc<crate::RouteRegistry>) {
        *self
            .routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(routes);
        self.emit_catalog_changes();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// Arms `$/cancel_request` for one JSON-RPC request before its worker starts.
    pub(crate) fn prepare_request(&self, id: &Value, method: &str) {
        if method != "session/prompt" {
            return;
        }
        let Some(key) = rpc_id_key(id) else {
            return;
        };
        self.request_cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, CancellationToken::new());
    }

    /// Runs one request on the worker thread, binding its cancel token for `session/prompt`.
    pub(crate) fn dispatch_request(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
    ) -> Result<Value, Fault> {
        let token = rpc_id_key(id).and_then(|key| {
            self.request_cancels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .cloned()
        });
        let result = REQUEST_CANCEL.with(|slot| {
            *slot.borrow_mut() = token;
            let result = self.handle(method, params);
            *slot.borrow_mut() = None;
            result
        });
        if let Some(key) = rpc_id_key(id) {
            self.request_cancels
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        result
    }

    /// Cancels every session when the stdio connection ends.
    pub(crate) fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for token in self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            token.cancel();
        }
        for token in self
            .request_cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
        {
            token.cancel();
        }
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for record in records.values() {
            record.autonomous.cancel();
            record.agent.cancel(false);
        }
        let ids: Vec<String> = records.keys().cloned().collect();
        drop(records);
        if let Some(children) = &self.children {
            for id in &ids {
                children.drain_descendants(id);
            }
        }
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
    ///
    /// A catalogue change that arrived before the transport was attached is emitted here. Marking
    /// it published at the moment it was dropped would hide it from the client for the rest of the
    /// connection.
    pub(crate) fn attach_notification_sink(&self, sink: mpsc::Sender<String>) {
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
        self.emit_catalog_changes();
    }

    pub(crate) fn resolve_permission(
        &self,
        id: &Value,
        result: Option<&Value>,
        error: Option<&Value>,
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
        let _ = sender.send(classify_permission(result, error));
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
            "session/new" => {
                self.assert_open()?;
                self.new_session(params)
            }
            "session/list" => {
                self.assert_open()?;
                self.list_sessions(params)
            }
            "session/resume" => {
                self.assert_open()?;
                self.resume_session(params)
            }
            "session/close" => {
                self.assert_open()?;
                self.close_session(params)
            }
            "session/set_config_option" | "session/setConfigOption" => {
                self.assert_open()?;
                self.set_config(params)
            }
            "session/prompt" => {
                self.assert_open()?;
                self.prompt(params)
            }
            "session/cancel" => {
                self.cancel(params);
                Ok(json!({}))
            }
            "$/cancel_request" => {
                self.cancel_request(params);
                Ok(json!({}))
            }
            _ => Err(Fault::not_found(format!("Method not found: {method}"))),
        }
    }

    fn assert_open(&self) -> Result<(), Fault> {
        if self.closed.load(Ordering::SeqCst) {
            Err(Fault::internal("the ACP bridge has been disposed"))
        } else {
            Ok(())
        }
    }

    fn initialize(&self) -> Value {
        let image = self.supports_image_prompts();
        self.image_advertised.store(image, Ordering::SeqCst);
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentInfo": { "name": "deepseek-harness-acp", "version": "0.0.1" },
            "agentCapabilities": {
                "mcpCapabilities": { "http": true },
                "promptCapabilities": {
                    "image": image,
                    "audio": false,
                    "embeddedContext": false
                },
                "sessionCapabilities": { "close": {}, "list": {}, "resume": {} }
            },
            "authMethods": []
        })
    }

    fn new_session(&self, params: &Value) -> Result<Value, Fault> {
        let requested = workspace_cwd(params)?;
        let cwd = canonical_cwd(&requested);
        let mcp_servers = params
            .get("mcpServers")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mcp = start_mcp(&mcp_servers, &cwd)?;
        let id = uuid_v4()?;
        let created_at = self.clock.fetch_add(1, Ordering::Relaxed);
        let model = self.runner.as_ref().map(|runner| runner.model.clone());
        let provider = model
            .as_deref()
            .map(|model| self.provider_for_model(model))
            .unwrap_or_else(default_provider);
        let reasoning_effort = model
            .as_deref()
            .and_then(|model| self.default_reasoning(&provider, model));
        let agent = session_agent(
            &id,
            &cwd,
            &provider,
            model.as_deref(),
            reasoning_effort.as_deref(),
        )?;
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
                    provider: provider.clone(),
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    origin: None,
                    mcp_servers,
                    mcp,
                    log: Arc::new(crate::MemorySession::new()),
                    agent,
                    autonomous: CancellationToken::new(),
                },
            );
        self.save_record(&id)?;
        let options = self.config_options(&provider, model.as_deref(), reasoning_effort.as_deref());
        self.note_published(&id, &options);
        Ok(json!({
            "sessionId": id,
            "configOptions": options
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
        let activating = self
            .activating
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let live: std::collections::BTreeSet<_> = records.keys().cloned().collect();
        let mut entries: Vec<_> = records
            .values()
            .filter(|record| listable_record(record, &activating))
            .filter(|record| {
                filter
                    .as_ref()
                    .is_none_or(|cwd| same_directory(&record.cwd, cwd))
            })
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
                if live.contains(&stored.id) || activating.contains(&stored.id) {
                    continue;
                }
                if !listable_stored(&stored) {
                    continue;
                }
                if filter
                    .as_ref()
                    .is_some_and(|cwd| !same_directory(&stored.cwd, cwd))
                {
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
        {
            let records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let activating = self
                .activating
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if activating.contains(&id) || records.get(&id).is_some_and(|record| record.active) {
                return Err(Fault::invalid(format!("session is already active: {id}")));
            }
        }
        self.activating
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.clone());
        let result = self.resume_activated(&id, &cwd, params);
        self.activating
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&id);
        result
    }

    fn resume_activated(&self, id: &str, cwd: &str, params: &Value) -> Result<Value, Fault> {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(record) = records.get_mut(id) {
            if record.origin.as_deref() == Some("subagent") {
                return Err(Fault::invalid(format!("session is not resumable: {id}")));
            }
            if !same_directory(&record.cwd, cwd) {
                return Err(Fault::invalid(format!("session cwd does not match: {cwd}")));
            }
            let mcp_servers = params
                .get("mcpServers")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let mcp = start_mcp(&mcp_servers, &record.cwd)?;
            record.mcp = mcp;
            record.mcp_servers = mcp_servers;
            record.active = true;
            record.autonomous = CancellationToken::new();
            let provider = record.provider.clone();
            let model = record.model.clone();
            let reasoning_effort = record.reasoning_effort.clone();
            drop(records);
            self.save_record(id)?;
            let options =
                self.config_options(&provider, model.as_deref(), reasoning_effort.as_deref());
            self.note_published(id, &options);
            return Ok(json!({
                "configOptions": options
            }));
        }
        drop(records);
        let Some(stored) = self.stored_session(id) else {
            return Err(Fault::invalid(format!("session is not resumable: {id}")));
        };
        if stored.origin.as_deref() == Some("subagent") {
            return Err(Fault::invalid(format!("session is not resumable: {id}")));
        }
        if !same_directory(&stored.cwd, cwd) {
            return Err(Fault::invalid(format!("session cwd does not match: {cwd}")));
        }
        let mcp_servers = params
            .get("mcpServers")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let mcp = start_mcp(&mcp_servers, &stored.cwd)?;
        let log = Arc::new(crate::MemorySession::new());
        for event in stored.events {
            remember(&log, event);
        }
        let model = stored
            .model
            .or_else(|| self.runner.as_ref().map(|runner| runner.model.clone()));
        let provider = if stored.provider.is_empty() {
            model
                .as_deref()
                .map(|model| self.provider_for_model(model))
                .unwrap_or_else(default_provider)
        } else {
            stored.provider
        };
        let reasoning_effort = stored.reasoning_effort.or_else(|| {
            model
                .as_deref()
                .and_then(|model| self.default_reasoning(&provider, model))
        });
        let agent = session_agent(
            id,
            &stored.cwd,
            &provider,
            model.as_deref(),
            reasoning_effort.as_deref(),
        )?;
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id.to_owned(),
                Record {
                    id: id.to_owned(),
                    cwd: stored.cwd,
                    created_at: stored.created_at,
                    active: true,
                    provider: provider.clone(),
                    model: model.clone(),
                    reasoning_effort: reasoning_effort.clone(),
                    origin: stored.origin,
                    mcp_servers,
                    mcp,
                    log,
                    agent,
                    autonomous: CancellationToken::new(),
                },
            );
        self.save_record(id)?;
        let options = self.config_options(&provider, model.as_deref(), reasoning_effort.as_deref());
        self.note_published(id, &options);
        Ok(json!({
            "configOptions": options
        }))
    }

    fn close_session(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let (autonomous, agent) = {
            let records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(record) = records.get(&id).filter(|record| record.active) else {
                return Err(Fault::invalid(format!("unknown session: {id}")));
            };
            (record.autonomous.clone(), Arc::clone(&record.agent))
        };
        autonomous.cancel();
        if let Some(token) = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .cloned()
        {
            token.cancel();
        }
        agent.cancel(false);
        if let Some(children) = &self.children {
            children.drain_descendants(&id);
        }
        self.wait_until_idle(&id);
        agent.reset_cancel();
        {
            let mut records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(record) = records.get_mut(&id) else {
                return Err(Fault::invalid(format!("unknown session: {id}")));
            };
            record.active = false;
            record.mcp = None;
        }
        self.save_record(&id)?;
        Ok(json!({}))
    }

    fn wait_until_idle(&self, id: &str) {
        while self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id)
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn set_config(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let config_id = params.get("configId").and_then(Value::as_str).unwrap_or("");
        let value = params.get("value");
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(&id).filter(|record| record.active) else {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        };
        let Some(model) = record.model.clone() else {
            return Err(Fault::invalid("this session has no model selection"));
        };
        let Some(value) = value.and_then(Value::as_str) else {
            return Err(Fault::invalid(format!(
                "{config_id} requires a select value"
            )));
        };
        let provider = record.provider.clone();
        match config_id {
            "model" => {
                let Some((selected_provider, selected_model)) = self.parse_model_choice(value)
                else {
                    return Err(Fault::invalid(format!("unknown model option: {value}")));
                };
                if self
                    .model_info(&selected_provider, &selected_model)
                    .is_none()
                    && !self.choice_known(&selected_provider, &selected_model)
                {
                    return Err(Fault::invalid(format!("unknown model option: {value}")));
                }
                record.provider = selected_provider;
                record.model = Some(selected_model);
                record.reasoning_effort = record
                    .model
                    .as_deref()
                    .and_then(|model| self.default_reasoning(&record.provider, model));
            }
            "reasoning_effort" => {
                if !self.reasoning_known(&provider, &model, value) {
                    return Err(Fault::invalid(format!(
                        "unknown reasoning effort for {provider}/{model}: {value}"
                    )));
                }
                record.reasoning_effort = if value.is_empty() {
                    None
                } else {
                    Some(value.to_owned())
                };
            }
            _ => {
                return Err(Fault::invalid(format!(
                    "unknown session config option: {config_id}"
                )));
            }
        }
        let provider = record.provider.clone();
        let model = record.model.clone();
        let reasoning_effort = record.reasoning_effort.clone();
        if let (Some(model), agent) = (model.as_deref(), &record.agent) {
            let mut selection = crate::ModelSelection::new(&provider, model);
            if let Some(effort) = reasoning_effort.as_deref() {
                selection = selection.with_reasoning(effort);
            }
            let _ = agent.select_model(selection);
        }
        drop(records);
        self.save_record(&id)?;
        let options = self.config_options(&provider, model.as_deref(), reasoning_effort.as_deref());
        self.emit_config_update(&id, &options);
        self.note_published(&id, &options);
        Ok(json!({ "configOptions": options }))
    }

    fn prompt(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let (log, provider, model, reasoning_effort, mcp, cwd, agent, autonomous) = {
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
                record.provider.clone(),
                record.model.clone(),
                record.reasoning_effort.clone(),
                record.mcp.clone(),
                record.cwd.clone(),
                Arc::clone(&record.agent),
                record.autonomous.clone(),
            )
        };
        let cancel = REQUEST_CANCEL.with(|slot| {
            slot.borrow()
                .clone()
                .unwrap_or_else(|| autonomous.child_token())
        });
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
        agent.reset_cancel();
        let _flight = FlightGuard {
            flights: &self.flights,
            id: id.clone(),
        };
        if cancel.is_cancelled() {
            return Ok(json!({ "stopReason": "cancelled" }));
        }
        let admitted = match admit_prompt_blocks(
            params.get("prompt").unwrap_or(&Value::Null),
            self.image_store.as_deref(),
            self.image_advertised.load(Ordering::SeqCst),
            model
                .as_deref()
                .and_then(|model| self.route_accepts_images(&provider, model)),
            &cancel,
        ) {
            Ok(blocks) => blocks,
            Err(AdmitError::Cancelled) => return Ok(json!({ "stopReason": "cancelled" })),
            Err(AdmitError::Invalid(message)) => return Err(Fault::invalid(message)),
            Err(AdmitError::Internal(message)) => return Err(Fault::internal(message)),
        };
        if cancel.is_cancelled() {
            return Ok(json!({ "stopReason": "cancelled" }));
        }
        let Some(runner) = &self.runner else {
            return Err(Fault::internal(
                "ACP prompt needs an agent runner; this deployment does not run a model turn",
            ));
        };
        let notifications = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let outcome = drive_turn(TurnInput {
            provider: Arc::clone(&runner.provider),
            provider_name: provider,
            model: model.unwrap_or_else(|| runner.model.clone()),
            reasoning_effort,
            session_id: id.clone(),
            cwd,
            session: log,
            admitted,
            cancel,
            notifications,
            mcp,
            image_store: self.image_store.clone(),
            routes: self
                .routes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            agent,
            permission_waiters: Arc::clone(&self.permission_waiters),
            permission_ids: Arc::clone(&self.permission_ids),
            children: self.children.clone(),
            max_depth: self.max_depth,
        });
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
        if !known {
            return;
        }
        self.cancelled.fetch_add(1, Ordering::Relaxed);
        let flight = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned();
        if let Some(cancel) = flight {
            cancel.cancel();
            let records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(record) = records.get(id) {
                // Cancel the token the running turn already cloned, then replace it. A
                // `CancellationToken` cannot be cleared, and the next prompt must not inherit this
                // flight's cancellation.
                record.agent.cancel(true);
                record.agent.reset_cancel();
            }
            return;
        }
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(id) else {
            return;
        };
        record.autonomous.cancel();
        record.agent.cancel(true);
        record.autonomous = CancellationToken::new();
        record.agent.reset_cancel();
    }

    fn cancel_request(&self, params: &Value) {
        let Some(id) = params.get("id") else {
            return;
        };
        let Some(key) = rpc_id_key(id) else {
            return;
        };
        if let Some(token) = self
            .request_cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
        {
            token.cancel();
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
        let cancel = self.cancel.clone();
        let id = format!(
            "acp-permission-{}",
            self.ids.fetch_add(1, Ordering::Relaxed)
        );
        Box::pin(async move {
            let Some(session_id) = request.session_id.filter(|id| !id.trim().is_empty()) else {
                return Err(crate::interaction::approval::ApprovalError::NoApprover);
            };
            // A request without a tool-call id is not this bridge's question. Upstream delegates
            // it; with no later listener the outcome is unavailable, and nothing is sent.
            let Some(call_id) = request.call_id.filter(|id| !id.trim().is_empty()) else {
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
                            "toolCall": { "toolCallId": call_id },
                            "options": [
                                { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                                { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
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
            // Upstream waits until the client answers, the prompt is cancelled, or the waiter is
            // dropped. A Girder deadline would turn a slow client into a rejection.
            let answer = tokio::select! {
                answer = receiver => answer,
                () = cancel.cancelled() => {
                    waiters
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&id);
                    return Err(crate::interaction::approval::ApprovalError::Cancelled);
                }
            };
            match answer {
                Ok(PermissionAnswer::AllowedOnce) => {
                    Ok(crate::interaction::approval::Decision::approved())
                }
                Ok(PermissionAnswer::Rejected) => {
                    Ok(crate::interaction::approval::Decision::denied())
                }
                Ok(PermissionAnswer::Cancelled) => {
                    Err(crate::interaction::approval::ApprovalError::Cancelled)
                }
                Ok(PermissionAnswer::Unavailable) | Err(_) => {
                    Err(crate::interaction::approval::ApprovalError::NoApprover)
                }
            }
        })
    }
}

struct TurnInput {
    provider: Arc<dyn crate::LlmProvider>,
    provider_name: String,
    model: String,
    reasoning_effort: Option<String>,
    session_id: String,
    cwd: String,
    session: Arc<crate::MemorySession>,
    admitted: Vec<crate::ContentBlock>,
    cancel: CancellationToken,
    notifications: Option<mpsc::Sender<String>>,
    mcp: Option<Arc<crate::McpRegistry>>,
    image_store: Option<Arc<crate::attachment::FileStore>>,
    routes: Option<Arc<crate::RouteRegistry>>,
    agent: Arc<crate::Agent>,
    permission_waiters: PermissionWaiters,
    permission_ids: Arc<AtomicU64>,
    children: Option<Arc<crate::subagent::rpc::RunningChildren>>,
    max_depth: u32,
}

fn drive_turn(input: TurnInput) -> Result<Value, Fault> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("acp-prompt".to_owned())
        .spawn(move || {
            let _ = sender.send(run_turn_blocking(input));
        })
        .map_err(|_| Fault::internal("turn failed: the agent runner could not start"))?;
    receiver
        .recv()
        .unwrap_or_else(|_| Err(Fault::internal("turn failed: the agent runner stopped")))
}

fn run_turn_blocking(input: TurnInput) -> Result<Value, Fault> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| Fault::internal("turn failed: the agent runner could not start"))?;
    runtime.block_on(finish_turn(input))
}

async fn finish_turn(input: TurnInput) -> Result<Value, Fault> {
    use crate::Session as _;
    use futures::StreamExt as _;

    let TurnInput {
        provider,
        provider_name,
        model,
        reasoning_effort,
        session_id,
        cwd,
        session,
        admitted,
        cancel,
        notifications,
        mcp,
        image_store,
        routes,
        agent,
        permission_waiters,
        permission_ids,
        children,
        max_depth,
    } = input;
    let agent_id = crate::AgentId::new(session_id.clone())
        .map_err(|_| Fault::internal("turn failed: the session id cannot name an agent"))?;
    let local_tools = Arc::new(crate::ToolRegistry::new());
    register_productive_tools(&local_tools, Path::new(&cwd), image_store.clone());
    let parents = Arc::new(crate::LiveParents::new());
    if let Some(children) = &children {
        crate::register_live_subagent_tools(
            &local_tools,
            crate::SubagentRegistry::shared(),
            Arc::clone(&parents),
            Arc::clone(children),
            max_depth,
        );
    }
    if let Some(mcp) = &mcp {
        crate::register_mcp_tools(&local_tools, mcp);
        crate::register_mcp_load_tools(&local_tools, mcp);
        crate::register_mcp_resource_tools(&local_tools, mcp);
    }
    let tools: Arc<dyn crate::ToolRegistryView> = local_tools;
    let bus = Arc::new(crate::EventBus::new());
    crate::document::office_kit::bind_output_lifetime(&bus);
    let mut loop_context = crate::LoopContext::new(
        provider,
        tools,
        Arc::clone(&session) as Arc<dyn crate::Session>,
        bus,
        model.clone(),
        agent_id,
    );
    loop_context.max_depth = max_depth;
    loop_context.live_parents = Some(Arc::clone(&parents));
    loop_context.provider_name = Some(provider_name.clone());
    loop_context.reasoning_effort = reasoning_effort.clone();
    loop_context.routes = routes.clone();
    loop_context.attachments = image_store.clone();
    if let Some(routes) = &routes
        && let Ok((_, info)) = routes.resolve(&provider_name, Some(&model))
    {
        loop_context.context_window = info.context_window;
        loop_context.max_output_tokens =
            info.max_tokens.and_then(|value| u32::try_from(value).ok());
        loop_context.accepts_images = info
            .input_modalities
            .iter()
            .any(|modality| matches!(modality, crate::Modality::Image));
    }
    if let Some(sink) = notifications.clone() {
        let approver = Arc::new(AcpApprover {
            sink,
            waiters: permission_waiters,
            ids: permission_ids,
            cancel: cancel.clone(),
        });
        loop_context = loop_context
            .with_approver(approver)
            .with_approval_rules(crate::interaction::approval_rules::Rules::new());
    }
    loop_context = loop_context.with_agent(Arc::clone(&agent));
    if let Ok(state) = crate::shell::working_dir::WorkingDirectory::new(cwd.clone()) {
        loop_context.working_directory = Some(Arc::new(tokio::sync::Mutex::new(state)));
    }
    loop_context.enable_host_context();
    crate::deliverables::ensure_host(loop_context.bus.as_ref()).await;
    let context = Arc::new(loop_context);
    let _parent = parents.publish(session_id.clone(), Arc::clone(&context));
    let mut selection = crate::ModelSelection::new(&provider_name, &model);
    if let Some(effort) = reasoning_effort.as_deref() {
        selection = selection.with_reasoning(effort);
    }
    session
        .append(crate::SessionEvent::model_selection(selection))
        .await
        .map_err(|error| Fault::internal(format!("turn failed: {error}")))?;
    let mut saw_cancel = cancel.is_cancelled();
    let mut failure: Option<String> = None;
    let mut output_error: Option<String> = None;
    let mut stream = std::pin::pin!(crate::core::agent_loop::run_blocks(
        context,
        admitted,
        cancel.clone()
    ));
    while let Some(step) = stream.next().await {
        match step {
            Ok(step) => {
                if let Err(message) = emit_step_update(
                    notifications.as_ref(),
                    &session_id,
                    &session,
                    image_store.as_deref(),
                    &step,
                )
                .await
                    && output_error.is_none()
                {
                    output_error = Some(message);
                }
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
    if let Some(children) = children
        && !cancel.is_cancelled()
        && !saw_cancel
    {
        let waited = session_id.clone();
        let waiting = cancel.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if !waiting.is_cancelled() {
                let _ = children.wait_for_tree_work(&waited);
            }
        })
        .await;
    }
    if cancel.is_cancelled() || saw_cancel {
        return Ok(json!({ "stopReason": "cancelled" }));
    }
    if let Some(message) = output_error {
        return Err(Fault::internal(format!(
            "assistant output delivery failed: {message}"
        )));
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
    images: Option<&crate::attachment::FileStore>,
    step: &crate::LoopStep,
) -> Result<(), String> {
    use crate::Session as _;
    use crate::attachment::ImageShelf as _;

    let Some(sink) = sink else {
        return Ok(());
    };
    match step {
        crate::LoopStep::AssistantMessage(message) => {
            let events = session.replay().await.unwrap_or_default();
            let message_id = events
                .iter()
                .rev()
                .find_map(|event| match event {
                    crate::SessionEvent::AssistantMessage { message } => {
                        Some(message.id.to_string())
                    }
                    _ => None,
                })
                .unwrap_or_else(|| "assistant-message".to_owned());
            let mut updates = Vec::new();
            for block in &message.content {
                match block {
                    crate::ContentBlock::Text { text } if !text.is_empty() => {
                        updates.push(json!({
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": message_id,
                            "content": { "type": "text", "text": text },
                        }));
                    }
                    crate::ContentBlock::Reasoning { text } if !text.is_empty() => {
                        updates.push(json!({
                            "sessionUpdate": "agent_thought_chunk",
                            "messageId": message_id,
                            "content": { "type": "text", "text": text },
                        }));
                    }
                    crate::ContentBlock::Image { attachment } => {
                        let Some(store) = images else {
                            return Err(
                                "cannot deliver assistant image: no attachment store is mounted"
                                    .to_owned(),
                            );
                        };
                        let Some(stored) = store.fetch(attachment) else {
                            return Err(
                                "cannot deliver assistant image: the attachment is unavailable or corrupt"
                                    .to_owned(),
                            );
                        };
                        updates.push(json!({
                            "sessionUpdate": "agent_message_chunk",
                            "messageId": message_id,
                            "content": {
                                "type": "image",
                                "mimeType": stored.media_type,
                                "data": crate::attachment::encode_base64(&stored.data),
                            },
                        }));
                    }
                    _ => {}
                }
            }
            if message.usage.is_some()
                && let Some(size) = events.iter().rev().find_map(|event| match event {
                    crate::SessionEvent::RequestContext { context_window, .. } => *context_window,
                    _ => None,
                })
            {
                let used = message
                    .usage
                    .as_ref()
                    .map(|usage| session_meter_used(&events, usage))
                    .unwrap_or(0);
                updates.push(json!({
                    "sessionUpdate": "usage_update",
                    "used": used,
                    "size": size,
                }));
            }
            send_updates(sink, session_id, updates)
        }
        crate::LoopStep::ToolStarted {
            id,
            name,
            arguments,
        } => {
            if let Err(message) = send_updates(
                sink,
                session_id,
                vec![json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": name,
                    "kind": "other",
                    "status": "in_progress",
                    "rawInput": parse_tool_arguments(arguments),
                })],
            ) {
                eprintln!("acp: tool call update was not delivered: {message}");
            }
            Ok(())
        }
        crate::LoopStep::ToolFinished {
            id,
            is_error,
            content,
        } => {
            let mut projected = Vec::new();
            for block in content {
                match block {
                    crate::ContentBlock::Text { text } => {
                        projected.push(json!({
                            "type": "content",
                            "content": { "type": "text", "text": text },
                        }));
                    }
                    crate::ContentBlock::Image { attachment } => {
                        let Some(store) = images else {
                            continue;
                        };
                        let Some(stored) = store.fetch(attachment) else {
                            continue;
                        };
                        projected.push(json!({
                            "type": "content",
                            "content": {
                                "type": "image",
                                "mimeType": stored.media_type,
                                "data": crate::attachment::encode_base64(&stored.data),
                            },
                        }));
                    }
                    _ => {}
                }
            }
            if let Err(message) = send_updates(
                sink,
                session_id,
                vec![json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": if *is_error { "failed" } else { "completed" },
                    "content": projected,
                })],
            ) {
                eprintln!("acp: tool result update was not delivered: {message}");
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn send_updates(
    sink: &mpsc::Sender<String>,
    session_id: &str,
    updates: Vec<Value>,
) -> Result<(), String> {
    for update in updates {
        let line = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update,
            },
        });
        sink.send(format!("{line}\n"))
            .map_err(|_| "session/update failed".to_owned())?;
    }
    Ok(())
}

fn parse_tool_arguments(value: &str) -> Value {
    serde_json::from_str(value).unwrap_or_else(|_| Value::String(value.to_owned()))
}

/// File, shell, and web tools the `acp` profile gives a session.
///
/// Subagent spawn stays off this table. This process only waits on a descendant tree when one was
/// attached; registering spawn tools without that table would start work close cannot drain.
fn register_productive_tools(
    tools: &crate::ToolRegistry,
    cwd: &Path,
    images: Option<Arc<crate::attachment::FileStore>>,
) {
    let workspace = cwd.to_path_buf();
    tools.register(crate::bash_tool(crate::PathPolicy::new(workspace.clone())));
    tools.register(crate::read_tool(workspace.clone()));
    tools.register(crate::write_tool(workspace.clone()));
    tools.register(crate::edit_tool(workspace.clone()));
    tools.register(crate::patch_tool(workspace.clone()));
    tools.register(crate::present_tool(
        workspace.clone(),
        std::sync::Arc::new(std::sync::Mutex::new(crate::DeliverableSet::new())),
    ));
    tools.register(crate::glob_tool(workspace.clone()));
    tools.register(crate::grep_tool(workspace.clone()));
    crate::document::tools::register_office_tools_with_images(tools, images.clone());
    let skills = crate::skill::Registry::new();
    crate::document::skill::register_bundled(&skills);
    tools.register(crate::skill_tool(Arc::new(skills)));
    if let Some(images) = images {
        crate::fs::model_tools::register_model_tools(tools, workspace.clone(), images);
    }
    let web = crate::build_web_from_env();
    if !web.is_empty() {
        let web = Arc::new(web);
        tools.register(crate::fetch_tool(Arc::clone(&web)));
        tools.register(crate::search_tool(web));
    }
    tools.register(crate::todo_tool(workspace.join(".girder-todos.json")));
    crate::e2b_overlay_tools(tools, workspace);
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
    if let Some(world) = crate::e2b::host::current_world_blocking() {
        return Ok(world.mount.runtime.cwd().to_owned());
    }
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

#[derive(Debug)]
enum AdmitError {
    Cancelled,
    Invalid(String),
    Internal(String),
}

/// Admit ACP text, resource links, and inline images into model-facing core blocks.
///
/// Every image is decoded and checked before the first one is stored. The durable log receives
/// only content-addressed references, never the wire's base64 bytes. A cancel that wins before or
/// after the write does not queue a user message.
fn admit_prompt_blocks(
    prompt: &Value,
    store: Option<&crate::attachment::FileStore>,
    image_enabled: bool,
    route_images: Option<bool>,
    cancel: &CancellationToken,
) -> Result<Vec<crate::ContentBlock>, AdmitError> {
    use crate::attachment::ImageShelf as _;

    let Some(blocks) = prompt.as_array() else {
        return Err(AdmitError::Invalid("prompt must be an array".to_owned()));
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
                if !image_enabled {
                    return Err(AdmitError::Invalid(
                        "inline image prompts were not advertised by this connection".to_owned(),
                    ));
                }
                let data = block.get("data").and_then(Value::as_str).ok_or_else(|| {
                    AdmitError::Invalid("image data must be canonical base64".to_owned())
                })?;
                let mime_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        AdmitError::Invalid("image mimeType must be a string".to_owned())
                    })?;
                let image = crate::attachment::EncodedImage {
                    data: data.to_owned(),
                    media_type: mime_type.to_owned(),
                    name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                };
                let decoded =
                    crate::attachment::admit_image(&image, &crate::attachment::Limits::default())
                        .map_err(|error| AdmitError::Invalid(error.to_string()))?;
                images.push(Some(decoded));
            }
            Some("audio") => {
                return Err(AdmitError::Invalid(
                    "audio prompt content is not supported".to_owned(),
                ));
            }
            Some("resource") => {
                return Err(AdmitError::Invalid(
                    "embedded resource prompt content is not supported".to_owned(),
                ));
            }
            _ => {
                return Err(AdmitError::Invalid(
                    "unsupported ACP prompt content".to_owned(),
                ));
            }
        }
    }
    let image_count = images.iter().filter(|image| image.is_some()).count();
    if image_count > 0 {
        if store.is_none() {
            return Err(AdmitError::Invalid(
                "no attachment store is mounted".to_owned(),
            ));
        }
        match route_images {
            None => {
                return Err(AdmitError::Invalid(
                    "the current model route could not be resolved for image input".to_owned(),
                ));
            }
            Some(false) => {
                return Err(AdmitError::Invalid(
                    "the current model does not declare image input".to_owned(),
                ));
            }
            Some(true) => {}
        }
        if cancel.is_cancelled() {
            return Err(AdmitError::Cancelled);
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
                if cancel.is_cancelled() {
                    return Err(AdmitError::Cancelled);
                }
                let Some(store) = store else {
                    return Err(AdmitError::Invalid(
                        "no attachment store is mounted".to_owned(),
                    ));
                };
                let decoded = images[index].take().ok_or_else(|| {
                    AdmitError::Internal("image admission lost its decoded payload".to_owned())
                })?;
                let reference = store.insert("", decoded).map_err(|error| {
                    AdmitError::Internal(format!("image persistence failed: {error}"))
                })?;
                if cancel.is_cancelled() {
                    return Err(AdmitError::Cancelled);
                }
                output.push(crate::ContentBlock::Image {
                    attachment: crate::ImageContentRef::from_image_ref(&reference),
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
        return Err(AdmitError::Invalid("empty prompt".to_owned()));
    }
    Ok(output)
}

fn remember(log: &crate::MemorySession, event: crate::SessionEvent) {
    use crate::Session as _;
    drop(log.append(event));
}

fn model_value(provider: &str, model: &str) -> String {
    serde_json::to_string(&json!([provider, model])).unwrap_or_else(|_| "[]".to_owned())
}

fn fallback_models(model: &str) -> Vec<crate::ModelInfo> {
    let mut models = vec![synthetic_model(model)];
    if model.to_ascii_lowercase().contains("deepseek") {
        for extra in ["deepseek-chat", "deepseek-reasoner"] {
            if !models.iter().any(|known| known.id == extra) {
                models.push(synthetic_model(extra));
            }
        }
    }
    models
}

fn synthetic_model(model: &str) -> crate::ModelInfo {
    let mut info = crate::ModelInfo::text(model, 64_000, 8_192);
    if model.to_ascii_lowercase().contains("deepseek") {
        info = info.with_reasoning();
    }
    info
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
    fn routes_snapshot(&self) -> Option<Arc<crate::RouteRegistry>> {
        self.routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn provider_for_model(&self, model: &str) -> String {
        if let Some(routes) = self.routes_snapshot() {
            for name in routes.names() {
                if routes.resolve(&name, Some(model)).is_ok() {
                    return name;
                }
            }
        }
        default_provider()
    }

    fn model_info(&self, provider: &str, model: &str) -> Option<crate::ModelInfo> {
        if let Some(routes) = self.routes_snapshot()
            && let Ok((_, info)) = routes.resolve(provider, Some(model))
        {
            return Some(info.clone());
        }
        if provider == "girder" {
            return fallback_models(model)
                .into_iter()
                .find(|info| info.id == model);
        }
        None
    }

    fn choice_known(&self, provider: &str, model: &str) -> bool {
        self.model_info(provider, model).is_some()
            || (provider == "girder" && fallback_models(model).iter().any(|info| info.id == model))
    }

    fn default_reasoning(&self, provider: &str, model: &str) -> Option<String> {
        self.model_info(provider, model)
            .and_then(|info| info.default_reasoning_effort)
    }

    fn reasoning_known(&self, provider: &str, model: &str, value: &str) -> bool {
        let Some(info) = self.model_info(provider, model) else {
            return false;
        };
        let Some(efforts) = info.reasoning_efforts.as_ref() else {
            return false;
        };
        if value.is_empty() {
            return info.default_reasoning_effort.is_none();
        }
        efforts.iter().any(|(id, _)| id == value)
    }

    fn parse_model_choice(&self, value: &str) -> Option<(String, String)> {
        let parsed: Value = serde_json::from_str(value).ok()?;
        let pair = parsed.as_array()?;
        if pair.len() != 2 {
            return None;
        }
        let provider = pair.first().and_then(Value::as_str)?;
        let model = pair.get(1).and_then(Value::as_str)?;
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        if self.choice_known(provider, model) {
            Some((provider.to_owned(), model.to_owned()))
        } else {
            None
        }
    }

    fn route_accepts_images(&self, provider: &str, model: &str) -> Option<bool> {
        self.model_info(provider, model).map(|info| {
            info.input_modalities
                .iter()
                .any(|modality| matches!(modality, crate::Modality::Image))
        })
    }

    fn supports_image_prompts(&self) -> bool {
        if self.image_store.is_none() {
            return false;
        }
        let Some(runner) = &self.runner else {
            return false;
        };
        let provider = self.provider_for_model(&runner.model);
        self.route_accepts_images(&provider, &runner.model) == Some(true)
    }

    fn config_options(
        &self,
        provider: &str,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Value {
        let Some(model) = model else {
            return json!([]);
        };
        let groups = self.model_groups(provider, model);
        let current = model_value(provider, model);
        let mut options = vec![json!({
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current,
            "options": groups,
        })];
        if let Some(info) = self.model_info(provider, model)
            && let Some(efforts) = info.reasoning_efforts.clone()
            && !efforts.is_empty()
        {
            let mut effort_options = Vec::new();
            if info.default_reasoning_effort.is_none() {
                effort_options.push(json!({ "value": "", "name": "Provider default" }));
            }
            for (id, name) in efforts {
                effort_options.push(json!({ "value": id, "name": name }));
            }
            let current_effort = reasoning_effort.unwrap_or("").to_owned();
            options.push(json!({
                "id": "reasoning_effort",
                "name": "Reasoning effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": current_effort,
                "options": effort_options,
            }));
        }
        Value::Array(options)
    }

    fn model_groups(&self, provider: &str, model: &str) -> Vec<Value> {
        let mut groups = Vec::new();
        if let Some(routes) = self.routes_snapshot() {
            for name in routes.names() {
                let Ok(route) = routes.get(&name) else {
                    continue;
                };
                let options: Vec<Value> = route
                    .models
                    .iter()
                    .map(|info| {
                        json!({
                            "value": model_value(&route.name, &info.id),
                            "name": info.display_name,
                        })
                    })
                    .collect();
                if !options.is_empty() {
                    groups.push(json!({
                        "group": route.name,
                        "name": route.display_name,
                        "options": options,
                    }));
                }
            }
        }
        if groups.is_empty() {
            let options: Vec<Value> = fallback_models(model)
                .into_iter()
                .map(|info| {
                    json!({
                        "value": model_value("girder", &info.id),
                        "name": info.display_name,
                    })
                })
                .collect();
            groups.push(json!({
                "group": "girder",
                "name": "girder",
                "options": options,
            }));
        }
        let current = model_value(provider, model);
        let present = groups.iter().any(|group| {
            group
                .get("options")
                .and_then(Value::as_array)
                .is_some_and(|options| {
                    options.iter().any(|option| {
                        option.get("value").and_then(Value::as_str) == Some(current.as_str())
                    })
                })
        });
        if !present {
            if let Some(group) = groups
                .iter_mut()
                .find(|group| group.get("group").and_then(Value::as_str) == Some(provider))
            {
                if let Some(options) = group.get_mut("options").and_then(Value::as_array_mut) {
                    options.insert(0, json!({ "value": current, "name": model }));
                }
            } else {
                groups.push(json!({
                    "group": provider,
                    "name": provider,
                    "options": [{ "value": current, "name": model }],
                }));
            }
        }
        groups
    }

    fn emit_config_update(&self, session_id: &str, options: &Value) -> bool {
        let Some(sink) = self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return false;
        };
        let line = json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "config_option_update",
                    "configOptions": options,
                }
            }
        });
        sink.send(format!("{line}\n")).is_ok()
    }

    fn note_published(&self, session_id: &str, options: &Value) {
        self.published_options
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_owned(), options.to_string());
    }

    fn emit_catalog_changes(&self) {
        let sessions: Vec<_> = {
            let records = self
                .records
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            records
                .values()
                .filter(|record| record.active)
                .map(|record| {
                    (
                        record.id.clone(),
                        record.provider.clone(),
                        record.model.clone(),
                        record.reasoning_effort.clone(),
                    )
                })
                .collect()
        };
        for (id, provider, model, reasoning) in sessions {
            let options = self.config_options(&provider, model.as_deref(), reasoning.as_deref());
            let encoded = options.to_string();
            let already_published = self
                .published_options
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&id)
                .is_some_and(|previous| previous == &encoded);
            if already_published {
                continue;
            }
            // Record the options only after the client can see them. A missing sink, or a send
            // that fails, leaves the previous publication in place so the next catalogue pass
            // tries again.
            if self.emit_config_update(&id, &options) {
                self.note_published(&id, &options);
            }
        }
    }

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
            provider: record.provider.clone(),
            model: record.model.clone(),
            reasoning_effort: record.reasoning_effort.clone(),
            origin: record.origin.clone(),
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
            let mut seen = BTreeSet::new();
            for entry in entries {
                let Some(entry) = entry.as_object() else {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}].headers contains an invalid header entry"
                    )));
                };
                let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
                let value = entry.get("value").and_then(Value::as_str).unwrap_or("");
                if !valid_header_name(name) || !valid_header_value(value) {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}].headers contains an invalid header entry"
                    )));
                }
                let identity = name.to_ascii_lowercase();
                if !seen.insert(identity) {
                    return Err(Fault::invalid(format!(
                        "mcpServers[{index}].headers contains duplicate name: {name}"
                    )));
                }
                headers.insert(name.to_owned(), value.to_owned());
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
            let raw_name = server.get("name").and_then(Value::as_str).unwrap_or("");
            let name = normalize_server_name(raw_name)?;
            if !names.insert(name.clone()) {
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
                                {
                                    return Err(Fault::invalid(format!(
                                        "mcpServers[{index}].env contains an invalid environment entry"
                                    )));
                                }
                                if environment
                                    .insert(name.to_owned(), value.to_owned())
                                    .is_some()
                                {
                                    return Err(Fault::invalid(format!(
                                        "mcpServers[{index}].env contains duplicate name: {name}"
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
                    if !absolute_http_url(url) {
                        return Err(Fault::invalid(format!(
                            "mcpServers[{index}].url must be an absolute HTTP(S) URL"
                        )));
                    }
                    let mut headers = http_headers(server.get("headers"), index)?;
                    if let Some(key) = server
                        .get("oauth")
                        .and_then(|oauth| {
                            oauth
                                .get("credentialKey")
                                .or_else(|| oauth.get("credential_key"))
                        })
                        .and_then(Value::as_str)
                        .filter(|key| !key.is_empty())
                        && let Ok(Some(record)) = crate::credentials::lookup::read_record(key)
                        && let Some(token) = crate::mcp::config::grant_access_token(&record)
                    {
                        headers
                            .entry("Authorization".to_owned())
                            .or_insert_with(|| format!("Bearer {token}"));
                    }
                    let transport = crate::McpHttp::new(&name, url, headers).map_err(|error| {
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

fn normalize_server_name(name: &str) -> Result<String, Fault> {
    // JavaScript `String.prototype.trim` and `/[\u0000-\u001f\u007f]/`. Rust `trim` also strips
    // U+0085, and `char::is_control` includes the C1 range, both of which upstream slugs.
    if js_trim_is_empty(name) || name.chars().any(is_js_c0_or_del) {
        return Err(Fault::invalid("mcpServers contains an invalid server name"));
    }
    if !name.is_empty()
        && name.len() <= 32
        && name.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '_' || character == '-'
        })
    {
        return Ok(name.to_owned());
    }
    let decomposed = icu_normalizer::DecomposingNormalizer::new_nfkd().normalize(name);
    let mut raw_slug = String::new();
    let mut pending_break = false;
    for character in decomposed.chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            if pending_break && !raw_slug.is_empty() {
                raw_slug.push('_');
            }
            pending_break = false;
            raw_slug.push(character);
        } else {
            pending_break = true;
        }
    }
    let trimmed = raw_slug.trim_matches('_');
    let slug = utf16_prefix(
        if trimmed.is_empty() {
            "server"
        } else {
            trimmed
        },
        20,
    );
    use sha2::{Digest as _, Sha256};
    let digest = hex_prefix(&Sha256::digest(name.as_bytes()));
    Ok(utf16_prefix(&format!("{slug}_{digest}"), 32))
}

/// JavaScript `String.prototype.slice` counts UTF-16 code units.
fn utf16_prefix(value: &str, units: usize) -> String {
    let mut taken = 0;
    let mut out = String::new();
    for character in value.chars() {
        let width = character.len_utf16();
        if taken + width > units {
            break;
        }
        taken += width;
        out.push(character);
    }
    out
}

/// Session occupancy for `usage_update.used`.
///
/// Upstream's meter is the running context, not the last assistant message's output. A later call
/// whose prompt is at least as large as the previous prompt already contains that history, so it
/// replaces the meter. A later call whose prompt shrank did not include the earlier turns, so its
/// tokens are added. The log stores input and output only; this message's `cached` bucket is folded
/// into the matching call. Cache writes are not on [`crate::TokenUsage`].
fn session_meter_used(events: &[crate::SessionEvent], usage: &crate::TokenUsage) -> u64 {
    let mut samples: Vec<(u64, u64)> = Vec::new();
    for event in events {
        if let crate::SessionEvent::ModelUsage {
            input_tokens,
            output_tokens,
            ..
        } = event
        {
            samples.push((*input_tokens, input_tokens.saturating_add(*output_tokens)));
        }
    }
    let message_logged = usage.input.saturating_add(usage.output);
    let message_prompt = usage.input.saturating_add(usage.cached);
    let message_total = message_prompt.saturating_add(usage.output);
    match samples.last_mut() {
        Some(last) if last.0 == usage.input && last.1 == message_logged => {
            last.0 = message_prompt;
            last.1 = message_total;
        }
        _ => samples.push((message_prompt, message_total)),
    }
    let mut meter = 0u64;
    let mut covered = 0u64;
    let mut started = false;
    for (prompt, total) in samples {
        if !started || prompt >= covered {
            meter = total;
            covered = prompt;
            started = true;
        } else {
            meter = meter.saturating_add(total);
        }
    }
    meter
}

/// JavaScript `String.prototype.trim` removes leading and trailing WhiteSpace and LineTerminator
/// characters. U+0085 is not in that set; U+FEFF is.
fn js_trim_is_empty(name: &str) -> bool {
    name.trim_matches(is_js_trim_whitespace).is_empty()
}

fn is_js_trim_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    ) || ('\u{2000}'..='\u{200A}').contains(&character)
}

fn is_js_c0_or_del(character: char) -> bool {
    ('\0'..='\u{001f}').contains(&character) || character == '\u{007f}'
}

fn hex_prefix(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::new();
    for byte in bytes.iter().take(4) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            matches!(
                byte,
                b'0'..=b'9'
                    | b'A'..=b'Z'
                    | b'a'..=b'z'
                    | b'!'
                    | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            )
        })
}

fn valid_header_value(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte == b'\t' || (0x20..0x7f).contains(&byte))
}

fn absolute_http_url(value: &str) -> bool {
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"));
    let Some(rest) = rest else {
        return false;
    };
    !rest.is_empty() && !rest.starts_with('/') && !rest.starts_with(' ')
}

fn session_agent(
    id: &str,
    cwd: &str,
    provider: &str,
    model: Option<&str>,
    reasoning: Option<&str>,
) -> Result<Arc<crate::Agent>, Fault> {
    let session_id = crate::SessionId::new(id)
        .map_err(|_| Fault::internal("turn failed: the session id cannot name an agent"))?;
    let options = match model {
        Some(model) => {
            let mut options = crate::AgentOptions::new(provider, model);
            if let Some(effort) = reasoning {
                options.reasoning_effort = Some(effort.to_owned());
            }
            options
        }
        None => crate::AgentOptions::default(),
    };
    let spec = crate::AgentSpec::root(session_id, options).with_cwd(cwd);
    let agent = Arc::new(crate::Agent::new(spec));
    agent.bind_handle();
    Ok(agent)
}

fn listable_record(record: &Record, activating: &BTreeSet<String>) -> bool {
    !record.active
        && !activating.contains(&record.id)
        && record.origin.as_deref() != Some("subagent")
        && Path::new(&record.cwd).is_absolute()
}

fn listable_stored(stored: &StoredSession) -> bool {
    stored.origin.as_deref() != Some("subagent") && Path::new(&stored.cwd).is_absolute()
}

fn canonical_cwd(raw: &str) -> String {
    if crate::e2b::host::e2b_active() {
        return crate::e2b::tool_io::session_cwd_spelling(Path::new(raw))
            .to_string_lossy()
            .into_owned();
    }
    match std::fs::canonicalize(raw) {
        Ok(path) => path.to_string_lossy().into_owned(),
        Err(_) => lexical_absolute(raw),
    }
}

fn same_directory(left: &str, right: &str) -> bool {
    if crate::e2b::host::e2b_active() {
        return lexical_absolute(left) == lexical_absolute(right);
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => lexical_absolute(left) == lexical_absolute(right),
    }
}

fn lexical_absolute(raw: &str) -> String {
    let mut parts = Vec::new();
    for component in Path::new(raw).components() {
        match component {
            Component::RootDir => parts.clear(),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(part) => parts.push(part.to_os_string()),
            Component::Prefix(_) => {}
        }
    }
    let mut out = std::path::PathBuf::from("/");
    for part in parts {
        out.push(part);
    }
    out.to_string_lossy().into_owned()
}

fn classify_permission(result: Option<&Value>, error: Option<&Value>) -> PermissionAnswer {
    if error.is_some() {
        return PermissionAnswer::Unavailable;
    }
    let Some(outcome) = result.and_then(|value| value.get("outcome")) else {
        return PermissionAnswer::Unavailable;
    };
    if outcome.get("outcome").and_then(Value::as_str) == Some("cancelled") {
        return PermissionAnswer::Cancelled;
    }
    if outcome.get("optionId").and_then(Value::as_str) == Some("allow-once") {
        PermissionAnswer::AllowedOnce
    } else {
        PermissionAnswer::Rejected
    }
}

fn rpc_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(text) => Some(format!("s:{text}")),
        Value::Number(number) => Some(format!("n:{number}")),
        _ => None,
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
            true,
            Some(true),
            &CancellationToken::new(),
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

    struct CancelThenAnswer {
        calls: std::sync::atomic::AtomicUsize,
        started: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::LlmProvider for CancelThenAnswer {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let started = Arc::clone(&self.started);
            Box::pin(async move {
                if call == 0 {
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
                }
                if cancel.is_cancelled() {
                    return Err(crate::LlmError::Provider(
                        "the next prompt was already cancelled".to_owned(),
                    ));
                }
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

    #[test]
    fn unknown_methods_are_method_not_found() {
        let server = Server::new();
        let missing = server.handle("session/load", &json!({})).expect_err("load");
        assert_eq!(missing.code, -32601);
        assert!(missing.message.contains("Method not found"));
    }

    #[test]
    fn permission_answers_cover_the_four_outcomes() {
        use crate::interaction::approval::{ApprovalError, Approver, Decision};

        assert!(matches!(
            classify_permission(
                Some(&json!({ "outcome": { "optionId": "allow-once" } })),
                None
            ),
            PermissionAnswer::AllowedOnce
        ));
        assert!(matches!(
            classify_permission(
                Some(&json!({ "outcome": { "optionId": "reject-once" } })),
                None
            ),
            PermissionAnswer::Rejected
        ));
        assert!(matches!(
            classify_permission(
                Some(&json!({ "outcome": { "optionId": "allow_once" } })),
                None
            ),
            PermissionAnswer::Rejected
        ));
        assert!(matches!(
            classify_permission(
                Some(&json!({ "outcome": { "outcome": "cancelled", "optionId": "allow-once" } })),
                None
            ),
            PermissionAnswer::Cancelled
        ));
        assert!(matches!(
            classify_permission(None, Some(&json!({ "code": -32603 }))),
            PermissionAnswer::Unavailable
        ));
        assert!(matches!(
            classify_permission(Some(&json!({})), None),
            PermissionAnswer::Unavailable
        ));

        let (sink, received) = mpsc::channel();
        let waiters: PermissionWaiters = Arc::new(Mutex::new(BTreeMap::new()));
        let approver = AcpApprover {
            sink,
            waiters: Arc::clone(&waiters),
            ids: Arc::new(AtomicU64::new(1)),
            cancel: CancellationToken::new(),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let unanswered =
            crate::interaction::approval::Request::new("bash", "run a command").expect("request");
        let error = runtime
            .block_on(approver.ask(unanswered))
            .expect_err("no call id");
        assert_eq!(error, ApprovalError::NoApprover);
        assert!(received.try_recv().is_err());

        let request = crate::interaction::approval::Request::new("bash", "run a command")
            .expect("request")
            .with_session("session")
            .with_call_id("call-1");
        let pending = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(approver.ask(request))
        });
        let line = received
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("permission");
        let frame: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(frame["method"], "session/request_permission");
        assert_eq!(frame["params"]["toolCall"]["toolCallId"], "call-1");
        assert!(frame["params"]["toolCall"].get("title").is_none());
        assert_eq!(frame["params"]["options"][0]["optionId"], "allow-once");
        assert_eq!(frame["params"]["options"][0]["kind"], "allow_once");
        assert_eq!(frame["params"]["options"][1]["optionId"], "reject-once");
        assert_eq!(frame["params"]["options"][1]["kind"], "reject_once");
        let id = frame["id"].as_str().expect("id").to_owned();
        waiters
            .lock()
            .expect("waiters")
            .remove(&id)
            .expect("waiter")
            .send(PermissionAnswer::AllowedOnce)
            .expect("answer");
        let decision = pending.join().expect("join").expect("allowed");
        assert!(matches!(decision, Decision::Approved { .. }));
    }

    #[test]
    fn dollar_cancel_request_aborts_the_in_flight_prompt() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Arc::new(Server::with_provider(
            Arc::new(HoldingProvider {
                started: Arc::clone(&started),
            }),
            "test-model",
        ));
        let id = session_id(&server);
        let rpc_id = json!(7);
        server.prepare_request(&rpc_id, "session/prompt");
        let worker = {
            let server = Arc::clone(&server);
            let id = id.clone();
            std::thread::spawn(move || {
                server.dispatch_request(
                    &json!(7),
                    "session/prompt",
                    &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hold" }] }),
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
        server
            .handle("$/cancel_request", &json!({ "id": 7 }))
            .expect("cancel request");
        let cancelled = worker.join().expect("worker").expect("prompt");
        assert_eq!(cancelled["stopReason"], "cancelled");
    }

    #[test]
    fn close_quiesces_an_in_flight_prompt() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Arc::new(Server::with_provider(
            Arc::new(HoldingProvider {
                started: Arc::clone(&started),
            }),
            "test-model",
        ));
        let id = session_id(&server);
        let worker = {
            let server = Arc::clone(&server);
            let id = id.clone();
            std::thread::spawn(move || {
                server.handle(
                    "session/prompt",
                    &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hold" }] }),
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
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let cancelled = worker.join().expect("worker").expect("prompt");
        assert_eq!(cancelled["stopReason"], "cancelled");
        let listed = server.handle("session/list", &json!({})).expect("list");
        assert_eq!(listed["sessions"][0]["sessionId"], id);
    }

    #[test]
    fn set_config_emits_config_option_update() {
        let server = Server::with_provider(Arc::new(quiet_provider()), "deepseek-chat");
        let (sink, received) = mpsc::channel();
        server.attach_notification_sink(sink);
        let created = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id");
        let model = created["configOptions"][0]["currentValue"]
            .as_str()
            .expect("model");
        assert_eq!(
            model,
            serde_json::to_string(&json!(["girder", "deepseek-chat"])).unwrap()
        );
        server
            .handle(
                "session/set_config_option",
                &json!({ "sessionId": id, "configId": "reasoning_effort", "value": "low" }),
            )
            .expect("config");
        let frame: Value = serde_json::from_str(
            &received
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("update"),
        )
        .expect("json");
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
        let options = frame["params"]["update"]["configOptions"]
            .as_array()
            .expect("options");
        let reasoning = options
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .expect("reasoning");
        assert_eq!(reasoning["currentValue"], "low");
    }

    #[test]
    fn tool_arguments_parse_into_raw_input() {
        assert_eq!(
            parse_tool_arguments(r#"{"path":"a"}"#),
            json!({ "path": "a" })
        );
        assert_eq!(parse_tool_arguments("not json"), json!("not json"));
    }

    #[test]
    fn assistant_images_and_usage_are_projected() {
        let root = std::env::temp_dir().join(format!(
            "girder-acp-usage-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = crate::attachment::FileStore::open(&root).expect("store");
        let image = crate::attachment::EncodedImage {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=".to_owned(),
            media_type: "image/png".to_owned(),
            name: None,
        };
        let decoded = crate::attachment::admit_image(&image, &crate::attachment::Limits::default())
            .expect("decode");
        let reference = crate::attachment::ImageShelf::insert(&store, "", decoded).expect("store");
        let session = crate::MemorySession::new();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime
            .block_on(crate::Session::append(
                &session,
                crate::SessionEvent::RequestContext {
                    provider: "girder".to_owned(),
                    model: "vision".to_owned(),
                    context_window: Some(40),
                    system_prompt_update: None,
                },
            ))
            .expect("context");
        let (sink, received) = mpsc::channel();
        let step = crate::LoopStep::AssistantMessage(crate::AssistantMessage {
            content: vec![crate::ContentBlock::Image {
                attachment: reference.id.into(),
            }],
            usage: Some(crate::TokenUsage {
                input: 3,
                output: 5,
                cached: 1,
            }),
            finish: Some(crate::FinishReason::Stop),
        });
        runtime
            .block_on(emit_step_update(
                Some(&sink),
                "session",
                &session,
                Some(&store),
                &step,
            ))
            .expect("emit");
        let mut updates = Vec::new();
        while let Ok(line) = received.try_recv() {
            updates.push(serde_json::from_str::<Value>(line.trim()).expect("json"));
        }
        assert!(updates.iter().any(|frame| {
            frame["params"]["update"]["content"]["type"] == "image"
                && frame["params"]["update"]["content"]["mimeType"] == "image/png"
                && frame["params"]["update"]["content"]["data"]
                    .as_str()
                    .is_some_and(|data| !data.is_empty())
        }));
        assert!(updates.iter().any(|frame| {
            frame["params"]["update"]["sessionUpdate"] == "usage_update"
                && frame["params"]["update"]["used"] == 9
                && frame["params"]["update"]["size"] == 40
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_names_are_slugged_and_headers_are_case_insensitive() {
        assert_eq!(normalize_server_name("local_1").expect("name"), "local_1");
        assert_eq!(normalize_server_name("___").expect("underscores"), "___");
        assert_eq!(
            normalize_server_name(&"a".repeat(40)).expect("long"),
            "aaaaaaaaaaaaaaaaaaaa_e33cdf9c"
        );
        assert_eq!(
            normalize_server_name("\u{fb01}le").expect("nfkd"),
            "file_e187bbaa"
        );
        assert_eq!(
            normalize_server_name("café").expect("accent"),
            "cafe_850f7dc4"
        );
        assert_eq!(
            normalize_server_name("Hello World!").expect("slug"),
            "Hello_World_7f83b165"
        );
        assert_eq!(
            normalize_server_name("!!!").expect("marks"),
            "server_e84c538e"
        );
        assert_eq!(
            normalize_server_name("ÄÖÜ").expect("umlaut"),
            "A_O_U_1eccaaf0"
        );
        assert_eq!(
            normalize_server_name("你好").expect("cjk"),
            "server_670d9743"
        );
        assert_eq!(
            normalize_server_name("a--b  c").expect("collapse"),
            "a--b_c_add5f97b"
        );
        assert_eq!(
            normalize_server_name("e\u{0301}").expect("combining"),
            "e_bf12767b"
        );
        assert_eq!(
            normalize_server_name("\u{0085}only").expect("nel"),
            "only_0a197c9b"
        );
        assert_eq!(
            normalize_server_name("\u{0085}").expect("nel only"),
            "server_f7e0ef1c"
        );
        assert_eq!(
            normalize_server_name("\u{feff}only").expect("bom"),
            "only_64b56b16"
        );
        assert!(normalize_server_name(" ").is_err());
        assert!(normalize_server_name("\u{feff}").is_err());
        assert!(normalize_server_name("bad\u{0001}name").is_err());
        let duplicate = start_mcp(
            &json!([
                { "name": "local", "command": "/bin/true" },
                { "name": "local", "command": "/bin/true" }
            ]),
            "/tmp",
        )
        .expect_err("duplicate");
        assert!(duplicate.message.contains("duplicate normalized name"));
        let headers = start_mcp(
            &json!([{
                "name": "web",
                "type": "http",
                "url": "https://example.test/mcp",
                "headers": [
                    { "name": "X-Token", "value": "a" },
                    { "name": "x-token", "value": "b" }
                ]
            }]),
            "/tmp",
        )
        .expect_err("headers");
        assert!(headers.message.contains("duplicate name"));
        let sse = start_mcp(
            &json!([{ "name": "live", "type": "sse", "url": "http://example.test" }]),
            "/tmp",
        )
        .expect_err("sse");
        assert!(sse.message.contains("not supported"));
    }

    #[test]
    fn resume_matches_the_canonical_directory() {
        let root = std::env::temp_dir().join(format!(
            "girder-acp-cwd-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let workspace = root.join("workspace");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&workspace, &alias).expect("symlink");
        let server = Server::new();
        let created = server
            .handle("session/new", &json!({ "cwd": alias.to_string_lossy() }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id").to_owned();
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let canonical = std::fs::canonicalize(&workspace).expect("canonical");
        server
            .handle(
                "session/resume",
                &json!({ "sessionId": id, "cwd": canonical.to_string_lossy() }),
            )
            .expect("resume canonical");
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close again");
        let mismatch = server
            .handle(
                "session/resume",
                &json!({ "sessionId": id, "cwd": elsewhere.to_string_lossy() }),
            )
            .expect_err("other directory");
        assert!(mismatch.message.contains("cwd does not match"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_hides_active_subagent_and_non_absolute_sessions() {
        let root = std::env::temp_dir().join(format!(
            "girder-acp-list-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let server = Server::new().persist_under(&root);
        let created = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id").to_owned();
        let active = server.handle("session/list", &json!({})).expect("active");
        assert!(active["sessions"].as_array().expect("sessions").is_empty());
        std::fs::write(
            root.join("subagent-session.json"),
            serde_json::to_vec(&json!({
                "id": "subagent-session",
                "cwd": "/tmp",
                "createdAt": 1,
                "provider": "girder",
                "model": null,
                "origin": "subagent",
                "mcpServers": [],
                "events": []
            }))
            .expect("json"),
        )
        .expect("write");
        std::fs::write(
            root.join("relative-session.json"),
            serde_json::to_vec(&json!({
                "id": "relative-session",
                "cwd": "relative",
                "createdAt": 2,
                "provider": "girder",
                "model": null,
                "mcpServers": [],
                "events": []
            }))
            .expect("json"),
        )
        .expect("write");
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let listed = server.handle("session/list", &json!({})).expect("list");
        let ids: Vec<_> = listed["sessions"]
            .as_array()
            .expect("sessions")
            .iter()
            .filter_map(|session| session["sessionId"].as_str())
            .collect();
        assert_eq!(ids, vec![id.as_str()]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_prompts_are_advertised_only_when_the_route_accepts_them() {
        let root = std::env::temp_dir().join(format!(
            "girder-acp-image-cap-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(crate::attachment::FileStore::open(&root).expect("store"));
        let mut routes = crate::RouteRegistry::new();
        routes
            .register(
                crate::Route::new("deepseek", "deepseek")
                    .with_model(crate::ModelInfo::text("vision", 1_000, 100).with_images())
                    .with_model(crate::ModelInfo::text("plain", 1_000, 100)),
            )
            .expect("route");
        let routes = Arc::new(routes);
        let text_only = Server::with_provider(Arc::new(quiet_provider()), "plain")
            .with_routes(Arc::clone(&routes))
            .with_image_store(Arc::clone(&store));
        let text_init = text_only.handle("initialize", &json!({})).expect("init");
        assert_eq!(
            text_init["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        let server = Server::with_provider(Arc::new(quiet_provider()), "vision")
            .with_routes(routes)
            .with_image_store(store);
        let without_store = Server::with_provider(Arc::new(quiet_provider()), "vision");
        assert_eq!(
            without_store
                .handle("initialize", &json!({}))
                .expect("init")["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        let init = server.handle("initialize", &json!({})).expect("init");
        assert_eq!(
            init["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        let id = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new")["sessionId"]
            .as_str()
            .expect("id")
            .to_owned();
        let image = json!([{
            "type": "image",
            "mimeType": "image/png",
            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        }]);
        server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": image }),
            )
            .expect("image prompt");
        let plain = serde_json::to_string(&json!(["deepseek", "plain"])).expect("value");
        server
            .handle(
                "session/set_config_option",
                &json!({ "sessionId": id, "configId": "model", "value": plain }),
            )
            .expect("switch");
        let refused = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": image }),
            )
            .expect_err("text model");
        assert_eq!(refused.code, -32602);
        assert!(refused.message.contains("does not declare image input"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_occupancy_follows_the_session_meter() {
        let earlier = crate::SessionEvent::ModelUsage {
            model: "m".to_owned(),
            input_tokens: 100,
            output_tokens: 20,
        };
        let usage = crate::TokenUsage {
            input: 130,
            output: 10,
            cached: 2,
        };
        assert_eq!(session_meter_used(&[earlier.clone()], &usage), 142);
        let same_call = crate::SessionEvent::ModelUsage {
            model: "m".to_owned(),
            input_tokens: 130,
            output_tokens: 10,
        };
        assert_eq!(
            session_meter_used(&[earlier.clone(), same_call], &usage),
            142
        );
        let incremental = crate::SessionEvent::ModelUsage {
            model: "m".to_owned(),
            input_tokens: 30,
            output_tokens: 10,
        };
        let added = crate::TokenUsage {
            input: 30,
            output: 10,
            cached: 0,
        };
        assert_eq!(
            session_meter_used(&[earlier, incremental], &added),
            160,
            "a later prompt that does not cover earlier turns is added"
        );
        let cached_history = crate::SessionEvent::ModelUsage {
            model: "m".to_owned(),
            input_tokens: 10,
            output_tokens: 5,
        };
        let covered = crate::TokenUsage {
            input: 10,
            output: 5,
            cached: 120,
        };
        assert_eq!(
            session_meter_used(
                &[
                    crate::SessionEvent::ModelUsage {
                        model: "m".to_owned(),
                        input_tokens: 100,
                        output_tokens: 20,
                    },
                    cached_history
                ],
                &covered
            ),
            135,
            "cache restores the prompt size that already includes history"
        );
    }

    #[test]
    fn a_catalog_change_emits_config_option_update_only_when_options_differ() {
        let mut routes = crate::RouteRegistry::new();
        routes
            .register(
                crate::Route::new("deepseek", "deepseek")
                    .with_model(crate::ModelInfo::text("a", 1_000, 100)),
            )
            .expect("route");
        let server =
            Server::with_provider(Arc::new(quiet_provider()), "a").with_routes(Arc::new(routes));
        let (sink, received) = mpsc::channel();
        server.attach_notification_sink(sink);
        let _id = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new")["sessionId"]
            .as_str()
            .expect("id")
            .to_owned();
        let mut expanded = crate::RouteRegistry::new();
        expanded
            .register(
                crate::Route::new("deepseek", "deepseek")
                    .with_model(crate::ModelInfo::text("a", 1_000, 100))
                    .with_model(crate::ModelInfo::text("b", 1_000, 100)),
            )
            .expect("route");
        server.replace_routes(Arc::new(expanded));
        let frame: Value = serde_json::from_str(
            &received
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("update"),
        )
        .expect("json");
        assert_eq!(
            frame["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
        assert!(
            frame["params"]["update"]["configOptions"]
                .to_string()
                .contains('b')
        );
        let mut same = crate::RouteRegistry::new();
        same.register(
            crate::Route::new("deepseek", "deepseek")
                .with_model(crate::ModelInfo::text("a", 1_000, 100))
                .with_model(crate::ModelInfo::text("b", 1_000, 100)),
        )
        .expect("route");
        server.replace_routes(Arc::new(same));
        assert!(received.try_recv().is_err());

        let early = Server::with_provider(Arc::new(quiet_provider()), "a")
            .with_routes(Arc::new(crate::RouteRegistry::new()));
        let early_id = early
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new")["sessionId"]
            .as_str()
            .expect("id")
            .to_owned();
        let mut before_sink = crate::RouteRegistry::new();
        before_sink
            .register(
                crate::Route::new("deepseek", "deepseek")
                    .with_model(crate::ModelInfo::text("a", 1_000, 100))
                    .with_model(crate::ModelInfo::text("b", 1_000, 100)),
            )
            .expect("route");
        early.replace_routes(Arc::new(before_sink));
        let (late_sink, late_received) = mpsc::channel();
        early.attach_notification_sink(late_sink);
        let late: Value = serde_json::from_str(
            &late_received
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("deferred update"),
        )
        .expect("json");
        assert_eq!(late["params"]["sessionId"], early_id);
        assert_eq!(
            late["params"]["update"]["sessionUpdate"],
            "config_option_update"
        );
        assert!(
            late["params"]["update"]["configOptions"]
                .to_string()
                .contains('b')
        );
    }

    #[test]
    fn cancelling_without_a_prompt_does_not_poison_the_next_turn() {
        let server = Server::with_provider(Arc::new(quiet_provider()), "test-model");
        let id = session_id(&server);
        server
            .handle("session/cancel", &json!({ "sessionId": id }))
            .expect("cancel");
        let again = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "again" }] }),
            )
            .expect("next");
        assert_eq!(again["stopReason"], "end_turn");
    }

    #[test]
    fn a_cancelled_flight_does_not_pre_cancel_the_next_prompt() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Arc::new(Server::with_provider(
            Arc::new(CancelThenAnswer {
                calls: std::sync::atomic::AtomicUsize::new(0),
                started: Arc::clone(&started),
            }),
            "test-model",
        ));
        let id = session_id(&server);
        let worker = {
            let server = Arc::clone(&server);
            let id = id.clone();
            std::thread::spawn(move || {
                server.handle(
                    "session/prompt",
                    &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hold" }] }),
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
        server
            .handle("session/cancel", &json!({ "sessionId": id }))
            .expect("cancel");
        let cancelled = worker.join().expect("worker").expect("cancelled prompt");
        assert_eq!(cancelled["stopReason"], "cancelled");
        let again = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "next" }] }),
            )
            .expect("next prompt");
        assert_eq!(again["stopReason"], "end_turn");
    }

    #[test]
    fn close_then_resume_does_not_pre_cancel_the_next_prompt() {
        let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server = Arc::new(Server::with_provider(
            Arc::new(CancelThenAnswer {
                calls: std::sync::atomic::AtomicUsize::new(0),
                started: Arc::clone(&started),
            }),
            "test-model",
        ));
        let id = session_id(&server);
        let worker = {
            let server = Arc::clone(&server);
            let id = id.clone();
            std::thread::spawn(move || {
                server.handle(
                    "session/prompt",
                    &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hold" }] }),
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
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let cancelled = worker.join().expect("worker").expect("closed prompt");
        assert_eq!(cancelled["stopReason"], "cancelled");
        server
            .handle(
                "session/resume",
                &json!({ "sessionId": id, "cwd": "/tmp", "mcpServers": [] }),
            )
            .expect("resume");
        let again = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "next" }] }),
            )
            .expect("next prompt");
        assert_eq!(again["stopReason"], "end_turn");
    }

    #[test]
    fn attaching_children_does_not_invent_a_tree_by_itself() {
        let _server =
            Server::new().with_children(Arc::new(crate::subagent::rpc::RunningChildren::new()));
    }

    fn quiet_provider() -> ScriptedProvider {
        ScriptedProvider {
            finish: crate::FinishReason::Stop,
            fail: None,
            users: Mutex::new(0),
            last_user: Mutex::new(String::new()),
        }
    }
}
