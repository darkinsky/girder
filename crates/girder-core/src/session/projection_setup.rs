//! Assembling the projection registry a deployment serves.
//!
//! # The gap this closes
//!
//! `ProjectionRegistry` had ten implementations and **zero registrations in production code**: every
//! `impl Projection for …` existed, several had tests, and `serve` created an empty registry. So
//! `session.state` answered `projections: {}` and `session.observeProjections` streamed an empty map
//! -- not because anything failed, but because nothing was ever registered.
//!
//! That is the same defect this whole pass kept meeting, one layer up: a subsystem complete in its
//! parts and never assembled.
//!
//! # Why one function
//!
//! A projection registry is a set, and a set assembled in three places is three sets. One function
//! means `serve` and a test cannot disagree about what a session's state contains.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};

use crate::llm::ContentBlock;
use crate::llm::request_header::{EpochHeader, canonical_header};
use crate::llm::token_meter::{estimate_blocks, estimate_text};
use crate::llm::token_projection::{ROLE_OVERHEAD, estimate_tools};
use crate::session::SessionEvent;
use crate::session::projection::{
    ModelSelectionProjection, Projection, ProjectionRegistry, Seq, TitleProjection, TurnBoundary,
};

struct SliceClock(Vec<Option<u64>>);

impl crate::session::stats_rollup::TimeSource for SliceClock {
    fn at_ms(&self, seq: Seq) -> Option<i64> {
        let index = usize::try_from(seq.checked_sub(1)?).ok()?;
        let ms = (*self.0.get(index)?)?;
        i64::try_from(ms).ok()
    }
}

/// Folds `events` through `registry` using the recorded event timestamps when available.
#[must_use]
pub fn project_with_times(
    registry: &ProjectionRegistry,
    events: &[SessionEvent],
    times: &[Option<u64>],
) -> crate::session::projection::Projected {
    let mut projected = registry.project(events);
    apply_timed_overrides(&mut projected, events, times, false);
    projected
}

/// Folds one session the way [`project_with_times`] does, and refreshes the persisted cache when
/// that cache agrees.
///
/// The served value is the host fold. The persisted cache is adopted only when its wired snapshot
/// has the same watermark and the same values; a refusal, a gap, or a disagreement leaves the host
/// fold in place and does not write the disagreeing rows back. Timestamp overrides still run after
/// that choice, so a cache row never replaces `sessionStats` or `sessionListMetadata` on its own.
///
/// `inherited_event_count` is the parent's cut. This build's catalog does not store one, so callers
/// pass `0`. An unseeded header with a non-zero cut is refused by the cache and the host fold is
/// served instead.
#[must_use]
pub fn project_with_times_cached(
    registry: &ProjectionRegistry,
    facts: &crate::session::session_final::HeaderFacts,
    inherited_event_count: u64,
    events: &[SessionEvent],
    times: &[Option<u64>],
) -> crate::session::projection::Projected {
    let hosted = registry.project(events);
    let mut projected =
        agree_with_persisted_cache(registry, facts, inherited_event_count, events, &hosted)
            .unwrap_or(hosted);
    apply_timed_overrides(&mut projected, events, times, false);
    projected
}

fn deployment_projection_cache()
-> &'static crate::session::projection_cache::PersistedProjectionCache<
    crate::session::projection_cache::MemoryStore,
> {
    static CACHE: OnceLock<
        crate::session::projection_cache::PersistedProjectionCache<
            crate::session::projection_cache::MemoryStore,
        >,
    > = OnceLock::new();
    CACHE.get_or_init(|| {
        crate::session::projection_cache::PersistedProjectionCache::new(
            crate::session::projection_cache::MemoryStore::session_projcache(),
            crate::session::projection_cache::WritePolicy::validated(64, 1_000)
                .expect("projection cache write policy"),
        )
    })
}

