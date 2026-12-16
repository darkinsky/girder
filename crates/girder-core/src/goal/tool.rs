//! Model-facing goal tools: `get_goal`, `create_goal`, and `update_goal`.
//!
//! Aligned with upstream `deepseek-harness/packages/goal/tool-goal`:
//! - `get_goal({})` reads the current goal state.
//! - `create_goal({ objective, max_goal_rounds? })` creates and arms a new goal.
//! - `update_goal({ goal_id, revision, action, objective?, max_goal_rounds?, blocked_reason? })`
//!   applies a CAS mutation (`edit` | `pause` | `resume` | `complete` | `blocked`).

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};
use crate::goal::{Activation, BlockReason, Goal, GoalId, GoalRef, GoalState, Phase};

/// Default consecutive rounds before a goal auto-blocks (upstream `blockedAfterConsecutiveRounds`).
pub const DEFAULT_BLOCKED_AFTER_CONSECUTIVE_ROUNDS: u32 = 3;

/// Registers `get_goal`, `create_goal`, and `update_goal` against shared `state`.
pub fn register_goal_tools(tools: &ToolRegistry, state: Arc<Mutex<GoalState>>) {
    tools.register(get_goal_tool(Arc::clone(&state)));
    tools.register(create_goal_tool(Arc::clone(&state)));
    tools.register(update_goal_tool(state));
}

/// Builds the `get_goal` tool.
#[must_use]
pub fn get_goal_tool(state: Arc<Mutex<GoalState>>) -> ToolDefinition {
    ToolDefinition::new(
        "get_goal",
        "Reads the current session goal, revision, phase, round counters, and activation state.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {}
        }),
        Arc::new(move |_args: Value, _ctx: ToolRunContext| {
            let state = Arc::clone(&state);
            Box::pin(async move {
                let Ok(state) = state.lock() else {
                    return Ok(ToolResult::error("the goal state is unavailable"));
                };
                Ok(render_state(&state))
            })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

/// Builds the `create_goal` tool.
#[must_use]
pub fn create_goal_tool(state: Arc<Mutex<GoalState>>) -> ToolDefinition {
    ToolDefinition::new(
        "create_goal",
        "Creates a new active and armed session goal.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "objective": {
                    "type": "string",
                    "description": "What this session should accomplish."
                },
                "max_goal_rounds": {
                    "type": "number",
                    "description": "Maximum number of automatic continuation rounds."
                }
            },
            "required": ["objective"]
        }),
        Arc::new(move |args: Value, _ctx: ToolRunContext| {
            let state = Arc::clone(&state);
            Box::pin(async move { Ok(create_goal(&args, &state)) })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

/// Builds the `update_goal` tool.
#[must_use]
pub fn update_goal_tool(state: Arc<Mutex<GoalState>>) -> ToolDefinition {
    ToolDefinition::new(
        "update_goal",
        "Updates the current session goal using compare-and-set revision checks.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "goal_id": {
                    "type": "string",
                    "description": "Id of the goal to mutate."
                },
                "revision": {
                    "type": "number",
                    "description": "Expected current revision for compare-and-set."
                },
                "action": {
                    "type": "string",
                    "enum": ["edit", "pause", "resume", "complete", "blocked"],
                    "description": "Mutation action to apply."
                },
                "objective": {
                    "type": "string",
                    "description": "Updated objective text (used by `edit`)."
                },
                "max_goal_rounds": {
                    "type": "number",
                    "description": "Updated round cap (used by `edit`)."
                },
                "blocked_reason": {
                    "type": "string",
                    "description": "Why the goal is blocked (required by `blocked`)."
                }
            },
            "required": ["goal_id", "revision", "action"]
        }),
        Arc::new(move |args: Value, _ctx: ToolRunContext| {
            let state = Arc::clone(&state);
            Box::pin(async move { Ok(update_goal(&args, &state)) })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

fn parse_positive_rounds(value: Option<&Value>) -> Result<Option<u32>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let Some(n) = v.as_u64() else {
                return Err("`max_goal_rounds` must be a positive integer".to_owned());
            };
            if n == 0 {
                return Err("`max_goal_rounds` must be a positive integer".to_owned());
            }
            let cap =
                u32::try_from(n).map_err(|_| "`max_goal_rounds` is out of range".to_owned())?;
            Ok(Some(cap))
        }
    }
}

