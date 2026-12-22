//! The file tools: `read`, `write`, `edit`, and `apply_patch`.
//!
//! Aligned field-for-field with upstream `deepseek-harness/packages/fs/tool-fs/src/{read,write,edit,apply-patch}.ts`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::core::observation::Observation;
use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};

/// Default maximum lines returned by one `read` call (upstream `DEFAULT_READ_LIMIT`).
pub const DEFAULT_READ_LIMIT: usize = 2000;

/// Maximum characters shown per line before truncation (upstream `MAX_LINE_LENGTH`).
pub const MAX_LINE_LENGTH: usize = 2000;

/// Maximum output bytes returned by one `read` call (upstream `50 KiB`).
pub const MAX_READ_BYTES: usize = 50 * 1024;

/// Shared escalation enum values matching upstream `ESCALATION_TARGETS`.
const ESCALATION_TARGETS: [&str; 2] = ["workspace-write", "danger-full-access"];

fn sandbox_escalation_properties() -> Value {
    json!({
        "sandbox_permissions": {
            "type": "string",
            "enum": ESCALATION_TARGETS,
            "description": "A strictly wider sandbox mode to request for this call. Requires `justification`."
        },
        "justification": {
            "type": "string",
            "description": "Why the wider sandbox mode is needed. Required together with `sandbox_permissions`."
        }
    })
}

