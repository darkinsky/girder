//! Model-facing schedule tools (`schedule_create`, `schedule_list`, `schedule_view`,
//! `schedule_edit`) aligned with upstream `deepseek-harness/packages/schedule/tool-schedule`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};
use crate::schedule::rpc::{ScheduleStore, tool_create, tool_edit, tool_list, tool_view};

const PATCH_FIELDS: [&str; 5] = ["title", "prompt", "rrule", "target", "active"];

/// Registers the four schedule tools against `store`.
pub fn register_schedule_tools(tools: &ToolRegistry, store: Arc<dyn ScheduleStore>) {
    tools.register(schedule_tool(
        "schedule_create",
        "Create a scheduled task. At each occurrence of rrule, prompt is delivered to the target \
         session as a scheduled message from the user.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["title", "prompt", "rrule", "target"],
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Task name of at most 120 characters."
                },
                "prompt": {
                    "type": "string",
                    "description": "Instruction delivered at each occurrence."
                },
                "rrule": {
                    "type": "string",
                    "description": "RFC 5545 DTSTART line, newline, and RRULE line."
                },
                "target": {
                    "type": "string",
                    "enum": ["this_session", "new_once", "new"],
                    "description": "this_session, new_once, or new."
                }
            }
        }),
        Arc::clone(&store),
        handle_create,
        false,
    ));

    tools.register(schedule_tool(
        "schedule_list",
        "List scheduled tasks, including tasks created from other sessions. Active tasks come first, ordered by scheduledAt.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "active": {
                    "type": "boolean",
                    "description": "true for active tasks only; false for paused and ended tasks only; omitted for all tasks."
                },
                "limit": {
                    "type": "integer",
                    "description": "Page size from 1 to 500; defaults to 100."
                },
                "offset": {
                    "type": "integer",
                    "description": "Number of tasks to skip; defaults to 0."
                }
            }
        }),
        Arc::clone(&store),
        handle_list,
        true,
    ));

    tools.register(schedule_tool(
        "schedule_view",
        "View one scheduled task by id.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id"],
            "properties": {
                "id": { "type": "string", "description": "Task id." }
            }
        }),
        Arc::clone(&store),
        handle_view,
        true,
    ));

    tools.register(schedule_tool(
        "schedule_edit",
        "Update, pause, resume, or delete one scheduled task by id. Deleting does not retract queued messages.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "action"],
            "properties": {
                "id": { "type": "string", "description": "Task id." },
                "action": {
                    "type": "string",
                    "enum": ["update", "delete"],
                    "description": "update applies the provided fields, at least one; delete removes the task."
                },
                "title": { "type": "string", "description": "Updated task name of at most 120 characters." },
                "prompt": { "type": "string", "description": "New instruction delivered at each occurrence." },
                "rrule": { "type": "string", "description": "New recurrence in the schedule_create rrule format." },
                "target": {
                    "type": "string",
                    "enum": ["this_session", "new_once", "new"],
                    "description": "Replacement delivery target."
                },
                "active": { "type": "boolean", "description": "false pauses the task; true resumes." },
                "expectedUpdatedAt": {
                    "type": "string",
                    "description": "updatedAt from the latest result that returned this task."
                }
            }
        }),
        store,
        handle_edit,
        false,
    ));
}

