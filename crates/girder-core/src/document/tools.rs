//! Model-facing Office tools.
//!
//! Tools stay hidden until the `office` skill loads. A missing kit fails as `OFFICE_UNAVAILABLE`.
//! System LibreOffice is not a substitute. Reads use filesystem authority: resolve, stat, read one
//! byte, then refuse a source that changed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Value, json};

use crate::attachment::{DecodedImage, FileStore};
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext};
use crate::llm::ContentBlock;

use super::office_engine::EngineError;
use super::office_kit::OfficeHost;
use super::skill::OFFICE_SKILL;

const OFFICE_TOOL_NAMES: [&str; 3] = ["office_render", "office_convert", "office_recalculate"];

/// Process-wide Office tool services.
struct OfficeRuntime {
    activated: Mutex<HashSet<String>>,
}

fn runtime() -> &'static OfficeRuntime {
    static RUNTIME: OnceLock<OfficeRuntime> = OnceLock::new();
    RUNTIME.get_or_init(|| OfficeRuntime {
        activated: Mutex::new(HashSet::new()),
    })
}

static IMAGE_STORE: OnceLock<Mutex<Option<Arc<FileStore>>>> = OnceLock::new();
static IMAGE_LIMITS: OnceLock<Mutex<crate::attachment::Limits>> = OnceLock::new();

const TOOL_MAX_IMAGES: u64 = 20;
const TOOL_MAX_IMAGE_PIXELS: u64 = 8_388_608;
const TOOL_MAX_IMAGE_DIMENSION: u64 = 8192;
const TOOL_MAX_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

fn image_store() -> Option<Arc<FileStore>> {
    IMAGE_STORE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn set_image_store(store: Option<Arc<FileStore>>) {
    *IMAGE_STORE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = store;
}

fn image_limits() -> crate::attachment::Limits {
    IMAGE_LIMITS
        .get_or_init(|| Mutex::new(crate::attachment::Limits::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn set_image_limits(limits: crate::attachment::Limits) {
    *IMAGE_LIMITS
        .get_or_init(|| Mutex::new(crate::attachment::Limits::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = limits;
}

/// Render bounds after taking the tighter of tool config and attachment limits.
#[must_use]
pub fn render_image_limits() -> (u64, u64, u64, u64, u64) {
    let limits = image_limits();
    (
        TOOL_MAX_IMAGES.min(limits.max_images as u64),
        TOOL_MAX_IMAGE_PIXELS.min(limits.max_image_pixels),
        TOOL_MAX_IMAGE_DIMENSION.min(limits.max_image_dimension),
        TOOL_MAX_IMAGE_BYTES.min(limits.max_batch_bytes),
        limits.max_image_bytes,
    )
}

/// Overrides attachment limits used by `office_render` tests.
pub fn set_test_image_limits(limits: Option<crate::attachment::Limits>) {
    set_image_limits(limits.unwrap_or_default());
}

/// Marks `agent_id` as having loaded an Office activation skill.
pub fn mark_activated(agent_id: &str) {
    runtime()
        .activated
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(agent_id.to_owned());
}

/// Whether Office tools are admitted for `agent_id`.
#[must_use]
pub fn is_activated(agent_id: &str) -> bool {
    runtime()
        .activated
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(agent_id)
}

/// Drops the in-memory Office mark for `agent_id`.
pub fn clear_activation(agent_id: &str) {
    runtime()
        .activated
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(agent_id);
}

/// Whether `name` is one of the three Office tools.
#[must_use]
pub fn is_office_tool(name: &str) -> bool {
    OFFICE_TOOL_NAMES.contains(&name)
}

/// Refreshes activation from a session log: successful `skill` loads and request-header tools.
pub async fn refresh_activation(agent_id: &str, session: &dyn crate::session::Session) {
    let Ok(events) = session.replay().await else {
        return;
    };
    // Native request headers retain office declarations across resume and fork. PTC headers
    // contain only `run_code`; after losing the in-memory mark, a PTC agent must load an
    // Office skill again. Scanning historical skill results would re-activate PTC.
    if header_is_ptc(&events) {
        return;
    }
    if header_lists_office_tools(&events) || session_loaded_office_skill(&events) {
        mark_activated(agent_id);
    }
}

/// Records a successful `skill` load.
pub fn note_skill_result(agent_id: &str, name: &str, arguments: &str, is_error: bool) {
    if is_error || name != "skill" {
        return;
    }
    let Ok(args) = serde_json::from_str::<Value>(arguments) else {
        return;
    };
    if args.get("name").and_then(Value::as_str) == Some(OFFICE_SKILL) {
        mark_activated(agent_id);
    }
}

fn header_lists_office_tools(events: &[crate::session::SessionEvent]) -> bool {
    crate::llm::request_header::request_header_of(events)
        .and_then(|header| header.tools)
        .is_some_and(|tools| {
            tools
                .iter()
                .any(|tool| OFFICE_TOOL_NAMES.contains(&tool.name.as_str()))
        })
}

fn header_is_ptc(events: &[crate::session::SessionEvent]) -> bool {
    crate::llm::request_header::request_header_of(events)
        .and_then(|header| header.tools)
        .is_some_and(|tools| {
            tools.iter().any(|tool| tool.name == "run_code")
                && !tools
                    .iter()
                    .any(|tool| OFFICE_TOOL_NAMES.contains(&tool.name.as_str()))
        })
}

fn session_loaded_office_skill(events: &[crate::session::SessionEvent]) -> bool {
    let mut skill_calls = HashSet::new();
    for event in events {
        match event {
            crate::session::SessionEvent::ToolCall {
                id,
                name,
                arguments,
            } if name == "skill" => {
                if serde_json::from_str::<Value>(arguments)
                    .ok()
                    .and_then(|args| args.get("name").and_then(Value::as_str).map(str::to_owned))
                    .as_deref()
                    == Some(OFFICE_SKILL)
                {
                    skill_calls.insert(id.as_str().to_owned());
                }
            }
            crate::session::SessionEvent::ToolResult { id, is_error, .. }
                if !*is_error && skill_calls.contains(id.as_str()) =>
            {
                return true;
            }
            crate::session::SessionEvent::UserMessage { message } => {
                let encoded = serde_json::to_value(&message.source).unwrap_or(Value::Null);
                if encoded.get("kind").and_then(Value::as_str) == Some("skill-invocation")
                    && encoded.get("name").and_then(Value::as_str) == Some(OFFICE_SKILL)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Registers the three stable upstream Office tools, hidden until the `office` skill loads.
pub fn register_office_tools(tools: &ToolRegistry) {
    register_office_tools_with_images(tools, None);
}

/// Registers Office tools and the attachment store used by `office_render`.
pub fn register_office_tools_with_images(tools: &ToolRegistry, images: Option<Arc<FileStore>>) {
    set_image_store(images);
    set_image_limits(crate::attachment::Limits::default());
    tools.register(office_render());
    tools.register(office_convert());
    tools.register(office_recalculate());
    let activated =
        |probe: &crate::core::tools::ToolExecution| is_activated(probe.agent_id.as_str());
    tools.set_activation("office_render", Arc::new(activated));
    tools.set_activation("office_convert", Arc::new(activated));
    tools.set_activation("office_recalculate", Arc::new(activated));
}

fn office_render() -> ToolDefinition {
    office_tool(
        "office_render",
        "Render document pages, slides, or worksheet areas as images you can view.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, odp, or pdf; not modified."
                },
                "pages": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "description": "Distinct one-based pages or slides; omit for all. Spreadsheets use sheet and range instead."
                },
                "sheet": {"type": "string", "description": "Exact worksheet name; omit to render every visible sheet."},
                "range": {"type": "string", "description": "A1 range, such as A1:H40; requires sheet. Omit for the used area."},
                "dpi": {"type": "integer", "description": "Resolution from 24 to 600; default 144."}
            }
        }),
        render_output_schema(),
        crate::core::presentation::CallKind::Read,
        true,
    )
}

fn office_convert() -> ToolDefinition {
    office_tool(
        "office_convert",
        "Convert a document to another format. Return a temporary file to copy to its destination with the shell.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input", "format"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, or odp; not modified."
                },
                "format": {
                    "type": "string",
                    "enum": ["pdf", "docx", "odt", "txt", "xlsx", "ods", "csv", "pptx", "odp"],
                    "description": "Word: pdf, docx, odt, txt. Excel: pdf, xlsx, ods, csv. PowerPoint: pdf, pptx, odp."
                },
                "sheet": {"type": "string", "description": "Exact worksheet name for CSV only; required when the workbook has several sheets."}
            }
        }),
        file_output_schema(
            "convert",
            &[
                "pdf", "docx", "odt", "txt", "xlsx", "ods", "csv", "pptx", "odp",
            ],
        ),
        crate::core::presentation::CallKind::Other,
        false,
    )
}

fn office_recalculate() -> ToolDefinition {
    office_tool(
        "office_recalculate",
        "Recalculate spreadsheet formulas. Return a temporary workbook to copy to its destination with the shell.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input", "format"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to an xls, xlsx, or ods workbook; not modified."
                },
                "format": {
                    "type": "string",
                    "enum": ["xlsx", "ods"],
                    "description": "Output workbook format."
                }
            }
        }),
        file_output_schema("recalculate", &["xlsx", "ods"]),
        crate::core::presentation::CallKind::Other,
        false,
    )
}

