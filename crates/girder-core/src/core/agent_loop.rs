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
    ToolPostExecute, ToolPreExecute, ToolRegistryView, ToolResult, ToolRunContext,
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
    /// The token budget ran out.
    ///
    /// A step rather than an error: running out of budget is an outcome a caller reports to a person, and an
    /// error would make it look like the harness broke.
    BudgetExhausted {
        /// How many tokens were spent.
        spent: u64,
    },

    /// A tool is about to run.
    ToolStarted {
        /// Call id.
        id: String,
        /// Tool name.
        name: String,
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

    /// The conversation has grown past what this model accepts.
    ///
    /// Reported before the request is sent, and with the number of tokens that have to go: a provider's own
    /// over-window error names a limit without saying how far past it the request was, which leaves the caller to
    /// guess whether to compact a little or a lot.
    #[error("the conversation is {excess} token(s) past what this model accepts")]
    OverBudget {
        /// How many tokens have to be removed.
        excess: u64,
    },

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
}

/// Whether a proposed step may run.
///
/// Upstream's `PreStepDecision`, reduced to the two outcomes this loop acts on. Replacing the
/// admitted messages is left to the inbox; a listener that wants to stop the step returns
/// [`Self::Reject`] and does not call `next`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreStepDecision {
    /// Run the step.
    Enter,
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

impl crate::Parallel for AgentCreated {
    const NAME: &'static str = "agent/created";
    type Args = AgentCreatedArgs;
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

impl crate::Parallel for AgentTurnStopping {
    const NAME: &'static str = "agent/turn-stopping";
    type Args = AgentTurnStoppingArgs;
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
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SystemPromptAssembleArgs {
    /// Agent the prompt is being built for.
    #[serde(rename = "agentId")]
    pub agent_id: String,
    /// The rendered prompt, which a listener may replace.
    pub prompt: String,
}

/// Waterfall around the rendered system prompt.
pub struct SystemPromptAssemble;

impl crate::Waterfall for SystemPromptAssemble {
    const NAME: &'static str = "system-prompt/assemble";
    type Args = SystemPromptAssembleArgs;
    type Out = String;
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

    /// What this turn may spend on tokens.
    ///
    /// Unlimited when the caller did not set one: a deployment that does not charge should not acquire a ceiling
    /// because a field was omitted.
    pub budget: crate::util::limits::Ceiling,
    /// What it has spent so far in this turn.
    ///
    /// A counter rather than a `Budget`, because a turn is the unit a ceiling applies to: a budget that outlived
    /// one turn would refuse a prompt because a previous prompt was expensive.
    pub spent: std::sync::atomic::AtomicU64,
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

    /// How many bytes of tool output one turn may add before the rest is trimmed.
    ///
    /// `spill_limit` bounds one result; this bounds the round. A model calling five tools that each return 100 KB
    /// produces 500 KB, which no per-result limit sees. `None` leaves the round unbounded, which is the behaviour
    /// before this field existed.
    pub round_output_limit: Option<usize>,

    /// Bytes of tool output this turn has added so far. Reset at the start of each turn.
    pub round_output_spent: std::sync::atomic::AtomicUsize,

    /// How many times one tool may be called in a turn, and how often it may fail in a row.
    ///
    /// A turn budget bounds how many turns happen and nothing bounds how many calls one tool receives within them: forty
    /// reads and forty shell invocations are the same shape to `max_turns` and a different situation to a person
    /// watching. `None` leaves it unbounded, which is the behaviour before this field existed.
    pub tool_limits: Option<crate::core::tool_limits::Limit>,

    /// The counts `tool_limits` needs, shared because the dispatch path does not own the context.
    pub tool_tracker: Option<std::sync::Mutex<crate::core::tool_limits::Tracker>>,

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

    /// Whether the opening message should be sent to the model for a title.
    ///
    /// Off unless a deployment asks: a test that records a prompt should not start a second model
    /// call, and a build with no provider still has the fallback title.
    pub refine_titles: bool,

    /// The settings watcher those counts are rebuilt from, when a deployment stores a ceiling.
    ///
    /// `None` means this loop was not given a settings store. A store that omits `tools.maxCalls`
    /// still installs a watcher, and the tracker stays unlimited until the key appears.
    pub tool_budget: Option<std::sync::Mutex<crate::core::tool_budget_config::Watcher<'static>>>,

    /// Remembers a read between calls, when the deployment enables it.
    ///
    /// `None` by default: a cache changes which syscall happens, and a deployment that did not ask for that should not
    /// get it. The whitelist inside `tool_cache` is what keeps a write out of it, but the decision to have one at all
    /// belongs here.
    pub tool_cache: Option<std::sync::Mutex<crate::core::tool_cache::Cache>>,

    /// How long one tool call may run before it is stopped.
    ///
    /// `None` leaves it unbounded, which is the behaviour before this field existed. A budget rather than a checked flag:
    /// the process layer already has 120-second timeouts per command, and what was missing was the deadline around the
    /// call itself.
    pub tool_timeout: Option<Arc<crate::core::tool_watchdog::Policy>>,

    /// Where a tool call's time is recorded, when a deployment collects traces.
    ///
    /// `None` costs one branch per phase: an observe-only instrument should not be on by default, and a deployment that
    /// wants it knows it does.
    pub tool_trace: Option<std::sync::Mutex<crate::core::tool_trace::Trace>>,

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
            budget: crate::util::limits::Ceiling::Unlimited,
            spent: std::sync::atomic::AtomicU64::new(0),
            turn_finish: std::sync::Mutex::new(None),
            current_step: std::sync::atomic::AtomicU64::new(0),
            spill: None,
            max_parallel_tool_calls: crate::core::ask::DEFAULT_MAX_PARALLEL,
            spill_limit: crate::spill::DEFAULT_SPILL_LIMIT,
            round_output_limit: None,
            round_output_spent: std::sync::atomic::AtomicUsize::new(0),
            tool_limits: None,
            tool_tracker: None,
            tool_budget: None,
            plan_sessions: None,
            team_sessions: None,
            prior_messages: Vec::new(),
            live_parents: None,
            repeat_chain: std::sync::Mutex::new(crate::core::repeat_reminder::Chain::new()),
            refine_titles: false,
            tool_cache: None,
            approver: None,
            pending_approvals: None,
            activity: None,
            permissions: None,
            session_sandbox: None,
            working_directory: None,
            approval_rules: None,
            tool_trace: None,
            tool_timeout: None,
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
        }
    }

