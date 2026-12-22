//! Model-facing filesystem compatibility tools.
//!
//! `str_replace_editor` is the upstream-compatible multi-operation editor. `read_image` uses
//! Girder's durable attachment shelf, so an image returned to the model remains readable after
//! the tool result is persisted instead of pointing at a temporary path.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::attachment::{DecodedImage, FileStore, detect_media_type};
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_VIEW_CHARS: usize = 16_000;

/// Registers `read_image` and `str_replace_editor`.
pub fn register_model_tools(tools: &ToolRegistry, workspace: PathBuf, images: Arc<FileStore>) {
    crate::e2b::host::remember_host_workspace(&workspace);
    tools.register(read_image_tool(workspace.clone(), images));
    tools.register(str_replace_editor_tool(workspace));
}

fn read_image_tool(workspace: PathBuf, images: Arc<FileStore>) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args, context| {
        let workspace = workspace.clone();
        let images = Arc::clone(&images);
        Box::pin(async move { read_image(&args, &workspace, &images, &context).await })
    });
    ToolDefinition::new(
        "read_image",
        "Read a PNG, JPEG, WebP, or GIF file and return the image itself.",
        json!({
            "type": "object",
            "required": ["file_path"],
            "properties": {
                "file_path": {"type": "string", "description": "Path to the image file, absolute or relative to the workspace."}
            }
        }),
        execute,
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

async fn read_image(
    args: &Value,
    workspace: &Path,
    images: &FileStore,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty());
    let Some(file_path) = file_path else {
        return Ok(ToolResult::error(
            "`file_path` is required and must not be empty",
        ));
    };
    let path_args = json!({"file_path": file_path});
    let root = crate::e2b::tool_io::execution_path(context.workspace_root(workspace));
    let path = match crate::fs::file_tools::resolve_in_world(
        &path_args,
        &root,
        &crate::e2b::tool_io::execution_path(context.path_base(&root)),
        context.allows_outside_workspace(),
    )
    .await
    {
        Ok(path) => path,
        Err(error) => {
            if let Some(attachment_path) =
                crate::fs::file_tools::resolve_read_only_attachment(&path_args).await
            {
                attachment_path
            } else {
                return Ok(ToolResult::error(error));
            }
        }
    };
    if context.cancel.is_cancelled() {
        return Ok(ToolResult::error("cancelled before the image was read"));
    }
    let data = match crate::e2b::tool_io::read_bytes(&path, MAX_IMAGE_BYTES as u64).await {
        Ok(data) => data,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot read `{}`: {error}",
                path.display()
            )));
        }
    };
    if data.len() > MAX_IMAGE_BYTES {
        return Ok(ToolResult::error(format!(
            "`{}` is {} bytes, over the {MAX_IMAGE_BYTES}-byte image limit",
            path.display(),
            data.len()
        )));
    }
    let Some(media_type) = detect_media_type(&data) else {
        return Ok(ToolResult::error(format!(
            "cannot read `{}`: the content is not a supported PNG, JPEG, WebP, or GIF image",
            path.display()
        )));
    };
    let (source_width, source_height) =
        match crate::attachment::normalize::oriented_dimensions(&data, media_type) {
            Ok(size) => size,
            Err(error) => {
                return Ok(ToolResult::error(format!(
                    "cannot read `{}`: {error}",
                    path.display()
                )));
            }
        };
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let policy = crate::NormalizationPolicy::default();
    let normalized =
        match crate::normalize_image(&data, media_type, source_width, source_height, &policy) {
            Ok(normalized) => normalized,
            Err(error) => {
                return Ok(ToolResult::error(format!(
                    "cannot normalize image: {error}"
                )));
            }
        };
    let data_len = normalized.data.len();
    let width = normalized.width;
    let height = normalized.height;
    let scaled = source_width != width || source_height != height;
    let mut stored = DecodedImage {
        data: normalized.data,
        media_type: normalized.media_type,
        name: name.clone(),
        width: Some(width),
        height: Some(height),
        original_width: scaled.then_some(source_width),
        original_height: scaled.then_some(source_height),
    };
    stored.name = crate::attachment::file::image_display_name(stored.name.as_deref());
    let reference = match images
        .save_prepared_images_with_cancel(std::slice::from_ref(&stored), &|| {
            context.cancel.is_cancelled()
        }) {
        Ok(saved) => match saved.into_iter().next() {
            Some(reference) => reference,
            None => {
                return Ok(ToolResult::error(
                    "cannot store image: prepared image batch was empty",
                ));
            }
        },
        Err(error) => return Ok(ToolResult::error(format!("cannot store image: {error}"))),
    };
    context.observe(
        &path,
        crate::core::observation::Observation::Present(crate::core::observation::version_of(
            &format!("{data_len}:{width}x{height}"),
        )),
    );
    let display_path = path.display().to_string();
    let logged = crate::llm::ImageContentRef::from_image_ref(&reference);
    let mut image_obj = json!({
        "attachmentId": logged.id(),
        "mediaType": reference.media_type,
        "bytes": reference.bytes,
        "width": width,
        "height": height,
    });
    if let Some(name) = logged.name() {
        image_obj["name"] = json!(name);
    }
    if let Some(dimensions) = logged.original_dimensions() {
        image_obj["originalDimensions"] = json!({
            "width": dimensions.width,
            "height": dimensions.height,
        });
    }
    let value = json!({
        "path": display_path,
        "image": image_obj,
    });
    let text_envelope = format!(
        "<path>{display_path}</path>\n<type>image</type>\n<content>\n{} image, {width}x{height} px, {} bytes\n</content>",
        reference.media_type, reference.bytes
    );
    Ok(ToolResult {
        content: vec![
            crate::llm::ContentBlock::Text {
                text: text_envelope,
            },
            crate::llm::ContentBlock::Image { attachment: logged },
        ],
        value: Some(crate::core::tools::ToolValue::Json(value)),
        is_error: false,
        error: None,
        meta: None,
    })
}