/// Returns the cache's wired snapshot when it matches `hosted`.
///
/// A match also checkpoints the restored cells. A mismatch does not write: storing the cache's
/// own rows after it disagreed would make the next read disagree again.
fn agree_with_persisted_cache(
    registry: &ProjectionRegistry,
    facts: &crate::session::session_final::HeaderFacts,
    inherited_event_count: u64,
    events: &[SessionEvent],
    hosted: &crate::session::projection::Projected,
) -> Option<crate::session::projection::Projected> {
    let versioned: Vec<Arc<dyn crate::session::projection_extra::VersionedProjection>> = registry
        .definitions()
        .iter()
        .map(|definition| {
            Arc::new(crate::session::projection_extra::Versioned::new(
                Arc::clone(definition),
                crate::session::projection::PROJECTION_CACHE_VERSION,
            )) as Arc<dyn crate::session::projection_extra::VersionedProjection>
        })
        .collect();
    let fold = crate::session::projection_extra::ProjectionCache::new(versioned).ok()?;
    let numbered: Vec<(Seq, SessionEvent)> = events
        .iter()
        .enumerate()
        .map(|(index, event)| {
            (
                u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1),
                event.clone(),
            )
        })
        .collect();
    let snapshot = deployment_projection_cache()
        .hydrate_prepared(facts, inherited_event_count, &numbered, &fold)
        .ok()?;
    let wired = wire_snapshot(registry, &snapshot.values)?;
    if snapshot.as_of != hosted.as_of || wired != hosted.values {
        return None;
    }
    let _ =
        deployment_projection_cache().checkpoint_now(facts, inherited_event_count, &fold, || {});
    Some(crate::session::projection::Projected {
        as_of: snapshot.as_of,
        values: wired,
    })
}

fn wire_snapshot(
    registry: &ProjectionRegistry,
    raw: &BTreeMap<String, Value>,
) -> Option<BTreeMap<String, Value>> {
    let definitions = registry.definitions();
    if definitions.len() != raw.len() {
        return None;
    }
    let mut values = BTreeMap::new();
    for definition in definitions {
        let state = raw.get(definition.key())?;
        values.insert(definition.key().to_owned(), definition.wire(state));
    }
    Some(values)
}

/// Folds the summary projections for `events` using the recorded event timestamps when available.
#[must_use]
pub fn project_summary_with_times(
    registry: &ProjectionRegistry,
    events: &[SessionEvent],
    times: &[Option<u64>],
) -> crate::session::projection::Projected {
    let mut projected = registry.project_summary(events);
    apply_timed_overrides(&mut projected, events, times, true);
    projected
}

fn apply_timed_overrides(
    projected: &mut crate::session::projection::Projected,
    events: &[SessionEvent],
    times: &[Option<u64>],
    summary_only: bool,
) {
    if !times.iter().any(Option::is_some) {
        return;
    }
    let clock: Arc<dyn crate::session::stats_rollup::TimeSource> =
        Arc::new(SliceClock(times.to_vec()));
    let stats = crate::session::stats_rollup::StatsProjection::new(Arc::clone(&clock));
    let meta = crate::session::top::SessionListMetadataProjection::new(Arc::clone(&clock));
    let timing = crate::subagent::descriptor::SubagentTimingProjection::new(Arc::clone(&clock));
    let targets: [&dyn Projection; 3] = [&stats, &meta, &timing];
    for target in targets {
        if summary_only && !target.in_summary() {
            continue;
        }
        let mut state = target.init();
        for (index, event) in events.iter().enumerate() {
            let seq = u64::try_from(index).unwrap_or(u64::MAX).saturating_add(1);
            state = target.apply(state, event, seq);
        }
        projected
            .values
            .insert(target.key().to_owned(), target.wire(&state));
    }
    if !summary_only {
        projected.values.insert(
            "timeContext".to_owned(),
            crate::context::time::fold_state_json(events, times),
        );
        projected.values.insert(
            "tmuxContext".to_owned(),
            crate::context::tmux::fold_state_json(events, times),
        );
    }
}

/// Builds the registry a session's state is folded from.
///
/// The order is upstream's: the log-shaped folds first, then the session-level ones. Ordering matters
/// only for a reader inspecting `keys`, because each projection folds independently -- but a stable
/// order is what makes two runs answer the same list.
///
/// # Errors
///
/// [`crate::session::projection::ProjectionError`] on a duplicate key, which can only happen if two
/// projections claim one name. Reported rather than swallowed: a duplicate silently dropped would
/// make one of them dead without saying so.
pub fn assemble() -> Result<Arc<ProjectionRegistry>, crate::session::projection::ProjectionError> {
    let mut registry = ProjectionRegistry::new();
    for projection in base_projections() {
        registry.register(projection)?;
    }
    Ok(Arc::new(registry))
}