    /// Collects where each tool call's time went.
    #[must_use]
    pub fn with_tool_trace(mut self, trace: crate::core::tool_trace::Trace) -> Self {
        self.tool_trace = Some(std::sync::Mutex::new(trace));
        self
    }

    /// Bounds how long one tool call may run.
    #[must_use]
    pub fn with_tool_timeout(mut self, policy: crate::core::tool_watchdog::Policy) -> Self {
        self.tool_timeout = Some(Arc::new(policy));
        self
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

    /// Enables remembering a read between calls.
    #[must_use]
    pub fn with_tool_cache(mut self, capacity: usize) -> Self {
        self.tool_cache = Some(std::sync::Mutex::new(crate::core::tool_cache::Cache::new(
            capacity,
        )));
        self
    }

    /// Bounds how many times one tool may be called in a turn.
    ///
    /// Built from the limits so the two cannot disagree: a tracker with its own ceiling and a field with another would
    /// be two answers to one question.
    #[must_use]
    pub fn with_tool_limits(mut self, limits: crate::core::tool_limits::Limit) -> Self {
        self.tool_tracker = Some(std::sync::Mutex::new(
            crate::core::tool_limits::Tracker::new(limits),
        ));
        self.tool_limits = Some(limits);
        self
    }

    /// Reads `tools.maxCalls` from `store` and keeps a watcher so a later write is seen.
    ///
    /// A missing key does not invent a ceiling: the tracker is unlimited until the key is present.
    /// An explicit value, including the stored default of three, is enforced.
    #[must_use]
    pub fn with_tool_budget(mut self, store: std::sync::Arc<dyn crate::SettingsStore>) -> Self {
        let watcher = crate::core::tool_budget_config::Watcher::from_arc(store);
        let limits = if watcher.configured() {
            watcher.limit()
        } else {
            crate::core::tool_limits::Limit::unlimited()
        };
        self.tool_budget = Some(std::sync::Mutex::new(watcher));
        self.with_tool_limits(limits)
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
    // Sanitised before anything else looks at the text, because everything downstream treats it as text: the budget
    // counts it, the spill store writes it, and the model reads it. An ANSI sequence is a terminal instruction rather
    // than content, and a bidi override is a disguise, so both are removed or marked before either can take effect.
    let blocks = sanitize_blocks(blocks);
    // The round is checked before the result, because the two answer different questions: `spill_limit` asks whether
    // one result is too large to keep, and this asks whether the turn has room for it. A turn that has already spent
    // its budget trims what follows even when each result is small, which no per-result limit can see.
    let blocks = match context.round_output_limit {
        Some(limit) => {
            let text: String = blocks
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            let remaining = limit.saturating_sub(
                context
                    .round_output_spent
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
            // Counted whether or not it is kept: the point of a round budget is that a result which was trimmed still
            // consumed the room it was trimmed for, and forgetting it would let a loop of trimmed results run forever.
            let _ = context
                .round_output_spent
                .fetch_add(text.len(), std::sync::atomic::Ordering::Relaxed);
            trim_to(blocks, remaining)
        }
        None => blocks,
    };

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

fn refresh_tool_budget(context: &LoopContext) {
    let Some(slot) = &context.tool_budget else {
        return;
    };
    let mut watcher = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !watcher.refresh() {
        return;
    }
    let limits = if watcher.configured() {
        watcher.limit()
    } else {
        crate::core::tool_limits::Limit::unlimited()
    };
    if let Some(tracker) = &context.tool_tracker {
        *tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            crate::core::tool_limits::Tracker::new(limits);
    }
}

async fn compact_history(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cancel: CancellationToken,
) {
    let Some(policy) = &context.compaction else {
        return;
    };
    let recorded: Vec<crate::session::message::Message> = messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            crate::session::message::Message::new(
                crate::util::brand::MessageId::new(format!("m{index}")).unwrap_or_else(|_| {
                    crate::util::brand::MessageId::new("m0").expect("a literal id is valid")
                }),
                recorded_role(message.role),
                crate::session::message::MessageSource::User {
                    form: None,
                    rpc_id: None,
                    client_time_zone: None,
                },
                message.content.clone(),
            )
        })
        .collect();

    let plan = policy.plan(recorded.as_slice());
    match plan {
        crate::compaction::hook::Plan::KeepAll | crate::compaction::hook::Plan::Refuse { .. } => {}
        crate::compaction::hook::Plan::Compact { keep, .. } => {
            let dropped: Vec<crate::session::message::Message> = recorded
                .iter()
                .enumerate()
                .filter(|(index, _)| !keep.contains(index))
                .map(|(_, message)| message.clone())
                .collect();
            let dropped_llm: Vec<Message> = messages
                .iter()
                .enumerate()
                .filter(|(index, _)| !keep.contains(index))
                .map(|(_, message)| message.clone())
                .collect();
            let kept: Vec<Message> = keep
                .into_iter()
                .filter_map(|index| messages.get(index).cloned())
                .collect();
            if kept.is_empty() || dropped.is_empty() {
                return;
            }
            let compaction_id = format!("compact-{}", crate::now_millis());
            let _ = context
                .session
                .append(SessionEvent::CompactionStart {
                    compaction_id: compaction_id.clone(),
                    trigger: "auto".to_owned(),
                })
                .await;
            let summary_text = match crate::compaction::collect_model_summary(
                Arc::clone(&context.provider),
                context.model.clone(),
                dropped_llm,
                cancel,
            )
            .await
            {
                Ok(model_summary) => crate::compaction::checkpoint_text(&model_summary),
                Err(_) => crate::compaction::summary::render(
                    &crate::compaction::summary::summarize(&dropped),
                ),
            };
            let shadowed: Vec<String> = dropped
                .iter()
                .map(|m| m.id.as_str().to_owned())
                .collect();
            if !summary_text.is_empty() {
                let _ = context
                    .session
                    .append(SessionEvent::CompactionCheckpoint {
                        id: compaction_id.clone(),
                        summary: summary_text.clone(),
                        shadowed,
                        trigger: "auto".to_owned(),
                    })
                    .await;
            }
            let _ = context
                .session
                .append(SessionEvent::CompactionEnd {
                    compaction_id,
                    outcome: "compacted".to_owned(),
                })
                .await;

            let mut next: Vec<Message> = (!summary_text.is_empty())
                .then(|| Message {
                    role: crate::llm::Role::User,
                    content: vec![ContentBlock::Text { text: summary_text }],
                    tool_call_id: None,
                })
                .into_iter()
                .collect();
            next.extend(kept);
            *messages = next;
        }
    }
}

/// Maps a wire role onto the recorded vocabulary.
///
/// The two enums are not in bijection: the wire form has `Tool` where the recorded form distinguishes `Developer` from
/// `User`, and it has no representation for a system prompt. Only the pairing rules matter for compaction, and for those
/// the three wire roles are enough, so the lossy direction is the one taken here and the loss is confined to this
/// adapter rather than to the recorded history.
fn recorded_role(role: crate::llm::Role) -> crate::session::message::Role {
    match role {
        crate::llm::Role::User => crate::session::message::Role::User,
        crate::llm::Role::Assistant => crate::session::message::Role::Assistant,
        crate::llm::Role::Tool => crate::session::message::Role::Developer,
    }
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

        // The first user message is durable before any turn starts, unless the caller already
        // recorded it.
        // The prompt is durable, but not here: upstream opens `turn/start` *before* claiming the
        // input, and a `user/message` written first makes a replay show the user speaking before the
        // turn that carries their message began. It is emitted inside the first iteration instead.
        let mut prompt_pending = context.record_prompt;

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

            // The budget gates the next turn, not the one that already ran: a spend cannot be undone, so the
            // useful moment to refuse is before more is spent. The refusal is its own closed turn. Leaving
            // it unwritten made "the budget ran out" indistinguishable from a crash that stopped between
            // `turn/start` and `turn/end`.
            if !context.has_budget() {
                let _ = context.session.append(SessionEvent::TurnStart { turn }).await;
                if prompt_pending {
                    if let Err(error) = admit_opening_prompt(&context, &messages).await {
                        yield Err(error);
                        return;
                    }
                }
                let _ = context
                    .session
                    .append(SessionEvent::TurnEnd {
                        turn,
                        reason: crate::session::TurnEndReason::Budget,
                    })
                    .await;
                yield Ok(LoopStep::BudgetExhausted {
                    spent: context
                        .spent
                        .load(std::sync::atomic::Ordering::Relaxed),
                });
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
            yield Ok(LoopStep::TurnStarted { turn });

            // The prompt lands after `turn/start` and only once: a later turn is a continuation and
            // must not re-record what the user already said.
            //
            // `prompt_pending` is false when the caller already wrote it — the RPC runtime does,
            // before spawning, so a prompt is durable even if the model never answers.
            if prompt_pending {
                prompt_pending = false;
                if let Err(error) = admit_opening_prompt(&context, &messages).await {
                    yield Err(error);
                    return;
                }
            }

            // Compacted before the step, not after: a step that ran on an oversized history would pay for the
            // window it was about to exceed, and the provider would refuse the request rather than the loop
            // shrinking it.
            compact_history(&context, &mut messages, cancel.clone()).await;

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

            // Input queued for the next turn continues the conversation even when this turn ended
            // without tools. A user who typed while the model was answering expects that message to
            // be answered, and ending here would silently drop it.
            let mut queued = context
                .agent
                .as_ref()
                .map_or_else(Vec::new, |agent| agent.take_queued_turn());
            // A steer that arrived after the last model step still belongs to the person. The step
            // loop already consumed steers that landed on a step boundary.
            if let Some(agent) = &context.agent {
                queued.extend(agent.take_queued_step());
            }

            if !queued.is_empty() {
                reset_repeat(&context);
                for message in &queued {
                    let _ = context.session.append(SessionEvent::UserMessage {
                        message: message.clone(),
                    }).await;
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
                    messages.push(Message::new(
                        Role::User,
                        message.content.clone(),
                    ));
                }
                // No `TurnStarted` here: the next iteration of the outer loop writes `turn/start`
                // itself. Yielding one as well produced two `turn/start` records for one
                // `turn/end`, which a replay reads as a turn that began twice.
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
            if queued.is_empty() && !goal_continued {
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
        return true;
    }
    record_turn_failure(context, turn, error).await;
    false
}

/// Writes `turn/end` for a turn that failed, and publishes `agent/error`.
///
/// A cancellation writes nothing: `turn/start` with no `turn/end` is the interrupted-turn marker.
async fn record_turn_failure(context: &LoopContext, turn: u64, error: &LoopError) {
    if matches!(error, LoopError::Cancelled) {
        // A cancelled turn deliberately writes no closer: the `turn/start` with no `turn/end` is the
        // marker `open_turn`, `digest_session` and `session.state.interrupted` read as "stopped
        // inside a turn", and `tests/cancel_e2e.rs` pins it. The repair happens when the session is
        // next prompted, where `run_blocks` closes the open turn before building its transcript.
        return;
    }

    // A failed step owes its log the results of the calls it never answered, and the `step/end` that
    // `run_steps` skipped when `?` carried the error out. Written before the `turn/end` below, for
    // two reasons: order, because a result that followed its turn's closer would fold into the wrong
    // turn; and reachability, because the `turn/end` this function is about to write closes the turn,
    // and after it lands the resume-time repair in `run_blocks` sees no open turn and would never
    // touch these calls again. Upstream splits the same work the same way -- pending results in the
    // step's `catch`, `step/end` in its `finally`, the turn's reason decided by the turn.
    if let Ok(events) = context.session.replay().await {
        for closer in crate::core::surface::open_step_closers(
            &events,
            crate::core::surface::OpenTurnCloseCause::Interrupted,
        ) {
            let _ = context.session.append(closer).await;
        }
    }

    let code = match error {
        LoopError::Stalled => "TIMEOUT".to_owned(),
        LoopError::Llm(crate::llm::LlmError::Provider(msg)) => {
            classify_provider_error(msg).unwrap_or_else(|| "UNKNOWN".to_owned())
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
                },
                |_args| Box::pin(async { PreStepDecision::Enter }),
            )
            .await;
        if decision == PreStepDecision::Reject {
            return Err(LoopError::Blocked);
        }
        let _ = context
            .session
            .append(SessionEvent::StepStart {
                turn,
                step: step_index,
            })
            .await;
        if let Some(agent) = &context.agent {
            for message in agent.take_queued_step() {
                let _ = context
                    .session
                    .append(SessionEvent::UserMessage {
                        message: message.clone(),
                    })
                    .await;
                messages.push(Message::new(Role::User, message.content));
            }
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
        if context.halt_after_step() || !finished || !ran_tools {
            return Ok(());
        }
    }
}

/// Runs one turn: stream, assemble, dispatch tools.
///
/// Yields steps and appends to `messages` so the caller can decide whether to continue. Split out
/// of [`run`] because the streaming and tool dispatch are two concerns and joining them made one
/// function unreadable.
/// The modification time of the file a `read` call names, when it names one.
///
/// Read from the arguments rather than from the tool's own report: the result carries no version, so the cache would
/// otherwise have no way to notice an edit between two reads. An absent or unparseable path yields `None`, which the
/// cache treats as "cannot verify" and therefore as a miss.
fn read_mtime(execution: &ToolExecution) -> Option<u64> {
    let arguments: serde_json::Value = serde_json::from_str(&execution.arguments).ok()?;
    let path = arguments
        .get("file_path")
        .or_else(|| arguments.get("path"))?
        .as_str()?;
    let metadata = std::fs::metadata(path).ok()?;
    metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
}

/// Appends what the error suggests trying, when the module recognises it.
///
/// Nothing is added for an unrecognised error: a guess that is usually right teaches a model to follow it when it is
/// wrong, which is worse than the model reading the message itself.
fn with_recovery_hint(tool: &str, blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    let text: String = blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let suggestion = girder_core::suggest_recovery(tool, &text);
    if suggestion.actions.is_empty() {
        return blocks;
    }
    let mut hint = String::from("\n\nWhat to try:");
    for action in &suggestion.actions {
        hint.push_str("\n- ");
        hint.push_str(&action.describe);
    }
    let mut out = blocks;
    out.push(ContentBlock::Text { text: hint });
    out
}

/// Removes or marks the characters in a result that are instructions rather than text.
///
/// Only text blocks: an image or file block carries an attachment id, which is a name this layer chose and not content a
/// tool produced.
fn sanitize_blocks(blocks: Vec<ContentBlock>) -> Vec<ContentBlock> {
    blocks
        .into_iter()
        .map(|block| match block {
            ContentBlock::Text { text } => ContentBlock::Text {
                text: crate::guard::text_safety::sanitize(&text),
            },
            other => other,
        })
        .collect()
}

/// Keeps at most `limit` bytes of a result, on a character boundary.
///
/// Truncation rather than removal: a result the model cannot see is a tool call that appears to have returned nothing,
/// which is a different claim from one whose output was cut. The marker says which happened.
fn trim_to(blocks: Vec<ContentBlock>, limit: usize) -> Vec<ContentBlock> {
    let mut spent: usize = 0;
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let ContentBlock::Text { text } = block else {
            // A non-text block is not free, and treating it as free is how a turn fills up with attachments and then
            // overflows: an image is tokens at the provider even when this layer sees only a reference. It costs a fixed
            // estimate -- the real size lives in the attachment service and never reaches here -- and it is kept whole,
            // because half a reference is an unreachable attachment rather than a smaller one.
            spent = spent.saturating_add(crate::core::tool_output_view::block_cost(&block));
            out.push(block);
            continue;
        };
        let room = limit.saturating_sub(spent);
        if text.len() <= room {
            spent += text.len();
            out.push(ContentBlock::Text { text });
            continue;
        }
        // A boundary, so a multi-byte character is never split into a replacement character.
        let mut cut = room;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        out.push(ContentBlock::Text {
            text: format!(
                "{}\n\n[output trimmed: this turn had {limit} bytes of tool output left]",
                &text[..cut]
            ),
        });
        spent = limit;
    }
    out
}

/// How far past the model's input allowance a request is, if it is past at all.
///
/// A free function rather than a block inside `turn_stream`, which was already at the length the linter enforces and
/// whose job is streaming rather than arithmetic.
fn over_budget(
    window: Option<u64>,
    max_output_tokens: Option<u32>,
    messages: &[crate::llm::Message],
    tools: &[crate::llm::ToolSchema],
) -> Option<u64> {
    // A provider whose window nobody stated cannot be checked, so it is not: refusing on a guess would make an
    // unconfigured model unusable.
    let window = window?;
    let usage = crate::context::budget::Usage {
        // No system prompt is assembled at this layer, so there is nothing to measure here. A caller that grows one
        // passes it through `LoopContext`.
        system: 0,
        messages: messages
            .iter()
            // `estimate_blocks` rather than `estimate_message`, because the request carries `crate::llm::Message` and the
            // estimator is written against the session's own message type. The difference is the role overhead, which
            // the budget's margin absorbs.
            .map(|message| crate::llm::token_meter::estimate_blocks(&message.content))
            .sum(),
        // Through `token_projection_gap`, which prices the catalogue **as a catalogue**. Summing the
        // three fields per tool undercounts by the JSON structure a request actually carries: the
        // keys, the braces, the commas, and one block of framing for the array itself. Measured on a
        // two-tool catalogue, the per-field sum was 40 and the catalogue 65 -- a 62% underestimate,
        // which is the difference between "this request fits" and "the provider refuses it".
        tools: crate::llm::token_projection::estimate_tools(tools),
    };
    let budget = crate::context::budget::Budget {
        window,
        reserve_output: u64::from(max_output_tokens.unwrap_or(4096)),
        // A margin rather than the exact allowance: the estimate is a character heuristic, and a check that refused at
        // the exact number would reject requests the model would have accepted.
        margin: window / 20,
    };
    match crate::context::budget::check(&budget, &usage) {
        crate::context::budget::Decision::Fits => None,
        crate::context::budget::Decision::Over { excess } => Some(excess),
    }
}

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
    guidance: &str,
    turn: u64,
    step: u64,
) {
    if context.routes.is_some() || context_window.is_some() {
        let latest_context = session_events.iter().rev().find_map(|event| match event {
            SessionEvent::RequestContext {
                provider,
                model,
                context_window,
            } => Some((provider.as_str(), model.as_str(), *context_window)),
            _ => None,
        });
        if latest_context
            != Some((
                selection.provider.as_str(),
                selection.model.as_str(),
                context_window,
            ))
        {
            let _ = context
                .session
                .append(SessionEvent::RequestContext {
                    provider: selection.provider.clone(),
                    model: selection.model.clone(),
                    context_window,
                })
                .await;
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
        let header = crate::llm::request_header::canonical_header(
            &crate::llm::request_header::EpochHeader {
                config: cfg,
                adapter_defaults: None,
                tools: (!tool_schemas.is_empty()).then_some(tool_schemas.to_vec()),
            },
        );
        let header_changed = match crate::llm::request_header::request_header_of(session_events) {
            Some(prev) => !crate::llm::request_header::header_equals(&prev, &header),
            None => true,
        };
        if header_changed && let Ok(value) = serde_json::to_value(&header) {
            let _ = context
                .session
                .append(SessionEvent::RequestHeader { header: value })
                .await;
        }
    }

    if !guidance.is_empty() {
        let latest_system = session_events.iter().rev().find_map(|event| match event {
            SessionEvent::SystemMessage { message, .. } => Some(message.text()),
            _ => None,
        });
        if latest_system.as_deref() != Some(guidance) {
            let _ = context
                .session
                .append(SessionEvent::SystemMessage {
                    turn,
                    step,
                    message: crate::session::message::Message::system(
                        context.next_message_id(),
                        guidance,
                    ),
                })
                .await;
        }
    }
}

fn recorded_offloads(events: &[SessionEvent]) -> std::collections::HashSet<String> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::ImageOffload { attachments } => Some(attachments.iter().cloned()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// How many oldest images a provider failure asked to drop.
///
/// The code is upstream's `IMAGE_OFFLOAD_REQUIRED`. A count rides along as `offload_images=N` when
/// the provider named one; a bare code still drops the oldest image so the retry can make progress.
fn image_offload_count(error: &crate::llm::LlmError) -> Option<usize> {
    let crate::llm::LlmError::Provider(message) = error else {
        return None;
    };
    if !message.contains(crate::llm::extra::IMAGE_OFFLOAD_REQUIRED) {
        return None;
    }
    for marker in ["offload_images=", "offload_images:"] {
        let Some(rest) = message.split(marker).nth(1) else {
            continue;
        };
        let digits: String = rest
            .trim_start()
            .chars()
            .take_while(|char| char.is_ascii_digit())
            .collect();
        if let Ok(count) = digits.parse::<usize>() {
            if count > 0 {
                return Some(count);
            }
        }
    }
    Some(1)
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

        let tool_schemas = context.tools.schemas();
        // Checked before the request exists, because the alternative is learning from the provider.
        if let Some(excess) = over_budget(
            active_window,
            active_max_output,
            messages.as_slice(),
            &tool_schemas,
        ) {
            yield Err(LoopError::OverBudget { excess });
            return;
        }

        // A recorded offload stays in force for every later request. A provider that answers
        // `IMAGE_OFFLOAD_REQUIRED` drops the oldest remaining images once and is asked again.
        let mut offload_attempted = false;
        let mut request_failures = 0u32;
        let mut retry_draws = 0u64;
        let (stream, request_guidance, request_events) = loop {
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
            let session_events = context.session.replay().await.unwrap_or_default();
            let planning =
                crate::core::plan_mode::session_is_planning(context.session.as_ref()).await;
            let team = crate::team::agent_teams::is_enabled(&session_events);
            // The system prompt is assembled through the ordered section registry rather than
            // concatenated here, so a section ported later lands where upstream puts it instead of
            // wherever the next `push_str` happens to go. Registration order is irrelevant — the
            // numbers decide — which is the property the ad-hoc concatenation did not have.
            let mut prompt = crate::core::system_prompt::Registry::new();
            let mounted_tools: Vec<String> = tool_schemas.iter().map(|schema| schema.name.clone()).collect();
            crate::core::system_prompt::contribute_mounted(&mut prompt, &mounted_tools);
            prompt.variable("model", Some(selection.model.clone()));
            prompt.section(
                crate::core::system_prompt::SectionSpec::new(
                    "deployment:persona-prefix",
                    crate::core::system_prompt::section_order::DEPLOYMENT_PERSONA_PREFIX,
                    "You are a coding agent powered by the {{model}} model.",
                ),
            );
            // These facts change with the session and must stay out of the reusable prompt
            // sections. Upstream renders them as a replacing snapshot so a changed directory or
            // policy does not leave the model with two contradictory instructions.
            let working_directory = if let Some(state) = &context.working_directory {
                Some(state.lock().await.current().to_owned())
            } else {
                None
            };
            if let Some(cwd) = working_directory.as_deref() {
                prompt
                    .context(crate::core::system_prompt::ContextSpec::new(
                        crate::shell::working_dir::CONTEXT_NAME,
                        crate::core::system_prompt::context_order::WORKING_DIRECTORY,
                        crate::shell::working_dir::context_text(cwd),
                    )
                    .literal()
                    .required())
                    .expect("working-directory context name is unique");
            }
            let sandbox = context
                .session_sandbox
                .or_else(|| context.permissions.as_ref().map(|state| state.knobs().sandbox));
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
                    .context(crate::core::system_prompt::ContextSpec::new(
                        "sandbox:policy",
                        crate::core::system_prompt::context_order::SANDBOX_POLICY,
                        text,
                    )
                    .literal())
                    .expect("sandbox context name is unique");
            }
            if let Some(approval) = context
                .permissions
                .as_ref()
                .map(|state| state.knobs().approval)
            {
                let text = if approval
                    == crate::credentials::permissions::Approval::Never
                {
                    "Approval prompts are disabled in this session: actions that require approval are rejected automatically — do not request sandbox escalation (do not set `sandbox_permissions`)."
                } else {
                    "Approval prompts are enabled in this session: operations that require approval may ask through the configured answerers; without an available answerer, the request fails closed."
                };
                prompt
                    .context(crate::core::system_prompt::ContextSpec::new(
                        "approval:policy",
                        crate::core::system_prompt::context_order::APPROVAL_POLICY,
                        text,
                    )
                    .literal())
                    .expect("approval context name is unique");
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
                    // Static prose this build does not template. Literal rather than interpolated
                    // so a future `{{` in the text is prose, and so rendering has no error path.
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
            if let Some(zone_line) = request_time_zone_guidance(&session_events) {
                prompt.section(
                    crate::core::system_prompt::SectionSpec::new(
                        TIME_ZONE_SECTION,
                        TIME_ZONE_ORDER,
                        zone_line,
                    )
                    .literal(),
                );
            }
            // Every section above is literal and no variable is registered, so interpolation — the
            // only thing `render` refuses for — cannot run. An empty prompt stays empty, which is
            // what leaves `system_prompt` unset rather than sending a blank system field.
            let guidance = prompt.render().unwrap_or_default();
            let context_snapshot = prompt.context_snapshot().unwrap_or_default();
            if !context_snapshot.is_empty() {
                let context_message = Message::new(
                    Role::User,
                    vec![ContentBlock::Text {
                        text: context_snapshot,
                    }],
                );
                let insertion = request
                    .messages
                    .iter()
                    .rposition(|message| message.role == Role::User)
                    .unwrap_or(request.messages.len());
                request.messages.insert(insertion, context_message);
            }
            let mut system_prompt = (!guidance.is_empty()).then_some(guidance.clone());
            if let Some(text) = system_prompt.clone() {
                let assembled = context
                    .bus
                    .waterfall_scoped::<SystemPromptAssemble, _>(
                        crate::core::events::agent_scope(context.agent_id.as_str()),
                        SystemPromptAssembleArgs {
                            agent_id: context.agent_id.as_str().to_owned(),
                            prompt: text,
                        },
                        |args| Box::pin(async move { args.prompt }),
                    )
                    .await;
                system_prompt = if assembled.is_empty() {
                    None
                } else {
                    Some(assembled)
                };
            }
            if let Some(system_prompt) = system_prompt {
                request = request.with_system_prompt(system_prompt);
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
            match active_provider.stream(request, cancel.clone()).await {
                Ok(stream) => {
                    // A provider may return successfully after cancellation when its own future
                    // cannot observe the token while waiting for a response. Do not turn that
                    // late response into a successful turn.
                    if cancel.is_cancelled() {
                        yield Err(LoopError::Cancelled);
                        return;
                    }
                    break (stream, guidance, session_events);
                }
                Err(crate::llm::LlmError::Cancelled) => {
                    yield Err(LoopError::Cancelled);
                    return;
                }
                Err(error) => {
                    if !offload_attempted
                        && let Some(count) = image_offload_count(&error)
                    {
                        offload_attempted = true;
                        let removed = crate::session::content_projection::offload_oldest_images(
                            messages, count,
                        );
                        if !removed.is_empty() {
                            if let Err(error) = context
                                .session
                                .append(SessionEvent::ImageOffload {
                                    attachments: removed,
                                })
                                .await
                            {
                                yield Err(LoopError::Session(error));
                                return;
                            }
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

        let assistant = match AssistantMessage::from_chunks(chunks) {
            Ok(message) => message,
            Err(error) => {
                yield Err(LoopError::Assemble(error));
                return;
            }
        };
        record_request_metadata(
            context,
            &request_events,
            &selection,
            active_window,
            active_max_output,
            &tool_schemas,
            &request_guidance,
            turn,
            step_index,
        )
        .await;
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

            // Checked after recording, so a session that overspent says what it spent rather than only that it
            // stopped. The spend cannot be undone, which is why the next step is the one refused.
            context.record_spend(input.saturating_add(output));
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
    let result = dispatch(context, execution, cancel.clone()).await?;
    let is_error = result.is_error;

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
    // A failed tool is where a model most often repeats itself: the error names what went wrong and not what to
    // do instead, so "change what the call depends on" was advice without a next move. Appended rather than
    // substituted, because the tool's own words are the evidence and the suggestion is a reading of them.
    let blocks = if is_error {
        with_recovery_hint(name, blocks)
    } else {
        blocks
    };
    // The log and the person keep the full result. The model sees the same head-and-tail
    // cut a replay applies, so a later step and a later turn agree.
    let shown = crate::core::tool_result_pruning::prune_blocks(&blocks);
    Ok(SettledCall {
        blocks,
        shown,
        is_error,
    })
}

/// What the tool-call budget says about one call, before it is recorded as having happened.
///
/// `Some` is the refusal text the model reads instead of a result.
fn admit_call(context: &Arc<LoopContext>, name: &str) -> Option<String> {
    // Checked before the call is recorded, so a refused call does not appear in the log as one that happened.
    // The count still rises: a model that asked fifty times should be visible as having asked fifty times, not
    // as having asked five and been silently ignored.
    refresh_tool_budget(context);
    let tracker = context.tool_tracker.as_ref()?;
    let verdict = tracker
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .record(name, true);
    match verdict {
        // Admitted; the failure count is corrected below if the call fails.
        crate::core::tool_limits::Verdict::Allow => None,
        refused => Some(refused.explain()),
    }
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
                });
                let _ = context
                    .session
                    .append(SessionEvent::ToolCall {
                        id: id.clone(),
                        name: (*name).to_owned(),
                        arguments: (*arguments).to_owned(),
                    })
                    .await;

                if let Some(text) = admit_call(context, name) {
                    let _ = context
                        .session
                        .append(SessionEvent::ToolResult {
                            id: id.clone(),
                            content: vec![ContentBlock::Text { text: text.clone() }],
                            is_error: true,
                        })
                        .await;
                    yield Ok(LoopStep::ToolFinished {
                        id: id.to_string(),
                        content: vec![ContentBlock::Text { text }],
                        is_error: true,
                    });
                    if let Some(reminder) = note_repeat(context, name, arguments) {
                        reminders.push(reminder);
                    }
                    continue;
                }

                let directory_before = recorded_directory(context).await;
                let settled = match settle_one(context, id, name, arguments, cancel).await {
                    Ok(settled) => settled,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
                record_directory_move(context, directory_before.as_deref()).await;

                let _ = context
                    .session
                    .append(SessionEvent::ToolResult {
                        id: id.clone(),
                        content: settled.blocks.clone(),
                        is_error: settled.is_error,
                    })
                    .await;
                yield Ok(LoopStep::ToolFinished {
                    id: id.to_string(),
                    is_error: settled.is_error,
                    content: settled.blocks,
                });

                // A tool message records which call it answers. Without the call id the provider cannot
                // emit a `tool_result` block, and the API rejects the following request: every
                // `tool_use` must be answered by the very next message.
                messages.push(Message::tool_result(id.clone(), settled.shown));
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
            let mut refused: std::collections::BTreeMap<usize, String> =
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
                    });
                    let _ = context
                        .session
                        .append(SessionEvent::ToolCall {
                            id: id.clone(),
                            name: (*name).to_owned(),
                            arguments: (*arguments).to_owned(),
                        })
                        .await;

                    if let Some(text) = admit_call(context, name) {
                        refused.insert(next_to_start, text);
                        next_to_start += 1;
                        continue;
                    }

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
                if pool.is_empty()
                    && !settled.contains_key(&committed)
                    && !refused.contains_key(&committed)
                {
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
                    if let Some(text) = refused.remove(&committed) {
                        let _ = context
                            .session
                            .append(SessionEvent::ToolResult {
                                id: id.clone(),
                                content: vec![ContentBlock::Text { text: text.clone() }],
                                is_error: true,
                            })
                            .await;
                        yield Ok(LoopStep::ToolFinished {
                            id: id.to_string(),
                            content: vec![ContentBlock::Text { text }],
                            is_error: true,
                        });
                        if let Some(reminder) = note_repeat(context, name, arguments) {
                            reminders.push(reminder);
                        }
                        committed += 1;
                        continue;
                    }
                    let Some(call) = settled.remove(&committed) else {
                        break;
                    };
                    let _ = context
                        .session
                        .append(SessionEvent::ToolResult {
                            id: id.clone(),
                            content: call.blocks.clone(),
                            is_error: call.is_error,
                        })
                        .await;
                    yield Ok(LoopStep::ToolFinished {
                        id: id.to_string(),
                        is_error: call.is_error,
                        content: call.blocks,
                    });
                    messages.push(Message::tool_result(id.clone(), call.shown));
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
                    });
                    let _ = context
                        .session
                        .append(SessionEvent::ToolCall {
                            id: id.clone(),
                            name: (*name).to_owned(),
                            arguments: (*arguments).to_owned(),
                        })
                        .await;
                    if let Some(text) = admit_call(context, name) {
                        let _ = context
                            .session
                            .append(SessionEvent::ToolResult {
                                id: id.clone(),
                                content: vec![ContentBlock::Text { text: text.clone() }],
                                is_error: true,
                            })
                            .await;
                        yield Ok(LoopStep::ToolFinished {
                            id: id.to_string(),
                            content: vec![ContentBlock::Text { text }],
                            is_error: true,
                        });
                        if let Some(reminder) = note_repeat(context, name, arguments) {
                            reminders.push(reminder);
                        }
                        continue;
                    }
                    let before = recorded_directory(context).await;
                    let call = match settle_one(context, id, name, arguments, cancel).await {
                        Ok(call) => call,
                        Err(error) => {
                            yield Err(error);
                            return;
                        }
                    };
                    record_directory_move(context, before.as_deref()).await;
                    let _ = context
                        .session
                        .append(SessionEvent::ToolResult {
                            id: id.clone(),
                            content: call.blocks.clone(),
                            is_error: call.is_error,
                        })
                        .await;
                    yield Ok(LoopStep::ToolFinished {
                        id: id.to_string(),
                        is_error: call.is_error,
                        content: call.blocks,
                    });
                    messages.push(Message::tool_result(id.clone(), call.shown));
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
) -> Option<ToolResult> {
    let call = execution.clone();
    let permissions = context.permissions.clone();
    let session_sandbox = context.session_sandbox;
    let working_directory = context.working_directory.clone();
    let session = Arc::clone(&context.session);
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
                        )
                        .await
                    })
                },
            )
            .await
    };
    // Around the call rather than checked after it: a future that never completes never returns control, and the
    // cancellation token is only read between steps -- which is exactly what a hung tool prevents.
    let Some(policy) = context.tool_timeout.as_ref() else {
        return Some(body.await);
    };
    let budget = std::time::Duration::from_millis(policy.timeout_for(&execution.name));
    tokio::time::timeout(budget, body).await.ok()
}

