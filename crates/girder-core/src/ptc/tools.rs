//! PTC model tools that execute through the normal shell policy.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolRunContext, ToolResult};
use crate::shell::exec::{ExecOptions, PathPolicy, run_bash};

/// Registers the Node-backed `run_code` tool.
///
/// The JavaScript program is passed to the already policy-aware shell executor. This keeps
/// cancellation, timeout, environment filtering, and the selected confinement runner in one path;
/// a missing Node runtime is reported as a capability error rather than silently falling back to
/// an unconfined interpreter.
pub fn register_run_code_tool(tools: &ToolRegistry) {
    let execute: ToolBody = Arc::new(move |args: serde_json::Value, ctx: ToolRunContext| {
        Box::pin(async move {
            let language = args
                .get("language")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("javascript");
            if !matches!(language, "javascript" | "js" | "node") {
                return Ok(ToolResult::error(
                    "run_code currently supports JavaScript through Node.js only",
                ));
            }
            let Some(code) = args
                .get("code")
                .and_then(serde_json::Value::as_str)
                .filter(|code| !code.trim().is_empty())
            else {
                return Ok(ToolResult::error("code is required"));
            };
            if code.len() > 256 * 1024 {
                return Ok(ToolResult::error("code exceeds the 256 KiB limit"));
            }
            let workspace = ctx
                .workspace
                .clone()
                .or_else(|| ctx.cwd.clone())
                .or_else(|| std::env::current_dir().ok());
            let Some(workspace) = workspace else {
                return Ok(ToolResult::error("run_code requires a workspace"));
            };
            let mode = ctx
                .session_sandbox
                .unwrap_or(crate::shell::SandboxMode::WorkspaceWrite);
            let timeout = args
                .get("timeoutMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(120_000)
                .clamp(100, 120_000);
            let command = format!("node -e {}", shell_quote(code));
            let mut options = ExecOptions::default().with_baseline_environment();
            options.cwd = ctx.cwd.clone().or_else(|| Some(workspace.clone()));
            options.workspace = Some(workspace.clone());
            options.timeout = Duration::from_millis(timeout);
            options.policy = Some(PathPolicy::new(&workspace).confined(mode));
            options.confine = Some(mode);
            match run_bash(&command, &options, &ctx.cancel).await {
                Ok(output) => Ok(ToolResult::json(json!({
                    "language": "javascript",
                    "exitCode": output.code,
                    "stdout": output.stdout,
                    "stderr": output.stderr,
                    "ok": output.success(),
                }))),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });

    tools.register(ToolDefinition::new(
        "run_code",
        "Run JavaScript in the policy-aware Node.js worker.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["code"],
            "properties": {
                "code": { "type": "string" },
                "language": { "type": "string", "enum": ["javascript", "js", "node"] },
                "timeoutMs": { "type": "integer", "minimum": 100, "maximum": 120000 }
            }
        }),
        execute,
    ));
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
