//! The `goal` projection the browser dock reads.
//!
//! Durable `goal/change` events provide the goal snapshot. The process-local board still carries
//! activation, because a restored goal must remain disarmed until the user explicitly resumes it.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::goal::{Activation, Goal};
use crate::session::projection::{Projection, Seq};

struct LiveGoal {
    goal: Goal,
    activation: Activation,
    updated_at: u64,
}

fn board() -> &'static Mutex<BTreeMap<String, LiveGoal>> {
    static BOARD: OnceLock<Mutex<BTreeMap<String, LiveGoal>>> = OnceLock::new();
    BOARD.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn board_guard() -> MutexGuard<'static, BTreeMap<String, LiveGoal>> {
    board().lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wakes projection streams after a session's live goal changes.
pub fn changes() -> std::sync::Arc<Notify> {
    static CHANGES: OnceLock<std::sync::Arc<Notify>> = OnceLock::new();
    std::sync::Arc::clone(CHANGES.get_or_init(|| std::sync::Arc::new(Notify::new())))
}

/// Records the goal a session's open projection should show.
pub fn remember(session_id: &str, goal: Goal, activation: Activation, updated_at: u64) {
    board_guard().insert(
        session_id.to_owned(),
        LiveGoal {
            goal,
            activation,
            updated_at,
        },
    );
    changes().notify_waiters();
}

/// Removes the goal shown for one session.
pub fn forget(session_id: &str) {
    if board_guard().remove(session_id).is_some() {
        changes().notify_waiters();
    }
}

/// The process-local goal for one session, when one is current.
pub fn load(session_id: &str) -> Option<(Goal, Activation)> {
    board_guard()
        .get(session_id)
        .map(|live| (live.goal.clone(), live.activation))
}

/// The process-local goal and its last mutation time.
pub fn load_with_updated_at(session_id: &str) -> Option<(Goal, Activation, u64)> {
    board_guard()
        .get(session_id)
        .map(|live| (live.goal.clone(), live.activation, live.updated_at))
}

/// The browser `GoalProjection` object, or `None` when the session has no current goal.
pub fn projection_value(session_id: &str) -> Option<Value> {
    let guard = board_guard();
    let live = guard.get(session_id)?;
    Some(goal_value(&live.goal, live.updated_at))
}

fn goal_value(goal: &Goal, updated_at: u64) -> Value {
    let mut goal_value = json!({
        "id": goal.id.as_str(),
        "revision": goal.revision,
        "objective": goal.objective,
        "phase": goal.phase.as_str(),
        "maxGoalRounds": goal.max_rounds,
    });
    if let Some(reason) = &goal.blocked_reason {
        goal_value["blockedReason"] = json!({
            "code": reason.code,
            "message": reason.message,
        });
    }
    json!({
        "goal": goal_value,
        "roundsStarted": goal.rounds_started,
        "createdAt": goal.created_at,
        "updatedAt": updated_at,
    })
}

/// Folded goal state. Live goals are overlaid later, because this fold cannot see the session id.
pub struct GoalProjection;

impl Projection for GoalProjection {
    fn key(&self) -> &'static str {
        "goal"
    }

    fn in_summary(&self) -> bool {
        false
    }

    fn init(&self) -> Value {
        Value::Null
    }

    fn apply(&self, state: Value, event: &crate::session::SessionEvent, _seq: Seq) -> Value {
        match event {
            crate::session::SessionEvent::GoalChange {
                goal: Some(goal),
                updated_at,
                ..
            } => goal_value(goal, *updated_at),
            crate::session::SessionEvent::GoalChange { goal: None, .. } => Value::Null,
            _ => state,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_goal_changes_fold_into_the_projection() {
        let goal = {
            let mut state = crate::goal::GoalState::new();
            state
                .create(
                    crate::goal::GoalId::new("goal-1").expect("id"),
                    "Persist the objective.",
                    None,
                    10,
                )
                .expect("goal")
        };
        let projection = GoalProjection;
        let value = projection.apply(
            Value::Null,
            &crate::SessionEvent::GoalChange {
                operation: "create".to_owned(),
                goal: Some(goal),
                rounds_started: 0,
                created_at: 10,
                updated_at: 11,
            },
            1,
        );
        assert_eq!(value["goal"]["objective"], "Persist the objective.");
        assert_eq!(value["roundsStarted"], 0);
        assert_eq!(value["updatedAt"], 11);

        let cleared = projection.apply(
            value,
            &crate::SessionEvent::GoalChange {
                operation: "clear".to_owned(),
                goal: None,
                rounds_started: 0,
                created_at: 0,
                updated_at: 12,
            },
            2,
        );
        assert_eq!(cleared, Value::Null);
    }
}