/// Builds the `read` tool.
#[must_use]
pub fn read_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    ToolDefinition::new(
        "read",
        "Reads a file, returning its lines with one-based line numbers",
        json!({
            "type": "object",
            "properties": {
                "file_path": { "type": "string", "description": "File to read, absolute or relative to the workspace" },
                "offset": { "type": "number", "description": "First line to return, one-based (default 1)" },
                "limit": { "type": "number", "description": "Maximum number of lines to return (default 2000)" }
            },
            "required": ["file_path"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = workspace.clone();
            Box::pin(async move { read(&args, &workspace, &ctx).await })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

fn parse_positive_int(
    args: &Value,
    key: &str,
    default: usize,
    max: Option<usize>,
) -> Result<usize, String> {
    let Some(raw) = args.get(key) else {
        return Ok(default);
    };
    if raw.is_null() {
        return Ok(default);
    }
    let val = if let Some(n) = raw.as_u64() {
        usize::try_from(n).map_err(|_| format!("`{key}` must be a positive integer"))?
    } else if let Some(f) = raw.as_f64() {
        if !f.is_finite() || f < 1.0 || f.fract() != 0.0 {
            return Err(format!("`{key}` must be a positive integer"));
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            f as usize
        }
    } else {
        return Err(format!("`{key}` must be a positive integer"));
    };
    if val < 1 {
        return Err(format!("`{key}` must be a positive integer"));
    }
    if let Some(cap) = max
        && val > cap
    {
        return Err(format!("`{key}` must be at most {cap}"));
    }
    Ok(val)
}

fn truncate_line(line: &str) -> String {
    if line.chars().count() <= MAX_LINE_LENGTH {
        return line.to_owned();
    }
    let prefix: String = line.chars().take(MAX_LINE_LENGTH).collect();
    format!("{prefix}... (truncated)")
}

async fn read(
    args: &Value,
    workspace: &Path,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let workspace = crate::e2b::tool_io::execution_path(ctx.workspace_root(workspace));
    let base = crate::e2b::tool_io::execution_path(ctx.path_base(&workspace));
    let path = match resolve_in_world(args, &workspace, &base, ctx.allows_outside_workspace()).await
    {
        Ok(path) => path,
        Err(error) => {
            if let Some(attachment_path) = resolve_read_only_attachment(args).await {
                attachment_path
            } else {
                return Ok(ToolResult::error(error));
            }
        }
    };

    let offset = match parse_positive_int(args, "offset", 1, None) {
        Ok(v) => v,
        Err(error) => return Ok(ToolResult::error(error)),
    };
    let limit =
        match parse_positive_int(args, "limit", DEFAULT_READ_LIMIT, Some(DEFAULT_READ_LIMIT)) {
            Ok(v) => v,
            Err(error) => return Ok(ToolResult::error(error)),
        };

    let text = match crate::e2b::tool_io::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot read `{}`: {error}",
                path.display()
            )));
        }
    };

    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    if total_lines > 0 && offset > total_lines {
        return Ok(ToolResult::error(format!(
            "FS_NOT_FOUND: `offset` ({offset}) is past end of file `{}` ({total_lines} lines)",
            path.display()
        )));
    }
    if total_lines == 0 && offset > 1 {
        return Ok(ToolResult::error(format!(
            "FS_NOT_FOUND: `offset` ({offset}) is past end of empty file `{}`",
            path.display()
        )));
    }

    let start = if total_lines == 0 { 0 } else { offset - 1 };
    let max_end = start.saturating_add(limit).min(total_lines);

    let mut rendered_lines = String::new();
    let mut json_lines = Vec::new();
    let mut bytes_used: usize = 0;
    let mut byte_capped = false;

    for (i, raw_line) in all_lines[start..max_end].iter().enumerate() {
        let number = start + i + 1;
        let line_text = truncate_line(raw_line);
        let formatted = format!("{number}: {line_text}\n");
        if bytes_used > 0 && bytes_used.saturating_add(formatted.len()) > MAX_READ_BYTES {
            byte_capped = true;
            break;
        }
        bytes_used = bytes_used.saturating_add(formatted.len());
        rendered_lines.push_str(&formatted);
        json_lines.push(json!({
            "number": number,
            "text": line_text,
        }));
    }

    ctx.observe(
        &path,
        Observation::Present(crate::core::observation::version_of(&text)),
    );

    let shown_count = json_lines.len();
    let shown_end = start + shown_count;
    let footer = if total_lines == 0 {
        "(End of file - empty file)".to_owned()
    } else if byte_capped {
        format!(
            "(Output capped at {MAX_READ_BYTES} bytes; showing lines {offset}-{shown_end} of {total_lines}. Use `offset: {}` to continue.)",
            shown_end + 1
        )
    } else if shown_end < total_lines {
        format!(
            "(Showing lines {offset}-{shown_end} of {total_lines}. Use `offset: {}` to read more.)",
            shown_end + 1
        )
    } else {
        format!("(End of file - total {total_lines} lines)")
    };

    let display_path = path.display().to_string();
    let mut envelope = String::new();
    let _ = writeln!(envelope, "<path>{display_path}</path>");
    let _ = writeln!(envelope, "<type>file</type>");
    let _ = writeln!(envelope, "<content>");
    envelope.push_str(&rendered_lines);
    if !rendered_lines.is_empty() {
        envelope.push('\n');
    }
    let _ = writeln!(envelope, "{footer}");
    envelope.push_str("</content>");

    let value = json!({
        "path": display_path,
        "offset": offset,
        "lines": json_lines,
        "totalLines": total_lines,
    });
    Ok(ToolResult::with_value(envelope, value))
}

