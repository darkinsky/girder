//! The model-facing `run_code` tool aligned with upstream `deepseek-harness/packages/ptc/tool-ptc`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};
use crate::ptc::policy::ExecRequest;

/// Registers the Node-backed `run_code` tool.
pub fn register_run_code_tool(tools: &Arc<ToolRegistry>) {
    let registry = Arc::clone(tools);
    let execute: ToolBody = Arc::new(move |args: Value, ctx| {
        let registry = Arc::clone(&registry);
        Box::pin(async move {
            let Some(description) = args
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Ok(ToolResult::error("`description` is required"));
            };
            let _ = description;
            let Some(code) = args.get("code").and_then(Value::as_str) else {
                return Ok(ToolResult::error("`code` is required"));
            };
            if code.trim().is_empty() {
                return Ok(ToolResult::error("`code` is required"));
            }
            let sandbox_permissions = args.get("sandbox_permissions").and_then(Value::as_str);
            let justification = args.get("justification").and_then(Value::as_str);
            if sandbox_permissions.is_some() || justification.is_some() {
                if let Err(error) = crate::sandbox::policy::validate_escalation_args(
                    sandbox_permissions,
                    justification,
                ) {
                    return Ok(ToolResult::error(error.to_string()));
                }
            }
            let workspace = ctx.workspace.clone().or_else(|| ctx.cwd.clone());
            if workspace
                .as_ref()
                .is_none_or(|path| path.as_os_str().is_empty())
            {
                return Ok(ToolResult::error("run_code requires a workspace"));
            }
            let timeout_secs = args
                .get("timeoutMs")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|millis| ((millis.ceil() as u64).div_ceil(1000)).clamp(1, 120));
            let request = ExecRequest {
                code: code.to_owned(),
                language: "javascript".to_owned(),
                memory_mb: None,
                timeout_secs,
            };
            match crate::ptc::worker::run(&registry, &ctx, &request).await {
                Ok(value) => Ok(ToolResult::with_value(value.to_string(), value)),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });

    tools.register(ToolDefinition::new(
        "run_code",
        "Run JavaScript in the sandboxed Node worker. `tools.name(args)` calls a registered tool.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["description", "code"],
            "properties": {
                "description": {
                    "type": "string",
                    "description": "Short human-readable summary of what this script does."
                },
                "code": {
                    "type": "string",
                    "description": "JavaScript code to execute."
                },
                "timeoutMs": {
                    "type": "number",
                    "description": "Execution timeout in milliseconds."
                },
                "sandbox_permissions": {
                    "type": "string",
                    "enum": ["workspace-write", "danger-full-access"],
                    "description": "Optional escalated sandbox mode."
                },
                "justification": {
                    "type": "string",
                    "description": "One-sentence reason required when requesting escalated sandbox_permissions."
                }
            }
        }),
        execute,
    )
    .with_call_kind(crate::core::presentation::CallKind::Execute));
}
