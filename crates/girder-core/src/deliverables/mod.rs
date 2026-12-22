//! Upstream `packages/deliverables`.

pub mod deliverable;
pub mod files;
pub mod live;
pub mod present;
pub mod workspace_changes;

use std::sync::Arc;

use crate::core::events::EventBus;
use crate::session::Session;

pub use files::{
    SessionFileError, cwd_from_events, resolve_session_regular_file, session_regular_file_size,
};
pub use live::{
    LiveSession, eligible_cwd, forget_live_session, live_session, note_live_cwd,
    register_live_session,
};
pub use present::{commit_if_success, is_presented_data, is_presented_file, open_turn};
pub use workspace_changes::{
    LiveWorkspaceChanges, WorkspaceChangesHost, host as workspace_changes_host,
    mount as mount_workspace_changes,
};

/// Registers a live Session and mounts workspace-changes on `bus` once.
pub async fn ensure_host(bus: &EventBus) {
    if workspace_changes::host().is_none() {
        let _ = workspace_changes::mount(bus, workspace_changes::ChangesConfig::default()).await;
    }
    if let Some(session_bus) = crate::session::event_bus()
        && !std::ptr::eq(session_bus.as_ref(), bus)
        && let Some(host) = workspace_changes::host()
    {
        static SESSION_FS: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        if SESSION_FS.set(()).is_ok() {
            workspace_changes::attach_fs_only(session_bus, host);
        }
    }
}

/// Records the Session the current turn belongs to.
pub fn bind_turn_session(
    session_id: &str,
    session: Arc<dyn Session>,
    cwd: Option<String>,
    origin: Option<String>,
    delegation_depth: u64,
) {
    register_live_session(
        session_id,
        LiveSession {
            session,
            cwd,
            origin,
            delegation_depth,
        },
    );
}

/// Starts recording after `turn/start` is durable.
pub async fn on_turn_start(bus: &EventBus, session_id: &str, session: Arc<dyn Session>, turn: u64) {
    ensure_host(bus).await;
    let cwd = live_session(session_id)
        .and_then(|live| live.cwd)
        .or_else(|| session.working_directory());
    bind_turn_session(
        session_id,
        Arc::clone(&session),
        cwd.clone(),
        live_session(session_id).and_then(|live| live.origin),
        live_session(session_id).map_or(0, |live| live.delegation_depth),
    );
    let Some(host) = workspace_changes::host() else {
        return;
    };
    let Some(live) = live_session(session_id) else {
        return;
    };
    let Some(cwd) = eligible_cwd(&live).or(cwd) else {
        return;
    };
    if live.origin.as_deref() == Some("subagent") || live.delegation_depth > 0 {
        return;
    }
    let recorder = host
        .service
        .recorder_for(session_id, session, cwd, host.env.clone())
        .await;
    recorder.start(turn).await;
}

/// Observes a settled tool result for the open turn.
pub async fn on_tool_result(session_id: &str) {
    let Some(host) = workspace_changes::host() else {
        return;
    };
    if let Some(recorder) = host.service.recorder(session_id).await {
        recorder.observe_tool_result().await;
    }
}

/// Records the turn after `turn/end`.
pub async fn on_turn_end(session_id: &str, turn: u64) {
    let Some(host) = workspace_changes::host() else {
        return;
    };
    if let Some(recorder) = host.service.recorder(session_id).await {
        recorder.end(turn).await;
    }
}