/// The projections this build can fold.
///
/// A `Vec<Arc<dyn Projection>>` rather than inlined registrations, so a caller that wants to add one
/// adds it here and every consumer sees it.
///
/// # Why these projections, and not every projection that exists
///
/// These are the folds whose upstream consumer is the Host itself: a session's state, its stats, its
/// turn outline, its token measurement, its working directory, its todos, token usage, context
/// pressure, context breakdown, and image limits. A projection whose only reader is a browser
/// (`turnOutline`'s rail) still belongs here, because the Host serves it; one that needs a
/// subsystem this build lacks does not.
#[must_use]
pub fn base_projections() -> Vec<Arc<dyn Projection>> {
    use crate::session::stats_rollup::Untimed;
    vec![
        // The reference fold: which turn is open, and where it started.
        Arc::new(TurnBoundary),
        // What model the session has used, so a picker opens on the one in effect.
        Arc::new(ModelSelectionProjection),
        // The session's title and what produced it.
        Arc::new(TitleProjection),
        // Whole-log turn and step counts with wall times. `Untimed` is the right source here: this
        // build's events carry their own timestamps, and a projection that dated them again would
        // disagree with the log it folded.
        Arc::new(crate::session::stats_rollup::StatsProjection::new(
            Arc::new(Untimed),
        )),
        // Every started turn with the seq a jump can page through.
        Arc::new(crate::session::proj_extra::TurnOutlineProjection),
        // The model-list metadata a session carries, so a picker can render a row without reading
        // the whole log.
        Arc::new(crate::session::top::SessionListMetadataProjection::new(
            Arc::new(Untimed),
        )),
        // Whether a session is eligible to be continued, which is what `session.continuation` reads.
        Arc::new(crate::session::top::ContinuationProjection),
        // The token measurement fold: what a retry can reuse instead of re-measuring.
        Arc::new(crate::llm::token_measurement::TokenMeasurementProjection),
        // Durable provider token usage across turns/steps.
        Arc::new(TokenUsageProjection),
        // Provider-anchored context occupancy and projected next prompt tokens.
        Arc::new(ContextPressureProjection),
        // Heuristic composition breakdown (`systemTokens` / `toolsTokens` / `messageTokens`).
        Arc::new(ContextBreakdownProjection),
        // The working directory in effect, which a shell tool reads before running anything.
        Arc::new(crate::shell::working_dir::WorkingDirectoryProjection),
        // Cards offered in assistant answers, and the decisions taken on them.
        Arc::new(crate::interaction::action_card_projection::ActionCardsProjection),
        // Whether plan mode is on, which the composer uses to pick a run mode.
        Arc::new(crate::core::plan_mode::PlanProjection),
        // The permission preset in effect, which the selector highlights.
        Arc::new(crate::credentials::permission_presets_rpc::PermissionsProjection),
        // The capability preset the composer sends with the next prompt.
        Arc::new(crate::preset::agent_presets::AgentPresetProjection),
        // Timed questions still waiting for a person.
        Arc::new(crate::interaction::questions_projection::UserQuestionsProjection),
        // Pending prompts.
        Arc::new(crate::api::inbox::InboxProjection),
        // Current turn todo list snapshot (`todo/write`), cleared on `turn/start`.
        Arc::new(TodosProjection),
        // Deployment image attachment limits advertised to web clients.
        Arc::new(ImageLimitsProjection),
        // The current objective. The log fold is null; a live `goals.*` write fills it per session.
        Arc::new(crate::goal::projection::GoalProjection),
        // Child identity (null until a `subagent/descriptor` lands).
        Arc::new(crate::subagent::descriptor::SubagentProjection),
        // Child timing (Untimed here; `apply_timed_overrides` re-folds with wall times).
        Arc::new(crate::subagent::descriptor::SubagentTimingProjection::new(
            Arc::new(Untimed),
        )),
        // Route that produced the latest assistant message (compaction answered-route).
        Arc::new(AnsweredRouteProjection),
        // Durable clock readings (`time-context`). Private to the Host pre-step path.
        Arc::new(crate::context::time::TimeContextProjection),
        // Durable tmux location (`tmux-context`). Private to the Host pre-step path.
        Arc::new(crate::context::tmux::TmuxContextProjection),
        // Value-bearing harness-dev paragraphs a session already admitted.
        Arc::new(crate::core::system_prompt::HarnessDevLegacyPromptProjection),
    ]
}

