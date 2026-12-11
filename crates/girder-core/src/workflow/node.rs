//! A workflow engine that runs the script in Node.js.
//!
//! The script is the workflow body. This engine does not invent agent results: if Node is absent,
//! or the selected sandbox cannot be enforced, the run fails with that reason.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::shell::exec::{ExecOptions, PathPolicy, run_program};
use crate::workflow::{Engine, Event, StartRequest};

/// Executes workflow scripts with `node -e` under the workspace sandbox.
#[derive(Clone, Debug)]
pub struct NodeScriptEngine {
    workspace: PathBuf,
}
impl NodeScriptEngine {
    /// Runs scripts inside `workspace`.
    #[must_use]
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
        }
    }
}
impl Engine for NodeScriptEngine {
    fn run(
        &self,
        request: StartRequest,
        report: Arc<dyn Fn(Event) + Send + Sync>,
        cancel: CancellationToken,
    ) -> BoxFut<Result<serde_json::Value, String>> {
        let workspace = self.workspace.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err("cancelled before the script started".to_owned());
            }
            report(Event::PhaseStarted {
                name: "script".to_owned(),
                at: crate::now_millis(),
            });
            let mut options = ExecOptions::default().with_baseline_environment();
            options.cwd = Some(workspace.clone());
            options.workspace = Some(workspace.clone());
            options.timeout = Duration::from_secs(30);
            options.policy = Some(
                PathPolicy::new(&workspace).confined(crate::shell::SandboxMode::WorkspaceWrite),
            );
            options.confine = Some(crate::shell::SandboxMode::WorkspaceWrite);
            let output = run_program(
                "node",
                &["-e".to_owned(), request.script.clone()],
                &options,
                &cancel,
            )
            .await
            .map_err(|error| error.to_string())?;
            if cancel.is_cancelled() {
                return Err("cancelled".to_owned());
            }
            report(Event::PhaseEnded {
                name: "script".to_owned(),
                at: crate::now_millis(),
            });
            if !output.success() {
                let reason = if output.stderr.trim().is_empty() {
                    format!("node exited with {:?}", output.code)
                } else {
                    output.stderr
                };
                return Err(reason);
            }
            Ok(json!({
                "stdout": output.stdout,
                "arguments": request.arguments,
            }))
        })
    }
}
