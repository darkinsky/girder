//! The agent loop: assemble, stream, dispatch tools, repeat.
//!
//! This is the vertical slice's spine. One turn is:
//!
//! 1. Build an [`LlmRequest`] from the conversation so far plus the tool schemas.
//! 2. Stream the response, appending chunks to the session as they arrive.
//! 3. Fold the stream into an [`AssistantMessage`] and record it.
//! 4. For each tool call, run the three-waterfall pipeline and record the result.
//! 5. If any tool ran, go to 1 with the results appended; otherwise the turn ends.
//!
//! # Why the loop yields steps instead of returning a result
//!
//! A `run(prompt) -> Result<()>` would hide every intermediate state behind one future. The CLI
//! needs to print deltas as they arrive, a test needs to assert the sequences, and cancellation
//! needs to be observable at a boundary. So the loop is a [`Stream`] of [`LoopStep`]: the caller
//! drives it, sees every stage, and can stop reading at any point.
//!
//! # Cancellation
//!
//! The token is checked between steps and forwarded into the provider. A cancelled loop returns
//! [`LoopError::Cancelled`] rather than a truncated success, because "the user pressed Ctrl-C" and
//! "the model finished" must not look the same to the caller writing the session log.

use std::sync::Arc;

use futures::Stream;
use tokio_util::sync::CancellationToken;

use crate::core::events::EventBus;
use crate::core::scope::BoxFut;
use crate::core::tools::{
    PostExecuteArgs, PostToolDecision, PreToolDecision, ToolDefinition, ToolExecution,
    ToolFailureInfo, ToolPostExecute, ToolPreExecute, ToolRegistryView, ToolResult, ToolRunContext,
};
use crate::llm::{
    AssembleError, AssistantMessage, ContentBlock, FinishReason, LlmProvider, LlmRequest, Message,
    Role, StreamChunk,
};
use crate::session::{Session, SessionEvent};

/// One observable step of the loop.
#[derive(Clone, Debug)]
pub enum LoopStep {
    /// A turn began.
    TurnStarted {
        /// Turn number, starting at 1.
        turn: u64,
    },

    /// A chunk arrived from the provider.
    Chunk(StreamChunk),

    /// The assistant's message for this turn is complete.
    AssistantMessage(AssistantMessage),

    /// A tool is about to run.
    ToolStarted {
        /// Call id.
        id: String,
        /// Tool name.
        name: String,
        /// Raw argument text the model produced.
        ///
        /// Kept as text so a projection can parse it when it is JSON and still show the original
        /// string when it is not.
        arguments: String,
    },

    /// A tool finished.
    ToolFinished {
        /// Call id.
        id: String,
        /// Whether it failed.
        is_error: bool,
        /// What the tool produced.
        ///
        /// Carried here rather than left for the caller to fetch from the session: the session is the durable record,
        /// and a caller rendering a turn would have to re-read the log to show what a tool returned. A CLI that only
        /// saw `is_error` could report that a command failed without saying why, which is the half of the answer the
        /// person needs.
        content: Vec<ContentBlock>,
    },

    /// The turn ended.
    TurnEnded {
        /// Turn number.
        turn: u64,
        /// Why it stopped.
        reason: FinishReason,
    },
}

/// A failure the loop reports.
#[derive(Debug, thiserror::Error)]
pub enum LoopError {
    /// The provider failed.
    #[error(transparent)]
    Llm(#[from] crate::llm::LlmError),

    /// The response stopped arriving.
    ///
    /// Distinct from a provider error: the request was accepted and output began, so retrying the same call is a
    /// reasonable next step, and a client should see a stall rather than a timeout it cannot interpret.
    #[error("the response stopped arriving")]
    Stalled,

    /// The stream could not be assembled.
    #[error(transparent)]
    Assemble(#[from] AssembleError),

    /// The session log failed.
    #[error(transparent)]
    Session(#[from] crate::session::SessionError),

    /// The caller cancelled.
    #[error("loop cancelled")]
    Cancelled,

    /// A pre-execute layer denied the call.
    #[error("tool `{tool}` was denied: {reason}")]
    ToolDenied {
        /// Tool name.
        tool: String,
        /// Why.
        reason: String,
    },

    /// A tool failed in a way that is not a model-facing result.
    #[error(transparent)]
    Tool(#[from] crate::core::tools::ToolError),

    /// The step could not be scheduled.
    ///
    /// Distinct from [`Self::Tool`] because no tool is at fault: the deployment configured a bound
    /// that cannot schedule anything, and reporting it as a tool failure would send a reader
    /// looking at a tool that never ran. The only way to reach it today is a parallel cap of zero.
    #[error("the step could not be scheduled: {reason}")]
    Scheduling {
        /// What was wrong with the configuration.
        reason: String,
    },

    /// A `agent/pre-step` listener refused the step before it ran.
    ///
    /// Not a failure of the model or a tool: the turn closes as [`crate::session::TurnEndReason::Blocked`]
    /// and the loop does not call the provider.
    #[error("the step was blocked before it ran")]
    Blocked,

    /// Durable request-context preparation failed closed.
    ///
    /// Session-reference read/budget failures and instruction root-marker I/O refuse the step rather
    /// than sending the model a prompt that omitted the cited snapshot or the workspace rules.
    #[error("request context preparation failed: {0}")]
    Context(String),
}

/// Whether a proposed step may run.
///
/// Upstream's `PreStepDecision`. [`Self::Clear`] is the rewrite-to-empty batch: first step closes
/// as completed without a model call (DSH empty admitted batch).
#[derive(Clone, Debug, PartialEq)]
pub enum PreStepDecision {
    /// Run the step with the admitted messages.
    Enter,
    /// Run the step with a rewritten message batch. Upstream pre-step may replace `messages`.
    EnterRewritten(Vec<crate::session::message::Message>),
    /// Drop this step's newly admitted messages. On step 1 that means no model call.
    Clear,
    /// Close the turn as blocked. No model call is made for this step.
    Reject,
}

/// Arguments for `agent/pre-step`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AgentPreStepArgs {
    /// Agent the step belongs to.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Turn that would own the step.
    pub turn: u64,
    /// Step the loop is about to open.
    pub step: u64,
    /// Provider selected for the step.
    pub provider: String,
    /// Model selected for the step.
    pub model: String,
    /// Messages claimed for this step. A listener may rewrite the batch.
    #[serde(default)]
    pub messages: Vec<crate::session::message::Message>,
}

/// Waterfall that can refuse a step before it starts.
pub struct AgentPreStep;

impl crate::Waterfall for AgentPreStep {
    const NAME: &'static str = "agent/pre-step";
    type Args = AgentPreStepArgs;
    type Out = PreStepDecision;
}

/// Arguments for `agent/request`.
///
/// The prepared call. A listener may adjust `max_tokens` and `reasoning_effort`. A replacement
/// that changes `provider` or `model` is ignored: those were fixed when the step was admitted,
/// and retargeting them here would send the call somewhere the log does not name.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AgentRequestArgs {
    /// Agent making the call.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Open turn.
    pub turn: u64,
    /// Open step.
    pub step: u64,
    /// Provider the step was admitted with.
    pub provider: String,
    /// Model the step was admitted with.
    pub model: String,
    /// Output cap the loop would send.
    #[serde(rename = "maxTokens")]
    pub max_tokens: Option<u32>,
    /// Reasoning effort the loop would send.
    #[serde(rename = "reasoningEffort")]
    pub reasoning_effort: Option<String>,
}

/// The call controls `agent/request` settled on.
#[derive(Clone, Debug)]
pub struct AgentRequestConfig {
    /// Provider. Must match the admitted selection to be applied.
    pub provider: String,
    /// Model. Must match the admitted selection to be applied.
    pub model: String,
    /// Output cap.
    pub max_tokens: Option<u32>,
    /// Reasoning effort.
    pub reasoning_effort: Option<String>,
}

/// Waterfall around the model call's controls.
pub struct AgentRequest;

/// Arguments for `agent/request-error`.
///
/// Dispatched after a model call fails and before the loop either retries it or surfaces it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AgentRequestErrorArgs {
    /// Agent that made the call.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Open turn.
    pub turn: u64,
    /// Open step.
    pub step: u64,
    /// Provider the call used.
    pub provider: String,
    /// Retry code for the failure.
    pub code: String,
    /// Provider failure text.
    pub message: String,
}

/// What `agent/request-error` settled on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestErrorAction {
    /// Ask the provider for the same step again.
    Retry,
    /// Surface the provider error.
    Surface,
}

/// Waterfall around a failed model call.
pub struct AgentRequestError;

impl crate::Waterfall for AgentRequestError {
    const NAME: &'static str = "agent/request-error";
    type Args = AgentRequestErrorArgs;
    type Out = RequestErrorAction;
}

impl crate::Waterfall for AgentRequest {
    const NAME: &'static str = "agent/request";
    type Args = AgentRequestArgs;
    type Out = AgentRequestConfig;
}

/// `idle` or `running`, the only statuses upstream publishes on `agent/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRunStatus {
    /// No driver is active.
    Idle,
    /// A turn is in flight.
    Running,
}

/// Payload for `agent/status`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentStatusPayload {
    /// Session whose driver changed.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent whose driver changed.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Status just entered.
    pub status: AgentRunStatus,
}

/// Notified when an agent's driver becomes running or idle.
pub struct AgentStatusNotice;

impl crate::Event for AgentStatusNotice {
    const NAME: &'static str = "agent/status";
    type Args = AgentStatusPayload;
}

/// Payload for `agent/error`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentErrorPayload {
    /// Session the failure belongs to.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent the failure belongs to.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Turn in which it surfaced.
    pub turn: u64,
    /// Step in which it surfaced. Zero when the failure is before any step.
    pub step: u64,
    /// Caller-visible description.
    pub message: String,
}

/// Notified when a turn fails. Cancellation and a blocked step are not failures.
pub struct AgentErrorNotice;

impl crate::Event for AgentErrorNotice {
    const NAME: &'static str = "agent/error";
    type Args = AgentErrorPayload;
}

/// Arguments for `agent/created`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentCreatedArgs {
    /// Session the new agent serves.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that was created. This runtime uses the session id.
    #[serde(rename = "agentId")]
    pub agent_id: String,
}

/// Awaited when an agent is created, before its first turn starts.
pub struct AgentCreated;

impl crate::Serial for AgentCreated {
    const NAME: &'static str = "agent/created";
    type Args = AgentCreatedArgs;
    type Out = ();
}

/// Arguments for `agent/turn-stopping`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentTurnStoppingArgs {
    /// Session whose turn is stopping.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent whose turn is stopping.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Turn that is stopping.
    pub turn: u64,
}

/// Awaited when a turn is about to stop, before the runtime publishes the end.
pub struct AgentTurnStopping;

impl crate::Serial for AgentTurnStopping {
    const NAME: &'static str = "agent/turn-stopping";
    type Args = AgentTurnStoppingArgs;
    /// `Some(true)` steers the driver to continue the turn.
    type Out = bool;
}

/// Arguments for `session/flush`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionFlushArgs {
    /// Session whose log was just flushed.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that flushed it.
    #[serde(rename = "agentId")]
    pub agent_id: String,
}

/// Arguments for `system-prompt/assemble`.
///
/// Listeners rewrite sections, contexts, and variables. The loop renders the returned presentation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SystemPromptAssembleArgs {
    /// Agent the prompt is being built for.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Uninterpolated sections. A listener may rewrite, drop, or add entries.
    pub sections: Vec<crate::core::system_prompt::AssembledSection>,
    /// Uninterpolated contexts.
    pub contexts: Vec<crate::core::system_prompt::AssembledContext>,
    /// Prompt variables visible to interpolation.
    pub variables: std::collections::BTreeMap<String, Option<String>>,
}

/// Waterfall around the section presentation, not the concatenated prompt.
pub struct SystemPromptAssemble;

impl crate::Waterfall for SystemPromptAssemble {
    const NAME: &'static str = "system-prompt/assemble";
    type Args = SystemPromptAssembleArgs;
    type Out = SystemPromptAssembleArgs;
}

/// Awaited after a session log flush succeeds.
pub struct SessionFlush;

impl crate::Parallel for SessionFlush {
    const NAME: &'static str = "session/flush";
    type Args = SessionFlushArgs;
}

/// Payload for one completed tool dispatch.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ToolResultArgs {
    /// Session that ran the tool.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that ran the tool.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Provider call id.
    pub id: String,
    /// Whether the tool returned an error.
    #[serde(rename = "isError")]
    pub is_error: bool,
    /// Returned content.
    pub content: Vec<ContentBlock>,
}

/// Notified after a tool dispatch has completed.
pub struct ToolResultNotice;

impl crate::Event for ToolResultNotice {
    const NAME: &'static str = "tools/result";
    type Args = ToolResultArgs;
}

/// Payload for a subagent lifecycle transition.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubagentLifecycleArgs {
    /// Child session id.
    #[serde(rename = "childSessionId")]
    pub child_session_id: String,
    /// Parent session that started the child, when this process knows it.
    #[serde(
        default,
        rename = "parentSessionId",
        skip_serializing_if = "Option::is_none"
    )]
    pub parent_session_id: Option<String>,
    /// `ok` or `error` when the child has finished. Absent on start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Provider stop reason: `completed`, `aborted`, or `error`. Absent on start.
    #[serde(
        default,
        rename = "stopReason",
        skip_serializing_if = "Option::is_none"
    )]
    pub stop_reason: Option<String>,
    /// Provider route that ran the child, when the parent turn named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The child's final non-empty assistant output, when one was observed.
    #[serde(
        default,
        rename = "lastAssistantMessage",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_assistant_message: Option<Vec<crate::ContentBlock>>,
}

/// Notified when a child enters the running registry.
pub struct SubagentStart;

impl crate::Event for SubagentStart {
    const NAME: &'static str = "subagent/start";
    type Args = SubagentLifecycleArgs;
}

/// Notified when a child leaves the running registry.
pub struct SubagentEnd;

impl crate::Event for SubagentEnd {
    const NAME: &'static str = "subagent/end";
    type Args = SubagentLifecycleArgs;
}

/// Arguments for one assistant text delta.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentAssistantStreamArgs {
    /// Session the text belongs to.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that produced it.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// Turn the delta belongs to.
    pub turn: u64,
    /// The text just produced.
    pub text: String,
}

/// Notified for each assistant text delta.
pub struct AgentAssistantStream;

impl crate::Event for AgentAssistantStream {
    const NAME: &'static str = "agent/assistant-stream";
    type Args = AgentAssistantStreamArgs;
}

/// Arguments for `agent/disposed`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentDisposedArgs {
    /// Session the agent served.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that stopped.
    #[serde(rename = "agentId")]
    pub agent_id: String,
}

/// Notified when a running agent is reaped.
pub struct AgentDisposed;

impl crate::Event for AgentDisposed {
    const NAME: &'static str = "agent/disposed";
    type Args = AgentDisposedArgs;
}

/// Arguments for an inbox change.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentInboxArgs {
    /// Session whose inbox changed.
    #[serde(rename = "sessionId")]
    pub session_id: String,
    /// Agent that owns the inbox.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// `next-turn` or `next-step`.
    pub target: String,
    /// How many messages this change moved.
    pub count: u64,
}

/// Notified when messages are queued.
pub struct AgentInboxInserted;

impl crate::Event for AgentInboxInserted {
    const NAME: &'static str = "agent/inbox/inserted";
    type Args = AgentInboxArgs;
}

/// Notified when the loop takes queued messages.
pub struct AgentInboxClaimed;

impl crate::Event for AgentInboxClaimed {
    const NAME: &'static str = "agent/inbox/claimed";
    type Args = AgentInboxArgs;
}

/// Notified when queued messages are removed without being run.
pub struct AgentInboxDiscarded;

impl crate::Event for AgentInboxDiscarded {
    const NAME: &'static str = "agent/inbox/discarded";
    type Args = AgentInboxArgs;
}

/// Emits one agent notice inside that agent's scope.
pub fn emit_agent<E: crate::Event>(
    bus: &crate::core::events::EventBus,
    agent_id: &str,
    args: E::Args,
) {
    bus.emit_scoped::<E>(crate::core::events::agent_scope(agent_id), args);
}

async fn notify_session_flush(context: &LoopContext) {
    let id = context.agent_id.as_str().to_owned();
    let scope = crate::core::events::agent_scope(&id);
    let _ = context
        .bus
        .parallel_scoped::<SessionFlush>(
            scope,
            SessionFlushArgs {
                session_id: id.clone(),
                agent_id: id,
            },
        )
        .await;
}

/// How long to wait for the next chunk before calling the stream stalled.
///
/// A free function because `turn_stream` was at the length the linter enforces, and because the arithmetic is the
/// interesting part: before the first chunk the budget is the queue budget minus what has already elapsed, and after it
/// the budget is the idle budget reset by every chunk.
fn next_wait(
    policy: &crate::llm::stream_stall::Policy,
    stall: &crate::llm::stream_stall::Detector,
) -> std::time::Duration {
    let ms = match policy.check(stall, girder_core::now_millis()) {
        crate::llm::stream_stall::Health::Flowing => policy.idle_ms,
        crate::llm::stream_stall::Health::WaitingForFirst { elapsed_ms } => {
            policy.first_chunk_ms.saturating_sub(elapsed_ms)
        }
        crate::llm::stream_stall::Health::Stalled { .. } => 0,
    };
    std::time::Duration::from_millis(ms.max(1))
}

/// How long a response may take to produce its first chunk.
///
/// Generous, because a queue is not a fault: a large request can sit behind other work for a while and the model has not
/// started failing, it has not started.
const FIRST_CHUNK_MS: u64 = 120_000;

/// How long a response may go silent once it has started.
///
/// Tighter, because after the first chunk the connection is established and the model is producing: silence here means
/// something broke, and waiting two minutes to say so wastes the turn.
const IDLE_MS: u64 = 30_000;

/// Persona and identity flags from a bundle's `system-prompt` row.
///
/// `persona_prefix: None` keeps the coding-agent sentence the headless, ACP, SDK, and web overlays
/// all use. sdk-minimal sets the other sentence and turns the two include flags off.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptPolicy {
    /// Deployment persona. `None` selects the coding-agent sentence.
    pub persona_prefix: Option<String>,
    /// Whether `harness:identity` stays in the prompt.
    pub include_harness_identity: bool,
    /// Whether cwd, sandbox, and approval reminders are registered.
    pub include_runtime_context: bool,
}