fn rrule_to_timing(rrule: &str) -> Result<Value, String> {
    let lines: Vec<&str> = rrule
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 2 || !lines[0].starts_with("DTSTART") || !lines[1].starts_with("RRULE:") {
        return Err(
            "`rrule` must contain one DTSTART line, a newline, and one RRULE line".to_owned(),
        );
    }
    let rule_body = lines[1].trim_start_matches("RRULE:");
    let mut freq = "";
    let mut interval: u64 = 1;
    let mut count: Option<u64> = None;
    let mut byhour: Option<u64> = None;
    let mut byminute: Option<u64> = None;
    for part in rule_body.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            match k.trim() {
                "FREQ" => freq = v.trim(),
                "INTERVAL" => {
                    interval = v
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or_else(|| format!("invalid INTERVAL `{v}`"))?;
                }
                "COUNT" => {
                    let parsed = v
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|&n| (1..=1000).contains(&n))
                        .ok_or_else(|| format!("invalid COUNT `{v}`"))?;
                    count = Some(parsed);
                }
                "BYHOUR" => {
                    byhour = v.trim().parse::<u64>().ok().filter(|&n| n < 24);
                }
                "BYMINUTE" => {
                    byminute = v.trim().parse::<u64>().ok().filter(|&n| n < 60);
                }
                _ => {}
            }
        }
    }
    if freq == "SECONDLY" || freq.is_empty() {
        return Err("unsupported or missing FREQ in `rrule`".to_owned());
    }
    // Single-shot rule: FREQ=DAILY;COUNT=1 -> after 60s.
    if count == Some(1) {
        return Ok(json!({ "kind": "after", "after_seconds": 60 }));
    }
    match freq {
        "MINUTELY" => {
            Ok(json!({ "kind": "every", "every_seconds": interval.saturating_mul(60).max(60) }))
        }
        "HOURLY" => Ok(json!({ "kind": "every", "every_seconds": interval.saturating_mul(3600) })),
        "DAILY" => {
            if let (Some(h), Some(m)) = (byhour, byminute) {
                Ok(
                    json!({ "kind": "cron", "cron": { "expression": format!("{m} {h} * * *"), "time_zone": "UTC" } }),
                )
            } else {
                Ok(json!({ "kind": "every", "every_seconds": interval.saturating_mul(86_400) }))
            }
        }
        "WEEKLY" => {
            Ok(json!({ "kind": "every", "every_seconds": interval.saturating_mul(7 * 86_400) }))
        }
        "MONTHLY" | "YEARLY" => {
            let m = byminute.unwrap_or(0);
            let h = byhour.unwrap_or(9);
            Ok(
                json!({ "kind": "cron", "cron": { "expression": format!("{m} {h} 1 * *"), "time_zone": "UTC" } }),
            )
        }
        other => Err(format!("unsupported FREQ `{other}` in `rrule`")),
    }
}

fn handle_create(args: &Value, store: &Arc<dyn ScheduleStore>, session_id: &str) -> ToolResult {
    let Some(rrule) = args.get("rrule").and_then(Value::as_str) else {
        return ToolResult::json(json!({
            "code": "invalid_rule",
            "message": "`rrule` is required."
        }));
    };
    let timing = match rrule_to_timing(rrule) {
        Ok(t) => t,
        Err(message) => {
            return ToolResult::json(json!({
                "code": "invalid_rule",
                "message": message,
            }));
        }
    };
    let target = args
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("this_session");
    let mut rpc_args = json!({
        "title": args.get("title").cloned().unwrap_or(Value::Null),
        "prompt": args.get("prompt").cloned().unwrap_or(Value::Null),
        "target": target,
        "timing": timing,
    });
    if target == "this_session" {
        rpc_args["session"] = json!(session_id);
    }
    match tool_create(&rpc_args, store) {
        Ok(val) => ToolResult::with_value(val.to_string(), val),
        Err(error) => ToolResult::error(error.to_string()),
    }
}

fn handle_list(args: &Value, store: &Arc<dyn ScheduleStore>, _session_id: &str) -> ToolResult {
    if let Some(limit) = args.get("limit").and_then(Value::as_i64)
        && !(1..=500).contains(&limit)
    {
        return ToolResult::json(json!({
            "code": "invalid_rule",
            "message": "`limit` must be an integer between 1 and 500."
        }));
    }
    let mut forwarded = args.clone();
    if let Some(obj) = forwarded.as_object_mut() {
        if let Some(limit) = obj.get("limit").and_then(Value::as_u64) {
            // Clamp to RPC store bound if larger than 100 while preserving upstream schema 1..=500.
            obj.insert("limit".to_owned(), json!(limit.min(100)));
        }
    }
    match tool_list(&forwarded, store) {
        Ok(val) => ToolResult::with_value(val.to_string(), val),
        Err(error) => ToolResult::error(error.to_string()),
    }
}

