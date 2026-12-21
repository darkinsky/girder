//! Pre-step injection of durable request context.
//!
//! Upstream mounts `agent-instructions`, `session-reference`, `time-context`, and `tmux-context` as
//! `agent/pre-step` listeners. Girder has no Cordis loader, so the same decisions run here and the
//! loop calls this module before each model request.
//!
//! Session logs are append-only. A mention already recorded as `@[label](dsh-session:…)` cannot be
//! rewritten in place, so the model-facing transcript is rewritten in memory and the snapshot is
//! appended as a `session-reference` message. Instruction, time, and tmux readings are durable
//! user-role messages with the matching source kinds.

use tokio_util::sync::CancellationToken;

use crate::context::context::{self, Event, ReferenceError, ReferenceInput, Snapshot};
use crate::context::instructions::{self, InstructionError, InstructionLimits};
use crate::context::time;
use crate::context::tmux;
use crate::core::agent_loop::{LoopContext, LoopError};
use crate::llm::{ContentBlock, Message, Role};
use crate::session::SessionEvent;
use crate::session::message::{
    AgentInstructionChange, ContextForm, Message as SessionMessage, MessageSource,
    SessionReferenceRecord,
};

const FILE_TOUCH_TOOLS: [&str; 3] = ["read", "write", "edit"];

/// Injects durable context for one admitted step and rewrites session mentions in `messages`.
///
/// # Errors
///
/// Instruction root-marker I/O, session-reference read/budget/cancel, and cancellation.
pub async fn prepare_pre_step(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    turn: u64,
    step: u64,
    cancel: &CancellationToken,
) -> Result<(), LoopError> {
    if cancel.is_cancelled() {
        return Err(LoopError::Cancelled);
    }
    prepare_session_references(context, messages, cancel).await?;
    prepare_instructions(context, messages, cancel).await?;
    if context.inject_tmux_context && step == 1 {
        prepare_tmux(context, messages, turn).await?;
    }
    if context.inject_time_context {
        prepare_time(context, messages, turn, step).await?;
    }
    rewrite_mentions_in_place(messages);
    Ok(())
}