/// Builds the `write` tool.
#[must_use]
pub fn write_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    let mut props = serde_json::Map::new();
    props.insert(
        "file_path".to_owned(),
        json!({ "type": "string", "description": "File to write, absolute or relative to the workspace" }),
    );
    props.insert(
        "content".to_owned(),
        json!({ "type": "string", "description": "The complete new file contents" }),
    );
    if let Value::Object(esc) = sandbox_escalation_properties() {
        props.extend(esc);
    }
    ToolDefinition::new(
        "write",
        "Writes a file, creating it or replacing its contents",
        json!({
            "type": "object",
            "properties": props,
            "required": ["file_path", "content"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = workspace.clone();
            Box::pin(async move { write(&args, &workspace, &ctx).await })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Edit)
}

async fn write(
    args: &Value,
    workspace: &Path,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let workspace = crate::e2b::tool_io::execution_path(ctx.workspace_root(workspace));
    let escalated = match escalate_fs("write", args, ctx).await {
        Ok(mode) => mode,
        Err(message) => return Ok(ToolResult::error(message)),
    };
    if escalated.is_none()
        && let Some(message) = ctx.refuses_writes()
    {
        return Ok(ToolResult::error(message));
    }
    let allow_outside =
        ctx.allows_outside_workspace() || escalated == Some(crate::shell::SandboxMode::Full);
    let base = crate::e2b::tool_io::execution_path(ctx.path_base(&workspace));
    let path = match resolve_in_world(args, &workspace, &base, allow_outside).await {
        Ok(path) => path,
        Err(error) => return Ok(ToolResult::error(error)),
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return Ok(ToolResult::error("`content` is required"));
    };
    let content = content.to_owned();

    if let Err(reason) = ctx.filesystem_intent("write", &path).await {
        return Ok(ToolResult::error(reason));
    }
    if let Err(conflict) = ctx.check_write(&path) {
        return Ok(ToolResult::error(format!(
            "refusing to write `{}`: {}",
            path.display(),
            conflict.describe()
        )));
    }

    let existed = crate::e2b::tool_io::exists(&path).await;
    let before = if existed {
        crate::e2b::tool_io::read_to_string(&path).await.ok()
    } else {
        None
    };

    if let Some(parent) = path.parent()
        && !crate::e2b::tool_io::is_dir(parent).await
        && let Err(error) = crate::e2b::tool_io::create_dir_all(parent).await
    {
        return Ok(ToolResult::error(format!(
            "cannot create `{}`: {error}",
            parent.display()
        )));
    }

    if let Err(error) = write_tool_file(&path, &content).await {
        return Ok(ToolResult::error(error));
    }

    ctx.observe(
        &path,
        Observation::Present(crate::core::observation::version_of(&content)),
    );

    let operation = if existed { "update" } else { "create" };
    let display_path = path.display().to_string();
    let label = if existed {
        "Updated file"
    } else {
        "Created file"
    };
    let envelope =
        format!("<path>{display_path}</path>\n<type>file</type>\n<content>\n{label}\n</content>");
    let value = json!({
        "path": display_path,
        "operation": operation,
        "before": before,
        "after": content,
    });
    Ok(ToolResult::with_value(envelope, value))
}

/// Builds the `edit` tool.
#[must_use]
pub fn edit_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    let mut props = serde_json::Map::new();
    props.insert(
        "file_path".to_owned(),
        json!({ "type": "string", "description": "File to edit, absolute or relative to the workspace" }),
    );
    props.insert(
        "old_string".to_owned(),
        json!({ "type": "string", "description": "The exact text to replace" }),
    );
    props.insert(
        "new_string".to_owned(),
        json!({ "type": "string", "description": "The replacement text (must differ from old_string)" }),
    );
    props.insert(
        "replace_all".to_owned(),
        json!({ "type": "boolean", "description": "Replace all occurrences of old_string (default false)" }),
    );
    if let Value::Object(esc) = sandbox_escalation_properties() {
        props.extend(esc);
    }
    ToolDefinition::new(
        "edit",
        "Replaces exact text in a file",
        json!({
            "type": "object",
            "properties": props,
            "required": ["file_path", "old_string", "new_string"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = workspace.clone();
            Box::pin(async move { edit(&args, &workspace, &ctx).await })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Edit)
}

async fn edit(
    args: &Value,
    workspace: &Path,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let workspace = crate::e2b::tool_io::execution_path(ctx.workspace_root(workspace));
    let escalated = match escalate_fs("edit", args, ctx).await {
        Ok(mode) => mode,
        Err(message) => return Ok(ToolResult::error(message)),
    };
    if escalated.is_none()
        && let Some(message) = ctx.refuses_writes()
    {
        return Ok(ToolResult::error(message));
    }
    let allow_outside =
        ctx.allows_outside_workspace() || escalated == Some(crate::shell::SandboxMode::Full);
    let base = crate::e2b::tool_io::execution_path(ctx.path_base(&workspace));
    let path = match resolve_in_world(args, &workspace, &base, allow_outside).await {
        Ok(path) => path,
        Err(error) => return Ok(ToolResult::error(error)),
    };
    let Some(old) = args.get("old_string").and_then(Value::as_str) else {
        return Ok(ToolResult::error("`old_string` is required"));
    };
    if old.is_empty() {
        return Ok(ToolResult::error("`old_string` must not be empty"));
    }
    let Some(new) = args.get("new_string").and_then(Value::as_str) else {
        return Ok(ToolResult::error("`new_string` is required"));
    };
    if old == new {
        return Ok(ToolResult::error(
            "`new_string` must differ from `old_string`",
        ));
    }
    let replace_all = match args.get("replace_all") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return Ok(ToolResult::error("`replace_all` must be a boolean")),
    };

    let text = match crate::e2b::tool_io::read_to_string(&path).await {
        Ok(text) => text,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot read `{}`: {error}",
                path.display()
            )));
        }
    };

    if let Err(reason) = ctx.filesystem_intent("edit", &path).await {
        return Ok(ToolResult::error(reason));
    }
    if let Err(conflict) = ctx.check_write(&path) {
        return Ok(ToolResult::error(format!(
            "refusing to edit `{}`: {}",
            path.display(),
            conflict.describe()
        )));
    }

    let edited = if replace_all {
        if !text.contains(old) {
            return Ok(ToolResult::error(format!(
                "`{}`: `old_string` not found",
                path.display()
            )));
        }
        text.replace(old, new)
    } else {
        match crate::core::observation::replace_exactly_once(&text, old, new) {
            Ok(edited) => edited,
            Err(girder_core::EditError::Ambiguous { matches, lines }) => {
                let where_ = lines
                    .iter()
                    .map(usize::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                return Ok(ToolResult::error(format!(
                    "`{}`: `old_string` occurs {matches} times, on lines {where_}; provide more context or pass `replace_all: true`",
                    path.display()
                )));
            }
            Err(error) => return Ok(ToolResult::error(format!("`{}`: {error}", path.display()))),
        }
    };

    if let Err(error) = write_tool_file(&path, &edited).await {
        return Ok(ToolResult::error(error));
    }

    ctx.observe(
        &path,
        Observation::Present(crate::core::observation::version_of(&edited)),
    );

    let display_path = path.display().to_string();
    let message = if replace_all {
        format!(
            "The file {display_path} has been updated. All occurrences were successfully replaced."
        )
    } else {
        format!("The file {display_path} has been updated successfully.")
    };
    let value = json!({
        "path": display_path,
        "before": text,
        "after": edited,
    });
    Ok(ToolResult::with_value(message, value))
}