/// Records one phase's duration, when a trace collector is present.
///
/// A function rather than inline code because the three call sites would otherwise each spell the "is there a collector"
/// check, and because the elapsed time is computed from a monotonic clock rather than the wall clock -- a phase duration
/// should not change because the system time did.
fn note_phase(context: &LoopContext, phase: crate::core::tool_trace::Phase, started_ms: u64) {
    let Some(trace) = &context.tool_trace else {
        return;
    };
    let elapsed = girder_core::now_millis().saturating_sub(started_ms);
    if let Ok(mut trace) = trace.lock() {
        trace.record(phase, elapsed);
    }
}

/// Invalidates whatever the cache may now be wrong about.
///
/// A free function because `dispatch` is at the length the linter enforces, and because the "after the body, whatever
/// happened" part is the whole reason this is safe.
fn invalidate_after(context: &LoopContext, execution: &ToolExecution) {
    let Some(cache) = &context.tool_cache else {
        return;
    };
    let effect = girder_core::cache_effect(&execution.name, &execution.arguments);
    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    girder_core::apply_cache_effect(&effect, &mut cache);
}

/// What to tell a model whose tool ran out of time.
///
/// The plan decides the wording, because the three answers are genuinely different instructions: retry the call, stop and
/// tell the user, or stop and ask whether to try again. A single "it timed out" makes the model choose, and it chooses
/// retry.
fn stopped_message(tool: &str) -> String {
    // A timeout is the one failure that carries real uncertainty: the tool may have run halfway.
    // What to do about it depends on whether repeating it is safe, which is a question the tool's
    // name answers and this line does not guess.
    let idempotent = matches!(
        girder_core::tool_idempotency(tool),
        girder_core::Idempotency::Safe
    );
    let failure = girder_core::RetryFailure {
        tool: tool.to_owned(),
        attempt: 1,
        kind: girder_core::RetryKind::Timeout,
    };
    let plan = girder_core::plan_tool_retry(&failure, idempotent, 1);
    timeout_message(tool, &plan)
}