fn str_replace_editor_tool(workspace: PathBuf) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args, context| {
        let workspace = workspace.clone();
        Box::pin(async move { str_replace_editor(&args, &workspace, &context).await })
    });
    ToolDefinition::new(
        "str_replace_editor",
        "View, create, insert into, or replace exact text in files. Replacements must match exactly one occurrence.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["command", "path"],
            "properties": {
                "command": {"type": "string", "enum": ["view", "create", "str_replace", "insert"]},
                "path": {"type": "string", "description": "File or directory path, absolute or workspace-relative."},
                "file_text": {"type": ["string", "null"], "description": "Content for create."},
                "insert_line": {"type": ["integer", "null"], "description": "Insert after this zero-based line number."},
                "new_str": {"type": ["string", "null"], "description": "Replacement or inserted text."},
                "old_str": {"type": ["string", "null"], "description": "Exact text to replace."},
                "view_range": {"type": ["array", "null"], "items": {"type": "integer"}, "description": "One-based [start, end], or [start, -1]."}
            }
        }),
        execute,
    )
    .with_call_kind(crate::core::presentation::CallKind::Edit)
}

async fn str_replace_editor(
    args: &Value,
    workspace: &Path,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let command = args.get("command").and_then(Value::as_str);
    let Some(command) = command else {
        return Ok(ToolResult::error("`command` is required"));
    };
    let raw_path = args.get("path").and_then(Value::as_str).unwrap_or_default();
    let path_args = json!({"file_path": raw_path});
    let root = crate::e2b::tool_io::execution_path(context.workspace_root(workspace));
    let path = match crate::fs::file_tools::resolve_in_world(
        &path_args,
        &root,
        &crate::e2b::tool_io::execution_path(context.path_base(&root)),
        context.allows_outside_workspace(),
    )
    .await
    {
        Ok(path) => path,
        Err(error) => return Ok(ToolResult::error(error)),
    };
    match command {
        "view" => view(&path, args, context).await,
        "create" => create(&path, args, context).await,
        "str_replace" => replace(&path, args, context).await,
        "insert" => insert(&path, args, context).await,
        _ => Ok(ToolResult::error(
            "`command` must be one of view, create, str_replace, insert",
        )),
    }
}

