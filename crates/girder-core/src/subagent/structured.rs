//! Child-scoped `structured_output` tool and capture handle for subagents.
//!
//! Aligned with upstream `deepseek-harness/packages/subagent/subagent/src/structured.ts`.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::core::surface_tail::{assert_object_schema, validate_schema_value};
use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};

/// The model-facing tool name a structured child must call to finish.
pub const STRUCTURED_OUTPUT_TOOL: &str = "structured_output";

/// System prompt instruction registered alongside the `structured_output` tool.
pub const STRUCTURED_OUTPUT_INSTRUCTION: &str = "When you have your final answer, you MUST report it by calling the \
`structured_output` tool with arguments matching its parameter schema exactly. \
Do not finish with a plain text answer: only the tool call counts as your result.";

/// Live capture state for one structured subagent run.
#[derive(Clone, Debug, Default)]
pub struct StructuredAttachment {
    captured: Arc<Mutex<Option<Value>>>,
}

impl StructuredAttachment {
    /// Creates an empty capture handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the child can still accept another input message (false once recorded).
    #[must_use]
    pub fn accepts_input(&self) -> bool {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    }

    /// Returns the captured structured output once committed.
    #[must_use]
    pub fn captured(&self) -> Option<Value> {
        self.captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Guard message refusing later tool calls after structured output has been recorded.
    #[must_use]
    pub fn guard_message(&self, tool_name: &str) -> Option<String> {
        if self.accepts_input() {
            None
        } else {
            Some(format!(
                "structured output already recorded: the run is complete, so `{tool_name}` is not executed"
            ))
        }
    }

    fn record(&self, value: Value) -> bool {
        let mut slot = self
            .captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return false;
        }
        *slot = Some(value);
        true
    }
}

/// Builds the child-scoped `structured_output` tool enforcing `schema`.
///
/// # Errors
///
/// Returns an error if `schema` is not a valid object-rooted JSON schema.
pub fn structured_output_tool(
    schema: Value,
    attachment: StructuredAttachment,
) -> Result<ToolDefinition, String> {
    assert_object_schema(&schema).map_err(|error| error.to_string())?;
    let schema_for_validation = schema.clone();

    Ok(ToolDefinition::new(
        STRUCTURED_OUTPUT_TOOL,
        "Report your final structured result. Call this exactly once, when your answer is complete; \
         the arguments must match this tool's parameter schema exactly.",
        schema,
        Arc::new(move |args: Value, _ctx: ToolRunContext| {
            let schema = schema_for_validation.clone();
            let attachment = attachment.clone();
            Box::pin(async move {
                if !attachment.accepts_input() {
                    return Ok(ToolResult::error(
                        "structured output already recorded: the run is complete",
                    ));
                }
                let violations = validate_schema_value(&schema, &args);
                if !violations.is_empty() {
                    let details = violations
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Ok(ToolResult::error(format!(
                        "structured_output arguments did not match schema: {details}"
                    )));
                }
                if !attachment.record(args) {
                    return Ok(ToolResult::error(
                        "structured output already recorded: the run is complete",
                    ));
                }
                Ok(ToolResult::with_value(
                    "Structured output recorded.",
                    json!({ "recorded": true }),
                ))
            })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other))
}