/// Fold of the latest assistant message's provider/model (DSH `compactionAnsweredRoute`).
struct AnsweredRouteProjection;

impl Projection for AnsweredRouteProjection {
    fn key(&self) -> &'static str {
        "compactionAnsweredRoute"
    }

    fn init(&self) -> Value {
        Value::Null
    }

    fn apply(&self, state: Value, event: &SessionEvent, _seq: Seq) -> Value {
        let SessionEvent::AssistantMessage { message } = event else {
            return state;
        };
        let crate::session::message::MessageSource::Model {
            provider, model, ..
        } = &message.source
        else {
            return state;
        };
        if provider.is_empty() || model.is_empty() {
            return state;
        }
        if state.get("provider").and_then(Value::as_str) == Some(provider.as_str())
            && state.get("model").and_then(Value::as_str) == Some(model.as_str())
        {
            return state;
        }
        json!({ "provider": provider, "model": model })
    }

    fn in_summary(&self) -> bool {
        true
    }
}

struct TodosProjection;

impl Projection for TodosProjection {
    fn key(&self) -> &'static str {
        "todos"
    }

    fn init(&self) -> Value {
        Value::Null
    }

    fn apply(&self, state: Value, event: &SessionEvent, _seq: Seq) -> Value {
        match event {
            SessionEvent::TodoWrite { todos } => serde_json::to_value(todos).unwrap_or(Value::Null),
            SessionEvent::TurnStart { .. } => Value::Null,
            _ => state,
        }
    }

    fn in_summary(&self) -> bool {
        false
    }
}

struct TokenUsageProjection;

impl Projection for TokenUsageProjection {
    fn key(&self) -> &'static str {
        "tokenUsage"
    }

    fn init(&self) -> Value {
        json!({
            "totals": {
                "uncachedInputTokens": 0u64,
                "outputTokens": 0u64,
                "cacheReadTokens": 0u64,
                "cacheWriteTokens": 0u64
            },
            "turn": Value::Null,
            "step": Value::Null,
            "last": Value::Null
        })
    }

    fn apply(&self, mut state: Value, event: &SessionEvent, _seq: Seq) -> Value {
        let Some(obj) = state.as_object_mut() else {
            return state;
        };
        match event {
            SessionEvent::TurnStart { turn } => {
                obj.insert("turn".to_owned(), Value::from(*turn));
                obj.insert("step".to_owned(), Value::Null);
                obj.insert("last".to_owned(), Value::Null);
            }
            SessionEvent::TurnEnd { .. } => {
                obj.insert("turn".to_owned(), Value::Null);
                obj.insert("step".to_owned(), Value::Null);
                obj.insert("last".to_owned(), Value::Null);
            }
            SessionEvent::StepStart { step, .. } => {
                obj.insert("step".to_owned(), Value::from(*step));
                obj.insert("last".to_owned(), Value::Null);
            }
            SessionEvent::StepEnd { .. } => {
                obj.insert("step".to_owned(), Value::Null);
                obj.insert("last".to_owned(), Value::Null);
            }
            SessionEvent::LlmRetry { .. } => {
                obj.insert("last".to_owned(), Value::Null);
            }
            SessionEvent::ModelUsage {
                input_tokens,
                output_tokens,
                ..
            } => {
                let turn = obj.get("turn").and_then(Value::as_u64);
                let step = obj.get("step").and_then(Value::as_u64);
                let prev = obj.get("last").and_then(Value::as_object).and_then(|last| {
                    let lt = last.get("turn").and_then(Value::as_u64)?;
                    let ls = last.get("step").and_then(Value::as_u64)?;
                    let li = last.get("input").and_then(Value::as_u64)?;
                    let lo = last.get("output").and_then(Value::as_u64)?;
                    (turn == Some(lt) && step == Some(ls)).then_some((li, lo))
                });
                let mut cur_input = obj
                    .get("totals")
                    .and_then(|t| t.get("uncachedInputTokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let mut cur_output = obj
                    .get("totals")
                    .and_then(|t| t.get("outputTokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some((li, lo)) = prev {
                    cur_input = cur_input.saturating_sub(li);
                    cur_output = cur_output.saturating_sub(lo);
                }
                cur_input = cur_input.saturating_add(*input_tokens);
                cur_output = cur_output.saturating_add(*output_tokens);
                obj.insert(
                    "totals".to_owned(),
                    json!({
                        "uncachedInputTokens": cur_input,
                        "outputTokens": cur_output,
                        "cacheReadTokens": 0u64,
                        "cacheWriteTokens": 0u64
                    }),
                );
                let next_last = match (turn, step) {
                    (Some(t), Some(s)) => json!({
                        "turn": t,
                        "step": s,
                        "input": *input_tokens,
                        "output": *output_tokens
                    }),
                    _ => Value::Null,
                };
                obj.insert("last".to_owned(), next_last);
            }
            _ => {}
        }
        state
    }

    fn wire(&self, state: &Value) -> Value {
        state
            .get("totals")
            .cloned()
            .unwrap_or_else(|| json!({ "uncachedInputTokens": 0u64, "outputTokens": 0u64, "cacheReadTokens": 0u64, "cacheWriteTokens": 0u64 }))
    }
}

fn price_system_blocks(blocks: &[ContentBlock]) -> u64 {
    if blocks.is_empty() {
        return 0;
    }
    let mut rendered = String::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => rendered.push_str(text),
            other => {
                if let Ok(json) = serde_json::to_string(other) {
                    rendered.push_str(&json);
                }
            }
        }
    }
    estimate_text(&rendered).saturating_add(ROLE_OVERHEAD)
}

