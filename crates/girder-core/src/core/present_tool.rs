//! The `present` tool: announcing deliverable files a person should open.
//!
//! Aligned with upstream `deepseek-harness/packages/deliverables/tool-present`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::deliverables::deliverable::{
    Deliverable, Kind as DeliverableKind, Set as DeliverableSet,
};
use crate::deliverables::files::{SessionFileError, resolve_session_regular_file};
use crate::deliverables::present::{self, PresentedFile};

/// Default per-call delivery limit. Upstream `maxFiles` default.
pub const DEFAULT_MAX_FILES: usize = 8;

const DESCRIPTION: &str = "Declare existing files as final deliverables for the user. \
Hosts may show presented files only after your turn ends, so call it once the files are final. \
If the user needs to review files earlier, such as before a tool call that waits for their answer, link them in your message instead. \
Use it when the user needs a separate file, especially Office documents, spreadsheets, and slide decks; \
prefer your final response when that suffices. The user opens the current files; their contents are not copied.";

/// Builds the `present` tool with the default `maxFiles` of 8.
#[must_use]
pub fn present_tool(
    workspace: PathBuf,
    set: Arc<std::sync::Mutex<DeliverableSet>>,
) -> ToolDefinition {
    present_tool_with_max_files(workspace, set, DEFAULT_MAX_FILES)
}

/// Builds the `present` tool.
///
/// # Panics
///
/// Panics when `max_files` is 0. Upstream refuses plugin load for a non-positive integer.
#[must_use]
pub fn present_tool_with_max_files(
    workspace: PathBuf,
    set: Arc<std::sync::Mutex<DeliverableSet>>,
    max_files: usize,
) -> ToolDefinition {
    assert!(
        max_files >= 1,
        "present requires a positive integer maxFiles"
    );
    ToolDefinition::new(
        "present",
        DESCRIPTION,
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "files": {
                    "type": "array",
                    "description": "Usually the 1-2 most important deliverables; at most 4 per call.",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Path of an existing regular file. Relative paths use the Session working directory."
                            },
                            "description": {
                                "type": "string",
                                "description": "Brief description for the user."
                            }
                        },
                        "required": ["path"]
                    }
                }
            },
            "required": ["files"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = workspace.clone();
            let set = Arc::clone(&set);
            Box::pin(async move { present(&args, &workspace, &set, max_files, &ctx).await })
        }),
    )
    .with_output_schema(json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "turn": { "type": "integer" },
            "files": {
                "type": "array",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "path": { "type": "string" },
                        "description": { "type": "string" }
                    },
                    "required": ["path"]
                }
            }
        },
        "required": ["turn", "files"]
    }))
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

