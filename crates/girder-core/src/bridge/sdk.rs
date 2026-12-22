//! DeepSeek Harness SDK JSON-RPC methods.
//!
//! `initialize` records the working directory and model route. The next model request uses that
//! handshake's model, and carries `reasoningEffort` and `maxTokens` only when the handshake set
//! them. An ordinary prompt records its canonical `timeZone` on the user message; an omitted zone
//! samples the process zone, and a native command records none. A working-directory change writes
//! `workspace-root/change` and a user notice the next model request can read, and delivers both as
//! `session.event`. An unchanged or rejected path writes neither. A `/permission` switch that changes the approval policy appends that transition
//! for the next model request, and the request's file policy follows the new preset. An armed
//! `/goal` with a mounted provider runs continuation rounds until that goal's round limit blocks it.
//! That query stays open until the run ends: the completion carries the last model reply, and a
//! round-limit block finishes it as an error. Each `goal/change` is also delivered as `session.event`.
//! The same turn registers the `goal` tool. When the model completes, pauses, or blocks that goal,
//! the change is saved and the query ends with that outcome instead of another round. An automatic
//! round is recorded with source kind `goal`, including its goal id, revision, and round.
//! Entering or leaving plan mode records that switch for the next model request, and the request
//! carries the plan-mode instructions only while the mode is active.
//! `session/prompt`
//! and `session/query`
//! enqueue a text prompt and return its id immediately. When a provider is mounted, the prompt runs
//! on that provider; `session/wait` returns after the session's queued turns and registered
//! descendant subagent work finish. `shutdown` releases those sessions, so a later wait reports
//! the session as unknown while every other request reports that the server is shutting down. Without a
//! provider the prompt stays queued and `session/wait` returns immediately. A mounted session
//! catalog writes that turn into the same store the rest of this build reads, and `session/resume`
//! opens it again. A subagent session is refused. A permission override is refused until a
//! permission-presets catalogue is mounted; a mounted catalogue accepts only a preset it offers
//! and writes that preset, sandbox mode, and approval policy into the restored session. When the
//! stdio transport is attached, completed turn
//! events are emitted as `session.event` notifications. A running turn sends `session.status`
//! `running`, and the session sends `idle` when that work stops, including after a failed turn.
//! Approval requests use JSON-RPC
//! `approval/request` with a correlated response. `session/query` executes `/goal` against that
//! session's goal state and reports `/compact` as unconfigured until a compaction policy is
//! mounted. Any other slash line stays a prompt. `/permission` switches a mounted preset catalogue
//! and writes the same preset, sandbox, and approval events as `session/resume`. Each value that
//! actually changes is also delivered as `session.event`. `/plan` writes
//! `plan/mode` and delivers that change as `session.event` only when the mode actually changes.
//! When the line carries a task or images, it queues that task rather than the slash
//! text. `/compact` summarizes the session log when a compaction policy is mounted and reports the
//! policy as missing otherwise. A mounted provider writes that summary from its reply to a request
//! whose purpose is `compaction`. Without a provider the attempt fails closed and the history stays.
//! Each native command appends `command/run` before that work and
//! `command/done` with the result the caller receives. `session.query.completed` uses that same
//! result when the command does not queue a model turn. A queued `/plan` task sends it after the
//! mounted provider finishes that turn, and does not send it when no provider is mounted. A turn
//! registers the file tools against the session directory, so a read-only preset refuses the next
//! write. After `/compact`, the next model request keeps the summary and omits shadowed rows. When
//! `initialize` advertises `capabilities.userQuestions`, `exit_plan_mode` asks the client with
//! `user-question/ask`; approval leaves plan mode and dismissal keeps it. That capability also
//! registers `ask_user_question`, which forwards the model's questions on the same request and
//! returns the client's answer. A turn that stops while a question is still open notifies
//! `user-question.cancelled`; a delivered answer does not. An encoded image is written to the attachment store before it is
//! queued, and the queue keeps only the content-addressed id. A child inserted with its parent
//! emits `subagent.started`; the same child reports `subagent.finished` only with the outcome, stop
//! reason, and provider the turn actually observed. A child with no parent emits neither.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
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
    /// Goal state owned by native `/goal` commands. The lane shares it so a later turn can continue.
    goal: Arc<Mutex<crate::goal::GoalState>>,
    /// Permission knobs used by the next real model turn.
    permissions: Arc<Mutex<crate::credentials::permissions::State>>,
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
    /// Directory the file tools may use. Updated when the session working directory changes.
    workspace: Mutex<PathBuf>,
    /// The `/goal` query that armed this goal, completed once the goal leaves its run.
    goal_query: Mutex<Option<GoalQuery>>,
}

struct GoalQuery {
    command_id: String,
    goal_id: String,
    response: String,
    turn_reason: String,
}

struct QueuedTurn {
    blocks: Vec<crate::ContentBlock>,
    /// Set when this turn is the follow-up of a native command. The completion notice uses it.
    command_id: Option<String>,
    /// Canonical zone for this prompt. Native commands leave it empty.
    client_time_zone: Option<String>,
    /// A goal-round prompt. The lane admits at most one of these at a time.
    goal_round: bool,
    /// The goal revision that admitted this round. Present only for a goal round.
    goal_mark: Option<GoalAdmission>,
}

struct GoalAdmission {
    goal_id: String,
    revision: u64,
    round: u32,
}

struct Gate {
    queue: VecDeque<QueuedTurn>,
    phase: Phase,
}

struct TurnSettlement {
    finish_reason: String,
    final_response: String,
}

enum Phase {
    Idle,
    Running,
    Failed(String),
}

/// The model route from the latest `initialize`.
///
/// Absent fields stay absent. A later request does not invent an effort or an output cap the
/// handshake did not set.
#[derive(Clone, Default)]
struct CallLimits {
    model: Option<String>,
    reasoning_effort: Option<String>,
    max_tokens: Option<u32>,
    /// Active context window from `initialize.contextWindow`. Token-pressure compaction needs it.
    context_window: Option<u64>,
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
    /// Set when `initialize` advertises `capabilities.userQuestions`.
    user_questions: Arc<AtomicBool>,
    /// JSON-RPC id of an outstanding `user-question/ask`, mapped to the tool call waiting on it.
    question_calls: Arc<Mutex<BTreeMap<String, OutstandingQuestion>>>,
    notifications: Arc<Mutex<Option<mpsc::Sender<String>>>>,
    permission_waiters: Arc<
        Mutex<
            BTreeMap<String, tokio::sync::oneshot::Sender<crate::interaction::approval::Decision>>,
        >,
    >,
    permission_ids: Arc<AtomicU64>,
    commands: AtomicU64,
    attachments: Option<Arc<crate::attachment::FileStore>>,
    compaction: Option<crate::CompactionPolicy>,
    /// Provider name from `initialize`. Finished-child notifications use this route and no other.
    route: Mutex<Option<String>>,
    /// Model, reasoning effort, and output cap from the latest `initialize`.
    limits: Arc<Mutex<CallLimits>>,
    bus: Arc<crate::EventBus>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    parents: Arc<crate::LiveParents>,
    subagents: Arc<crate::SubagentRegistry>,
    plan_sessions: Arc<crate::core::plan_mode::PlanSessions>,
    /// Upstream `maxTokensAsSuccess`. Default true matches an unset `DSH_MAX_TOKENS_AS_SUCCESS`.
    max_tokens_as_success: Arc<AtomicBool>,
    /// Persona and identity flags. sdk-minimal replaces the default coding-agent sentence.
    prompt_policy: crate::core::agent_loop::PromptPolicy,
}

impl Server {
    /// A runtime that still needs `initialize`.
    #[must_use]
    pub fn new() -> Self {
        let bus = Arc::new(crate::EventBus::new());
        crate::document::office_kit::bind_output_lifetime(&bus);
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
            user_questions: Arc::new(AtomicBool::new(false)),
            question_calls: Arc::new(Mutex::new(BTreeMap::new())),
            notifications: Arc::new(Mutex::new(None)),
            permission_waiters: Arc::new(Mutex::new(BTreeMap::new())),
            permission_ids: Arc::new(AtomicU64::new(1)),
            commands: AtomicU64::new(1),
            attachments: None,
            compaction: None,
            route: Mutex::new(None),
            limits: Arc::new(Mutex::new(CallLimits::default())),
            bus,
            children,
            parents: Arc::new(crate::LiveParents::new()),
            subagents: Arc::new(crate::SubagentRegistry::new()),
            plan_sessions: Arc::new(crate::core::plan_mode::PlanSessions::new()),
            max_tokens_as_success: Arc::new(AtomicBool::new(true)),
            prompt_policy: crate::core::agent_loop::PromptPolicy::default(),
        };
        server.watch_subagents();
        server.watch_user_questions();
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

    /// Whether a `max-tokens` finish counts as success. sdk-minimal sets this to false.
    #[must_use]
    pub fn max_tokens_as_success(self, flag: bool) -> Self {
        self.max_tokens_as_success.store(flag, Ordering::Relaxed);
        self
    }

    /// Replaces the default coding-agent persona.
    #[must_use]
    pub fn prompt_policy(mut self, policy: crate::core::agent_loop::PromptPolicy) -> Self {
        self.prompt_policy = policy;
        self
    }