fn timeout_message(tool: &str, plan: &girder_core::RetryPlan) -> String {
    match plan {
        girder_core::RetryPlan::Retry { after_ms, .. } => format!(
            "`{tool}` did not finish within its budget and was stopped. Calling it again is safe; wait about {after_ms} ms."
        ),
        girder_core::RetryPlan::Ask { why } => format!(
            "`{tool}` did not finish within its budget and was stopped partway through, so whether it changed anything is \
             unknown. {why} Ask the user before calling it again."
        ),
        girder_core::RetryPlan::GiveUp { why } => {
            format!("`{tool}` did not finish within its budget and was stopped. {why}")
        }
    }
}

/// What to tell a model that named a tool this build does not have.
///
/// The name is echoed and a near miss is suggested. Nothing is suggested when no candidate is close: a plausible guess
/// teaches a model to follow it when it is wrong, and `name_suggest` bounds the distance so a name that is really a
/// parameter value does not make the search expensive.
fn unknown_tool_message(context: &LoopContext, name: &str) -> String {
    let available: Vec<String> = context
        .tools
        .schemas()
        .into_iter()
        .map(|schema| schema.name)
        .collect();
    girder_core::suggest_tool_name(name, &available)
        .unwrap_or_else(|| format!("no tool named `{name}`"))
}