/// Records a successful first-party file touch so the next step can refresh nested instructions.
pub fn note_file_touch(context: &LoopContext, name: &str, arguments: &str, is_error: bool) {
    crate::api::tools::invalidate_file_search(context.agent_id.as_str());
    if is_error || !FILE_TOUCH_TOOLS.contains(&name) {
        return;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(arguments) else {
        return;
    };
    let Some(path) = value
        .get("file_path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return;
    };
    context
        .instruction_touches
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(path.to_owned());
}

/// Invalidates the per-agent file index after a working-directory change.
pub fn note_cwd_change(context: &LoopContext) {
    crate::api::tools::invalidate_file_search(context.agent_id.as_str());
}

async fn prepare_session_references(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cancel: &CancellationToken,
) -> Result<(), LoopError> {
    let mut pending: Vec<(usize, String, Vec<context::Reference>)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if message.role != Role::User {
            continue;
        }
        let text = message_text(message);
        if text.is_empty() || is_injected_context(&text) {
            continue;
        }
        let parsed = context::parse_text(&text).map_err(reference_error)?;
        if parsed.references.is_empty() {
            continue;
        }
        // A snapshot already sitting after this mention means a previous step prepared it.
        // Scanning the whole transcript is required because the opening prompt is admitted
        // before `run_steps`, not through `claimed_step`.
        if messages
            .get(index + 1)
            .is_some_and(|next| message_text(next).starts_with("## Referenced sessions"))
        {
            continue;
        }
        pending.push((index, parsed.text, parsed.references));
    }
    if pending.is_empty() {
        return Ok(());
    }
    if cancel.is_cancelled() {
        return Err(reference_error(ReferenceError::new(
            "session reference preparation was cancelled",
            context::ErrorCode::Cancelled,
        )));
    }
    let Some(catalog) = context.session_catalog.as_ref() else {
        return Err(LoopError::Context(
            "SESSION_REFERENCE_READ_FAILED: no session catalog is mounted to read cited sessions"
                .to_owned(),
        ));
    };
    let target = context.agent_id.as_str();
    let budget = context::reference_budget(
        context.context_window,
        context::DEFAULT_REFERENCE_CONTEXT_FRACTION,
    );
    // Reverse so an inserted snapshot does not shift a later mention's index.
    for (index, rewritten, references) in pending.into_iter().rev() {
        if cancel.is_cancelled() {
            return Err(LoopError::Cancelled);
        }
        let inputs: Vec<ReferenceInput> = references
            .iter()
            .map(|reference| ReferenceInput {
                session_id: reference.session_id.clone(),
                label: Some(reference.label.clone()),
            })
            .collect();
        let normalized = context::normalize_references(target, &inputs, context::MAX_REFERENCES)
            .map_err(reference_error)?;
        if normalized.is_empty() {
            continue;
        }
        let mut rendered = Vec::new();
        let mut records = Vec::new();
        let mut omissions = Vec::new();
        for (input_index, input) in normalized.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(LoopError::Cancelled);
            }
            let Some(record) = catalog.read(&input.session_id).await else {
                return Err(LoopError::Context(format!(
                    "SESSION_REFERENCE_READ_FAILED: failed to read referenced session {}",
                    input.session_id
                )));
            };
            let cwd = catalog.working_directory(&input.session_id);
            let snapshot = snapshot_from_record(&input.session_id, cwd, &record.events);
            let Some(retained) = context::retain(&snapshot, &input.label, budget) else {
                return Err(LoopError::Context(
                    "SESSION_REFERENCE_BUDGET_EXCEEDED: referenced session snapshot cannot fit the configured byte budget"
                        .to_owned(),
                ));
            };
            if retained.stats.truncated {
                omissions
                    .push(spill_omission(context, &retained, snapshot.version, input_index).await);
            }
            records.push(SessionReferenceRecord {
                session_id: retained.data.session_id.clone(),
                label: retained.data.label.clone(),
                captured_format_version: Some(snapshot.version),
                captured_through_seq: retained.data.captured_through_seq,
                compacted: retained.stats.compacted,
                original_messages: retained.stats.original_messages,
                retained_messages: retained.stats.retained_messages,
                omitted_messages: retained.stats.omitted_messages,
                omitted_bytes: retained.stats.omitted_bytes,
                truncated: retained.stats.truncated,
                input_index,
            });
            rendered.push(retained.data);
        }
        if cancel.is_cancelled() {
            return Err(LoopError::Cancelled);
        }
        if let Some(message) = messages.get_mut(index) {
            replace_text(message, rewritten);
        }
        let mut prompt = context::render_reference_prompt(&rendered).map_err(reference_error)?;
        prompt.push_str(&context::render_omissions(&omissions).map_err(reference_error)?);
        let snapshot_message = SessionMessage::new(
            context.next_message_id(),
            crate::session::message::Role::User,
            MessageSource::SessionReference {
                form: Some(ContextForm::Recall),
                version: 1,
                references: records,
            },
            vec![ContentBlock::Text {
                text: prompt.clone(),
            }],
        );
        context
            .session
            .append(SessionEvent::UserMessage {
                message: snapshot_message,
            })
            .await?;
        let insert_at = index + 1;
        messages.insert(
            insert_at,
            Message::new(Role::User, vec![ContentBlock::Text { text: prompt }]),
        );
    }
    Ok(())
}