fn apply_surface_event(
    state: &mut serde_json::Map<String, Value>,
    event: &SessionEvent,
) -> Option<u64> {
    let mut nodes: Vec<Value> = state
        .get("nodes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let placed_tokens = match event {
        SessionEvent::SystemMessage { message, .. } => {
            let tokens = price_system_blocks(&message.content);
            nodes.push(json!({
                "id": message.id.as_str(),
                "tokens": tokens,
                "isSystem": true
            }));
            Some(tokens)
        }
        SessionEvent::DeveloperMessage { message, .. }
        | SessionEvent::UserMessage { message }
        | SessionEvent::AssistantMessage { message } => {
            let tokens = estimate_blocks(&message.content).saturating_add(ROLE_OVERHEAD);
            nodes.push(json!({
                "id": message.id.as_str(),
                "tokens": tokens,
                "isSystem": false
            }));
            Some(tokens)
        }
        SessionEvent::ToolResult { id, content, .. } => {
            let tokens = estimate_blocks(content).saturating_add(ROLE_OVERHEAD);
            nodes.push(json!({
                "id": id.as_str(),
                "tokens": tokens,
                "isSystem": false
            }));
            Some(tokens)
        }
        SessionEvent::CompactionSummary {
            id, text, shadowed, ..
        }
        | SessionEvent::CompactionCheckpoint {
            id,
            summary: text,
            shadowed,
            ..
        } => {
            let summary_block = [ContentBlock::Text { text: text.clone() }];
            let tokens = estimate_blocks(&summary_block).saturating_add(ROLE_OVERHEAD);
            let mut insert_at = None;
            let mut kept = Vec::with_capacity(nodes.len() + 1);
            for node in nodes {
                let node_id = node.get("id").and_then(Value::as_str);
                if node_id.is_some_and(|nid| shadowed.iter().any(|s| s == nid)) {
                    if insert_at.is_none() {
                        insert_at = Some(kept.len());
                    }
                } else {
                    kept.push(node);
                }
            }
            let summary_node = json!({
                "id": id.as_str(),
                "tokens": tokens,
                "isSystem": false
            });
            if let Some(pos) = insert_at {
                kept.insert(pos, summary_node);
            } else {
                kept.push(summary_node);
            }
            nodes = kept;
            Some(tokens)
        }
        _ => None,
    };
    if placed_tokens.is_some() {
        let surface_tokens: u64 = nodes
            .iter()
            .filter_map(|node| node.get("tokens").and_then(Value::as_u64))
            .sum();
        state.insert("nodes".to_owned(), Value::Array(nodes));
        state.insert("surfaceTokens".to_owned(), Value::from(surface_tokens));
    }
    placed_tokens
}

