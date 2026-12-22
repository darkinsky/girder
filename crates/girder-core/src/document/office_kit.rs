//! `officeKit.*`: the rendering generation, and authorized PDF preview bytes.
//!
//! Official UI Host contract:
//!
//! | Endpoint | Answers |
//! | --- | --- |
//! | `generation` | a string naming this provider lifetime |
//! | `render` | binary PDF plus `absolutePath`/`version`/`offset`/`eof`/`bytes`/`missingFonts`/`generation` |
//!
//! Failures after authorization are Remote errors `document-render/failed` with `details.reason`.
//! Authorization uses the same Session/`workspaceFiles` scope as file preview: a path the process
//! can read is not converted unless that scope admits it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::api::config::WorkspaceRegistry;
use crate::api::remote::{
    BinaryRemoteResult, RemoteAttachment, RemoteAttachmentSegment, RemoteCall, RemoteError,
    RemoteRegistry, SessionCatalog, call_cancel,
};
use crate::workspace::files_extra::workspace_file_root;

use super::office_engine::{self, EngineError, KitLimits};
use super::office_outputs::{self, OutputStore};
use super::office_queue::{CachedOutput, ConversionQueue, Priority, QueueConfig, source_alias};

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "officeKit";

/// Process-wide Office Kit host.
pub struct OfficeHost {
    /// Provider lifetime. Changes when this process starts, matching one Host instance.
    pub generation: String,
    queue: Arc<ConversionQueue>,
    outputs: Arc<OutputStore>,
    limits: KitLimits,
}

impl OfficeHost {
    fn new() -> Self {
        let generation = office_outputs::uuid_v4();
        let limits = KitLimits::configured();
        let queue_limits = limits.clone();
        let queue = ConversionQueue::new(
            generation.clone(),
            QueueConfig::default(),
            Arc::new(move |bytes, request, cancel| {
                run_operation(bytes, request, cancel, &queue_limits)
            }),
        );
        Self {
            generation,
            queue,
            outputs: office_outputs::shared(),
            limits,
        }
    }

    /// Shared host for this process.
    #[must_use]
    pub fn shared() -> Arc<Self> {
        static HOST: OnceLock<Arc<OfficeHost>> = OnceLock::new();
        HOST.get_or_init(|| Arc::new(Self::new())).clone()
    }

    /// Output store owned by this host.
    #[must_use]
    pub fn outputs(&self) -> &OutputStore {
        &self.outputs
    }

    /// Cancels outstanding readers and waits for running conversions.
    pub fn dispose(&self) {
        self.queue.dispose();
    }

    /// Kit limits passed to converters.
    #[must_use]
    pub fn limits(&self) -> &KitLimits {
        &self.limits
    }

    /// Converts authorized bytes to PDF.
    ///
    /// # Errors
    ///
    /// Kit failures, including `unavailable` when LibreOffice Kit is absent.
    pub fn convert_pdf(
        &self,
        alias: &str,
        extension: &str,
        version: &str,
        priority: Priority,
        source_bytes: Option<u64>,
        cancel: &CancellationToken,
        read: impl FnOnce() -> Result<(Vec<u8>, String), EngineError> + Send + 'static,
    ) -> Result<CachedOutput, EngineError> {
        self.queue.convert(
            alias,
            extension,
            version,
            &json!({ "kind": "pdf", "extension": extension }),
            priority,
            source_bytes,
            cancel,
            read,
        )
    }

    /// Renders selected pages as PNG images.
    ///
    /// # Errors
    ///
    /// Kit failures.
    pub fn render_images(
        &self,
        alias: &str,
        extension: &str,
        version: &str,
        operation: Value,
        source_bytes: Option<u64>,
        cancel: &CancellationToken,
        read: impl FnOnce() -> Result<(Vec<u8>, String), EngineError> + Send + 'static,
    ) -> Result<CachedOutput, EngineError> {
        self.queue.convert(
            alias,
            extension,
            version,
            &operation,
            Priority::Foreground,
            source_bytes,
            cancel,
            read,
        )
    }