impl Default for PromptPolicy {
    fn default() -> Self {
        Self {
            persona_prefix: None,
            include_harness_identity: true,
            include_runtime_context: true,
        }
    }
}

impl PromptPolicy {
    /// sdk-minimal's standalone prompt: no harness identity, no runtime reminder.
    #[must_use]
    pub fn sdk_minimal(persona: impl Into<String>) -> Self {
        Self {
            persona_prefix: Some(persona.into()),
            include_harness_identity: false,
            include_runtime_context: false,
        }
    }
}

/// What the loop needs to run.
///
/// Injected as a struct rather than resolved from the registry per call, so a test can build one
/// with fakes and no registry at all.
pub struct LoopContext {
    /// The provider.
    pub provider: Arc<dyn LlmProvider>,
    /// The tool registry.
    pub tools: Arc<dyn ToolRegistryView>,
    /// The session log.
    pub session: Arc<dyn Session>,
    /// The event bus, for the three tool waterfalls.
    pub bus: Arc<EventBus>,
    /// Policy that may retry a failed model call through `agent/request-error`.
    ///
    /// `None` keeps the historical one-attempt call. A deployment that sets it records each
    /// scheduled retry with `llm/retry` before waiting.
    pub request_retry: Option<crate::llm::retry::RetryPolicy>,
    /// Model id to request.
    ///
    /// Kept alongside the agent rather than read from it on each step: a step must use one selection,
    /// and re-resolving mid-step would let a concurrent model switch change a request that has
    /// already started.
    pub model: String,
    /// Whether the route accepts image input.
    ///
    /// Read from the route's declared modalities at construction rather than assumed: a text-only
    /// model handed an image does not fail, it silently ignores the block, and then answers a
    /// question about what it never saw. `content_projection_gap` replaces the image with a
    /// sentence saying it was omitted and why, which is the only honest option.
    pub accepts_images: bool,

    /// Finish that decides this turn's durable `turn/end`.
    ///
    /// `Length` sticks: a later step that stops normally must not downgrade a turn that already
    /// hit the output ceiling. Cleared at the start of each turn.
    turn_finish: std::sync::Mutex<Option<FinishReason>>,
    /// Step the loop has proposed, so `agent/error` can name where a failure surfaced.
    current_step: std::sync::atomic::AtomicU64,

    /// Where an oversized tool result is saved.
    ///
    /// `None` means this deployment has no spill storage, and an oversized result is returned as it is. That is the
    /// honest behaviour: truncating it would lose output the model could have read, and refusing to return anything
    /// would lose it entirely.
    pub spill: Option<Arc<dyn crate::spill::Store>>,
    /// How many parallel-safe calls of one step may be in flight at once.
    ///
    /// Upstream's `maxParallelToolCalls` (`core/agent-loop/src/index.ts:251-257`, default
    /// `DEFAULT_MAX_PARALLEL_TOOL_CALLS` = 10). `1` makes every step serial, which is what this
    /// build did before any tool could declare itself safe to overlap, so a deployment that wants
    /// the old behaviour back has one number to set rather than a rebuild.
    ///
    /// Read once per group rather than per call: a step must schedule against one bound, and a
    /// value that changed mid-group would make the pool's own size the thing that decides what runs.
    pub max_parallel_tool_calls: usize,

    /// How many bytes a tool result may carry before it is spilled.
    pub spill_limit: usize,

    /// Sessions `exit_plan_mode` can write, when this deployment registered the tool.
    pub plan_sessions: Option<std::sync::Arc<crate::core::plan_mode::PlanSessions>>,

    /// Sessions the team task tools write, when this deployment registered them.
    pub team_sessions: Option<std::sync::Arc<crate::team::tools::TeamSessions>>,

    /// Messages the child already knows, for a fork of a parent conversation.
    ///
    /// Empty for a normal turn, which reads its own log. A fork does not replay the child's empty
    /// session; it starts from the parent's completed turns.
    pub prior_messages: Vec<Message>,

    /// The table a server publishes this turn into, so a tool can find the conversation it belongs to.
    ///
    /// A one-shot prompt captures its context when the tool is built. A server builds the tool once
    /// and starts many turns, so the tool looks the turn up here instead.
    pub live_parents: Option<Arc<LiveParents>>,

    /// The consecutive identical tool calls of this conversation.
    pub repeat_chain: std::sync::Mutex<crate::core::repeat_reminder::Chain>,

    /// Persona, harness identity, and runtime-context flags.
    pub prompt_policy: PromptPolicy,

    /// Whether the opening message should be sent to the model for a title.
    ///
    /// Off unless a deployment asks: a test that records a prompt should not start a second model
    /// call, and a build with no provider still has the fallback title.
    pub refine_titles: bool,

    /// The rules that turn a call into allow, deny or ask.
    ///
    /// `None` allows everything: the absence of a policy is not a policy.
    pub approval_rules: Option<Arc<crate::interaction::approval_rules::Rules>>,

    /// The approver a hook's `Ask` is resolved through.
    ///
    /// `None` refuses an `Ask` rather than running it: a call that was supposed to be checked and was not is worse than
    /// a call that did not happen.
    pub approver: Option<Arc<dyn crate::interaction::approval::Approver>>,

    /// Sessions currently waiting for a human approval.
    ///
    /// This is separate from the approver because an approver is allowed to be a deployment-wide
    /// service. The session state endpoint still needs a per-session answer while a tool is paused.
    pub pending_approvals: Option<Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>>,

    /// Wakes passive observers when an approval starts or finishes.
    pub activity: Option<Arc<tokio::sync::Notify>>,

    /// The sandbox and approval knobs this turn enforces.
    ///
    /// `None` leaves each tool on its own default, which is how the unit tests run. A deployment sets
    /// it from the sandbox mode so a read-only turn cannot write and a full-access turn can leave the
    /// workspace.
    pub permissions: Option<Arc<crate::credentials::permissions::State>>,

    /// The sandbox mode the session log named, when it named one.
    ///
    /// Distinct from [`Self::permissions`]: those knobs also carry the deployment default, and a tool
    /// registered before the session switched still has that default baked into its path policy.
    /// `bash` uses this field to replace that baked mode. `None` means the log never switched, so the
    /// tool keeps the policy it was built with.
    pub session_sandbox: Option<crate::shell::SandboxMode>,

    /// The session directory `working_directory` reads and the next tool call starts from.
    ///
    /// Shared with the tool: the loop snapshots it at the start of a call, and the tool commits
    /// into the same value, so a later call sees the directory the model just entered.
    pub working_directory:
        Option<Arc<tokio::sync::Mutex<crate::shell::working_dir::WorkingDirectory>>>,

    /// How the history is compacted when it outgrows the context.
    ///
    /// `None` keeps everything: a deployment that has not decided what to drop should not have a default decide for
    /// it, and the failure mode of dropping the wrong messages is a model that has forgotten what it was doing.
    pub compaction: Option<crate::compaction::hook::CompactionPolicy>,

    /// The agent this loop runs for.
    ///
    /// The single source of truth for cancellation, model selection, and pending input. The loop
    /// holds it rather than duplicating those three as its own fields, because two copies of the same
    /// state is how a cancel that the UI sees and the loop does not becomes possible.
    pub agent: Option<Arc<crate::core::agent::Agent>>,

    /// The goal this loop advances, when one is attached.
    ///
    /// Separate from the agent because a goal is a *session* concept, not an agent one: a resumed
    /// session restores its goal before it has an agent, and a loop may run with no goal at all.
    pub goal: Option<Arc<std::sync::Mutex<crate::goal::GoalState>>>,
    /// Which agent this loop runs for.
    pub agent_id: crate::util::brand::AgentId,
    /// Maximum turns before the loop stops on its own.
    pub max_turns: u32,
    /// How far this agent is from the root, for delegation budgeting.
    pub depth: crate::subagent::Depth,
    /// How many nested delegations this agent may make.
    pub max_depth: u32,
    /// The provider/model routes a subagent may be given.
    ///
    /// Empty means "any route the parent uses", which is this build's behaviour when nothing is
    /// configured: a child that inherits its parent's model needs no allowlist. A non-empty list is
    /// the deployment's statement of which routes delegation may target, validated at startup by
    /// `crate::subagent::subagent_final::assert_allowed_routes` so a malformed entry fails the boot rather than a
    /// delegation.
    pub subagent_models: Vec<crate::subagent::subagent_final::AllowedModelRoute>,
    /// Counter for minting message ids.
    ///
    /// A message id must be unique within a session, and a loop-local counter is enough: two loops
    /// never write to one session, because the runtime refuses a concurrent prompt.
    pub message_counter: Arc<std::sync::atomic::AtomicU64>,

    /// Whether the loop writes the prompt as a user message.
    ///
    /// True for a direct caller that owns the conversation (the CLI). False when the caller already
    /// recorded it — the RPC runtime writes the prompt before spawning, so that it is durable even
    /// if the model never answers, and a second write would put the same message in the log twice.
    pub record_prompt: bool,

    /// The turn number this run starts at.
    ///
    /// A second prompt in one conversation is turn two, and the log has to say so. Starting every run at one meant a
    /// conversation with three prompts held three `turn/start turn=1` records -- the client was told "turn 2" and the log
    /// disagreed, so the timeline showed one turn three times.
    pub first_turn: u64,

    /// The largest context the model accepts, when the deployment knows it.
    ///
    /// `None` means nobody stated one, and the loop does not guess: a budget check against an invented window would
    /// refuse requests the model would have accepted, which is worse than letting the provider be the authority.
    pub context_window: Option<u64>,

    /// How many output tokens the model will be asked for, which is subtracted from the window before the input is
    /// measured. A request that fills the window leaves nothing to answer with.
    pub max_output_tokens: Option<u32>,

    /// Reasoning effort for the next request when no agent selection overrides it.
    ///
    /// `None` leaves the request without an effort. The loop does not pick a default.
    pub reasoning_effort: Option<String>,

    /// Canonical zone recorded on this prompt's user message. Native commands leave it empty.
    pub client_time_zone: Option<String>,

    /// Source written for this turn's opening message. Absent means a person prompted it.
    pub opening_source: Option<crate::session::message::MessageSource>,

    /// The route name for `provider` on recorded messages and provider routing.
    pub provider_name: Option<String>,

    /// Model/provider catalog used to look up per-model limits and modalities across switches.
    pub routes: Option<Arc<crate::llm::providers::RouteRegistry>>,

    /// Optional attachment store used to resolve uploaded file handles on model requests.
    pub attachments: Option<Arc<crate::attachment::FileStore>>,

    /// Optional staged upload registry used to retire prompt upload receipts when queued prompts land.
    pub staged_uploads: Option<Arc<crate::attachment::StagedUploadRegistry>>,

    /// Per-route `LlmProvider` instances for routing mid-session switches across mounted providers.
    pub route_providers: std::collections::BTreeMap<String, Arc<dyn LlmProvider>>,

    /// Last runtime-context snapshot admitted into this agent's transcript.
    ///
    /// A later step with the same sections does not insert another reminder. The state is per
    /// context: a new turn restores it from messages already in the transcript.
    runtime_context: std::sync::Mutex<crate::core::runtime_context::RuntimeContextProjection>,

    /// Last system-prompt sections admitted into this session log, for `system_updates` diffing.
    committed_sections: std::sync::Mutex<crate::core::system_prompt::CommittedSections>,

    /// Host stand-in for the Cordis system-prompt scope chain. A nearer registration wins.
    pub prompt_scope:
        Option<std::sync::Arc<std::sync::Mutex<crate::core::system_prompt::ScopedRegistry>>>,

    /// Whether workspace instructions are loaded as a durable baseline. Default on, matching `dsh-base`.
    ///
    /// Discovery still requires a session working directory: tests that never set one do not pick up
    /// instruction files from the process cwd.
    pub inject_instructions: bool,

    /// Whether time-context durable readings are injected. Opt-in; production paths enable it.
    pub inject_time_context: bool,

    /// Whether tmux-context is injected on the first step of a turn. Opt-in.
    pub inject_tmux_context: bool,

    /// Instruction discovery and budget limits.
    pub instruction_limits: crate::context::instructions::InstructionLimits,

    /// Catalog used to read cited sessions and candidate titles. Absent fails closed when a mention exists.
    pub session_catalog: Option<Arc<dyn crate::api::remote::SessionCatalog>>,

    /// Implementation checkout named by harness-dev-context runtime context, when known.
    pub harness_checkout: Option<String>,

    /// Web GUI URL named by harness-dev-context runtime context, when known.
    pub web_gui_url: Option<String>,

    /// Paths touched by successful `read`/`write`/`edit` since the last instruction refresh.
    pub instruction_touches: std::sync::Mutex<Vec<String>>,

    /// Per-session instruction metadata cache. Instruction prose is not retained.
    pub instruction_versions:
        std::sync::Mutex<crate::context::instructions::InstructionVersionCache>,