/// Builds the `apply_patch` tool.
#[must_use]
pub fn patch_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    let mut props = serde_json::Map::new();
    props.insert(
        "input".to_owned(),
        json!({ "type": "string", "description": "The patch, beginning with `*** Begin Patch`" }),
    );
    if let Value::Object(esc) = sandbox_escalation_properties() {
        props.extend(esc);
    }
    ToolDefinition::new(
        "apply_patch",
        "Applies a multi-file patch",
        json!({
            "type": "object",
            "properties": props,
            "required": ["input"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = workspace.clone();
            Box::pin(async move { apply(&args, &workspace, &ctx).await })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Edit)
}

struct PlannedOp {
    index: usize,
    kind: &'static str,
    path: PathBuf,
    destination: Option<PathBuf>,
    before: Option<String>,
    after: Option<String>,
}

async fn apply(
    args: &Value,
    workspace: &Path,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let workspace = crate::e2b::tool_io::execution_path(ctx.workspace_root(workspace));
    let base = crate::e2b::tool_io::execution_path(ctx.path_base(&workspace));
    let text = args
        .get("input")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let escalated = match escalate_fs("apply_patch", args, ctx).await {
        Ok(mode) => mode,
        Err(message) => return Ok(ToolResult::error(message)),
    };
    if escalated.is_none()
        && let Some(message) = ctx.refuses_writes()
    {
        return Ok(ToolResult::error(message));
    }
    if text.trim().is_empty() {
        return Ok(ToolResult::error("`input` is required"));
    }

    let operations = match crate::fs::patch::parse(text.as_str()) {
        Ok(operations) => operations,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot parse the patch: {error}"
            )));
        }
    };

    let mut planned: Vec<PlannedOp> = Vec::new();
    for (index, operation) in operations.iter().enumerate() {
        let path = crate::workspace::path::normalize(&crate::workspace::path::resolve(
            Some(&base),
            operation.path(),
        ));
        match operation {
            crate::fs::patch::Operation::Add { content, .. } => {
                let before = crate::e2b::tool_io::read_to_string(&path).await.ok();
                planned.push(PlannedOp {
                    index,
                    kind: "add",
                    path,
                    destination: None,
                    before,
                    after: Some(content.clone()),
                });
            }
            crate::fs::patch::Operation::Delete { .. } => {
                let before = crate::e2b::tool_io::read_to_string(&path).await.ok();
                planned.push(PlannedOp {
                    index,
                    kind: "delete",
                    path,
                    destination: None,
                    before,
                    after: None,
                });
            }
            crate::fs::patch::Operation::Update { hunks, move_to, .. } => {
                let existing = match crate::e2b::tool_io::read_to_string(&path).await {
                    Ok(existing) => existing,
                    Err(error) => {
                        return Ok(ToolResult::error(format!(
                            "cannot read `{}`: {error}",
                            path.display()
                        )));
                    }
                };
                let applied = crate::fs::patch::apply(&existing, hunks);
                if !applied.is_complete() {
                    let reasons: Vec<String> = applied
                        .failures
                        .iter()
                        .map(|failure| {
                            format!(
                                "hunk {} at line {}: {:?}",
                                failure.hunk, failure.expected, failure.reason
                            )
                        })
                        .collect();
                    return Ok(ToolResult::error(format!(
                        "the patch does not apply to `{}`: {}",
                        path.display(),
                        reasons.join("; ")
                    )));
                }
                let dest = move_to.as_ref().map(|d| {
                    crate::workspace::path::normalize(&crate::workspace::path::resolve(
                        Some(&base),
                        d,
                    ))
                });
                planned.push(PlannedOp {
                    index,
                    kind: if dest.is_some() { "move" } else { "update" },
                    path,
                    destination: dest,
                    before: Some(existing),
                    after: Some(applied.text),
                });
            }
        }
    }

    let allow_outside =
        ctx.allows_outside_workspace() || escalated == Some(crate::shell::SandboxMode::Full);
    if !allow_outside {
        for op in &planned {
            if !crate::workspace::path::contains(&workspace, &op.path) {
                return Ok(ToolResult::error(format!(
                    "`{}` is outside the workspace",
                    op.path.display()
                )));
            }
            if let Some(dest) = &op.destination
                && !crate::workspace::path::contains(&workspace, dest)
            {
                return Ok(ToolResult::error(format!(
                    "`{}` is outside the workspace",
                    dest.display()
                )));
            }
            if crate::e2b::host::e2b_active() {
                let root = crate::e2b::tool_io::sandbox_boundary(&workspace).await;
                let real = crate::e2b::tool_io::sandbox_real(&op.path).await;
                if !crate::workspace::path::contains(&root, &real) {
                    return Ok(ToolResult::error(format!(
                        "`{}` is outside the workspace",
                        op.path.display()
                    )));
                }
                if let Some(dest) = &op.destination {
                    let real_dest = crate::e2b::tool_io::sandbox_real(dest).await;
                    if !crate::workspace::path::contains(&root, &real_dest) {
                        return Ok(ToolResult::error(format!(
                            "`{}` is outside the workspace",
                            dest.display()
                        )));
                    }
                }
            }
        }
    }

    // Conflict checks before touching disk.
    for op in &planned {
        if let Err(conflict) = ctx.check_write(&op.path) {
            return Ok(ToolResult::error(format!(
                "refusing to patch `{}`: {}",
                op.path.display(),
                conflict.describe()
            )));
        }
        if let Some(dest) = &op.destination
            && let Err(conflict) = ctx.check_write(dest)
        {
            return Ok(ToolResult::error(format!(
                "refusing to patch `{}`: {}",
                dest.display(),
                conflict.describe()
            )));
        }
    }

    let mut summary_lines = vec!["Success. Updated the following files:".to_owned()];
    let mut op_values = Vec::new();
    let mut affected_paths = Vec::new();

    for op in planned {
        match op.kind {
            "add" => {
                if let Err(reason) = ctx.filesystem_intent("write", &op.path).await {
                    return Ok(ToolResult::error(reason));
                }
                let content = op.after.as_deref().unwrap_or_default();
                if let Some(parent) = op.path.parent()
                    && !crate::e2b::tool_io::is_dir(parent).await
                {
                    let _ = crate::e2b::tool_io::create_dir_all(parent).await;
                }
                if let Err(error) = crate::e2b::tool_io::write_text(&op.path, content).await {
                    return Ok(ToolResult::error(format!(
                        "cannot write `{}`: {error}",
                        op.path.display()
                    )));
                }
                ctx.observe(
                    &op.path,
                    Observation::Present(crate::core::observation::version_of(content)),
                );
                let p = op.path.display().to_string();
                summary_lines.push(format!("A {p}"));
                affected_paths.push(p.clone());
                op_values.push(json!({
                    "index": op.index,
                    "kind": "add",
                    "path": p,
                    "patchLine": 1,
                    "status": "completed",
                    "changes": [{ "path": p, "before": op.before, "after": op.after }],
                }));
            }
            "delete" => {
                if let Err(reason) = ctx.filesystem_intent("delete", &op.path).await {
                    return Ok(ToolResult::error(reason));
                }
                let _ = crate::e2b::tool_io::remove_file(&op.path).await;
                ctx.forget(&op.path);
                let p = op.path.display().to_string();
                summary_lines.push(format!("D {p}"));
                affected_paths.push(p.clone());
                op_values.push(json!({
                    "index": op.index,
                    "kind": "delete",
                    "path": p,
                    "patchLine": 1,
                    "status": "completed",
                    "changes": [{ "path": p, "before": op.before, "after": Value::Null }],
                }));
            }
            "update" => {
                if let Err(reason) = ctx.filesystem_intent("write", &op.path).await {
                    return Ok(ToolResult::error(reason));
                }
                let content = op.after.as_deref().unwrap_or_default();
                if let Err(error) = crate::e2b::tool_io::write_text(&op.path, content).await {
                    return Ok(ToolResult::error(format!(
                        "cannot write `{}`: {error}",
                        op.path.display()
                    )));
                }
                ctx.observe(
                    &op.path,
                    Observation::Present(crate::core::observation::version_of(content)),
                );
                let p = op.path.display().to_string();
                summary_lines.push(format!("M {p}"));
                affected_paths.push(p.clone());
                op_values.push(json!({
                    "index": op.index,
                    "kind": "update",
                    "path": p,
                    "patchLine": 1,
                    "status": "completed",
                    "changes": [{ "path": p, "before": op.before, "after": op.after }],
                }));
            }
            "move" => {
                let dest = op.destination.expect("move always has destination");
                if let Err(reason) = ctx.filesystem_intent("write", &dest).await {
                    return Ok(ToolResult::error(reason));
                }
                if dest != op.path
                    && let Err(reason) = ctx.filesystem_intent("delete", &op.path).await
                {
                    return Ok(ToolResult::error(reason));
                }
                let content = op.after.as_deref().unwrap_or_default();
                if let Some(parent) = dest.parent()
                    && !crate::e2b::tool_io::is_dir(parent).await
                {
                    let _ = crate::e2b::tool_io::create_dir_all(parent).await;
                }
                if let Err(error) = crate::e2b::tool_io::write_text(&dest, content).await {
                    return Ok(ToolResult::error(format!(
                        "cannot write `{}`: {error}",
                        dest.display()
                    )));
                }
                if dest != op.path {
                    let _ = crate::e2b::tool_io::remove_file(&op.path).await;
                    ctx.forget(&op.path);
                }
                ctx.observe(
                    &dest,
                    Observation::Present(crate::core::observation::version_of(content)),
                );
                let src_s = op.path.display().to_string();
                let dst_s = dest.display().to_string();
                if dest != op.path {
                    summary_lines.push(format!("D {src_s}"));
                    summary_lines.push(format!("A {dst_s}"));
                    affected_paths.push(src_s.clone());
                    affected_paths.push(dst_s.clone());
                } else {
                    summary_lines.push(format!("M {dst_s}"));
                    affected_paths.push(dst_s.clone());
                }
                op_values.push(json!({
                    "index": op.index,
                    "kind": "move",
                    "path": src_s,
                    "destination": dst_s,
                    "patchLine": 1,
                    "status": "completed",
                    "changes": [
                        { "path": src_s, "before": op.before, "after": Value::Null },
                        { "path": dst_s, "before": Value::Null, "after": op.after }
                    ],
                }));
            }
            _ => {}
        }
    }

    let value = json!({
        "phase": "commit",
        "cancelled": false,
        "operations": op_values,
        "affectedPaths": affected_paths,
    });
    Ok(ToolResult::with_value(summary_lines.join("\n"), value))
}