    /// Converts or recalculates to a file payload.
    ///
    /// # Errors
    ///
    /// Kit failures.
    pub fn convert_file(
        &self,
        alias: &str,
        extension: &str,
        version: &str,
        operation: Value,
        source_bytes: Option<u64>,
        cancel: &CancellationToken,
        read: impl FnOnce() -> Result<(Vec<u8>, String), EngineError> + Send + 'static,
    ) -> Result<CachedOutput, EngineError> {
        self.queue.convert(
            alias,
            extension,
            version,
            &operation,
            Priority::Foreground,
            source_bytes,
            cancel,
            read,
        )
    }
}

/// The generation this process answers with.
#[must_use]
pub fn generation() -> String {
    OfficeHost::shared().generation.clone()
}

/// Registers `officeKit.{generation, render}` without Session authorization.
///
/// Render then fails closed: a missing workspace scope cannot convert a path.
pub fn register_office_kit_methods(registry: &mut RemoteRegistry) {
    register_office_kit_methods_with_sessions(registry, None, None, None);
}

/// Registers `officeKit.{generation, render}` with workspace-file authorization.
pub fn register_office_kit_methods_with_sessions(
    registry: &mut RemoteRegistry,
    workspaces: Option<Arc<WorkspaceRegistry>>,
    sessions: Option<Arc<dyn SessionCatalog>>,
    fallback: Option<PathBuf>,
) {
    let host = OfficeHost::shared();
    let answering = Arc::clone(&host);
    registry.register(NAMESPACE, "generation", move |_call: RemoteCall| {
        let host = Arc::clone(&answering);
        Box::pin(async move { Ok(Value::String(host.generation.clone())) })
    });

    let render_host = Arc::clone(&host);
    registry.register_binary(NAMESPACE, "render", move |call: RemoteCall| {
        let host = Arc::clone(&render_host);
        let workspaces = workspaces.clone();
        let sessions = sessions.clone();
        let fallback = fallback.clone();
        Box::pin(async move { render_remote(host, workspaces, sessions, fallback, call).await })
    });

    registry.declare(
        NAMESPACE,
        "generation",
        crate::guard::access::Declaration::read("officeKit"),
    );
    registry.declare(
        NAMESPACE,
        "render",
        crate::guard::access::Declaration::read("officeKit"),
    );
}

