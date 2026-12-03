//! Model discovery for the in-process subagent provider.
//!
//! The upstream tool is deliberately a read-only view over the same route catalogue used to
//! authorize child selection. Keeping the catalogue as the input avoids advertising a provider
//! that the runtime cannot actually resolve.

use std::sync::Arc;

use serde_json::json;

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};
use crate::llm::providers::{Modality, RouteRegistry};

/// Registers the route discovery tool against `routes`.
pub fn register_list_subagent_models_tool(
    tools: &ToolRegistry,
    routes: Arc<RouteRegistry>,
) {
    let execute: ToolBody = Arc::new(move |_args: serde_json::Value, _context: ToolRunContext| {
        let routes = Arc::clone(&routes);
        Box::pin(async move {
            let models = routes
                .catalogue()
                .into_iter()
                .map(|(provider, model)| {
                    json!({
                        "provider": provider,
                        "model": model.id,
                        "displayName": model.display_name,
                        "contextWindow": model.context_window,
                        "maxTokens": model.max_tokens,
                        "inputModalities": model.input_modalities.iter().map(modality_name).collect::<Vec<_>>(),
                        "supportsTools": model.supports_tools,
                        "supportsReasoning": model.supports_reasoning,
                        "reasoningEfforts": model.reasoning_efforts,
                        "defaultReasoningEffort": model.default_reasoning_effort,
                    })
                })
                .collect::<Vec<_>>();
            Ok(ToolResult::json(json!({ "models": models })))
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_subagent_models",
            "List the provider/model routes available for subagent delegation. Use an exact provider and model from this list when selecting a child route.",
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

fn modality_name(modality: &Modality) -> &'static str {
    match modality {
        Modality::Text => "text",
        Modality::Image => "image",
    }
}
