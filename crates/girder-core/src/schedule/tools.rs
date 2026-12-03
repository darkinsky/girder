//! Model-facing schedule tools over the same store used by the `schedule.*` RPC methods.
//!
//! The upstream tool package and the RPC package share one Host Schedule service. Girder does
//! the same with a small adapter: validation and output shaping remain in `schedule::rpc`, so a
//! model call and a client call cannot drift into two schedule implementations.

use std::sync::Arc;

use serde_json::json;

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};
use crate::schedule::rpc::{ScheduleStore, tool_create, tool_edit, tool_list, tool_view};

/// Registers the four schedule tools against `store`.
pub fn register_schedule_tools(tools: &ToolRegistry, store: Arc<dyn ScheduleStore>) {
    tools.register(schedule_tool(
        "schedule_create",
        "Create a scheduled task. `target` is `this_session` for an existing session, `new_once` to create one session on the first firing, or `new` to create a session on every firing. A task with no destination is stored and not armed.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["title", "prompt"],
            "properties": {
                "title": {"type": "string", "description": "Task name, at most 120 characters."},
                "prompt": {"type": "string", "description": "Instruction to deliver when the task fires."},
                "session": {"type": "string", "description": "Existing session id. Required when target is this_session."},
                "target": {"type": "string", "enum": ["this_session", "new_once", "new"], "description": "Where each firing is delivered."},
                "timing": {
                    "type": "object",
                    "description": "Timing object: {kind: \"after\", after_seconds}, {kind: \"every\", every_seconds}, or {kind: \"cron\", cron: {expression, time_zone}}."
                },
                "cron": {"type": "string", "description": "Five-field cron expression shorthand."},
                "time_zone": {"type": "string", "description": "UTC or a fixed offset for cron shorthand."}
            }
        }),
        Arc::clone(&store),
        tool_create,
        false,
    ));
    tools.register(schedule_tool(
        "schedule_list",
        "List scheduled tasks stored by this deployment.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "active": {"type": "boolean", "description": "True for active tasks, false for paused tasks; omit for all."},
                "limit": {"type": "integer", "description": "Page size from 1 to 100."},
                "offset": {"type": "integer", "description": "Number of tasks to skip."}
            }
        }),
        Arc::clone(&store),
        tool_list,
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
                "id": {"type": "string", "description": "Task id."}
            }
        }),
        Arc::clone(&store),
        tool_view,
        true,
    ));
    tools.register(schedule_tool(
        "schedule_edit",
        "Update or delete one scheduled task by id. Only title and active state can be edited by this build.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "action"],
            "properties": {
                "id": {"type": "string", "description": "Task id."},
                "action": {"type": "string", "enum": ["update", "delete"]},
                "patch": {
                    "type": "object",
                    "description": "For update, at least one of title or active."
                },
                "expectedUpdatedAt": {"type": "string", "description": "Unsupported by this in-memory schedule model."}
            }
        }),
        store,
        tool_edit,
        false,
    ));
}

type Handler = fn(
    &serde_json::Value,
    &Arc<dyn ScheduleStore>,
) -> Result<serde_json::Value, crate::api::remote::RemoteError>;

fn schedule_tool(
    name: &'static str,
    description: &'static str,
    parameters: serde_json::Value,
    store: Arc<dyn ScheduleStore>,
    handler: Handler,
    concurrency_safe: bool,
) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args, _context| {
        let store = Arc::clone(&store);
        Box::pin(async move {
            match handler(&args, &store) {
                Ok(value) => Ok(ToolResult::json(value)),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });
    let tool = ToolDefinition::new(name, description, parameters, execute);
    if concurrency_safe {
        tool.concurrency_safe()
    } else {
        tool
    }
}
