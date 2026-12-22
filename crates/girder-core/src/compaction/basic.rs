//! Host-side `compaction-basic` behavior.
//!
//! Upstream: `packages/compaction/compaction-basic` (`config.ts`, `region.ts`, `summarizer.ts`,
//! `index.ts`) plus the seam in `packages/compaction/compaction`. Cordis loading and locale catalogs
//! are out of scope. This module is the part the agent loop, `/compact`, and the SDK share:
//! token-pressure budgets, fail-closed summary attempts, the must-shrink check, durable prune
//! under pressure, the manual failure classes, and the `compaction/summary-error` waterfall that
//! recovers a summary by offloading images.
//!
//! Girder's log has no numeric surface seq and no `surfaceOp` replace. Shadowed identities are the
//! message and tool-call ids [`crate::session::visible_turns`] already folds, and a summary event
//! is placed at the cut instead of a second `user/message`. The checkpoint text is still the
//! upstream framing.

use std::sync::{Arc, Mutex};

use futures::StreamExt as _;

use crate::CancellationToken;
use crate::compaction::hook::{CompactionPolicy, Plan};
use crate::llm::token_meter::{BLOCK_OVERHEAD, ROLE_OVERHEAD, estimate_message, estimate_text};
use crate::llm::{ContentBlock, FinishReason, Message, Role, StreamChunk, TokenUsage, ToolSchema};
use crate::session::message::MessageSource;
use crate::session::{Session, SessionEvent, ShadowedRange};
use crate::util::brand::{MessageId, ToolCallId};

/// Upstream `DEFAULT_THRESHOLD_RATIO`.
pub const THRESHOLD_RATIO_NUM: u64 = 80;
/// Denominator for [`THRESHOLD_RATIO_NUM`].
pub const THRESHOLD_RATIO_DEN: u64 = 100;
/// Upstream `DEFAULT_RETAIN_RATIO`.
pub const RETAIN_RATIO_NUM: u64 = 16;
/// Denominator for [`RETAIN_RATIO_NUM`].
pub const RETAIN_RATIO_DEN: u64 = 100;
/// Upstream default `headroomTokens`, also the summary `maxTokens` when none is configured.
pub const HEADROOM_TOKENS: u64 = 65_536;
/// Extra pressure attempts after the first. Upstream default `compactionRetries`.
pub const DEFAULT_COMPACTION_RETRIES: u32 = 1;
/// Overflow recoveries allowed before the original request error stands. Upstream `maxOverflowRetries`.
pub const DEFAULT_MAX_OVERFLOW_RETRIES: u32 = 1;

/// `/compact` with no compactable span.
pub const NO_COMPACTABLE_HISTORY: &str = "No compactable history yet.";
/// Manual compaction while a turn or another compaction holds the session.
pub const BUSY_TEXT: &str = "Compaction is unavailable because this process has an active compaction, or the agent is not idle.";
/// The caller cancelled `/compact`.
pub const CANCELLED_TEXT: &str = "Compaction cancelled.";
/// The selected span moved before it could be replaced.
pub const CHANGED_TEXT: &str = "The history selected for compaction changed before it could be replaced. The attempt is recorded in the session log.";
/// The summarizer failed, returned nothing usable, or failed the shrink check.
pub const SUMMARY_FAILED_TEXT: &str =
    "Compaction could not produce a useful summary. The attempt is recorded in the session log.";
/// The summary was produced but the log did not accept the replacement cleanly.
pub const COMMIT_FAILED_TEXT: &str = "Compaction did not finish cleanly; some session history may have changed. Inspect the current session state before retrying.";
/// The replacement landed but the durability checkpoint failed.
pub const PERSISTENCE_FAILED_TEXT: &str =
    "Compaction finished, but the session could not be saved.";
/// No policy is mounted, so `/compact` has nothing to run.
pub const NOT_CONFIGURED_TEXT: &str = "Compaction is not configured for this session.";

/// Concrete budgets for one window. Upstream `resolveCompactSpec`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactSpec {
    /// Compact once estimated envelope tokens reach this.
    pub threshold_tokens: u64,
    /// Recent tail kept verbatim, in estimated tokens.
    pub retain_tokens: u64,
    /// Summary generation cap. Defaults to [`HEADROOM_TOKENS`].
    pub max_tokens: u32,
}

/// Why a summary call did not produce a usable checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryFailure {
    /// Diagnostic retained on `compaction/end.error`.
    pub message: String,
    /// `IMAGE_OFFLOAD_REQUIRED` when the provider asked for an offload.
    pub code: Option<String>,
    /// How many oldest retained images to drop. Absent means do not offload.
    pub offload_images: Option<usize>,
}

/// Safe text plus the call facts written on `compaction/summary`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryOutput {
    /// Text-only model output, not yet framed.
    pub text: String,
    /// Provider route that was asked.
    pub provider: String,
    /// Model that was asked.
    pub model: String,
    /// Generation cap sent with the call.
    pub max_tokens: u32,
    /// Provider usage, when the stream reported it.
    pub usage: Option<TokenUsage>,
}

/// One durable tool-result prune.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PruneHit {
    /// Tool-call id of the replaced result.
    pub key: String,
    /// Heuristic price of the original result. Upstream shadow price.
    pub shadowed_tokens: u64,
    /// Replacement content already written into the live message.
    pub replacement: Vec<ContentBlock>,
}

/// What an automatic or forced compaction did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactKind {
    /// Nothing had to change, or prune alone relieved the pressure.
    Idle,
    /// The attempt stopped. The surface was not replaced with a summary.
    Stopped {
        /// Diagnostic, also stored on `compaction/end` when a transaction had opened.
        error: String,
    },
    /// A summary replaced the selected span.
    Compacted,
}

/// Outcome of [`compact_messages`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactStatus {
    /// How the attempt finished.
    pub kind: CompactKind,
    /// A durable prune landed, even when the summary did not.
    pub pruned: bool,
}

/// Which policy asked for compaction.
#[derive(Clone, Debug)]
pub enum CompactMode {
    /// Token pressure against the active window. No window means no automatic compaction.
    Pressure,
    /// Context-overflow recovery: prune, then one retain-0 summary attempt.
    Overflow,
    /// Explicit message-count or byte override (`GIRDER_COMPACT_AFTER` and tests).
    Messages(CompactionPolicy),
}