async fn render_remote(
    host: Arc<OfficeHost>,
    workspaces: Option<Arc<WorkspaceRegistry>>,
    sessions: Option<Arc<dyn SessionCatalog>>,
    fallback: Option<PathBuf>,
    call: RemoteCall,
) -> Result<BinaryRemoteResult, RemoteError> {
    let cancel = call_cancel();
    if cancel.is_cancelled() {
        return Err(RemoteError::Failed(
            "gateway/cancelled: The document preview was cancelled.".to_owned(),
        ));
    }
    let path = call
        .args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let priority = match call.args.get("priority").and_then(Value::as_str) {
        Some("background") => Priority::Background,
        Some("foreground") | None => Priority::Foreground,
        Some(_) => {
            return Err(RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: "render".to_owned(),
                message: "`priority` must be foreground or background".to_owned(),
            });
        }
    };
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_lowercase())
        .unwrap_or_default();
    if !matches!(
        extension.as_str(),
        "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx"
    ) {
        return Err(render_failed("unsupported-format"));
    }
    let Some(workspaces) = workspaces else {
        return Err(render_failed("unavailable"));
    };
    let scope = call
        .args
        .get("workspaceFileScopeId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "render".to_owned(),
            message: "`workspaceFileScopeId` is required".to_owned(),
        })?;
    let authorized = authorize_source(
        workspaces.as_ref(),
        sessions.as_deref(),
        fallback.as_deref(),
        &call.args,
        path,
    )
    .await?;
    let alias = source_alias(
        scope,
        &authorized.absolute_path,
        &authorized.version,
        &extension,
        &json!({ "kind": "pdf" }),
    );
    if let Some(cached) = host.queue_cached(&alias) {
        let again = authorize_source(
            workspaces.as_ref(),
            sessions.as_deref(),
            fallback.as_deref(),
            &call.args,
            path,
        )
        .await?;
        if again.version != authorized.version || again.absolute_path != authorized.absolute_path {
            return Err(render_failed("source-changed"));
        }
        return Ok(pdf_result(&authorized, &cached, &host.generation));
    }
    let source_path = PathBuf::from(&authorized.absolute_path);
    let expected_version = authorized.version.clone();
    let max_bytes = host.limits.max_input_bytes;
    let remote_source = authorized.remote;
    let cancel_for_read = cancel.clone();
    let converted = tokio::task::spawn_blocking({
        let host = Arc::clone(&host);
        let alias = alias.clone();
        let extension = extension.clone();
        let version = authorized.version.clone();
        move || {
            host.convert_pdf(
                &alias,
                &extension,
                &version,
                priority,
                authorized.bytes,
                &cancel_for_read,
                move || read_authorized(&source_path, &expected_version, max_bytes, remote_source),
            )
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(EngineError {
            code: "failed",
            message: "the Office kit task was cancelled".to_owned(),
        })
    });
    if cancel.is_cancelled() {
        return Err(RemoteError::Failed(
            "gateway/cancelled: The document preview was cancelled.".to_owned(),
        ));
    }
    match converted {
        Ok(output) => {
            let again = authorize_source(
                workspaces.as_ref(),
                sessions.as_deref(),
                fallback.as_deref(),
                &call.args,
                path,
            )
            .await?;
            if again.version != authorized.version
                || again.absolute_path != authorized.absolute_path
            {
                return Err(render_failed("source-changed"));
            }
            Ok(pdf_result(&authorized, &output, &host.generation))
        }
        Err(error) => Err(render_failed(error.code)),
    }
}

impl OfficeHost {
    fn queue_cached(&self, alias: &str) -> Option<CachedOutput> {
        self.queue.cached_alias(alias)
    }
}

struct AuthorizedSource {
    absolute_path: String,
    version: String,
    bytes: Option<u64>,
    remote: bool,
}

async fn authorize_source(
    workspaces: &WorkspaceRegistry,
    sessions: Option<&dyn SessionCatalog>,
    fallback: Option<&Path>,
    args: &Value,
    requested: &str,
) -> Result<AuthorizedSource, RemoteError> {
    let root = workspace_file_root(workspaces, sessions, fallback, args, "render")?;
    if crate::e2b::host::e2b_active() {
        return authorize_e2b_source(&root, requested).await;
    }
    let target = resolve_preview_path(&root, requested).await?;
    let link = tokio::fs::symlink_metadata(&target)
        .await
        .map_err(|error| {
            RemoteError::Failed(format!(
                "workspace-file/not-found: cannot stat `{}`: {error}",
                target.display()
            ))
        })?;
    if link.file_type().is_symlink() || !link.is_file() {
        return Err(RemoteError::Failed(format!(
            "workspace-file/not-regular-file: `{}` is not a regular file",
            target.display()
        )));
    }
    let canonical = tokio::fs::canonicalize(&target).await.map_err(|error| {
        RemoteError::Failed(format!(
            "workspace-file/not-found: cannot resolve `{requested}`: {error}"
        ))
    })?;
    if !crate::workspace::path::contains(&root, &canonical) {
        return Err(RemoteError::Failed(format!(
            "workspace-file/outside-workspace: `{requested}` is outside the workspace"
        )));
    }
    let mut file = tokio::fs::File::open(&canonical).await.map_err(|error| {
        RemoteError::Failed(format!(
            "workspace-file/not-found: cannot read `{}`: {error}",
            canonical.display()
        ))
    })?;
    let mut first = [0u8; 1];
    use tokio::io::AsyncReadExt;
    let _ = file.read(&mut first).await.map_err(|error| {
        RemoteError::Failed(format!(
            "workspace-file/read-failed: cannot read `{}`: {error}",
            canonical.display()
        ))
    })?;
    let metadata = tokio::fs::metadata(&canonical).await.map_err(|error| {
        RemoteError::Failed(format!(
            "workspace-file/not-found: cannot stat `{}`: {error}",
            canonical.display()
        ))
    })?;
    Ok(AuthorizedSource {
        absolute_path: canonical.to_string_lossy().replace('\\', "/"),
        version: file_version(&metadata),
        bytes: Some(metadata.len()),
        remote: false,
    })
}