async fn present(
    args: &Value,
    workspace: &Path,
    set: &Arc<std::sync::Mutex<DeliverableSet>>,
    max_files: usize,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    if ctx.cancel.is_cancelled() {
        return Err(crate::core::tools::ToolError::Cancelled {
            tool: "present".to_owned(),
        });
    }
    let Some(session) = ctx.session.clone() else {
        return Ok(coded_error(
            "ToolContextUnavailableError",
            "TOOL_CONTEXT_UNAVAILABLE",
            "present requires an agent Session",
        ));
    };
    let events = session.replay().await.unwrap_or_default();
    let Some(turn) = present::open_turn(&events) else {
        return Ok(coded_error(
            "ToolContextUnavailableError",
            "TOOL_CONTEXT_UNAVAILABLE",
            "present requires an open turn",
        ));
    };
    let Some(files) = args.get("files").and_then(Value::as_array) else {
        return Ok(coded_error(
            "ToolArgsError",
            "INVALID_ARGS",
            &format!("present accepts 1 to {max_files} files"),
        ));
    };
    if files.is_empty() || files.len() > max_files {
        return Ok(coded_error(
            "ToolArgsError",
            "INVALID_ARGS",
            &format!("present accepts 1 to {max_files} files"),
        ));
    }

    let cwd = ctx
        .cwd
        .clone()
        .or_else(|| session.working_directory().map(PathBuf::from))
        .or_else(|| {
            crate::deliverables::live_session(ctx.execution.agent_id.as_str())
                .and_then(|live| live.cwd.map(PathBuf::from))
        })
        .or_else(|| ctx.workspace.clone())
        .unwrap_or_else(|| workspace.to_path_buf());
    if cwd.as_os_str().is_empty() {
        return Ok(coded_error(
            "ToolContextUnavailableError",
            "TOOL_CONTEXT_UNAVAILABLE",
            "present requires a workspace",
        ));
    }

    let mut declared = Vec::with_capacity(files.len());
    let mut announced = Vec::with_capacity(files.len());
    for item in files {
        if ctx.cancel.is_cancelled() {
            return Err(crate::core::tools::ToolError::Cancelled {
                tool: "present".to_owned(),
            });
        }
        let Some(raw_path) = item.get("path").and_then(Value::as_str) else {
            return Ok(coded_error(
                "ToolArgsError",
                "INVALID_ARGS",
                "present requires a non-empty file path",
            ));
        };
        if raw_path.trim().is_empty() {
            return Ok(coded_error(
                "ToolArgsError",
                "INVALID_ARGS",
                "present requires a non-empty file path",
            ));
        }
        let real = match resolve_session_regular_file(Some(&cwd), raw_path).await {
            Ok(path) => path,
            Err(SessionFileError::NotRegular) => {
                return Ok(coded_error(
                    "FsError",
                    "FS_NOT_REGULAR_FILE",
                    &format!("Cannot present {raw_path}: not a regular file"),
                ));
            }
            Err(SessionFileError::NotFound | SessionFileError::Unmapped) => {
                return Ok(coded_error(
                    "FsError",
                    "FS_NOT_FOUND",
                    &format!(
                        "Cannot present {raw_path}: file not found. Check the path, create the file if needed, and retry."
                    ),
                ));
            }
        };
        let bytes = tokio::fs::metadata(&real)
            .await
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let description = match item.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Ok(coded_error(
                    "ToolArgsError",
                    "INVALID_ARGS",
                    "present description must be a string",
                ));
            }
        };
        declared.push(PresentedFile {
            path: real.to_string_lossy().into_owned(),
            description: description.clone(),
        });
        announced.push((real, description, bytes));
    }

    if ctx.cancel.is_cancelled() {
        return Err(crate::core::tools::ToolError::Cancelled {
            tool: "present".to_owned(),
        });
    }

    isolate_session_set(set, ctx.execution.agent_id.as_str(), &announced);

    let mut lines = Vec::with_capacity(declared.len());
    let mut out_files = Vec::with_capacity(declared.len());
    for file in &declared {
        lines.push(format!("Presented {}", file.path));
        let mut entry = json!({ "path": file.path });
        if let Some(desc) = &file.description {
            entry["description"] = json!(desc);
        }
        out_files.push(entry);
    }
    present::remember(
        ctx.execution.agent_id.as_str(),
        session,
        turn,
        ctx.execution.call_id.as_str(),
        declared,
    );
    Ok(ToolResult::with_value(
        lines.join("\n"),
        json!({ "turn": turn, "files": out_files }),
    ))
}

fn isolate_session_set(
    set: &Arc<std::sync::Mutex<DeliverableSet>>,
    session_id: &str,
    announced: &[(PathBuf, Option<String>, u64)],
) {
    let sets = SESSION_SETS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    let mut guard = sets
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session_set = guard
        .entry(session_id.to_owned())
        .or_insert_with(DeliverableSet::new);
    for (path, description, bytes) in announced {
        let kind = DeliverableKind::from_path(path);
        let title = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("file");
        if let Some(mut deliverable) = Deliverable::new(path, title, kind) {
            if let Some(desc) = description {
                deliverable = deliverable.described(desc);
            }
            deliverable = deliverable.with_size(*bytes);
            session_set.add(deliverable);
        }
    }
    if let Ok(mut shared) = set.lock() {
        *shared = session_set.clone();
    }
}

static SESSION_SETS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<String, DeliverableSet>>,
> = std::sync::OnceLock::new();

/// The deliverables one Session announced.
#[must_use]
pub fn session_deliverables(session_id: &str) -> DeliverableSet {
    SESSION_SETS
        .get()
        .and_then(|sets| {
            sets.lock()
                .ok()
                .and_then(|guard| guard.get(session_id).cloned())
        })
        .unwrap_or_default()
}

fn coded_error(name: &str, code: &str, message: &str) -> ToolResult {
    ToolResult::error_coded(name, code, message)
}