fn image_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "page": {"type": "integer"},
            "sheet": {"type": "string"},
            "range": {"type": "string"},
            "attachmentId": {"type": "string"},
            "mediaType": {"type": "string", "enum": ["image/png", "image/jpeg", "image/webp"]},
            "bytes": {"type": "integer"},
            "width": {"type": "integer"},
            "height": {"type": "integer"},
            "originalDimensions": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "width": {"type": "integer"},
                    "height": {"type": "integer"}
                },
                "required": ["width", "height"]
            }
        },
        "required": ["attachmentId", "mediaType", "bytes", "width", "height"]
    })
}

fn render_output_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["operation", "path", "pageCount", "dpi", "images", "missingFonts"],
        "properties": {
            "operation": {"type": "string", "const": "render"},
            "path": {"type": "string"},
            "pageCount": {"type": "integer"},
            "dpi": {"type": "integer"},
            "images": {"type": "array", "items": image_schema()},
            "missingFonts": {"type": "array", "items": {"type": "string"}}
        }
    })
}

fn file_output_schema(operation: &str, formats: &[&str]) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["operation", "path", "file", "format", "bytes", "missingFonts"],
        "properties": {
            "operation": {"type": "string", "const": operation},
            "path": {"type": "string"},
            "file": {"type": "string"},
            "format": {"type": "string", "enum": formats},
            "bytes": {"type": "integer"},
            "pageCount": {"type": "integer"},
            "missingFonts": {"type": "array", "items": {"type": "string"}}
        }
    })
}

fn office_tool(
    name: &'static str,
    description: &'static str,
    parameters: Value,
    output_schema: Value,
    kind: crate::core::presentation::CallKind,
    concurrency_safe: bool,
) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args: Value, context| {
        Box::pin(async move { execute_office(name, args, context).await })
    });
    let present_name = name;
    let tool = ToolDefinition::new(name, description, parameters, execute)
        .with_call_kind(kind)
        .with_output_schema(output_schema)
        .with_present_call(Arc::new(move |args| present_call_card(present_name, args)));
    if concurrency_safe {
        tool.concurrency_safe()
    } else {
        tool
    }
}

