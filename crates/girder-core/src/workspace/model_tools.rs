//! Model-facing workspace discovery (`list_workspace`).
//!
//! Aligned with upstream `deepseek-harness/packages/workspace/tool-workspace`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::config::WorkspaceRegistry;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};

fn millis_to_iso8601(ms: u64) -> String {
    let secs = i64::try_from(ms / 1000).unwrap_or(0);
    let sub_ms = ms % 1000;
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

/// Registers `list_workspace` against the server's workspace registry.
pub fn register_list_workspace_tool(tools: &ToolRegistry, workspaces: Arc<WorkspaceRegistry>) {
    let execute: ToolBody = Arc::new(move |args: Value, _ctx: ToolRunContext| {
        let workspaces = Arc::clone(&workspaces);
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
            let now = crate::now_millis();
            let values = workspaces
                .list()
                .into_iter()
                .skip(offset)
                .take(limit)
                .map(|workspace| {
                    let view = workspace.view(now);
                    json!({
                        "workspace_id": view.workspace_id,
                        "title": view.title,
                        "path": view.path,
                        "created_at": millis_to_iso8601(view.created_at),
                        "updated_at": millis_to_iso8601(view.updated_at),
                    })
                })
                .collect::<Vec<_>>();
            let arr = Value::Array(values);
            Ok(ToolResult::with_value(arr.to_string(), arr))
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_workspace",
            "List registered workspaces.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "Page size from 1 to 100 (defaults to 20)."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "Number of workspaces to skip (defaults to 0)."
                    }
                }
            }),
            execute,
        )
        .concurrency_safe()
        .with_call_kind(crate::core::presentation::CallKind::Read),
    );
}
