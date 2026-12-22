//! The `lsp` tool: semantic queries aligned with upstream `deepseek-harness/packages/lsp/tool-lsp`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::lsp::{Answer, Location, LspError, Operation, Position, Registry, Request};
use crate::workspace::path::{display, resolve};

/// Upstream `maxLocations = 100`.
pub const MAX_LOCATIONS: usize = 100;

/// Upstream `maxResultChars = 16000`.
pub const MAX_RESULT_CHARS: usize = 16_000;

/// Builds the `lsp` tool over a registry.
#[must_use]
pub fn lsp_tool(registry: Arc<Registry>) -> ToolDefinition {
    ToolDefinition::new(
        "lsp",
        "Asks a language server where a symbol is defined, referenced, implemented, or documented. \
         `line` and `character` are 1-based (character counts UTF-16 code units).",
        json!({
            "type": "object",
            "properties": {
                "operation": {
                    "type": "string",
                    "enum": ["goToDefinition", "findReferences", "goToImplementation", "hover"],
                    "description": "LSP operation to perform."
                },
                "file_path": {
                    "type": "string",
                    "description": "File to query; relative paths resolve against the workspace."
                },
                "line": {
                    "type": "number",
                    "description": "One-based line number."
                },
                "character": {
                    "type": "number",
                    "description": "One-based UTF-16 column offset within the line."
                }
            },
            "required": ["operation", "file_path", "line", "character"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let registry = Arc::clone(&registry);
            Box::pin(async move { Ok(run(&args, &ctx, &registry).await) })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

async fn run(args: &Value, ctx: &ToolRunContext, registry: &Registry) -> ToolResult {
    let op_name = args
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let Some(operation) = operation_from_name(op_name) else {
        return ToolResult::error(format!(
            "`operation` is `{op_name}`, expected one of `goToDefinition`, `findReferences`, `goToImplementation`, `hover`"
        ));
    };

    let Some(raw_path) = args
        .get("file_path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty())
    else {
        return ToolResult::error("`file_path` is required");
    };

    let Some(line) = one_based(args, "line") else {
        return ToolResult::error("`line` is required and starts at 1");
    };
    let Some(character) = one_based(args, "character") else {
        return ToolResult::error("`character` is required and starts at 1");
    };

    let root = ctx
        .workspace
        .clone()
        .map(|path| crate::e2b::host::execution_cwd(&path));
    let base = ctx
        .cwd
        .as_deref()
        .map(|path| crate::e2b::host::execution_cwd(path))
        .or_else(|| root.clone());
    let path = resolve(base.as_deref(), raw_path);

    let text = if crate::e2b::host::e2b_active() {
        match crate::e2b::host::sandbox_read_to_string(&path.to_string_lossy()).await {
            Ok(text) => text,
            Err(_) => {
                return ToolResult::error(format!(
                    "cannot read `{}`, so the position cannot be validated",
                    path.display()
                ));
            }
        }
    } else {
        let Ok(text) = std::fs::read_to_string(&path) else {
            return ToolResult::error(format!(
                "cannot read `{}`, so the position cannot be validated",
                path.display()
            ));
        };
        text
    };
    let Some(source_line) = line_at(&text, line) else {
        let total = text.split('\n').count();
        return ToolResult::error(format!(
            "`{}` has {total} line{}, so line {line} does not exist",
            path.display(),
            if total == 1 { "" } else { "s" }
        ));
    };
    let utf16_len = u32::try_from(source_line.encode_utf16().count()).unwrap_or(u32::MAX);
    let column = character - 1;
    if column > utf16_len {
        return ToolResult::error(format!(
            "line {line} has {utf16_len} UTF-16 code unit{}, so character {character} does not exist",
            if utf16_len == 1 { "" } else { "s" }
        ));
    }

    let workspace_root = root.unwrap_or_else(|| {
        path.parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
    });
    let request = Request::new(
        operation,
        &workspace_root,
        &path,
        Position::new(line - 1, column),
    );

    match registry.query(request).await {
        Ok(answer) => render_result(&answer, &workspace_root, op_name),
        Err(LspError::NoProvider { .. }) => {
            let extensions = registry.extensions();
            if extensions.is_empty() {
                ToolResult::error(format!(
                    "no language server serves `{}`, and none are registered in this session",
                    path.display()
                ))
            } else {
                ToolResult::error(format!(
                    "no language server serves `{}`; this session serves {}",
                    path.display(),
                    extensions
                        .into_iter()
                        .map(|extension| format!(".{extension}"))
                        .collect::<Vec<String>>()
                        .join(", ")
                ))
            }
        }
        Err(error) => ToolResult::error(format!("`{op_name}` failed: {error}")),
    }
}

fn one_based(args: &Value, key: &str) -> Option<u32> {
    let value = args.get(key).and_then(Value::as_u64)?;
    let value = u32::try_from(value).ok()?;
    (value > 0).then_some(value)
}

#[must_use]
fn line_at(text: &str, line: u32) -> Option<&str> {
    let index = usize::try_from(line.checked_sub(1)?).ok()?;
    text.split('\n')
        .nth(index)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// Converts a one-based character position to a zero-based UTF-16 column.
#[must_use]
pub fn character_to_utf16_column(line: &str, character: u32) -> Option<u32> {
    let target = character.checked_sub(1)?;
    let mut index = 0u32;
    let mut units = 0u32;
    for source in line.chars() {
        if index == target {
            return Some(units);
        }
        units += u32::try_from(source.len_utf16()).ok()?;
        index += 1;
    }
    (index == target).then_some(units)
}

/// Converts a zero-based UTF-16 column back to a one-based character position.
#[must_use]
pub fn utf16_column_to_character(line: &str, column: u32) -> Option<u32> {
    let mut units = 0u32;
    let mut index = 0u32;
    for source in line.chars() {
        if units == column {
            return index.checked_add(1);
        }
        units += u32::try_from(source.len_utf16()).ok()?;
        if units > column {
            return None;
        }
        index += 1;
    }
    if units == column {
        return index.checked_add(1);
    }
    None
}

fn operation_from_name(name: &str) -> Option<Operation> {
    match name {
        "goToDefinition" => Some(Operation::Definition),
        "findReferences" => Some(Operation::References),
        "goToImplementation" => Some(Operation::Implementation),
        "hover" => Some(Operation::Hover),
        _ => None,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= max_chars {
        return (text.to_owned(), false);
    }
    let truncated: String = text.chars().take(max_chars).collect();
    (format!("{truncated}\n...(truncated)"), true)
}

fn render_result(answer: &Answer, root: &Path, op_name: &str) -> ToolResult {
    match answer {
        Answer::Text(text) if text.trim().is_empty() => {
            let msg = format!("`{op_name}` returned no text");
            ToolResult::with_value(msg, json!({ "operation": op_name, "hover": Value::Null }))
        }
        Answer::Text(text) => {
            let (shown, truncated) = truncate_chars(text, MAX_RESULT_CHARS);
            ToolResult::with_value(
                shown.clone(),
                json!({ "operation": op_name, "hover": shown, "truncated": truncated }),
            )
        }
        Answer::Nothing => {
            let msg =
                format!("`{op_name}` returned nothing; the server could not determine an answer");
            ToolResult::with_value(msg, json!({ "operation": op_name, "locations": [] }))
        }
        Answer::Locations(locations) if locations.is_empty() => {
            let msg = format!("`{op_name}` found no locations");
            ToolResult::with_value(msg, json!({ "operation": op_name, "locations": [] }))
        }
        Answer::Locations(locations) => {
            let total = locations.len();
            let capped: &[Location] = if total > MAX_LOCATIONS {
                &locations[..MAX_LOCATIONS]
            } else {
                locations
            };
            let mut out = format!("{total} location(s):");
            let mut json_locs = Vec::with_capacity(capped.len());
            for loc in capped {
                let path_str = display(Some(root), &loc.path);
                let line = loc.range.start.line.saturating_add(1);
                let character = loc.range.start.character.saturating_add(1);
                out.push('\n');
                out.push_str(&format!("{path_str}:{line}:{character}"));
                json_locs.push(json!({
                    "file_path": path_str,
                    "line": line,
                    "character": character,
                }));
            }
            let truncated_count = total > MAX_LOCATIONS;
            if truncated_count {
                out.push_str(&format!("\n(showing {MAX_LOCATIONS} of {total} locations)"));
            }
            let (out, truncated_chars) = truncate_chars(&out, MAX_RESULT_CHARS);
            ToolResult::with_value(
                out,
                json!({
                    "operation": op_name,
                    "locations": json_locs,
                    "total": total,
                    "truncated": truncated_count || truncated_chars,
                }),
            )
        }
    }
}
