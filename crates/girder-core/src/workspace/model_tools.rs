//! Model-facing workspace discovery.

use std::sync::Arc;

use serde_json::json;

use crate::api::config::WorkspaceRegistry;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolRunContext, ToolResult};

/// Registers `list_workspace` against the server's workspace registry.
pub fn register_list_workspace_tool(
    tools: &ToolRegistry,
    workspaces: Arc<WorkspaceRegistry>,
) {
    let execute: ToolBody = Arc::new(move |_args: serde_json::Value, _ctx: ToolRunContext| {
        let workspaces = Arc::clone(&workspaces);
        Box::pin(async move {
            let now = crate::now_millis();
            let values = workspaces
                .list()
                .into_iter()
                .map(|workspace| {
                    let view = workspace.view(now);
                    json!({
                        "workspaceId": view.workspace_id,
                        "path": view.path,
                        "title": view.title,
                        "sessionIds": view.session_ids,
                        "createdAt": view.created_at,
                        "updatedAt": view.updated_at,
                    })
                })
                .collect::<Vec<_>>();
            Ok(ToolResult::json(json!({ "workspaces": values })))
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_workspace",
            "List registered workspaces and the sessions assigned to each one.",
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
