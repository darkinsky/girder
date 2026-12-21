//! The model-facing `run_code` transport.
//!
//! Upstream `packages/core/tool-executor-ptc`. The reserved name is owned by the PTC executor, not
//! by the capability registry: native mode does not advertise it, and a nested program cannot call
//! it again.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::code_runtime::WorkerThreadCodeRuntime;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolRegistryView, ToolResult};

pub use crate::core::tools::RUN_CODE_NAME;
pub use crate::core::tools::RUN_CODE_NAME as PTC_RUN_CODE_NAME;

/// Program execution limits. Upstream `tool-executor-ptc` `Config`.
#[derive(Clone, Copy, Debug)]
pub struct PtcConfig {
    /// Nested tool-call attempts per minute of resolved runtime timeout, including failed calls.
    pub max_sub_calls_per_minute: u32,
    /// Maximum overlapping concurrency-safe program subcalls.
    pub max_parallel_sub_calls: u32,
}

impl Default for PtcConfig {
    fn default() -> Self {
        Self {
            max_sub_calls_per_minute: 1024,
            max_parallel_sub_calls: 10,
        }
    }
}

/// Fail-closed: PTC mode requires a TypeScript runtime.
///
/// # Errors
///
/// Returns a message when no runtime can be constructed or the language is not `typescript`.
pub fn require_typescript_runtime() -> Result<WorkerThreadCodeRuntime, String> {
    let runtime = WorkerThreadCodeRuntime::with_defaults();
    if runtime.language() != "typescript" {
        return Err(
            "PTC mode requires a TypeScript runtime (`language = \"typescript\"`)".to_owned(),
        );
    }
    Ok(runtime)
}

/// Builds the reserved `run_code` transport. Not a registered capability.
#[must_use]
pub fn create_run_code_tool(
    tools: &Arc<dyn ToolRegistryView>,
    config: PtcConfig,
) -> ToolDefinition {
    let registry = Arc::clone(tools);
    let execute: ToolBody = Arc::new(move |args: Value, ctx| {
        let registry = Arc::clone(&registry);
        Box::pin(async move {
            if require_typescript_runtime().is_err() {
                return Ok(ToolResult::error(
                    "PTC mode requires a TypeScript runtime — load a code runtime or select the native executor",
                ));
            }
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
            if (sandbox_permissions.is_some() || justification.is_some())
                && let Err(error) = crate::sandbox::policy::validate_escalation_args(
                    sandbox_permissions,
                    justification,
                )
            {
                return Ok(ToolResult::error(error.to_string()));
            }
            let timeout_secs = args
                .get("timeoutMs")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .map(|millis| ((millis.ceil() as u64).div_ceil(1000)).clamp(1, 120))
                .unwrap_or(60);
            match crate::ptc::worker::run(registry, &ctx, code, timeout_secs, config).await {
                Ok(value) => Ok(ToolResult::with_value(value.to_string(), value)),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });

    ToolDefinition::new(
        RUN_CODE_NAME,
        "Execute a TypeScript program against the available tools. Takes two required arguments: `code`, the body of an async TypeScript function, and `description`, a short summary of what the program does. Call tools as `await tools.name(args)` per the declarations in the system prompt. Show selected text and images with inspect(...values).",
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
                    "description": "The program: the body of an async TypeScript function."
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
    .with_call_kind(crate::core::presentation::CallKind::Execute)
}

/// Registers the reserved `run_code` transport on `tools`.
///
/// Native mode should not call this: the model then sees native schemas. PTC mode registers it so
/// the exclusive executor can describe it. Missing TypeScript runtime fails closed at execute.
pub fn register_run_code_tool(tools: &Arc<ToolRegistry>) {
    let view: Arc<dyn ToolRegistryView> = Arc::clone(tools) as Arc<dyn ToolRegistryView>;
    tools.register_run_code_transport(create_run_code_tool(&view, PtcConfig::default()));
}

/// Clears retained PTC environment for `agent_id`.
///
/// The worker-thread runtime does not retain state across runs, so reset is a no-op notice rather
/// than a process kill. Upstream `PtcExecutor.reset` refuses when the runtime does not retain
/// state; this Host reports that refusal so a caller cannot believe variables were cleared.
///
/// # Errors
///
/// Always returns the upstream "does not retain an environment" refusal for this backend.
pub fn reset_ptc_environment(_agent_id: &str) -> Result<(), String> {
    Err("The PTC runtime does not retain an environment".to_owned())
}