    /// Baseline scopes omitted from the last rendered baseline.
    pub instruction_excluded_scopes: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl LoopContext {
    /// Declares whether the route accepts image input.
    ///
    /// Defaults to `false`, which is the safe direction: a text-only route given an image drops it
    /// silently, so assuming the capability is the error that cannot be noticed.
    #[must_use]
    pub fn with_images(mut self, accepts: bool) -> Self {
        self.accepts_images = accepts;
        self
    }

    /// Sets how many parallel-safe calls may be in flight at once.
    ///
    /// Zero is refused by [`crate::core::ask::resolve_max_parallel`] at scheduling time rather than
    /// here, so one rule covers both this field and a per-step override: a cap of zero would start
    /// nothing, and the model would get no results for calls it made.
    #[must_use]
    pub fn with_max_parallel_tool_calls(mut self, calls: usize) -> Self {
        self.max_parallel_tool_calls = calls;
        self
    }

    /// Builds a context.
    #[must_use]
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        tools: Arc<dyn ToolRegistryView>,
        session: Arc<dyn Session>,
        bus: Arc<EventBus>,
        model: impl Into<String>,
        agent_id: crate::util::brand::AgentId,
    ) -> Self {
        crate::compaction::basic::ensure_summary_image_offload(&bus);
        Self {
            provider,
            tools,
            session,
            bus,
            request_retry: None,
            model: model.into(),
            accepts_images: false,
            agent: None,
            goal: None,
            agent_id,
            max_turns: 16,
            depth: crate::subagent::Depth::root(),
            max_depth: 2,
            subagent_models: Vec::new(),
            message_counter: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            record_prompt: true,
            first_turn: 1,
            turn_finish: std::sync::Mutex::new(None),
            current_step: std::sync::atomic::AtomicU64::new(0),
            spill: None,
            max_parallel_tool_calls: crate::core::ask::DEFAULT_MAX_PARALLEL,
            spill_limit: crate::spill::DEFAULT_SPILL_LIMIT,
            plan_sessions: None,
            team_sessions: None,
            prior_messages: Vec::new(),
            live_parents: None,
            repeat_chain: std::sync::Mutex::new(crate::core::repeat_reminder::Chain::new()),
            prompt_policy: PromptPolicy::default(),
            refine_titles: false,
            approver: None,
            pending_approvals: None,
            activity: None,
            permissions: None,
            session_sandbox: None,
            working_directory: None,
            approval_rules: None,
            compaction: None,
            context_window: None,
            max_output_tokens: None,
            reasoning_effort: None,
            client_time_zone: None,
            opening_source: None,
            provider_name: None,
            attachments: None,
            staged_uploads: None,
            routes: None,
            route_providers: std::collections::BTreeMap::new(),
            runtime_context: std::sync::Mutex::new(
                crate::core::runtime_context::RuntimeContextProjection::new(),
            ),
            committed_sections: std::sync::Mutex::new(
                crate::core::system_prompt::CommittedSections::default(),
            ),
            prompt_scope: None,
            inject_instructions: true,
            inject_time_context: false,
            inject_tmux_context: false,
            instruction_limits: crate::context::instructions::InstructionLimits::default(),
            session_catalog: None,
            harness_checkout: None,
            web_gui_url: None,
            instruction_touches: std::sync::Mutex::new(Vec::new()),
            instruction_versions: std::sync::Mutex::new(std::collections::HashMap::new()),
            instruction_excluded_scopes: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    /// Enables the Host request-context plugins a production deployment mounts.
    ///
    /// Time-context is opt-in upstream and stays off in [`Self::new`] so unit tests do not grow an
    /// extra durable reading. Tmux stays off unless `GIRDER_TMUX_CONTEXT=1`. Harness-dev values come
    /// from the environment when the host knows them.
    pub fn enable_host_context(&mut self) {
        self.inject_instructions = true;
        self.inject_time_context = true;
        self.inject_tmux_context =
            std::env::var("GIRDER_TMUX_CONTEXT").ok().as_deref() == Some("1");
        if self.harness_checkout.is_none() {
            self.harness_checkout = harness_checkout_from_env();
        }
        if self.web_gui_url.is_none() {
            self.web_gui_url = std::env::var("GIRDER_WEB_URL")
                .ok()
                .filter(|value| !value.is_empty())
                .or_else(|| {
                    std::env::var("DSH_WEB_URL")
                        .ok()
                        .filter(|value| !value.is_empty())
                });
        }
    }

    /// Applies a policy to every call before it runs.
    ///
    /// Takes the rules rather than building them: which calls need a person is the deployment's decision, and this layer
    /// only knows how to carry it out.
    #[must_use]
    pub fn with_approval_rules(mut self, rules: crate::interaction::approval_rules::Rules) -> Self {
        self.approval_rules = Some(Arc::new(rules));
        self
    }

    /// Sets the approver an `Ask` is resolved through.
    #[must_use]
    pub fn with_approver(
        mut self,
        approver: Arc<dyn crate::interaction::approval::Approver>,
    ) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Tells the loop what the model accepts, so an over-window request is refused before it is sent.
    ///
    /// Both numbers come from the deployment because only it knows which model it is talking to: a provider whose
    /// catalogue states a window has one, and a provider that states nothing leaves both unset and the check skipped.
    #[must_use]
    pub fn with_window(
        mut self,
        context_window: Option<u64>,
        max_output_tokens: Option<u32>,
    ) -> Self {
        self.context_window = context_window;
        self.max_output_tokens = max_output_tokens;
        self
    }

    /// Attaches the goal this loop advances.
    ///
    /// An armed goal makes the loop keep going after a turn that would otherwise end, which is the
    /// whole point of a goal: the user asked for an outcome, not for one answer.
    #[must_use]
    pub fn with_goal(self, goal: Arc<std::sync::Mutex<crate::goal::GoalState>>) -> Self {
        Self {
            goal: Some(goal),
            ..self
        }
    }

    /// Attaches the agent this loop runs for.
    ///
    /// When attached, the loop cancels through it and records the model it used, so a caller's
    /// selection and cancellation reach the loop instead of living in a second copy.
    #[must_use]
    pub fn with_agent(mut self, agent: Arc<crate::core::agent::Agent>) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Sets the delegation depth and ceiling.
    #[must_use]
    pub fn with_depth(mut self, depth: crate::subagent::Depth, max_depth: u32) -> Self {
        self.depth = depth;
        self.max_depth = max_depth;
        self
    }
}

/// Saves an oversized tool result and returns the locator that replaces it.
///
/// Both halves are needed: the text is written to the store so it is still readable, and the model is told where it
/// went with a hint about how to read it. Replacing without saving would lose the output; saving without replacing
/// would put the output in the context window anyway.
async fn spill_if_needed(context: &LoopContext, blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let Some(store) = &context.spill else {
        return blocks;
    };

    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();

    let (action, _reason) = crate::spill::policy::decide(
        crate::spill::policy::Context {
            bytes: text.len(),
            truncated: false,
        },
        context.spill_limit,
    );
    if !action.should_spill() {
        return blocks;
    }

    let Some(request) = crate::spill::SaveRequest::new(text, "tool-output") else {
        return blocks;
    };
    let Ok(reference) = store.save(request).await else {
        // A store that fails leaves the output in place: losing it would be worse than a large result.
        return blocks;
    };
    vec![ContentBlock::Text {
        text: reference.to_text(),
    }]
}

/// Drops the history's old middle when the policy says it has outgrown the context.
///
/// The policy reads `crate::session::message::Message`, the recorded form a session stores, while this loop keeps `crate::llm::Message`, the
/// wire form a provider receives. The two differ by an id and a source, neither of which affects which messages belong
/// together, so the adapter maps only those two fields and the decision transfers by position. Applying the plan to the
/// recorded form would be wrong: the loop needs the wire form, and rebuilding it from recorded messages would drop the
/// tool-call ids a provider matches results against.
///
/// The kept selection is not a summary: this layer has no model to summarise with and no tokenizer to measure the
/// result, so it removes messages and leaves the rest untouched. That is the honest operation — a summary produced
/// without a model would be a fabrication, and one produced with a model would need a second call the caller did not
/// ask for.
///
/// A refusal leaves the history alone. Compacting into an illegal shape (a tool call without its result) would make
/// every subsequent request fail, which is worse than a long context.
/// Rebuilds the per-tool tracker when `tools.maxCalls` changed since the last call.
///
/// A missing key keeps the unlimited tracker. Replacing the tracker drops the counts so far, which
/// is the cost of picking up a new ceiling mid-turn: keeping the old counts under a new number
/// would refuse a call the new ceiling still allows, or allow one it no longer does.
fn reset_repeat(context: &LoopContext) {
    context
        .repeat_chain
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .reset();
}

fn note_repeat(context: &LoopContext, name: &str, arguments: &str) -> Option<String> {
    context
        .repeat_chain
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .observe(name, arguments)
}

/// Compacts before a step when the mounted policy says the history is too large.
///
/// Token pressure (`CompactionPolicy::token_pressure`) measures the request envelope against the
/// active window. A message-count or byte policy is the `GIRDER_COMPACT_AFTER` override. A summary
/// that fails leaves the messages unreplaced: the turn continues, and `compaction/end` carries the
/// error. This is upstream's pre-step listener, which logs the failure and does not fail the turn.
async fn compact_history(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cancel: CancellationToken,
    turn: u64,
) {
    let Some(policy) = context.compaction.clone() else {
        return;
    };
    let mode = if policy.is_token_pressure() {
        crate::compaction::basic::CompactMode::Pressure
    } else {
        crate::compaction::basic::CompactMode::Messages(policy)
    };
    let selection = active_selection(context);
    let (window, reserved) = pressure_budget(context, &selection);
    let _ = compact_with_mode(
        context,
        messages,
        cancel,
        Some(turn),
        mode,
        false,
        window,
        reserved,
        None,
    )
    .await;
}

/// Prices the window the next request will use.
fn pressure_budget(
    context: &LoopContext,
    selection: &crate::core::agent::ModelSelection,
) -> (Option<u64>, u64) {
    let (window, max_out, _) = active_limits(context, selection);
    (window, u64::from(max_out.unwrap_or(0)))
}

/// One automatic compaction. `summary_route` overrides the model that writes the checkpoint.
///
/// Model switch passes the previous answered route and `require_below`. Overflow passes
/// [`CompactMode::Overflow`]. The returned status is how the caller decides whether to retry.
async fn compact_with_mode(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cancel: CancellationToken,
    turn: Option<u64>,
    mode: crate::compaction::basic::CompactMode,
    require_below: bool,
    window: Option<u64>,
    reserved: u64,
    summary_route: Option<(String, String)>,
) -> crate::compaction::basic::CompactStatus {
    let events = context.session.replay().await.unwrap_or_default();
    let (provider_name, model) = summary_route.unwrap_or_else(|| {
        crate::compaction::basic::answered_route(&events).unwrap_or_else(|| {
            (
                context
                    .provider_name
                    .clone()
                    .unwrap_or_else(|| context.model.clone()),
                context.model.clone(),
            )
        })
    });
    let provider = context
        .route_providers
        .get(&provider_name)
        .cloned()
        .unwrap_or_else(|| Arc::clone(&context.provider));
    let env = crate::compaction::basic::CompactEnv {
        session: context.session.as_ref(),
        session_handle: Some(Arc::clone(&context.session)),
        bus: Some(Arc::clone(&context.bus)),
        scope: Some(crate::core::events::agent_scope(context.agent_id.as_str())),
        provider,
        provider_name: provider_name.clone(),
        model: model.clone(),
        tools: context.tools.schemas_for(context.agent_id.as_str()),
        system_prompt: messages
            .iter()
            .find(|message| message.role == Role::System)
            .and_then(|message| {
                let text = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                (!text.is_empty()).then_some(text)
            })
            .or_else(|| crate::compaction::basic::latest_system_prompt(&events)),
        tool_update: context.routes.as_ref().and_then(|routes| {
            routes
                .resolve(&provider_name, Some(&model))
                .ok()
                .and_then(|(_route, info)| info.tool_update)
        }),
        cancel,
        turn,
        window,
        reserved_completion: reserved,
        mode,
        require_below,
    };
    crate::compaction::basic::compact_messages(env, messages).await
}

/// Before the new route is accepted, compact with the model that already answered.
///
/// Upstream `agent/request` prepend: the proposed window is what is measured, and the previous
/// answered route writes the summary. Failure keeps the previous selection and surfaces
/// `MODEL_SWITCH_COMPACTION_FAILED`.
async fn ensure_model_switch(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    selection: &crate::core::agent::ModelSelection,
    turn: u64,
    cancel: &CancellationToken,
) -> Result<(), LoopError> {
    if context.compaction.is_none() {
        return Ok(());
    }
    let events = context.session.replay().await.unwrap_or_default();
    let Some((previous_provider, previous_model)) =
        crate::compaction::basic::previous_route(&events)
    else {
        return Ok(());
    };
    if selection.provider.is_empty()
        || selection.model.is_empty()
        || (selection.provider == previous_provider && selection.model == previous_model)
    {
        return Ok(());
    }
    let (window, reserved) = pressure_budget(context, selection);
    let Some(window) = window else {
        return Err(model_switch_error(
            selection,
            "compaction-basic: no context capacity; configure contextWindow",
        ));
    };
    let summary_route = crate::compaction::basic::answered_route(&events)
        .unwrap_or_else(|| (previous_provider.clone(), previous_model.clone()));
    let status = compact_with_mode(
        context,
        messages,
        cancel.clone(),
        Some(turn),
        crate::compaction::basic::CompactMode::Pressure,
        true,
        Some(window),
        reserved,
        Some(summary_route),
    )
    .await;
    if let crate::compaction::basic::CompactKind::Stopped { error } = status.kind {
        preserve_previous_route(context, &previous_provider, &previous_model);
        return Err(model_switch_error(selection, &error));
    }
    Ok(())
}

fn preserve_previous_route(context: &LoopContext, provider: &str, model: &str) {
    let Some(agent) = &context.agent else {
        return;
    };
    let _ = agent.select_model(crate::core::agent::ModelSelection::new(provider, model));
}

fn model_switch_error(selection: &crate::core::agent::ModelSelection, message: &str) -> LoopError {
    LoopError::Llm(crate::llm::LlmError::ModelSwitchCompactionFailed {
        provider: selection.provider.clone(),
        model: selection.model.clone(),
        message: message.to_owned(),
    })
}

/// Builds and records a goal-continuation prompt, when the goal says to keep going.
///
/// A separate function for two reasons: `run` was long enough to hide the order in which it decides
/// to continue, and the guard-taking must not sit across an `await` — a `std` mutex guard is not
/// `Send`, so holding one would make the whole stream un-spawnable. Deciding here and awaiting after
/// keeps both properties.
async fn goal_continuation(
    context: &Arc<LoopContext>,
    turn: u64,
) -> Option<crate::session::message::Message> {
    let goal = context.goal.as_ref()?;

    // Decide under the lock and release it before the await below.
    let (used, budget) = {
        let mut state = goal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.may_continue() {
            return None;
        }
        // A budget that is spent is not an error here: the loop simply ends.
        let updated = state.start_round(turn).ok()?;
        (updated.rounds_started, updated.max_rounds)
    };

    // The prompt says what to do without restating the objective: the model has just been working on
    // it, and repeating it invites a restatement rather than progress.
    let prompt = format!(
        "Continue working toward the goal. You have used {used}/{budget} rounds. \
         If the goal is complete, mark it complete. If something concrete blocks you, say what it is."
    );
    let message = crate::session::message::Message::new(
        context.next_message_id(),
        crate::session::message::Role::User,
        crate::session::message::MessageSource::User {
            form: Some(crate::session::message::ContextForm::Notice),
            rpc_id: None,
            client_time_zone: None,
        },
        vec![ContentBlock::Text { text: prompt }],
    );
    let _ = context
        .session
        .append(SessionEvent::UserMessage {
            message: message.clone(),
        })
        .await;
    Some(message)
}

/// Turns that are inside `run` right now, keyed by agent id.
///
/// A server registers `subagent` once. The tool then has to find the turn that called it, which is
/// this map. A prompt that captured its context at startup does not need an entry.
#[derive(Default)]
pub struct LiveParents {
    parents: std::sync::Mutex<std::collections::BTreeMap<String, Arc<LoopContext>>>,
}

/// Removes one published turn when the turn ends, including when the task is dropped.
pub struct ParentLease {
    parents: Arc<LiveParents>,
    id: String,
}

impl Drop for ParentLease {
    fn drop(&mut self) {
        self.parents.remove(&self.id);
    }
}

impl LiveParents {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes `context` under `id` until the returned lease is dropped.
    #[must_use]
    pub fn publish(
        self: &Arc<Self>,
        id: impl Into<String>,
        context: Arc<LoopContext>,
    ) -> ParentLease {
        let id = id.into();
        self.insert(id.clone(), context);
        ParentLease {
            parents: Arc::clone(self),
            id,
        }
    }

    /// One published turn.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<LoopContext>> {
        self.lock().get(id).cloned()
    }

    fn insert(&self, id: String, context: Arc<LoopContext>) {
        self.lock().insert(id, context);
    }

    fn remove(&self, id: &str) {
        self.lock().remove(id);
    }

    fn lock(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, Arc<LoopContext>>> {
        self.parents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Runs one conversation turn by turn from a text prompt.
///
/// Returns a stream rather than a future; see the module docs.
pub fn run(
    context: Arc<LoopContext>,
    prompt: impl Into<String> + Send + 'static,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<LoopStep, LoopError>> + Send {
    run_blocks(
        context,
        vec![ContentBlock::Text {
            text: prompt.into(),
        }],
        cancel,
    )
}

/// Runs one conversation turn by turn from structured user content blocks.
pub fn run_blocks(
    context: Arc<LoopContext>,
    prompt_blocks: Vec<ContentBlock>,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<LoopStep, LoopError>> + Send {
    async_stream::stream! {
        let mut messages = if !context.prior_messages.is_empty() {
            context.prior_messages.clone()
        } else {
            match context.session.replay().await {
                Ok(mut events) => {
                    // Semantic crash repair, before the transcript is built from the log.
                    //
                    // `crate::SessionStore` and `crate::session::recovery` between them hand back a
                    // *physically* valid log: a truncated zstd frame is already gone. What they
                    // cannot know is that the log's last turn asked for tools and never recorded
                    // their results, which is what a cancel or a kill leaves behind -- the shape
                    // `tests/cancel_e2e.rs` pins as the interrupted marker. Folding that log into a
                    // transcript produces a dangling `tool_use`, and a provider rejects the whole
                    // request rather than the one block, so the session becomes unpromptable.
                    //
                    // Upstream repairs at the same point, for the same reason: `agent-loop`'s
                    // session preparation appends `interruptedTurnClosers(persisted)` through the
                    // write handle before seeding the session.
                    //
                    // The closers are appended rather than only folded in memory, so the next reader
                    // sees a balanced log too. It is idempotent: once the `turn/end` lands there is
                    // no open turn, so a later replay computes no closers. An append that fails is
                    // left for the next attempt, and this request still uses the repaired transcript
                    // -- a durability failure should not also make the prompt unanswerable.
                    for closer in
                        crate::core::surface::interrupted_turn_closers_over_events(&events)
                    {
                        let _ = context.session.append(closer.clone()).await;
                        events.push(closer);
                    }
                    crate::session::model_messages(&events)
                }
                Err(_) => Vec::new(),
            }
        };
        let has_only_text = !prompt_blocks.is_empty()
            && prompt_blocks
                .iter()
                .all(|block| matches!(block, ContentBlock::Text { .. }));
        let prompt_text = prompt_blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        // `record_prompt` means this input is not in the log yet. A runtime that already wrote it
        // leaves the flag clear, and the replay above already ends with that message.
        if (context.record_prompt || messages.is_empty()) && !prompt_blocks.is_empty() {
            messages.push(Message::new(Role::User, prompt_blocks.clone()));
        }
        reset_repeat(&context);
        let _plan_binding = context.plan_sessions.as_ref().map(|gate| {
            crate::core::plan_mode::PlanBinding::bind(
                std::sync::Arc::clone(gate),
                context.agent_id.as_str(),
                std::sync::Arc::clone(&context.session),
            )
        });
        let _team_binding = context.team_sessions.as_ref().map(|gate| {
            crate::team::tools::TeamBinding::bind(
                std::sync::Arc::clone(gate),
                context.agent_id.as_str(),
                std::sync::Arc::clone(&context.session),
            )
        });
        if has_only_text && let Some(command) = crate::core::plan_mode::plan_command(&prompt_text) {
            let _ = context
                .session
                .append(SessionEvent::PlanMode {
                    active: command.active,
                })
                .await;
            let text = if command.rest.is_empty() {
                crate::core::plan_mode::switch_notice(command.active).to_owned()
            } else {
                command.rest
            };
            if let Some(last) = messages.last_mut() {
                *last = Message::new(Role::User, vec![ContentBlock::Text { text }]);
            }
        }
        if has_only_text && let Some(command) = crate::core::commands::parse(&prompt_text) {
            let text = crate::core::commands::execute(&context, command).await;
            yield Ok(LoopStep::Chunk(crate::llm::StreamChunk::TextDelta { index: 0, text }));
            return;
        }

        // Durable input lives on the inbox until the first step claims it. A caller that already
        // queued the opening prompt leaves `record_prompt` clear.
        if context.record_prompt
            && !prompt_blocks.is_empty()
            && let Some(agent) = &context.agent
        {
            let prompt = crate::session::message::Message::new(
                context.next_message_id(),
                crate::session::message::Role::User,
                context
                    .opening_source
                    .clone()
                    .unwrap_or(crate::session::message::MessageSource::User {
                        form: None,
                        rpc_id: None,
                        client_time_zone: context.client_time_zone.clone(),
                    }),
                prompt_blocks.clone(),
            );
            agent.followup(prompt);
            let _ = agent.flush_inbox().await;
        }

        let last_turn = context.first_turn.saturating_add(u64::from(context.max_turns)).saturating_sub(1);
        for turn in context.first_turn..=last_turn {
            // The agent's token is a second cancellation source: a UI cancels through the agent, and
            // a loop that only watched the caller's token would keep running after the user's
            // interrupt.
            let agent_cancelled = context
                .agent
                .as_ref()
                .is_some_and(|agent| agent.cancel_token().is_cancelled());
            if cancel.is_cancelled() || agent_cancelled {
                yield Err(LoopError::Cancelled);
                return;
            }
            context.clear_turn_finish();

            // Record the selection this turn actually uses, so "last used" reflects reality rather
            // than the last thing a caller asked for.
            let active = active_selection(&context);
            if let Some(agent) = &context.agent {
                agent.note_model_used(active);
            }

            let _ = context.session.append(SessionEvent::TurnStart { turn }).await;
            let cwd = recorded_directory(&context).await;
            crate::deliverables::bind_turn_session(
                context.agent_id.as_str(),
                Arc::clone(&context.session),
                cwd,
                context
                    .session_catalog
                    .as_ref()
                    .and_then(|catalog| catalog.session_header(context.agent_id.as_str()))
                    .and_then(|header| header.origin),
                context
                    .session_catalog
                    .as_ref()
                    .and_then(|catalog| catalog.session_header(context.agent_id.as_str()))
                    .map_or(0, |header| header.delegation_depth),
            );
            crate::deliverables::on_turn_start(
                context.bus.as_ref(),
                context.agent_id.as_str(),
                Arc::clone(&context.session),
                turn,
            )
            .await;
            yield Ok(LoopStep::TurnStarted { turn });

            // The opening prompt is admitted inside the first step, after `system/message`.
            // Upstream claims inbox input at pre-step and writes `user/message` only after the
            // system prompt is on the surface.

            // Compacted before the step, not after: a step that ran on an oversized history would pay for the
            // window it was about to exceed, and the provider would refuse the request rather than the loop
            // shrinking it.
            compact_history(&context, &mut messages, cancel.clone(), turn).await;

            // Each step is forwarded as it is produced. `run_steps` used to return the whole
            // step, so a tool call that never finished hid the deltas that had already arrived.
            // The producer borrows `messages`, so it has to end before this turn reads them again.
            {
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let mut producer = std::pin::pin!(run_steps(
                    &context,
                    &mut messages,
                    turn,
                    cancel.clone(),
                    tx,
                ));
                loop {
                    tokio::select! {
                        biased;
                        step = rx.recv() => {
                            match step {
                                Some(step) => yield Ok(step),
                                None => match producer.await {
                                    Ok(()) => break,
                                    Err(error) => {
                                        if settle_step_error(&context, turn, &error).await {
                                            return;
                                        }
                                        yield Err(error);
                                        return;
                                    }
                                },
                            }
                        }
                        result = &mut producer => {
                            while let Ok(step) = rx.try_recv() {
                                yield Ok(step);
                            }
                            match result {
                                Ok(()) => break,
                                Err(error) => {
                                    if settle_step_error(&context, turn, &error).await {
                                        return;
                                    }
                                    yield Err(error);
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            // The turn is over: every step finished. Written here rather than inside the step, which
            // is the only place that knows whether another step follows. The reason is the one the
            // steps actually reported. `Length` stays sticky across those steps; a provider abort is
            // not a caller cancellation, so it is recorded. A caller cancellation never reaches here.
            let reason = context.durable_turn_reason();
            if let crate::session::TurnEndReason::Failed { message, code } = &reason
                && code != "MAX_TOKENS"
            {
                publish_agent_error(&context, turn, message);
            }
            let _ = context
                .session
                .append(SessionEvent::TurnEnd { turn, reason })
                .await;
            crate::deliverables::on_turn_end(context.agent_id.as_str(), turn).await;

            // Input queued for the next turn continues the conversation even when this turn ended
            // without tools. The next turn's first step claims it, matching upstream `inbox.claim`.
            let queued_pending = context
                .agent
                .as_ref()
                .is_some_and(|agent| agent.has_pending());
            if queued_pending {
                reset_repeat(&context);
            }

            // An armed goal keeps going after a turn that would otherwise end. This is what makes a
            // goal different from a prompt: the user asked for an outcome, and one answer is not it.
            //
            // The round budget is checked before continuing rather than after, so an unreachable
            // objective stops instead of spending one more turn discovering that.
            let mut goal_continued = false;
            if let Some(message) = goal_continuation(&context, turn).await {
                messages.push(Message::new(Role::User, message.content.clone()));
                goal_continued = true;
            }

            // A turn now consumes its own tool steps, so reaching here means the model answered.
            // The conversation continues only when something arrived while it was answering, or a
            // goal asked for another round.
            if !queued_pending && !goal_continued {
                return;
            }
        }

        // The turn budget ran out without the model finishing without tools.
        yield Err(LoopError::Cancelled);
    }
}

/// Writes the opening user message and the title that follows it.
async fn admit_opening_prompt(
    context: &LoopContext,
    messages: &[Message],
) -> Result<(), LoopError> {
    let prompt = crate::session::message::Message::new(
        context.next_message_id(),
        crate::session::message::Role::User,
        context
            .opening_source
            .clone()
            .unwrap_or(crate::session::message::MessageSource::User {
                form: None,
                rpc_id: None,
                client_time_zone: context.client_time_zone.clone(),
            }),
        messages
            .last()
            .map(|message| message.content.clone())
            .unwrap_or_default(),
    );
    context
        .session
        .append(SessionEvent::UserMessage { message: prompt })
        .await?;
    girder_core::session::title::record_opening_title(context.session.as_ref()).await?;
    if context.refine_titles {
        crate::session::title_dispatch::spawn_provider_title(
            std::sync::Arc::clone(&context.provider),
            context.model.clone(),
            std::sync::Arc::clone(&context.session),
        );
    }
    Ok(())
}

/// Closes a turn whose step was refused, or records a real failure.
///
/// Returns whether the error was a block. A block is an outcome, so the caller ends the stream
/// instead of reporting a provider error. Every other error is written and then re-raised.
async fn settle_step_error(context: &LoopContext, turn: u64, error: &LoopError) -> bool {
    if matches!(error, LoopError::Blocked) {
        let _ = context
            .session
            .append(SessionEvent::TurnEnd {
                turn,
                reason: crate::session::TurnEndReason::Blocked,
            })
            .await;
        crate::deliverables::on_turn_end(context.agent_id.as_str(), turn).await;
        return true;
    }
    record_turn_failure(context, turn, error).await;
    false
}

/// Writes `turn/end` for a turn that failed or was cancelled, and publishes `agent/error` on failure.
///
/// Upstream's agent loop always appends `turn/end` in `finally`, including
/// `{ kind: 'aborted', reason }` when the loop-owned signal was cancelled. Crash recovery still
/// treats a `turn/start` with no closer as interrupted; intentional cancel is a closed Aborted turn.
async fn record_turn_failure(context: &LoopContext, turn: u64, error: &LoopError) {
    // A failed or cancelled step owes its log the results of the calls it never answered, and the
    // `step/end` that `run_steps` skipped when `?` carried the error out. Written before the
    // `turn/end` below: a result after the closer would fold into the wrong turn, and after the
    // closer lands resume-time repair sees no open turn.
    if let Ok(events) = context.session.replay().await {
        let cause = if matches!(error, LoopError::Cancelled) {
            crate::core::surface::OpenTurnCloseCause::Aborted
        } else {
            crate::core::surface::OpenTurnCloseCause::Interrupted
        };
        for closer in crate::core::surface::open_step_closers(&events, cause) {
            let _ = context.session.append(closer).await;
        }
    }

    if matches!(error, LoopError::Cancelled) {
        let _ = context
            .session
            .append(SessionEvent::TurnEnd {
                turn,
                reason: crate::session::TurnEndReason::Aborted {
                    cause: "user".to_owned(),
                },
            })
            .await;
        crate::deliverables::on_turn_end(context.agent_id.as_str(), turn).await;
        return;
    }

    let code = match error {
        LoopError::Stalled => "TIMEOUT".to_owned(),
        LoopError::Llm(crate::llm::LlmError::Provider(msg)) => {
            classify_provider_error(msg).unwrap_or_else(|| "UNKNOWN".to_owned())
        }
        LoopError::Llm(llm @ crate::llm::LlmError::ModelSwitchCompactionFailed { .. }) => {
            llm.code().to_owned()
        }
        _ => "UNKNOWN".to_owned(),
    };
    let message = error.to_string();
    publish_agent_error(context, turn, &message);
    let _ = context
        .session
        .append(SessionEvent::TurnEnd {
            turn,
            reason: crate::session::TurnEndReason::Failed { message, code },
        })
        .await;
    crate::deliverables::on_turn_end(context.agent_id.as_str(), turn).await;
}

fn publish_agent_error(context: &LoopContext, turn: u64, message: &str) {
    let id = context.agent_id.as_str().to_owned();
    emit_agent::<AgentErrorNotice>(
        &context.bus,
        &id,
        AgentErrorPayload {
            session_id: id.clone(),
            agent_id: id.clone(),
            turn,
            step: context
                .current_step
                .load(std::sync::atomic::Ordering::Relaxed),
            message: message.to_owned(),
        },
    );
}

fn classify_provider_error(message: &str) -> Option<String> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("rate limit") || lower.contains("rate_limit") {
        Some("RATE_LIMIT".to_owned())
    } else if lower.contains("timeout") || lower.contains("timed out") {
        Some("TIMEOUT".to_owned())
    } else if lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("server error")
    {
        Some("SERVER".to_owned())
    } else if lower.contains("empty response") || lower.contains("empty_response") {
        Some("EMPTY_RESPONSE".to_owned())
    } else if lower.contains("stream closed") || lower.contains("stream_closed") {
        Some("STREAM_CLOSED".to_owned())
    } else if lower.contains("transport")
        || lower.contains("connection")
        || lower.contains("dns")
        || lower.contains("network")
    {
        Some("TRANSPORT".to_owned())
    } else {
        None
    }
}

/// The agent-teams section's registry name.
const TEAM_POLICY_SECTION: &str = "team:policy";

fn harness_checkout_from_env() -> Option<String> {
    for name in ["GIRDER_HARNESS_CHECKOUT", "DSH_HARNESS_CHECKOUT"] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    if std::env::var("GIRDER_HARNESS_DEV").ok().as_deref() == Some("1") {
        return std::env::current_dir()
            .ok()
            .map(|path| path.display().to_string());
    }
    None
}

/// The browser-time-zone section's registry name.
const TIME_ZONE_SECTION: &str = "girder:time-zone";

/// Where the browser-time-zone line sits.
///
/// **Girder-local: upstream has no such section.** It reports the zone the client's browser was in
/// when the turn was sent, which upstream never needed because it does not carry a browser zone
/// through the session log.
///
/// The number is in the gap upstream left between `WEB_SURFACE` (10100) and
/// `DEPLOYMENT_PERSONA_SUFFIX` (10200), which is what the sparse numbering is for: it keeps the
/// line last among the reusable instructions — where the concatenation it replaces also put it —
/// without taking a position upstream may later allocate.
const TIME_ZONE_ORDER: i32 = 10150;

fn request_time_zone_guidance(events: &[SessionEvent]) -> Option<String> {
    let mut zones: Vec<String> = Vec::new();
    for event in events {
        if let SessionEvent::UserMessage { message } = event {
            let tz = match &message.source {
                crate::session::message::MessageSource::User {
                    client_time_zone, ..
                }
                | crate::session::message::MessageSource::Retry {
                    client_time_zone, ..
                } => client_time_zone.as_deref(),
                _ => None,
            };
            if let Some(tz) = tz
                && !zones.iter().any(|existing| existing == tz)
            {
                zones.push(tz.to_owned());
            }
        }
    }
    if zones.is_empty() {
        return None;
    }
    if zones.len() == 1 {
        let zone = &zones[0];
        Some(format!(
            "Browser time zone for this request: {zone}. Interpret otherwise-unqualified dates and times in this zone."
        ))
    } else {
        let json = serde_json::to_string(&zones).unwrap_or_default();
        Some(format!(
            "Browser time zone for this request: mixed {json}. Interpret otherwise-unqualified dates and times using the matching turn's zone."
        ))
    }
}

fn merge_cancel(first: CancellationToken, second: Option<CancellationToken>) -> CancellationToken {
    let Some(second) = second else {
        return first;
    };
    let merged = CancellationToken::new();
    for source in [first, second] {
        let merged = merged.clone();
        tokio::spawn(async move {
            source.cancelled().await;
            merged.cancel();
        });
    }
    merged
}

/// Runs one turn's steps, sending each step on `tx` as soon as it exists.
///
/// A separate function because `run` had grown past the point where the order of its decisions was
/// readable. The steps of one turn are the part that must stay together: each is one model call plus
/// the tools it requested, and whether another follows depends on whether this one ran tools.
/// Sending as they arrive is what lets a follower render a tool call before the tool returns.
async fn run_steps(
    context: &Arc<LoopContext>,
    messages: &mut Vec<Message>,
    turn: u64,
    cancel: CancellationToken,
    tx: tokio::sync::mpsc::UnboundedSender<LoopStep>,
) -> Result<(), LoopError> {
    use futures::StreamExt as _;

    let mut step_index = 0u64;
    loop {
        step_index += 1;
        context
            .current_step
            .store(step_index, std::sync::atomic::Ordering::Relaxed);
        let selection = active_selection(context);
        apply_session_executor(context);
        match context.tools.executor_for(Some(context.agent_id.as_str())) {
            crate::core::tools::ToolExecutorKind::Unavailable => {
                return Err(LoopError::Scheduling {
                    reason: "the selected tool executor is unavailable".to_owned(),
                });
            }
            crate::core::tools::ToolExecutorKind::Ptc => {
                if crate::ptc::tools::require_typescript_runtime().is_err() {
                    return Err(LoopError::Scheduling {
                        reason:
                            "PTC mode requires a TypeScript runtime (`language = \"typescript\"`)"
                                .to_owned(),
                    });
                }
                if context
                    .tools
                    .get(crate::core::tools::RUN_CODE_NAME)
                    .is_none()
                {
                    return Err(LoopError::Scheduling {
                        reason: "PTC mode requires the reserved `run_code` transport".to_owned(),
                    });
                }
            }
            crate::core::tools::ToolExecutorKind::Native => {}
        }
        // Upstream order: claim → resolve tools → assemble → pre-step (may rewrite) → step/start → request.
        let mut claimed_step = context
            .agent
            .as_ref()
            .map(|agent| agent.claim(step_index == 1))
            .unwrap_or_default();
        if let Some(agent) = &context.agent {
            let _ = agent.flush_inbox().await;
        }
        crate::document::tools::refresh_activation(
            context.agent_id.as_str(),
            context.session.as_ref(),
        )
        .await;
        let admitted = admitted_tool_schemas(context);
        let _assembled = assemble_prompt_registry(context, &admitted, &selection).await;
        let decision = context
            .bus
            .waterfall_scoped::<AgentPreStep, _>(
                crate::core::events::agent_scope(context.agent_id.as_str()),
                AgentPreStepArgs {
                    agent_id: context.agent_id.as_str().to_owned(),
                    turn,
                    step: step_index,
                    provider: selection.provider.clone(),
                    model: selection.model.clone(),
                    messages: claimed_step.clone(),
                },
                |_args| Box::pin(async { PreStepDecision::Enter }),
            )
            .await;
        if decision == PreStepDecision::Reject {
            return Err(LoopError::Blocked);
        }
        match decision {
            PreStepDecision::Clear => claimed_step.clear(),
            PreStepDecision::EnterRewritten(ref rewritten) => claimed_step = rewritten.clone(),
            PreStepDecision::Enter | PreStepDecision::Reject => {}
        }
        // Empty first step → completed without a model call / step/start.
        // `Clear` is the pre-step rewrite-to-[] case (history may already exist).
        // `messages.is_empty()` covers a true blank wake with nothing admitted yet.
        if step_index == 1
            && (matches!(decision, PreStepDecision::Clear)
                || (messages.is_empty() && claimed_step.is_empty()))
        {
            return Ok(());
        }
        let _ = context
            .session
            .append(SessionEvent::StepStart {
                turn,
                step: step_index,
            })
            .await;
        // Upstream `step()` admits `system/message` before the claimed user batch.
        admit_system_for_step(context, turn, step_index).await;
        if step_index == 1
            && claimed_step.is_empty()
            && context.record_prompt
            && context.agent.is_none()
        {
            if let Err(error) = admit_opening_prompt(context, messages).await {
                return Err(error);
            }
        }
        for message in claimed_step {
            let _ = context
                .session
                .append(SessionEvent::UserMessage {
                    message: message.clone(),
                })
                .await;
            if let Some(staged) = &context.staged_uploads {
                let rpc_id = match &message.source {
                    crate::session::message::MessageSource::User { rpc_id, .. }
                    | crate::session::message::MessageSource::Retry { rpc_id, .. } => {
                        rpc_id.as_deref()
                    }
                    _ => None,
                };
                if let Some(rpc_id) = rpc_id {
                    staged.retire_prompt(context.agent_id.as_str(), rpc_id);
                }
            }
            messages.push(Message::new(Role::User, message.content));
        }
        if step_index == 1 {
            let _ = crate::session::title::record_opening_title(context.session.as_ref()).await;
            if context.refine_titles {
                crate::session::title_dispatch::spawn_provider_title(
                    std::sync::Arc::clone(&context.provider),
                    context.model.clone(),
                    std::sync::Arc::clone(&context.session),
                );
            }
        }

        if let Err(error) =
            crate::context::inject::prepare_pre_step(context, messages, turn, step_index, &cancel)
                .await
        {
            return Err(error);
        }

        // Whether *this* step ran tools decides whether another follows.
        let mut ran_tools = false;
        let mut finished = false;
        let mut folded = Box::pin(turn_stream(
            context,
            messages,
            turn,
            step_index,
            cancel.clone(),
        ));
        while let Some(step) = folded.next().await {
            let step = step?;
            match &step {
                LoopStep::TurnEnded { .. } => finished = true,
                LoopStep::ToolFinished { .. } => ran_tools = true,
                _ => {}
            }
            if tx.send(step).is_err() {
                return Ok(());
            }
            if finished {
                break;
            }
        }

        let _ = context
            .session
            .append(SessionEvent::StepEnd {
                turn,
                step: step_index,
            })
            .await;

        // A provider abort or a finished error ends the turn after this step's tools are recorded.
        // `Length` does not: a later step may still run, and the ceiling stays the turn's reason.
        if context.halt_after_step() || !finished {
            return Ok(());
        }
        if ran_tools {
            continue;
        }
        // Completed without tools. Pending next-step input continues this same turn.
        if context
            .agent
            .as_ref()
            .is_some_and(|agent| agent.has_queued_step())
        {
            continue;
        }
        // Upstream: serial `agent/turn-stopping`, then continue if a listener steered next-step.
        let continued = context
            .bus
            .serial_scoped::<AgentTurnStopping>(
                crate::core::events::agent_scope(context.agent_id.as_str()),
                AgentTurnStoppingArgs {
                    session_id: context.agent_id.as_str().to_owned(),
                    agent_id: context.agent_id.as_str().to_owned(),
                    turn,
                },
            )
            .await
            == Some(true);
        let steered = context
            .agent
            .as_ref()
            .is_some_and(|agent| agent.has_queued_step());
        if continued || steered {
            if let Some(agent) = &context.agent {
                let _ = agent.flush_inbox().await;
            }
            continue;
        }
        return Ok(());
    }
}

/// Runs one turn: stream, assemble, dispatch tools.
///
/// Yields steps and appends to `messages` so the caller can decide whether to continue. Split out
/// of [`run`] because the streaming and tool dispatch are two concerns and joining them made one
/// function unreadable.
// Seven lines over the limit, and the part that pushed it over cannot be moved: the stall check yields into the
// `async_stream` body, and a `yield` cannot cross a function boundary. Splitting the surrounding code further would move
// the model call away from the chunk loop it belongs to.
#[allow(clippy::too_many_lines)]
async fn record_request_metadata(
    context: &LoopContext,
    session_events: &[SessionEvent],
    selection: &crate::core::agent::ModelSelection,
    context_window: Option<u64>,
    max_output: Option<u32>,
    tool_schemas: &[crate::llm::ToolSchema],
    prompt: &crate::core::system_prompt::Registry,
    admitted_reminder: Option<&str>,
    _turn: u64,
    _step: u64,
) {
    let system_prompt_update = context.routes.as_ref().and_then(|routes| {
        routes
            .resolve(&selection.provider, Some(&selection.model))
            .ok()
            .and_then(|(_route, info)| info.system_prompt_update.clone())
    });
    if context.routes.is_some() || context_window.is_some() {
        let latest_context = session_events.iter().rev().find_map(|event| match event {
            SessionEvent::RequestContext {
                provider,
                model,
                context_window,
                system_prompt_update,
            } => Some((
                provider.as_str(),
                model.as_str(),
                *context_window,
                system_prompt_update.as_deref(),
            )),
            _ => None,
        });
        if latest_context
            != Some((
                selection.provider.as_str(),
                selection.model.as_str(),
                context_window,
                system_prompt_update.as_deref(),
            ))
        {
            let _ = context
                .session
                .append(SessionEvent::RequestContext {
                    provider: selection.provider.clone(),
                    model: selection.model.clone(),
                    context_window,
                    system_prompt_update: system_prompt_update.clone(),
                })
                .await;
        }
    }

    let mut cfg = crate::llm::request_header::HeaderConfig::new(
        selection.provider.clone(),
        selection.model.clone(),
    );
    if let Some(effort) = &selection.reasoning_effort {
        cfg = cfg.with_reasoning_effort(effort.clone());
    }
    if let Some(max_tokens) = max_output {
        cfg = cfg.with_max_tokens(max_tokens);
    }
    let header =
        crate::llm::request_header::canonical_header(&crate::llm::request_header::EpochHeader {
            config: cfg,
            adapter_defaults: None,
            tools: (!tool_schemas.is_empty()).then_some(tool_schemas.to_vec()),
        });
    let previous_header = crate::llm::request_header::request_header_of(session_events);
    let header_changed = match &previous_header {
        Some(prev) => !crate::llm::request_header::header_equals(prev, &header),
        None => true,
    };
    let mut header_seq = None;
    if header_changed && let Ok(value) = serde_json::to_value(&header) {
        let _ = context
            .session
            .append(SessionEvent::RequestHeader { header: value })
            .await;
        if let Ok(events) = context.session.replay().await {
            header_seq = events.iter().enumerate().rev().find_map(|(index, event)| {
                matches!(event, SessionEvent::RequestHeader { .. }).then_some(index as u64)
            });
        }
    }
    if let Some(previous) = previous_header {
        let previous_names: std::collections::BTreeSet<&str> = previous
            .tools
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        let current_names: std::collections::BTreeSet<&str> =
            tool_schemas.iter().map(|tool| tool.name.as_str()).collect();
        let mut content = Vec::new();
        for tool in tool_schemas {
            if !previous_names.contains(tool.name.as_str()) {
                content.push(ContentBlock::ToolAddition {
                    tool_name: tool.name.clone(),
                });
            }
        }
        for name in previous_names.difference(&current_names) {
            content.push(ContentBlock::ToolRemoval {
                tool_name: (*name).to_owned(),
            });
        }
        if !content.is_empty() {
            let additions = content
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolAddition { .. }));
            let message = crate::session::message::Message::new(
                context.next_message_id(),
                crate::session::message::Role::Developer,
                crate::session::message::MessageSource::ToolRegistry,
                content,
            );
            let _ = context
                .session
                .append(SessionEvent::DeveloperMessage {
                    turn: _turn,
                    step: _step,
                    message,
                    header_seq: additions.then_some(header_seq).flatten(),
                })
                .await;
        }
    }

    // `system/message` is admitted at step start by [`admit_system_for_step`].
    let _ = prompt;

    if let Some(text) = admitted_reminder {
        let message = crate::session::message::Message::new(
            context.next_message_id(),
            crate::session::message::Role::User,
            crate::session::message::MessageSource::RuntimeContext {
                form: Some(crate::session::message::ContextForm::Snapshot),
                sections: Vec::new(),
            },
            vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
        );
        let _ = context
            .session
            .append(SessionEvent::UserMessage { message })
            .await;
    }
}

async fn record_assistant_attempt(
    context: &LoopContext,
    turn: u64,
    step: u64,
    chunks: &[crate::llm::StreamChunk],
) {
    let stream = chunks
        .iter()
        .filter_map(|chunk| serde_json::to_value(chunk).ok())
        .collect();
    let _ = context
        .session
        .append(SessionEvent::AssistantAttempt { turn, step, stream })
        .await;
}

fn recorded_offloads(events: &[SessionEvent]) -> std::collections::HashSet<String> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ImageOffload { attachments, .. } => Some(attachments.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// How many oldest images a provider failure asked to drop.
///
/// The code is upstream's `IMAGE_OFFLOAD_REQUIRED`. Recovery runs only when `offloadImages` is a
/// positive count. A bare code does not drop an image.
fn image_offload_count(error: &crate::llm::LlmError) -> Option<usize> {
    let crate::llm::LlmError::Provider(message) = error else {
        return None;
    };
    crate::compaction::basic::image_offload_request(message)
}

async fn assemble_prompt_registry(
    context: &LoopContext,
    tool_schemas: &[crate::llm::ToolSchema],
    selection: &crate::core::agent::ModelSelection,
) -> crate::core::system_prompt::Registry {
    let session_events = context.session.replay().await.unwrap_or_default();
    let planning = crate::core::plan_mode::session_is_planning(context.session.as_ref()).await;
    let team = crate::team::agent_teams::is_enabled(&session_events);
    // The system prompt is assembled through the ordered section registry rather than
    // concatenated here, so a section ported later lands where upstream puts it instead of
    // wherever the next `push_str` happens to go. Registration order is irrelevant — the
    // numbers decide — which is the property the ad-hoc concatenation did not have.
    let mut prompt = crate::core::system_prompt::Registry::new();
    let mounted_tools: Vec<String> = tool_schemas
        .iter()
        .map(|schema| schema.name.clone())
        .collect();
    crate::core::system_prompt::contribute_mounted(&mut prompt, &mounted_tools);
    if !context.prompt_policy.include_harness_identity {
        prompt.remove_section("harness:identity");
    }
    prompt.variable("model", Some(selection.model.clone()));
    let persona = context
        .prompt_policy
        .persona_prefix
        .clone()
        .unwrap_or_else(|| "You are a coding agent powered by the {{model}} model.".to_owned());
    prompt.section(crate::core::system_prompt::SectionSpec::new(
        "deployment:persona-prefix",
        crate::core::system_prompt::section_order::DEPLOYMENT_PERSONA_PREFIX,
        persona,
    ));
    // These facts change with the session and must stay out of the reusable prompt
    // sections. Upstream renders them as a replacing snapshot so a changed directory or
    // policy does not leave the model with two contradictory instructions.
    let working_directory = if let Some(state) = &context.working_directory {
        Some(state.lock().await.current().to_owned())
    } else {
        None
    };
    if context.prompt_policy.include_runtime_context {
        if let Some(cwd) = working_directory.as_deref() {
            prompt
                .context(
                    crate::core::system_prompt::ContextSpec::new(
                        crate::shell::working_dir::CONTEXT_NAME,
                        crate::core::system_prompt::context_order::WORKING_DIRECTORY,
                        crate::shell::working_dir::context_text(cwd),
                    )
                    .literal()
                    .required(),
                )
                .expect("working-directory context name is unique");
        }
    }
    let sandbox = context.session_sandbox.or_else(|| {
        context
            .permissions
            .as_ref()
            .map(|state| state.knobs().sandbox)
    });
    if context.prompt_policy.include_runtime_context {
        if let Some(mode) = sandbox {
            let text = match mode {
                crate::shell::SandboxMode::ReadOnly => {
                    "Current DSH file policy: read-only. Any available operation enforced by the DSH file sandbox cannot modify files in the standing mode. Do not refuse a required modification from this policy alone: try an available tool normally and follow any denial and escalation guidance it returns.".to_owned()
                }
                crate::shell::SandboxMode::WorkspaceWrite => {
                    let root = working_directory.as_deref().unwrap_or(".");
                    format!(
                        "Current DSH file policy: workspace-write. Any available operation enforced by the DSH file sandbox may modify files under the session workspace: {}. Some platform temporary areas may also be writable.",
                        serde_json::to_string(root).expect("a string is always JSON-serializable"),
                    )
                }
                crate::shell::SandboxMode::Full => {
                    "Current DSH file policy: danger-full-access. The DSH file sandbox does not restrict file modifications by available operations.".to_owned()
                }
            };
            prompt
                .context(
                    crate::core::system_prompt::ContextSpec::new(
                        "sandbox:policy",
                        crate::core::system_prompt::context_order::SANDBOX_POLICY,
                        text,
                    )
                    .literal(),
                )
                .expect("sandbox context name is unique");
        }
        if let Some(approval) = context
            .permissions
            .as_ref()
            .map(|state| state.knobs().approval)
        {
            let text = if approval == crate::credentials::permissions::Approval::Never {
                "Approval prompts are disabled in this session: actions that require approval are rejected automatically — do not request sandbox escalation (do not set `sandbox_permissions`)."
            } else {
                "Approval prompts are enabled in this session: operations that require approval may ask through the configured answerers; without an available answerer, the request fails closed."
            };
            prompt
                .context(
                    crate::core::system_prompt::ContextSpec::new(
                        "approval:policy",
                        crate::core::system_prompt::context_order::APPROVAL_POLICY,
                        text,
                    )
                    .literal(),
                )
                .expect("approval context name is unique");
        }
    }
    if planning {
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                "plan:policy",
                crate::core::system_prompt::section_order::PLAN_POLICY,
                format!(
                    "{}\n\n{}",
                    crate::core::plan_mode::POLICY_PREFIX,
                    crate::core::plan_mode::SECTION
                ),
            )
            .literal(),
        );
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                "plan:status",
                crate::core::system_prompt::section_order::PLAN_POLICY + 1,
                crate::core::plan_mode::STATUS_ACTIVE,
            )
            .literal(),
        );
    }
    if team {
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                TEAM_POLICY_SECTION,
                crate::core::system_prompt::section_order::TEAM_POLICY,
                crate::team::tools::TEAM_POLICY,
            )
            .literal(),
        );
    }
    if !context.inject_time_context
        && let Some(zone_line) = request_time_zone_guidance(&session_events)
    {
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                TIME_ZONE_SECTION,
                TIME_ZONE_ORDER,
                zone_line,
            )
            .literal(),
        );
    }
    let legacy = crate::core::system_prompt::legacy_prompt_from_events(&session_events);
    crate::core::system_prompt::contribute_dev_context(
        &mut prompt,
        context.harness_checkout.as_deref(),
        context.web_gui_url.as_deref(),
        Some(&legacy),
    );
    crate::connector::contribute_prompts(
        &mut prompt,
        context.prompt_policy.include_runtime_context,
    );
    if context.tools.executor_for(Some(context.agent_id.as_str()))
        == crate::core::tools::ToolExecutorKind::Ptc
    {
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                "tools:ptc-only",
                crate::core::system_prompt::section_order::PTC_ONLY,
                "`run_code` is the only tool you can call directly — a tool call naming any other tool fails. Reach every tool the SDK declares below from inside the program.",
            )
            .literal(),
        );
        let sdk_tools: Vec<crate::ptc::sdk::SdkTool> = context
            .tools
            .sdk_definitions(Some(context.agent_id.as_str()))
            .into_iter()
            .map(|tool| {
                crate::ptc::sdk::SdkTool::new(
                    tool.name.clone(),
                    tool.description.clone(),
                    tool.parameters.clone(),
                    tool.output_schema
                        .clone()
                        .unwrap_or_else(|| serde_json::json!({})),
                )
            })
            .collect();
        prompt.section(
            crate::core::system_prompt::SectionSpec::new(
                "tools:sdk",
                crate::core::system_prompt::section_order::TOOLS_SDK,
                crate::ptc::sdk::render_tools_sdk(
                    &sdk_tools,
                    crate::ptc::sdk::ProgramFormat::FunctionBody,
                ),
            )
            .literal(),
        );
    }
    if let Some(scope) = &context.prompt_scope {
        let overlay = scope
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resolve_effective();
        prompt.absorb(&overlay);
    }
    prompt
}