struct ContextPressureProjection;

impl Projection for ContextPressureProjection {
    fn key(&self) -> &'static str {
        "contextPressure"
    }

    fn init(&self) -> Value {
        json!({
            "surfaceTokens": 0u64,
            "nodes": [],
            "contextWindow": Value::Null,
            "pressureTokens": Value::Null,
            "sampledSurfaceTokens": Value::Null,
            "anchorExclude": Value::Null
        })
    }

    fn apply(&self, mut state: Value, event: &SessionEvent, _seq: Seq) -> Value {
        let Some(obj) = state.as_object_mut() else {
            return state;
        };
        match event {
            SessionEvent::RequestContext { context_window, .. } => {
                obj.insert(
                    "contextWindow".to_owned(),
                    context_window
                        .filter(|window| *window > 0)
                        .map_or(Value::Null, Value::from),
                );
            }
            SessionEvent::ModelUsage { input_tokens, .. } => {
                let surface = obj
                    .get("surfaceTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let exclude = obj
                    .get("anchorExclude")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                obj.insert("pressureTokens".to_owned(), Value::from(*input_tokens));
                obj.insert(
                    "sampledSurfaceTokens".to_owned(),
                    Value::from(surface.saturating_sub(exclude)),
                );
                obj.insert("anchorExclude".to_owned(), Value::Null);
            }
            _ => {}
        }
        if let Some(placed) = apply_surface_event(obj, event) {
            let exclude = if matches!(event, SessionEvent::AssistantMessage { .. }) {
                Value::from(placed)
            } else {
                Value::Null
            };
            obj.insert("anchorExclude".to_owned(), exclude);
        }
        state
    }

    fn in_summary(&self) -> bool {
        false
    }

    fn wire(&self, state: &Value) -> Value {
        let mut out = serde_json::Map::new();
        if let Some(window) = state.get("contextWindow").and_then(Value::as_u64) {
            out.insert("contextWindow".to_owned(), Value::from(window));
        }
        if let Some(pressure) = state.get("pressureTokens").and_then(Value::as_u64) {
            out.insert("pressureTokens".to_owned(), Value::from(pressure));
            if let Some(sampled) = state.get("sampledSurfaceTokens").and_then(Value::as_u64) {
                let surface = state
                    .get("surfaceTokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let delta = if surface >= sampled {
                    i64::try_from(surface - sampled).unwrap_or(i64::MAX)
                } else {
                    -i64::try_from(sampled - surface).unwrap_or(i64::MAX)
                };
                let projected = i64::try_from(pressure)
                    .unwrap_or(i64::MAX)
                    .saturating_add(delta)
                    .max(0);
                out.insert(
                    "projectedTokens".to_owned(),
                    Value::from(u64::try_from(projected).unwrap_or(u64::MAX)),
                );
            }
        }
        Value::Object(out)
    }
}

struct ContextBreakdownProjection;