/// Inputs shared by the automatic path.
pub struct CompactEnv<'a> {
    /// Session that records the lifecycle.
    pub session: &'a dyn Session,
    /// Owned session for `compaction/summary-error`.
    ///
    /// The image-offload listener appends through this handle. Absent means that listener calls
    /// `next`: a borrow alone cannot be stored in the waterfall arguments.
    pub session_handle: Option<Arc<dyn Session>>,
    /// Bus that dispatches `compaction/summary-error`. Absent skips recovery.
    pub bus: Option<Arc<crate::EventBus>>,
    /// Agent scope for the dispatch.
    ///
    /// Present uses `waterfall_scoped`. Absent uses the global waterfall. Global listeners run in
    /// both cases.
    pub scope: Option<crate::ScopeKey>,
    /// Provider that writes the summary. Model-switch passes the previous route's provider.
    pub provider: Arc<dyn crate::LlmProvider>,
    /// Provider name recorded on the summary event.
    pub provider_name: String,
    /// Model that writes the summary. Pressure uses the answered route, not a model selected later.
    pub model: String,
    /// Tool schemas from the last request, so the summary prefix matches the conversation.
    pub tools: Vec<ToolSchema>,
    /// System prompt held outside the compacted span.
    ///
    /// The summary request admits this as a leading `system` message, matching derived history.
    /// It is not sent as a separate top-level `system_prompt`.
    pub system_prompt: Option<String>,
    /// Route tool-update mode used to project the summary prefix.
    pub tool_update: Option<crate::llm::ToolUpdate>,
    /// Cancellation forwarded to the summary call.
    pub cancel: CancellationToken,
    /// Open turn, when this attempt is inside one. Manual compaction passes `None`.
    pub turn: Option<u64>,
    /// Active context window. Pressure cannot run without one.
    pub window: Option<u64>,
    /// Output tokens reserved from that window.
    pub reserved_completion: u64,
    /// Trigger policy.
    pub mode: CompactMode,
    /// Model-switch: still being over threshold after the attempt is a failure.
    pub require_below: bool,
}

/// Session and bus a failed summary can ask to recover through.
#[derive(Clone)]
pub struct SummaryLink {
    /// Session the recovery listener appends to.
    pub session: Arc<dyn Session>,
    /// Bus that dispatches `compaction/summary-error`.
    pub bus: Arc<crate::EventBus>,
    /// Agent scope, when the caller has one.
    ///
    /// Present selects `waterfall_scoped`. Absent selects the global waterfall.
    pub scope: Option<crate::ScopeKey>,
}

/// The failure `compaction/summary-error` shows its listeners.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct CompactionSummaryFailure {
    /// Diagnostic text. Also stored on `compaction/end` when recovery does not retry.
    pub message: String,
    /// Provider code, when the failure named one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// How many oldest retained images to drop. Absent means this failure cannot offload.
    #[serde(rename = "offloadImages", skip_serializing_if = "Option::is_none")]
    pub offload_images: Option<usize>,
}

/// Arguments for `compaction/summary-error`.
///
/// `session` and `region` are handles the listener mutates. They are not part of the observed JSON:
/// an observer sees the selected identities, the failure, and nothing it could use to append.
#[derive(Clone, serde::Serialize)]
pub struct CompactionSummaryErrorArgs {
    /// Session that records a durable offload. `None` when the caller has only a borrow.
    #[serde(skip)]
    pub session: Option<Arc<dyn Session>>,
    /// Identities of the selected region, in request order.
    #[serde(rename = "sourceEventSeqs")]
    pub source_keys: Vec<String>,
    /// Working copy of the selected messages. A listener may drop images here before the retry.
    #[serde(skip)]
    pub region: Arc<Mutex<Vec<Message>>>,
    /// The summary failure.
    pub error: CompactionSummaryFailure,
    /// Cancellation for this compaction, when the caller has one.
    #[serde(skip)]
    pub cancel: Option<CancellationToken>,
}

/// Waterfall around a failed compaction summary.
///
/// Return `true` only after making durable progress the caller should retry against. Call `next`
/// when this listener cannot recover. The terminal returns `false`.
pub struct CompactionSummaryError;

impl crate::Waterfall for CompactionSummaryError {
    const NAME: &'static str = "compaction/summary-error";
    type Args = CompactionSummaryErrorArgs;
    type Out = bool;
}

const IMAGE_OFFLOAD_OWNER: &str = "compaction-image-offload";

/// Registers the image-offload recovery for `compaction/summary-error`.
///
/// When the failure carries `offload_images`, the listener drops that many oldest input images from
/// the working region, appends one `image/offload` event, and returns `true`. No count, a cancelled
/// call, or a region with nothing left to drop calls `next`.
pub fn register_summary_image_offload(bus: &crate::EventBus) -> crate::ListenerId {
    bus.on_waterfall::<CompactionSummaryError, _>(
        IMAGE_OFFLOAD_OWNER,
        crate::Order::Append,
        |args, next| summary_image_offload(args, next),
    )
}

/// Registers the image-offload listener once per bus.
///
/// A loop context is built for every turn on a shared bus. Registering again would stack listeners
/// that each try to offload the same failure.
pub fn ensure_summary_image_offload(bus: &Arc<crate::EventBus>) {
    use std::sync::Weak;
    static INSTALLED: Mutex<Vec<Weak<crate::EventBus>>> = Mutex::new(Vec::new());
    let mut installed = INSTALLED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    installed.retain(|weak| weak.strong_count() > 0);
    if installed.iter().any(|weak| {
        weak.upgrade()
            .is_some_and(|existing| Arc::ptr_eq(&existing, bus))
    }) {
        return;
    }
    register_summary_image_offload(bus.as_ref());
    installed.push(Arc::downgrade(bus));
}

fn summary_image_offload(
    args: CompactionSummaryErrorArgs,
    next: crate::Next<bool>,
) -> crate::BoxFut<bool> {
    Box::pin(async move {
        let Some(count) = args.error.offload_images.filter(|count| *count > 0) else {
            return next().await;
        };
        if args
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return false;
        }
        let Some(session) = args.session.clone() else {
            return next().await;
        };
        let targets = {
            let mut region = args
                .region
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            crate::session::content_projection::offload_oldest_image_targets(&mut *region, count)
        };
        if targets.is_empty() {
            return next().await;
        }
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
        let _ = session
            .append(SessionEvent::ImageOffload {
                attachments,
                targets: indexed,
            })
            .await;
        true
    })
}