    /// Compacts a session when `/compact` is queried.
    ///
    /// Without this, `/compact` reports that compaction is not configured. The policy decides what
    /// can be summarized; this runtime does not invent a summary for a history the policy keeps.
    #[must_use]
    pub fn compaction(mut self, policy: crate::CompactionPolicy) -> Self {
        self.compaction = Some(policy);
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
        if self.shut_down.load(Ordering::Relaxed)
            && method != "shutdown"
            && method != "session/wait"
        {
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
        let max_tokens = match params.get("maxTokens") {
            None => None,
            Some(value) => {
                let Some(parsed) = value.as_u64().filter(|parsed| *parsed > 0) else {
                    return Err(Fault::internal(
                        "initialize maxTokens must be a positive safe integer",
                    ));
                };
                let Ok(parsed) = u32::try_from(parsed) else {
                    return Err(Fault::internal("initialize maxTokens must fit in 32 bits"));
                };
                Some(parsed)
            }
        };
        let reasoning_effort = match params.get("reasoningEffort") {
            None => None,
            Some(value) => {
                let Some(text) = value.as_str().filter(|text| !text.is_empty()) else {
                    return Err(Fault::internal(
                        "initialize reasoningEffort must be a non-empty string",
                    ));
                };
                Some(text.to_owned())
            }
        };
        let user_questions = match params.get("capabilities") {
            None => false,
            Some(value) if !value.is_object() => {
                return Err(Fault::internal("initialize capabilities must be an object"));
            }
            Some(value) => match value.get("userQuestions") {
                None => false,
                Some(flag) => flag.as_bool().ok_or_else(|| {
                    Fault::internal("initialize capabilities.userQuestions must be a boolean")
                })?,
            },
        };
        let cwd = required_string(params, "cwd")?;
        let cwd = resolve_directory(&cwd)?;
        let provider = required_string(params, "provider")?;
        let model = required_string(params, "model")?;
        self.user_questions.store(user_questions, Ordering::Relaxed);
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
        let context_window = match params.get("contextWindow") {
            None => None,
            Some(value) => {
                let Some(parsed) = value.as_u64().filter(|parsed| *parsed > 0) else {
                    return Err(Fault::internal(
                        "initialize contextWindow must be a positive safe integer",
                    ));
                };
                Some(parsed)
            }
        };
        *self
            .limits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = CallLimits {
            model: Some(model),
            reasoning_effort,
            max_tokens,
            context_window,
        };
        self.initialized.store(true, Ordering::Relaxed);
        Ok(json!({ "serverInfo": { "name": "deepseek-harness-sdk-runtime", "version": "0.0.1" } }))
    }

    fn watch_subagents(&self) {
        let sink = Arc::clone(&self.notifications);
        let max_tokens_as_success = Arc::clone(&self.max_tokens_as_success);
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
                let status = if stop_reason == "max-tokens" {
                    outcome_status("max-tokens", max_tokens_as_success.load(Ordering::Relaxed))
                        .to_owned()
                } else {
                    status
                };
                let mut payload = json!({
                    "provider": provider,
                    "agentId": args.child_session_id,
                    "parentSessionId": parent,
                    "childSessionId": args.child_session_id,
                    "status": status,
                    "stopReason": stop_reason,
                });
                if let Some(message) = args.last_assistant_message {
                    payload["lastAssistantMessage"] = json!(message);
                }
                notify(&sink, "subagent.finished", payload);
            },
        );
    }

    fn watch_user_questions(&self) {
        let sink = Arc::clone(&self.notifications);
        let enabled = Arc::clone(&self.user_questions);
        let calls = Arc::clone(&self.question_calls);
        let ids = Arc::new(AtomicU64::new(1));
        self.bus.on::<crate::UserQuestionRequest, _>(
            "sdk-user-questions",
            crate::Order::Append,
            move |(body,)| {
                if !enabled.load(Ordering::Relaxed) {
                    return;
                }
                let Some(call_id) = body.wait.get("callId").and_then(Value::as_str) else {
                    return;
                };
                let request_id = format!("sdk-question-{}", ids.fetch_add(1, Ordering::Relaxed));
                let call_id = call_id.to_owned();
                calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        request_id.clone(),
                        OutstandingQuestion {
                            call_id: call_id.clone(),
                            session_id: body.agent.clone(),
                        },
                    );
                let sender = sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let Some(sender) = sender else {
                    calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&request_id);
                    let _ = crate::complete_user_question(&call_id, Value::Null);
                    return;
                };
                let frame = json!({
                    "jsonrpc": "2.0",
                    "id": request_id.clone(),
                    "method": "user-question/ask",
                    "params": {
                        "requestId": request_id,
                        "sessionId": body.agent,
                        "questions": body.questions,
                    }
                });
                if sender.send(format!("{frame}\n")).is_err() {
                    calls
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&request_id);
                    let _ = crate::complete_user_question(&call_id, Value::Null);
                }
            },
        );
    }

    pub(crate) fn attach_notification_sink(&self, sink: mpsc::Sender<String>) {
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(sink);
    }

    /// Stops SDK work and drops the stdio notification sink so the writer can finish after stdin EOF.
    pub(crate) fn shutdown(&self) {
        self.shut_down.store(true, Ordering::Relaxed);
        self.finish();
        *self
            .notifications
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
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
        if let Some(pending) = self
            .question_calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
        {
            let _ =
                crate::complete_user_question(&pending.call_id, question_answer(result, _error));
            return;
        }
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
        let client_time_zone = prompt_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        let session_id = required_string(params, "sessionId")?;
        let blocks = admit_sdk_blocks(params.get("contentBlocks"), self.attachments.as_deref())?;
        let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
        self.enqueue(
            &session_id,
            message_id.clone(),
            blocks,
            None,
            client_time_zone,
        )?;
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
        prompt_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        if let Some(command) = native_query(params.get("contentBlocks"), self.presets.is_some())? {
            return self.run_native(params, command);
        }
        let receipt = self.prompt(params)?;
        Ok(json!({ "kind": "prompt", "messageId": receipt["messageId"] }))
    }

    fn run_native(&self, params: &Value, command: NativeCommand) -> Result<Value, Fault> {
        self.ensure_ready()?;
        let session_id = required_string(params, "sessionId")?;
        let blocks = params
            .get("contentBlocks")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Fault::internal("session/query requires a non-empty contentBlocks array")
            })?;
        let command_id = format!("cmd-{}", self.commands.fetch_add(1, Ordering::Relaxed));
        let has_image = blocks
            .iter()
            .any(|block| block.get("type").and_then(Value::as_str) == Some("image"));
        let (name, args) = command_name_and_args(&command, blocks);
        self.append_command(
            &session_id,
            crate::SessionEvent::CommandRun {
                command_id: command_id.clone(),
                name: name.to_owned(),
                args,
                source: crate::session::CommandSource::user(),
            },
        )?;
        let steered = matches!(
            &command,
            NativeCommand::Plan(plan) if plan.active && (!plan.rest.is_empty() || has_image)
        );
        let mut watching_goal = false;
        let (kind, text) = if has_image && !command.accepts_images() {
            ("error", command.attachment_refusal().to_owned())
        } else {
            match command {
                NativeCommand::Compact => self.compact_session(&session_id)?,
                NativeCommand::Goal(line) => {
                    let operation = goal_operation(&line);
                    let (text, before, before_goal, after) =
                        self.with_goal(&session_id, |state| {
                            let before = state.may_continue();
                            let before_goal = state.current().cloned();
                            let text =
                                crate::core::commands::apply_goal(state, line, crate::now_millis());
                            let after = state.current().cloned();
                            (text, before, before_goal, after)
                        })?;
                    if let Some(operation) = operation
                        && before_goal != after
                    {
                        self.append_goal_change(&session_id, operation, after.clone())?;
                    }
                    if self.runner.is_some() && !before && self.goal_can_continue(&session_id) {
                        if let Some(goal) = after.as_ref() {
                            self.kick_goal(&session_id, &command_id, goal.id.as_str());
                            watching_goal = true;
                        }
                    }
                    ("success", text)
                }
                NativeCommand::Permission(name) => self.switch_permission(&session_id, &name)?,
                NativeCommand::Plan(plan) => {
                    if let Some(bus) = crate::session::event_bus() {
                        bus.emit::<crate::core::plan_mode::SlashCommandClaimed>(
                            serde_json::json!({
                                "command": "plan",
                                "sessionId": session_id,
                                "active": plan.active,
                            }),
                        );
                    }
                    self.switch_plan(
                        &session_id,
                        plan,
                        blocks,
                        steered.then_some(command_id.as_str()),
                    )?
                }
            }
        };
        self.append_command(
            &session_id,
            crate::SessionEvent::CommandDone {
                command_id: command_id.clone(),
                kind: kind.to_owned(),
                text: Some(text.clone()),
            },
        )?;
        if (!steered || kind == "error") && !watching_goal {
            notify_query_completed(
                &self.notifications,
                &session_id,
                &command_id,
                if kind == "error" {
                    "error"
                } else {
                    "completed"
                },
                &text,
            );
        }
        Ok(command_receipt(&command_id, kind, &text))
    }

    fn append_command(&self, session_id: &str, event: crate::SessionEvent) -> Result<(), Fault> {
        let log = self.session_log(session_id)?;
        append_log(Arc::clone(&log), event.clone())?;
        if let Ok(event) = serde_json::to_value(&event) {
            notify(
                &self.notifications,
                "session.event",
                json!({ "sessionId": session_id, "event": event }),
            );
        }
        Ok(())
    }

    fn compact_session(&self, session_id: &str) -> Result<(&'static str, String), Fault> {
        if self.compaction.is_none() {
            return Ok((
                "error",
                crate::compaction::basic::NOT_CONFIGURED_TEXT.to_owned(),
            ));
        }
        let log = self.session_log(session_id)?;
        let busy = self.lane_busy(&log);
        let (provider, provider_name, model) = if let Some(runner) = &self.runner {
            let limits = self
                .limits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let model = limits.model.clone().unwrap_or_else(|| runner.model.clone());
            let provider_name = self
                .route
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
                .unwrap_or_else(|| "sdk".to_owned());
            (Some(Arc::clone(&runner.provider)), provider_name, model)
        } else {
            (None, String::new(), String::new())
        };
        let bus = Arc::clone(&self.bus);
        crate::compaction::basic::ensure_summary_image_offload(&bus);
        let log = Arc::clone(&log);
        let outcome = drive(async move {
            let recovery = crate::compaction::basic::SummaryLink {
                session: Arc::clone(&log),
                bus,
                scope: None,
            };
            crate::compaction::basic::run_manual_with(
                log.as_ref(),
                provider,
                &provider_name,
                &model,
                Vec::new(),
                CancellationToken::new(),
                busy,
                Some(recovery),
            )
            .await
        })
        .map_err(|error| Fault::internal(format!("compaction failed: {error}")))?;
        match outcome {
            crate::compaction::basic::ManualOutcome::Success { text } => Ok(("success", text)),
            crate::compaction::basic::ManualOutcome::Failure { text, .. } => Ok(("error", text)),
        }
    }

    /// A prompt lane is busy when it is running or still has queued turns.
    ///
    /// `/compact` is a maintenance transaction. It does not start while that lane is in a turn.
    fn lane_busy(&self, log: &Arc<dyn crate::Session>) -> bool {
        self.lanes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|lane| {
                if !Arc::ptr_eq(&lane.log, log) {
                    return false;
                }
                let gate = lane
                    .gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                matches!(gate.phase, Phase::Running) || !gate.queue.is_empty()
            })
    }

    fn switch_permission(
        &self,
        session_id: &str,
        name: &str,
    ) -> Result<(&'static str, String), Fault> {
        let Some(catalogue) = &self.presets else {
            return Err(Fault::internal(
                "session/query /permission requires the permission-presets service",
            ));
        };
        let available = catalogue
            .available()
            .into_iter()
            .map(|preset| preset.name)
            .collect::<Vec<_>>();
        let listed = available.join(", ");
        if name.is_empty() {
            let current = self.recorded_preset(session_id)?.unwrap_or_else(|| {
                crate::credentials::permission_presets_rpc::DEFAULT_PRESET.to_owned()
            });
            return Ok((
                "success",
                format!("current preset {current} (available: {listed})"),
            ));
        }
        if !available.iter().any(|preset| preset == name) {
            return Ok((
                "error",
                format!("unknown preset \"{name}\" (available: {listed})"),
            ));
        }
        let previous = self.effective_approval(session_id)?;
        let choice = self.accepted_preset(name)?;
        let next = choice.approval.clone();
        let _ = self.session_log(session_id)?;
        self.record_preset(session_id, choice)?;
        if previous != next {
            self.note_approval_change(session_id, &previous, &next)?;
        }
        Ok(("success", format!("preset {name}")))
    }

    fn effective_approval(&self, session_id: &str) -> Result<String, Fault> {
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
            return Ok(default_approval_policy().to_owned());
        };
        let mut current = None;
        for event in replay_log(&log)? {
            if let crate::SessionEvent::ApprovalPolicy { policy } = event {
                current = Some(policy);
            }
        }
        Ok(current.unwrap_or_else(|| default_approval_policy().to_owned()))
    }

    fn note_approval_change(
        &self,
        session_id: &str,
        previous: &str,
        next: &str,
    ) -> Result<(), Fault> {
        let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
        let message_id = crate::MessageId::new(message_id)
            .map_err(|error| Fault::internal(format!("session write failed: {error}")))?;
        let text = format!(
            "The user changed the approval policy from \"{}\" to \"{}\".",
            approval_notice_label(previous),
            approval_notice_label(next),
        );
        self.append_command(
            session_id,
            crate::SessionEvent::UserMessage {
                message: crate::session::message::Message::new(
                    message_id,
                    crate::session::message::Role::User,
                    crate::session::message::MessageSource::User {
                        form: Some(crate::session::message::ContextForm::Notice),
                        rpc_id: None,
                        client_time_zone: None,
                    },
                    vec![crate::ContentBlock::Text { text }],
                ),
            },
        )
    }

    fn recorded_preset(&self, session_id: &str) -> Result<Option<String>, Fault> {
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
            return Ok(None);
        };
        let mut current = None;
        for event in replay_log(&log)? {
            if let crate::SessionEvent::PermissionPreset { preset } = event {
                current = Some(preset);
            }
        }
        Ok(current)
    }

    fn switch_plan(
        &self,
        session_id: &str,
        command: crate::core::plan_mode::PlanCommand,
        blocks: &[Value],
        command_id: Option<&str>,
    ) -> Result<(&'static str, String), Fault> {
        let mut steered = Vec::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let wrapped = Value::Array(vec![block.clone()]);
            let admitted = admit_sdk_blocks(Some(&wrapped), self.attachments.as_deref())?;
            steered.extend(admitted);
        }
        let log = self.session_log(session_id)?;
        let active = crate::core::plan_mode::active_from(&replay_log(&log)?);
        if !command.active {
            if !active {
                return Ok(("success", "Plan mode is already inactive.".to_owned()));
            }
            self.append_command(session_id, crate::SessionEvent::PlanMode { active: false })?;
            self.append_plan_notice(session_id, false)?;
            return Ok(("success", "Plan mode off.".to_owned()));
        }
        if !active {
            self.append_command(session_id, crate::SessionEvent::PlanMode { active: true })?;
            self.append_plan_notice(session_id, true)?;
        }
        if !command.rest.is_empty() {
            steered.push(crate::ContentBlock::Text { text: command.rest });
        }
        if !steered.is_empty() {
            let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
            self.enqueue(
                session_id,
                message_id,
                steered,
                command_id.map(str::to_owned),
                None,
            )?;
        }
        Ok((
            "success",
            "Plan mode on. Use /plan off to leave.".to_owned(),
        ))
    }

    fn append_plan_notice(&self, session_id: &str, active: bool) -> Result<(), Fault> {
        let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
        let message_id = crate::MessageId::new(message_id)
            .map_err(|error| Fault::internal(format!("session write failed: {error}")))?;
        self.append_command(
            session_id,
            crate::SessionEvent::UserMessage {
                message: crate::session::message::Message::new(
                    message_id,
                    crate::session::message::Role::User,
                    crate::session::message::MessageSource::User {
                        form: Some(crate::session::message::ContextForm::Notice),
                        rpc_id: None,
                        client_time_zone: None,
                    },
                    vec![crate::ContentBlock::Text {
                        text: crate::core::plan_mode::switch_notice(active).to_owned(),
                    }],
                ),
            },
        )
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
            let session = blank_session(cwd, None, log.clone(), None);
            if let Some(log) = log {
                restore_goal_from_log(&session.goal, &log)?;
            }
            sessions.insert(session_id.to_owned(), session);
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

    fn append_goal_change(
        &self,
        session_id: &str,
        operation: &str,
        goal: Option<crate::goal::Goal>,
    ) -> Result<(), Fault> {
        self.append_command(session_id, goal_change_event(operation, goal))
    }

    fn goal_can_continue(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .is_some_and(|session| {
                session
                    .goal
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .may_continue()
            })
    }

    fn kick_goal(&self, session_id: &str, command_id: &str, goal_id: &str) {
        let Ok(log) = self.session_log(session_id) else {
            return;
        };
        let (goal, existing) = {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(session) = sessions.get(session_id) else {
                return;
            };
            (Arc::clone(&session.goal), session.lane.clone())
        };
        let lane = if let Some(existing) = existing {
            existing
        } else {
            let opened = self.open_lane(session_id, log);
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = sessions.get_mut(session_id) {
                if let Some(existing) = session.lane.clone() {
                    existing
                } else {
                    session.lane = Some(Arc::clone(&opened));
                    opened
                }
            } else {
                opened
            }
        };
        *lane
            .goal_query
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(GoalQuery {
            command_id: command_id.to_owned(),
            goal_id: goal_id.to_owned(),
            response: String::new(),
            turn_reason: "completed".to_owned(),
        });
        queue_goal_round(&goal, &lane, &self.notifications, session_id);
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
        let knobs = self
            .presets
            .as_ref()
            .and_then(|catalogue| catalogue.get(&choice.preset))
            .map(|entry| entry.preset.knobs);
        let preset_name = choice.preset.clone();
        if write_preset {
            self.append_command(
                session_id,
                crate::SessionEvent::PermissionPreset {
                    preset: choice.preset.clone(),
                },
            )?;
        }
        if write_sandbox {
            self.append_command(
                session_id,
                crate::SessionEvent::SandboxMode {
                    mode: choice.sandbox.clone(),
                    source: Some("sdk".to_owned()),
                },
            )?;
        }
        if write_approval {
            self.append_command(
                session_id,
                crate::SessionEvent::ApprovalPolicy {
                    policy: choice.approval.clone(),
                },
            )?;
        }
        if let Some(knobs) = knobs {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = sessions.get(session_id) {
                let mut permissions = session
                    .permissions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(catalogue) = &self.presets {
                    catalogue
                        .get(&preset_name)
                        .ok_or_else(|| Fault::internal("permission preset disappeared"))?;
                    permissions
                        .apply(catalogue, &preset_name)
                        .map_err(|error| Fault::internal(error.to_string()))?;
                } else {
                    permissions.set_knobs(knobs);
                }
            }
        }
        Ok(())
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
            .filter(|cwd| directory_exists(Path::new(cwd)))
            .map(PathBuf::from)
            .map(|cwd| canonical_directory(&cwd).unwrap_or(cwd))
            .unwrap_or_else(|| {
                self.cwd
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
            });
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.contains_key(session_id) {
            return Err(Fault::internal(format!(
                "SDK session is already open or opening: {session_id}"
            )));
        }
        let permissions = permissions_from_events(&log, self.presets.as_ref())?;
        let session = blank_session(cwd, None, Some(Arc::clone(&log)), Some(permissions));
        if let Some(log) = &session.log {
            restore_goal_from_log(&session.goal, log)?;
        }
        sessions.insert(session_id.to_owned(), session);
        drop(sessions);
        if self.runner.is_some() {
            let lane = self.open_lane(session_id, Arc::clone(&log));
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = sessions.get_mut(session_id) {
                session.lane = Some(lane);
            }
        }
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
                drop(gate);
                if self.children.wait_for_tree_work(session_id) {
                    gate = lane
                        .gate
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    continue;
                }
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
        if path.is_some_and(str::is_empty) {
            return Err(Fault::internal("working-directory: path must not be empty"));
        }
        self.session_log(&session_id)?;
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = sessions
            .get_mut(&session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        if let Some(path) = path {
            let previous = session.cwd.clone();
            let next = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                session.cwd.join(path)
            };
            let next = normalize_path(&next);
            if !directory_exists(&next) {
                return Err(Fault::internal(format!(
                    "working directory is not a directory: {}",
                    next.display()
                )));
            }
            let next = canonical_directory(&next).ok_or_else(|| {
                Fault::internal(format!(
                    "working directory is not a directory: {}",
                    next.display()
                ))
            })?;
            if previous != next {
                session.cwd = next.clone();
                if let Some(lane) = &session.lane {
                    *lane
                        .workspace
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = next.clone();
                }
                if let Some(catalog) = &self.catalog {
                    let _ = catalog.set_working_directory(&session_id, &next.display().to_string());
                }
                drop(sessions);
                let previous = previous.display().to_string();
                let directory = next.display().to_string();
                self.append_command(
                    &session_id,
                    crate::SessionEvent::WorkspaceRootChange {
                        cwd: directory.clone(),
                    },
                )?;
                let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
                let message_id = crate::MessageId::new(message_id)
                    .map_err(|error| Fault::internal(format!("session write failed: {error}")))?;
                let notice = crate::shell::working_dir::Notice {
                    previous,
                    directory: directory.clone(),
                    recovered: false,
                };
                self.append_command(
                    &session_id,
                    crate::SessionEvent::UserMessage {
                        message: notice.message(message_id),
                    },
                )?;
                return Ok(json!({ "cwd": directory }));
            }
        }
        Ok(json!({ "cwd": session.cwd.display().to_string() }))
    }

    fn enqueue(
        &self,
        session_id: &str,
        message_id: String,
        blocks: Vec<crate::ContentBlock>,
        command_id: Option<String>,
        client_time_zone: Option<String>,
    ) -> Result<(), Fault> {
        let log = self.session_log(session_id)?;
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        session.queued.push((message_id, blocks.clone()));
        let existing = session.lane.clone();
        drop(sessions);
        if self.runner.is_some() {
            let lane = if let Some(existing) = existing {
                existing
            } else {
                let opened = self.open_lane(session_id, log);
                let mut sessions = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(session) = sessions.get_mut(session_id) {
                    if let Some(existing) = session.lane.clone() {
                        existing
                    } else {
                        session.lane = Some(Arc::clone(&opened));
                        opened
                    }
                } else {
                    opened
                }
            };
            lane.gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .queue
                .push_back(QueuedTurn {
                    blocks,
                    command_id,
                    client_time_zone,
                    goal_round: false,
                    goal_mark: None,
                });
            lane.cv.notify_all();
        }
        Ok(())
    }

    fn session_log(&self, session_id: &str) -> Result<Arc<dyn crate::Session>, Fault> {
        {
            let sessions = self
                .sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(log) = sessions
                .get(session_id)
                .and_then(|session| session.log.clone())
            {
                return Ok(log);
            }
        }
        let cwd = self
            .cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let created = self
            .durable_log(session_id, &cwd)?
            .unwrap_or_else(|| Arc::new(crate::MemorySession::new()) as Arc<dyn crate::Session>);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(session) = sessions.get_mut(session_id) {
            if let Some(existing) = session.log.clone() {
                return Ok(existing);
            }
            session.log = Some(Arc::clone(&created));
            return Ok(created);
        }
        let session = blank_session(cwd, None, Some(Arc::clone(&created)), None);
        restore_goal_from_log(&session.goal, &created)?;
        sessions.insert(session_id.to_owned(), session);
        Ok(created)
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
        let workspace = crate::e2b::host::current_world_blocking()
            .map(|world| world.cwd_path())
            .unwrap_or_else(|| {
                self.sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(session_id)
                    .map(|session| session.cwd.clone())
                    .unwrap_or_default()
            });
        let lane = Arc::new(Lane {
            gate: Mutex::new(Gate {
                queue: VecDeque::new(),
                phase: Phase::Idle,
            }),
            cv: Condvar::new(),
            log,
            cancel: CancellationToken::new(),
            workspace: Mutex::new(workspace),
            goal_query: Mutex::new(None),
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
        let (permissions, goal) = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map(|session| (Arc::clone(&session.permissions), Arc::clone(&session.goal)))
            .unwrap_or_else(|| {
                (
                    Arc::new(Mutex::new(crate::credentials::permissions::State::default())),
                    Arc::new(Mutex::new(crate::goal::GoalState::new())),
                )
            });
        let bus = Arc::clone(&self.bus);
        let parents = Arc::clone(&self.parents);
        let children = Arc::clone(&self.children);
        let subagents = Arc::clone(&self.subagents);
        let plan_sessions = Arc::clone(&self.plan_sessions);
        let provider_name = self
            .route
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let user_questions = Arc::clone(&self.user_questions);
        let question_calls = Arc::clone(&self.question_calls);
        let call_limits = Arc::clone(&self.limits);
        let prompt_policy = self.prompt_policy.clone();
        let compaction = self.compaction.clone();
        let catalog = self.catalog.clone();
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
                    permissions,
                    bus,
                    parents,
                    children,
                    subagents,
                    plan_sessions,
                    provider_name,
                    user_questions,
                    question_calls,
                    call_limits,
                    goal,
                    prompt_policy,
                    compaction,
                    catalog,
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
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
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

fn render_goal_round(objective: &str, round: u32, max_rounds: u32) -> String {
    let objective = serde_json::to_string(objective).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "<goal_round>\nObjective: {objective}\nRound: {round}/{max_rounds}\n\nContinue working toward the objective in this same session. Treat the current workspace, tool results, and durable session state as authoritative; inspect them instead of assuming earlier narration is still current. Make concrete progress and verify the result. Before claiming completion, gather evidence that the whole objective is achieved, read the current goal, and mark it complete. If work remains, leave the goal active for the next round. Follow the configured goal-tool policy before reporting a blocker.\n</goal_round>"
    )
}

fn queue_goal_round(
    goal: &Arc<Mutex<crate::goal::GoalState>>,
    lane: &Lane,
    notifications: &Arc<Mutex<Option<mpsc::Sender<String>>>>,
    session_id: &str,
) {
    let mut published = None;
    let mut queued = false;
    {
        let mut gate = lane
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.queue.iter().any(|turn| turn.goal_round) {
            return;
        }
        let mut state = goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.may_continue() {
            return;
        }
        let Some(current) = state.current().cloned() else {
            return;
        };
        if current.rounds_exhausted() {
            let reference = current.reference();
            let mut next = state.clone();
            if let Some(reason) = crate::goal::BlockReason::new(
                "round-limit",
                format!(
                    "Goal reached its configured limit of {} rounds.",
                    current.max_rounds
                ),
            ) && let Ok(blocked) = next.block(&reference, reason)
            {
                let event = goal_change_event("block", Some(blocked));
                if append_log(Arc::clone(&lane.log), event.clone()).is_ok() {
                    *state = next;
                    published = Some(event);
                }
            }
        } else {
            let mut next = state.clone();
            if let Ok(updated) = next.start_round(crate::now_millis()) {
                let blocks = vec![crate::ContentBlock::Text {
                    text: render_goal_round(
                        &updated.objective,
                        updated.rounds_started,
                        updated.max_rounds,
                    ),
                }];
                let mark = GoalAdmission {
                    goal_id: updated.id.as_str().to_owned(),
                    revision: updated.revision,
                    round: updated.rounds_started,
                };
                let event = goal_change_event("round", Some(updated));
                if append_log(Arc::clone(&lane.log), event.clone()).is_ok() {
                    *state = next;
                    gate.queue.push_back(QueuedTurn {
                        blocks,
                        command_id: None,
                        client_time_zone: None,
                        goal_round: true,
                        goal_mark: Some(mark),
                    });
                    published = Some(event);
                    queued = true;
                }
            }
        }
    }
    if let Some(event) = published
        && let Ok(event) = serde_json::to_value(&event)
    {
        notify(
            notifications,
            "session.event",
            json!({ "sessionId": session_id, "event": event }),
        );
    }
    if queued {
        lane.cv.notify_all();
    }
}

fn settle_goal_query(
    lane: &Lane,
    goal: &Mutex<crate::goal::GoalState>,
    notifications: &Arc<Mutex<Option<mpsc::Sender<String>>>>,
    session_id: &str,
    turn: Option<(&str, &str)>,
    failure: Option<&str>,
    driver_stopped: bool,
) {
    let mut slot = lane
        .goal_query
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(pending) = slot.as_mut() else {
        return;
    };
    if let Some((reason, response)) = turn {
        pending.turn_reason = reason.to_owned();
        pending.response = response.to_owned();
    }
    let (reason, response) = if let Some(failure) = failure {
        ("error".to_owned(), failure.to_owned())
    } else {
        let state = goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tracked = pending.goal_id.as_str();
        match state.current() {
            Some(current) if current.id.as_str() == tracked => match current.phase {
                crate::goal::Phase::Active if state.may_continue() && !driver_stopped => return,
                crate::goal::Phase::Active => (
                    "error".to_owned(),
                    if pending.response.is_empty() {
                        "Goal execution stopped before reaching a terminal state.".to_owned()
                    } else {
                        pending.response.clone()
                    },
                ),
                crate::goal::Phase::Complete => {
                    (pending.turn_reason.clone(), pending.response.clone())
                }
                crate::goal::Phase::Paused => ("aborted".to_owned(), pending.response.clone()),
                crate::goal::Phase::Blocked => ("error".to_owned(), pending.response.clone()),
            },
            _ => ("aborted".to_owned(), pending.response.clone()),
        }
    };
    let command_id = pending.command_id.clone();
    *slot = None;
    drop(slot);
    notify_query_completed(notifications, session_id, &command_id, &reason, &response);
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
    permissions: Arc<Mutex<crate::credentials::permissions::State>>,
    bus: Arc<crate::EventBus>,
    parents: Arc<crate::LiveParents>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    subagents: Arc<crate::SubagentRegistry>,
    plan_sessions: Arc<crate::core::plan_mode::PlanSessions>,
    provider_name: Option<String>,
    user_questions: Arc<AtomicBool>,
    question_calls: Arc<Mutex<BTreeMap<String, OutstandingQuestion>>>,
    call_limits: Arc<Mutex<CallLimits>>,
    goal: Arc<Mutex<crate::goal::GoalState>>,
    prompt_policy: crate::core::agent_loop::PromptPolicy,
    compaction: Option<crate::CompactionPolicy>,
    catalog: Option<Arc<dyn crate::SessionCatalog>>,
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
    let mut announced = false;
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
                if let Some(turn) = gate.queue.pop_front() {
                    gate.phase = Phase::Running;
                    break turn;
                }
                gate.phase = Phase::Idle;
                lane.cv.notify_all();
                gate = lane
                    .cv
                    .wait(gate)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let QueuedTurn {
            blocks,
            command_id,
            client_time_zone,
            goal_round,
            goal_mark,
        } = blocks;
        if !announced {
            notify_status(&notifications, &session_id, "running");
            announced = true;
        }
        let workspace = lane
            .workspace
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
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
            Arc::clone(&permissions),
            Arc::clone(&bus),
            Arc::clone(&parents),
            Arc::clone(&children),
            Arc::clone(&subagents),
            Arc::clone(&plan_sessions),
            provider_name.clone(),
            workspace,
            user_questions.load(Ordering::Relaxed),
            call_limits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            client_time_zone,
            Arc::clone(&goal),
            goal_round,
            goal_mark,
            prompt_policy.clone(),
            compaction.clone(),
            catalog.clone(),
        ));
        if lane.cancel.is_cancelled() || stop.load(Ordering::SeqCst) {
            abandon_questions(&question_calls, &notifications, &session_id);
            settle_goal_query(
                &lane,
                &goal,
                &notifications,
                &session_id,
                Some(("aborted", "")),
                None,
                true,
            );
            let mut gate = lane
                .gate
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.phase = Phase::Idle;
            if announced {
                notify_status(&notifications, &session_id, "idle");
            }
            lane.cv.notify_all();
            return;
        }
        match result {
            Ok(settlement) => {
                if let Some(command_id) = command_id {
                    notify_query_completed(
                        &notifications,
                        &session_id,
                        &command_id,
                        &settlement.finish_reason,
                        &settlement.final_response,
                    );
                }
                queue_goal_round(&goal, &lane, &notifications, &session_id);
                let drained = lane
                    .gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .queue
                    .is_empty();
                if drained {
                    notify_status(&notifications, &session_id, "idle");
                    announced = false;
                }
                settle_goal_query(
                    &lane,
                    &goal,
                    &notifications,
                    &session_id,
                    Some((&settlement.finish_reason, &settlement.final_response)),
                    None,
                    drained,
                );
            }
            Err(error) => {
                if let Some(command_id) = command_id {
                    notify_query_completed(
                        &notifications,
                        &session_id,
                        &command_id,
                        "error",
                        &error,
                    );
                }
                settle_goal_query(
                    &lane,
                    &goal,
                    &notifications,
                    &session_id,
                    None,
                    Some(&error),
                    true,
                );
                notify_status(&notifications, &session_id, "idle");
                announced = false;
                let mut gate = lane
                    .gate
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                gate.phase = Phase::Failed(error);
                lane.cv.notify_all();
            }
        }
        abandon_questions(&question_calls, &notifications, &session_id);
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
    permissions: Arc<Mutex<crate::credentials::permissions::State>>,
    bus: Arc<crate::EventBus>,
    parents: Arc<crate::LiveParents>,
    children: Arc<crate::subagent::rpc::RunningChildren>,
    subagents: Arc<crate::SubagentRegistry>,
    plan_sessions: Arc<crate::core::plan_mode::PlanSessions>,
    provider_name: Option<String>,
    workspace: PathBuf,
    user_questions: bool,
    limits: CallLimits,
    client_time_zone: Option<String>,
    goal: Arc<Mutex<crate::goal::GoalState>>,
    goal_round: bool,
    goal_mark: Option<GoalAdmission>,
    prompt_policy: crate::core::agent_loop::PromptPolicy,
    compaction: Option<crate::CompactionPolicy>,
    catalog: Option<Arc<dyn crate::SessionCatalog>>,
) -> Result<TurnSettlement, String> {
    use futures::StreamExt as _;

    let model = limits.model.clone().unwrap_or(model);
    let before = session
        .replay()
        .await
        .map_err(|error| format!("turn failed: {error}"))?
        .len();
    let agent_id = crate::AgentId::new(session_id.clone())
        .map_err(|_| "turn failed: the session id cannot name an agent".to_owned())?;
    let tools = crate::ToolRegistry::new();
    crate::register_live_subagent_tools(&tools, subagents, Arc::clone(&parents), children, 2);
    tools.register(crate::read_tool(workspace.clone()));
    tools.register(crate::write_tool(workspace.clone()));
    tools.register(crate::edit_tool(workspace.clone()));
    tools.register(crate::patch_tool(workspace.clone()));
    tools.register(crate::present_tool(
        workspace.clone(),
        Arc::new(std::sync::Mutex::new(crate::DeliverableSet::new())),
    ));
    crate::deliverables::ensure_host(bus.as_ref()).await;
    register_durable_goal_tools(&tools, Arc::clone(&goal), Arc::clone(&session), goal_round);
    crate::document::tools::register_office_tools_with_images(&tools, attachments.clone());
    let skills = crate::skill::Registry::new();
    crate::document::skill::register_bundled(&skills);
    tools.register(crate::skill_tool(Arc::new(skills)));
    if let Some(store) = attachments.clone() {
        crate::fs::model_tools::register_model_tools(&tools, workspace.clone(), store);
    }
    tools.register(crate::core::plan_mode::exit_plan_mode_tool_with_bus(
        Arc::clone(&plan_sessions),
        Arc::new(ClosedApprover),
        user_questions.then(|| Arc::clone(&bus)),
    ));
    if user_questions {
        let queue = Arc::new(crate::QuestionQueue::new(Arc::new(
            crate::MemoryQuestionStore::new(),
        )));
        tools.register(crate::ask_user_question_tool_with_bus(
            queue,
            Some(Arc::clone(&bus)),
        ));
    }
    crate::e2b_overlay_tools(&tools, workspace.clone());
    let tools = Arc::new(tools);
    let mut loop_context = crate::LoopContext::new(
        provider,
        tools,
        Arc::clone(&session) as Arc<dyn crate::Session>,
        bus,
        model.clone(),
        agent_id.clone(),
    );
    loop_context.provider_name = provider_name.clone();
    let route_name = provider_name.clone().unwrap_or_else(|| "sdk".to_owned());
    if loop_context.provider_name.is_none() {
        loop_context.provider_name = Some(route_name.clone());
    }
    let routes = sdk_routes_for(&route_name, &model);
    loop_context.accepts_images =
        sdk_route_accepts_images(&routes, &route_name, &model).unwrap_or(false);
    loop_context.routes = Some(routes);
    loop_context.live_parents = Some(Arc::clone(&parents));
    loop_context.permissions = Some(Arc::new(
        permissions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
    ));
    loop_context.plan_sessions = Some(Arc::clone(&plan_sessions));
    if let Some(approver) = approver {
        loop_context = loop_context
            .with_approver(approver)
            .with_approval_rules(crate::interaction::approval_rules::Rules::new());
    }
    loop_context.attachments = attachments;
    loop_context.prompt_policy = prompt_policy;
    loop_context.compaction = compaction;
    loop_context.max_output_tokens = limits.max_tokens;
    loop_context.context_window = limits.context_window;
    loop_context.reasoning_effort = limits.reasoning_effort.clone();
    loop_context.client_time_zone = client_time_zone;
    if let Ok(state) =
        crate::shell::working_dir::WorkingDirectory::new(workspace.display().to_string())
    {
        loop_context.working_directory = Some(Arc::new(tokio::sync::Mutex::new(state)));
    }
    loop_context.session_catalog = catalog;
    loop_context.enable_host_context();
    if let Some(mark) = goal_mark {
        loop_context.opening_source = Some(crate::session::message::MessageSource::Goal {
            goal_id: mark.goal_id,
            revision: mark.revision,
            round: mark.round,
        });
    }
    let context = Arc::new(loop_context);
    let _parent = parents.publish(agent_id.as_str(), Arc::clone(&context));
    let mut selection = crate::core::agent::ModelSelection::new("sdk", model);
    if let Some(effort) = limits.reasoning_effort.clone() {
        selection = selection.with_reasoning(effort);
    }
    session
        .append(crate::SessionEvent::model_selection(selection))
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
        return Ok(TurnSettlement {
            finish_reason: "aborted".to_owned(),
            final_response: String::new(),
        });
    }
    if let Some(message) = failure {
        emit_new_session_events(&session, &session_id, before, &notifications).await;
        return Err(format!("turn failed: {message}"));
    }
    emit_new_session_events(&session, &session_id, before, &notifications).await;
    let events = session
        .replay()
        .await
        .map_err(|error| format!("turn failed: {error}"))?;
    let start = before.min(events.len());
    Ok(settlement_from(&events[start..]))
}