/// Hoists the opening system prompt ahead of a user the runtime persisted first.
///
/// Later `system/message` updates stay at the position they were admitted, matching upstream
/// `deriveMessages`. Leading-only adapters combine every system node at serialization time.
fn hoist_opening_system(messages: &mut Vec<Message>) {
    if messages
        .first()
        .is_some_and(|message| message.role == Role::System)
    {
        return;
    }
    let Some(index) = messages
        .iter()
        .position(|message| message.role == Role::System)
    else {
        return;
    };
    if messages[..index]
        .iter()
        .all(|message| message.role == Role::User)
    {
        let system = messages.remove(index);
        messages.insert(0, system);
    }
}

/// Admits this step's `system/message` events. Aligns with upstream `assembly.systemUpdates`.
async fn admit_system_for_step(context: &LoopContext, turn: u64, step: u64) {
    let selection = active_selection(context);
    crate::document::tools::refresh_activation(context.agent_id.as_str(), context.session.as_ref())
        .await;
    let tool_schemas = admitted_tool_schemas(context);
    let mut prompt = assemble_prompt_registry(context, &tool_schemas, &selection).await;
    let original = prompt.presentation();
    let transformed = context
        .bus
        .waterfall_scoped::<SystemPromptAssemble, _>(
            crate::core::events::agent_scope(context.agent_id.as_str()),
            SystemPromptAssembleArgs {
                agent_id: context.agent_id.as_str().to_owned(),
                sections: original.sections.clone(),
                contexts: original.contexts.clone(),
                variables: original.variables.clone(),
            },
            |args| Box::pin(async move { args }),
        )
        .await;
    prompt.apply_presentation(prompt.finalize_presentation(
        &original,
        crate::core::system_prompt::PromptPresentation {
            sections: transformed.sections,
            contexts: transformed.contexts,
            variables: transformed.variables,
        },
    ));
    let session_events = context.session.replay().await.unwrap_or_default();
    let system_updates = {
        let mut committed = crate::core::system_prompt::fold_admissions(&session_events);
        {
            let previous = context
                .committed_sections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for section in &mut committed.sections {
                if let Some(prior) = previous
                    .sections
                    .iter()
                    .find(|prior| prior.name == section.name)
                {
                    section.retirement = prior.retirement.clone();
                }
            }
        }
        let events = prompt
            .system_updates(turn, step, &mut committed)
            .unwrap_or_default();
        *context
            .committed_sections
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = committed;
        events
    };
    for event in system_updates {
        let _ = context.session.append(event).await;
    }
}

