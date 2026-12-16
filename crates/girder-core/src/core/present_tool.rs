//! The `present` tool: announcing deliverable files a person should open.
//!
//! Aligned with upstream `deepseek-harness/packages/deliverables/tool-deliverables`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::deliverables::deliverable::{
    Deliverable, Kind as DeliverableKind, Set as DeliverableSet,
};

const MAX_FILES_PER_CALL: usize = 8;

/// Builds the `present` tool.
#[must_use]
pub fn present_tool(
    workspace: PathBuf,
    set: Arc<std::sync::Mutex<DeliverableSet>>,
) -> ToolDefinition {
    let turns = Arc::new(AtomicU64::new(0));
    ToolDefinition::new(
        "present",
        "Announces one or more deliverable files that the user should open or inspect.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "files": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_FILES_PER_CALL,
                    "description": "Files to present to the user (1 to 8 files).",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Path to an existing file to present."
                            },
                            "description": {
                                "type": "string",
                                "description": "Optional one-line summary of the file."
                            }
                        },
                        "required": ["path"]
                    }
                }
            },
            "required": ["files"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = ctx.path_base(ctx.workspace_root(&workspace)).to_path_buf();
            let set = Arc::clone(&set);
            let turns = Arc::clone(&turns);
            Box::pin(async move { Ok(present(&args, &workspace, &set, &turns)) })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

fn present(
    args: &Value,
    workspace: &Path,
    set: &Arc<std::sync::Mutex<DeliverableSet>>,
    turns: &AtomicU64,
) -> ToolResult {
    let Some(files) = args.get("files").and_then(Value::as_array) else {
        return ToolResult::error("`files` must be an array of 1 to 8 file entries");
    };
    if files.is_empty() || files.len() > MAX_FILES_PER_CALL {
        return ToolResult::error(format!(
            "`files` must contain between 1 and {MAX_FILES_PER_CALL} entries, got {}",
            files.len()
        ));
    }

    let mut validated: Vec<(PathBuf, String, Option<String>, u64)> =
        Vec::with_capacity(files.len());
    for (index, item) in files.iter().enumerate() {
        let Some(raw_path) = item.get("path").and_then(Value::as_str) else {
            return ToolResult::error(format!("files[{index}].path is required"));
        };
        if raw_path.trim().is_empty() {
            return ToolResult::error(format!("files[{index}].path must not be blank"));
        }
        let resolved = crate::workspace::path::resolve(Some(workspace), raw_path);
        let bytes = match std::fs::metadata(&resolved) {
            Ok(metadata) if metadata.is_file() => metadata.len(),
            _ => {
                return ToolResult::error(format!(
                    "`{raw_path}` does not exist; write it before presenting it"
                ));
            }
        };
        let description = match item.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }
            Some(_) => {
                return ToolResult::error(format!("files[{index}].description must be a string"));
            }
        };
        let shown = crate::workspace::path::display(Some(workspace), &resolved);
        validated.push((resolved, shown, description, bytes));
    }

    let Ok(mut set) = set.lock() else {
        return ToolResult::error("the deliverable set is unavailable");
    };

    let turn = turns.fetch_add(1, Ordering::SeqCst) + 1;
    let mut lines = Vec::with_capacity(validated.len());
    let mut out_files = Vec::with_capacity(validated.len());

    for (resolved, shown, description, bytes) in validated {
        let kind = DeliverableKind::from_path(&resolved);
        let title = resolved
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(shown.as_str());
        if let Some(mut deliverable) = Deliverable::new(&resolved, title, kind) {
            if let Some(desc) = &description {
                deliverable = deliverable.described(desc);
            }
            deliverable = deliverable.with_size(bytes);
            set.add(deliverable);
        }
        lines.push(format!("Presented {shown}"));
        let mut entry = json!({ "path": shown });
        if let Some(desc) = description {
            entry["description"] = json!(desc);
        }
        out_files.push(entry);
    }

    let value = json!({
        "turn": turn,
        "files": out_files,
    });
    ToolResult::with_value(lines.join("\n"), value)
}