fn notify_status(sink: &Arc<Mutex<Option<mpsc::Sender<String>>>>, session_id: &str, status: &str) {
    notify(
        sink,
        "session.status",
        json!({ "sessionId": session_id, "status": status }),
    );
}

struct OutstandingQuestion {
    call_id: String,
    session_id: String,
}

fn abandon_questions(
    calls: &Mutex<BTreeMap<String, OutstandingQuestion>>,
    sink: &Arc<Mutex<Option<mpsc::Sender<String>>>>,
    session_id: &str,
) {
    let dropped: Vec<(String, OutstandingQuestion)> = {
        let mut guard = calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids: Vec<String> = guard
            .iter()
            .filter(|(_, question)| question.session_id == session_id)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| guard.remove(&id).map(|question| (id, question)))
            .collect()
    };
    for (request_id, question) in dropped {
        notify(
            sink,
            "user-question.cancelled",
            json!({
                "requestId": request_id,
                "sessionId": session_id,
            }),
        );
        let _ = crate::complete_user_question(&question.call_id, Value::Null);
    }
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

/// Plan review has no in-process answerer. The SDK host answers `user-question/ask` instead.
struct ClosedApprover;

impl crate::interaction::approval::Approver for ClosedApprover {
    fn ask(
        &self,
        _request: crate::interaction::approval::Request,
    ) -> crate::core::scope::BoxFut<
        Result<crate::interaction::approval::Decision, crate::interaction::approval::ApprovalError>,
    > {
        Box::pin(async { Err(crate::interaction::approval::ApprovalError::NoApprover) })
    }
}