async fn execute_office(
    name: &'static str,
    args: Value,
    context: ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    if context.cancel.is_cancelled() {
        return Ok(coded(
            "AbortError",
            "TOOL_ABORTED",
            format!("cannot {} : cancelled", operation_verb(name)),
        ));
    }
    if let Some(session) = &context.session {
        refresh_activation(context.execution.agent_id.as_str(), session.as_ref()).await;
    }
    if let Err(result) = check_parameter_names(name, &args) {
        return Ok(result);
    }
    let input = match required_string(&args, "input") {
        Ok(input) => input,
        Err(message) => return Ok(invalid_args(message)),
    };
    if let Err(result) = check_arguments(name, input, &args) {
        return Ok(result);
    }
    if name == "office_render"
        && let Some(refusal) = render_route_refusal(&context, input)
    {
        return Ok(refusal);
    }
    let source = match authorize_input(name, input, &context).await {
        Ok(source) => source,
        Err(result) => return Ok(result),
    };
    if name != "office_render" && remote_workspace(&context) {
        return Ok(coded(
            "OfficeToolError",
            "OFFICE_UNSUPPORTED_REMOTE_WORKSPACE",
            format!(
                "cannot {} \"{}\": converted files are not available when the workspace is on a remote host",
                operation_verb(name),
                source.display
            ),
        ));
    }
    let cancel = context.cancel.clone();
    let args_owned = args.clone();
    let max_bytes = OfficeHost::shared().limits().max_input_bytes;
    let (source_path, version, temp_copy) =
        match materialize_office_source(&source, max_bytes).await {
            Ok(ready) => ready,
            Err(result) => return Ok(result),
        };
    let bytes = source.bytes;
    let session_id = output_owner(&context);
    let outcome = tokio::task::spawn_blocking(move || {
        dispatch(
            name,
            &source_path,
            &version,
            bytes,
            max_bytes,
            &args_owned,
            &cancel,
            &session_id,
        )
    })
    .await
    .unwrap_or_else(|_| {
        Err(EngineError {
            code: "failed",
            message: "the Office kit task was cancelled".to_owned(),
        })
    });
    if let Some(temp) = temp_copy {
        let _ = std::fs::remove_file(&temp);
        if let Some(parent) = temp.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
    match outcome {
        Ok(value) => {
            if source_changed_after(&source).await {
                return Ok(coded(
                    "OfficeToolError",
                    "OFFICE_SOURCE_CHANGED",
                    format!(
                        "cannot {} \"{}\": The source changed.",
                        operation_verb(name),
                        source.display
                    ),
                ));
            }
            if name == "office_render" {
                present_render(&source.display, value, &context).await
            } else {
                Ok(present_file(name, &source.display, &args, value))
            }
        }
        Err(error) => Ok(office_failure(name, &source.display, &error)),
    }
}

struct AuthorizedInput {
    path: PathBuf,
    display: String,
    version: String,
    bytes: Option<u64>,
    remote: bool,
}

async fn authorize_input(
    name: &str,
    input: &str,
    context: &ToolRunContext,
) -> Result<AuthorizedInput, ToolResult> {
    if crate::e2b::host::current_world_blocking().is_some() {
        return authorize_e2b_input(name, input, context).await;
    }
    let root = context
        .workspace
        .clone()
        .or_else(|| context.cwd.clone())
        .unwrap_or_else(|| PathBuf::from("."));
    let path = resolve_input(input, context, &root).map_err(invalid_args)?;
    let meta = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|error| fs_access_error(input, &error))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(coded(
            "FsError",
            "FS_NOT_REGULAR_FILE",
            format!("cannot read \"{}\": not a regular file", path.display()),
        ));
    }
    let version = file_version(&meta);
    let mut file = tokio::fs::File::open(&path)
        .await
        .map_err(|error| fs_access_error(input, &error))?;
    let mut first = [0u8; 1];
    use tokio::io::AsyncReadExt;
    file.read(&mut first)
        .await
        .map_err(|error| fs_access_error(input, &error))?;
    let after = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(|error| fs_access_error(input, &error))?;
    if after.file_type().is_symlink()
        || !after.file_type().is_file()
        || file_version(&after) != version
    {
        return Err(coded(
            "OfficeToolError",
            "OFFICE_SOURCE_CHANGED",
            format!(
                "cannot {} \"{}\": The source changed.",
                operation_verb(name),
                path.display()
            ),
        ));
    }
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|error| fs_access_error(input, &error))?;
    Ok(AuthorizedInput {
        display: process_path(&canonical),
        path: canonical,
        version,
        bytes: Some(after.len()),
        remote: false,
    })
}

async fn authorize_e2b_input(
    name: &str,
    input: &str,
    context: &ToolRunContext,
) -> Result<AuthorizedInput, ToolResult> {
    let Some(world) = crate::e2b::host::current_world_blocking() else {
        return Err(coded(
            "FsError",
            "FS_NOT_FOUND",
            format!("cannot read \"{input}\": not found"),
        ));
    };
    let cwd = context
        .cwd
        .clone()
        .or_else(|| context.workspace.clone())
        .unwrap_or_else(|| world.cwd_path());
    let display = world
        .mount
        .fs
        .resolve_display(input, Some(&cwd.to_string_lossy()))
        .map_err(|_| {
            coded(
                "FsError",
                "FS_NOT_FOUND",
                format!("cannot read \"{input}\": not found"),
            )
        })?;
    if !context.allows_outside_workspace() {
        let root = context
            .workspace
            .clone()
            .unwrap_or_else(|| world.cwd_path());
        if !display.starts_with(root.to_string_lossy().as_ref()) {
            return Err(invalid_args(format!(
                "`input` = `{input}` is outside the workspace"
            )));
        }
    }
    let listed = world.mount.fs.lstat(&display, None).await.map_err(|_| {
        coded(
            "FsError",
            "FS_NOT_FOUND",
            format!("cannot read \"{input}\": not found"),
        )
    })?;
    let Some(info) = listed else {
        return Err(coded(
            "FsError",
            "FS_NOT_FOUND",
            format!("cannot read \"{input}\": not found"),
        ));
    };
    if info.file_type != crate::fs::FsType::File {
        return Err(coded(
            "FsError",
            "FS_NOT_REGULAR_FILE",
            format!("cannot read \"{display}\": not a regular file"),
        ));
    }
    let target = world
        .mount
        .fs
        .resolve_target(&display, None)
        .await
        .map_err(|_| {
            coded(
                "FsError",
                "FS_NOT_FOUND",
                format!("cannot read \"{input}\": not found"),
            )
        })?;
    let process = crate::e2b::E2BFileSystem::process_path(&target).to_owned();
    world
        .mount
        .fs
        .read_byte_range(&target, 0, 1, Some(&context.cancel))
        .await
        .map_err(|_| {
            coded(
                "FsError",
                "FS_NOT_FOUND",
                format!("cannot read \"{input}\": not found"),
            )
        })?;
    let after = world.mount.fs.lstat(&process, None).await.ok().flatten();
    if after.as_ref().is_none_or(|current| {
        current.file_type != crate::fs::FsType::File || current.version != info.version
    }) {
        return Err(coded(
            "OfficeToolError",
            "OFFICE_SOURCE_CHANGED",
            format!(
                "cannot {} \"{}\": The source changed.",
                operation_verb(name),
                process
            ),
        ));
    }
    Ok(AuthorizedInput {
        path: PathBuf::from(&process),
        display: process,
        version: info.version.0,
        bytes: Some(info.size),
        remote: true,
    })
}

async fn materialize_office_source(
    source: &AuthorizedInput,
    max_bytes: u64,
) -> Result<(PathBuf, String, Option<PathBuf>), ToolResult> {
    if !source.remote {
        return Ok((source.path.clone(), source.version.clone(), None));
    }
    let Some(world) = crate::e2b::host::current_world_blocking() else {
        return Err(coded(
            "FsError",
            "FS_NOT_FOUND",
            format!("cannot read \"{}\": not found", source.display),
        ));
    };
    let target = world
        .mount
        .fs
        .resolve_target(&source.display, None)
        .await
        .map_err(|_| {
            coded(
                "FsError",
                "FS_NOT_FOUND",
                format!("cannot read \"{}\": not found", source.display),
            )
        })?;
    let bytes = world
        .mount
        .fs
        .read_bytes_limited(&target, max_bytes, None)
        .await
        .map_err(|error| {
            coded(
                "FsError",
                "FS_NOT_FOUND",
                format!("cannot read \"{}\": {error}", source.display),
            )
        })?;
    let dir = std::env::temp_dir().join(format!(
        "girder-e2b-office-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).map_err(|error| {
        coded(
            "OfficeToolError",
            "OFFICE_UNAVAILABLE",
            format!("cannot stage remote office source: {error}"),
        )
    })?;
    let name = source
        .path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from("source.bin"));
    let staged = dir.join(name);
    std::fs::write(&staged, &bytes).map_err(|error| {
        coded(
            "OfficeToolError",
            "OFFICE_UNAVAILABLE",
            format!("cannot stage remote office source: {error}"),
        )
    })?;
    let version = std::fs::symlink_metadata(&staged)
        .map(|meta| file_version(&meta))
        .unwrap_or_else(|_| source.version.clone());
    Ok((staged.clone(), version, Some(staged)))
}

