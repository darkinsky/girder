//! Model-facing session discovery and messaging tools (`list_session`, `session_send_message`).
//!
//! Aligned with upstream `deepseek-harness/packages/session/tool-session`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::SessionCatalog;
use crate::core::runtime::AgentRuntime;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};
use crate::session::Session;

fn millis_to_iso8601(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or(0);
    let sub_ms = ms % 1000;
    // Civil date conversion (Howard Hinnant's algorithm) for UTC ISO 8601.
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}.{sub_ms:03}Z")
}

fn is_subagent_session_id(id: &str) -> bool {
    id.contains('/') || id.starts_with("sa-")
}

/// Registers `list_session` against the same catalog used by Remote session methods.
pub fn register_list_session_tool(tools: &ToolRegistry, catalog: Arc<dyn SessionCatalog>) {
    let execute: ToolBody = Arc::new(move |args: Value, _ctx: ToolRunContext| {
        let catalog = Arc::clone(&catalog);
        Box::pin(async move {
            let limit = match args.get("limit") {
                None | Some(Value::Null) => 20usize,
                Some(v) => {
                    let Some(n) = v.as_i64() else {
                        return Ok(ToolResult::error(
                            "`limit` must be an integer between 1 and 100",
                        ));
                    };
                    if !(1..=100).contains(&n) {
                        return Ok(ToolResult::error(
                            "`limit` must be an integer between 1 and 100",
                        ));
                    }
                    n as usize
                }
            };
            let offset = match args.get("offset") {
                None | Some(Value::Null) => 0usize,
                Some(v) => {
                    let Some(n) = v.as_i64() else {
                        return Ok(ToolResult::error("`offset` must be a non-negative integer"));
                    };
                    if n < 0 {
                        return Ok(ToolResult::error("`offset` must be a non-negative integer"));
                    }
                    n as usize
                }
            };
            let _workspace_id = args.get("workspace_id").and_then(Value::as_str);
            let _archived = args
                .get("archived")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let sessions = catalog
                .list()
                .await
                .into_iter()
                .filter(|session| !is_subagent_session_id(&session.id))
                .skip(offset)
                .take(limit)
                .map(|session| {
                    let updated = millis_to_iso8601(session.updated_at);
                    json!({
                        "session_id": session.id,
                        "title": Value::Null,
                        "created_at": updated,
                        "updated_at": updated,
                    })
                })
                .collect::<Vec<_>>();
            let arr = Value::Array(sessions);
            Ok(ToolResult::with_value(arr.to_string(), arr))
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_session",
            "List top-level sessions visible to this agent.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "workspace_id": {
                        "type": "string",
                        "description": "Optional workspace id filter."
                    },
                    "archived": {
                        "type": "boolean",
                        "description": "Whether to list archived sessions (defaults to false)."
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Page size from 1 to 100 (defaults to 20)."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Number of sessions to skip (defaults to 0)."
                    }
                }
            }),
            execute,
        )
        .concurrency_safe()
        .with_call_kind(crate::core::presentation::CallKind::Read),
    );
}

/// Registers `session_send_message` for sessions known to a live runtime.
pub fn register_session_send_message_tool(
    tools: &ToolRegistry,
    runtime: Arc<AgentRuntime>,
    session_factory: Arc<dyn Fn(&str) -> Option<Arc<dyn Session>> + Send + Sync>,
) {
    let execute: ToolBody = Arc::new(move |args: Value, ctx: ToolRunContext| {
        let runtime = Arc::clone(&runtime);
        let session_factory = Arc::clone(&session_factory);
        Box::pin(async move {
            let Some(session_id) = args
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return Ok(ToolResult::error("`session_id` is required"));
            };
            let Some(message) = args
                .get("message")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
            else {
                return Ok(ToolResult::error(
                    "`message` is required and must not be blank",
                ));
            };
            if session_id == ctx.execution.agent_id.as_str() {
                return Ok(ToolResult::error(
                    "cannot send a session message to the calling session itself",
                ));
            }
            if is_subagent_session_id(session_id) {
                return Ok(ToolResult::error(
                    "cannot target a subagent session with session_send_message",
                ));
            }
            let message_id = format!("msg-{}-{}", session_id, crate::now_millis());
            if runtime.enqueue(session_id, message, false).is_some() {
                let val = json!({ "message_id": message_id });
                return Ok(ToolResult::with_value(val.to_string(), val));
            }
            let Some(session) = session_factory(session_id) else {
                return Ok(ToolResult::error(format!(
                    "session `{session_id}` was not found"
                )));
            };
            match AgentRuntime::prompt(&runtime, session_id, message, session).await {
                Ok(_) => {
                    let val = json!({ "message_id": message_id });
                    Ok(ToolResult::with_value(val.to_string(), val))
                }
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });

    tools.register(ToolDefinition::new(
        "session_send_message",
        "Send a message to another top-level session, queueing it behind an active turn when necessary.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id", "message"],
            "properties": {
                "session_id": {
                    "type": "string",
                    "description": "Target top-level session id."
                },
                "message": {
                    "type": "string",
                    "description": "Non-empty message text to deliver."
                }
            }
        }),
        execute,
    )
    .with_call_kind(crate::core::presentation::CallKind::Other));
}