async fn view(
    path: &Path,
    args: &Value,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let is_dir = match crate::e2b::tool_io::metadata_is_dir(path).await {
        Ok(is_dir) => is_dir,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot view `{}`: {error}",
                path.display()
            )));
        }
    };
    if is_dir {
        let listed = match crate::e2b::tool_io::list_dir(path).await {
            Ok(entries) => entries,
            Err(error) => {
                return Ok(ToolResult::error(format!(
                    "cannot list `{}`: {error}",
                    path.display()
                )));
            }
        };
        let mut names: Vec<String> = listed
            .into_iter()
            .filter(|name| {
                !name.starts_with('.') && name != "node_modules" && name != "__pycache__"
            })
            .collect();
        names.sort();
        return Ok(ToolResult::text(format!(
            "{}\n{}",
            path.display(),
            names.join("\n")
        )));
    }
    let content = match crate::e2b::tool_io::read_to_string(path).await {
        Ok(content) => content,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot view `{}`: {error}",
                path.display()
            )));
        }
    };
    context.observe(
        path,
        crate::core::observation::Observation::Present(crate::core::observation::version_of(
            &content,
        )),
    );
    let lines: Vec<&str> = content.lines().collect();
    let (start, end) = view_bounds(args, lines.len())?;
    let mut output = format!(
        "Here's the content of {} with line numbers:\n",
        path.display()
    );
    for (index, line) in lines[start..end].iter().enumerate() {
        let _ = writeln!(output, "{:>6}  {line}", start + index + 1);
    }
    if output.len() > MAX_VIEW_CHARS {
        let end = output
            .char_indices()
            .map(|(index, _)| index)
            .take_while(|index| *index <= MAX_VIEW_CHARS)
            .last()
            .unwrap_or(0);
        output.truncate(end);
    }
    Ok(ToolResult::text(output))
}

fn view_bounds(
    args: &Value,
    length: usize,
) -> Result<(usize, usize), crate::core::tools::ToolError> {
    let Some(range) = args.get("view_range").and_then(Value::as_array) else {
        return Ok((0, length));
    };
    if range.len() != 2 {
        return Err(crate::core::tools::ToolError::InvalidArguments {
            tool: "str_replace_editor".to_owned(),
            message: "view_range must contain exactly two integers".to_owned(),
        });
    }
    let start = range[0].as_i64().unwrap_or(0);
    let end = range[1].as_i64().unwrap_or(0);
    if start < 1 || (end != -1 && end < start) {
        return Err(crate::core::tools::ToolError::InvalidArguments {
            tool: "str_replace_editor".to_owned(),
            message: "view_range must be [start_line, end_line] with one-based lines".to_owned(),
        });
    }
    let first = usize::try_from(start - 1).unwrap_or(usize::MAX).min(length);
    let last = if end == -1 {
        length
    } else {
        usize::try_from(end).unwrap_or(length).min(length)
    };
    Ok((first, last.max(first)))
}

async fn create(
    path: &Path,
    args: &Value,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    if let Some(reason) = context.refuses_writes() {
        return Ok(ToolResult::error(reason));
    }
    if crate::e2b::tool_io::exists(path).await {
        return Ok(ToolResult::error(format!(
            "file already exists: `{}`",
            path.display()
        )));
    }
    let content = args
        .get("file_text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Err(reason) = context.filesystem_intent("write", path).await {
        return Ok(ToolResult::error(reason));
    }
    if let Err(error) = crate::e2b::tool_io::write_text(path, content).await {
        return Ok(ToolResult::error(format!(
            "cannot create `{}`: {error}",
            path.display()
        )));
    }
    context.observe(
        path,
        crate::core::observation::Observation::Present(crate::core::observation::version_of(
            content,
        )),
    );
    Ok(ToolResult::text(format!(
        "New file created successfully at: {}",
        path.display()
    )))
}

async fn replace(
    path: &Path,
    args: &Value,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    mutate(path, context, |content| {
        let old = args
            .get("old_str")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let new = args
            .get("new_str")
            .and_then(Value::as_str)
            .unwrap_or_default();
        crate::fs::str_replace_editor::apply(
            content,
            &[crate::fs::str_replace_editor::Replacement::unique(old, new)],
        )
        .map_err(|error| error.describe(content))
    })
    .await
}