async fn spill_omission(
    context: &LoopContext,
    retained: &context::Retention,
    captured_format_version: u64,
    input_index: usize,
) -> context::Omission {
    let full_snapshot = if let Some(store) = &context.spill {
        let transcript =
            context::render_full_transcript(&retained.full_data, captured_format_version);
        match crate::spill::SaveRequest::new(
            transcript,
            format!("session-reference-{}", input_index + 1),
        ) {
            Some(request) => match store.save(request).await {
                Ok(saved) => context::FullSnapshot::Saved {
                    locator: saved.path.display().to_string(),
                    bytes: saved.bytes,
                    retrieval_hint: saved.hint,
                },
                Err(_) => context::FullSnapshot::Unavailable {
                    reason: context::UnavailableReason::SaveFailed,
                },
            },
            None => context::FullSnapshot::Unavailable {
                reason: context::UnavailableReason::SaveFailed,
            },
        }
    } else {
        context::FullSnapshot::Unavailable {
            reason: context::UnavailableReason::StorageNotConfigured,
        }
    };
    context::Omission {
        session_id: retained.full_data.session_id.clone(),
        captured_through_seq: retained.full_data.captured_through_seq,
        omitted_messages: retained.stats.omitted_messages,
        omitted_bytes: retained.stats.omitted_bytes,
        full_snapshot,
    }
}

fn snapshot_from_record(
    session_id: &str,
    cwd: Option<String>,
    events: &[SessionEvent],
) -> Snapshot {
    let mut projected = Vec::new();
    for event in events {
        match event {
            SessionEvent::UserMessage { message } => {
                let text = message.text();
                let blocks = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![text]
                };
                if crate::compaction::is_checkpoint(message) {
                    projected.push(Event::checkpoint(blocks));
                } else if matches!(
                    message.source,
                    MessageSource::User { form: None, .. } | MessageSource::Retry { .. }
                ) {
                    projected.push(Event::user(blocks));
                } else {
                    projected.push(Event::Ignored);
                }
            }
            SessionEvent::AssistantMessage { message } => {
                let text = message.text();
                projected.push(Event::assistant(if text.is_empty() {
                    Vec::new()
                } else {
                    vec![text]
                }));
            }
            _ => projected.push(Event::Ignored),
        }
    }
    let seq = u64::try_from(events.len()).unwrap_or(u64::MAX);
    Snapshot::new(session_id, cwd, Some(seq), projected)
}

async fn prepare_instructions(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cancel: &CancellationToken,
) -> Result<(), LoopError> {
    if !context.inject_instructions {
        return Ok(());
    }
    let Some(cwd) = session_cwd(context).await else {
        return Ok(());
    };
    let limits = context.instruction_limits.clone();
    if limits.disabled() {
        return Ok(());
    }
    let events = context
        .session
        .replay()
        .await
        .map_err(|error| LoopError::Context(format!("instruction replay failed: {error}")))?;
    let visible = instructions::visible_baseline_identity(&events);
    let project_root = instructions::find_project_root(&cwd, &limits.project_root_markers)
        .map_err(instruction_error)?;
    let identity = instructions::baseline_identity(&limits, &cwd, &project_root);
    let keep = visible.as_ref().is_some_and(|(seen, _)| seen == &identity);
    let replace = visible.is_some() && !keep;
    let session_id = context.agent_id.as_str();
    let cache_cold = context
        .instruction_versions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session_id)
        .is_none();
    // A kept baseline still needs excluded scopes and version metadata. Those live in
    // process memory, so a resumed LoopContext recomputes them without rewriting the
    // durable baseline — matching upstream's reload when `baselinePreparations` is cold.
    if !keep || cache_cold {
        match instructions::load_baseline(&cwd, &limits, replace, cancel).await {
            Ok(Some((rendered, files, identity))) => {
                {
                    let mut cache = context
                        .instruction_versions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    instructions::seed_baseline_versions(session_id, &files, &mut cache);
                }
                if let Ok(observed) = load_observed_instructions(&cwd, &limits, cancel).await {
                    let excluded = instructions::excluded_baseline_scopes(&observed, &files);
                    *context
                        .instruction_excluded_scopes
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = excluded;
                }
                if !keep && !rendered.text.is_empty() {
                    let changes = instructions::baseline_changes(&files);
                    append_instructions(
                        context,
                        messages,
                        rendered.text,
                        true,
                        Some(identity),
                        changes,
                    )
                    .await?;
                }
            }
            Ok(None) => {}
            Err(error) => return Err(instruction_error(error)),
        }
    }
    let touches: Vec<String> = {
        let mut pending = context
            .instruction_touches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *pending)
    };
    // Upstream reconciles visible scopes on every pre-step once a baseline is already visible,
    // and adds nested directories only when a first-party file tool touched a path. The first
    // baseline injection already published the chain, so a same-step refresh would re-announce it.
    if keep || !touches.is_empty() {
        refresh_instructions(
            context,
            messages,
            &cwd,
            &project_root,
            &limits,
            &touches,
            cancel,
        )
        .await?;
    }
    Ok(())
}

