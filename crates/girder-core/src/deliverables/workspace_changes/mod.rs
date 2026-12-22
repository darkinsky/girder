//! Summarizes the files each top-level turn changed.
//!
//! Upstream `packages/deliverables/workspace-changes`.

pub mod capture;
pub mod compare;
pub mod git;
pub mod numstat;
pub mod paths;
pub mod recorder;
pub mod types;

use std::sync::{Arc, OnceLock};

use crate::core::agent_loop::{AgentTurnStopping, AgentTurnStoppingArgs};
use crate::core::events::{EventBus, Order};
use crate::core::fs_events::{FsDeleteIntent, FsEditIntent, FsIntentArgs, FsWriteIntent};
use crate::core::tools::{ToolExecution, ToolPreExecute};
use crate::session::{SessionDisposed, SessionEventNotice, SessionLifecycleArgs};

use super::live::{forget_live_session, live_session, note_live_cwd};
use git::{GitLimits, GitRunner, resolve_git};
use recorder::{RecorderEnvironment, WorkspaceChangesService};
use types::WorkspaceChangesConfig;

pub use recorder::{
    RecorderEnvironment as WorkspaceRecorderEnvironment, TurnRecorder,
    WorkspaceChangesService as LiveWorkspaceChanges,
};
pub use types::{
    SnapshotIds, WorkspaceChangedFile, WorkspaceChangesConfig as ChangesConfig,
    WorkspaceChangesSummary, WorkspaceDiffHunk, WorkspaceFileDiff,
};

static HOST: OnceLock<Arc<WorkspaceChangesHost>> = OnceLock::new();

/// Process Host that records turns and serves summaries.
pub struct WorkspaceChangesHost {
    /// Live summaries and comparisons.
    pub service: Arc<WorkspaceChangesService>,
    /// Shared recorder environment.
    pub env: RecorderEnvironment,
}

impl WorkspaceChangesHost {
    /// Builds a Host with validated bounds.
    pub async fn new(config: WorkspaceChangesConfig) -> Result<Self, String> {
        config.validate()?;
        let git = resolve_git().await.map(|executable| {
            GitRunner::new(
                executable,
                GitLimits {
                    timeout_ms: config.timeout_ms,
                    output_max_bytes: config.output_max_bytes,
                },
            )
        });
        if git.is_none() {
            eprintln!("workspace-changes: git is unavailable; only file-tool edits are summarized");
        }
        Ok(Self {
            service: Arc::new(WorkspaceChangesService::new()),
            env: RecorderEnvironment {
                git,
                temp_root: std::env::temp_dir(),
                config,
            },
        })
    }
}

/// Installs the process Host and listens for turns, filesystem intents, and disposal.
pub async fn mount(
    bus: &EventBus,
    config: WorkspaceChangesConfig,
) -> Result<Arc<WorkspaceChangesHost>, String> {
    let host = Arc::new(WorkspaceChangesHost::new(config).await?);
    let _ = HOST.set(Arc::clone(&host));
    attach(bus, Arc::clone(&host));
    Ok(host)
}

/// The mounted Host, when [`mount`] has run.
#[must_use]
pub fn host() -> Option<Arc<WorkspaceChangesHost>> {
    HOST.get().cloned()
}

fn attach(bus: &EventBus, host: Arc<WorkspaceChangesHost>) {
    let on_event = Arc::clone(&host);
    bus.on::<SessionEventNotice, _>("workspace-changes", Order::Append, move |args| {
        let host = Arc::clone(&on_event);
        tokio::spawn(async move {
            handle_session_event(&host, &args.session_id, &args.kind, args.turn).await;
        });
    });
    let on_stop = Arc::clone(&host);
    bus.on_serial::<AgentTurnStopping, _>(
        "workspace-changes",
        Order::Append,
        move |args: AgentTurnStoppingArgs| {
            let host = Arc::clone(&on_stop);
            Box::pin(async move {
                handle_stopping(&host, &args.session_id, args.turn).await;
                None
            })
        },
    );
    let on_dispose = Arc::clone(&host);
    bus.on::<SessionDisposed, _>(
        "workspace-changes",
        Order::Append,
        move |args: SessionLifecycleArgs| {
            let host = Arc::clone(&on_dispose);
            tokio::spawn(async move {
                host.service.dispose_session(&args.session_id).await;
                forget_live_session(&args.session_id);
            });
        },
    );
    attach_fs(bus, Arc::clone(&host));
    let on_pre = Arc::clone(&host);
    bus.on_waterfall::<ToolPreExecute, _>(
        "workspace-changes",
        Order::Prepend,
        move |args: ToolExecution, next| {
            let host = Arc::clone(&on_pre);
            Box::pin(async move {
                if let Some(recorder) = host.service.recorder(args.agent_id.as_str()).await {
                    recorder.settled().await;
                }
                next().await
            })
        },
    );
}

/// Listens for filesystem intents on a bus that file tools already publish to.
pub fn attach_fs_only(bus: &EventBus, host: Arc<WorkspaceChangesHost>) {
    attach_fs(bus, host);
}

fn attach_fs(bus: &EventBus, host: Arc<WorkspaceChangesHost>) {
    let write = Arc::clone(&host);
    bus.on_waterfall::<FsWriteIntent, _>(
        "workspace-changes",
        Order::Prepend,
        move |args: FsIntentArgs, next| capture_after(write.clone(), args, next),
    );
    let edit = Arc::clone(&host);
    bus.on_waterfall::<FsEditIntent, _>(
        "workspace-changes",
        Order::Prepend,
        move |args: FsIntentArgs, next| capture_after(edit.clone(), args, next),
    );
    bus.on_waterfall::<FsDeleteIntent, _>(
        "workspace-changes",
        Order::Prepend,
        move |args: FsIntentArgs, next| capture_after(host.clone(), args, next),
    );
}

fn capture_after(
    host: Arc<WorkspaceChangesHost>,
    args: FsIntentArgs,
    next: crate::core::events::Next<Option<String>>,
) -> crate::core::scope::BoxFut<Option<String>> {
    Box::pin(async move {
        let outcome = next().await;
        if outcome.is_none()
            && let Some(recorder) = host.service.recorder(&args.agent_id).await
        {
            recorder.capture(std::path::Path::new(&args.path)).await;
            recorder.settled().await;
        }
        outcome
    })
}

async fn handle_session_event(
    host: &WorkspaceChangesHost,
    session_id: &str,
    kind: &str,
    turn: Option<u64>,
) {
    match kind {
        "workspace-root/change" => {
            if let Some(live) = live_session(session_id)
                && let Some(cwd) = live.session.working_directory().or(live.cwd.clone())
            {
                note_live_cwd(session_id, cwd.clone());
                if let Some(recorder) = host.service.recorder(session_id).await {
                    recorder.move_to(cwd).await;
                }
            }
        }
        _ => {
            let _ = turn;
        }
    }
}

async fn handle_stopping(host: &WorkspaceChangesHost, session_id: &str, turn: u64) {
    if let Some(recorder) = host.service.recorder(session_id).await {
        recorder.stopping(turn).await;
    }
}