/// Resolves `file_path` against the workspace and refuses paths escaping it.
pub(crate) fn resolve(
    args: &Value,
    workspace: &Path,
    base: &Path,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    let path = args
        .get("file_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "`file_path` is required".to_owned())?;
    let lexical =
        crate::workspace::path::normalize(&crate::workspace::path::resolve(Some(base), path));
    if !allow_outside && !crate::workspace::path::contains(workspace, &lexical) {
        return Err(format!("`file_path` = `{path}` is outside the workspace"));
    }
    if allow_outside {
        return Ok(lexical);
    }
    if crate::e2b::host::e2b_active() {
        return Ok(lexical);
    }
    if let Ok(root) = workspace.canonicalize() {
        let mut probe = lexical.clone();
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            match probe.canonicalize() {
                Ok(resolved) => {
                    let joined = suffix
                        .iter()
                        .rev()
                        .fold(resolved, |path, part| path.join(part));
                    if !allow_outside && !crate::workspace::path::contains(&root, &joined) {
                        return Err(format!("`file_path` = `{path}` is outside the workspace"));
                    }
                    break;
                }
                Err(_) => match (
                    probe.file_name().map(std::ffi::OsStr::to_os_string),
                    probe.parent(),
                ) {
                    (Some(name), Some(parent)) => {
                        suffix.push(name);
                        probe = parent.to_path_buf();
                    }
                    _ => break,
                },
            }
        }
    }
    Ok(lexical)
}