async fn source_changed_after(source: &AuthorizedInput) -> bool {
    if source.remote {
        let Some(world) = crate::e2b::host::current_world_blocking() else {
            return true;
        };
        return match world.mount.fs.lstat(&source.display, None).await {
            Ok(Some(info)) => {
                info.file_type != crate::fs::FsType::File || info.version.0 != source.version
            }
            _ => true,
        };
    }
    let after = std::fs::symlink_metadata(&source.path).ok();
    let canonical = std::fs::canonicalize(&source.path)
        .ok()
        .map(|path| process_path(&path));
    after.as_ref().is_none_or(|meta| {
        meta.file_type().is_symlink() || !meta.is_file() || file_version(meta) != source.version
    }) || canonical.as_deref() != Some(source.display.as_str())
}

fn process_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn fs_access_error(input: &str, error: &std::io::Error) -> ToolResult {
    if error.kind() == std::io::ErrorKind::PermissionDenied {
        return coded(
            "FsError",
            "FS_PERMISSION_DENIED",
            format!("cannot read \"{input}\": permission denied"),
        );
    }
    coded(
        "FsError",
        "FS_NOT_FOUND",
        format!("cannot read \"{input}\": not found"),
    )
}

fn dispatch(
    name: &str,
    source: &Path,
    version: &str,
    bytes: Option<u64>,
    max_bytes: u64,
    args: &Value,
    cancel: &tokio_util::sync::CancellationToken,
    owner: &str,
) -> Result<Value, EngineError> {
    let host = OfficeHost::shared();
    let extension = extension_of(&source.to_string_lossy());
    let alias = super::office_queue::source_alias(
        owner,
        &source.display().to_string(),
        version,
        &extension,
        args,
    );
    if name == "office_render" {
        let (max_images, max_pixels, max_dimension, max_image_bytes, _) = render_image_limits();
        let mut operation = json!({
            "kind": "images",
            "extension": extension,
            "maxImages": max_images,
            "maxPixels": max_pixels,
            "maxDimension": max_dimension,
            "maxBytes": max_image_bytes,
        });
        for key in ["pages", "sheet", "range", "dpi"] {
            if let Some(value) = args.get(key) {
                operation[key] = value.clone();
            }
        }
        let source_path = source.to_path_buf();
        let expected = version.to_owned();
        let output = host.render_images(
            &alias,
            &extension,
            version,
            operation,
            bytes,
            cancel,
            move || read_authorized_source(&source_path, &expected, max_bytes),
        )?;
        return Ok(output.meta);
    }
    let format = args.get("format").and_then(Value::as_str).unwrap_or("pdf");
    let mut operation = json!({
        "kind": if name == "office_recalculate" { "recalculate" } else { "convert" },
        "extension": extension,
        "format": format,
    });
    if let Some(sheet) = args.get("sheet") {
        operation["sheet"] = sheet.clone();
    }
    let source_path = source.to_path_buf();
    let expected = version.to_owned();
    let output = host.convert_file(
        &alias,
        &extension,
        version,
        operation,
        bytes,
        cancel,
        move || read_authorized_source(&source_path, &expected, max_bytes),
    )?;
    let stem = source
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("output");
    let saved = host
        .outputs()
        .save(owner, &format!("{stem}.{format}"), &output.payload)?;
    let mut value = json!({
        "operation": if name == "office_recalculate" { "recalculate" } else { "convert" },
        "path": source.display().to_string(),
        "file": saved.display().to_string(),
        "format": format,
        "bytes": output.payload.len(),
        "missingFonts": output.meta.get("missingFonts").cloned().unwrap_or_else(|| json!([])),
    });
    if let Some(page_count) = output.meta.get("pageCount").cloned()
        && !page_count.is_null()
    {
        value["pageCount"] = page_count;
    }
    Ok(value)
}