/// Manual `/compact` result. `text` is the human sentence, without a trailing newline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManualOutcome {
    /// The person should see `text` as success.
    Success {
        /// The sentence.
        text: String,
    },
    /// The person should see `text` as an error. `code` is the upstream class.
    Failure {
        /// `busy`, `cancelled`, `changed`, `summary`, `commit`, or `persistence`.
        code: &'static str,
        /// The fixed sentence for that class.
        text: String,
    },
}

/// Scales a window into pressure and retention budgets.
///
/// Upstream `resolveCompactSpec`: pressure is the minimum of `window * 0.8` and the budget left
/// after the reserved completion plus [`HEADROOM_TOKENS`]. Retention is 16% of the message budget.
///
/// # Errors
///
/// Returns the upstream configuration error when the window, the message budget, or the pressure
/// budget is empty, or when retention is not strictly below the threshold.
pub fn resolve_spec(window: u64, reserved_completion: u64) -> Result<CompactSpec, String> {
    if window == 0 {
        return Err("compaction-basic: no context capacity; configure contextWindow".to_owned());
    }
    let message_budget = window.saturating_sub(reserved_completion);
    if message_budget == 0 {
        return Err(format!(
            "compaction-basic: reserves {reserved_completion} completion tokens of its {window}-token context window, leaving no message budget"
        ));
    }
    let pressure_budget = message_budget.saturating_sub(HEADROOM_TOKENS);
    if pressure_budget == 0 {
        return Err(format!(
            "compaction-basic: reserves {reserved_completion} completion tokens and {HEADROOM_TOKENS} headroom tokens of its {window}-token context window, leaving no pressure budget"
        ));
    }
    let by_ratio = window.saturating_mul(THRESHOLD_RATIO_NUM) / THRESHOLD_RATIO_DEN;
    let threshold_tokens = by_ratio.min(pressure_budget);
    let retain_tokens = message_budget.saturating_mul(RETAIN_RATIO_NUM) / RETAIN_RATIO_DEN;
    if retain_tokens >= threshold_tokens {
        return Err(format!(
            "BasicCompactionConfig: retainTokens ({retain_tokens}) must be less than threshold tokens {threshold_tokens}"
        ));
    }
    Ok(CompactSpec {
        threshold_tokens,
        retain_tokens,
        max_tokens: u32::try_from(HEADROOM_TOKENS).unwrap_or(u32::MAX),
    })
}

/// Estimated tokens of the request envelope: messages, system prompt, and tool schemas.
#[must_use]
pub fn envelope_tokens(
    messages: &[Message],
    system_prompt: Option<&str>,
    tools: &[ToolSchema],
) -> u64 {
    let mut total = messages.iter().fold(0_u64, |sum, message| {
        sum.saturating_add(estimate_message(message))
    });
    let has_system = messages.iter().any(|message| message.role == Role::System);
    if !has_system && let Some(system_prompt) = system_prompt {
        total = total
            .saturating_add(estimate_text(system_prompt))
            .saturating_add(ROLE_OVERHEAD);
    }
    for tool in tools {
        let parameters = tool.parameters.to_string();
        total = total
            .saturating_add(estimate_text(&tool.name))
            .saturating_add(estimate_text(&tool.description))
            .saturating_add(estimate_text(&parameters))
            .saturating_add(BLOCK_OVERHEAD);
    }
    total
}

/// Half-open message range to replace, retaining a priced tail and a pairing-balanced cut.
///
/// Upstream `selectCompactableRange`. `pinned` leading messages (a system prefix) stay outside
/// the range. `retain_tokens == 0` keeps only the tail node the pairing walk stops on.
#[must_use]
pub fn select_drop_range(
    messages: &[Message],
    retain_tokens: u64,
    pinned: usize,
) -> Option<std::ops::Range<usize>> {
    if messages.is_empty() {
        return None;
    }
    let first = pinned.min(messages.len());
    if first >= messages.len() {
        return None;
    }
    let mut accumulated = 0_u64;
    let mut keep_from = messages.len();
    for index in (0..messages.len()).rev() {
        accumulated = accumulated.saturating_add(estimate_message(&messages[index]));
        keep_from = index;
        if accumulated >= retain_tokens {
            break;
        }
    }
    while keep_from > first && !pairing_balanced_before(messages, keep_from) {
        keep_from -= 1;
    }
    if keep_from <= first {
        return None;
    }
    Some(first..keep_from)
}

/// Whether the cut before `index` has no unanswered tool call.
#[must_use]
pub fn pairing_balanced_before(messages: &[Message], index: usize) -> bool {
    if index > messages.len() {
        return false;
    }
    let mut open = std::collections::BTreeSet::new();
    for message in messages.iter().take(index) {
        if let Some(id) = &message.tool_call_id {
            open.remove(id);
        }
        for block in &message.content {
            if let ContentBlock::ToolCall { id, .. } = block {
                open.insert(id.clone());
            }
        }
    }
    open.is_empty()
}

/// Success sentence. Upstream ``Compacted N history items (~T tokens).``
#[must_use]
pub fn success_text(items: usize, tokens: u64) -> String {
    format!("Compacted {items} history items (~{tokens} tokens).")
}

/// Heuristic price of the framed checkpoint, the must-shrink comparison's left side.
#[must_use]
pub fn framed_tokens(summary: &str) -> u64 {
    estimate_message(&Message::new(
        Role::User,
        vec![ContentBlock::Text {
            text: crate::compaction::checkpoint_text(summary),
        }],
    ))
}

/// Heuristic price of the span a summary would replace.
#[must_use]
pub fn region_tokens(messages: &[Message]) -> u64 {
    messages.iter().fold(0_u64, |sum, message| {
        sum.saturating_add(estimate_message(message))
    })
}

/// Refuse a framed summary that does not shrink the replaced span.
///
/// # Errors
///
/// Returns the upstream sentence when the framed checkpoint is at least as large as the region.
pub fn must_shrink(summary: &str, region: &[Message]) -> Result<(), String> {
    let framed = framed_tokens(summary);
    let shadowed = region_tokens(region);
    if framed >= shadowed {
        Err(format!(
            "summary is not smaller than the shadowed content ({framed} estimated framed tokens >= {shadowed})"
        ))
    } else {
        Ok(())
    }
}