/// Selects the executor for this session's preset. Unload stays fail-closed.
fn apply_session_executor(context: &LoopContext) {
    let preset = context
        .session_catalog
        .as_ref()
        .and_then(|catalog| catalog.agent_preset(context.agent_id.as_str()))
        .or_else(|| crate::preset::agent_presets::selected(context.agent_id.as_str()));
    let Some(kind) = crate::core::tools::ToolRegistry::executor_for_preset(preset.as_deref())
    else {
        return;
    };
    if kind == crate::core::tools::ToolExecutorKind::Ptc
        && context.tools.ensure_ptc_transport().is_err()
    {
        context.tools.unload_executor_for(context.agent_id.as_str());
        return;
    }
    context
        .tools
        .select_executor_for(context.agent_id.as_str(), kind);
}

fn admitted_tool_schemas(context: &LoopContext) -> Vec<crate::llm::ToolSchema> {
    let mut tool_schemas = context.tools.schemas_for(context.agent_id.as_str());
    if let Some(resolved) = context.tools.resolve_step(
        context.agent_id.as_str(),
        &crate::core::tools::ToolExecution {
            call_id: crate::util::brand::ToolCallId::new("resolve").expect("a literal id is valid"),
            name: String::new(),
            arguments: "{}".to_owned(),
            agent_id: context.agent_id.clone(),
        },
    ) {
        tool_schemas.retain(|schema| {
            schema.name == crate::core::tools::RUN_CODE_NAME || resolved.admits(&schema.name)
        });
    }
    tool_schemas
}

fn active_selection(context: &LoopContext) -> crate::core::agent::ModelSelection {
    if let Some(selection) = context.agent.as_ref().and_then(|agent| agent.next_model()) {
        return selection;
    }
    let mut selection = crate::core::agent::ModelSelection::new(
        context
            .provider_name
            .clone()
            .unwrap_or_else(|| context.model.clone()),
        context.model.clone(),
    );
    selection.reasoning_effort = context.reasoning_effort.clone();
    selection
}

fn active_limits(
    context: &LoopContext,
    selection: &crate::core::agent::ModelSelection,
) -> (Option<u64>, Option<u32>, bool) {
    if let Some(routes) = &context.routes
        && let Ok((_route, info)) = routes.resolve(&selection.provider, Some(&selection.model))
    {
        let images = info
            .input_modalities
            .iter()
            .any(|m| matches!(m, crate::llm::providers::Modality::Image));
        let max_out = info.max_tokens.and_then(|v| u32::try_from(v).ok());
        return (info.context_window, max_out, images);
    }
    (
        context.context_window,
        context.max_output_tokens,
        context.accepts_images,
    )
}

/// Image capability of the model this step is actually calling.
///
/// A missing route table falls back to the loop flag. An unresolved route stays unknown so
/// `office_render` refuses rather than inheriting a stale `accepts_images`.
fn step_accepts_images(
    context: &LoopContext,
    selection: &crate::core::agent::ModelSelection,
) -> Option<bool> {
    if let Some(routes) = &context.routes {
        return routes
            .resolve(&selection.provider, Some(&selection.model))
            .ok()
            .map(|(_route, info)| {
                info.input_modalities
                    .iter()
                    .any(|modality| matches!(modality, crate::llm::providers::Modality::Image))
            });
    }
    Some(context.accepts_images)
}

/// Whether a failed model call is retried.
enum RetryOutcome {
    /// The same request should be sent again.
    Again,
    /// The caller cancelled during the backoff.
    Cancelled,
    /// The retry receipt could not be written.
    Session(crate::session::SessionError),
    /// The failure is final.
    Surface,
}

