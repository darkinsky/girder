//! The `goal` projection the browser dock reads.
//!
//! The log has no `goal/change` events yet, so the fold itself stays `null`. A goal created through
//! `goals.*` is kept per session for this process and overlaid when a session's projections are
//! served. Restart clears it, matching the domain rule that a fresh process does not continue an
//! objective on its own.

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
    let mut goal = json!({
        "id": live.goal.id.as_str(),
        "revision": live.goal.revision,
        "objective": live.goal.objective,
        "phase": live.goal.phase.as_str(),
        "maxGoalRounds": live.goal.max_rounds,
    });
    if let Some(reason) = &live.goal.blocked_reason {
        goal["blockedReason"] = json!({
            "code": reason.code,
            "message": reason.message,
        });
    }
    Some(json!({
        "goal": goal,
        "roundsStarted": live.goal.rounds_started,
        "createdAt": live.goal.created_at,
        "updatedAt": live.updated_at,
    }))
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

    fn apply(&self, state: Value, _event: &crate::session::SessionEvent, _seq: Seq) -> Value {
        state
    }
}
