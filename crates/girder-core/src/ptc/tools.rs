//! The model-facing `run_code` tool.
//!
//! The body asks the policy whether the program may run, then hands it to the Node worker. Nested
//! `tools.name(args)` calls come back through the same registry, under a fixed quota.

use std::sync::Arc;

use serde_json::json;

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};
use crate::ptc::policy::ExecRequest;

/// Registers the Node-backed `run_code` tool.
///
/// `tools` is shared with the worker so a program can call tools that are already registered. The
/// worker refuses to call `run_code` itself.
pub fn register_run_code_tool(tools: &Arc<ToolRegistry>) {
    let registry = Arc::clone(tools);
    let execute: ToolBody = Arc::new(move |args: serde_json::Value, ctx| {
        let registry = Arc::clone(&registry);
        Box::pin(async move {
            let language = args
                .get("language")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("javascript");
            let Some(code) = args.get("code").and_then(serde_json::Value::as_str) else {
                return Ok(ToolResult::error("code is required"));
            };
            if code.trim().is_empty() {
                return Ok(ToolResult::error("code is required"));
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
                .and_then(serde_json::Value::as_u64)
                .map(|millis| millis.div_ceil(1000).clamp(1, 120));
            let request = ExecRequest {
                code: code.to_owned(),
                language: language.to_owned(),
                memory_mb: None,
                timeout_secs,
            };
            match crate::ptc::worker::run(&registry, &ctx, &request).await {
                Ok(value) => Ok(ToolResult::json(value)),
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
            "required": ["code"],
            "properties": {
                "code": { "type": "string" },
                "language": { "type": "string", "enum": ["javascript", "js", "node"] },
                "timeoutMs": { "type": "integer", "minimum": 1000, "maximum": 120_000 }
            }
        }),
        execute,
    ));
}