/// How many images an `IMAGE_OFFLOAD_REQUIRED` failure asked to drop.
///
/// The count is required. A bare code does not offload: upstream only recovers when
/// `failure.offloadImages` is present.
#[must_use]
pub fn image_offload_request(message: &str) -> Option<usize> {
    if !message.contains(crate::llm::extra::IMAGE_OFFLOAD_REQUIRED) {
        return None;
    }
    for marker in [
        "offload_images=",
        "offload_images:",
        "offloadImages=",
        "offloadImages:",
        "\"offloadImages\":",
        "\"offload_images\":",
    ] {
        let Some(rest) = message.split(marker).nth(1) else {
            continue;
        };
        let digits: String = rest
            .trim_start()
            .trim_start_matches(|ch: char| ch == ' ' || ch == '"')
            .chars()
            .take_while(|ch| ch.is_ascii_digit())
            .collect();
        if let Ok(count) = digits.parse::<usize>()
            && count > 0
        {
            return Some(count);
        }
    }
    None
}

/// Parses a summary failure, including an image-offload recovery request.
#[must_use]
pub fn summary_failure_from_message(message: impl Into<String>) -> SummaryFailure {
    let message = message.into();
    let offload_images = image_offload_request(&message);
    let code = message
        .contains(crate::llm::extra::IMAGE_OFFLOAD_REQUIRED)
        .then(|| crate::llm::extra::IMAGE_OFFLOAD_REQUIRED.to_owned());
    SummaryFailure {
        message,
        code,
        offload_images,
    }
}

/// Runs one cache-aligned summary call.
///
/// The instruction is the last user message. A system contract is a leading derived `system`
/// message, the same admission the agent loop uses. Empty, truncated, and image outputs are rejected.
///
/// # Errors
///
/// Returns a [`SummaryFailure`] for a provider error, a missing finish, truncation, an image, or
/// empty text.
pub async fn summarize_region(
    provider: Arc<dyn crate::LlmProvider>,
    provider_name: &str,
    model: &str,
    region: &[Message],
    tools: &[ToolSchema],
    system_prompt: Option<&str>,
    tool_update: Option<crate::llm::ToolUpdate>,
    tool_history: Option<&crate::llm::ToolHistory>,
    max_tokens: u32,
    cancel: CancellationToken,
) -> Result<SummaryOutput, SummaryFailure> {
    let mut messages = region.to_vec();
    if !messages
        .first()
        .is_some_and(|message| message.role == Role::System)
        && let Some(system_prompt) = system_prompt.filter(|text| !text.is_empty())
    {
        messages.insert(
            0,
            Message::new(
                Role::System,
                vec![ContentBlock::Text {
                    text: system_prompt.to_owned(),
                }],
            ),
        );
    }
    messages.push(Message::new(
        Role::User,
        vec![ContentBlock::Text {
            text: crate::compaction::COMPACTION_INSTRUCTION.to_owned(),
        }],
    ));
    let mut request = crate::LlmRequest::new(model, messages)
        .with_purpose("compaction")
        .with_max_tokens(max_tokens)
        .with_tools(tools.to_vec());
    request.tool_history = tool_history.cloned();
    let projected = crate::session::content_projection::project_tool_updates(
        &request.messages,
        Some(&request.tools),
        tool_update,
        request.tool_history.as_ref(),
    );
    request.messages = projected.messages;
    if let Some(tools) = projected.tools {
        request.tools = tools;
    }
    let request = request.freeze();
    let mut stream = provider.stream(request, cancel).await.map_err(|error| {
        summary_failure_from_message(format!("the summarization request failed: {error}"))
    })?;
    let mut deltas = String::new();
    let mut ended = String::new();
    let mut usage = None;
    let mut finish = None;
    let mut saw_image = false;
    while let Some(chunk) = stream.next().await {
        match chunk {
            StreamChunk::TextDelta { text, .. } => deltas.push_str(&text),
            StreamChunk::BlockEnd { block, .. } => {
                if matches!(block, ContentBlock::Image { .. }) {
                    saw_image = true;
                }
                if let ContentBlock::Text { text } = block {
                    ended = text;
                }
            }
            StreamChunk::Usage(accounting) => usage = Some(accounting),
            StreamChunk::Finish { reason } => finish = Some(reason),
            _ => {}
        }
    }
    let Some(finish) = finish else {
        return Err(summary_failure_from_message(
            "the summarization request failed: stream ended without a finish chunk",
        ));
    };
    match finish {
        FinishReason::Length => {
            return Err(summary_failure_from_message(
                "summarization truncated at the token cap (incomplete checkpoint)",
            ));
        }
        FinishReason::Error { message } => {
            return Err(summary_failure_from_message(format!(
                "the summarization request failed: {message}"
            )));
        }
        FinishReason::Aborted => {
            return Err(summary_failure_from_message(
                "the summarization request failed: aborted",
            ));
        }
        FinishReason::Stop | FinishReason::ToolCalls => {}
    }
    if saw_image {
        return Err(SummaryFailure {
            message: "compaction summary cannot contain image output".to_owned(),
            code: Some("UNSUPPORTED_CONTENT".to_owned()),
            offload_images: None,
        });
    }
    let text = if deltas.is_empty() { ended } else { deltas };
    if text.trim().is_empty() {
        return Err(summary_failure_from_message(
            "summarization produced no text summary content",
        ));
    }
    Ok(SummaryOutput {
        text,
        provider: provider_name.to_owned(),
        model: model.to_owned(),
        max_tokens,
        usage,
    })
}

/// Replaces oversized tool results in `messages` and reports the shadow price of each one.
///
/// The caller appends `compaction/prune` and a replacement `tool/result` only after pressure or
/// overflow has already qualified. Replay then prefers the later result for that call id.
#[must_use]
pub fn prune_tool_messages(messages: &mut [Message], keys: &[String]) -> Vec<PruneHit> {
    let mut hits = Vec::new();
    for (index, message) in messages.iter_mut().enumerate() {
        if message.role != Role::Tool {
            continue;
        }
        let pruned = crate::core::tool_result_pruning::prune_blocks(&message.content);
        if pruned == message.content {
            continue;
        }
        let shadowed_tokens = estimate_message(message);
        let key = keys
            .get(index)
            .cloned()
            .filter(|key| !key.is_empty())
            .or_else(|| {
                message
                    .tool_call_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned())
            })
            .unwrap_or_default();
        message.content = pruned.clone();
        if key.is_empty() {
            continue;
        }
        hits.push(PruneHit {
            key,
            shadowed_tokens,
            replacement: pruned,
        });
    }
    hits
}