/// A cached answer for this call, when one is fresh.
///
/// A function rather than a block, because `dispatch` is at the length the linter enforces and because the ordering reason
/// -- the lookup runs before the waterfall, so a hit never reaches a permission hook -- deserves its own comment.
fn cached_result(context: &LoopContext, execution: &ToolExecution) -> Option<ToolResult> {
    let key = crate::core::tool_cache::is_cacheable(&execution.name)
        .then(|| crate::core::tool_cache::Key::of(&execution.name, &execution.arguments))?;
    let cache = context.tool_cache.as_ref()?;
    let mtime = read_mtime(execution);
    let hit = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key, mtime)
        .map(|entry| (entry.text.clone(), entry.is_error))?;
    Some(if hit.1 {
        ToolResult::error(hit.0)
    } else {
        ToolResult::text(hit.0)
    })
}

pub async fn dispatch(
    context: &LoopContext,
    execution: ToolExecution,
    cancel: CancellationToken,
) -> Result<ToolResult, LoopError> {
    let Some(tool) = context.tools.get(&execution.name) else {
        // The name is echoed today and nothing else: no candidate, no direction. A model that typed a plausible variant
        // of a real tool gets told only that it was wrong, which is how the same mistake repeats with a different
        // spelling.
        return Ok(ToolResult::error(unknown_tool_message(
            context,
            &execution.name,
        )));
    };

    if let Some(hit) = cached_result(context, &execution) {
        return Ok(hit);
    }

    // Timed around the waterfall, because a five-second approval and a five-second tool are the same number in a total and
    // opposite conclusions about what to change. Recorded on the context so a caller that collects traces can see where
    // the time went; nothing here decides anything based on it.
    let deciding_started = girder_core::now_millis();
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
                "bash"
                    | "write"
                    | "edit"
                    | "apply_patch"
                    | "patch"
                    | "move_path"
                    | "copy_path"
                    | "delete_path"
                    | "make_dir"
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
            return Ok(ToolResult::error(format!(
                "tool `{}` denied: {reason}",
                execution.name
            )));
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
                return Ok(refusal);
            }
            true
        }
    };

    note_phase(
        context,
        crate::core::tool_trace::Phase::Deciding,
        deciding_started,
    );
    // The recorded call is durable before the body runs. A failed flush does not start the tool.
    if let Err(error) = context.session.flush().await {
        return Err(LoopError::Session(error));
    }
    notify_session_flush(context).await;
    if cancel.is_cancelled() {
        return Ok(ToolResult::error(
            "Error: tool call aborted before dispatch",
        ));
    }
    let executing_started = girder_core::now_millis();
    // The execute waterfall wraps the body, and the deadline wraps that.
    let Some(result) = run_with_deadline(
        context,
        &execution,
        Arc::clone(&tool),
        cancel.clone(),
        outside_granted,
    )
    .await
    else {
        // The deadline fired after the body had started, so the tool may have changed something.
        // `stopped_message` derives whether a retry is safe from the tool's idempotency and says so;
        // `tools_final_gap` supplies the outcome kind and the abort identity. Neither alone is
        // enough: the kind without the advice lets a model duplicate a side effect, and the advice
        // without the identity is a sentence no client can branch on.
        return Ok(crate::core::ask::to_tool_result(
            crate::core::ask::aborted_outcome_advising(None, &stopped_message(&execution.name)),
        ));
    };

    note_phase(
        context,
        crate::core::tool_trace::Phase::Executing,
        executing_started,
    );
    // After the body, and regardless of whether it succeeded: a shell command that exited non-zero may still have written
    // files, and a timeout may have written half of one. Invalidating only on success would leave a cache answering with
    // the pre-write content of a file that a failed command already changed.
    invalidate_after(context, &execution);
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

    // Stored after the post-execute waterfall rather than before it, so what the model will actually see is what gets
    // remembered: a hook that rewrote the result would otherwise be undone by a later hit.
    // Recomputed rather than carried from the lookup above: this runs after the body, and holding a key across the await
    // would mean borrowing the call for the whole duration of the tool.
    let cache_key = crate::core::tool_cache::is_cacheable(&execution.name)
        .then(|| crate::core::tool_cache::Key::of(&execution.name, &execution.arguments));
    if let (Some(cache), Some(key)) = (&context.tool_cache, cache_key.clone()) {
        let text: String = result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let entry = crate::core::tool_cache::Entry {
            text,
            is_error: result.is_error,
            source_mtime_ms: read_mtime(&execution),
        };
        cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .put(key, entry);
    }

    Ok(match decision {
        PostToolDecision::Accept => result,
        PostToolDecision::Replace { content } => ToolResult { content, ..result },
        PostToolDecision::Block { feedback } => ToolResult {
            content: feedback,
            value: None,
            is_error: true,
        },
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
) -> ToolResult {
    if cancel.is_cancelled() {
        return ToolResult::error("cancelled before the tool started");
    }

    // Checked before parsing, not after: a hundred-megabyte argument string is the attack, and parsing it to discover
    // that is doing the work the check exists to avoid. The total is bounded first because it is the only check that
    // can be made without allocating, and every check after it then runs on bounded input.
    if let Some(violation) = crate::core::argument_limits::check(
        &crate::core::argument_limits::defaults(),
        &execution.arguments,
    ) {
        return ToolResult::error(violation.explain());
    }

    let arguments: serde_json::Value = match serde_json::from_str(&execution.arguments) {
        Ok(value) => value,
        Err(error) => {
            // The parser's message names a line and column, and a model given only that has to scan the whole argument
            // string to find them. The corrective text points at the position and lists the four shapes that produce
            // one, which is the difference between a model that can fix this and one that retries the same mistake.
            let failure = crate::core::tool_retry::Failure {
                tool: execution.name.clone(),
                reason: crate::core::tool_retry::FailureReason::MalformedJson {
                    detail: error.to_string(),
                },
            };
            return ToolResult::error(crate::core::tool_retry::corrective_message(&failure));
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
    /// Records a spend and reports whether the budget still allows another step.
    ///
    /// Called after a step rather than before: the step already happened, and a check that ran first could only
    /// refuse work the caller had not yet paid for. The refusal this enables is of the *next* step.
    pub fn record_spend(&self, tokens: u64) -> bool {
        let total = self
            .spent
            .fetch_add(tokens, std::sync::atomic::Ordering::Relaxed)
            .saturating_add(tokens);
        self.budget.allows(total, 1)
    }

    /// Whether the budget allows one more step.
    pub fn has_budget(&self) -> bool {
        let spent = self.spent.load(std::sync::atomic::Ordering::Relaxed);
        self.budget.allows(spent, 1)
    }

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