fn create_goal(args: &Value, state: &Arc<Mutex<GoalState>>) -> ToolResult {
    let objective = args
        .get("objective")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if objective.trim().is_empty() {
        return ToolResult::error("`objective` is required");
    }
    let max_rounds = match parse_positive_rounds(args.get("max_goal_rounds")) {
        Ok(v) => v,
        Err(msg) => return ToolResult::error(msg),
    };

    let Ok(mut state) = state.lock() else {
        return ToolResult::error("the goal state is unavailable");
    };

    let Some(id) = GoalId::new(format!(
        "goal-{}",
        crate::context::instructions::digest(objective)
    )) else {
        return ToolResult::error("the goal id could not be built");
    };

    match state.create(
        id,
        objective.trim(),
        max_rounds,
        crate::schedule::now_millis(),
    ) {
        Ok(_) => render_state(&state),
        Err(error) => ToolResult::error(format!("cannot create the goal: {error}")),
    }
}

fn update_goal(args: &Value, state: &Arc<Mutex<GoalState>>) -> ToolResult {
    let goal_id = args
        .get("goal_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(id) = GoalId::new(goal_id) else {
        return ToolResult::error("`goal_id` is required");
    };
    let Some(revision) = args.get("revision").and_then(Value::as_u64) else {
        return ToolResult::error("`revision` must be a non-negative integer");
    };
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let reference = GoalRef { id, revision };

    let Ok(mut state) = state.lock() else {
        return ToolResult::error("the goal state is unavailable");
    };

    let result = match action {
        "edit" => {
            let objective = match args.get("objective") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => {
                    if s.trim().is_empty() {
                        return ToolResult::error("`objective` must not be blank");
                    }
                    Some(s.trim().to_owned())
                }
                Some(_) => return ToolResult::error("`objective` must be a string"),
            };
            let max_rounds = match parse_positive_rounds(args.get("max_goal_rounds")) {
                Ok(v) => v,
                Err(msg) => return ToolResult::error(msg),
            };
            if objective.is_none() && max_rounds.is_none() {
                return ToolResult::error(
                    "`edit` requires at least one of `objective` or `max_goal_rounds`",
                );
            }
            state.edit(&reference, objective, max_rounds)
        }
        "pause" => state.pause(&reference),
        "resume" => {
            // Upstream invariant: the model cannot resume a user-paused goal; only human commands may.
            if state
                .current()
                .is_some_and(|goal| goal.id == reference.id && goal.phase == Phase::Paused)
            {
                return ToolResult::error(
                    "a paused goal can only be resumed by the user, not by the model",
                );
            }
            state.resume(&reference)
        }
        "complete" => state.complete(&reference),
        "blocked" => {
            let reason = args
                .get("blocked_reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if reason.trim().is_empty() {
                return ToolResult::error("`blocked_reason` is required for `blocked`");
            }
            let Some(block_reason) = BlockReason::new("model-reported", reason.trim()) else {
                return ToolResult::error("`blocked_reason` must not be blank");
            };
            state.block(&reference, block_reason)
        }
        "" => return ToolResult::error("`action` is required"),
        other => {
            return ToolResult::error(format!(
                "`{other}` is not a goal action; expected edit, pause, resume, complete, or blocked"
            ));
        }
    };

    match result {
        Ok(_) => render_state(&state),
        Err(error) => ToolResult::error(format!("cannot {action} the goal: {error}")),
    }
}

fn goal_json(goal: &Goal) -> Value {
    let mut obj = json!({
        "id": goal.id.as_str(),
        "revision": goal.revision,
        "objective": goal.objective,
        "phase": goal.phase.as_str(),
        "roundsStarted": goal.rounds_started,
        "maxGoalRounds": goal.max_rounds,
    });
    if let Some(reason) = &goal.blocked_reason {
        obj["blockedReason"] = json!({
            "code": reason.code,
            "message": reason.message,
        });
    }
    obj
}

fn render_state(state: &GoalState) -> ToolResult {
    let value = match state.current() {
        None => json!({ "goal": Value::Null }),
        Some(goal) => {
            let activation = match state.activation() {
                Activation::Armed => "armed",
                Activation::Disarmed => "disarmed",
            };
            json!({
                "goal": goal_json(goal),
                "activation": activation,
            })
        }
    };
    ToolResult::with_value(value.to_string(), value)
}