fn question_answer(result: Option<&Value>, error: Option<&Value>) -> Value {
    if error.is_some() {
        return json!({ "cancelled": true });
    }
    let Some(result) = result else {
        return Value::Null;
    };
    if result.get("cancelled").and_then(Value::as_bool) == Some(true) {
        return json!({ "cancelled": true });
    }
    if result.get("answers").and_then(Value::as_array).is_some() {
        return result.clone();
    }
    Value::Null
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

fn prompt_time_zone(requested: Option<&str>) -> Result<Option<String>, Fault> {
    match requested {
        Some(raw) => canonical_client_time_zone(raw).map(Some).ok_or_else(|| {
            Fault::internal(format!(
                "timeZone must be UTC or a valid IANA Area/Location name: {raw:?}"
            ))
        }),
        None => Ok(sampled_process_time_zone()),
    }
}

fn sampled_process_time_zone() -> Option<String> {
    if let Ok(raw) = std::env::var("TZ") {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let raw = raw.strip_prefix(':').unwrap_or(raw);
        return canonical_client_time_zone(raw);
    }
    let localtime = Path::new("/etc/localtime");
    let Ok(canon) = std::fs::canonicalize(localtime) else {
        return None;
    };
    let Ok(root) = std::fs::canonicalize("/usr/share/zoneinfo") else {
        return None;
    };
    let Ok(relative) = canon.strip_prefix(&root) else {
        return None;
    };
    relative.to_str().and_then(canonical_client_time_zone)
}

fn resolve_directory(raw: &str) -> Result<PathBuf, Fault> {
    let path = PathBuf::from(raw);
    let absolute = if path.is_absolute() {
        path
    } else if crate::e2b::host::e2b_active() {
        crate::e2b::host::execution_cwd(Path::new(".")).join(path)
    } else {
        std::env::current_dir()
            .map_err(|_| Fault::internal("protocol"))?
            .join(path)
    };
    let absolute = normalize_path(&absolute);
    if crate::e2b::host::e2b_active() {
        return Ok(crate::e2b::tool_io::session_cwd_spelling(&absolute));
    }
    Ok(canonical_directory(&absolute).unwrap_or(absolute))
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

fn canonical_directory(path: &Path) -> Option<PathBuf> {
    if crate::e2b::host::e2b_active() {
        return Some(crate::e2b::tool_io::session_cwd_spelling(path));
    }
    path.is_dir()
        .then(|| std::fs::canonicalize(path).ok())
        .flatten()
}

fn directory_exists(path: &Path) -> bool {
    if crate::e2b::host::e2b_active() {
        let path = path.to_path_buf();
        return crate::e2b::host::block_on(async move { crate::e2b::tool_io::is_dir(&path).await });
    }
    path.is_dir()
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
    permissions: Option<Arc<Mutex<crate::credentials::permissions::State>>>,
) -> Session {
    Session {
        cwd,
        queued: Vec::new(),
        lane,
        log,
        goal: Arc::new(Mutex::new(crate::goal::GoalState::new())),
        permissions: permissions.unwrap_or_else(|| {
            Arc::new(Mutex::new(crate::credentials::permissions::State::default()))
        }),
    }
}

fn restore_goal_from_log(
    goal: &Arc<Mutex<crate::goal::GoalState>>,
    log: &Arc<dyn crate::Session>,
) -> Result<(), Fault> {
    let mut state = goal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for event in replay_log(log)? {
        if let crate::SessionEvent::GoalChange { goal, .. } = event {
            if let Some(goal) = goal {
                state.restore(goal);
            } else {
                state.clear();
            }
        }
    }
    Ok(())
}

fn permissions_from_events(
    log: &Arc<dyn crate::Session>,
    catalogue: Option<&Arc<crate::credentials::permissions::Catalogue>>,
) -> Result<Arc<Mutex<crate::credentials::permissions::State>>, Fault> {
    let state = Arc::new(Mutex::new(crate::credentials::permissions::State::default()));
    let Some(catalogue) = catalogue else {
        return Ok(state);
    };
    let events = replay_log(log)?;
    let Some(preset) = events.into_iter().rev().find_map(|event| match event {
        crate::SessionEvent::PermissionPreset { preset } => Some(preset),
        _ => None,
    }) else {
        return Ok(state);
    };
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .apply(catalogue, &preset)
        .map_err(|error| {
            Fault::internal(format!("session permission state is invalid: {error}"))
        })?;
    Ok(state)
}

fn notify_query_completed(
    sink: &Arc<Mutex<Option<mpsc::Sender<String>>>>,
    session_id: &str,
    command_id: &str,
    finish_reason: &str,
    final_response: &str,
) {
    notify(
        sink,
        "session.query.completed",
        json!({
            "sessionId": session_id,
            "commandId": command_id,
            "finishReason": finish_reason,
            "finalResponse": final_response,
        }),
    );
}

fn command_name_and_args(command: &NativeCommand, blocks: &[Value]) -> (&'static str, String) {
    let name = match command {
        NativeCommand::Compact => "compact",
        NativeCommand::Goal(_) => "goal",
        NativeCommand::Permission(_) => "permission",
        NativeCommand::Plan(_) => "plan",
    };
    let text = blocks
        .iter()
        .find_map(|block| {
            (block.get("type").and_then(Value::as_str) == Some("text"))
                .then(|| block.get("text").and_then(Value::as_str))
                .flatten()
        })
        .unwrap_or("");
    let args = text
        .trim()
        .strip_prefix('/')
        .and_then(|rest| rest.strip_prefix(name))
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        .unwrap_or("")
        .to_owned();
    (name, args)
}

/// Route table the SDK uses to read the calling model's image modality.
fn sdk_routes_for(provider: &str, model: &str) -> Arc<crate::RouteRegistry> {
    let mut models = Vec::new();
    for built in crate::llm::deepseek_options::built_in_models() {
        let mut info = crate::ModelInfo::text(
            built.id.clone(),
            built.context_window.unwrap_or(64_000),
            built.max_output_tokens.unwrap_or(8_192),
        );
        if built
            .input_modalities
            .iter()
            .any(|modality| matches!(modality, crate::llm::deepseek_files::Modality::Image))
        {
            info = info.with_images();
        }
        models.push(info);
    }
    let default_model = if models.iter().any(|entry| entry.id == model) {
        model.to_owned()
    } else {
        "deepseek-flash".to_owned()
    };
    let mut routes = crate::RouteRegistry::new();
    let _ = routes.register(crate::deepseek_route_with_models(
        provider.to_owned(),
        default_model,
        models,
    ));
    Arc::new(routes)
}

/// `Some(true)` when the calling SDK route declares image input. Unknown routes stay `None`.
fn sdk_route_accepts_images(
    routes: &crate::RouteRegistry,
    provider: &str,
    model: &str,
) -> Option<bool> {
    routes
        .resolve(provider, Some(model))
        .ok()
        .map(|(_route, info)| {
            info.input_modalities
                .iter()
                .any(|modality| matches!(modality, crate::Modality::Image))
        })
}

/// Upstream `successStatus`: `completed` is ok, `max-tokens` is ok only when the flag is set,
/// and every other finish is an error.
#[must_use]
pub fn outcome_status(finish_reason: &str, max_tokens_as_success: bool) -> &'static str {
    match finish_reason {
        "completed" => "ok",
        "max-tokens" if max_tokens_as_success => "ok",
        _ => "error",
    }
}

#[cfg(test)]
mod outcome_status_tests {
    use super::outcome_status;

    #[test]
    fn max_tokens_is_success_only_when_the_flag_says_so() {
        assert_eq!(outcome_status("completed", false), "ok");
        assert_eq!(outcome_status("max-tokens", true), "ok");
        assert_eq!(outcome_status("max-tokens", false), "error");
        assert_eq!(outcome_status("error", true), "error");
    }
}

#[cfg(test)]
mod sdk_image_route_tests {
    use super::{sdk_route_accepts_images, sdk_routes_for};

    #[test]
    fn sdk_image_capability_follows_the_calling_route() {
        let routes = sdk_routes_for("sdk", "deepseek-flash");
        assert_eq!(
            sdk_route_accepts_images(&routes, "sdk", "deepseek-flash"),
            Some(true)
        );
        assert_eq!(
            sdk_route_accepts_images(&routes, "sdk", "deepseek-v4-pro"),
            Some(false)
        );
        assert_eq!(
            sdk_route_accepts_images(&routes, "sdk", "unknown-model"),
            None
        );
    }
}

fn settlement_from(events: &[crate::SessionEvent]) -> TurnSettlement {
    let mut finish_reason = "completed".to_owned();
    let mut final_response = String::new();
    for event in events {
        match event {
            crate::SessionEvent::AssistantMessage { message } => {
                final_response = message.text();
            }
            crate::SessionEvent::TurnEnd { reason, .. } => {
                finish_reason = match reason {
                    crate::TurnEndReason::Completed => "completed".to_owned(),
                    crate::TurnEndReason::Aborted { .. } => "aborted".to_owned(),
                    crate::TurnEndReason::Failed { code, .. } if code == "MAX_TOKENS" => {
                        "max-tokens".to_owned()
                    }
                    crate::TurnEndReason::Failed { message, .. } => {
                        if final_response.is_empty() {
                            final_response = message.clone();
                        }
                        "error".to_owned()
                    }
                    crate::TurnEndReason::Blocked | crate::TurnEndReason::Budget => {
                        "error".to_owned()
                    }
                };
            }
            _ => {}
        }
    }
    TurnSettlement {
        finish_reason,
        final_response,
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

enum NativeCommand {
    Compact,
    Goal(crate::core::commands::GoalLine),
    Permission(String),
    Plan(crate::core::plan_mode::PlanCommand),
}

impl NativeCommand {
    fn accepts_images(&self) -> bool {
        matches!(
            self,
            Self::Plan(command) if command.active
        )
    }

    fn attachment_refusal(&self) -> &'static str {
        match self {
            Self::Compact => "/compact does not accept attachments",
            Self::Goal(_) => "/goal does not accept attachments",
            Self::Permission(_) => "/permission does not accept attachments",
            Self::Plan(_) => "Attachments cannot accompany /plan off.",
        }
    }
}

/// `/compact` with no arguments, `/goal`, `/plan`, and an explicit `/permission` are native.
///
/// `/permission` is claimed only when a preset catalogue is mounted. `/compact` with trailing text
/// and every other slash line stay prompts.
fn native_query(blocks: Option<&Value>, permissions: bool) -> Result<Option<NativeCommand>, Fault> {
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
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return Ok(None);
    }
    let claimed = if let Some(command) = crate::core::commands::parse(trimmed) {
        match command {
            crate::core::commands::Command::Compact(rest) if rest.is_empty() => {
                Some(NativeCommand::Compact)
            }
            crate::core::commands::Command::Goal(line) => Some(NativeCommand::Goal(line)),
            _ => None,
        }
    } else if permissions && let Some(name) = slash_rest(trimmed, "permission") {
        Some(NativeCommand::Permission(name))
    } else {
        crate::core::plan_mode::plan_command(trimmed).map(NativeCommand::Plan)
    };
    let Some(claimed) = claimed else {
        return Ok(None);
    };
    let text_blocks = blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .count();
    if text_blocks != 1 {
        return Err(Fault::internal(
            "Native SDK commands require one text block and optional encoded image blocks",
        ));
    }
    Ok(Some(claimed))
}

fn slash_rest(text: &str, name: &str) -> Option<String> {
    let rest = text.strip_prefix('/')?.strip_prefix(name)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) {
        Some(rest.trim().to_owned())
    } else {
        None
    }
}

fn replay_log(log: &Arc<dyn crate::Session>) -> Result<Vec<crate::SessionEvent>, Fault> {
    drive(log.replay())
        .and_then(|read| read.map_err(|error| error.to_string()))
        .map_err(|error| Fault::internal(format!("session read failed: {error}")))
}

fn default_approval_policy() -> &'static str {
    match crate::credentials::permissions::State::default()
        .knobs()
        .approval
    {
        crate::credentials::permissions::Approval::Always
        | crate::credentials::permissions::Approval::OutsideWorkspace => "ask",
        crate::credentials::permissions::Approval::Never => "never",
    }
}

fn goal_operation(line: &crate::core::commands::GoalLine) -> Option<&'static str> {
    match line {
        crate::core::commands::GoalLine::Show | crate::core::commands::GoalLine::InvalidEdit => {
            None
        }
        crate::core::commands::GoalLine::Create(_) => Some("create"),
        crate::core::commands::GoalLine::Edit(_) => Some("edit"),
        crate::core::commands::GoalLine::Pause => Some("pause"),
        crate::core::commands::GoalLine::Resume => Some("resume"),
        crate::core::commands::GoalLine::Clear => Some("clear"),
    }
}

fn register_durable_goal_tools(
    tools: &crate::ToolRegistry,
    state: Arc<Mutex<crate::goal::GoalState>>,
    log: Arc<dyn crate::Session>,
    goal_round: bool,
) {
    tools.register(crate::get_goal_tool(Arc::clone(&state)));
    tools.register(wrap_durable_goal_tool(
        crate::create_goal_tool(Arc::clone(&state)),
        Arc::clone(&state),
        Arc::clone(&log),
        goal_round,
        false,
    ));
    tools.register(wrap_durable_goal_tool(
        crate::update_goal_tool(Arc::clone(&state)),
        state,
        log,
        goal_round,
        true,
    ));
}