/// Whether a manual compaction must refuse because a turn or a compaction lock is open.
#[must_use]
pub fn manual_lock_busy(events: &[SessionEvent]) -> bool {
    open_turn(events).is_some() || unmatched_compaction(events)
}

/// The open turn number, when `turn/start` is later than `turn/end`.
#[must_use]
pub fn open_turn(events: &[SessionEvent]) -> Option<u64> {
    let mut open = None;
    for event in events {
        match event {
            SessionEvent::TurnStart { turn } => open = Some(*turn),
            SessionEvent::TurnEnd { .. } => open = None,
            _ => {}
        }
    }
    open
}

/// Whether a `compaction/start` has no later `compaction/end`.
#[must_use]
pub fn unmatched_compaction(events: &[SessionEvent]) -> bool {
    let mut open = false;
    for event in events {
        match event {
            SessionEvent::CompactionStart { .. } => open = true,
            SessionEvent::CompactionEnd { .. } => open = false,
            _ => {}
        }
    }
    open
}

fn pinned_system(messages: &[Message]) -> usize {
    usize::from(
        messages
            .first()
            .is_some_and(|message| message.role == Role::System),
    )
}

fn system_head_text(messages: &[Message]) -> Option<String> {
    let message = messages
        .iter()
        .find(|message| message.role == Role::System)?;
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
}

/// Latest system prompt text recorded in the log.
#[must_use]
pub fn latest_system_prompt(events: &[SessionEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::SystemMessage { message, .. } => Some(message.text()),
        _ => None,
    })
}

/// Latest assistant model route, upstream `compactionAnsweredRoute`.
#[must_use]
pub fn answered_route(events: &[SessionEvent]) -> Option<(String, String)> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::AssistantMessage { message } => match &message.source {
            MessageSource::Model {
                provider, model, ..
            } if !provider.is_empty() && !model.is_empty() => {
                Some((provider.clone(), model.clone()))
            }
            _ => None,
        },
        _ => None,
    })
}

/// Latest durable request route, used to detect a model switch.
#[must_use]
pub fn previous_route(events: &[SessionEvent]) -> Option<(String, String)> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::RequestContext {
            provider, model, ..
        } if !provider.is_empty() && !model.is_empty() => Some((provider.clone(), model.clone())),
        _ => None,
    })
}

/// Aligns live messages with the visible surface keys, from the tail when the lengths differ.
#[must_use]
pub fn align_keys(messages: &[Message], events: &[SessionEvent]) -> Vec<String> {
    let visible = crate::session::visible_turns(events);
    let visible_keys: Vec<String> = visible.into_iter().map(|turn| turn.key).collect();
    let mut keys = vec![String::new(); messages.len()];
    let overlap = messages.len().min(visible_keys.len());
    for offset in 0..overlap {
        let message_index = messages.len() - overlap + offset;
        let key_index = visible_keys.len() - overlap + offset;
        keys[message_index] = visible_keys[key_index].clone();
    }
    for (index, message) in messages.iter().enumerate() {
        if keys[index].is_empty() {
            keys[index] = message
                .tool_call_id
                .as_ref()
                .map(|id| id.as_str().to_owned())
                .unwrap_or_else(|| format!("m{index}"));
        }
    }
    keys
}

/// Counts durable prune and summary events. Overflow retries only when this advances.
#[must_use]
pub fn surface_generation(events: &[SessionEvent]) -> u64 {
    u64::try_from(
        events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    SessionEvent::CompactionPrune { .. }
                        | SessionEvent::CompactionSummary { .. }
                        | SessionEvent::CompactionCheckpoint { .. }
                )
            })
            .count(),
    )
    .unwrap_or(u64::MAX)
}

/// Compacts `messages` under the given mode.
///
/// Summary failures leave the message list unreplaced and record `compaction/end` with `error`.
/// A framed summary that is not smaller is the same failure. Deterministic text is never
/// substituted for a failed model call.
pub async fn compact_messages(env: CompactEnv<'_>, messages: &mut Vec<Message>) -> CompactStatus {
    if messages.is_empty() {
        return CompactStatus {
            kind: CompactKind::Idle,
            pruned: false,
        };
    }
    match &env.mode {
        CompactMode::Messages(policy) => compact_with_message_policy(&env, messages, policy).await,
        CompactMode::Pressure => compact_with_tokens(&env, messages, false).await,
        CompactMode::Overflow => compact_with_tokens(&env, messages, true).await,
    }
}

async fn compact_with_message_policy(
    env: &CompactEnv<'_>,
    messages: &mut Vec<Message>,
    policy: &CompactionPolicy,
) -> CompactStatus {
    let events = replay(env).await;
    let keys = align_keys(messages, &events);
    let recorded = recorded_messages(messages, &keys);
    match policy.plan(&recorded) {
        Plan::KeepAll | Plan::Refuse { .. } => CompactStatus {
            kind: CompactKind::Idle,
            pruned: false,
        },
        Plan::Compact { drop, .. } => {
            if drop.is_empty() {
                return CompactStatus {
                    kind: CompactKind::Idle,
                    pruned: false,
                };
            }
            let start = *drop.iter().min().unwrap_or(&0);
            let end = drop
                .iter()
                .max()
                .map(|index| index.saturating_add(1))
                .unwrap_or(start);
            if start >= end || end > messages.len() {
                return CompactStatus {
                    kind: CompactKind::Idle,
                    pruned: false,
                };
            }
            match run_transaction(
                env,
                messages,
                &keys,
                start..end,
                env.model.clone(),
                HEADROOM_MAX,
            )
            .await
            {
                Ok(()) => CompactStatus {
                    kind: CompactKind::Compacted,
                    pruned: false,
                },
                Err(error) => CompactStatus {
                    kind: CompactKind::Stopped { error },
                    pruned: false,
                },
            }
        }
    }
}

const HEADROOM_MAX: u32 = 65_536;