async fn load_observed_instructions(
    cwd: &std::path::Path,
    limits: &InstructionLimits,
    cancel: &CancellationToken,
) -> Result<Vec<instructions::LoadedInstruction>, LoopError> {
    let files = instructions::discover_checked(cwd, None, limits).map_err(instruction_error)?;
    let mut loaded = Vec::new();
    for file in files {
        if cancel.is_cancelled() {
            return Err(LoopError::Cancelled);
        }
        let Ok(meta) = tokio::fs::metadata(&file.absolute_path).await else {
            continue;
        };
        if meta.len() > limits.max_source_bytes {
            continue;
        }
        let Ok(content) = tokio::fs::read_to_string(&file.absolute_path).await else {
            continue;
        };
        loaded.push(instructions::LoadedInstruction {
            absolute_path: file.absolute_path,
            display_path: file.display_path,
            content,
        });
    }
    Ok(loaded)
}

async fn refresh_instructions(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    cwd: &std::path::Path,
    project_root: &std::path::Path,
    limits: &InstructionLimits,
    touches: &[String],
    cancel: &CancellationToken,
) -> Result<(), LoopError> {
    let events = context
        .session
        .replay()
        .await
        .map_err(|error| LoopError::Context(format!("instruction replay failed: {error}")))?;
    let visible = instructions::visible_changes(&events);
    let excluded = context
        .instruction_excluded_scopes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let session_id = context.agent_id.as_str().to_owned();
    let mut cache = context
        .instruction_versions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let reconciled = instructions::reconcile_instruction_context(
        &session_id,
        &mut cache,
        instructions::ReconcileOptions {
            cwd,
            project_root,
            limits,
            visible: &visible,
            touched_paths: touches,
            include_baseline_scopes: true,
            excluded_baseline_scopes: Some(&excluded),
        },
        cancel,
    )
    .await
    .map_err(instruction_error)?;
    let Some(update) = reconciled else {
        *context
            .instruction_versions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cache;
        return Ok(());
    };
    instructions::apply_instruction_version_updates(
        &session_id,
        &update.version_updates,
        &mut cache,
    );
    *context
        .instruction_versions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = cache;
    append_instructions(context, messages, update.text, false, None, update.changes).await
}

async fn append_instructions(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    text: String,
    baseline: bool,
    baseline_identity: Option<String>,
    changes: Vec<AgentInstructionChange>,
) -> Result<(), LoopError> {
    let recorded = SessionMessage::new(
        context.next_message_id(),
        crate::session::message::Role::User,
        MessageSource::AgentInstructions {
            form: Some(ContextForm::Instructions),
            baseline,
            baseline_identity,
            changes,
        },
        vec![ContentBlock::Text { text: text.clone() }],
    );
    context
        .session
        .append(SessionEvent::UserMessage { message: recorded })
        .await?;
    messages.push(Message::new(Role::User, vec![ContentBlock::Text { text }]));
    Ok(())
}

async fn prepare_time(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    turn: u64,
    step: u64,
) -> Result<(), LoopError> {
    let events = context.session.replay().await.unwrap_or_default();
    let times = event_times(context, &events).await;
    let state = time::fold_state(&events, &times);
    let now = now_ms();
    if !time::injection_due(&state, now, time::DEFAULT_REFRESH_INTERVAL_MS) {
        return Ok(());
    }
    let proposed = recorded_user_messages(&events);
    let browser = if state.browser_turn == Some(turn) {
        time::derive_browser_zone(&state.browser_time_zones, &proposed)
    } else {
        time::derive_browser_zone(&[], &proposed)
    };
    let zone = match &browser {
        time::BrowserZone::Resolved(zone) => zone.clone(),
        _ => time::process_time_zone(),
    };
    let previous = if step == 1 {
        state.last_message_time
    } else {
        state.last_turn_injection_time
    };
    let text = time::render_reading(now, turn, step, previous, &zone, &browser);
    let recorded = time::time_message(context.next_message_id(), text.clone());
    context
        .session
        .append(SessionEvent::UserMessage { message: recorded })
        .await?;
    messages.push(Message::new(Role::User, vec![ContentBlock::Text { text }]));
    Ok(())
}

