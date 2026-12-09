//! Girder-invented model tools kept behind the `extras` Cargo feature.
//!
//! The stable default tool table matches the DeepSeek Harness stable zone. The seven historical
//! custom names (`ask_user`, `instructions`, `job_start`, `move_path`, `copy_path`, `delete_path`,
//! `make_dir`) are not registered unless this crate is built with `--features extras`. Enable that
//! feature only when a deployment explicitly wants those extras back.

use crate::core::tools::ToolRegistry;

/// Names of the girder-invented tools gated by `extras`.
pub const EXTRA_TOOL_NAMES: &[&str] = &[
    "ask_user",
    "instructions",
    "job_start",
    "move_path",
    "copy_path",
    "delete_path",
    "make_dir",
];

/// Registers girder-invented extras when the `extras` feature is enabled.
///
/// The default build is a no-op so the stable tool table stays free of these names.
#[cfg(feature = "extras")]
pub fn register_extra_tools(tools: &ToolRegistry) {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use crate::core::tools::{ToolDefinition, ToolResult};

    for name in EXTRA_TOOL_NAMES {
        let tool_name = (*name).to_owned();
        tools.register(
            ToolDefinition::new(
                tool_name.clone(),
                format!(
                    "Girder extras tool `{tool_name}` (enabled via `--features extras`). \
                     Prefer upstream-stable tools when available."
                ),
                json!({
                    "type": "object",
                    "additionalProperties": true,
                    "properties": {}
                }),
                Arc::new(move |_args: Value, _ctx| {
                    let tool_name = tool_name.clone();
                    Box::pin(async move {
                        Ok(ToolResult::error(format!(
                            "code=extras_stub; `{tool_name}` is registered only as an extras placeholder"
                        )))
                    })
                }),
            )
            .with_call_kind(crate::core::presentation::CallKind::Other),
        );
    }
}

/// No-op when `extras` is off.
#[cfg(not(feature = "extras"))]
pub fn register_extra_tools(_tools: &ToolRegistry) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::ToolRegistry;

    #[test]
    fn default_build_does_not_register_extra_names() {
        let tools = ToolRegistry::new();
        register_extra_tools(&tools);
        #[cfg(not(feature = "extras"))]
        {
            for name in EXTRA_TOOL_NAMES {
                assert!(
                    tools.get(name).is_none(),
                    "{name} must stay off the default tool table"
                );
            }
        }
        #[cfg(feature = "extras")]
        {
            for name in EXTRA_TOOL_NAMES {
                assert!(
                    tools.get(name).is_some(),
                    "{name} must register under extras"
                );
            }
        }
    }
}