async fn insert(
    path: &Path,
    args: &Value,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let Some(line) = args.get("insert_line").and_then(Value::as_i64) else {
        return Ok(ToolResult::error("`insert_line` is required for insert"));
    };
    if line < 0 {
        return Ok(ToolResult::error("`insert_line` must be non-negative"));
    }
    let new = args
        .get("new_str")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    mutate(path, context, move |content| {
        let lines: Vec<&str> = content.split('\n').collect();
        let index = usize::try_from(line).unwrap_or(usize::MAX);
        if index > lines.len() {
            return Err(format!(
                "`insert_line` must be between 0 and {}",
                lines.len()
            ));
        }
        let mut result = lines[..index].join("\n");
        if index > 0 || !result.is_empty() {
            result.push('\n');
        }
        result.push_str(&new);
        if index < lines.len() {
            result.push('\n');
            result.push_str(&lines[index..].join("\n"));
        }
        Ok(result)
    })
    .await
}

async fn mutate(
    path: &Path,
    context: &ToolRunContext,
    transform: impl FnOnce(&str) -> Result<String, String>,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    if let Some(reason) = context.refuses_writes() {
        return Ok(ToolResult::error(reason));
    }
    let content = match crate::e2b::tool_io::read_to_string(path).await {
        Ok(content) => content,
        Err(error) => {
            return Ok(ToolResult::error(format!(
                "cannot read `{}`: {error}",
                path.display()
            )));
        }
    };
    if let Err(reason) = context.filesystem_intent("edit", path).await {
        return Ok(ToolResult::error(reason));
    }
    if let Err(conflict) = context.check_write(path) {
        return Ok(ToolResult::error(format!(
            "refusing to edit `{}`: {}",
            path.display(),
            conflict.describe()
        )));
    }
    let changed = match transform(&content) {
        Ok(changed) => changed,
        Err(error) => return Ok(ToolResult::error(format!("`{}`: {error}", path.display()))),
    };
    if let Err(error) = crate::e2b::tool_io::write_text(path, &changed).await {
        return Ok(ToolResult::error(format!(
            "cannot write `{}`: {error}",
            path.display()
        )));
    }
    context.observe(
        path,
        crate::core::observation::Observation::Present(crate::core::observation::version_of(
            &changed,
        )),
    );
    Ok(ToolResult::text(format!(
        "The file {} has been edited successfully.",
        path.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_workspace(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("girder-model-tools-{name}-{}", std::process::id()))
    }

    #[test]
    fn schemas_expose_both_upstream_tool_names() {
        let tools = ToolRegistry::new();
        let images = Arc::new(FileStore::open(test_workspace("images")).expect("image store"));
        register_model_tools(&tools, test_workspace("workspace"), images);
        assert!(tools.get("read_image").is_some());
        assert!(tools.get("str_replace_editor").is_some());
    }

    #[tokio::test]
    async fn editor_replaces_one_exact_match() {
        let workspace = test_workspace("replace");
        tokio::fs::create_dir_all(&workspace)
            .await
            .expect("workspace");
        let path = workspace.join("sample.txt");
        tokio::fs::write(&path, "before\n").await.expect("source");
        let tools = ToolRegistry::new();
        let images =
            Arc::new(FileStore::open(test_workspace("replace-images")).expect("image store"));
        register_model_tools(&tools, workspace.clone(), images);
        let result = (tools.get("str_replace_editor").expect("editor").execute)(
            json!({
                "command": "str_replace",
                "path": "sample.txt",
                "old_str": "before",
                "new_str": "after"
            }),
            ToolRunContext::default().in_workspace(workspace.clone()),
        )
        .await
        .expect("tool body");
        assert!(!result.is_error);
        assert_eq!(
            tokio::fs::read_to_string(path).await.expect("output"),
            "after\n"
        );
        let _ = tokio::fs::remove_dir_all(workspace).await;
    }
}