/// Resolves `file_path` in the selected execution world, including sandbox realpath containment.
pub(crate) async fn resolve_in_world(
    args: &Value,
    workspace: &Path,
    base: &Path,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    let workspace = crate::e2b::tool_io::execution_path(workspace);
    let base = crate::e2b::tool_io::execution_path(base);
    let path = resolve(args, &workspace, &base, allow_outside)?;
    if !allow_outside && crate::e2b::host::e2b_active() {
        let raw = args
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        crate::e2b::tool_io::assert_file_contained(&workspace, &path, raw).await?;
    }
    Ok(path)
}

async fn write_tool_file(path: &Path, content: &str) -> Result<(), String> {
    if crate::e2b::host::e2b_active() {
        return crate::e2b::tool_io::write_text(path, content)
            .await
            .map_err(|error| format!("cannot write `{}`: {error}", path.display()));
    }
    let target = path.to_path_buf();
    let body = content.to_owned();
    let outcome = tokio::task::spawn_blocking(move || {
        crate::util::atomic_write::write_atomic(
            &target,
            body.as_bytes(),
            crate::util::atomic_write::Mode::PRIVATE,
        )
    })
    .await;
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("cannot write `{}`: {error}", path.display())),
        Err(error) => Err(format!(
            "cannot write `{}`: the write task failed: {error}",
            path.display()
        )),
    }
}