async fn authorize_e2b_source(
    root: &Path,
    requested: &str,
) -> Result<AuthorizedSource, RemoteError> {
    let Some(world) = crate::e2b::host::current_world_blocking() else {
        return Err(RemoteError::Failed(
            "workspace-file/not-found: E2B filesystem is unavailable".to_owned(),
        ));
    };
    let target = resolve_preview_path(root, requested).await?;
    let spelled = target.to_string_lossy().replace('\\', "/");
    let listed = world
        .mount
        .fs
        .lstat(&spelled, None)
        .await
        .map_err(|error| {
            RemoteError::Failed(format!(
                "workspace-file/not-found: cannot stat `{spelled}`: {error}"
            ))
        })?;
    let Some(info) = listed else {
        return Err(RemoteError::Failed(format!(
            "workspace-file/not-found: cannot stat `{spelled}`: not found"
        )));
    };
    if info.file_type != crate::fs::FsType::File {
        return Err(RemoteError::Failed(format!(
            "workspace-file/not-regular-file: `{spelled}` is not a regular file"
        )));
    }
    let resolved = world
        .mount
        .fs
        .resolve_target(&spelled, None)
        .await
        .map_err(|error| {
            RemoteError::Failed(format!(
                "workspace-file/not-found: cannot resolve `{requested}`: {error}"
            ))
        })?;
    let canonical = PathBuf::from(crate::e2b::E2BFileSystem::process_path(&resolved));
    if !crate::workspace::path::contains(root, &canonical) {
        return Err(RemoteError::Failed(format!(
            "workspace-file/outside-workspace: `{requested}` is outside the workspace"
        )));
    }
    let bytes = world
        .mount
        .fs
        .read_bytes_limited(&resolved, info.size.saturating_add(1).max(1), None)
        .await
        .map_err(|error| {
            RemoteError::Failed(format!(
                "workspace-file/read-failed: cannot read `{}`: {error}",
                canonical.display()
            ))
        })?;
    Ok(AuthorizedSource {
        absolute_path: canonical.to_string_lossy().replace('\\', "/"),
        version: info.version.0,
        bytes: Some(bytes.len() as u64),
        remote: true,
    })
}

async fn resolve_preview_path(root: &Path, requested: &str) -> Result<PathBuf, RemoteError> {
    if requested.contains('\0') {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "render".to_owned(),
            message: "`path` contains a NUL byte".to_owned(),
        });
    }
    let resolved = crate::workspace::path::resolve(Some(root), requested);
    let normalized = crate::workspace::path::normalize(&resolved);
    if !crate::workspace::path::contains(root, &normalized) {
        return Err(RemoteError::Failed(format!(
            "workspace-file/outside-workspace: `{requested}` is outside the workspace"
        )));
    }
    Ok(normalized)
}

fn read_authorized(
    path: &Path,
    expected_version: &str,
    max_bytes: u64,
    remote: bool,
) -> Result<(Vec<u8>, String), EngineError> {
    if remote {
        return crate::e2b::host::block_on(read_e2b_authorized(
            path.to_path_buf(),
            expected_version.to_owned(),
            max_bytes,
        ));
    }
    office_engine::read_authorized_bytes(path, expected_version, max_bytes)
}