/// Dispatches `agent/request-error` and records a retry when the configured policy allows one.
///
/// The terminal answer is the policy decision. A listener can replace it with [`RequestErrorAction::Surface`]
/// and stop the retry. The durable `llm/retry` row is written only after that decision, so a veto does
/// not leave a receipt for an attempt that never starts.
async fn recover_failed_request(
    context: &LoopContext,
    provider: &str,
    turn: u64,
    step: u64,
    error: &crate::llm::LlmError,
    failures: u32,
    draws: &mut u64,
    cancel: &CancellationToken,
) -> RetryOutcome {
    let code = crate::llm::retrying_provider::retry_code(error);
    let message = error.to_string();
    let prepared = context.request_retry.as_ref().and_then(|policy| {
        prepare_retry_event(
            policy, provider, turn, step, failures, &code, &message, draws,
        )
    });
    let proposed = if prepared.is_some() {
        RequestErrorAction::Retry
    } else {
        RequestErrorAction::Surface
    };
    let action = context
        .bus
        .waterfall_scoped::<AgentRequestError, _>(
            crate::core::events::agent_scope(context.agent_id.as_str()),
            AgentRequestErrorArgs {
                agent_id: context.agent_id.as_str().to_owned(),
                turn,
                step,
                provider: provider.to_owned(),
                code: code.clone(),
                message: message.clone(),
            },
            move |_args| Box::pin(async move { proposed }),
        )
        .await;
    let RequestErrorAction::Retry = action else {
        return RetryOutcome::Surface;
    };
    let Some(event) = prepared else {
        return RetryOutcome::Surface;
    };
    if event.to_value().is_err() {
        return RetryOutcome::Surface;
    }
    let attempt = u32::try_from(event.retry).unwrap_or(u32::MAX);
    let wait = std::time::Duration::from_secs_f64(event.delay_ms / 1_000.0);
    if let Err(error) = context
        .session
        .append(SessionEvent::LlmRetry {
            attempt,
            reason: Some(format!("{code}: {message}")),
        })
        .await
    {
        return RetryOutcome::Session(error);
    }
    tokio::select! {
        () = cancel.cancelled() => RetryOutcome::Cancelled,
        () = tokio::time::sleep(wait) => RetryOutcome::Again,
    }
}

/// Builds the upstream retry payload for the next attempt, when the policy still allows one.
fn prepare_retry_event(
    policy: &crate::llm::retry::RetryPolicy,
    provider: &str,
    turn: u64,
    step: u64,
    failures: u32,
    code: &str,
    message: &str,
    draws: &mut u64,
) -> Option<crate::llm::retry_event::RetryEvent> {
    if !policy.should_retry(code, failures) {
        return None;
    }
    let resolved = resolved_retry_policy(policy);
    let policy_key = crate::llm::retry_event::policy_key(&resolved);
    let retry = u64::from(failures).saturating_add(1);
    *draws = draws.wrapping_add(1);
    let draw =
        f64::from(u16::try_from(draws.wrapping_mul(2_654_435_761) % 1000).unwrap_or(0)) / 1000.0;
    let delay_ms = duration_millis(policy.wait_for(u32::try_from(retry).unwrap_or(u32::MAX), draw));
    let failure = crate::llm::extra::ProviderError {
        message: if message.is_empty() {
            "provider request failed".to_owned()
        } else {
            message.to_owned()
        },
        code: code.to_owned(),
        status: None,
        provider_retry_after_ms: None,
        request_id: None,
        offload_images: None,
    };
    let chain = crate::llm::retry_event::ChainKey::new(turn, step, provider, policy_key);
    let retry_id = crate::llm::retry_event::RetryId::new(format!("retry-{turn}-{step}-{retry}"));
    let event = match resolved.mode {
        crate::llm::retry_event::RetryMode::Always => {
            crate::llm::retry_event::RetryEvent::always(retry_id, chain, retry, delay_ms, failure)
        }
        crate::llm::retry_event::RetryMode::Normal => crate::llm::retry_event::RetryEvent::normal(
            retry_id,
            chain,
            retry,
            policy.max_retries,
            delay_ms,
            failure,
        ),
    };
    event.to_value().ok()?;
    Some(event)
}

/// The payload view of the loop's retry policy.
fn resolved_retry_policy(
    policy: &crate::llm::retry::RetryPolicy,
) -> crate::llm::retry_event::ResolvedPolicy {
    match &policy.mode {
        crate::llm::retry::RetryMode::Always => crate::llm::retry_event::ResolvedPolicy {
            mode: crate::llm::retry_event::RetryMode::Always,
            retryable_codes: Vec::new(),
            max_retries: None,
            initial_delay_ms: duration_millis(policy.backoff.initial),
            max_delay_ms: duration_millis(policy.backoff.max),
            jitter_ratio: policy.backoff.jitter_ratio,
        },
        crate::llm::retry::RetryMode::Normal { retryable } => {
            crate::llm::retry_event::ResolvedPolicy {
                mode: crate::llm::retry_event::RetryMode::Normal,
                retryable_codes: retryable.clone(),
                max_retries: Some(policy.max_retries),
                initial_delay_ms: duration_millis(policy.backoff.initial),
                max_delay_ms: duration_millis(policy.backoff.max),
                jitter_ratio: policy.backoff.jitter_ratio,
            }
        }
    }
}

/// A duration as milliseconds, clamped to a finite JSON number.
fn duration_millis(duration: std::time::Duration) -> f64 {
    let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    #[allow(
        clippy::cast_precision_loss,
        reason = "retry delays are bounded by the timer range, which f64 represents exactly"
    )]
    {
        millis as f64
    }
}

fn turn_stream<'a>(
    context: &'a Arc<LoopContext>,
    messages: &'a mut Vec<Message>,
    turn: u64,
    step_index: u64,
    cancel: CancellationToken,
) -> impl Stream<Item = Result<LoopStep, LoopError>> + Send + 'a {
    async_stream::stream! {
        use futures::StreamExt as _;
        // Fold the agent's token into this turn's cancellation. A UI cancels through the agent, and a
        // turn that watched only the caller's token would keep streaming after the interrupt -- which
        // is what a test with a never-ending provider exposed.
        let agent_cancel = context
            .agent
            .as_ref()
            .map(|agent| agent.cancel_token());
        let cancel = merge_cancel(cancel, agent_cancel);

        let selection = active_selection(context);
        let (active_window, active_max_output, active_accepts_images) =
            active_limits(context, &selection);
        let active_provider = context
            .route_providers
            .get(&selection.provider)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&context.provider));

        crate::document::tools::refresh_activation(
            context.agent_id.as_str(),
            context.session.as_ref(),
        )
        .await;
        let tool_schemas = admitted_tool_schemas(context);

        if let Err(error) =
            ensure_model_switch(context, messages, &selection, turn, &cancel).await
        {
            yield Err(error);
            return;
        }

        // A recorded offload stays in force for every later request. `IMAGE_OFFLOAD_REQUIRED`
        // with an explicit count drops that many oldest images and retries without spending the
        // provider retry budget. Overflow recovery prunes, then tries one retain-0 summary, and
        // retries only when that durable generation advanced.
        let mut overflow_retries = 0_u32;
        let mut request_failures = 0u32;
        let mut retry_draws = 0u64;
        let (stream, _request_prompt, _request_events, _admitted_reminder) = loop {
            let recorded = match context.session.replay().await {
                Ok(events) => recorded_offloads(&events),
                Err(_) => std::collections::HashSet::new(),
            };
            let mut projected =
                crate::session::content_projection::hide_offloaded_images(messages, &recorded);
            // A route that cannot see images must be told the image is there and omitted, rather than
            // handed a block it will silently drop.
            if !active_accepts_images {
                projected =
                    crate::session::content_projection::project_images_for_text_model(&projected);
            }
            projected = crate::session::content_projection::project_files_to_text(
                &projected,
                &|id| {
                    let store = context.attachments.as_ref()?;
                    let file = store.fetch_file(id)?;
                    let path = store.file_host_path(id).map(|p| p.display().to_string());
                    Some((
                        crate::session::content_projection::FileAttachmentRef::new(
                            file.id,
                            file.name,
                            file.bytes,
                        ),
                        path,
                    ))
                },
            );
            let mut request = LlmRequest::new(selection.model.clone(), projected)
                .with_tools(tool_schemas.clone());
            if let Some(max_tokens) = active_max_output {
                request = request.with_max_tokens(max_tokens);
            }
            if let Some(effort) = &selection.reasoning_effort {
                request = request.with_reasoning_effort(effort.clone());
            }
            if let Some(plan_sessions) = &context.plan_sessions {
                let _ = plan_sessions
                    .apply_pending_intent(context.agent_id.as_str())
                    .await;
            }
            let session_events = context.session.replay().await.unwrap_or_default();
            let prompt = assemble_prompt_registry(context, &tool_schemas, &selection).await;
            // Every section above is literal and no variable is registered, so interpolation — the
            // only thing `render` refuses for — cannot run. An empty prompt stays empty, which is
            // what leaves `system_prompt` unset rather than sending a blank system field.
            let sections = prompt.context_sections().unwrap_or_default();
            let reminder = {
                let mut projection = context
                    .runtime_context
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                projection.restore(messages);
                projection.project(&sections)
            };
            if let Some(text) = reminder.clone() {
                crate::core::runtime_context::admit(messages, &mut request.messages, text);
            }
            // `system/message` was admitted at step start. Derived history carries the prompt;
            // the request does not rely on a top-level system field.
            record_request_metadata(
                context,
                &session_events,
                &selection,
                active_window,
                active_max_output,
                &tool_schemas,
                &prompt,
                reminder.as_deref(),
                turn,
                step_index,
            )
            .await;
            if let Ok(events) = context.session.replay().await {
                if context.prior_messages.is_empty() {
                    let derived = crate::session::model_messages(&events);
                    if !derived.is_empty() {
                        // Keep the durable transcript, including images, on `messages` so
                        // IMAGE_OFFLOAD_REQUIRED can still name the oldest attachment.
                        *messages = derived.clone();
                        request.messages = derived;
                    }
                    // Mention rewrite is model-facing only: the log keeps the original token.
                    crate::context::inject::rewrite_mentions_in_place(messages);
                    crate::context::inject::rewrite_mentions_in_place(&mut request.messages);
                } else if !request
                    .messages
                    .iter()
                    .any(|message| message.role == Role::System)
                    && let Some(system) = crate::session::model_messages(&events)
                        .into_iter()
                        .find(|message| message.role == Role::System)
                {
                    request.messages.insert(0, system);
                }
                hoist_opening_system(messages);
                hoist_opening_system(&mut request.messages);
                let recorded = recorded_offloads(&events);
                request.messages = crate::session::content_projection::hide_offloaded_images(
                    &request.messages,
                    &recorded,
                );
                if !active_accepts_images {
                    request.messages =
                        crate::session::content_projection::project_images_for_text_model(
                            &request.messages,
                        );
                }
                request.tool_history = Some(crate::session::tool_history(&events));
                let mode = context.routes.as_ref().and_then(|routes| {
                    routes
                        .resolve(&selection.provider, Some(&selection.model))
                        .ok()
                        .and_then(|(_route, info)| info.tool_update)
                });
                let projected = crate::session::content_projection::project_tool_updates(
                    &request.messages,
                    Some(&request.tools),
                    mode,
                    request.tool_history.as_ref(),
                );
                request.messages = projected.messages;
                if let Some(tools) = projected.tools {
                    request.tools = tools;
                }
            }
            let proposed = context
                .bus
                .waterfall_scoped::<AgentRequest, _>(
                    crate::core::events::agent_scope(context.agent_id.as_str()),
                    AgentRequestArgs {
                        agent_id: context.agent_id.as_str().to_owned(),
                        turn,
                        step: step_index,
                        provider: selection.provider.clone(),
                        model: request.model.clone(),
                        max_tokens: request.max_tokens,
                        reasoning_effort: request.reasoning_effort.clone(),
                    },
                    |args| {
                        Box::pin(async move {
                            AgentRequestConfig {
                                provider: args.provider,
                                model: args.model,
                                max_tokens: args.max_tokens,
                                reasoning_effort: args.reasoning_effort,
                            }
                        })
                    },
                )
                .await;
            // Provider and model were fixed at admission. Only the controls travel back onto the
            // request, and only when the listener kept that identity.
            if proposed.provider == selection.provider && proposed.model == selection.model {
                request.max_tokens = proposed.max_tokens;
                request.reasoning_effort = proposed.reasoning_effort;
            }
            // The logged prefix has to be durable before the provider is asked. A failed flush stops
            // the request: continuing would spend a model call the log cannot explain after a crash.
            if let Err(error) = context.session.flush().await {
                yield Err(LoopError::Session(error));
                return;
            }
            notify_session_flush(context).await;
            if cancel.is_cancelled() {
                yield Err(LoopError::Cancelled);
                return;
            }
            let log = crate::session::session_final::TurnLog {
                id: context.agent.as_ref()
                    .map_or(context.agent_id.as_str(), |agent| agent.session_id().as_str())
                    .to_owned(),
                session: Arc::clone(&context.session),
            };
            let request = request.freeze();
            match active_provider
                .stream_with_session(request, cancel.clone(), Some(log))
                .await
            {
                Ok(stream) => {
                    // A provider may return successfully after cancellation when its own future
                    // cannot observe the token while waiting for a response. Do not turn that
                    // late response into a successful turn.
                    if cancel.is_cancelled() {
                        yield Err(LoopError::Cancelled);
                        return;
                    }
                    break (stream, prompt, session_events, reminder);
                }
                Err(crate::llm::LlmError::Cancelled) => {
                    yield Err(LoopError::Cancelled);
                    return;
                }
                Err(error) => {
                    if let Some(count) = image_offload_count(&error) {
                        let targets = crate::session::content_projection::offload_oldest_image_targets(
                            messages,
                            count,
                        );
                        if !targets.is_empty() {
                            let attachments = targets
                                .iter()
                                .flat_map(|target| target.attachments.clone())
                                .collect();
                            let indexed = targets
                                .into_iter()
                                .map(|target| crate::session::ImageOffloadTarget {
                                    seq: target.seq,
                                    image_indexes: target.image_indexes,
                                })
                                .collect();
                            if let Err(error) = context
                                .session
                                .append(SessionEvent::ImageOffload {
                                    attachments,
                                    targets: indexed,
                                })
                                .await
                            {
                                yield Err(LoopError::Session(error));
                                return;
                            }
                            continue;
                        }
                    }
                    // Upstream context-overflow: durable prune first, then one retain-0 summary.
                    // Retry when the surface generation advanced, including when the summary itself
                    // failed after the prune landed. `maxOverflowRetries` bounds the attempts.
                    if context.compaction.is_some()
                        && crate::llm::retrying_provider::retry_code(&error)
                            == crate::llm::extra::CONTEXT_WINDOW_EXCEEDED
                        && overflow_retries
                            < crate::compaction::basic::DEFAULT_MAX_OVERFLOW_RETRIES
                        && !cancel.is_cancelled()
                    {
                        let before = crate::compaction::basic::surface_generation(
                            &context.session.replay().await.unwrap_or_default(),
                        );
                        let _ = compact_with_mode(
                            context,
                            messages,
                            cancel.clone(),
                            Some(turn),
                            crate::compaction::basic::CompactMode::Overflow,
                            false,
                            active_window,
                            u64::from(active_max_output.unwrap_or(0)),
                            None,
                        )
                        .await;
                        overflow_retries = overflow_retries.saturating_add(1);
                        let after = crate::compaction::basic::surface_generation(
                            &context.session.replay().await.unwrap_or_default(),
                        );
                        if after > before {
                            continue;
                        }
                    }
                    match recover_failed_request(
                        context,
                        &selection.provider,
                        turn,
                        step_index,
                        &error,
                        request_failures,
                        &mut retry_draws,
                        &cancel,
                    )
                    .await
                    {
                        RetryOutcome::Again => {
                            request_failures = request_failures.saturating_add(1);
                            continue;
                        }
                        RetryOutcome::Cancelled => {
                            yield Err(LoopError::Cancelled);
                            return;
                        }
                        RetryOutcome::Session(error) => {
                            yield Err(LoopError::Session(error));
                            return;
                        }
                        RetryOutcome::Surface => {
                            record_assistant_attempt(context, turn, step_index, &[]).await;
                            yield Err(LoopError::Llm(error));
                            return;
                        }
                    }
                }
            }
        };

        let mut chunks: Vec<StreamChunk> = Vec::new();
        {
            use futures::StreamExt as _;
            let mut stream = stream;
            // The await had no bound: a response that stops arriving mid-stream hung the turn until the transport's own
            // 120-second timeout, and that timeout cannot tell "still queueing" from "the connection died after two
            // chunks". The stall policy knows both budgets, so it is asked rather than the socket.
            // The await below had no bound: a response that stops arriving mid-stream hung the turn until the transport's
            // own 120-second timeout, and that timeout cannot tell "still queueing" from "the connection died after two
            // chunks". The stall policy knows both budgets, so it is asked rather than the socket.
            let policy = crate::llm::stream_stall::Policy {
                first_chunk_ms: FIRST_CHUNK_MS,
                idle_ms: IDLE_MS,
            };
            let mut stall = crate::llm::stream_stall::Detector::new(policy.idle_ms);
            // The origin has to be recorded: without it the detector measures from zero and reports every stream as
            // having waited since the epoch, which is a stall on the first check.
            stall.start(girder_core::now_millis());
            loop {
                let waited = next_wait(&policy, &stall);
                let next = tokio::time::timeout(waited, stream.next()).await;
                let Ok(next) = next else {
                    record_assistant_attempt(context, turn, step_index, &chunks).await;
                    yield Err(LoopError::Stalled);
                    return;
                };
                let Some(chunk) = next else {
                    break;
                };
                stall.note_chunk(girder_core::now_millis());
                if cancel.is_cancelled() {
                    yield Err(LoopError::Cancelled);
                    return;
                }
                chunks.push(chunk.clone());
                yield Ok(LoopStep::Chunk(chunk));
            }
        }

        let assistant = match AssistantMessage::from_chunks(chunks.clone()) {
            Ok(message) => message,
            Err(error) => {
                record_assistant_attempt(context, turn, step_index, &chunks).await;
                yield Err(LoopError::Assemble(error));
                return;
            }
        };
        let assistant_message = crate::session::message::Message::new(
            context.next_message_id(),
            crate::session::message::Role::Assistant,
            crate::session::message::MessageSource::Model {
                provider: selection.provider.clone(),
                model: selection.model.clone(),
                replay_state: None,
            },
            assistant.content.clone(),
        );
        let _ = context
            .session
            .append(SessionEvent::AssistantMessage {
                message: assistant_message,
            })
            .await;

        // The cost is recorded as its own event rather than a field on the message: a reader that renders content
        // does not need a number it never shows, and a reader that sums cost should not parse messages to find it.
        if let Some(usage) = &assistant.usage {
            let input = usage.input;
            let output = usage.output;
            let _ = context
                .session
                .append(SessionEvent::ModelUsage {
                    model: selection.model.clone(),
                    input_tokens: input,
                    output_tokens: output,
                })
                .await;
        }
        yield Ok(LoopStep::AssistantMessage(assistant.clone()));
        context.note_turn_finish(assistant.finish.clone().unwrap_or(FinishReason::Stop));

        let calls = assistant.tool_calls();
        if calls.is_empty() {
            // No tools, so this is the turn's last step. The `turn/end` record belongs to the caller,
            // which knows whether another step follows: writing it here made every step close the
            // turn, so a tool-using exchange recorded two `turn/end` for one `turn/start`.
            let reason = assistant.finish.clone().unwrap_or(FinishReason::Stop);
            yield Ok(LoopStep::TurnEnded { turn, reason });
            return;
        }

        messages.push(Message::new(Role::Assistant, assistant.content.clone()));

        let mut tool_steps = Box::pin(tool_calls(context, messages, calls, &cancel));
        while let Some(step) = tool_steps.next().await {
            let done = step.is_err();
            yield step;
            if done {
                return;
            }
        }

        // The tools ran; the model must see their results, so the caller runs another step. The turn
        // is not over, which is why no `turn/end` is written here.
        yield Ok(LoopStep::TurnEnded {
            turn,
            reason: FinishReason::ToolCalls,
        });
    }
}