async fn compact_with_tokens(
    env: &CompactEnv<'_>,
    messages: &mut Vec<Message>,
    overflow: bool,
) -> CompactStatus {
    if overflow {
        return compact_overflow(env, messages).await;
    }
    let Some(window) = env.window else {
        return CompactStatus {
            kind: CompactKind::Idle,
            pruned: false,
        };
    };
    let spec = match resolve_spec(window, env.reserved_completion) {
        Ok(spec) => spec,
        Err(error) => {
            if env.require_below {
                return CompactStatus {
                    kind: CompactKind::Stopped { error },
                    pruned: false,
                };
            }
            return CompactStatus {
                kind: CompactKind::Idle,
                pruned: false,
            };
        }
    };
    let mut total = envelope_tokens(messages, env.system_prompt.as_deref(), &env.tools);
    if total < spec.threshold_tokens {
        return CompactStatus {
            kind: CompactKind::Idle,
            pruned: false,
        };
    }
    let pruned = durable_prune(env, messages).await;
    total = envelope_tokens(messages, env.system_prompt.as_deref(), &env.tools);
    if total < spec.threshold_tokens {
        return CompactStatus {
            kind: CompactKind::Idle,
            pruned,
        };
    }
    let retain = spec.retain_tokens;
    let attempts = DEFAULT_COMPACTION_RETRIES.saturating_add(1);
    let mut last_error = None;
    for _ in 0..attempts {
        let Some(range) = select_drop_range(messages, retain, pinned_system(messages)) else {
            if env.require_below && total >= spec.threshold_tokens {
                return CompactStatus {
                    kind: CompactKind::Stopped {
                        error: format!(
                            "no safe compaction range can reduce context below threshold ({total} estimated tokens >= threshold {})",
                            spec.threshold_tokens
                        ),
                    },
                    pruned,
                };
            }
            return CompactStatus {
                kind: CompactKind::Idle,
                pruned,
            };
        };
        let events = replay(env).await;
        let keys = align_keys(messages, &events);
        match run_transaction(
            env,
            messages,
            &keys,
            range,
            env.model.clone(),
            spec.max_tokens,
        )
        .await
        {
            Ok(()) => {
                total = envelope_tokens(messages, env.system_prompt.as_deref(), &env.tools);
                if total < spec.threshold_tokens {
                    return CompactStatus {
                        kind: CompactKind::Compacted,
                        pruned,
                    };
                }
            }
            Err(error) => {
                last_error = Some(error);
                break;
            }
        }
    }
    if let Some(error) = last_error {
        return CompactStatus {
            kind: CompactKind::Stopped { error },
            pruned,
        };
    }
    // Still over the threshold. Upstream throws; the pre-step listener continues the turn, and a
    // model switch treats the same outcome as `MODEL_SWITCH_COMPACTION_FAILED`.
    CompactStatus {
        kind: CompactKind::Stopped {
            error: format!(
                "compaction still above threshold after {attempts} compaction attempts ({total} estimated tokens >= threshold {})",
                spec.threshold_tokens
            ),
        },
        pruned,
    }
}

/// Overflow recovery does not consult the pressure threshold. It prunes, then summarizes with a
/// retain of zero. A missing window still prunes: the provider already refused the request.
async fn compact_overflow(env: &CompactEnv<'_>, messages: &mut Vec<Message>) -> CompactStatus {
    let pruned = durable_prune(env, messages).await;
    let max_tokens = env
        .window
        .and_then(|window| resolve_spec(window, env.reserved_completion).ok())
        .map(|spec| spec.max_tokens)
        .unwrap_or(HEADROOM_MAX);
    let Some(range) = select_drop_range(messages, 0, pinned_system(messages)) else {
        return CompactStatus {
            kind: CompactKind::Idle,
            pruned,
        };
    };
    let events = replay(env).await;
    let keys = align_keys(messages, &events);
    match run_transaction(env, messages, &keys, range, env.model.clone(), max_tokens).await {
        Ok(()) => CompactStatus {
            kind: CompactKind::Compacted,
            pruned,
        },
        Err(error) => CompactStatus {
            kind: CompactKind::Stopped { error },
            pruned,
        },
    }
}

async fn durable_prune(env: &CompactEnv<'_>, messages: &mut [Message]) -> bool {
    let events = replay(env).await;
    let keys = align_keys(messages, &events);
    let hits = prune_tool_messages(messages, &keys);
    if hits.is_empty() {
        return false;
    }
    for hit in hits {
        let is_error = tool_is_error(&events, &hit.key);
        let meta = tool_meta(&events, &hit.key);
        if env
            .session
            .append(SessionEvent::CompactionPrune {
                shadowed_range: ShadowedRange {
                    start: hit.key.clone(),
                    end: hit.key.clone(),
                },
                shadowed_seqs: vec![hit.key.clone()],
                shadowed_token_count: hit.shadowed_tokens,
            })
            .await
            .is_err()
        {
            continue;
        }
        let Ok(id) = ToolCallId::new(hit.key) else {
            continue;
        };
        let _ = env
            .session
            .append(SessionEvent::ToolResult {
                id,
                content: hit.replacement,
                is_error,
                error: None,
                meta,
            })
            .await;
    }
    true
}

fn tool_is_error(events: &[SessionEvent], key: &str) -> bool {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            SessionEvent::ToolResult { id, is_error, .. } if id.as_str() == key => Some(*is_error),
            _ => None,
        })
        .unwrap_or(false)
}

fn tool_meta(events: &[SessionEvent], key: &str) -> Option<serde_json::Value> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::ToolResult { id, meta, .. } if id.as_str() == key => meta.clone(),
        _ => None,
    })
}

async fn run_transaction(
    env: &CompactEnv<'_>,
    messages: &mut Vec<Message>,
    keys: &[String],
    range: std::ops::Range<usize>,
    model: String,
    max_tokens: u32,
) -> Result<(), String> {
    if env.cancel.is_cancelled() {
        return Err("the summarization request failed: aborted".to_owned());
    }
    let compaction_id = new_compaction_id();
    let snapshot: Vec<String> = keys.get(range.clone()).unwrap_or(&[]).to_vec();
    if env
        .session
        .append(SessionEvent::compaction_started(
            compaction_id.clone(),
            env.turn,
            None,
        ))
        .await
        .is_err()
    {
        return Err("compaction start could not be saved".to_owned());
    }
    let region = messages.get(range.clone()).unwrap_or(&[]).to_vec();
    let source_keys = keys.get(range.clone()).unwrap_or(&[]);
    let summary =
        match summarize_with_image_recovery(env, &region, source_keys, &model, max_tokens).await {
            Ok(summary) => summary,
            Err(failure) => {
                close_with_error(env, &compaction_id, &failure.message).await;
                return Err(failure.message);
            }
        };
    if let Err(error) = must_shrink(&summary.text, &region) {
        close_with_error(env, &compaction_id, &error).await;
        return Err(error);
    }
    let after = replay(env).await;
    let after_keys = align_keys(messages, &after);
    let still = after_keys.get(range.clone()).unwrap_or(&[]);
    if still != snapshot.as_slice() {
        let error = "compaction: the selected span changed during summarization";
        close_with_error(env, &compaction_id, error).await;
        return Err(error.to_owned());
    }
    let framed = crate::compaction::checkpoint_text(&summary.text);
    let shadowed = snapshot.clone();
    let tokens = region_tokens(&region);
    let summary_event = SessionEvent::compaction_summary_full(SummaryEvent {
        id: compaction_id.clone(),
        text: framed.clone(),
        shadowed: shadowed.clone(),
        provider: Some(summary.provider),
        model: Some(summary.model),
        max_tokens: Some(summary.max_tokens),
        usage: summary.usage,
        shadowed_token_count: Some(tokens),
        source_command_id: None,
    });
    if env.session.append(summary_event).await.is_err() {
        close_with_error(env, &compaction_id, "compaction summary could not be saved").await;
        return Err("compaction summary could not be saved".to_owned());
    }
    if env
        .session
        .append(SessionEvent::compaction_finished(
            compaction_id,
            env.turn,
            None,
            None,
        ))
        .await
        .is_err()
    {
        return Err("compaction end could not be saved".to_owned());
    }
    let summary_message = Message::new(Role::User, vec![ContentBlock::Text { text: framed }]);
    let mut next = messages[..range.start].to_vec();
    next.push(summary_message);
    if range.end <= messages.len() {
        next.extend_from_slice(&messages[range.end..]);
    }
    *messages = next;
    Ok(())
}