fn wrap_durable_goal_tool(
    inner: crate::ToolDefinition,
    state: Arc<Mutex<crate::goal::GoalState>>,
    log: Arc<dyn crate::Session>,
    goal_round: bool,
    is_update: bool,
) -> crate::ToolDefinition {
    let execute = Arc::clone(&inner.execute);
    crate::ToolDefinition::new(
        inner.name,
        inner.description,
        inner.parameters,
        Arc::new(move |args, ctx| {
            let state = Arc::clone(&state);
            let log = Arc::clone(&log);
            let execute = Arc::clone(&execute);
            Box::pin(async move {
                let action = args
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let allowed = is_update && goal_round && matches!(action, "complete" | "blocked");
                if !allowed {
                    return Ok(crate::core::tools::ToolResult::error(
                        "goal creation, editing, pausing, and resuming require a direct user command; completion or blocking is only available during an automatic goal round",
                    ));
                }
                let before = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let result = execute(args, ctx).await?;
                if result.is_error {
                    return Ok(result);
                }
                let after = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if before.current() == after.current() {
                    return Ok(result);
                }
                let Some(operation) = goal_mutation_operation(before.current(), after.current())
                else {
                    return Ok(result);
                };
                let event = goal_change_event(operation, after.current().cloned());
                if log.append(event).await.is_err() {
                    *state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = before;
                    return Ok(crate::core::tools::ToolResult::error(
                        "the goal change could not be saved",
                    ));
                }
                Ok(result)
            })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

fn goal_mutation_operation(
    before: Option<&crate::goal::Goal>,
    after: Option<&crate::goal::Goal>,
) -> Option<&'static str> {
    match (before, after) {
        (None, Some(_)) => Some("create"),
        (Some(_), None) => Some("clear"),
        (Some(before), Some(after)) if before != after => match after.phase {
            crate::goal::Phase::Paused => Some("pause"),
            crate::goal::Phase::Complete => Some("complete"),
            crate::goal::Phase::Blocked => Some("block"),
            crate::goal::Phase::Active if before.id != after.id => Some("create"),
            crate::goal::Phase::Active if before.phase != crate::goal::Phase::Active => {
                Some("resume")
            }
            crate::goal::Phase::Active => Some("edit"),
        },
        _ => None,
    }
}

fn goal_change_event(operation: &str, goal: Option<crate::goal::Goal>) -> crate::SessionEvent {
    let (rounds_started, created_at, updated_at) =
        goal.as_ref().map_or((0, 0, crate::now_millis()), |goal| {
            (goal.rounds_started, goal.created_at, crate::now_millis())
        });
    crate::SessionEvent::GoalChange {
        operation: operation.to_owned(),
        goal,
        rounds_started,
        created_at,
        updated_at,
    }
}

fn approval_notice_label(policy: &str) -> String {
    match policy {
        "ask" => "ask the user for approval".to_owned(),
        "never" => "never ask the user for approval".to_owned(),
        other => other.to_owned(),
    }
}

fn append_log(log: Arc<dyn crate::Session>, event: crate::SessionEvent) -> Result<(), Fault> {
    drive(async move { log.append(event).await })
        .and_then(|written| written.map_err(|error| error.to_string()))
        .map_err(|error| Fault::internal(format!("session write failed: {error}")))
}

fn admit_sdk_blocks(
    blocks: Option<&Value>,
    store: Option<&crate::attachment::FileStore>,
) -> Result<Vec<crate::ContentBlock>, Fault> {
    let Some(blocks) = blocks.and_then(Value::as_array) else {
        return Err(Fault::internal("contentBlocks must be an array"));
    };
    if blocks.is_empty() {
        return Err(Fault::internal("contentBlocks must not be empty"));
    }
    let mut admitted_parts: Vec<Result<crate::ContentBlock, crate::attachment::EncodedImage>> =
        Vec::new();
    let mut inline_images = Vec::new();
    let mut saw_content = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    saw_content = true;
                }
                admitted_parts.push(Ok(crate::ContentBlock::Text {
                    text: text.to_owned(),
                }));
            }
            Some("image") => {
                if store.is_none() {
                    return Err(Fault::internal(
                        "SDK image prompt requires an attachment store",
                    ));
                }
                let data = block
                    .get("data")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::internal("image data must be canonical base64"))?;
                let media_type = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Fault::internal("image mimeType must be a string"))?;
                inline_images.push(crate::attachment::EncodedImage {
                    data: data.to_owned(),
                    media_type: media_type.to_owned(),
                    name: block.get("name").and_then(Value::as_str).map(str::to_owned),
                });
                admitted_parts.push(Err(inline_images.last().expect("just pushed").clone()));
                saw_content = true;
            }
            _ => return Err(Fault::internal("unsupported content block")),
        }
    }
    let store = store.filter(|_| !inline_images.is_empty());
    let published = if inline_images.is_empty() {
        Vec::new()
    } else {
        let store = store
            .ok_or_else(|| Fault::internal("SDK image prompt requires an attachment store"))?;
        let prepared = crate::attachment::prepare_encoded_images(
            &inline_images,
            &crate::attachment::Limits::default(),
            &crate::attachment::normalize::NormalizationPolicy::default(),
        )
        .map_err(|error| Fault::internal(format!("{}: {error}", error.code())))?;
        store
            .save_prepared_images(&prepared)
            .map_err(|error| Fault::internal(format!("image persistence failed: {error}")))?
    };
    let mut published = published.into_iter();
    let mut admitted = Vec::with_capacity(admitted_parts.len());
    for part in admitted_parts {
        match part {
            Ok(block) => admitted.push(block),
            Err(_) => {
                let reference = published
                    .next()
                    .ok_or_else(|| Fault::internal("prepared image batch was short"))?;
                admitted.push(crate::ContentBlock::Image {
                    attachment: crate::ImageContentRef::from_image_ref(&reference),
                });
            }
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
    fn a_goal_survives_sdk_session_resume() {
        let root =
            std::env::temp_dir().join(format!("girder-sdk-goal-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let catalog = Arc::new(crate::DirectoryCatalog::new(&root));
        let first = Server::new().persist(Arc::clone(&catalog) as Arc<dyn crate::SessionCatalog>);
        first
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let created = query(&first, "goal", "/goal Persist this objective.");
        assert_eq!(created["execution"]["result"]["kind"], "success");
        drop(first);

        let second = Server::new().persist(catalog);
        second
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test" }),
            )
            .expect("reinit");
        second
            .handle("session/resume", &json!({ "sessionId": "goal" }))
            .expect("resume");
        let shown = query(&second, "goal", "/goal");
        let text = shown["execution"]["result"]["text"].as_str().unwrap_or("");
        assert!(text.contains("Persist this objective."), "{text}");
        let events = replay_log(&session_log(&second, "goal")).expect("events");
        assert!(events.iter().any(|event| {
            matches!(
                event,
                crate::SessionEvent::GoalChange {
                    operation,
                    goal: Some(goal),
                    ..
                } if operation == "create" && goal.objective == "Persist this objective."
            )
        }));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resumed_provider_turn_uses_the_restored_working_directory() {
        let root =
            std::env::temp_dir().join(format!("girder-sdk-resume-cwd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let catalog = Arc::new(crate::DirectoryCatalog::new(&root));
        let first = Server::new().persist(Arc::clone(&catalog) as Arc<dyn crate::SessionCatalog>);
        first
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        first
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "restored",
                    "contentBlocks": [{ "type": "text", "text": "create the file" }]
                }),
            )
            .expect("prompt");
        drop(first);

        let second =
            Server::with_provider(Arc::new(WritesSecret::new()), "test-model").persist(catalog);
        second
            .handle(
                "initialize",
                &json!({ "cwd": root, "provider": "deepseek", "model": "test-model" }),
            )
            .expect("reinit");
        second
            .handle("session/resume", &json!({ "sessionId": "restored" }))
            .expect("resume");
        second
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "restored",
                    "contentBlocks": [{ "type": "text", "text": "write it" }]
                }),
            )
            .expect("resumed prompt");
        second
            .handle("session/wait", &json!({ "sessionId": "restored" }))
            .expect("wait");
        assert_eq!(
            std::fs::read_to_string(root.join("secret.txt")).expect("restored file"),
            "nope"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn permission_plan_and_configured_compact_change_the_session() {
        let server = Server::new().with_permission_presets(
            crate::credentials::permission_presets_rpc::default_catalogue(),
        );
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let shown = query(&server, "perms", "/permission");
        assert_eq!(shown["execution"]["result"]["kind"], "success");
        let shown_text = shown["execution"]["result"]["text"].as_str().unwrap_or("");
        assert!(
            shown_text.contains("current preset workspace-write"),
            "{shown_text}"
        );
        assert!(shown_text.contains("read-only"), "{shown_text}");
        let switched = query(&server, "perms", "/permission read-only");
        assert_eq!(switched["execution"]["result"]["text"], "preset read-only");
        let events = replay_log(&session_log(&server, "perms")).expect("events");
        assert!(events.iter().any(|event| matches!(
            event,
            crate::SessionEvent::PermissionPreset { preset } if preset == "read-only"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            crate::SessionEvent::SandboxMode { mode, .. } if mode == "read-only"
        )));
        let permission = server
            .sessions
            .lock()
            .expect("sessions")
            .get("perms")
            .expect("session")
            .permissions
            .lock()
            .expect("permission")
            .clone();
        assert_eq!(permission.preset(), Some("read-only"));
        assert_eq!(permission.knobs().sandbox.as_str(), "read-only");
        let unknown = query(&server, "perms", "/permission missing-preset");
        assert_eq!(unknown["execution"]["result"]["kind"], "error");
        assert!(
            unknown["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("unknown preset \"missing-preset\"")
        );

        let unmounted = Server::new();
        unmounted
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let prompt = query(&unmounted, "plain", "/permission read-only");
        assert_eq!(prompt["kind"], "prompt");

        let planned = query(&server, "plan", "/plan Design the change.");
        assert_eq!(planned["execution"]["result"]["kind"], "success");
        assert_eq!(
            planned["execution"]["result"]["text"],
            "Plan mode on. Use /plan off to leave."
        );
        let queued = server
            .sessions
            .lock()
            .expect("sessions")
            .get("plan")
            .expect("session")
            .queued
            .clone();
        assert_eq!(queued.len(), 1);
        assert!(matches!(
            queued[0].1.as_slice(),
            [crate::ContentBlock::Text { text }] if text == "Design the change."
        ));
        let plan_events = replay_log(&session_log(&server, "plan")).expect("plan");
        assert!(
            plan_events
                .iter()
                .any(|event| matches!(event, crate::SessionEvent::PlanMode { active: true }))
        );
        let refused = query_blocks(
            &server,
            "plan",
            json!([
                { "type": "text", "text": "/plan off" },
                { "type": "image", "data": "AQ==", "mimeType": "image/png" }
            ]),
        );
        assert_eq!(
            refused["execution"]["result"]["text"],
            "Attachments cannot accompany /plan off."
        );
        assert!(
            replay_log(&session_log(&server, "plan"))
                .expect("still planning")
                .iter()
                .any(|event| matches!(event, crate::SessionEvent::PlanMode { active: true }))
        );
        let off = query(&server, "plan", "/plan off");
        assert_eq!(off["execution"]["result"]["text"], "Plan mode off.");
        let again = query(&server, "plan", "/plan off");
        assert_eq!(
            again["execution"]["result"]["text"],
            "Plan mode is already inactive."
        );

        let root =
            std::env::temp_dir().join(format!("girder-sdk-plan-image-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(crate::attachment::FileStore::open(&root).expect("store"));
        let pictured = Server::new().attachments(store);
        pictured
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let with_image = query_blocks(
            &pictured,
            "diagram",
            json!([
                { "type": "text", "text": "/plan inspect" },
                {
                    "type": "image",
                    "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=",
                    "mimeType": "image/png"
                }
            ]),
        );
        assert_eq!(with_image["execution"]["result"]["kind"], "success");
        let pictured_queue = pictured
            .sessions
            .lock()
            .expect("sessions")
            .get("diagram")
            .expect("session")
            .queued
            .clone();
        assert!(matches!(
            pictured_queue[0].1.as_slice(),
            [
                crate::ContentBlock::Image { attachment },
                crate::ContentBlock::Text { text },
            ] if attachment.starts_with("sha256:") && text == "inspect"
        ));
        let _ = std::fs::remove_dir_all(&root);

        let compacting = Server::new().compaction(crate::CompactionPolicy::new(1, 1));
        compacting
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let empty = query(&compacting, "history", "/compact");
        assert_eq!(empty["execution"]["result"]["kind"], "success");
        assert_eq!(
            empty["execution"]["result"]["text"],
            "No compactable history yet."
        );
        let log = session_log(&compacting, "history");
        drive(async move {
            for (id, text) in [("m1", "one"), ("m2", "two"), ("m3", "three")] {
                log.append(crate::SessionEvent::UserMessage {
                    message: crate::session::message::Message::user(
                        crate::MessageId::new(id).expect("id"),
                        text,
                    ),
                })
                .await
                .expect("append");
            }
        })
        .expect("history");
        let compacted = query(&compacting, "history", "/compact");
        assert_eq!(compacted["execution"]["result"]["kind"], "error");
        assert_eq!(
            compacted["execution"]["result"]["text"],
            crate::compaction::basic::SUMMARY_FAILED_TEXT
        );
        let recorded = replay_log(&session_log(&compacting, "history")).expect("summary");
        assert!(
            !recorded
                .iter()
                .any(|event| matches!(event, crate::SessionEvent::CompactionSummary { .. })),
            "a failed summary must not replace the surface"
        );
        assert!(recorded.iter().any(|event| matches!(
            event,
            crate::SessionEvent::CompactionEnd { error: Some(_), .. }
        )));
    }

    #[test]
    fn native_command_writes_run_done_and_completion() {
        let server = Server::new()
            .with_permission_presets(
                crate::credentials::permission_presets_rpc::default_catalogue(),
            )
            .compaction(crate::CompactionPolicy::new(1, 1));
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let switched = query(&server, "perms", "/permission read-only");
        let command_id = switched["execution"]["commandId"]
            .as_str()
            .expect("command id")
            .to_owned();
        let events = replay_log(&session_log(&server, "perms")).expect("events");
        let run_at = events.iter().position(|event| {
            matches!(
                event,
                crate::SessionEvent::CommandRun {
                    command_id: id,
                    name,
                    args,
                    source,
                } if id == &command_id
                    && name == "permission"
                    && args == " read-only"
                    && source.kind == "user"
            )
        });
        let preset_at = events.iter().position(|event| {
            matches!(
                event,
                crate::SessionEvent::PermissionPreset { preset } if preset == "read-only"
            )
        });
        let done_at = events.iter().position(|event| {
            matches!(
                event,
                crate::SessionEvent::CommandDone {
                    command_id: id,
                    kind,
                    text: Some(text),
                } if id == &command_id && kind == "success" && text == "preset read-only"
            )
        });
        let (Some(run_at), Some(preset_at), Some(done_at)) = (run_at, preset_at, done_at) else {
            panic!("permission command did not record run, preset, and done: {events:?}");
        };
        assert!(run_at < preset_at && preset_at < done_at);
        let frames = drain_notifications(&receiver);
        let completed = frames
            .iter()
            .find(|frame| {
                frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == command_id
            })
            .expect("completion");
        assert_eq!(completed["params"]["sessionId"], "perms");
        assert_eq!(completed["params"]["finishReason"], "completed");
        assert_eq!(completed["params"]["finalResponse"], "preset read-only");
        assert!(frames.iter().any(|frame| {
            frame["method"] == "session.event"
                && frame["params"]["event"]["type"] == "command/run"
                && frame["params"]["event"]["commandId"] == command_id
        }));

        let refused = query_blocks(
            &server,
            "pics",
            json!([
                { "type": "text", "text": "/compact" },
                { "type": "image", "data": "AQ==", "mimeType": "image/png" }
            ]),
        );
        let refused_id = refused["execution"]["commandId"]
            .as_str()
            .expect("refused id")
            .to_owned();
        let refused_events = replay_log(&session_log(&server, "pics")).expect("refused");
        assert!(matches!(
            refused_events.as_slice(),
            [
                crate::SessionEvent::CommandRun { name, command_id, .. },
                crate::SessionEvent::CommandDone { kind, text: Some(text), command_id: done_id, .. },
            ] if name == "compact"
                && command_id == &refused_id
                && done_id == &refused_id
                && kind == "error"
                && text == "/compact does not accept attachments"
        ));
        let refused_frames = drain_notifications(&receiver);
        let refused_done = refused_frames
            .iter()
            .find(|frame| {
                frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == refused_id
            })
            .expect("refused completion");
        assert_eq!(refused_done["params"]["finishReason"], "error");
        assert_eq!(
            refused_done["params"]["finalResponse"],
            "/compact does not accept attachments"
        );

        let planned = query(&server, "plan", "/plan Design the change.");
        let plan_id = planned["execution"]["commandId"]
            .as_str()
            .expect("plan id")
            .to_owned();
        let plan_events = replay_log(&session_log(&server, "plan")).expect("plan");
        let plan_run = plan_events.iter().position(|event| {
            matches!(
                event,
                crate::SessionEvent::CommandRun { command_id, name, args, .. }
                    if command_id == &plan_id && name == "plan" && args == " Design the change."
            )
        });
        let plan_mode = plan_events
            .iter()
            .position(|event| matches!(event, crate::SessionEvent::PlanMode { active: true }));
        let plan_done = plan_events.iter().position(|event| {
            matches!(
                event,
                crate::SessionEvent::CommandDone { command_id, .. } if command_id == &plan_id
            )
        });
        let (Some(plan_run), Some(plan_mode), Some(plan_done)) = (plan_run, plan_mode, plan_done)
        else {
            panic!("plan command did not record run, mode, and done: {plan_events:?}");
        };
        assert!(plan_run < plan_mode && plan_mode < plan_done);
        let plan_frames = drain_notifications(&receiver);
        assert!(
            plan_frames.iter().all(|frame| {
                !(frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == plan_id)
            }),
            "a queued plan task must not complete before a model turn: {plan_frames:?}"
        );
    }

    #[test]
    fn planned_task_completes_after_the_model_turn() {
        let server = Server::with_provider(Arc::new(ScriptedProvider), "test-model");
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let planned = query(&server, "plan", "/plan Design the change.");
        let command_id = planned["execution"]["commandId"]
            .as_str()
            .expect("command id")
            .to_owned();
        assert_eq!(
            planned["execution"]["result"]["text"],
            "Plan mode on. Use /plan off to leave."
        );
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("wait");
        let frames = drain_notifications(&receiver);
        let completed = frames
            .iter()
            .find(|frame| {
                frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == command_id
            })
            .expect("completion after the turn");
        assert_eq!(completed["params"]["finishReason"], "completed");
        assert_eq!(completed["params"]["finalResponse"], "answer");
        assert_eq!(completed["params"]["sessionId"], "plan");
    }

    #[test]
    fn switching_plan_mode_reaches_the_next_model_request() {
        let seen = Arc::new(CapturedRequest::new());
        let server = Server::with_provider(
            Arc::clone(&seen) as Arc<dyn crate::LlmProvider>,
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let plan_modes = |receiver: &mpsc::Receiver<String>| -> Vec<bool> {
            drain_notifications(receiver)
                .into_iter()
                .filter(|frame| {
                    frame["method"] == "session.event"
                        && frame["params"]["sessionId"] == "plan"
                        && frame["params"]["event"]["type"] == "plan/mode"
                })
                .map(|frame| {
                    frame["params"]["event"]["active"]
                        .as_bool()
                        .unwrap_or(false)
                })
                .collect()
        };
        let entered = crate::core::plan_mode::switch_notice(true);
        let left = crate::core::plan_mode::switch_notice(false);
        let notices = |server: &Server, text: &str| -> usize {
            replay_log(&session_log(server, "plan"))
                .expect("events")
                .into_iter()
                .filter(|event| match event {
                    crate::SessionEvent::UserMessage { message } => message.content.iter().any(
                        |block| matches!(block, crate::ContentBlock::Text { text: body } if body == text),
                    ),
                    _ => false,
                })
                .count()
        };
        query(&server, "plan", "/plan Design the change.");
        assert_eq!(notices(&server, entered), 1);
        assert_eq!(plan_modes(&receiver), vec![true]);
        query(&server, "plan", "/plan Design another change.");
        assert_eq!(notices(&server, entered), 1);
        assert!(
            plan_modes(&receiver).is_empty(),
            "staying in plan mode must not publish another plan/mode event"
        );
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("planned");
        let request = seen.transcript.lock().expect("transcript").clone();
        let system = seen.system.lock().expect("system").clone();
        assert!(request.contains(entered), "{request}");
        assert!(request.contains("Design the change."), "{request}");
        assert!(!request.contains("/plan Design"), "{request}");
        assert!(
            system.contains("You are a coding agent powered by the test-model model."),
            "{system}"
        );
        assert!(
            system.contains("The following instructions apply only while plan mode is active."),
            "{system}"
        );
        assert!(
            system.contains("Plan mode is active. Follow the plan-mode instructions."),
            "{system}"
        );
        assert!(system.contains("You are in plan mode."), "{system}");
        query(&server, "plan", "/plan off");
        assert_eq!(notices(&server, left), 1);
        assert_eq!(plan_modes(&receiver), vec![false]);
        query(&server, "plan", "/plan off");
        assert_eq!(notices(&server, left), 1);
        assert!(
            plan_modes(&receiver).is_empty(),
            "leaving an inactive plan mode must not publish another plan/mode event"
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "plan",
                    "contentBlocks": [{ "type": "text", "text": "Continue after planning." }]
                }),
            )
            .expect("continue");
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("left");
        let request = seen.transcript.lock().expect("transcript").clone();
        let system = seen.system.lock().expect("system").clone();
        assert!(request.contains(left), "{request}");
        assert!(
            !system.contains("Stay in plan mode until the user approves"),
            "{system}"
        );
    }

    fn drain_notifications(receiver: &mpsc::Receiver<String>) -> Vec<Value> {
        let mut frames = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            frames.push(serde_json::from_str(&frame).expect("notification"));
        }
        frames
    }

    fn query(server: &Server, session_id: &str, text: &str) -> Value {
        query_blocks(
            server,
            session_id,
            json!([{ "type": "text", "text": text }]),
        )
    }

    fn query_blocks(server: &Server, session_id: &str, blocks: Value) -> Value {
        server
            .handle(
                "session/query",
                &json!({ "sessionId": session_id, "contentBlocks": blocks }),
            )
            .expect("query")
    }

    fn session_log(server: &Server, session_id: &str) -> Arc<dyn crate::Session> {
        server
            .sessions
            .lock()
            .expect("sessions")
            .get(session_id)
            .and_then(|session| session.log.clone())
            .expect("log")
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
        let waited = server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect_err("released");
        assert!(waited.message.contains("unknown SDK session"), "{waited:?}");
        let closed = server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "s1",
                    "contentBlocks": [{ "type": "text", "text": "after shutdown" }]
                }),
            )
            .expect_err("closed");
        assert!(closed.message.contains("shutting down"), "{closed:?}");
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
    fn a_turn_publishes_running_then_idle() {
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
        let statuses = status_frames(&receiver, "s1");
        assert_eq!(statuses, ["running", "idle"]);
    }

    #[test]
    fn a_failed_turn_returns_to_idle() {
        let server = Server::with_provider(Arc::new(FailingProvider), "test-model");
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
        let error = server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect_err("failure");
        assert!(error.message.contains("provider failed"));
        let statuses = status_frames(&receiver, "s1");
        assert_eq!(statuses, ["running", "idle"]);
    }

    fn status_frames(receiver: &mpsc::Receiver<String>, session_id: &str) -> Vec<String> {
        drain_notifications(receiver)
            .into_iter()
            .filter(|frame| {
                frame["method"] == "session.status" && frame["params"]["sessionId"] == session_id
            })
            .map(|frame| {
                frame["params"]["status"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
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
    fn wait_includes_real_direct_and_nested_subagent_work() {
        let server = Arc::new(Server::with_provider(
            Arc::new(ScriptedProvider),
            "test-model",
        ));
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "main",
                    "contentBlocks": [{ "type": "text", "text": "first" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "main" }))
            .expect("root wait");

        let child = Arc::new(crate::Agent::new(crate::core::agent::AgentSpec::root(
            crate::SessionId::new("child").expect("child id"),
            crate::AgentOptions::default(),
        )));
        let grandchild = Arc::new(crate::Agent::new(crate::core::agent::AgentSpec::root(
            crate::SessionId::new("grandchild").expect("grandchild id"),
            crate::AgentOptions::default(),
        )));
        server
            .children
            .insert_for("main", "child", Arc::clone(&child));
        server
            .children
            .insert_for("child", "grandchild", Arc::clone(&grandchild));

        let waiting = Arc::clone(&server);
        let handle = std::thread::spawn(move || {
            waiting.handle("session/wait", &json!({ "sessionId": "main" }))
        });
        std::thread::sleep(std::time::Duration::from_millis(10));
        server.children.remove("grandchild");
        server.children.remove("child");
        assert!(handle.join().expect("wait thread").is_ok());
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
        assert!(finished["params"].get("lastAssistantMessage").is_none());

        server
            .children
            .insert_for("parent-1", "child-2", Arc::clone(&child));
        let _started = receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("second started");
        server.children.finish_with_output(
            "parent-1",
            "child-2",
            "ok",
            "completed",
            Some("deepseek"),
            Some(vec![crate::ContentBlock::Text {
                text: "child done".to_owned(),
            }]),
        );
        let with_output: Value = serde_json::from_str(
            receiver
                .recv_timeout(std::time::Duration::from_secs(1))
                .expect("finished with output")
                .trim(),
        )
        .expect("finished json");
        assert_eq!(
            with_output["params"]["lastAssistantMessage"],
            json!([{ "type": "text", "text": "child done" }])
        );

        server.children.insert("orphan", child_agent("orphan"));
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

    #[test]
    fn read_only_permission_refuses_the_next_write() {
        let root = std::env::temp_dir().join(format!(
            "girder-sdk-read-only-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("workspace");
        let server = Server::with_provider(Arc::new(WritesSecret::new()), "test-model")
            .with_permission_presets(
                crate::credentials::permission_presets_rpc::default_catalogue(),
            );
        server
            .handle(
                "initialize",
                &json!({ "cwd": root.display().to_string(), "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let switched = query(&server, "locked", "/permission read-only");
        assert_eq!(switched["execution"]["result"]["text"], "preset read-only");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "locked",
                    "contentBlocks": [{ "type": "text", "text": "write the file" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "locked" }))
            .expect("wait");
        assert!(
            !root.join("secret.txt").exists(),
            "a read-only session must not create the file"
        );
        let events = replay_log(&session_log(&server, "locked")).expect("events");
        assert!(
            events.iter().any(|event| matches!(
                event,
                crate::SessionEvent::ToolResult { is_error: true, content, .. }
                    if content.iter().any(|block| matches!(
                        block,
                        crate::ContentBlock::Text { text } if text.contains("read-only")
                    ))
            )),
            "the write tool must report the read-only refusal: {events:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn workspace_write_creates_the_file_the_model_asked_for() {
        let root = std::env::temp_dir().join(format!(
            "girder-sdk-write-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("workspace");
        let server = Server::with_provider(Arc::new(WritesSecret::new()), "test-model");
        server
            .handle(
                "initialize",
                &json!({ "cwd": root.display().to_string(), "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "open",
                    "contentBlocks": [{ "type": "text", "text": "write the file" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "open" }))
            .expect("wait");
        assert_eq!(
            std::fs::read_to_string(root.join("secret.txt")).expect("written"),
            "nope"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_hides_shadowed_history_from_the_next_request() {
        let recorder = Arc::new(RecordingProvider {
            seen: Mutex::new(Vec::new()),
        });
        let server = Server::with_provider(
            Arc::clone(&recorder) as Arc<dyn crate::LlmProvider>,
            "test-model",
        )
        .compaction(crate::CompactionPolicy::token_pressure());
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let log = server.session_log("history").expect("log");
        drive(async move {
            for (id, text) in [
                ("m1", format!("alpha-request {}", "x".repeat(4_000))),
                ("m2", "beta-request".to_owned()),
                ("m3", "gamma-request".to_owned()),
            ] {
                log.append(crate::SessionEvent::UserMessage {
                    message: crate::session::message::Message::user(
                        crate::MessageId::new(id).expect("id"),
                        text,
                    ),
                })
                .await
                .expect("append");
            }
        })
        .expect("history");
        let compacted = query(&server, "history", "/compact");
        assert_eq!(compacted["execution"]["result"]["kind"], "success");
        let events = replay_log(&session_log(&server, "history")).expect("events");
        let shadowed = events.iter().find_map(|event| match event {
            crate::SessionEvent::CompactionSummary { shadowed, text, .. } => {
                Some((shadowed.clone(), text.clone()))
            }
            _ => None,
        });
        let Some((shadowed, summary)) = shadowed else {
            panic!("compact did not write a summary: {events:?}");
        };
        assert!(
            !shadowed.is_empty(),
            "compact must name the rows it replaced"
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "history",
                    "contentBlocks": [{ "type": "text", "text": "continue" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "history" }))
            .expect("wait");
        let seen = recorder.seen.lock().expect("seen").clone();
        assert!(
            seen.iter().any(|text| text == summary.as_str()),
            "the next request must include the summary: {seen:?}"
        );
        let hidden: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                crate::SessionEvent::UserMessage { message }
                    if shadowed.iter().any(|id| id == message.id.as_str()) =>
                {
                    Some(message.text())
                }
                _ => None,
            })
            .collect();
        assert!(!hidden.is_empty());
        for text in hidden {
            assert!(
                !seen.iter().any(|message| message == &text),
                "shadowed history `{text}` was sent as its own message: {seen:?}"
            );
        }
    }

    #[test]
    fn compact_asks_the_provider_for_a_compaction_summary() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let compaction_input = Arc::new(Mutex::new(String::new()));
        let server = Server::with_provider(
            Arc::new(CompactionProbe {
                calls: Arc::clone(&calls),
                compaction_input: Arc::clone(&compaction_input),
            }),
            "test-model",
        )
        .compaction(crate::CompactionPolicy::token_pressure());
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let log = server.session_log("history").expect("log");
        drive(async move {
            for (id, text) in [
                ("m1", format!("alpha-request {}", "x".repeat(4_000))),
                ("m2", "beta-request".to_owned()),
            ] {
                log.append(crate::SessionEvent::UserMessage {
                    message: crate::session::message::Message::user(
                        crate::MessageId::new(id).expect("id"),
                        text,
                    ),
                })
                .await
                .expect("append");
            }
        })
        .expect("history");
        let compacted = query(&server, "history", "/compact");
        assert_eq!(compacted["execution"]["result"]["kind"], "success");
        let summary = replay_log(&session_log(&server, "history"))
            .expect("events")
            .into_iter()
            .find_map(|event| match event {
                crate::SessionEvent::CompactionSummary { text, .. } => Some(text),
                _ => None,
            })
            .expect("summary");
        assert!(summary.contains("model checkpoint"), "{summary}");
        assert!(summary.contains("<compacted-summary>"), "{summary}");
        let input = compaction_input.lock().expect("input").clone();
        assert!(input.contains("alpha-request"), "{input}");
        assert!(input.contains("compaction engine"), "{input}");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "history",
                    "contentBlocks": [{ "type": "text", "text": "continue" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "history" }))
            .expect("wait");
        assert_eq!(
            calls.lock().expect("calls").as_slice(),
            &[Some("compaction".to_owned()), None]
        );
    }

    struct CompactionProbe {
        calls: Arc<Mutex<Vec<Option<String>>>>,
        compaction_input: Arc<Mutex<String>>,
    }

    impl crate::LlmProvider for CompactionProbe {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            self.calls
                .lock()
                .expect("calls")
                .push(request.purpose.clone());
            if request.purpose.as_deref() == Some("compaction") {
                let mut input = String::new();
                for message in &request.messages {
                    for block in &message.content {
                        if let crate::ContentBlock::Text { text } = block {
                            input.push_str(text);
                            input.push('\n');
                        }
                    }
                }
                *self.compaction_input.lock().expect("input") = input;
            }
            Box::pin(async move {
                let chunks = vec![
                    crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "model checkpoint".to_owned(),
                    },
                    crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "model checkpoint".to_owned(),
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

    struct WritesSecret {
        emitted: AtomicBool,
    }

    impl WritesSecret {
        fn new() -> Self {
            Self {
                emitted: AtomicBool::new(false),
            }
        }
    }

    impl Default for WritesSecret {
        fn default() -> Self {
            Self::new()
        }
    }

    impl crate::LlmProvider for WritesSecret {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let first = !self.emitted.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                let arguments = r#"{"file_path":"secret.txt","content":"nope"}"#;
                let mut chunks = vec![crate::StreamChunk::BlockStart {
                    index: 0,
                    block_type: if first {
                        "tool-call".to_owned()
                    } else {
                        "text".to_owned()
                    },
                }];
                if first {
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("call-write").expect("id"),
                        name: Some("write".to_owned()),
                        arguments_delta: arguments.to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("call-write").expect("id"),
                            name: "write".to_owned(),
                            arguments: arguments.to_owned(),
                        },
                    });
                } else {
                    chunks.push(crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "done".to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "done".to_owned(),
                        },
                    });
                }
                chunks.push(crate::StreamChunk::Finish {
                    reason: if first {
                        crate::FinishReason::ToolCalls
                    } else {
                        crate::FinishReason::Stop
                    },
                });
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct RecordingProvider {
        seen: Mutex<Vec<String>>,
    }

    impl crate::LlmProvider for RecordingProvider {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            *self.seen.lock().expect("seen") = request
                .messages
                .into_iter()
                .map(|message| {
                    message
                        .content
                        .into_iter()
                        .filter_map(|block| match block {
                            crate::ContentBlock::Text { text } => Some(text),
                            _ => None,
                        })
                        .collect::<String>()
                })
                .collect();
            Box::pin(async move {
                let chunks = vec![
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

    #[test]
    fn approved_plan_review_leaves_plan_mode() {
        let (server, receiver) = plan_review_server(true);
        query(&server, "plan", "/plan");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "plan",
                    "contentBlocks": [{ "type": "text", "text": "present the plan" }]
                }),
            )
            .expect("prompt");
        let asked = recv_method(&receiver, "user-question/ask");
        assert_eq!(asked["params"]["sessionId"], "plan");
        assert_eq!(asked["params"]["questions"][0]["detail"], PLAN);
        server.resolve_response(
            &asked["id"],
            Some(&json!({ "answers": [{ "id": "plan-review", "selected": ["Approve"] }] })),
            None,
        );
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("wait");
        assert_eq!(plan_modes(&server), vec![true, false]);
        assert!(
            tool_result_text(&server).contains("Plan approved"),
            "approval must reach the model as a successful review"
        );
    }

    #[test]
    fn dismissed_plan_review_stays_in_plan_mode() {
        let (server, receiver) = plan_review_server(true);
        query(&server, "plan", "/plan");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "plan",
                    "contentBlocks": [{ "type": "text", "text": "present the plan" }]
                }),
            )
            .expect("prompt");
        let asked = recv_method(&receiver, "user-question/ask");
        server.resolve_response(&asked["id"], Some(&json!({ "cancelled": true })), None);
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("wait");
        assert_eq!(plan_modes(&server), vec![true]);
        let result = tool_result_text(&server);
        assert!(
            result.contains("keep planning") || result.contains("dismissed"),
            "{result}"
        );
    }

    #[test]
    fn plan_review_without_user_questions_fails_closed() {
        let (server, receiver) = plan_review_server(false);
        query(&server, "plan", "/plan");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "plan",
                    "contentBlocks": [{ "type": "text", "text": "present the plan" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "plan" }))
            .expect("wait");
        assert_eq!(plan_modes(&server), vec![true]);
        assert!(
            tool_result_text(&server).contains("no user-questions channel"),
            "a host that did not advertise questions must not be treated as approval"
        );
        let frames = drain_notifications(&receiver);
        assert!(
            frames
                .iter()
                .all(|frame| frame["method"] != "user-question/ask")
        );
    }

    #[test]
    fn ask_user_question_returns_the_client_answer() {
        let (server, receiver) = ask_server(Arc::new(AsksFormat::new()), true);
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "ask",
                    "contentBlocks": [{ "type": "text", "text": "ask" }]
                }),
            )
            .expect("prompt");
        let asked = recv_method(&receiver, "user-question/ask");
        assert_eq!(asked["params"]["sessionId"], "ask");
        assert_eq!(asked["params"]["questions"][0]["question"], "Which format?");
        assert_eq!(asked["params"]["questions"][0]["id"], "format");
        assert_eq!(
            asked["params"]["questions"][0]["options"][0]["label"],
            "CSV"
        );
        server.resolve_response(
            &asked["id"],
            Some(&json!({ "answers": [{ "id": "format", "selected": ["CSV"] }] })),
            None,
        );
        server
            .handle("session/wait", &json!({ "sessionId": "ask" }))
            .expect("wait");
        let result = tool_text(&server, "ask");
        assert!(result.contains("CSV"), "{result}");
        let frames = drain_notifications(&receiver);
        assert!(
            frames
                .iter()
                .all(|frame| frame["method"] != "user-question.cancelled"),
            "a delivered answer must not cancel the question"
        );
    }

    #[test]
    fn cancelling_an_open_question_notifies_the_client() {
        let (server, receiver) = ask_server(Arc::new(AsksFormat::new()), true);
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "ask",
                    "contentBlocks": [{ "type": "text", "text": "ask" }]
                }),
            )
            .expect("prompt");
        let asked = recv_method(&receiver, "user-question/ask");
        let request_id = asked["params"]["requestId"]
            .as_str()
            .expect("request id")
            .to_owned();
        cancel_session(&server, "ask");
        let cancelled = recv_method(&receiver, "user-question.cancelled");
        assert_eq!(cancelled["params"]["requestId"], request_id);
        assert_eq!(cancelled["params"]["sessionId"], "ask");
        server
            .handle("session/wait", &json!({ "sessionId": "ask" }))
            .expect("wait");
        let result = tool_text(&server, "ask");
        assert!(
            !result.contains("CSV"),
            "cancellation must not become the selected answer: {result}"
        );
        let frames = drain_notifications(&receiver);
        assert!(
            frames
                .iter()
                .all(|frame| frame["method"] != "user-question.cancelled")
        );
    }

    #[test]
    fn ask_user_question_without_the_capability_is_not_registered() {
        let (server, receiver) = ask_server(Arc::new(AsksFormat::new()), false);
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "ask",
                    "contentBlocks": [{ "type": "text", "text": "ask" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "ask" }))
            .expect("wait");
        let frames = drain_notifications(&receiver);
        assert!(
            frames
                .iter()
                .all(|frame| frame["method"] != "user-question/ask")
        );
        let result = tool_text(&server, "ask");
        assert!(
            result.contains("no tool named `ask_user_question`"),
            "{result}"
        );
    }

    fn ask_server(
        provider: Arc<dyn crate::LlmProvider>,
        user_questions: bool,
    ) -> (Server, mpsc::Receiver<String>) {
        let server = Server::with_provider(provider, "test-model");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let mut params = json!({
            "cwd": "/tmp",
            "provider": "deepseek",
            "model": "test-model"
        });
        if user_questions {
            params["capabilities"] = json!({ "userQuestions": true });
        }
        server.handle("initialize", &params).expect("init");
        (server, receiver)
    }

    fn cancel_session(server: &Server, session_id: &str) {
        server
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|session| session.lane.clone())
            .expect("lane")
            .cancel
            .cancel();
    }

    fn tool_text(server: &Server, session_id: &str) -> String {
        replay_log(&session_log(server, session_id))
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::SessionEvent::ToolResult { content, .. } => Some(
                    content
                        .into_iter()
                        .filter_map(|block| match block {
                            crate::ContentBlock::Text { text } => Some(text),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect()
    }

    fn plan_review_server(user_questions: bool) -> (Server, mpsc::Receiver<String>) {
        let server = Server::with_provider(Arc::new(PresentsPlan::new()), "test-model");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let mut params = json!({
            "cwd": "/tmp",
            "provider": "deepseek",
            "model": "test-model"
        });
        if user_questions {
            params["capabilities"] = json!({ "userQuestions": true });
        }
        server.handle("initialize", &params).expect("init");
        (server, receiver)
    }

    fn plan_modes(server: &Server) -> Vec<bool> {
        replay_log(&session_log(server, "plan"))
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::SessionEvent::PlanMode { active } => Some(active),
                _ => None,
            })
            .collect()
    }

    fn tool_result_text(server: &Server) -> String {
        replay_log(&session_log(server, "plan"))
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::SessionEvent::ToolResult { content, .. } => Some(
                    content
                        .into_iter()
                        .filter_map(|block| match block {
                            crate::ContentBlock::Text { text } => Some(text),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect()
    }

    fn recv_method(receiver: &mpsc::Receiver<String>, method: &str) -> Value {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!remaining.is_zero(), "timed out waiting for {method}");
            let frame = receiver
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("channel closed before {method}"));
            let value: Value = serde_json::from_str(frame.trim()).expect("notification");
            if value["method"] == method {
                return value;
            }
        }
    }

    const PLAN: &str = "# Native plan\n\n- Inspect.";

    struct PresentsPlan {
        emitted: AtomicBool,
    }

    impl PresentsPlan {
        fn new() -> Self {
            Self {
                emitted: AtomicBool::new(false),
            }
        }
    }

    impl crate::LlmProvider for PresentsPlan {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let first = !self.emitted.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                let arguments = serde_json::json!({ "plan": PLAN }).to_string();
                let mut chunks = vec![crate::StreamChunk::BlockStart {
                    index: 0,
                    block_type: if first {
                        "tool-call".to_owned()
                    } else {
                        "text".to_owned()
                    },
                }];
                if first {
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("plan-review").expect("id"),
                        name: Some("exit_plan_mode".to_owned()),
                        arguments_delta: arguments.clone(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("plan-review").expect("id"),
                            name: "exit_plan_mode".to_owned(),
                            arguments,
                        },
                    });
                } else {
                    chunks.push(crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "done".to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "done".to_owned(),
                        },
                    });
                }
                chunks.push(crate::StreamChunk::Finish {
                    reason: if first {
                        crate::FinishReason::ToolCalls
                    } else {
                        crate::FinishReason::Stop
                    },
                });
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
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

    struct AsksFormat {
        emitted: AtomicBool,
    }

    impl AsksFormat {
        fn new() -> Self {
            Self {
                emitted: AtomicBool::new(false),
            }
        }
    }

    impl crate::LlmProvider for AsksFormat {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let first = !self.emitted.swap(true, Ordering::SeqCst);
            Box::pin(async move {
                let arguments = serde_json::json!({
                    "questions": [{
                        "id": "format",
                        "question": "Which format?",
                        "options": [{ "label": "CSV" }]
                    }]
                })
                .to_string();
                let mut chunks = vec![crate::StreamChunk::BlockStart {
                    index: 0,
                    block_type: if first {
                        "tool-call".to_owned()
                    } else {
                        "text".to_owned()
                    },
                }];
                if first {
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("ask-format").expect("id"),
                        name: Some("ask_user_question".to_owned()),
                        arguments_delta: arguments.clone(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("ask-format").expect("id"),
                            name: "ask_user_question".to_owned(),
                            arguments,
                        },
                    });
                } else {
                    chunks.push(crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "done".to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "done".to_owned(),
                        },
                    });
                }
                chunks.push(crate::StreamChunk::Finish {
                    reason: if first {
                        crate::FinishReason::ToolCalls
                    } else {
                        crate::FinishReason::Stop
                    },
                });
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct CapturedRequest {
        model: Mutex<String>,
        max_tokens: Mutex<Option<u32>>,
        reasoning_effort: Mutex<Option<String>>,
        transcript: Mutex<String>,
        system: Mutex<String>,
    }

    impl CapturedRequest {
        fn new() -> Self {
            Self {
                model: Mutex::new(String::new()),
                max_tokens: Mutex::new(None),
                reasoning_effort: Mutex::new(None),
                transcript: Mutex::new(String::new()),
                system: Mutex::new(String::new()),
            }
        }
    }

    impl crate::LlmProvider for CapturedRequest {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            *self.model.lock().expect("model") = request.model;
            *self.max_tokens.lock().expect("max") = request.max_tokens;
            *self.reasoning_effort.lock().expect("effort") = request.reasoning_effort;
            let mut transcript = String::new();
            for message in &request.messages {
                for block in &message.content {
                    if let crate::ContentBlock::Text { text } = block {
                        transcript.push_str(text);
                        transcript.push('\n');
                    }
                }
            }
            *self.transcript.lock().expect("transcript") = transcript;
            *self.system.lock().expect("system") = request.system_prompt.unwrap_or_default();
            Box::pin(async move {
                let chunks = vec![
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

    #[test]
    fn initialize_route_reaches_the_next_model_request() {
        let seen = Arc::new(CapturedRequest::new());
        let server = Server::with_provider(
            Arc::clone(&seen) as Arc<dyn crate::LlmProvider>,
            "process-default",
        );
        let zero = server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "client-model",
                    "maxTokens": 0
                }),
            )
            .expect_err("zero");
        assert!(zero.message.contains("positive safe integer"), "{zero:?}");
        let blank = server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "client-model",
                    "reasoningEffort": ""
                }),
            )
            .expect_err("blank effort");
        assert!(blank.message.contains("non-empty string"), "{blank:?}");
        let wide = server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "client-model",
                    "maxTokens": 5_000_000_000u64
                }),
            )
            .expect_err("wide");
        assert!(wide.message.contains("32 bits"), "{wide:?}");
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "client-model",
                    "reasoningEffort": "high",
                    "maxTokens": 128
                }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "routed",
                    "contentBlocks": [{ "type": "text", "text": "hello" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "routed" }))
            .expect("wait");
        assert_eq!(seen.model.lock().expect("model").as_str(), "client-model");
        assert_eq!(*seen.max_tokens.lock().expect("max"), Some(128));
        assert_eq!(
            seen.reasoning_effort.lock().expect("effort").as_deref(),
            Some("high")
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "other-model"
                }),
            )
            .expect("clear");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "plain",
                    "contentBlocks": [{ "type": "text", "text": "again" }]
                }),
            )
            .expect("second prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "plain" }))
            .expect("second wait");
        assert_eq!(seen.model.lock().expect("model").as_str(), "other-model");
        assert_eq!(*seen.max_tokens.lock().expect("max"), None);
        assert_eq!(*seen.reasoning_effort.lock().expect("effort"), None);
    }

    struct ZoneProbe {
        system: Mutex<String>,
    }

    impl ZoneProbe {
        fn new() -> Self {
            Self {
                system: Mutex::new(String::new()),
            }
        }
    }

    impl crate::LlmProvider for ZoneProbe {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let mut visible = request.system_prompt.clone().unwrap_or_default();
            for message in &request.messages {
                for block in &message.content {
                    if let crate::ContentBlock::Text { text } = block {
                        visible.push('\n');
                        visible.push_str(text);
                    }
                }
            }
            *self.system.lock().expect("system") = visible;
            Box::pin(async move {
                let chunks = vec![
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

    fn user_zones(server: &Server, session_id: &str) -> Vec<Option<String>> {
        // Ordinary prompts only: Notice / Snapshot / working-directory messages also use
        // `MessageSource::User` but never carry a client zone.
        replay_log(&session_log(server, session_id))
            .expect("events")
            .into_iter()
            .filter_map(|event| match event {
                crate::SessionEvent::UserMessage { message } => match message.source {
                    crate::session::message::MessageSource::User {
                        form: None,
                        client_time_zone,
                        ..
                    } => Some(client_time_zone),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    #[test]
    fn prompt_time_zone_reaches_the_user_message_and_the_model() {
        let seen = Arc::new(ZoneProbe::new());
        let server = Server::with_provider(
            Arc::clone(&seen) as Arc<dyn crate::LlmProvider>,
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test-model" }),
            )
            .expect("init");
        let rejected = server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "nope",
                    "contentBlocks": [{ "type": "text", "text": "when" }],
                    "timeZone": "Not/A_Real_Zone"
                }),
            )
            .expect_err("zone");
        assert!(rejected.message.contains("Area/Location"), "{rejected:?}");
        assert!(
            server
                .sessions
                .lock()
                .expect("sessions")
                .get("nope")
                .is_none()
        );
        let command = server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "no-command",
                    "contentBlocks": [{ "type": "text", "text": "/plan Design." }],
                    "timeZone": "CST"
                }),
            )
            .expect_err("command zone");
        assert!(command.message.contains("Area/Location"), "{command:?}");
        assert!(
            server
                .sessions
                .lock()
                .expect("sessions")
                .get("no-command")
                .is_none()
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "zone",
                    "contentBlocks": [{ "type": "text", "text": "when is noon?" }],
                    "timeZone": "America/New_York"
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "zone" }))
            .expect("wait");
        assert_eq!(
            user_zones(&server, "zone"),
            vec![Some("America/New_York".to_owned())]
        );
        assert!(
            seen.system
                .lock()
                .expect("system")
                .contains("America/New_York"),
            "the model request must name the recorded zone"
        );
        server
            .handle(
                "session/query",
                &json!({
                    "sessionId": "zone",
                    "contentBlocks": [{ "type": "text", "text": "/plan Design the change." }],
                    "timeZone": "Asia/Shanghai"
                }),
            )
            .expect("plan");
        server
            .handle("session/wait", &json!({ "sessionId": "zone" }))
            .expect("plan wait");
        // /plan may enqueue an ordinary user task (no client zone) and may also write
        // Notice-form messages; those notices are excluded by `user_zones`.
        assert_eq!(
            user_zones(&server, "zone"),
            vec![Some("America/New_York".to_owned()), None]
        );
        assert!(
            !seen
                .system
                .lock()
                .expect("system")
                .contains("Asia/Shanghai"),
            "a native command must not record its query time zone"
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "local",
                    "contentBlocks": [{ "type": "text", "text": "local noon" }]
                }),
            )
            .expect("sampled");
        server
            .handle("session/wait", &json!({ "sessionId": "local" }))
            .expect("sampled wait");
        assert_eq!(
            user_zones(&server, "local"),
            vec![sampled_process_time_zone()]
        );
    }

    #[test]
    fn changing_the_working_directory_is_visible_to_the_next_request() {
        let root = std::env::temp_dir().join(format!("girder-sdk-cwd-{}", std::process::id()));
        let child = root.join("child");
        std::fs::create_dir_all(&child).expect("dirs");
        let seen = Arc::new(CapturedRequest::new());
        let server = Server::with_provider(
            Arc::clone(&seen) as Arc<dyn crate::LlmProvider>,
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": root.display().to_string(),
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let empty = server
            .handle(
                "session/working-directory/set",
                &json!({ "sessionId": "moved", "path": "" }),
            )
            .expect_err("empty");
        assert!(empty.message.contains("must not be empty"), "{empty:?}");
        std::fs::write(root.join("note.txt"), b"x").expect("file");
        let missing = server
            .handle(
                "session/working-directory/set",
                &json!({ "sessionId": "moved", "path": "note.txt" }),
            )
            .expect_err("file");
        assert!(missing.message.contains("not a directory"), "{missing:?}");
        let rejected = drain_notifications(&receiver);
        assert!(
            rejected.iter().all(|frame| {
                frame["params"]["event"]["type"] != "workspace-root/change"
                    && frame["params"]["event"]["type"] != "user/message"
            }),
            "a rejected path must not publish a directory change: {rejected:?}"
        );
        let before = server
            .handle(
                "session/working-directory/get",
                &json!({ "sessionId": "moved" }),
            )
            .expect("before");
        let previous = before["cwd"].as_str().expect("cwd").to_owned();
        let selected = server
            .handle(
                "session/working-directory/set",
                &json!({ "sessionId": "moved", "path": "child" }),
            )
            .expect("set");
        let child_text = selected["cwd"].as_str().expect("selected").to_owned();
        assert!(child_text.ends_with("/child"), "{child_text}");
        let published = drain_notifications(&receiver);
        let root_events: Vec<_> = published
            .iter()
            .filter(|frame| {
                frame["method"] == "session.event"
                    && frame["params"]["sessionId"] == "moved"
                    && frame["params"]["event"]["type"] == "workspace-root/change"
            })
            .collect();
        assert_eq!(root_events.len(), 1, "{published:?}");
        assert_eq!(root_events[0]["params"]["event"]["cwd"], child_text);
        let notice = crate::shell::working_dir::Notice {
            previous: previous.clone(),
            directory: child_text.clone(),
            recovered: false,
        }
        .text();
        assert!(
            published.iter().any(|frame| {
                frame["method"] == "session.event"
                    && frame["params"]["sessionId"] == "moved"
                    && frame["params"]["event"]["type"] == "user/message"
                    && frame["params"]["event"]["message"]["content"]
                        .as_array()
                        .is_some_and(|blocks| {
                            blocks.iter().any(|block| {
                                block["text"]
                                    .as_str()
                                    .is_some_and(|text| text.contains(&notice))
                            })
                        })
            }),
            "the directory notice was not delivered: {published:?}"
        );
        server
            .handle(
                "session/working-directory/set",
                &json!({ "sessionId": "moved", "path": child_text }),
            )
            .expect("same");
        let repeated = drain_notifications(&receiver);
        assert!(
            repeated.iter().all(|frame| {
                frame["params"]["event"]["type"] != "workspace-root/change"
                    && frame["params"]["event"]["type"] != "user/message"
            }),
            "an unchanged directory must not publish another change: {repeated:?}"
        );
        let other = server
            .handle(
                "session/working-directory/get",
                &json!({ "sessionId": "other" }),
            )
            .expect("other");
        assert_eq!(other["cwd"], previous);
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "moved",
                    "contentBlocks": [{ "type": "text", "text": "where" }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "moved" }))
            .expect("wait");
        let notice = crate::shell::working_dir::Notice {
            previous,
            directory: child_text.clone(),
            recovered: false,
        }
        .text();
        let events = replay_log(&session_log(&server, "moved")).expect("events");
        let changes = events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    crate::SessionEvent::WorkspaceRootChange { cwd } if cwd == &child_text
                )
            })
            .count();
        assert_eq!(changes, 1);
        let texts: String = events
            .iter()
            .filter_map(|event| match event {
                crate::SessionEvent::UserMessage { message } => Some(
                    message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            crate::ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect();
        assert!(texts.contains(&notice), "{texts}");
        let request = seen.transcript.lock().expect("request").clone();
        assert!(
            request.contains(&notice),
            "the next model request must include the directory notice: {request}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn working_directory_requests_resolve_symlinks_to_real_paths() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("girder-sdk-realpath-{}", std::process::id()));
        let child = root.join("child");
        let alias = root.join("alias");
        std::fs::create_dir_all(&child).expect("dirs");
        symlink(&root, &alias).expect("alias");
        let server = Server::new();
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": alias.display().to_string(),
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");

        let initial = server
            .handle(
                "session/working-directory/get",
                &json!({ "sessionId": "realpath" }),
            )
            .expect("initial");
        assert_eq!(initial["cwd"], root.display().to_string());

        let selected = server
            .handle(
                "session/working-directory/set",
                &json!({ "sessionId": "realpath", "path": "alias/child" }),
            )
            .expect("set");
        assert_eq!(selected["cwd"], child.display().to_string());
        assert!(!selected["cwd"].as_str().unwrap_or("").contains("/alias/"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_permission_switch_reaches_the_next_model_request() {
        let seen = Arc::new(CapturedRequest::new());
        let server = Server::with_provider(
            Arc::clone(&seen) as Arc<dyn crate::LlmProvider>,
            "test-model",
        )
        .with_permission_presets(crate::credentials::permission_presets_rpc::default_catalogue());
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "perms",
                    "contentBlocks": [{ "type": "text", "text": "Keep the original task." }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "perms" }))
            .expect("first wait");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let published = |receiver: &mpsc::Receiver<String>| -> Vec<(String, String)> {
            drain_notifications(receiver)
                .into_iter()
                .filter_map(|frame| {
                    if frame["method"] != "session.event" || frame["params"]["sessionId"] != "perms"
                    {
                        return None;
                    }
                    let event = &frame["params"]["event"];
                    let kind = event["type"].as_str()?;
                    let value = match kind {
                        "permission/preset" => event["preset"].as_str()?,
                        "sandbox/mode" => event["mode"].as_str()?,
                        "approval/policy" => event["policy"].as_str()?,
                        _ => return None,
                    };
                    Some((kind.to_owned(), value.to_owned()))
                })
                .collect()
        };
        let switched = query(&server, "perms", "/permission read-only");
        assert_eq!(switched["execution"]["result"]["text"], "preset read-only");
        let notice = format!(
            "The user changed the approval policy from \"{}\" to \"{}\".",
            approval_notice_label(default_approval_policy()),
            approval_notice_label("never"),
        );
        let notices = |server: &Server| -> usize {
            replay_log(&session_log(server, "perms"))
                .expect("events")
                .into_iter()
                .filter(|event| match event {
                    crate::SessionEvent::UserMessage { message } => message.content.iter().any(
                        |block| {
                            matches!(block, crate::ContentBlock::Text { text } if text.contains(&notice))
                        },
                    ),
                    _ => false,
                })
                .count()
        };
        assert_eq!(notices(&server), 1);
        assert_eq!(
            published(&receiver),
            vec![
                ("permission/preset".to_owned(), "read-only".to_owned()),
                ("sandbox/mode".to_owned(), "read-only".to_owned()),
                ("approval/policy".to_owned(), "never".to_owned()),
            ]
        );
        query(&server, "perms", "/permission read-only");
        assert_eq!(notices(&server), 1);
        assert!(
            published(&receiver).is_empty(),
            "an unchanged preset must not publish permission events again"
        );
        let invalid = query(&server, "perms", "/permission missing-preset");
        assert_eq!(invalid["execution"]["result"]["kind"], "error");
        assert_eq!(notices(&server), 1);
        assert!(published(&receiver).is_empty(), "{invalid}");
        let untouched = query(&server, "fresh", "/permission");
        assert!(
            untouched["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("current preset workspace-write")
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "perms",
                    "contentBlocks": [{ "type": "text", "text": "Continue the original task." }]
                }),
            )
            .expect("continue");
        server
            .handle("session/wait", &json!({ "sessionId": "perms" }))
            .expect("second wait");
        let request = seen.transcript.lock().expect("transcript").clone();
        let system = seen.system.lock().expect("system").clone();
        assert!(request.contains(&notice), "{request}");
        assert!(!request.contains("/permission read-only"), "{request}");
        assert!(!request.contains("preset read-only"), "{request}");
        assert!(
            request.contains("Current DSH file policy: read-only."),
            "{request}"
        );
        assert!(
            !system.contains("Current DSH file policy: read-only."),
            "{system}"
        );
        query(&server, "perms", "/permission danger-full-access");
        assert_eq!(notices(&server), 1);
        assert_eq!(
            published(&receiver),
            vec![
                (
                    "permission/preset".to_owned(),
                    "danger-full-access".to_owned()
                ),
                ("sandbox/mode".to_owned(), "danger-full-access".to_owned()),
            ]
        );
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "perms",
                    "contentBlocks": [{ "type": "text", "text": "After full access." }]
                }),
            )
            .expect("full");
        server
            .handle("session/wait", &json!({ "sessionId": "perms" }))
            .expect("third wait");
        let request = seen.transcript.lock().expect("transcript").clone();
        let system = seen.system.lock().expect("system").clone();
        assert!(
            request.contains("Current DSH file policy: danger-full-access."),
            "{request}"
        );
        assert!(!system.contains("Current DSH file policy:"), "{system}");
        assert_eq!(notices(&server), 1);
    }

    #[test]
    fn an_armed_goal_runs_until_its_round_limit() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = Server::with_provider(
            Arc::new(RoundRecorder {
                seen: Arc::clone(&seen),
            }),
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "goal",
                    "contentBlocks": [{ "type": "text", "text": "Begin the same task." }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "goal" }))
            .expect("first wait");
        let created = query(&server, "goal", "/goal Verify the change.");
        assert_eq!(created["execution"]["result"]["kind"], "success");
        server
            .handle("session/wait", &json!({ "sessionId": "goal" }))
            .expect("goal wait");
        let calls = seen.lock().expect("calls").clone();
        let limit = crate::goal::DEFAULT_MAX_GOAL_ROUNDS;
        assert_eq!(calls.len(), usize::try_from(limit).expect("limit") + 1);
        assert!(calls[0].contains("Begin the same task."), "{calls:?}");
        assert!(calls[1].contains("<goal_round>"), "{calls:?}");
        assert!(
            calls[1].contains("Objective: \"Verify the change.\""),
            "{calls:?}"
        );
        assert!(calls[1].contains(&format!("Round: 1/{limit}")), "{calls:?}");
        assert!(
            calls
                .last()
                .expect("last")
                .contains(&format!("Round: {limit}/{limit}")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains("/goal Verify")),
            "{calls:?}"
        );
        let events = replay_log(&session_log(&server, "goal")).expect("events");
        let rounds: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                crate::SessionEvent::UserMessage { message } => match &message.source {
                    crate::session::message::MessageSource::Goal {
                        revision, round, ..
                    } => {
                        assert_eq!(*revision, 1);
                        Some(*round)
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            rounds,
            (1..=limit).collect::<Vec<_>>(),
            "each automatic round must keep its goal source"
        );
        let shown = query(&server, "goal", "/goal");
        let shown = shown["execution"]["result"]["text"].as_str().unwrap_or("");
        assert!(shown.contains("blocked"), "{shown}");
        assert!(shown.contains("round-limit"), "{shown}");
        assert!(
            shown.contains(&format!("Rounds: {limit}/{limit}")),
            "{shown}"
        );
        let other = query(&server, "other", "/goal");
        assert!(
            other["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("No goal is currently set")
        );
    }

    #[test]
    fn a_goal_query_completes_with_the_last_reply_when_the_round_limit_blocks() {
        let server = Server::with_provider(
            Arc::new(RoundRecorder {
                seen: Arc::new(Mutex::new(Vec::new())),
            }),
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let created = query(&server, "goal", "/goal Verify the change.");
        let command_id = created["execution"]["commandId"]
            .as_str()
            .expect("command id")
            .to_owned();
        assert!(
            created["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .starts_with("Goal created"),
            "{created}"
        );
        server
            .handle("session/wait", &json!({ "sessionId": "goal" }))
            .expect("goal wait");
        let frames = drain_notifications(&receiver);
        let block_at = frames.iter().position(|frame| {
            frame["method"] == "session.event"
                && frame["params"]["event"]["type"] == "goal/change"
                && frame["params"]["event"]["operation"] == "block"
                && frame["params"]["event"]["goal"]["phase"] == "blocked"
        });
        let completions: Vec<_> = frames
            .iter()
            .enumerate()
            .filter(|(_, frame)| {
                frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == command_id
            })
            .collect();
        assert_eq!(completions.len(), 1, "{frames:?}");
        let (completed_at, completed) = completions[0];
        assert!(
            block_at.is_some_and(|block_at| block_at < completed_at),
            "the query must stay open until the goal blocks: {frames:?}"
        );
        assert_eq!(completed["params"]["finishReason"], "error");
        assert_eq!(completed["params"]["finalResponse"], "round");
        assert_ne!(
            completed["params"]["finalResponse"],
            created["execution"]["result"]["text"]
        );
        assert!(frames.iter().any(|frame| {
            frame["method"] == "session.event"
                && frame["params"]["event"]["type"] == "user/message"
                && frame["params"]["event"]["message"]["source"]["kind"] == "goal"
                && frame["params"]["event"]["message"]["source"]["round"] == 1
        }));
    }

    #[test]
    fn completing_the_goal_ends_the_query_with_the_last_reply() {
        let calls = Arc::new(AtomicUsize::new(0));
        let server = Server::with_provider(
            Arc::new(CompletesGoal {
                calls: Arc::clone(&calls),
            }),
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        let (sender, receiver) = mpsc::channel();
        server.attach_notification_sink(sender);
        let created = query(&server, "goal", "/goal Verify the change.");
        let command_id = created["execution"]["commandId"]
            .as_str()
            .expect("command id")
            .to_owned();
        server
            .handle("session/wait", &json!({ "sessionId": "goal" }))
            .expect("goal wait");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let events = replay_log(&session_log(&server, "goal")).expect("events");
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    crate::SessionEvent::GoalChange { operation, .. } if operation == "complete"
                ))
                .count(),
            1
        );
        let frames = drain_notifications(&receiver);
        let completions: Vec<_> = frames
            .iter()
            .filter(|frame| {
                frame["method"] == "session.query.completed"
                    && frame["params"]["commandId"] == command_id
            })
            .collect();
        assert_eq!(completions.len(), 1, "{frames:?}");
        assert_eq!(completions[0]["params"]["finishReason"], "completed");
        assert_eq!(completions[0]["params"]["finalResponse"], "final reply");
        assert!(frames.iter().any(|frame| {
            frame["method"] == "session.event"
                && frame["params"]["event"]["type"] == "goal/change"
                && frame["params"]["event"]["operation"] == "complete"
                && frame["params"]["event"]["goal"]["phase"] == "complete"
        }));
        let shown = query(&server, "goal", "/goal");
        let shown = shown["execution"]["result"]["text"].as_str().unwrap_or("");
        assert!(shown.contains("complete"), "{shown}");
        assert!(!shown.contains("blocked"), "{shown}");
    }

    #[test]
    fn an_ordinary_prompt_cannot_arm_a_goal_from_the_model() {
        let calls = Arc::new(AtomicUsize::new(0));
        let server = Server::with_provider(
            Arc::new(AttemptsGoalCreate {
                calls: Arc::clone(&calls),
            }),
            "test-model",
        );
        server
            .handle(
                "initialize",
                &json!({
                    "cwd": "/tmp",
                    "provider": "deepseek",
                    "model": "test-model"
                }),
            )
            .expect("init");
        server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "ordinary",
                    "contentBlocks": [{ "type": "text", "text": "Do the task." }]
                }),
            )
            .expect("prompt");
        server
            .handle("session/wait", &json!({ "sessionId": "ordinary" }))
            .expect("wait");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(tool_text(&server, "ordinary").contains("direct user command"));
        let shown = query(&server, "ordinary", "/goal");
        assert!(
            shown["execution"]["result"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("No goal is currently set"),
            "{shown}"
        );
    }

    struct AttemptsGoalCreate {
        calls: Arc<AtomicUsize>,
    }

    impl crate::LlmProvider for AttemptsGoalCreate {
        fn stream(
            &self,
            _request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let mut chunks = vec![crate::StreamChunk::BlockStart {
                    index: 0,
                    block_type: if call == 0 {
                        "tool-call".to_owned()
                    } else {
                        "text".to_owned()
                    },
                }];
                if call == 0 {
                    let arguments = r#"{"objective":"not user authorized"}"#;
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("call-goal-create").expect("id"),
                        name: Some("create_goal".to_owned()),
                        arguments_delta: arguments.to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("call-goal-create").expect("id"),
                            name: "create_goal".to_owned(),
                            arguments: arguments.to_owned(),
                        },
                    });
                } else {
                    chunks.push(crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "ordinary reply".to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "ordinary reply".to_owned(),
                        },
                    });
                }
                chunks.push(crate::StreamChunk::Finish {
                    reason: if call == 0 {
                        crate::FinishReason::ToolCalls
                    } else {
                        crate::FinishReason::Stop
                    },
                });
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct CompletesGoal {
        calls: Arc<AtomicUsize>,
    }

    impl crate::LlmProvider for CompletesGoal {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let extracted_goal = request.messages.iter().rev().find_map(|msg| {
                msg.content.iter().find_map(|block| match block {
                    crate::ContentBlock::Text { text } => {
                        serde_json::from_str::<Value>(text).ok().and_then(|v| {
                            let id = v.get("goal")?.get("id")?.as_str()?.to_owned();
                            let rev = v.get("goal")?.get("revision")?.as_u64()?;
                            Some((id, rev))
                        })
                    }
                    _ => None,
                })
            });
            Box::pin(async move {
                let mut chunks = vec![crate::StreamChunk::BlockStart {
                    index: 0,
                    block_type: if call < 2 {
                        "tool-call".to_owned()
                    } else {
                        "text".to_owned()
                    },
                }];
                if call == 0 {
                    let arguments = "{}";
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("call-get-goal").expect("id"),
                        name: Some("get_goal".to_owned()),
                        arguments_delta: arguments.to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("call-get-goal").expect("id"),
                            name: "get_goal".to_owned(),
                            arguments: arguments.to_owned(),
                        },
                    });
                } else if call == 1 {
                    let (id, rev) = extracted_goal.unwrap_or_else(|| ("missing".to_owned(), 1));
                    let arguments = serde_json::json!({
                        "goal_id": id,
                        "revision": rev,
                        "action": "complete"
                    })
                    .to_string();
                    chunks.push(crate::StreamChunk::ToolCallDelta {
                        index: 0,
                        id: crate::ToolCallId::new("call-goal").expect("id"),
                        name: Some("update_goal".to_owned()),
                        arguments_delta: arguments.clone(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::ToolCall {
                            id: crate::ToolCallId::new("call-goal").expect("id"),
                            name: "update_goal".to_owned(),
                            arguments,
                        },
                    });
                } else {
                    chunks.push(crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "final reply".to_owned(),
                    });
                    chunks.push(crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "final reply".to_owned(),
                        },
                    });
                }
                chunks.push(crate::StreamChunk::Finish {
                    reason: if call < 2 {
                        crate::FinishReason::ToolCalls
                    } else {
                        crate::FinishReason::Stop
                    },
                });
                Ok(Box::pin(futures::stream::iter(chunks)) as crate::ChunkStream)
            })
        }
    }

    struct RoundRecorder {
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl crate::LlmProvider for RoundRecorder {
        fn stream(
            &self,
            request: crate::LlmRequest,
            _cancel: CancellationToken,
        ) -> crate::BoxFut<Result<crate::ChunkStream, crate::LlmError>> {
            let mut text = String::new();
            for message in &request.messages {
                for block in &message.content {
                    if let crate::ContentBlock::Text { text: block } = block {
                        text.push_str(block);
                        text.push('\n');
                    }
                }
            }
            self.seen.lock().expect("calls").push(text);
            Box::pin(async move {
                let chunks = vec![
                    crate::StreamChunk::TextDelta {
                        index: 0,
                        text: "round".to_owned(),
                    },
                    crate::StreamChunk::BlockEnd {
                        index: 0,
                        block: crate::ContentBlock::Text {
                            text: "round".to_owned(),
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