async fn read_e2b_authorized(
    path: PathBuf,
    expected_version: String,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), EngineError> {
    let Some(world) = crate::e2b::host::current_world().await else {
        return Err(EngineError {
            code: "source-changed",
            message: "The source changed while waiting for conversion.".to_owned(),
        });
    };
    let spelled = path.to_string_lossy();
    let listed = world
        .mount
        .fs
        .lstat(&spelled, None)
        .await
        .map_err(|_| source_changed_engine())?;
    let Some(info) = listed else {
        return Err(source_changed_engine());
    };
    if info.file_type != crate::fs::FsType::File || info.version.0 != expected_version {
        return Err(source_changed_engine());
    }
    if info.size > max_bytes {
        return Err(EngineError {
            code: "input-too-large",
            message: "The source exceeds its reserved read capacity.".to_owned(),
        });
    }
    let bytes = crate::e2b::host::sandbox_read_bytes(&spelled, max_bytes)
        .await
        .map_err(|_| source_changed_engine())?;
    let again = world
        .mount
        .fs
        .lstat(&spelled, None)
        .await
        .map_err(|_| source_changed_engine())?;
    match again {
        Some(after)
            if after.file_type == crate::fs::FsType::File
                && after.version.0 == expected_version =>
        {
            Ok((bytes, expected_version))
        }
        _ => Err(source_changed_engine()),
    }
}

fn source_changed_engine() -> EngineError {
    EngineError {
        code: "source-changed",
        message: "The source changed while waiting for conversion.".to_owned(),
    }
}

fn file_version(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}:{modified}", metadata.len())
}

fn pdf_result(
    source: &AuthorizedSource,
    output: &CachedOutput,
    generation: &str,
) -> BinaryRemoteResult {
    let missing = output
        .meta
        .get("missingFonts")
        .cloned()
        .unwrap_or_else(|| json!([]));
    BinaryRemoteResult {
        value: json!({
            "absolutePath": source.absolute_path,
            "version": source.version,
            "offset": 0,
            "eof": true,
            "bytes": output.payload.len(),
            "data": Value::Null,
            "missingFonts": missing,
            "generation": generation,
        }),
        attachments: vec![RemoteAttachment {
            path: vec![RemoteAttachmentSegment::Key("data".to_owned())],
            bytes: output.payload.clone(),
        }],
    }
}

fn render_failed(reason: &str) -> RemoteError {
    RemoteError::Typed {
        code: "document-render/failed".to_owned(),
        message: "Office conversion failed.".to_owned(),
        details: json!({ "reason": reason }),
    }
}

fn run_operation(
    bytes: &[u8],
    request: &Value,
    cancel: &CancellationToken,
    limits: &KitLimits,
) -> Result<CachedOutput, EngineError> {
    let Some(module) = office_engine::locate() else {
        return Err(EngineError {
            code: "unavailable",
            message: "LibreOffice Kit is not installed.".to_owned(),
        });
    };
    if bytes.len() as u64 > limits.max_input_bytes {
        return Err(EngineError {
            code: "input-too-large",
            message: "The Office source exceeds maxInputBytes.".to_owned(),
        });
    }
    let scratch = office_engine::scratch_dir();
    let extension = request
        .get("extension")
        .and_then(Value::as_str)
        .unwrap_or("docx");
    let input = scratch.join(format!("source.{extension}"));
    if let Err(error) = office_engine::write_scratch_source(&input, bytes) {
        office_engine::clean_scratch(&scratch);
        return Err(error);
    }
    let kind = request.get("kind").and_then(Value::as_str).unwrap_or("pdf");
    let outcome = match kind {
        "pdf" => run_pdf(&module, &input, &scratch, limits, cancel),
        "images" => run_images(&module, &input, &scratch, request, limits, cancel),
        "convert" | "recalculate" => run_file(&module, &input, &scratch, request, limits, cancel),
        _ => Err(EngineError {
            code: "invalid-request",
            message: "unknown office operation".to_owned(),
        }),
    };
    office_engine::clean_scratch(&scratch);
    outcome
}

