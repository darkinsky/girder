//! Process-local table of live Sessions the deliverables Host serves.
//!
//! Recorders and `present.open` need the Session that owns a turn, its working directory, and
//! whether it is a subagent. The session log itself does not carry those facts on every event.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::session::Session;

/// Facts a live Session contributes to deliverables.
#[derive(Clone)]
pub struct LiveSession {
    /// Durable log.
    pub session: Arc<dyn Session>,
    /// Working directory recorded for this Session.
    pub cwd: Option<String>,
    /// Creation origin, `subagent` when this is a child.
    pub origin: Option<String>,
    /// Distance from the root session.
    pub delegation_depth: u64,
}

fn table() -> &'static Mutex<HashMap<String, LiveSession>> {
    static TABLE: OnceLock<Mutex<HashMap<String, LiveSession>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Registers or replaces one live Session.
pub fn register_live_session(id: impl Into<String>, live: LiveSession) {
    table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.into(), live);
}

/// Updates the working directory of a live Session.
pub fn note_live_cwd(id: &str, cwd: impl Into<String>) {
    if let Some(live) = table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get_mut(id)
    {
        live.cwd = Some(cwd.into());
    }
}

/// Drops one live Session.
pub fn forget_live_session(id: &str) {
    table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(id);
}

/// Looks up one live Session.
#[must_use]
pub fn live_session(id: &str) -> Option<LiveSession> {
    table()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(id)
        .cloned()
}

/// Whether this Session is a top-level Session with a recorded directory.
#[must_use]
pub fn eligible_cwd(live: &LiveSession) -> Option<String> {
    if live.origin.as_deref() == Some("subagent") || live.delegation_depth > 0 {
        return None;
    }
    live.cwd.clone().filter(|cwd| !cwd.is_empty())
}
