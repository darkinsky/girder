//! Model discovery for the in-process subagent provider (`list_subagent_models`).
//!
//! Aligned with upstream `deepseek-harness/packages/subagent/tool-subagent`:
//! supports three-level progressive discovery (`{}` -> providers, `{ provider }` -> models,
//! `{ provider, model }` -> model capabilities).

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};
use crate::llm::providers::{Modality, RouteRegistry};

/// Registers `list_subagent_models` against `routes`.
pub fn register_list_subagent_models_tool(tools: &ToolRegistry, routes: Arc<RouteRegistry>) {
    let execute: ToolBody = Arc::new(move |args: Value, _context: ToolRunContext| {
        let routes = Arc::clone(&routes);
        Box::pin(async move {
            let provider_filter = args
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let model_filter = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());

            if model_filter.is_some() && provider_filter.is_none() {
                return Ok(ToolResult::error(
                    "`provider` is required when `model` is specified",
                ));
            }

            let catalogue = routes.catalogue();

            match (provider_filter, model_filter) {
                (None, None) => {
                    let providers: BTreeSet<String> =
                        catalogue.iter().map(|(p, _)| p.clone()).collect();
                    let list: Vec<String> = providers.into_iter().collect();
                    let text = if list.is_empty() {
                        "(no subagent providers configured)".to_owned()
                    } else {
                        let mut out = String::from("Available providers:\n");
                        for p in &list {
                            let count = catalogue.iter().filter(|(cp, _)| cp == p).count();
                            let _ = writeln!(out, "- {p} ({count} model(s))");
                        }
                        out.trim_end().to_owned()
                    };
                    Ok(ToolResult::with_value(text, json!({ "providers": list })))
                }
                (Some(provider), None) => {
                    let matching: Vec<_> = catalogue
                        .into_iter()
                        .filter(|(p, _)| p == provider)
                        .collect();
                    if matching.is_empty() {
                        return Ok(ToolResult::error(format!(
                            "unknown provider `{provider}`"
                        )));
                    }
                    let mut text = format!("Models for `{provider}`:\n");
                    let mut models_json = Vec::with_capacity(matching.len());
                    for (_, model) in &matching {
                        let ctx_win = model
                            .context_window
                            .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                        let max_tok = model
                            .max_tokens
                            .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                        let _ = writeln!(
                            text,
                            "- {} ({}, context {}, max tokens {})",
                            model.id, model.display_name, ctx_win, max_tok
                        );
                        models_json.push(json!({
                            "provider": provider,
                            "model": model.id,
                            "displayName": model.display_name,
                            "contextWindow": model.context_window,
                            "maxTokens": model.max_tokens,
                        }));
                    }
                    Ok(ToolResult::with_value(
                        text.trim_end().to_owned(),
                        json!({ "provider": provider, "models": models_json }),
                    ))
                }
                (Some(provider), Some(model_id)) => {
                    let Some((_, model)) = catalogue
                        .into_iter()
                        .find(|(p, m)| p == provider && m.id == model_id)
                    else {
                        return Ok(ToolResult::error(format!(
                            "model `{model_id}` was not found under provider `{provider}`"
                        )));
                    };
                    let modalities: Vec<&str> =
                        model.input_modalities.iter().map(modality_name).collect();
                    let detail = json!({
                        "provider": provider,
                        "model": model.id,
                        "displayName": model.display_name,
                        "contextWindow": model.context_window,
                        "maxTokens": model.max_tokens,
                        "inputModalities": modalities,
                        "supportsTools": model.supports_tools,
                        "supportsReasoning": model.supports_reasoning,
                        "reasoningEfforts": model.reasoning_efforts,
                        "defaultReasoningEffort": model.default_reasoning_effort,
                    });
                    let ctx_win = model
                        .context_window
                        .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                    let max_tok = model
                        .max_tokens
                        .map_or_else(|| "unknown".to_owned(), |v| v.to_string());
                    let text = format!(
                        "{provider}/{} ({})\ncontextWindow: {ctx_win}\nmaxTokens: {max_tok}\ninputModalities: {}\nsupportsTools: {}\nsupportsReasoning: {}",
                        model.id,
                        model.display_name,
                        modalities.join(", "),
                        model.supports_tools,
                        model.supports_reasoning,
                    );
                    Ok(ToolResult::with_value(text, detail))
                }
                (None, Some(_)) => unreachable!(),
            }
        })
    });

    tools.register(
        ToolDefinition::new(
            "list_subagent_models",
            "Discover provider/model routes available for subagent delegation. Call with {} to list \
             providers, { provider } to list models for a provider, or { provider, model } to inspect capabilities.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "provider": {
                        "type": "string",
                        "description": "Provider name to list models for."
                    },
                    "model": {
                        "type": "string",
                        "description": "Model id to inspect (requires `provider`)."
                    }
                }
            }),
            execute,
        )
        .concurrency_safe()
        .with_call_kind(crate::core::presentation::CallKind::Read),
    );
}

fn modality_name(modality: &Modality) -> &'static str {
    match modality {
        Modality::Text => "text",
        Modality::Image => "image",
    }
}
