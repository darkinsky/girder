//! Model-facing session discovery tools.

use std::sync::Arc;

use serde_json::json;

use crate::api::remote::SessionCatalog;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolRunContext, ToolResult};
use crate::core::runtime::AgentRuntime;
use crate::session::Session;

/// Registers `list_session` against the same catalog used by Remote session methods.
pub fn register_list_session_tool(
    tools: &ToolRegistry,
    catalog: Arc<dyn SessionCatalog>,
) {
    let execute: ToolBody = Arc::new(move |_args: serde_json::Value, _ctx: ToolRunContext| {
        let catalog = Arc::clone(&catalog);
        Box::pin(async move {
            let sessions = catalog
                .list()
                .await
                .into_iter()
                .map(|session| {
                    json!({
                        "id": session.id,
                        "updatedAt": session.updated_at,
                        "blank": session.blank,
                        "integrity": session.integrity.describe(),
                    })
                })
                .collect::<Vec<_>>();
            Ok(ToolResult::json(json!({ "sessions": sessions })))
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_session",
            "List sessions visible to this agent.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
            execute,
        )
        .concurrency_safe(),
    );
}

/// Registers `session_send_message` for sessions known to a live runtime.
///
/// Idle sessions are started through `session_factory`; busy sessions use the runtime inbox so
/// delivery remains ordered with the turn already in flight.
pub fn register_session_send_message_tool(
    tools: &ToolRegistry,
    runtime: Arc<AgentRuntime>,
    session_factory: Arc<dyn Fn(&str) -> Option<Arc<dyn Session>> + Send + Sync>,
) {
    let execute: ToolBody = Arc::new(move |args: serde_json::Value, _ctx: ToolRunContext| {
        let runtime = Arc::clone(&runtime);
        let session_factory = Arc::clone(&session_factory);
        Box::pin(async move {
            let Some(session_id) = args
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                return Ok(ToolResult::error("sessionId is required"));
            };
            let Some(text) = args
                .get("text")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
            else {
                return Ok(ToolResult::error("text is required"));
            };
            let steer = args
                .get("steer")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            if let Some(turn) = runtime.enqueue(session_id, text, steer) {
                return Ok(ToolResult::json(json!({
                    "sessionId": session_id,
                    "queued": true,
                    "turn": turn,
                    "steer": steer,
                })));
            }
            let Some(session) = session_factory(session_id) else {
                return Ok(ToolResult::error(format!(
                    "session `{session_id}` was not found"
                )));
            };
            match AgentRuntime::prompt(
                &runtime,
                session_id,
                text,
                session,
            )
            .await
            {
                Ok(turn) => Ok(ToolResult::json(json!({
                    "sessionId": session_id,
                    "queued": false,
                    "turn": turn,
                }))),
                Err(error) => Ok(ToolResult::error(error.to_string())),
            }
        })
    });

    tools.register(ToolDefinition::new(
        "session_send_message",
        "Send a message to another session, queueing it behind an active turn when necessary.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["sessionId", "text"],
            "properties": {
                "sessionId": { "type": "string" },
                "text": { "type": "string" },
                "steer": { "type": "boolean", "default": false }
            }
        }),
        execute,
    ));
}