pub(crate) async fn resolve_read_only_attachment(args: &Value) -> Option<PathBuf> {
    let raw = args.get("file_path").and_then(Value::as_str)?;
    let requested = Path::new(raw);
    if !requested.is_absolute() {
        return None;
    }
    let objects_root = crate::attachment::file::environment_root().join("objects");
    let canonical_root = tokio::fs::canonicalize(&objects_root).await.ok()?;
    let canonical_target = tokio::fs::canonicalize(requested).await.ok()?;
    if !canonical_target.starts_with(&canonical_root) {
        return None;
    }
    if canonical_target
        .extension()
        .is_some_and(|ext| ext == "meta" || ext == "filemeta" || ext == "partial")
    {
        return None;
    }
    let meta = tokio::fs::metadata(&canonical_target).await.ok()?;
    meta.is_file().then_some(canonical_target)
}

async fn escalate_fs(
    tool_name: &'static str,
    args: &Value,
    ctx: &ToolRunContext,
) -> Result<Option<crate::shell::SandboxMode>, String> {
    let requested_name = args.get("sandbox_permissions").and_then(Value::as_str);
    let justification = args.get("justification").and_then(Value::as_str);
    if requested_name.is_none() && justification.is_none() {
        return Ok(None);
    }
    crate::sandbox::policy::validate_escalation_args(requested_name, justification)
        .map_err(|error| error.to_string())?;
    let requested_name = requested_name.unwrap_or_default();
    let justification = justification.unwrap_or_default();
    let Some(requested) = crate::sandbox::policy::parse_mode(requested_name) else {
        return Err(format!(
            "`sandbox_permissions` = `{requested_name}` is not a sandbox mode"
        ));
    };
    let effective = ctx
        .session_sandbox
        .or_else(|| ctx.permissions.as_ref().map(|state| state.knobs().sandbox))
        .unwrap_or(crate::shell::SandboxMode::WorkspaceWrite);
    let bridge = ctx.escalation.clone();
    let approver: Option<&dyn crate::sandbox::policy::EscalationApprover> = bridge
        .as_ref()
        .map(|item| item.as_ref() as &dyn crate::sandbox::policy::EscalationApprover);
    let approval = crate::sandbox::policy::EscalationApproval {
        approver,
        agent: Some(ctx.execution.agent_id.as_str()),
        call_id: ctx.execution.call_id.as_str(),
        tool_name,
        signal: Some(&ctx.cancel),
    };
    let request = crate::sandbox::policy::EscalationRequest {
        requested_mode: requested,
        justification: justification.to_owned(),
        effective_mode: effective,
        subject: "operation".to_owned(),
    };
    crate::sandbox::policy::approve_escalation(&request, &approval)
        .await
        .map(Some)
        .map_err(|error| error.to_string())
}
