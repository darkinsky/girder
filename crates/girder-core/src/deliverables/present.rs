//! Durable `present` delivery: pending results commit only after a successful final tool result.
//!
//! Upstream `packages/deliverables/tool-present`.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use serde_json::{Value, json};

use crate::session::{Session, SessionEvent};

/// One file declared by `present`.
#[derive(Clone, Debug)]
pub struct PresentedFile {
    /// Absolute realpath.
    pub path: String,
    /// Optional description.
    pub description: Option<String>,
}

struct Pending {
    session: std::sync::Arc<dyn Session>,
    turn: u64,
    call_id: String,
    files: Vec<PresentedFile>,
}

fn pending() -> &'static Mutex<HashMap<String, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

fn key(session_id: &str, call_id: &str) -> String {
    format!("{session_id}\0{call_id}")
}

/// Remembers a successful `present` body until the final tool result is known.
pub fn remember(
    session_id: &str,
    session: std::sync::Arc<dyn Session>,
    turn: u64,
    call_id: &str,
    files: Vec<PresentedFile>,
) {
    pending()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(
            key(session_id, call_id),
            Pending {
                session,
                turn,
                call_id: call_id.to_owned(),
                files,
            },
        );
}

/// Drops a pending delivery without writing it.
pub fn forget(session_id: &str, call_id: &str) {
    pending()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key(session_id, call_id));
}

/// Appends `deliverables/presented` when the final result succeeded.
pub async fn commit_if_success(session_id: &str, call_id: &str, is_error: bool) {
    let pending = pending()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key(session_id, call_id));
    let Some(pending) = pending else {
        return;
    };
    if is_error {
        return;
    }
    let files: Vec<Value> = pending
        .files
        .into_iter()
        .map(|file| {
            let mut entry = json!({ "path": file.path });
            if let Some(description) = file.description {
                entry["description"] = json!(description);
            }
            entry
        })
        .collect();
    let _ = pending
        .session
        .append(SessionEvent::DeliverablesPresented {
            turn: pending.turn,
            call_id: pending.call_id,
            files,
        })
        .await;
}

/// Whether a recorded `deliverables/presented` payload is well-formed.
#[must_use]
pub fn is_presented_data(turn: u64, call_id: &str, files: &[Value]) -> bool {
    turn >= 1 && !call_id.is_empty() && files.iter().all(is_presented_file)
}

/// Whether one recorded presented file has a path and an optional string description.
#[must_use]
pub fn is_presented_file(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(path) = object.get("path").and_then(Value::as_str) else {
        return false;
    };
    if path.trim().is_empty() {
        return false;
    }
    match object.get("description") {
        None | Some(Value::Null) => true,
        Some(Value::String(_)) => true,
        Some(_) => false,
    }
}

/// Open turn number, when the log has a `turn/start` with no matching `turn/end`.
#[must_use]
pub fn open_turn(events: &[SessionEvent]) -> Option<u64> {
    let mut open = None;
    for event in events {
        match event {
            SessionEvent::TurnStart { turn } => open = Some(*turn),
            SessionEvent::TurnEnd { turn, .. } if open == Some(*turn) => open = None,
            _ => {}
        }
    }
    open
}