/// One call's body, settled and turned into the blocks the log and the model each get.
///
/// A struct rather than a tuple because the two block lists differ and confusing them is silent:
/// `blocks` is the full result the log and the person keep, `shown` is the head-and-tail cut the
/// model reads. A caller that passed the wrong one would change what the model sees without
/// changing anything a test of the log would notice.
struct SettledCall {
    /// The full result, for the log.
    blocks: Vec<ContentBlock>,
    /// The pruned result, for the model.
    shown: Vec<ContentBlock>,
    /// The tool's own verdict.
    is_error: bool,
    /// Structured failure identity, when the tool named a code.
    error: Option<ToolFailureInfo>,
    /// Presentation metadata the tool attached, persisted on `tool/result`.
    meta: Option<serde_json::Value>,
    /// Additional context reminders contributed by post-execute hooks.
    additional_contexts: Vec<String>,
}

/// Runs one call's body and applies every transformation that happens between the tool and the log.
///
/// Extracted from the step loop so the serial and overlapping paths cannot drift: a spill rule or a
/// recovery hint that applied to one and not the other would make a tool's output depend on whether
/// a sibling happened to be declared parallel-safe.
async fn settle_one(
    context: &Arc<LoopContext>,
    id: &crate::util::brand::ToolCallId,
    name: &str,
    arguments: &str,
    cancel: &CancellationToken,
) -> Result<SettledCall, LoopError> {
    let execution = ToolExecution {
        call_id: id.clone(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
        agent_id: context.agent_id.clone(),
    };
    let (mut result, additional_contexts) =
        dispatch_owned(Arc::clone(context), execution, cancel.clone()).await?;
    // Cancellation after the body ran replaces only a successful outcome — same rule as
    // `ask::finalize_after_cancellation`. A tool-owned error stays; a clean result becomes
    // ABORTED (not ABORTED_BEFORE_DISPATCH), because dispatch already passed the pre-body gate.
    let attached_meta = result.meta.clone();
    if cancel.is_cancelled() && !result.is_error {
        result = crate::core::ask::to_tool_result(crate::core::ask::aborted_outcome(None));
        if result.meta.is_none() {
            result.meta = attached_meta;
        }
    }
    let is_error = result.is_error;
    let error = result
        .error
        .as_ref()
        .and_then(|failure| failure.info.clone());
    let meta = result.meta.clone();
    crate::deliverables::commit_if_success(context.agent_id.as_str(), id.as_str(), is_error).await;

    // An oversized result is saved and replaced by a locator. The decision is made here rather than inside
    // each tool because every tool produces output and only this layer knows what the session can afford:
    // a tool that spilled on its own would do it at a threshold of its own choosing.
    // A tool that returned structured data says so with `value`, and nothing read that field: the text block was
    // the only thing the model ever saw, so a table was however the tool happened to stringify it. Rendering here
    // makes the canonical value the thing that reaches the model, and leaves a text-only result untouched.
    let rendered = if !result.content.is_empty() {
        result.content.clone()
    } else if let Some(value) = &result.value {
        value.to_content()
    } else {
        Vec::new()
    };
    let blocks = spill_if_needed(context, rendered).await;
    // The log and the live request both keep the full result. A head-and-tail cut is a durable
    // `compaction/prune` written only after token pressure or overflow has already qualified.
    let shown = blocks.clone();
    Ok(SettledCall {
        blocks,
        shown,
        is_error,
        error,
        meta,
        additional_contexts,
    })
}

/// How each call of one step is scheduled, in model order.
///
/// Reads each tool's own classifier through [`crate::core::ask::execution_mode`], which fails
/// closed: a name that does not resolve, a tool that declared nothing, and a classifier that said
/// anything other than yes all come back [`Mode::Exclusive`]. That is why adding this could not
/// change the behaviour of a build whose tools declare nothing — every call stays its own group.
fn schedule_modes(
    context: &Arc<LoopContext>,
    calls: &[(crate::util::brand::ToolCallId, &str, &str)],
) -> Vec<crate::core::ask::Mode> {
    calls
        .iter()
        .map(|(_, name, arguments)| {
            let Some(tool) = context.tools.get(name) else {
                // Not a visible tool. `dispatch` will answer with the unknown-tool message, and an
                // unknown name is in no case something to overlap with a sibling.
                return crate::core::ask::execution_mode(false, false, None);
            };
            // Upstream classifies on *parsed* arguments and treats unparseable ones as exclusive
            // (`core/tools/src/schema.ts:626-631` returns `false` when validation fails).
            // `parse_arguments` keeps an unparseable payload as a string, which no classifier
            // reading an object field will accept, so the same answer arrives by the same route.
            let parsed = crate::core::ask::parse_arguments(arguments);
            crate::core::ask::execution_mode(true, false, tool.declared_concurrency_safe(&parsed))
        })
        .collect()
}

/// Runs every tool call the model requested, appending results to `messages`.
///
/// # Scheduling
///
/// Upstream's `core/tools/src/batch.ts`, reduced to what this loop needs. Calls are classified
/// ([`schedule_modes`]) and split into groups ([`crate::core::ask::plan_groups`]): an exclusive call
/// is its own group and therefore an ordering barrier, and a run of parallel-safe calls is one group
/// whose members overlap under a bound ([`crate::core::ask::resolve_max_parallel`]).
///
/// Three properties hold whichever path a group takes, and they are why the overlapping path could
/// be added without changing what a transcript looks like:
///
/// - **`tool/call` follows start order and `tool/result` follows model order.** Inside a group the
///   two coincide, because the pool starts calls by ascending index. Committing a result as soon as
///   it settled would reorder the transcript, which the provider reads in model order.
/// - **One result per call that was recorded.** The provider requires one `tool_result` per
///   `tool_use`, so a group that returned early would leave a transcript the *next* request is
///   rejected for.
/// - **A refusal still occupies its position.** A call the budget refuses never starts, but it is
///   answered where it was asked, so the model can see that it asked.
///
/// A build whose tools declare nothing is unaffected: [`schedule_modes`] fails closed, so every
/// group has one member and the serial path below is the only one that runs.
fn tool_calls<'a>(
    context: &'a Arc<LoopContext>,
    messages: &'a mut Vec<Message>,
    calls: Vec<(crate::util::brand::ToolCallId, &'a str, &'a str)>,
    cancel: &'a CancellationToken,
) -> impl Stream<Item = Result<LoopStep, LoopError>> + Send + 'a {
    async_stream::stream! {
        let modes = schedule_modes(context, &calls);
        let groups = crate::core::ask::plan_groups(&modes);
        // Zero is refused rather than silently treated as one: a cap of zero would start nothing,
        // and a batch that drained empty would answer none of the calls the model made. A
        // misconfigured bound is reported as the configuration error it is.
        let cap = match crate::core::ask::resolve_max_parallel(
            None,
            context.max_parallel_tool_calls,
        ) {
            Ok(cap) => cap,
            Err(error) => {
                yield Err(LoopError::Scheduling {
                    reason: error.to_string(),
                });
                return;
            }
        };

        let mut reminders = Vec::new();
        for (start, len) in groups {
            if cancel.is_cancelled() {
                yield Err(LoopError::Cancelled);
                return;
            }
            // A group of one covers both an exclusive call and a lone parallel-safe one. It takes
            // the serial path because overlapping one call with nothing is the same work through
            // more machinery -- and because this is the path every call took before groups existed.
            if len == 1 {
                let (id, name, arguments) = &calls[start];
                yield Ok(LoopStep::ToolStarted {
                    id: id.to_string(),
                    name: (*name).to_owned(),
                    arguments: (*arguments).to_owned(),
                });
                let _ = context
                    .session
                    .append(SessionEvent::ToolCall {
                        id: id.clone(),
                        name: (*name).to_owned(),
                        arguments: (*arguments).to_owned(),
                    })
                    .await;

                let directory_before = recorded_directory(context).await;
                let settled = match settle_one(context, id, name, arguments, cancel).await {
                    Ok(settled) => settled,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                record_directory_move(context, directory_before.as_deref()).await;
                crate::context::inject::note_file_touch(
                    context,
                    name,
                    arguments,
                    settled.is_error,
                );
                if directory_before.as_deref() != recorded_directory(context).await.as_deref() {
                    crate::context::inject::note_cwd_change(context);
                }

                let _ = context
                    .session
                    .append(SessionEvent::ToolResult {
                        id: id.clone(),
                        content: settled.blocks.clone(),
                        is_error: settled.is_error,
                        error: settled.error.clone(),
                        meta: settled.meta.clone(),
                    })
                    .await;
                crate::deliverables::on_tool_result(context.agent_id.as_str()).await;
                yield Ok(LoopStep::ToolFinished {
                    id: id.to_string(),
                    is_error: settled.is_error,
                    content: settled.blocks,
                });

                // A tool message records which call it answers. Without the call id the provider cannot
                // emit a `tool_result` block, and the API rejects the following request: every
                // `tool_use` must be answered by the very next message.
                messages.push(Message::tool_result(id.clone(), settled.shown));
                for extra in settled.additional_contexts {
                    if !extra.trim().is_empty() {
                        reminders.push(format!("<system-reminder>\n{extra}\n</system-reminder>"));
                    }
                }
                if let Some(reminder) = note_repeat(context, name, arguments) {
                    reminders.push(reminder);
                }
                continue;
            }

            // ---- the overlapping path ------------------------------------------------------
            //
            // A rolling pool rather than a batch barrier: upstream refills as each body settles
            // (`batch.ts:186-218`), so with a cap of three and ten calls there are three in flight
            // the whole way. Waiting for a full batch would make every wave as slow as its slowest
            // member, which is the cost the bound exists to spread, not to impose.
            //
            // The directory is sampled once for the group rather than per call. The opt-in contract
            // is that a parallel-safe body does not mutate parent-owned state, and the session
            // directory is exactly that; per-call sampling under overlap would attribute whichever
            // move did happen to an arbitrary member.
            let directory_before = recorded_directory(context).await;
            let mut pool = futures::stream::FuturesUnordered::new();
            let mut settled: std::collections::BTreeMap<usize, SettledCall> =
                std::collections::BTreeMap::new();
            let mut failure: Option<LoopError> = None;
            let mut next_to_start = 0;
            let mut committed = 0;

            while committed < len {
                while failure.is_none() && pool.len() < cap && next_to_start < len {
                    let index = start + next_to_start;
                    // Reclassified before it starts, because a group was classified once and a
                    // registry may have changed since: upstream re-reads the mode of every call
                    // after the first (`batch.ts:188-192`) so a tool that became exclusive forms a
                    // barrier instead of joining the pool it was planned into.
                    if next_to_start > 0 {
                        let later = schedule_modes(context, &calls[index..=index]);
                        if later.first() != Some(&crate::core::ask::Mode::Parallel) {
                            break;
                        }
                    }
                    let (id, name, arguments) = &calls[index];
                    yield Ok(LoopStep::ToolStarted {
                        id: id.to_string(),
                        name: (*name).to_owned(),
                        arguments: (*arguments).to_owned(),
                    });
                    let _ = context
                        .session
                        .append(SessionEvent::ToolCall {
                            id: id.clone(),
                            name: (*name).to_owned(),
                            arguments: (*arguments).to_owned(),
                        })
                        .await;

                    // Owned clones rather than borrows: the future outlives this iteration, and a
                    // borrow of `calls` held across the pool would pin the whole slice for as long
                    // as any member was in flight.
                    let owned = Arc::clone(context);
                    let id = id.clone();
                    let name = (*name).to_owned();
                    let arguments = (*arguments).to_owned();
                    let cancel = cancel.clone();
                    let slot = next_to_start;
                    pool.push(Box::pin(async move {
                        let settled =
                            settle_one(&owned, &id, &name, &arguments, &cancel).await;
                        (slot, settled)
                    })
                        as std::pin::Pin<
                            Box<
                                dyn std::future::Future<
                                        Output = (usize, Result<SettledCall, LoopError>),
                                    >
                                    + Send,
                            >,
                        >);
                    next_to_start += 1;
                }

                // Nothing in flight and nothing to commit at `committed` means the pool stopped
                // short -- a reclassification barrier, or a failure that halted refills. Either way
                // the rest of this group belongs to the next pass of the outer loop.
                if pool.is_empty() && !settled.contains_key(&committed) {
                    break;
                }

                if let Some((slot, outcome)) = futures::StreamExt::next(&mut pool).await {
                    match outcome {
                        Ok(call) => {
                            settled.insert(slot, call);
                        }
                        // The first failure stops refills but does not abandon what is already in
                        // flight: upstream drains before rejecting (`batch.ts:219-223`), because a
                        // body that is running will finish whether or not anyone is waiting, and a
                        // caller that walked away would report a turn as failed while its side
                        // effects were still landing.
                        Err(error) => failure = failure.or(Some(error)),
                    }
                }

                // Committed only across contiguous model-order slots, which is upstream's
                // `commitReady` (`batch.ts:138-150`). A later call that settled first waits.
                while committed < len {
                    let index = start + committed;
                    let (id, name, arguments) = &calls[index];
                    let Some(call) = settled.remove(&committed) else {
                        break;
                    };
                    let _ = context
                        .session
                        .append(SessionEvent::ToolResult {
                            id: id.clone(),
                            content: call.blocks.clone(),
                            is_error: call.is_error,
                            error: call.error.clone(),
                            meta: call.meta.clone(),
                        })
                        .await;
                    crate::deliverables::on_tool_result(context.agent_id.as_str()).await;
                    yield Ok(LoopStep::ToolFinished {
                        id: id.to_string(),
                        is_error: call.is_error,
                        content: call.blocks,
                    });
                    messages.push(Message::tool_result(id.clone(), call.shown));
                    for extra in call.additional_contexts {
                        if !extra.trim().is_empty() {
                            reminders
                                .push(format!("<system-reminder>\n{extra}\n</system-reminder>"));
                        }
                    }
                    if let Some(reminder) = note_repeat(context, name, arguments) {
                        reminders.push(reminder);
                    }
                    committed += 1;
                }
            }
            record_directory_move(context, directory_before.as_deref()).await;

            // Reported after the drain and after every settled result was committed, so the
            // transcript keeps what did happen before the turn reports that something did not.
            if let Some(error) = failure {
                yield Err(error);
                return;
            }
            // A barrier that cut the group short leaves its tail for the outer loop, but
            // `plan_groups` already consumed those indices. Reclassification is the only way to get
            // here, and the calls it deferred would otherwise go unanswered -- so they are run on
            // the serial path by re-entering with what is left.
            if committed < len {
                for (id, name, arguments) in &calls[(start + committed)..(start + len)] {
                    yield Ok(LoopStep::ToolStarted {
                        id: id.to_string(),
                        name: (*name).to_owned(),
                        arguments: (*arguments).to_owned(),
                    });
                    let _ = context
                        .session
                        .append(SessionEvent::ToolCall {
                            id: id.clone(),
                            name: (*name).to_owned(),
                            arguments: (*arguments).to_owned(),
                        })
                        .await;
                    let before = recorded_directory(context).await;
                    let call = match settle_one(context, id, name, arguments, cancel).await {
                        Ok(call) => call,
                        Err(error) => {
                            yield Err(error);
                            return;
                        }
                    };
                    record_directory_move(context, before.as_deref()).await;
                    crate::context::inject::note_file_touch(
                        context,
                        name,
                        arguments,
                        call.is_error,
                    );
                    if before.as_deref() != recorded_directory(context).await.as_deref() {
                        crate::context::inject::note_cwd_change(context);
                    }
                    let _ = context
                        .session
                        .append(SessionEvent::ToolResult {
                            id: id.clone(),
                            content: call.blocks.clone(),
                            is_error: call.is_error,
                            error: call.error.clone(),
                            meta: call.meta.clone(),
                        })
                        .await;
                    crate::deliverables::on_tool_result(context.agent_id.as_str()).await;
                    yield Ok(LoopStep::ToolFinished {
                        id: id.to_string(),
                        is_error: call.is_error,
                        content: call.blocks,
                    });
                    messages.push(Message::tool_result(id.clone(), call.shown));
                    for extra in call.additional_contexts {
                        if !extra.trim().is_empty() {
                            reminders
                                .push(format!("<system-reminder>\n{extra}\n</system-reminder>"));
                        }
                    }
                    if let Some(reminder) = note_repeat(context, name, arguments) {
                        reminders.push(reminder);
                    }
                }
            }
        }
        if !reminders.is_empty() {
            messages.push(Message::new(
                Role::User,
                vec![ContentBlock::Text {
                    text: reminders.join("\n\n"),
                }],
            ));
        }
    }
}

async fn recorded_directory(context: &LoopContext) -> Option<String> {
    let state = context.working_directory.as_ref()?;
    Some(state.lock().await.current().to_owned())
}

/// Writes `workspace-root/change` when a tool moved the session directory.
///
/// The header keeps the original project. File views and the working-directory
/// projection read this event, so a move survives the turn that made it.
async fn record_directory_move(context: &LoopContext, before: Option<&str>) {
    let Some(before) = before else {
        return;
    };
    let Some(after) = recorded_directory(context).await else {
        return;
    };
    if before == after || !crate::shell::working_dir::is_absolute(&after) {
        return;
    }
    let _ = context
        .session
        .append(SessionEvent::WorkspaceRootChange { cwd: after })
        .await;
}