fn run_pdf(
    module: &Path,
    input: &Path,
    scratch: &Path,
    limits: &KitLimits,
    cancel: &CancellationToken,
) -> Result<CachedOutput, EngineError> {
    let output = scratch.join("converted.pdf");
    let value = office_engine::run_with_cancel(
        module,
        &json!({
            "operation": "pdf",
            "input": input.display().to_string(),
            "output": output.display().to_string(),
        }),
        limits,
        Some(cancel),
    )?;
    let pdf = office_engine::read_pdf(&output, limits.max_output_bytes)?;
    Ok(CachedOutput {
        payload: pdf,
        meta: json!({ "missingFonts": value.get("missingFonts").cloned().unwrap_or_else(|| json!([])) }),
    })
}

fn run_images(
    module: &Path,
    input: &Path,
    scratch: &Path,
    request: &Value,
    limits: &KitLimits,
    cancel: &CancellationToken,
) -> Result<CachedOutput, EngineError> {
    let output_dir = scratch.join("images");
    let mut kit_request = json!({
        "operation": "images",
        "input": input.display().to_string(),
        "outputDir": output_dir.display().to_string(),
        "maxImages": request.get("maxImages").cloned().unwrap_or(json!(20)),
        "maxPixels": request.get("maxPixels").cloned().unwrap_or(json!(8388608)),
        "maxDimension": request.get("maxDimension").cloned().unwrap_or(json!(8192)),
    });
    for key in ["pages", "sheet", "range", "dpi"] {
        if let Some(value) = request.get(key) {
            kit_request[key] = value.clone();
        }
    }
    let value = office_engine::run_with_cancel(module, &kit_request, limits, Some(cancel))?;
    let max_bytes = request
        .get("maxBytes")
        .and_then(Value::as_u64)
        .unwrap_or(32 * 1024 * 1024);
    let mut remaining = max_bytes;
    let mut packed = Vec::new();
    let images = value
        .get("images")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut ordered = images;
    ordered.sort_by_key(|image| image.get("index").and_then(Value::as_u64).unwrap_or(0));
    for image in ordered {
        let path = image.get("path").and_then(Value::as_str).unwrap_or("");
        let path = PathBuf::from(path);
        if !office_engine::within_directory(&output_dir, &path) {
            return Err(EngineError {
                code: "invalid-output",
                message: "The converter reported an image outside its output directory.".to_owned(),
            });
        }
        let png = office_engine::read_png(&path, remaining)?;
        remaining = remaining.saturating_sub(png.len() as u64);
        packed.push(json!({
            "png": office_engine::base64(&png),
            "width": image.get("width").cloned().unwrap_or(json!(0)),
            "height": image.get("height").cloned().unwrap_or(json!(0)),
            "page": image.get("page").cloned(),
            "sheet": image.get("sheet").cloned(),
            "range": image.get("range").cloned(),
        }));
    }
    Ok(CachedOutput {
        payload: serde_json::to_vec(&packed).unwrap_or_default(),
        meta: json!({
            "pageCount": value.get("pageCount").cloned().unwrap_or(json!(0)),
            "dpi": value.get("dpi").cloned().unwrap_or(json!(144)),
            "missingFonts": value.get("missingFonts").cloned().unwrap_or_else(|| json!([])),
            "images": packed,
        }),
    })
}

fn run_file(
    module: &Path,
    input: &Path,
    scratch: &Path,
    request: &Value,
    limits: &KitLimits,
    cancel: &CancellationToken,
) -> Result<CachedOutput, EngineError> {
    let format = request
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("pdf");
    let output = scratch.join(format!("output.{format}"));
    let kind = request
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("convert");
    let mut kit_request = json!({
        "operation": kind,
        "input": input.display().to_string(),
        "output": output.display().to_string(),
    });
    if let Some(sheet) = request.get("sheet") {
        kit_request["sheet"] = sheet.clone();
    }
    let value = office_engine::run_with_cancel(module, &kit_request, limits, Some(cancel))?;
    let data = if format == "pdf" {
        office_engine::read_pdf(&output, limits.max_output_bytes)?
    } else {
        office_engine::read_output_limited(&output, limits.max_output_bytes)?
    };
    Ok(CachedOutput {
        payload: data,
        meta: json!({
            "pageCount": value.get("pageCount").cloned(),
            "missingFonts": value.get("missingFonts").cloned().unwrap_or_else(|| json!([])),
        }),
    })
}