async fn prepare_tmux(
    context: &LoopContext,
    messages: &mut Vec<Message>,
    turn: u64,
) -> Result<(), LoopError> {
    let events = context.session.replay().await.unwrap_or_default();
    let times = event_times(context, &events).await;
    let previous = tmux::previous_injection(&events, &times);
    let now = now_ms();
    if !tmux::injection_due(previous.as_ref(), now, 0) {
        return Ok(());
    }
    let Some(location) = tmux::query_location() else {
        return Ok(());
    };
    let state = tmux::render_state(&location);
    if previous.as_ref().is_some_and(|(seen, _)| seen == &state) {
        return Ok(());
    }
    let text = tmux::render_reading(&location, turn);
    let recorded = tmux::tmux_message(context.next_message_id(), text.clone());
    context
        .session
        .append(SessionEvent::UserMessage { message: recorded })
        .await?;
    messages.insert(
        0,
        Message::new(Role::User, vec![ContentBlock::Text { text }]),
    );
    Ok(())
}

async fn event_times(context: &LoopContext, events: &[SessionEvent]) -> Vec<Option<u64>> {
    let times = context.session.replay_times().await;
    if times.len() == events.len() && times.iter().any(Option::is_some) {
        return times;
    }
    if let Some(catalog) = &context.session_catalog {
        let times = catalog.read_times(context.agent_id.as_str()).await;
        if times.len() == events.len() {
            return times;
        }
    }
    vec![None; events.len()]
}

fn recorded_user_messages(events: &[SessionEvent]) -> Vec<SessionMessage> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::UserMessage { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

async fn session_cwd(context: &LoopContext) -> Option<std::path::PathBuf> {
    if let Some(state) = &context.working_directory {
        let current = state.lock().await.current().to_owned();
        if !current.is_empty() {
            return Some(std::path::PathBuf::from(current));
        }
    }
    None
}

/// Rewrites `@[label](dsh-session:…)` mentions for the model-facing transcript.
///
/// The durable log keeps the original token; derive rebuilds from that log, so the loop reapplies
/// this rewrite after `model_messages`.
pub fn rewrite_mentions_in_place(messages: &mut [Message]) {
    for message in messages.iter_mut() {
        if message.role != Role::User {
            continue;
        }
        let text = message_text(message);
        if is_injected_context(&text) {
            continue;
        }
        if let Ok(parsed) = context::parse_text(&text)
            && parsed.text != text
        {
            replace_text(message, parsed.text);
        }
    }
}

fn is_injected_context(text: &str) -> bool {
    text.starts_with("## Referenced sessions")
        || text.starts_with("<system-reminder>")
        || text.starts_with("Time sampled while preparing")
        || text.starts_with("tmux location (turn ")
}

fn message_text(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn replace_text(message: &mut Message, text: String) {
    let mut replaced = false;
    for block in &mut message.content {
        if let ContentBlock::Text { text: slot } = block {
            if replaced {
                slot.clear();
            } else {
                *slot = text.clone();
                replaced = true;
            }
        }
    }
    if !replaced {
        message.content.push(ContentBlock::Text { text });
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn instruction_error(error: InstructionError) -> LoopError {
    match error {
        InstructionError::Cancelled => LoopError::Cancelled,
        other => LoopError::Context(other.to_string()),
    }
}

fn reference_error(error: ReferenceError) -> LoopError {
    if error.code() == context::ErrorCode::Cancelled {
        LoopError::Cancelled
    } else {
        LoopError::Context(format!("{}: {}", error.code().as_str(), error.message()))
    }
}