async fn present_render(
    path: &str,
    value: Value,
    context: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let Some(store) = image_store() else {
        return Ok(coded(
            "ToolContextUnavailableError",
            "TOOL_CONTEXT_UNAVAILABLE",
            format!("cannot render \"{path}\": no attachment service is mounted"),
        ));
    };
    let images = value
        .get("images")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut decoded = Vec::new();
    for (index, image) in images.iter().enumerate() {
        let png_b64 = image.get("png").and_then(Value::as_str).unwrap_or("");
        let png = decode_base64(png_b64).unwrap_or_default();
        let width = image.get("width").and_then(Value::as_u64).unwrap_or(0);
        let height = image.get("height").and_then(Value::as_u64).unwrap_or(0);
        decoded.push(DecodedImage {
            data: png,
            media_type: "image/png".to_owned(),
            name: Some(format!(
                "{}-{}.png",
                Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("page"),
                index + 1
            )),
            width: Some(width),
            height: Some(height),
            original_width: None,
            original_height: None,
        });
    }
    let (_, _, _, _, max_image_bytes) = render_image_limits();
    if decoded
        .iter()
        .any(|image| image.data.len() as u64 > max_image_bytes)
    {
        return Ok(coded(
            "OfficeToolError",
            "OFFICE_OUTPUT_TOO_LARGE",
            format!(
                "cannot render \"{path}\": an image exceeds the {max_image_bytes}-byte image limit; select a smaller range or a lower dpi"
            ),
        ));
    }
    let saved = store
        .save_prepared_images_with_cancel(&decoded, &|| context.cancel.is_cancelled())
        .map_err(|error| crate::core::tools::ToolError::Failed {
            tool: "office_render".to_owned(),
            message: error.to_string(),
        })?;
    let page_count = value.get("pageCount").and_then(Value::as_u64).unwrap_or(0);
    let dpi = value.get("dpi").and_then(Value::as_u64).unwrap_or(144);
    let missing = value
        .get("missingFonts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let fonts = missing
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let fonts_line = if fonts.is_empty() {
        String::new()
    } else {
        format!("\nFonts not installed and substituted: {fonts}.")
    };
    let mut content = vec![ContentBlock::Text {
        text: format!(
            "Rendered {} image{} of {path} ({page_count} in the document) at {dpi} DPI.{fonts_line}",
            saved.len(),
            if saved.len() == 1 { "" } else { "s" }
        ),
    }];
    let mut canonical_images = Vec::new();
    for (index, reference) in saved.iter().enumerate() {
        let image = images.get(index);
        let width = reference.width.unwrap_or(0);
        let height = reference.height.unwrap_or(0);
        let place = if let Some(page) = image
            .and_then(|image| image.get("page"))
            .and_then(Value::as_u64)
        {
            format!("Page {page}")
        } else if let Some(sheet) = image
            .and_then(|image| image.get("sheet"))
            .and_then(Value::as_str)
        {
            match image
                .and_then(|image| image.get("range"))
                .and_then(Value::as_str)
            {
                Some(range) => format!("Sheet \"{sheet}\" {range}"),
                None => format!("Sheet \"{sheet}\""),
            }
        } else {
            "Image".to_owned()
        };
        content.push(ContentBlock::Text {
            text: format!("{place}: {width}x{height} px"),
        });
        let logged = crate::llm::ImageContentRef::from_image_ref(reference);
        content.push(ContentBlock::Image {
            attachment: logged.clone(),
        });
        let mut item = json!({
            "attachmentId": logged.id(),
            "mediaType": reference.media_type,
            "bytes": reference.bytes,
            "width": width,
            "height": height,
        });
        if let Some(page) = image.and_then(|image| image.get("page")).cloned()
            && !page.is_null()
        {
            item["page"] = page;
        }
        if let Some(sheet) = image.and_then(|image| image.get("sheet")).cloned()
            && !sheet.is_null()
        {
            item["sheet"] = sheet;
        }
        if let Some(range) = image.and_then(|image| image.get("range")).cloned()
            && !range.is_null()
        {
            item["range"] = range;
        }
        if let (Some(original_width), Some(original_height)) =
            (reference.original_width, reference.original_height)
        {
            item["originalDimensions"] = json!({
                "width": original_width,
                "height": original_height
            });
        }
        canonical_images.push(item);
    }
    let canonical = json!({
        "operation": "render",
        "path": path,
        "pageCount": page_count,
        "dpi": dpi,
        "images": canonical_images,
        "missingFonts": missing,
    });
    Ok(ToolResult {
        content,
        value: Some(crate::core::tools::ToolValue::Json(canonical)),
        is_error: false,
        error: None,
        meta: Some(json!({ "path": path })),
    })
}

fn present_file(name: &str, input: &str, args: &Value, value: Value) -> ToolResult {
    let verb = if name == "office_recalculate" {
        "Recalculated"
    } else {
        "Converted"
    };
    let format = value
        .get("format")
        .and_then(Value::as_str)
        .or_else(|| args.get("format").and_then(Value::as_str))
        .unwrap_or("");
    let file = value.get("file").and_then(Value::as_str).unwrap_or("");
    let bytes = value.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    let pages = value
        .get("pageCount")
        .and_then(Value::as_u64)
        .map(|count| format!(", {count} page{}", if count == 1 { "" } else { "s" }))
        .unwrap_or_default();
    let missing = value
        .get("missingFonts")
        .and_then(Value::as_array)
        .map(|fonts| {
            fonts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let fonts = if missing.is_empty() {
        String::new()
    } else {
        format!("\nFonts not installed and substituted: {missing}.")
    };
    let text = format!(
        "{verb} {input} to {format} ({bytes} bytes{pages}): {file}\nCopy this temporary file to its destination with the shell now; it may be deleted after a retention period or to free space, and is deleted when this conversation ends.{fonts}"
    );
    let path = value
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or(input)
        .to_owned();
    let file = file.to_owned();
    ToolResult {
        content: vec![ContentBlock::Text { text }],
        value: Some(crate::core::tools::ToolValue::Json(value)),
        is_error: false,
        error: None,
        meta: Some(json!({ "path": path, "file": file })),
    }
}

fn render_route_refusal(context: &ToolRunContext, path: &str) -> Option<ToolResult> {
    match context.accepts_images {
        Some(true) => None,
        Some(false) => Some(coded(
            "OfficeToolError",
            "MODEL_DOES_NOT_SUPPORT_IMAGES",
            format!("cannot render \"{path}\": model does not accept images"),
        )),
        None => Some(coded(
            "ToolContextUnavailableError",
            "TOOL_CONTEXT_UNAVAILABLE",
            format!("cannot render \"{path}\": the current model route could not be resolved"),
        )),
    }
}

fn present_call_card(name: &str, args: &Value) -> Value {
    let input = args.get("input").and_then(Value::as_str).unwrap_or("");
    let (title, kind) = match name {
        "office_render" => (format!("Render {input}"), "read"),
        "office_recalculate" => (format!("Recalculate {input}"), "other"),
        _ => {
            let format = args.get("format").and_then(Value::as_str).unwrap_or("");
            (format!("Convert {input} to {format}"), "other")
        }
    };
    json!({
        "card": "generic",
        "title": title,
        "kind": kind,
        "locations": [{ "path": input }],
    })
}

fn remote_workspace(context: &ToolRunContext) -> bool {
    if crate::e2b::host::current_world_blocking().is_some() {
        return true;
    }
    let Some(workspace) = context.workspace.as_ref() else {
        return false;
    };
    let spelled = workspace.to_string_lossy();
    if spelled.contains("://") {
        return true;
    }
    !crate::is_execution_world_path(spelled.as_ref())
}

fn output_owner(context: &ToolRunContext) -> String {
    super::office_kit::root_session(context.execution.agent_id.as_str())
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    let Some(value) = args.get(key).and_then(Value::as_str) else {
        return Err(format!("`{key}` is required and must be a string"));
    };
    if value.trim().is_empty() {
        return Err(format!("`{key}` must not be empty"));
    }
    Ok(value)
}

fn invalid_args(message: String) -> ToolResult {
    coded("ToolArgsError", "INVALID_ARGS", message)
}

fn read_authorized_source(
    path: &Path,
    expected_version: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), EngineError> {
    super::office_engine::read_authorized_bytes(path, expected_version, max_bytes)
}

fn check_parameter_names(name: &str, args: &Value) -> Result<(), ToolResult> {
    let declared: &[&str] = match name {
        "office_render" => &["input", "pages", "sheet", "range", "dpi"],
        "office_convert" => &["input", "format", "sheet"],
        _ => &["input", "format"],
    };
    let Some(object) = args.as_object() else {
        return Ok(());
    };
    for key in object.keys() {
        if declared.contains(&key.as_str()) {
            continue;
        }
        let owners: Vec<&str> = [
            (
                "office_render",
                &["input", "pages", "sheet", "range", "dpi"][..],
            ),
            ("office_convert", &["input", "format", "sheet"][..]),
            ("office_recalculate", &["input", "format"][..]),
        ]
        .into_iter()
        .filter(|(_, names)| names.contains(&key.as_str()))
        .map(|(tool, _)| tool)
        .collect();
        let message = if owners.is_empty() {
            format!("{name} does not accept {key}")
        } else {
            format!("{key} applies only to {}", owners.join(" or "))
        };
        return Err(invalid_args(message));
    }
    Ok(())
}

fn check_arguments(name: &'static str, input: &str, args: &Value) -> Result<(), ToolResult> {
    let family = input_family(name, input)?;
    if name == "office_render" {
        if let Some(pages_val) = args.get("pages") {
            if family == "spreadsheet" {
                return Err(invalid_args(
                    "pages does not apply to spreadsheets; select sheet and range instead"
                        .to_owned(),
                ));
            }
            let Some(pages) = pages_val.as_array() else {
                return Err(invalid_args(
                    "pages must list distinct one-based page numbers".to_owned(),
                ));
            };
            if pages.is_empty() {
                return Err(invalid_args(
                    "pages must list distinct one-based page numbers".to_owned(),
                ));
            }
            let mut seen = HashSet::with_capacity(pages.len());
            for page in pages {
                let Some(n) = page.as_i64() else {
                    return Err(invalid_args(
                        "pages must list distinct one-based page numbers".to_owned(),
                    ));
                };
                if n < 1 || !seen.insert(n) {
                    return Err(invalid_args(
                        "pages must list distinct one-based page numbers".to_owned(),
                    ));
                }
            }
        }
        if family != "spreadsheet" && args.get("sheet").is_some() {
            return Err(invalid_args(
                "sheet applies only to spreadsheets".to_owned(),
            ));
        }
        if args.get("range").is_some() && args.get("sheet").is_none() {
            return Err(invalid_args("range requires sheet".to_owned()));
        }
        if let Some(sheet) = args.get("sheet").and_then(Value::as_str)
            && sheet.trim().is_empty()
        {
            return Err(invalid_args(
                "sheet must be an exact worksheet name".to_owned(),
            ));
        }
        if let Some(dpi) = args.get("dpi") {
            let dpi = dpi.as_i64().unwrap_or(0);
            if !(24..=600).contains(&dpi) {
                return Err(invalid_args(
                    "dpi must be an integer from 24 to 600".to_owned(),
                ));
            }
        }
        return Ok(());
    }
    let format = required_string(args, "format").map_err(invalid_args)?;
    if name == "office_recalculate" {
        if format != "xlsx" && format != "ods" {
            return Err(invalid_args("format must be xlsx or ods".to_owned()));
        }
        return Ok(());
    }
    let accepted: &[&str] = match family {
        "text" => &["pdf", "docx", "odt", "txt"],
        "spreadsheet" => &["pdf", "xlsx", "ods", "csv"],
        "presentation" => &["pdf", "pptx", "odp"],
        _ => &[],
    };
    if !accepted.contains(&format) {
        return Err(invalid_args(format!(
            "cannot convert \"{input}\" to {format}: this file converts to {}",
            accepted.join(", ")
        )));
    }
    if args.get("sheet").is_some() && format != "csv" {
        return Err(invalid_args(
            "sheet applies only to CSV conversion".to_owned(),
        ));
    }
    if let Some(sheet) = args.get("sheet").and_then(Value::as_str)
        && sheet.trim().is_empty()
    {
        return Err(invalid_args(
            "sheet must be an exact worksheet name".to_owned(),
        ));
    }
    Ok(())
}

fn input_family(name: &str, path: &str) -> Result<&'static str, ToolResult> {
    let extension = extension_of(path);
    let family = match extension.as_str() {
        "doc" | "docx" | "odt" => "text",
        "xls" | "xlsx" | "ods" => "spreadsheet",
        "ppt" | "pptx" | "odp" => "presentation",
        "pdf" => "pdf",
        _ => "",
    };
    if name == "office_recalculate" {
        if family != "spreadsheet" {
            return Err(invalid_args(format!(
                "cannot recalculate \"{path}\": recalculate accepts xls, xlsx, or ods workbooks"
            )));
        }
        return Ok(family);
    }
    if family.is_empty() || (family == "pdf" && name == "office_convert") {
        let accepted = if name == "office_render" {
            "doc, docx, odt, xls, xlsx, ods, ppt, pptx, odp, or pdf"
        } else {
            "doc, docx, odt, xls, xlsx, ods, ppt, pptx, or odp"
        };
        return Err(invalid_args(format!(
            "cannot {} \"{path}\": {} accepts {accepted} files",
            operation_verb(name),
            operation_verb(name)
        )));
    }
    Ok(family)
}

fn extension_of(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.')
        .filter(|(stem, _)| !stem.is_empty())
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default()
}

fn resolve_input(
    input: &str,
    context: &ToolRunContext,
    workspace: &Path,
) -> Result<PathBuf, String> {
    let workspace = context.workspace_root(workspace);
    let base = context.path_base(workspace);
    let lexical =
        crate::workspace::path::normalize(&crate::workspace::path::resolve(Some(base), input));
    if !context.allows_outside_workspace() && !crate::workspace::path::contains(workspace, &lexical)
    {
        return Err(format!("`input` = `{input}` is outside the workspace"));
    }
    if context.allows_outside_workspace() {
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
                    if !crate::workspace::path::contains(&root, &joined) {
                        return Err(format!("`input` = `{input}` is outside the workspace"));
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

fn file_version(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}:{modified}", metadata.len())
}

fn operation_verb(name: &str) -> &'static str {
    match name {
        "office_render" => "render",
        "office_recalculate" => "recalculate",
        _ => "convert",
    }
}

fn office_failure(name: &str, path: &str, error: &EngineError) -> ToolResult {
    let code = match error.code {
        "unavailable" => "OFFICE_UNAVAILABLE",
        "busy" => "OFFICE_BUSY",
        "input-too-large" => "OFFICE_INPUT_TOO_LARGE",
        "output-too-large" => "OFFICE_OUTPUT_TOO_LARGE",
        "invalid-document" => "OFFICE_INVALID_DOCUMENT",
        "unsupported-format" => "OFFICE_UNSUPPORTED_FORMAT",
        "invalid-request" => "OFFICE_INVALID_REQUEST",
        "invalid-output" => "OFFICE_INVALID_OUTPUT",
        "timeout" => "OFFICE_TIMEOUT",
        "source-changed" => "OFFICE_SOURCE_CHANGED",
        _ => "OFFICE_CONVERSION_FAILED",
    };
    let hint = if error.code == "unavailable" {
        " Tell the user this operation is unavailable, or retry later if the cause may be temporary; do not substitute system soffice, npx, or another converter."
    } else if error.code == "busy" {
        " Retry after other document operations finish."
    } else if error.code == "output-too-large" && name == "office_render" {
        " Select fewer pages, a smaller range, or a lower dpi."
    } else {
        ""
    };
    coded(
        "OfficeToolError",
        code,
        format!(
            "cannot {} \"{path}\": {}{hint}",
            operation_verb(name),
            error.message
        ),
    )
}

fn coded(error_name: &str, code: &str, message: String) -> ToolResult {
    ToolResult::error_coded(error_name, code, message)
}

fn decode_base64(value: &str) -> Option<Vec<u8>> {
    fn decode_char(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let a = decode_char(*bytes.get(index)?)?;
        let b = decode_char(*bytes.get(index + 1)?)?;
        let c = bytes.get(index + 2).copied().unwrap_or(b'=');
        let d = bytes.get(index + 3).copied().unwrap_or(b'=');
        out.push((a << 2) | (b >> 4));
        if c != b'=' {
            out.push((b << 4) | (decode_char(c)? >> 2));
        }
        if d != b'=' {
            out.push(((decode_char(c)? & 0x03) << 6) | decode_char(d)?);
        }
        index += 4;
    }
    Some(out)
}

/// Model route image support, when the loop recorded it.
pub trait ImageRoute {
    /// `Some(false)` refuses `office_render`.
    fn accepts_images(&self) -> Option<bool>;
}

impl ImageRoute for ToolRunContext {
    fn accepts_images(&self) -> Option<bool> {
        self.accepts_images
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::ToolRunContext;

    #[test]
    fn registers_the_three_upstream_names() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        assert_eq!(
            tools.names(),
            vec![
                "office_convert".to_owned(),
                "office_recalculate".to_owned(),
                "office_render".to_owned()
            ]
        );
    }

    #[test]
    fn tools_are_hidden_until_the_office_skill_loads() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let probe = crate::core::tools::ToolExecution {
            call_id: crate::util::brand::ToolCallId::new("c").expect("id"),
            name: String::new(),
            arguments: "{}".to_owned(),
            agent_id: crate::util::brand::AgentId::new("agent-office").expect("id"),
        };
        let hidden = tools.resolve("agent-office", &probe);
        assert!(!hidden.admits("office_render"));
        mark_activated("agent-office");
        let shown = tools.resolve("agent-office", &probe);
        assert!(shown.admits("office_render"));
    }

    #[test]
    fn ptc_sdk_hides_office_tools_until_the_skill_loads() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let hidden = tools.sdk_definitions(Some("ptc-office"));
        assert!(
            hidden.iter().all(|tool| !is_office_tool(&tool.name)),
            "{:?}",
            hidden
                .iter()
                .map(|tool| tool.name.clone())
                .collect::<Vec<_>>()
        );
        mark_activated("ptc-office");
        let shown = tools.sdk_definitions(Some("ptc-office"));
        assert!(shown.iter().any(|tool| tool.name == "office_render"));
        assert!(shown.iter().any(|tool| tool.name == "office_convert"));
        assert!(shown.iter().any(|tool| tool.name == "office_recalculate"));
    }

    #[tokio::test]
    async fn missing_input_is_rejected_before_renderer_refusal() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let tool = tools.get("office_convert").expect("convert tool");
        let result = (tool.execute)(json!({}), ToolRunContext::default())
            .await
            .expect("coded invalid args");
        assert_eq!(result.error_code(), Some("INVALID_ARGS"));
        assert!(
            result
                .error
                .as_ref()
                .is_some_and(|error| error.message.contains("`input` is required"))
        );
    }

    #[tokio::test]
    async fn convert_refuses_a_path_outside_the_workspace() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let tool = tools.get("office_convert").expect("convert");
        let dir =
            std::env::temp_dir().join(format!("girder-office-outside-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let mut context = ToolRunContext::default();
        context.workspace = Some(dir.clone());
        context.cwd = Some(dir.clone());
        let result = (tool.execute)(
            json!({"input": "/tmp/not-in-this-workspace.docx", "format": "pdf"}),
            context,
        )
        .await
        .expect("coded refusal");
        assert_eq!(result.error_code(), Some("INVALID_ARGS"));
        assert!(
            result
                .error
                .as_ref()
                .is_some_and(|error| error.message.contains("outside the workspace")),
            "{:?}",
            result.error
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn convert_refuses_a_remote_workspace() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let dir = std::env::temp_dir().join(format!("girder-office-remote-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("book.xlsx"), "xlsx").expect("source");
        let tool = tools.get("office_convert").expect("convert");
        let mut context = ToolRunContext::default();
        context.outside_granted = true;
        context.workspace = Some(PathBuf::from("ssh://remote/workspace"));
        context.cwd = Some(dir.clone());
        let result = (tool.execute)(
            json!({"input": dir.join("book.xlsx").to_string_lossy(), "format": "xlsx"}),
            context,
        )
        .await;
        let _ = std::fs::remove_dir_all(&dir);
        match result {
            Ok(result) => assert_eq!(
                result.error_code(),
                Some("OFFICE_UNSUPPORTED_REMOTE_WORKSPACE")
            ),
            Err(error) => panic!("expected coded refusal, got {error}"),
        }
    }

    #[tokio::test]
    async fn unknown_parameter_is_rejected() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let tool = tools.get("office_recalculate").expect("recalculate");
        let result = (tool.execute)(
            json!({"input": "book.xlsx", "format": "xlsx", "dpi": 144}),
            ToolRunContext::default(),
        )
        .await
        .expect("coded invalid args");
        assert_eq!(result.error_code(), Some("INVALID_ARGS"));
        assert!(
            result
                .error
                .as_ref()
                .is_some_and(|error| error.message.contains("dpi applies only to office_render"))
        );
    }

    #[tokio::test]
    async fn csv_blank_sheet_is_rejected() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let tool = tools.get("office_convert").expect("convert");
        let result = (tool.execute)(
            json!({"input": "book.xlsx", "format": "csv", "sheet": "  "}),
            ToolRunContext::default(),
        )
        .await
        .expect("coded invalid args");
        assert_eq!(result.error_code(), Some("INVALID_ARGS"));
        assert!(result.error.as_ref().is_some_and(|error| {
            error
                .message
                .contains("sheet must be an exact worksheet name")
        }));
    }

    #[tokio::test]
    async fn render_refuses_a_route_that_cannot_take_images() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let tool = tools.get("office_render").expect("render");
        let mut context = ToolRunContext::default();
        context.accepts_images = Some(false);
        let result = (tool.execute)(json!({"input": "report.docx"}), context)
            .await
            .expect("coded refusal");
        assert_eq!(result.error_code(), Some("MODEL_DOES_NOT_SUPPORT_IMAGES"));
    }

    #[tokio::test]
    async fn render_refuses_an_unknown_image_route() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let tool = tools.get("office_render").expect("render");
        let result = (tool.execute)(json!({"input": "report.docx"}), ToolRunContext::default())
            .await
            .expect("coded refusal");
        assert_eq!(result.error_code(), Some("TOOL_CONTEXT_UNAVAILABLE"));
    }

    #[test]
    fn unavailable_maps_to_office_unavailable() {
        let result = office_failure(
            "office_convert",
            "a.docx",
            &EngineError {
                code: "unavailable",
                message: "LibreOffice Kit is not installed.".to_owned(),
            },
        );
        assert_eq!(result.error_code(), Some("OFFICE_UNAVAILABLE"));
        assert_eq!(
            result
                .error
                .as_ref()
                .and_then(|error| error.info.as_ref())
                .map(|info| info.name.as_str()),
            Some("OfficeToolError")
        );
    }

    #[test]
    fn office_failures_carry_structured_info() {
        for (code, expected) in [
            ("unavailable", "OFFICE_UNAVAILABLE"),
            ("busy", "OFFICE_BUSY"),
            ("source-changed", "OFFICE_SOURCE_CHANGED"),
        ] {
            let result = office_failure(
                "office_render",
                "a.docx",
                &EngineError {
                    code,
                    message: "failed".to_owned(),
                },
            );
            assert_eq!(result.error_code(), Some(expected));
            assert!(
                result
                    .error
                    .as_ref()
                    .and_then(|error| error.info.as_ref())
                    .is_some()
            );
        }
        let invalid = invalid_args("`input` is required and must be a string".to_owned());
        assert_eq!(invalid.error_code(), Some("INVALID_ARGS"));
    }

    #[test]
    fn present_call_cards_match_upstream_titles() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let render = tools.get("office_render").expect("render");
        let convert = tools.get("office_convert").expect("convert");
        let recalculate = tools.get("office_recalculate").expect("recalculate");
        let render_card =
            (render.present_call.as_ref().expect("present"))(&json!({"input": "a.docx"}));
        let convert_card = (convert.present_call.as_ref().expect("present"))(
            &json!({"input": "a.docx", "format": "pdf"}),
        );
        let recalc_card =
            (recalculate.present_call.as_ref().expect("present"))(&json!({"input": "b.xlsx"}));
        assert_eq!(
            render_card,
            json!({"card":"generic","title":"Render a.docx","kind":"read","locations":[{"path":"a.docx"}]})
        );
        assert_eq!(
            convert_card,
            json!({"card":"generic","title":"Convert a.docx to pdf","kind":"other","locations":[{"path":"a.docx"}]})
        );
        assert_eq!(
            recalc_card,
            json!({"card":"generic","title":"Recalculate b.xlsx","kind":"other","locations":[{"path":"b.xlsx"}]})
        );
    }

    #[test]
    fn render_limits_take_the_tighter_attachment_bound() {
        set_test_image_limits(Some(crate::attachment::Limits {
            max_image_bytes: 1024,
            max_images: 2,
            max_batch_bytes: 2048,
            max_image_pixels: 100,
            max_image_dimension: 50,
        }));
        let (images, pixels, dimension, bytes, single) = render_image_limits();
        assert_eq!(images, 2);
        assert_eq!(pixels, 100);
        assert_eq!(dimension, 50);
        assert_eq!(bytes, 2048);
        assert_eq!(single, 1024);
        set_test_image_limits(None);
    }

    #[test]
    fn render_schema_items_match_image_schema() {
        let schema = render_output_schema();
        let items = &schema["properties"]["images"]["items"];
        assert_eq!(
            items["required"],
            json!(["attachmentId", "mediaType", "bytes", "width", "height"])
        );
        assert_eq!(
            items["properties"]["mediaType"]["enum"],
            json!(["image/png", "image/jpeg", "image/webp"])
        );
        assert_eq!(items["additionalProperties"], false);
    }

    #[tokio::test]
    async fn missing_source_is_fs_not_found() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let dir =
            std::env::temp_dir().join(format!("girder-office-missing-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tool = tools.get("office_convert").expect("convert");
        let mut context = ToolRunContext::default();
        context.workspace = Some(dir.clone());
        context.cwd = Some(dir.clone());
        let result = (tool.execute)(json!({"input": "missing.docx", "format": "pdf"}), context)
            .await
            .expect("coded fs error");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.error_code(), Some("FS_NOT_FOUND"));
    }

    #[tokio::test]
    async fn permission_denied_source_is_fs_permission_denied() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        mark_activated("default");
        let dir = std::env::temp_dir().join(format!(
            "girder-office-denied-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("locked.docx");
        std::fs::write(&path, b"docx").expect("source");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("chmod");
            if std::fs::File::open(&path).is_ok() {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
        }
        let tool = tools.get("office_convert").expect("convert");
        let mut context = ToolRunContext::default();
        context.workspace = Some(dir.clone());
        context.cwd = Some(dir.clone());
        let result = (tool.execute)(json!({"input": "locked.docx", "format": "pdf"}), context)
            .await
            .expect("coded fs error");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(result.error_code(), Some("FS_PERMISSION_DENIED"));
        assert_eq!(
            result
                .error
                .as_ref()
                .and_then(|error| error.info.as_ref())
                .map(|info| info.name.as_str()),
            Some("FsError")
        );
    }

    #[tokio::test]
    async fn ptc_resume_does_not_reactivate_from_skill_history() {
        let session = crate::session::MemorySession::new();
        crate::session::Session::append(
            &session,
            crate::session::SessionEvent::ToolCall {
                id: crate::util::brand::ToolCallId::new("skill-1").expect("id"),
                name: "skill".to_owned(),
                arguments: json!({"name":"office"}).to_string(),
            },
        )
        .await
        .expect("call");
        crate::session::Session::append(
            &session,
            crate::session::SessionEvent::ToolResult {
                id: crate::util::brand::ToolCallId::new("skill-1").expect("id"),
                content: Vec::new(),
                is_error: false,
                error: None,
                meta: None,
            },
        )
        .await
        .expect("result");
        let header = crate::llm::request_header::EpochHeader {
            config: crate::llm::request_header::HeaderConfig::new("deepseek", "deepseek-flash"),
            adapter_defaults: None,
            tools: Some(vec![crate::llm::ToolSchema::new(
                "run_code",
                "run",
                json!({"type":"object"}),
            )]),
        };
        crate::session::Session::append(
            &session,
            crate::session::SessionEvent::RequestHeader {
                header: serde_json::to_value(&header).expect("header"),
            },
        )
        .await
        .expect("header");
        clear_activation("ptc-resume");
        refresh_activation("ptc-resume", &session).await;
        assert!(!is_activated("ptc-resume"));
    }

    #[test]
    fn dispose_clears_the_activation_mark() {
        mark_activated("dispose-office");
        assert!(is_activated("dispose-office"));
        clear_activation("dispose-office");
        assert!(!is_activated("dispose-office"));
    }
}