/// Runs the three-waterfall pipeline for one call.
///
/// Order matters and is upstream's: pre-execute decides, execute calls, post-execute normalizes.
/// A `Deny` from the first stops before the body runs, which is why it returns a `ToolResult`
/// carrying the reason rather than an error — the model should see the denial and adapt.
/// Applies the deployment's approval rules to one call.
///
/// A `None` rule set allows: the absence of a policy is not a policy, and refusing every call in a deployment that never
/// configured one would make the feature mandatory rather than available.
fn decide_by_rules(
    rules: Option<&crate::interaction::approval_rules::Rules>,
    execution: &ToolExecution,
) -> PreToolDecision {
    let Some(rules) = rules else {
        return PreToolDecision::Allow;
    };
    let decision = rules.decide(&execution.name, &execution.arguments);
    // The reason names the rule that matched, because a person asked "why is this stopping" needs to know which of their
    // rules fired -- and `matched: None` says the default did, which is itself the answer when no rule was written.
    let question = match decision.matched {
        Some(index) => format!("{} (rule {index}): {}", decision.reason, execution.name),
        None => format!("{}: {}", decision.reason, execution.name),
    };
    match decision.action {
        crate::interaction::approval_rules::Action::Allow => PreToolDecision::Allow,
        crate::interaction::approval_rules::Action::Deny => {
            PreToolDecision::Deny { reason: question }
        }
        crate::interaction::approval_rules::Action::Ask => PreToolDecision::Ask { question },
    }
}

/// Resolves a hook's `Ask` through the deployment's approver.
///
/// A free function because `dispatch` was at the length the linter enforces and because the three ways this can refuse --
/// no approver, a denial, an unanswered request -- are the interesting part and read better named.
struct PendingApprover {
    inner: Arc<dyn crate::interaction::approval::Approver>,
    pending: Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    session_id: String,
    activity: Option<Arc<tokio::sync::Notify>>,
    never_ask: bool,
}

impl crate::interaction::approval::Approver for PendingApprover {
    fn ask(
        &self,
        mut request: crate::interaction::approval::Request,
    ) -> crate::core::scope::BoxFut<
        Result<crate::interaction::approval::Decision, crate::interaction::approval::ApprovalError>,
    > {
        if self.never_ask {
            return Box::pin(async {
                Ok(crate::interaction::approval::Decision::denied_because(
                    "approval policy is never",
                ))
            });
        }
        if request.session_id.is_none() {
            request.session_id = Some(self.session_id.clone());
        }
        let inner = Arc::clone(&self.inner);
        let pending = Arc::clone(&self.pending);
        let session_id = self.session_id.clone();
        let activity = self.activity.clone();
        Box::pin(async move {
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(session_id.clone());
            if let Some(activity) = &activity {
                activity.notify_waiters();
            }
            let result = inner.ask(request).await;
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&session_id);
            if let Some(activity) = &activity {
                activity.notify_waiters();
            }
            result
        })
    }
}

fn tracked_approver(
    context: &LoopContext,
    approver: Arc<dyn crate::interaction::approval::Approver>,
) -> Arc<dyn crate::interaction::approval::Approver> {
    let never_ask = context
        .permissions
        .as_ref()
        .is_some_and(|p| p.knobs().approval == crate::credentials::permissions::Approval::Never);
    match context.pending_approvals.as_ref() {
        Some(pending) => Arc::new(PendingApprover {
            inner: approver,
            pending: Arc::clone(pending),
            session_id: context.agent_id.as_str().to_owned(),
            activity: context.activity.clone(),
            never_ask,
        }),
        None => Arc::new(PendingApprover {
            inner: approver,
            pending: Arc::new(std::sync::Mutex::new(std::collections::BTreeSet::new())),
            session_id: context.agent_id.as_str().to_owned(),
            activity: context.activity.clone(),
            never_ask,
        }),
    }
}

async fn ask_approver(
    context: &LoopContext,
    tool: &str,
    question: &str,
    call_id: &str,
) -> Result<(), crate::core::tools::ToolResult> {
    // A hook that wants a person decides the shape of the pause; without an approver there is nobody to ask, and the
    // honest answer is to refuse rather than to run the call that was supposed to be checked.
    let Some(approver) = &context.approver else {
        return Err(crate::core::tools::ToolResult::error(format!(
            "`{tool}` needs approval but no approver is configured: {question}"
        )));
    };
    // A blank action or description cannot be put in front of a person; the constructor refuses it, and there is nothing
    // to ask about.
    let Some(request) = crate::interaction::approval::Request::new(tool, question) else {
        return Err(crate::core::tools::ToolResult::error(format!(
            "`{tool}` needs approval but the question was blank"
        )));
    };
    let request = request
        .with_session(context.agent_id.as_str())
        .with_call_id(call_id);
    let result = match tracked_approver(context, Arc::clone(approver))
        .ask(request)
        .await
    {
        Ok(crate::interaction::approval::Decision::Approved { .. }) => Ok(()),
        Ok(crate::interaction::approval::Decision::Denied { .. }) => Err(
            crate::core::tools::ToolResult::error(format!("`{tool}` was not approved: {question}")),
        ),
        // A timed-out or failed approval is not consent. Treating "nobody answered" as yes is the one reading that
        // cannot be undone.
        Err(error) => Err(crate::core::tools::ToolResult::error(format!(
            "`{tool}` could not be approved: {error}"
        ))),
    };
    result
}

/// Runs the call's body under the deployment's deadline.
///
/// `None` means the deadline expired. A free function because `dispatch` was at the length the linter enforces, and
/// because the reason a deadline belongs here rather than at the process layer deserves to be written down where the
/// decision is: the process layer's timeouts are per command, and a tool that never returns is not a command.
async fn run_with_deadline(
    context: &LoopContext,
    execution: &ToolExecution,
    tool: Arc<crate::core::tools::ToolDefinition>,
    cancel: CancellationToken,
    outside_granted: bool,
) -> ToolResult {
    let call = execution.clone();
    let permissions = context.permissions.clone();
    let session_sandbox = context.session_sandbox;
    let working_directory = context.working_directory.clone();
    let session = Arc::clone(&context.session);
    let selection = active_selection(context);
    let accepts_images = step_accepts_images(context, &selection);
    let (workspace, cwd) = match &context.working_directory {
        Some(state) => {
            let guard = state.lock().await;
            (
                Some(std::path::PathBuf::from(guard.restore_target())),
                Some(std::path::PathBuf::from(guard.current())),
            )
        }
        None => (None, None),
    };
    let escalation = context.approver.clone().map(|approver| {
        Arc::new(crate::sandbox::policy::ApproverBridge::new(
            tracked_approver(context, approver),
        ))
    });
    let body = async {
        context
            .bus
            .waterfall_scoped::<crate::core::tools::ToolExecute, _>(
                crate::core::events::agent_scope(context.agent_id.as_str()),
                execution.clone(),
                move |_args| {
                    let call = call.clone();
                    let tool = Arc::clone(&tool);
                    let cancel = cancel.clone();
                    let permissions = permissions.clone();
                    let escalation = escalation.clone();
                    let working_directory = working_directory.clone();
                    let workspace = workspace.clone();
                    let cwd = cwd.clone();
                    let session = Arc::clone(&session);
                    Box::pin(async move {
                        run_body(
                            tool,
                            call,
                            cancel,
                            permissions,
                            session_sandbox,
                            outside_granted,
                            escalation,
                            workspace,
                            cwd,
                            working_directory,
                            Some(session),
                            accepts_images,
                        )
                        .await
                    })
                },
            )
            .await
    };
    body.await
}

pub async fn dispatch(
    context: &LoopContext,
    execution: ToolExecution,
    cancel: CancellationToken,
) -> Result<ToolResult, LoopError> {
    dispatch_with_contexts(context, None, execution, cancel)
        .await
        .map(|(result, _)| result)
}

fn dispatch_owned(
    context: Arc<LoopContext>,
    execution: ToolExecution,
    cancel: CancellationToken,
) -> crate::core::scope::BoxFut<Result<(ToolResult, Vec<String>), LoopError>> {
    Box::pin(async move {
        let owned = Arc::clone(&context);
        dispatch_with_contexts(context.as_ref(), Some(owned), execution, cancel).await
    })
}

async fn dispatch_with_contexts(
    context: &LoopContext,
    owned: Option<Arc<LoopContext>>,
    execution: ToolExecution,
    cancel: CancellationToken,
) -> Result<(ToolResult, Vec<String>), LoopError> {
    crate::document::tools::refresh_activation(context.agent_id.as_str(), context.session.as_ref())
        .await;
    let executor = context.tools.executor_for(Some(context.agent_id.as_str()));
    if executor == crate::core::tools::ToolExecutorKind::Unavailable {
        return Ok((
            ToolResult::error("the selected tool executor is unavailable"),
            Vec::new(),
        ));
    }
    let nested = crate::core::tools::nested_dispatch().is_some();
    if executor == crate::core::tools::ToolExecutorKind::Ptc
        && !nested
        && execution.name != crate::core::tools::RUN_CODE_NAME
    {
        return Ok((
            ToolResult::error(format!(
                "only `run_code` is callable directly — call `{}` from inside a `run_code` program instead",
                execution.name
            )),
            Vec::new(),
        ));
    }
    if executor == crate::core::tools::ToolExecutorKind::Native
        && execution.name == crate::core::tools::RUN_CODE_NAME
    {
        return Ok((ToolResult::error("no tool named `run_code`"), Vec::new()));
    }
    let Some(tool) = context
        .tools
        .get_for(context.agent_id.as_str(), &execution.name)
        .or_else(|| {
            (execution.name == crate::core::tools::RUN_CODE_NAME)
                .then(|| context.tools.get(&execution.name))
                .flatten()
        })
    else {
        return Ok((
            ToolResult::error(format!("no tool named `{}`", execution.name)),
            Vec::new(),
        ));
    };
    if execution.name != crate::core::tools::RUN_CODE_NAME
        && let Some(resolved) = context
            .tools
            .resolve_step(context.agent_id.as_str(), &execution)
        && !resolved.admits(&execution.name)
    {
        if crate::document::tools::is_office_tool(&execution.name) {
            return Ok((
                crate::core::ask::to_tool_result(crate::core::ask::unknown_tool(
                    &execution.name,
                    None,
                )),
                Vec::new(),
            ));
        }
        return Ok((
            ToolResult::error(format!("no tool named `{}`", execution.name)),
            Vec::new(),
        ));
    }

    // The rules are the terminal, not a hook, because the terminal is what runs when no plugin has an opinion.
    let call = execution.clone();
    let rules = context.approval_rules.clone();
    let decision = context
        .bus
        .waterfall_scoped::<ToolPreExecute, _>(
            crate::core::events::agent_scope(context.agent_id.as_str()),
            execution.clone(),
            move |_args| {
                let call = call.clone();
                let rules = rules.clone();
                Box::pin(async move { decide_by_rules(rules.as_deref(), &call) })
            },
        )
        .await;
    let decision = match decision {
        PreToolDecision::Allow
            if context.permissions.as_ref().is_some_and(|p| {
                p.knobs().approval == crate::credentials::permissions::Approval::Always
            }) && matches!(
                execution.name.as_str(),
                "bash" | "write" | "edit" | "apply_patch" | "patch"
            ) =>
        {
            PreToolDecision::Ask {
                question: format!(
                    "approval policy requires confirmation for `{}`",
                    execution.name
                ),
            }
        }
        other => other,
    };

    let outside_granted = match decision {
        PreToolDecision::Allow => context
            .permissions
            .as_ref()
            .is_some_and(|state| state.knobs().sandbox == crate::shell::SandboxMode::Full),
        PreToolDecision::Deny { reason } => {
            return Ok((
                ToolResult::error(format!("tool `{}` denied: {reason}", execution.name)),
                Vec::new(),
            ));
        }
        PreToolDecision::Cancel => {
            return Err(LoopError::Cancelled);
        }
        PreToolDecision::Ask { question } => {
            if let Err(refusal) = ask_approver(
                context,
                &execution.name,
                &question,
                execution.call_id.as_str(),
            )
            .await
            {
                return Ok((refusal, Vec::new()));
            }
            true
        }
    };

    // Upstream evaluates guards after pre-execute policy and approval resolve.
    if let Some(reason) = context.tools.check_guards(&execution) {
        return Ok((
            ToolResult::error(format!("tool `{}` denied: {reason}", execution.name)),
            Vec::new(),
        ));
    }

    // The recorded call is durable before the body runs. A failed flush does not start the tool.
    if let Err(error) = context.session.flush().await {
        return Err(LoopError::Session(error));
    }
    notify_session_flush(context).await;
    if cancel.is_cancelled() {
        return Ok((
            crate::core::ask::to_tool_result(crate::core::ask::aborted_before_dispatch_outcome(
                None,
            )),
            Vec::new(),
        ));
    }
    let result = if execution.name == crate::core::tools::RUN_CODE_NAME {
        if let Some(owned) = owned {
            let nested_cancel = cancel.clone();
            let dispatch = crate::core::tools::NestedToolDispatch::new(move |nested| {
                let owned = Arc::clone(&owned);
                let nested_cancel = nested_cancel.clone();
                Box::pin(async move {
                    dispatch_owned(owned, nested, nested_cancel)
                        .await
                        .map(|(result, _)| result)
                        .map_err(|error| error.to_string())
                })
            })
            .with_bus(Arc::clone(&context.bus), context.agent_id.as_str());
            crate::core::tools::NESTED_TOOL_DISPATCH
                .scope(dispatch, async {
                    run_with_deadline(
                        context,
                        &execution,
                        Arc::clone(&tool),
                        cancel.clone(),
                        outside_granted,
                    )
                    .await
                })
                .await
        } else {
            run_with_deadline(
                context,
                &execution,
                Arc::clone(&tool),
                cancel.clone(),
                outside_granted,
            )
            .await
        }
    } else {
        run_with_deadline(
            context,
            &execution,
            Arc::clone(&tool),
            cancel.clone(),
            outside_granted,
        )
        .await
    };

    crate::document::tools::note_skill_result(
        context.agent_id.as_str(),
        &execution.name,
        &execution.arguments,
        result.is_error,
    );

    let args = PostExecuteArgs {
        execution: execution.clone(),
        result: result.clone(),
    };
    let decision = context
        .bus
        .waterfall_scoped::<ToolPostExecute, _>(
            crate::core::events::agent_scope(context.agent_id.as_str()),
            args,
            accept_terminal,
        )
        .await;

    Ok(match decision {
        PostToolDecision::Accept => (result, Vec::new()),
        PostToolDecision::AcceptWithContext {
            additional_contexts,
        } => (result, additional_contexts),
        PostToolDecision::Replace { content } => (ToolResult { content, ..result }, Vec::new()),
        PostToolDecision::Block { feedback } => (
            ToolResult {
                content: feedback,
                value: None,
                is_error: true,
                error: None,
                meta: result.meta,
            },
            Vec::new(),
        ),
    })
}

/// Runs a tool body, converting its error into a model-facing failure.
///
/// A tool error is not a loop error: the model asked for something that failed, and it should see
/// the failure and decide what to do. Only a cancellation escalates.
async fn run_body(
    tool: Arc<ToolDefinition>,
    execution: ToolExecution,
    cancel: CancellationToken,
    permissions: Option<Arc<crate::credentials::permissions::State>>,
    session_sandbox: Option<crate::shell::SandboxMode>,
    outside_granted: bool,
    escalation: Option<Arc<crate::sandbox::policy::ApproverBridge>>,
    workspace: Option<std::path::PathBuf>,
    cwd: Option<std::path::PathBuf>,
    working_directory: Option<Arc<tokio::sync::Mutex<crate::shell::working_dir::WorkingDirectory>>>,
    session: Option<Arc<dyn crate::session::Session>>,
    accepts_images: Option<bool>,
) -> ToolResult {
    if cancel.is_cancelled() {
        return crate::core::ask::to_tool_result(
            crate::core::ask::aborted_before_dispatch_outcome(None),
        );
    }

    let arguments: serde_json::Value = match serde_json::from_str(&execution.arguments) {
        Ok(value) => value,
        Err(error) => {
            return ToolResult::error(format!(
                "invalid arguments for `{}`: {error}",
                execution.name
            ));
        }
    };

    let mut context = ToolRunContext::new(execution, cancel);
    context.permissions = permissions;
    context.session_sandbox = session_sandbox;
    context.outside_granted = outside_granted;
    context.escalation = escalation;
    context.workspace = workspace;
    context.cwd = cwd;
    context.working_directory = working_directory;
    context.session = session;
    context.accepts_images = accepts_images;
    match (tool.execute)(arguments, context).await {
        Ok(result) => result,
        Err(error) => ToolResult::error(error.to_string()),
    }
}

/// The terminal for the post-execute waterfall: accept unless a layer replaces the result.
///
/// A free function rather than a closure because the waterfall's terminal must be `'static`.
fn accept_terminal(_args: PostExecuteArgs) -> BoxFut<PostToolDecision> {
    Box::pin(async { PostToolDecision::Accept })
}

impl LoopContext {
    fn clear_turn_finish(&self) {
        *self
            .turn_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn note_turn_finish(&self, reason: FinishReason) {
        let mut slot = self
            .turn_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*slot, Some(FinishReason::Length)) {
            return;
        }
        *slot = Some(reason);
    }

    fn halt_after_step(&self) -> bool {
        matches!(
            *self
                .turn_finish
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(FinishReason::Aborted | FinishReason::Error { .. })
        )
    }

    fn durable_turn_reason(&self) -> crate::session::TurnEndReason {
        match self
            .turn_finish
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            Some(FinishReason::Length) => crate::session::TurnEndReason::from(FinishReason::Length),
            Some(FinishReason::Aborted) => crate::session::TurnEndReason::Aborted {
                cause: "provider".to_owned(),
            },
            Some(FinishReason::Error { message }) => crate::session::TurnEndReason::Failed {
                message,
                code: "UNKNOWN".to_owned(),
            },
            Some(FinishReason::Stop | FinishReason::ToolCalls) | None => {
                crate::session::TurnEndReason::Completed
            }
        }
    }

    /// Mints a message id for this session.
    ///
    /// `msg-<n>` rather than a UUID: the counter is per-loop, the loop owns one session, and a
    /// monotonic id makes a log readable and diffable.
    #[must_use]
    pub fn next_message_id(&self) -> crate::util::brand::MessageId {
        let value = self
            .message_counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        crate::util::brand::MessageId::new(format!("msg-{value}")).unwrap_or_else(|_| {
            crate::util::brand::MessageId::new("msg-0").expect("constant is valid")
        })
    }
}