/// Summarizes `region`, and on failure asks `compaction/summary-error` whether to retry once.
///
/// The terminal answer is `false`. A listener returns `true` only after it has made progress the
/// retry can see. No bus, or a chain that does not recover, returns the failure. `recovered` keeps
/// the second failure terminal even when another offload would still be possible.
async fn summarize_with_image_recovery(
    env: &CompactEnv<'_>,
    region: &[Message],
    source_keys: &[String],
    model: &str,
    max_tokens: u32,
) -> Result<SummaryOutput, SummaryFailure> {
    let region = Arc::new(Mutex::new(region.to_vec()));
    let mut recovered = false;
    loop {
        let current = {
            let guard = region
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        let history = crate::session::tool_history(&replay(env).await);
        match summarize_region(
            Arc::clone(&env.provider),
            &env.provider_name,
            model,
            &current,
            &env.tools,
            env.system_prompt.as_deref(),
            env.tool_update,
            Some(&history),
            max_tokens,
            env.cancel.clone(),
        )
        .await
        {
            Ok(output) => return Ok(output),
            Err(failure) => {
                if env.cancel.is_cancelled() || recovered {
                    return Err(failure);
                }
                let Some(bus) = env.bus.clone() else {
                    return Err(failure);
                };
                let args = CompactionSummaryErrorArgs {
                    session: env.session_handle.clone(),
                    source_keys: source_keys.to_vec(),
                    region: Arc::clone(&region),
                    error: CompactionSummaryFailure {
                        message: failure.message.clone(),
                        code: failure.code.clone(),
                        offload_images: failure.offload_images,
                    },
                    cancel: Some(env.cancel.clone()),
                };
                let progressed = if let Some(scope) = env.scope {
                    bus.waterfall_scoped::<CompactionSummaryError, _>(scope, args, |_| {
                        Box::pin(async { false })
                    })
                    .await
                } else {
                    bus.waterfall::<CompactionSummaryError, _>(args, |_| Box::pin(async { false }))
                        .await
                };
                if !progressed {
                    return Err(failure);
                }
                recovered = true;
            }
        }
    }
}

async fn close_with_error(env: &CompactEnv<'_>, compaction_id: &str, error: &str) {
    let _ = env
        .session
        .append(SessionEvent::compaction_finished(
            compaction_id,
            env.turn,
            None,
            Some(error.to_owned()),
        ))
        .await;
}

async fn replay(env: &CompactEnv<'_>) -> Vec<SessionEvent> {
    env.session.replay().await.unwrap_or_default()
}

fn recorded_messages(
    messages: &[Message],
    keys: &[String],
) -> Vec<crate::session::message::Message> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            let raw = keys
                .get(index)
                .cloned()
                .unwrap_or_else(|| format!("m{index}"));
            let id = MessageId::new(raw)
                .unwrap_or_else(|_| MessageId::new("m0").expect("a literal id is valid"));
            crate::session::message::Message::new(
                id,
                recorded_role(message.role),
                MessageSource::User {
                    form: None,
                    rpc_id: None,
                    client_time_zone: None,
                },
                message.content.clone(),
            )
        })
        .collect()
}

fn recorded_role(role: Role) -> crate::session::message::Role {
    match role {
        Role::System => crate::session::message::Role::System,
        Role::Developer => crate::session::message::Role::Developer,
        Role::User => crate::session::message::Role::User,
        Role::Assistant => crate::session::message::Role::Assistant,
        Role::Tool => crate::session::message::Role::Tool,
    }
}

fn new_compaction_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("compact-{}-{n}", crate::now_millis())
}

/// The fields a `compaction/summary` event records beyond the framed text.
pub struct SummaryEvent {
    /// Transaction id, also the surface key.
    pub id: String,
    /// Framed checkpoint.
    pub text: String,
    /// Ids the checkpoint replaces.
    pub shadowed: Vec<String>,
    /// Provider that wrote it.
    pub provider: Option<String>,
    /// Model that wrote it.
    pub model: Option<String>,
    /// Generation cap.
    pub max_tokens: Option<u32>,
    /// Provider usage.
    pub usage: Option<TokenUsage>,
    /// Heuristic price of the replaced span.
    pub shadowed_token_count: Option<u64>,
    /// Manual command, when this was `/compact`.
    pub source_command_id: Option<String>,
}

/// Runs `/compact` against the durable log.
///
/// Selection uses retain-0 and ignores the automatic threshold. No provider, a failed summary, a
/// summary that does not shrink, and a span that moves are all `summary` or `changed` failures:
/// the surface is not replaced.
pub async fn run_manual(
    session: &dyn Session,
    provider: Option<Arc<dyn crate::LlmProvider>>,
    provider_name: &str,
    model: &str,
    tools: Vec<ToolSchema>,
    cancel: CancellationToken,
    agent_busy: bool,
) -> ManualOutcome {
    run_manual_with(
        session,
        provider,
        provider_name,
        model,
        tools,
        cancel,
        agent_busy,
        None,
    )
    .await
}