/// Releases converted files owned by `session_id`.
pub fn release_session(session_id: &str) {
    OfficeHost::shared().outputs.release(session_id);
}

fn parent_map() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static PARENTS: OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        OnceLock::new();
    PARENTS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Records a child Session under its parent so convert outputs can be owned by the root.
pub fn note_subagent_parent(child_session_id: &str, parent_session_id: &str) {
    parent_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(child_session_id.to_owned(), parent_session_id.to_owned());
}

/// Root Session of `session_id`'s subagent tree, or `session_id` when this process has no parent.
#[must_use]
pub fn root_session(session_id: &str) -> String {
    let parents = parent_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut current = session_id.to_owned();
    let mut seen = std::collections::HashSet::new();
    while let Some(parent) = parents.get(&current) {
        if !seen.insert(current.clone()) {
            break;
        }
        current = parent.clone();
    }
    current
}

/// Deletes a Session's converted files when that Session is disposed.
pub fn bind_output_lifetime(bus: &crate::core::events::EventBus) {
    bus.on::<crate::core::agent_loop::SubagentStart, _>(
        "office-kit-subagent-parent",
        crate::core::events::Order::Append,
        |started| {
            if let Some(parent) = started.parent_session_id.as_deref() {
                note_subagent_parent(&started.child_session_id, parent);
            }
        },
    );
    bus.on::<crate::session::SessionDisposed, _>(
        "office-kit-outputs",
        crate::core::events::Order::Append,
        |disposed| {
            release_session(&disposed.session_id);
            crate::document::tools::clear_activation(&disposed.session_id);
            parent_map()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .retain(|child, parent| {
                    child != &disposed.session_id && parent != &disposed.session_id
                });
        },
    );
    bus.on::<crate::core::agent_loop::AgentDisposed, _>(
        "office-tools-activation",
        crate::core::events::Order::Append,
        |disposed| {
            crate::document::tools::clear_activation(&disposed.agent_id);
            crate::document::tools::clear_activation(&disposed.session_id);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::remote::RemoteRegistry;

    #[test]
    fn the_generation_is_a_stable_string() {
        assert_eq!(generation(), generation());
        assert!(!generation().is_empty());
    }

    #[test]
    fn convert_outputs_belong_to_the_root_session() {
        note_subagent_parent("child-office", "root-office");
        note_subagent_parent("grand-office", "child-office");
        assert_eq!(root_session("grand-office"), "root-office");
        assert_eq!(root_session("root-office"), "root-office");
    }

    #[tokio::test]
    async fn generation_remote_returns_a_string() {
        let mut registry = RemoteRegistry::new();
        register_office_kit_methods(&mut registry);
        let value = registry
            .dispatch(
                NAMESPACE,
                "generation",
                RemoteCall {
                    args: json!({}),
                    peer: String::new(),
                },
            )
            .await
            .expect("generation");
        assert!(value.is_string(), "{value}");
        assert_eq!(value.as_str(), Some(generation().as_str()));
    }

    #[tokio::test]
    async fn render_without_scope_is_a_remote_error() {
        let mut registry = RemoteRegistry::new();
        register_office_kit_methods(&mut registry);
        let error = registry
            .dispatch_binary(
                NAMESPACE,
                "render",
                RemoteCall {
                    args: json!({ "path": "report.docx", "priority": "foreground" }),
                    peer: String::new(),
                },
            )
            .await
            .expect_err("render must fail");
        assert_eq!(error.wire_code(), "document-render/failed");
        assert_eq!(
            error
                .wire_details()
                .and_then(|details| details.get("reason").cloned()),
            Some(json!("unavailable"))
        );
    }
}