fn handle_view(args: &Value, store: &Arc<dyn ScheduleStore>, _session_id: &str) -> ToolResult {
    match tool_view(args, store) {
        Ok(val) => ToolResult::with_value(val.to_string(), val),
        Err(crate::api::remote::RemoteError::Failed(msg)) if msg.contains("no schedule") => {
            let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
            let val = json!({ "id": id, "code": "schedule_not_found" });
            ToolResult::with_value(val.to_string(), val)
        }
        Err(error) => ToolResult::error(error.to_string()),
    }
}

fn handle_edit(args: &Value, store: &Arc<dyn ScheduleStore>, _session_id: &str) -> ToolResult {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if action == "delete" {
        if PATCH_FIELDS
            .iter()
            .any(|field| args.get(*field).is_some_and(|v| !v.is_null()))
        {
            let val = json!({
                "code": "invalid_selector",
                "message": "delete accepts only id, action, and expectedUpdatedAt."
            });
            return ToolResult::with_value(val.to_string(), val);
        }
        return match tool_edit(args, store) {
            Ok(val) => ToolResult::with_value(val.to_string(), val),
            Err(error) => ToolResult::error(error.to_string()),
        };
    }

    if action == "update" {
        let mut patch = serde_json::Map::new();
        for field in PATCH_FIELDS {
            if let Some(val) = args.get(field).filter(|v| !v.is_null()) {
                if field == "rrule" {
                    let Some(text) = val.as_str() else {
                        let out = json!({ "code": "invalid_rule", "message": "`rrule` must be a string." });
                        return ToolResult::with_value(out.to_string(), out);
                    };
                    if let Err(message) = rrule_to_timing(text) {
                        let out = json!({ "code": "invalid_rule", "message": message });
                        return ToolResult::with_value(out.to_string(), out);
                    }
                }
                patch.insert(field.to_owned(), val.clone());
            }
        }
        if patch.is_empty() {
            let val = json!({
                "code": "invalid_selector",
                "message": "update requires at least one of title, prompt, rrule, target, or active."
            });
            return ToolResult::with_value(val.to_string(), val);
        }
        let mut rpc_args = json!({
            "id": args.get("id").cloned().unwrap_or(Value::Null),
            "action": "update",
            "patch": Value::Object(patch),
        });
        if let Some(expected) = args.get("expectedUpdatedAt") {
            if let Some(text) = expected.as_str() {
                if let Ok(parsed) = text.trim().parse::<u64>() {
                    rpc_args["expectedUpdatedAt"] = json!(parsed);
                } else {
                    rpc_args["expectedUpdatedAt"] = json!(text);
                }
            } else {
                rpc_args["expectedUpdatedAt"] = expected.clone();
            }
        }
        return match tool_edit(&rpc_args, store) {
            Ok(val) => ToolResult::with_value(val.to_string(), val),
            Err(error) => ToolResult::error(error.to_string()),
        };
    }

    ToolResult::error(format!(
        "`action` must be `update` or `delete`, got `{action}`"
    ))
}

type Handler = fn(&Value, &Arc<dyn ScheduleStore>, &str) -> ToolResult;

fn schedule_tool(
    name: &'static str,
    description: &'static str,
    parameters: Value,
    store: Arc<dyn ScheduleStore>,
    handler: Handler,
    concurrency_safe: bool,
) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args, context| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            let session_id = context.execution.agent_id.as_str().to_owned();
            Ok(handler(&args, &store, &session_id))
        })
    });
    let tool = ToolDefinition::new(name, description, parameters, execute)
        .with_call_kind(crate::core::presentation::CallKind::Execute);
    if concurrency_safe {
        tool.concurrency_safe()
    } else {
        tool
    }
}