/// Runs `/compact` with a summary-error bus.
///
/// `recovery` is how `/compact` reaches the same `compaction/summary-error` waterfall as automatic
/// compaction. `None` fail-closes: a summary error does not offload.
#[allow(
    clippy::too_many_arguments,
    reason = "manual compaction already takes the summarizer inputs; the recovery link is the bus those inputs were missing"
)]
pub async fn run_manual_with(
    session: &dyn Session,
    provider: Option<Arc<dyn crate::LlmProvider>>,
    provider_name: &str,
    model: &str,
    tools: Vec<ToolSchema>,
    cancel: CancellationToken,
    agent_busy: bool,
    recovery: Option<SummaryLink>,
) -> ManualOutcome {
    if cancel.is_cancelled() {
        return failure("cancelled", CANCELLED_TEXT);
    }
    let events = session.replay().await.unwrap_or_default();
    if agent_busy || manual_lock_busy(&events) {
        return failure("busy", BUSY_TEXT);
    }
    let visible = crate::session::visible_turns(&events);
    let messages: Vec<Message> = visible.iter().map(|turn| turn.message.clone()).collect();
    let keys: Vec<String> = visible.iter().map(|turn| turn.key.clone()).collect();
    let pinned = pinned_system(&messages);
    let Some(range) = select_drop_range(&messages, 0, pinned) else {
        return ManualOutcome::Success {
            text: NO_COMPACTABLE_HISTORY.to_owned(),
        };
    };
    let snapshot = keys.get(range.clone()).unwrap_or(&[]).to_vec();
    if snapshot.is_empty() {
        return ManualOutcome::Success {
            text: NO_COMPACTABLE_HISTORY.to_owned(),
        };
    }
    let source_command_id = latest_compact_command(&events);
    let compaction_id = new_compaction_id();
    if session
        .append(SessionEvent::compaction_started(
            compaction_id.clone(),
            None,
            source_command_id.clone(),
        ))
        .await
        .is_err()
    {
        return failure("commit", COMMIT_FAILED_TEXT);
    }
    let region = messages.get(range.clone()).unwrap_or(&[]).to_vec();
    let system = system_head_text(&messages).or_else(|| latest_system_prompt(&events));
    let summary = if let Some(provider) = provider {
        // `mode` is unused here. Manual compaction only needs the summary recovery fields.
        let env = CompactEnv {
            session,
            session_handle: recovery.as_ref().map(|link| Arc::clone(&link.session)),
            bus: recovery.as_ref().map(|link| Arc::clone(&link.bus)),
            scope: recovery.as_ref().and_then(|link| link.scope),
            provider,
            provider_name: provider_name.to_owned(),
            model: model.to_owned(),
            tools,
            system_prompt: system,
            tool_update: None,
            cancel: cancel.clone(),
            turn: None,
            window: None,
            reserved_completion: 0,
            mode: CompactMode::Overflow,
            require_below: false,
        };
        match summarize_with_image_recovery(&env, &region, &snapshot, model, HEADROOM_MAX).await {
            Ok(summary) => summary,
            Err(error) => {
                let _ = session
                    .append(SessionEvent::compaction_finished(
                        compaction_id,
                        None,
                        source_command_id,
                        Some(error.message),
                    ))
                    .await;
                return if cancel.is_cancelled() {
                    failure("cancelled", CANCELLED_TEXT)
                } else {
                    failure("summary", SUMMARY_FAILED_TEXT)
                };
            }
        }
    } else {
        let message = "no provider/model available for summarization".to_owned();
        let _ = session
            .append(SessionEvent::compaction_finished(
                compaction_id,
                None,
                source_command_id,
                Some(message),
            ))
            .await;
        return failure("summary", SUMMARY_FAILED_TEXT);
    };
    if cancel.is_cancelled() {
        let _ = session
            .append(SessionEvent::compaction_finished(
                compaction_id,
                None,
                source_command_id,
                Some("manual compaction was cancelled".to_owned()),
            ))
            .await;
        return failure("cancelled", CANCELLED_TEXT);
    }
    let again = session.replay().await.unwrap_or_default();
    let again_visible = crate::session::visible_turns(&again);
    let again_keys: Vec<String> = again_visible.iter().map(|turn| turn.key.clone()).collect();
    if again_keys.get(range.clone()).unwrap_or(&[]) != snapshot.as_slice() {
        let _ = session
            .append(SessionEvent::compaction_finished(
                compaction_id,
                None,
                source_command_id,
                Some("the selected span changed during summarization".to_owned()),
            ))
            .await;
        return failure("changed", CHANGED_TEXT);
    }
    if let Err(error) = must_shrink(&summary.text, &region) {
        let _ = session
            .append(SessionEvent::compaction_finished(
                compaction_id.clone(),
                None,
                source_command_id.clone(),
                Some(error),
            ))
            .await;
        return failure("summary", SUMMARY_FAILED_TEXT);
    }
    let framed = crate::compaction::checkpoint_text(&summary.text);
    let tokens = region_tokens(&region);
    if session
        .append(SessionEvent::compaction_summary_full(SummaryEvent {
            id: compaction_id.clone(),
            text: framed,
            shadowed: snapshot.clone(),
            provider: Some(summary.provider),
            model: Some(summary.model),
            max_tokens: Some(summary.max_tokens),
            usage: summary.usage,
            shadowed_token_count: Some(tokens),
            source_command_id: source_command_id.clone(),
        }))
        .await
        .is_err()
    {
        let _ = session
            .append(SessionEvent::compaction_finished(
                compaction_id,
                None,
                source_command_id,
                Some("compaction summary could not be saved".to_owned()),
            ))
            .await;
        return failure("commit", COMMIT_FAILED_TEXT);
    }
    if session
        .append(SessionEvent::compaction_finished(
            compaction_id,
            None,
            source_command_id,
            None,
        ))
        .await
        .is_err()
    {
        return failure("commit", COMMIT_FAILED_TEXT);
    }
    if session.flush().await.is_err() {
        return failure("persistence", PERSISTENCE_FAILED_TEXT);
    }
    ManualOutcome::Success {
        text: success_text(snapshot.len(), tokens),
    }
}

fn latest_compact_command(events: &[SessionEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::CommandRun {
            command_id, name, ..
        } if name == "compact" => Some(command_id.clone()),
        _ => None,
    })
}

fn failure(code: &'static str, text: &str) -> ManualOutcome {
    ManualOutcome::Failure {
        code,
        text: text.to_owned(),
    }
}