impl Projection for ContextBreakdownProjection {
    fn key(&self) -> &'static str {
        "contextBreakdown"
    }

    fn init(&self) -> Value {
        json!({
            "surfaceTokens": 0u64,
            "toolsTokens": 0u64,
            "nodes": []
        })
    }

    fn apply(&self, mut state: Value, event: &SessionEvent, _seq: Seq) -> Value {
        let Some(obj) = state.as_object_mut() else {
            return state;
        };
        if let SessionEvent::RequestHeader { header } = event
            && let Ok(parsed) = serde_json::from_value::<EpochHeader>(header.clone())
        {
            let canonical = canonical_header(&parsed);
            let tools_tokens = estimate_tools(canonical.tools.as_deref().unwrap_or(&[]));
            obj.insert("toolsTokens".to_owned(), Value::from(tools_tokens));
        }
        let _ = apply_surface_event(obj, event);
        state
    }

    fn in_summary(&self) -> bool {
        false
    }

    fn wire(&self, state: &Value) -> Value {
        let surface_tokens = state
            .get("surfaceTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let tools_tokens = state
            .get("toolsTokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let system_tokens = state
            .get("nodes")
            .and_then(Value::as_array)
            .and_then(|nodes| {
                nodes.iter().rev().find_map(|node| {
                    let is_sys = node
                        .get("isSystem")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let tokens = node.get("tokens").and_then(Value::as_u64).unwrap_or(0);
                    (is_sys && tokens > 0).then_some(tokens)
                })
            })
            .unwrap_or(0);
        json!({
            "systemTokens": system_tokens,
            "toolsTokens": tools_tokens,
            "messageTokens": surface_tokens.saturating_sub(system_tokens),
        })
    }
}

struct ImageLimitsProjection;

impl Projection for ImageLimitsProjection {
    fn key(&self) -> &'static str {
        "imageLimits"
    }

    fn init(&self) -> Value {
        let limits = crate::AttachmentLimits::default();
        json!({
            "maxImageBytes": limits.max_image_bytes,
            "maxImagesPerMessage": limits.max_images,
            "maxMessageImageBytes": limits.max_batch_bytes,
            "maxImagePixels": crate::attachment::DEFAULT_MAX_IMAGE_PIXELS,
            "maxImageDimension": crate::attachment::DEFAULT_MAX_IMAGE_DIMENSION,
            "mediaTypes": crate::attachment::ACCEPTED_IMAGE_TYPES
        })
    }

    fn apply(&self, state: Value, _event: &SessionEvent, _seq: Seq) -> Value {
        state
    }

    fn in_summary(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembling_registers_every_projection() {
        // The defect this module closes: ten implementations, zero registrations.
        let registry = assemble().expect("assembled");
        let keys = registry.keys();
        assert!(keys.contains(&"turnBoundary"), "{keys:?}");
        assert!(keys.contains(&"modelSelection"), "{keys:?}");
        assert!(keys.contains(&"title"), "{keys:?}");
        assert!(keys.contains(&"sessionStats"), "{keys:?}");
        assert!(keys.contains(&"turnOutline"), "{keys:?}");
        assert!(keys.contains(&"plan"), "{keys:?}");
        assert!(keys.contains(&"permissions"), "{keys:?}");
        assert!(keys.contains(&"agentPreset"), "{keys:?}");
        assert!(keys.contains(&"userQuestions"), "{keys:?}");
        assert!(keys.contains(&"inbox"), "{keys:?}");
        assert!(keys.contains(&"goal"), "{keys:?}");
        assert!(keys.contains(&"todos"), "{keys:?}");
        assert!(keys.contains(&"tokenUsage"), "{keys:?}");
        assert!(keys.contains(&"contextPressure"), "{keys:?}");
        assert!(keys.contains(&"contextBreakdown"), "{keys:?}");
        assert!(keys.contains(&"imageLimits"), "{keys:?}");
        let projected = registry
            .project(&[])
            .with_live_goal("goal-projection-absent");
        assert!(projected.values["goal"].is_null());
        assert!(projected.values["todos"].is_null());
        assert_eq!(projected.values["contextPressure"], json!({}));
        assert_eq!(
            projected.values["tokenUsage"],
            json!({
                "uncachedInputTokens": 0,
                "outputTokens": 0,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            })
        );
        assert_eq!(
            projected.values["contextBreakdown"],
            json!({
                "systemTokens": 0,
                "toolsTokens": 0,
                "messageTokens": 0
            })
        );
        assert!(
            projected.values["imageLimits"]["maxImageBytes"]
                .as_u64()
                .is_some()
        );
    }

    #[test]
    fn todos_and_token_projections_fold_expected_shapes() {
        use crate::session::message::{Message, MessageSource, Role};
        use crate::todo::tool::{Status, Todo};
        use crate::util::brand::MessageId;

        let registry = assemble().expect("assembled");
        let events = vec![
            SessionEvent::TurnStart { turn: 1 },
            SessionEvent::RequestContext {
                provider: "deepseek".to_owned(),
                model: "deepseek-flash".to_owned(),
                context_window: Some(128_000),
                system_prompt_update: None,
            },
            SessionEvent::SystemMessage {
                turn: 1,
                step: 1,
                message: Message::system(MessageId::new("sys-1").expect("id"), "System guidance"),
            },
            SessionEvent::UserMessage {
                message: Message::user(MessageId::new("u-1").expect("id"), "hello"),
            },
            SessionEvent::TodoWrite {
                todos: vec![Todo {
                    content: "step one".to_owned(),
                    status: Status::InProgress,
                }],
            },
            SessionEvent::StepStart { turn: 1, step: 1 },
            SessionEvent::AssistantMessage {
                message: Message::new(
                    MessageId::new("a-1").expect("id"),
                    Role::Assistant,
                    MessageSource::Model {
                        provider: "deepseek".to_owned(),
                        model: "deepseek-flash".to_owned(),
                        replay_state: None,
                    },
                    vec![ContentBlock::Text {
                        text: "hi".to_owned(),
                    }],
                ),
            },
            SessionEvent::ModelUsage {
                model: "deepseek-flash".to_owned(),
                input_tokens: 500,
                output_tokens: 40,
            },
            SessionEvent::TurnEnd {
                turn: 1,
                reason: crate::session::TurnEndReason::Completed,
            },
        ];
        let projected = registry.project(&events);
        assert_eq!(
            projected.values["todos"],
            json!([{ "content": "step one", "status": "in_progress" }])
        );
        assert_eq!(
            projected.values["tokenUsage"],
            json!({
                "uncachedInputTokens": 500,
                "outputTokens": 40,
                "cacheReadTokens": 0,
                "cacheWriteTokens": 0
            })
        );
        assert_eq!(
            projected.values["contextPressure"]["contextWindow"],
            json!(128_000)
        );
        assert_eq!(
            projected.values["contextPressure"]["pressureTokens"],
            json!(500)
        );
        assert!(
            projected.values["contextPressure"]["projectedTokens"]
                .as_u64()
                .is_some()
        );
        assert!(
            projected.values["contextBreakdown"]["systemTokens"]
                .as_u64()
                .unwrap_or(0)
                > 0
        );

        let cleared =
            registry.project(&[events, vec![SessionEvent::TurnStart { turn: 2 }]].concat());
        assert!(cleared.values["todos"].is_null());
    }

    #[test]
    fn the_registry_is_not_empty() {
        // The symptom that started this: `session.state` answered `projections: {}`.
        let registry = assemble().expect("assembled");
        assert!(!registry.keys().is_empty());
    }

    #[test]
    fn keys_are_stable_across_assemblies() {
        // Two runs of the same build must answer the same list.
        assert_eq!(
            assemble().expect("first").keys(),
            assemble().expect("second").keys()
        );
    }

    #[test]
    fn a_cached_read_matches_the_host_fold_twice() {
        let registry = assemble().expect("assembled");
        let events = vec![
            SessionEvent::user_text("u1", "hi"),
            SessionEvent::TurnStart { turn: 1 },
            SessionEvent::SessionTitle {
                title: "Hello".to_owned(),
                message_seqs: vec![1],
                source: "user".to_owned(),
            },
        ];
        let times = vec![
            Some(1_700_000_000_000),
            Some(1_700_000_000_050),
            Some(1_700_000_000_100),
        ];
        let direct = project_with_times(&registry, &events, &times);
        let facts = crate::session::session_final::HeaderFacts::new(
            crate::FormatVersion::CURRENT.as_number(),
            format!("projection-cache-{}", std::process::id()),
            42,
        );
        let first = project_with_times_cached(&registry, &facts, 0, &events, &times);
        let second = project_with_times_cached(&registry, &facts, 0, &events, &times);
        assert_eq!(first, direct);
        assert_eq!(second, direct);
        assert_eq!(first.values["title"], json!("Hello"));
        assert_eq!(
            first.values["sessionListMetadata"]["lastPromptAt"],
            json!(1_700_000_000_000_u64)
        );

        let empty_direct = project_with_times(&registry, &[], &[]);
        let empty_facts = crate::session::session_final::HeaderFacts::new(
            crate::FormatVersion::CURRENT.as_number(),
            format!("projection-cache-empty-{}", std::process::id()),
            7,
        );
        assert_eq!(
            project_with_times_cached(&registry, &empty_facts, 0, &[], &[]),
            empty_direct
        );
    }
}
