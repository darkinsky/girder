//! Upstream stable HTTP routes mounted beside `/api/remote.mux` and `/api/{*endpoint}`.
//!
//! Covers:
//! - `GET/HEAD /api/file?path=<abs>&v=<version>` (`packages/api/session-controller/src/media-references.ts`)
//! - Deliverables routes (`packages/client/ui-deliverables/src/present-open.ts`):
//!   `GET /api/present.host`, `GET/POST /api/present.open`,
//!   `GET /api/changes.summary`, `GET /api/changes.diff`, `GET/POST /api/changes.open`
//! - Plugin detail image routes (`packages/boot/plugin-market` & `packages/boot/plugin-manager`):
//!   `GET /api/plugin-market/detail-file`, `GET /api/plugin-manager/detail-file`
//! - Remote connection & device pairing routes (`packages/client/remote-connection`):
//!   `POST /?login=qr`, `GET/HEAD /pairing/client.js`,
//!   `POST /pairing/request`, `POST /pairing/status`, `POST /pairing/cancel`
//! - MCP OAuth browser callback (`packages/mcp/mcp-client/src/oauth.ts`):
//!   `GET /mcp/oauth/callback/{key}`

use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use futures::StreamExt as _;
use serde_json::{Value, json};
use subtle::ConstantTimeEq as _;
use tokio::sync::oneshot;

use crate::server::RpcServer;

/// Default maximum readable file size for `GET/HEAD /api/file` (20 MiB, matching image limits).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_PAIRING_BODY_BYTES: usize = 1024;
const QR_TOKEN_LEN: usize = 43;

const FILE_CSP: &str = "sandbox; default-src 'none'";
const DETAIL_CSP: &str = "sandbox";
const PUBLISHED_DETAIL_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'";
const QR_CSP: &str = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const OAUTH_CALLBACK_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'";

// ---------------------------------------------------------------------------
// Shared route contexts
// ---------------------------------------------------------------------------

/// One announced turn summary served by `GET /api/changes.summary` and `GET /api/changes.open`.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct StoredChangesSummary {
    pub turn: u64,
    pub cwd: String,
    pub files: Vec<Value>,
    pub total: usize,
    pub added: usize,
    pub deleted: usize,
    /// Per-file diff payloads keyed by `index` in `files`.
    #[serde(default, skip_serializing)]
    pub diffs: BTreeMap<usize, Value>,
}

/// Process-local store of workspace change summaries and diffs keyed by `(session_id, seq)`.
#[derive(Default)]
pub struct WorkspaceChangesStore {
    entries: Mutex<HashMap<(String, u64), StoredChangesSummary>>,
}

impl WorkspaceChangesStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, session_id: impl Into<String>, seq: u64, summary: StoredChangesSummary) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert((session_id.into(), seq), summary);
    }

    #[must_use]
    pub fn get(&self, session_id: &str, seq: u64) -> Option<StoredChangesSummary> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(session_id.to_owned(), seq))
            .cloned()
    }

    pub fn remove_session(&self, session_id: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(sid, _), _| sid != session_id);
    }
}

/// Root directories registered for `/api/plugin-market/detail-file` and `/api/plugin-manager/detail-file`.
#[derive(Default)]
pub struct PluginDetailFilesStore {
    /// Maps market document id -> (root_dir, document_relative_path).
    market_documents: Mutex<HashMap<String, (PathBuf, PathBuf)>>,
    /// Maps bundle name -> package root directory on disk.
    manager_bundles: Mutex<HashMap<String, PathBuf>>,
}

impl PluginDetailFilesStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_market_document(
        &self,
        document_id: impl Into<String>,
        root: impl Into<PathBuf>,
        document_rel: impl Into<PathBuf>,
    ) {
        self.market_documents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(document_id.into(), (root.into(), document_rel.into()));
    }

    pub fn register_manager_bundle(&self, bundle: impl Into<String>, root: impl Into<PathBuf>) {
        self.manager_bundles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(bundle.into(), root.into());
    }

    #[must_use]
    fn resolve_market(&self, document_id: &str, destination: &str) -> Option<PathBuf> {
        let (root, doc_rel) = self
            .market_documents
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(document_id)
            .cloned()?;
        resolve_detail_image_path(&root, &doc_rel, destination)
    }

    #[must_use]
    fn resolve_manager(&self, bundle: &str, document: &str, destination: &str) -> Option<PathBuf> {
        let root = self
            .manager_bundles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(bundle)
            .cloned()?;
        let doc_rel = PathBuf::from(strip_query_and_fragment(document));
        resolve_detail_image_path(&root, &doc_rel, destination)
    }
}

/// Pending browser OAuth callback entry registered for `GET /mcp/oauth/callback/{key}`.
pub struct McpOAuthCallbackOutcome {
    pub code: String,
    pub iss: Option<String>,
}

struct PendingMcpOAuth {
    expected_state: String,
    consumed: bool,
    sender: Option<oneshot::Sender<Result<McpOAuthCallbackOutcome, String>>>,
}

/// Process-local registry of active MCP OAuth browser callbacks keyed by `<sha256(key)>`.
#[derive(Default)]
pub struct McpOAuthCallbacks {
    slots: Mutex<HashMap<String, PendingMcpOAuth>>,
}

impl McpOAuthCallbacks {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers one expected OAuth callback under `key_hash` (`sha256(key)` hex).
    pub fn register(
        &self,
        key_hash: impl Into<String>,
        expected_state: impl Into<String>,
    ) -> oneshot::Receiver<Result<McpOAuthCallbackOutcome, String>> {
        let (tx, rx) = oneshot::channel();
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                key_hash.into(),
                PendingMcpOAuth {
                    expected_state: expected_state.into(),
                    consumed: false,
                    sender: Some(tx),
                },
            );
        rx
    }

    pub fn unregister(&self, key_hash: &str) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key_hash);
    }
}

// ---------------------------------------------------------------------------
// 1. GET/HEAD /api/file?path=<abs>&v=<version>
// ---------------------------------------------------------------------------

pub(crate) async fn api_file(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return plain_file_error(method, StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(path_str) = params
        .get("path")
        .and_then(|v| v.first())
        .map(String::as_str)
    else {
        return plain_file_error(method, StatusCode::BAD_REQUEST, "missing path");
    };
    if path_str.is_empty() {
        return plain_file_error(method, StatusCode::BAD_REQUEST, "missing path");
    }
    if path_str.contains('\0') || !Path::new(path_str).is_absolute() {
        return plain_file_error(method, StatusCode::BAD_REQUEST, "absolute path required");
    }
    if girder_core::e2b::host::e2b_active() {
        let requested_version = params.get("v").and_then(|v| v.first()).map(String::as_str);
        return api_file_e2b(method, path_str, requested_version, server.max_file_bytes()).await;
    }
    let meta = match tokio::fs::metadata(path_str).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return plain_file_error(method, StatusCode::NOT_FOUND, "not found");
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return plain_file_error(method, StatusCode::FORBIDDEN, "FS_PERMISSION_DENIED");
        }
        Err(_) => {
            return plain_file_error(method, StatusCode::INTERNAL_SERVER_ERROR, "FS_ERROR");
        }
    };
    if !meta.is_file() {
        return plain_file_error(method, StatusCode::FORBIDDEN, "not a regular file");
    }
    let max_bytes = server.max_file_bytes();
    if meta.len() > max_bytes {
        return plain_file_error(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds byte limit",
        );
    }
    let version = file_version_of(&meta);
    let requested_version = params.get("v").and_then(|v| v.first()).map(String::as_str);
    if requested_version != Some(version.as_str()) {
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        qs.append_pair("path", path_str);
        qs.append_pair("v", &version);
        let location = format!("?{}", qs.finish());
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .header(header::CACHE_CONTROL, "private, no-store")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", FILE_CSP)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let content_type = mime_for_path(Path::new(path_str));
    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, meta.len().to_string())
            .header(
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            )
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", FILE_CSP)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let bytes = match tokio::fs::read(path_str).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return plain_file_error(method, StatusCode::NOT_FOUND, "not found");
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return plain_file_error(method, StatusCode::FORBIDDEN, "FS_PERMISSION_DENIED");
        }
        Err(_) => {
            return plain_file_error(method, StatusCode::INTERNAL_SERVER_ERROR, "FS_ERROR");
        }
    };
    if bytes.len() as u64 > max_bytes {
        return plain_file_error(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds byte limit",
        );
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        )
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", FILE_CSP)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn api_file_e2b(
    method: Method,
    path_str: &str,
    requested_version: Option<&str>,
    max_bytes: u64,
) -> Response {
    let Some(world) = girder_core::e2b::host::current_world().await else {
        return plain_file_error(method, StatusCode::INTERNAL_SERVER_ERROR, "FS_ERROR");
    };
    let target = match world.mount.fs.resolve_target(path_str, None).await {
        Ok(target) => target,
        Err(error) => return api_file_fs_error(method, error),
    };
    let spelled = girder_core::e2b::E2BFileSystem::process_path(&target);
    let info = match world.mount.fs.lstat(spelled, None).await {
        Ok(Some(info)) => info,
        Ok(None) => return plain_file_error(method, StatusCode::NOT_FOUND, "not found"),
        Err(_) => {
            return plain_file_error(method, StatusCode::INTERNAL_SERVER_ERROR, "FS_ERROR");
        }
    };
    if info.file_type != girder_core::FsType::File {
        return plain_file_error(method, StatusCode::FORBIDDEN, "not a regular file");
    }
    if info.size > max_bytes {
        return plain_file_error(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds byte limit",
        );
    }
    let version = info.version.0;
    if requested_version != Some(version.as_str()) {
        let mut qs = url::form_urlencoded::Serializer::new(String::new());
        qs.append_pair("path", path_str);
        qs.append_pair("v", &version);
        let location = format!("?{}", qs.finish());
        return Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, location)
            .header(header::CACHE_CONTROL, "private, no-store")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", FILE_CSP)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let content_type = mime_for_path(Path::new(path_str));
    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, info.size.to_string())
            .header(
                header::CACHE_CONTROL,
                "private, max-age=31536000, immutable",
            )
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", FILE_CSP)
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    let bytes = match world
        .mount
        .fs
        .read_bytes_limited(&target, max_bytes, None)
        .await
    {
        Ok(bytes) => bytes,
        Err(error) => return api_file_fs_error(method, error),
    };
    if bytes.len() as u64 > max_bytes {
        return plain_file_error(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds byte limit",
        );
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        )
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", FILE_CSP)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn api_file_fs_error(method: Method, error: girder_core::FsError) -> Response {
    match error {
        girder_core::FsError::Missing { .. } => {
            plain_file_error(method, StatusCode::NOT_FOUND, "not found")
        }
        girder_core::FsError::WrongType { .. } => {
            plain_file_error(method, StatusCode::FORBIDDEN, "not a regular file")
        }
        girder_core::FsError::TooLarge { .. } => plain_file_error(
            method,
            StatusCode::PAYLOAD_TOO_LARGE,
            "file exceeds byte limit",
        ),
        girder_core::FsError::Io { source, .. }
            if source.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            plain_file_error(method, StatusCode::FORBIDDEN, "FS_PERMISSION_DENIED")
        }
        girder_core::FsError::Cancelled => plain_file_error(
            method,
            StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_REQUEST),
            "FS_ABORTED",
        ),
        _ => plain_file_error(method, StatusCode::INTERNAL_SERVER_ERROR, "FS_ERROR"),
    }
}

fn plain_file_error(method: Method, status: StatusCode, text: &'static str) -> Response {
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(text)
    };
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", FILE_CSP)
        .body(body)
        .unwrap_or_else(|_| status.into_response())
}

fn file_version_of(meta: &std::fs::Metadata) -> String {
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("{}-{mtime_nanos}", meta.len())
}

// ---------------------------------------------------------------------------
// 2. Deliverables: /api/present.host, /api/present.open,
//                  /api/changes.summary, /api/changes.diff, /api/changes.open
// ---------------------------------------------------------------------------

pub(crate) async fn api_present_host(State(server): State<RpcServer>, method: Method) -> Response {
    if method != Method::GET {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let desktop = server.desktop_environment();
    let payload = json!({
        "name": desktop.name(),
        "available": desktop.available(),
        "fileManager": desktop.file_manager().map(|m| m.as_str()),
    });
    no_store_json(StatusCode::OK, payload)
}

pub(crate) async fn api_present_open(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::POST {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET, POST")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let action = params
        .get("action")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("open");
    if action != "open" && action != "reveal" {
        return plain_text(StatusCode::BAD_REQUEST, "Invalid file action.");
    }
    let Some(session_id) = params
        .get("sessionId")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return plain_text(
            StatusCode::BAD_REQUEST,
            "Invalid Presented file coordinates.",
        );
    };
    let Some(seq) = parse_coordinate(&params, "seq") else {
        return plain_text(
            StatusCode::BAD_REQUEST,
            "Invalid Presented file coordinates.",
        );
    };
    let Some(index) = parse_coordinate(&params, "index") else {
        return plain_text(
            StatusCode::BAD_REQUEST,
            "Invalid Presented file coordinates.",
        );
    };
    if !server.desktop_environment().available() {
        return plain_text(StatusCode::CONFLICT, "Host desktop unavailable.");
    }
    let Some((events, cwd)) = viewed_session_files(&server, session_id).await else {
        return plain_text(StatusCode::NOT_FOUND, "Presented file Session not found.");
    };
    let Some(event) = events.get(seq) else {
        return plain_text(
            StatusCode::NOT_FOUND,
            "Presented file not found in this Session result.",
        );
    };
    let Some(declared_path) = presented_path_at(event, index) else {
        return plain_text(
            StatusCode::NOT_FOUND,
            "Presented file not found in this Session result.",
        );
    };
    let resolved = match girder_core::deliverables::resolve_session_regular_file(
        cwd.as_deref(),
        &declared_path,
    )
    .await
    {
        Ok(path) => path,
        Err(girder_core::deliverables::SessionFileError::Unmapped) => {
            return plain_text(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Path has no verified Host path.",
            );
        }
        Err(_) => {
            return plain_text(StatusCode::NOT_FOUND, "Presented file unavailable.");
        }
    };
    if !girder_core::e2b::host::has_verified_host_mapping() {
        let _ = resolved;
        return plain_text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Path has no verified Host path.",
        );
    }
    let application = params
        .get("application")
        .and_then(|v| v.first())
        .map(String::as_str);
    open_or_probe_verified(&server, method, &resolved, action, application).await
}

pub(crate) async fn api_changes_summary(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(session_id) = params
        .get("sessionId")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return plain_text(
            StatusCode::BAD_REQUEST,
            "Invalid change summary coordinates.",
        );
    };
    let Some(seq) = parse_coordinate(&params, "seq").map(|v| v as u64) else {
        return plain_text(
            StatusCode::BAD_REQUEST,
            "Invalid change summary coordinates.",
        );
    };
    if let Some(summary) = live_summary(session_id, seq).await {
        return no_store_json(
            StatusCode::OK,
            json!({
                "turn": summary.turn,
                "cwd": summary.cwd,
                "files": summary.files,
                "total": summary.total,
                "added": summary.added,
                "deleted": summary.deleted,
            }),
        );
    }
    let Some(summary) = server.workspace_changes().get(session_id, seq) else {
        return plain_text(StatusCode::NOT_FOUND, "Change summary unavailable.");
    };
    no_store_json(
        StatusCode::OK,
        json!({
            "turn": summary.turn,
            "cwd": summary.cwd,
            "files": summary.files,
            "total": summary.total,
            "added": summary.added,
            "deleted": summary.deleted,
        }),
    )
}

pub(crate) async fn api_changes_diff(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some((session_id, seq, index)) = parse_changed_coordinates(&params) else {
        return plain_text(StatusCode::BAD_REQUEST, "Invalid changed file coordinates.");
    };
    if let Some(host) = girder_core::deliverables::workspace_changes_host() {
        match host.service.diff(session_id, seq, index).await {
            Ok(Some(diff)) => {
                return no_store_json(
                    StatusCode::OK,
                    serde_json::to_value(diff).unwrap_or(Value::Null),
                );
            }
            Ok(None) => {}
            Err(_) => {
                return plain_text(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Change comparison unavailable.",
                );
            }
        }
    }
    let Some(summary) = server.workspace_changes().get(session_id, seq) else {
        return plain_text(StatusCode::NOT_FOUND, "Change comparison unavailable.");
    };
    let Some(diff) = summary.diffs.get(&index) else {
        return plain_text(StatusCode::NOT_FOUND, "Change comparison unavailable.");
    };
    no_store_json(StatusCode::OK, diff.clone())
}

pub(crate) async fn api_changes_open(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::POST {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET, POST")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let action = params
        .get("action")
        .and_then(|v| v.first())
        .map(String::as_str)
        .unwrap_or("open");
    if action != "open" && action != "reveal" {
        return plain_text(StatusCode::BAD_REQUEST, "Invalid file action.");
    }
    let Some((session_id, seq, index)) = parse_changed_coordinates(&params) else {
        return plain_text(StatusCode::BAD_REQUEST, "Invalid changed file coordinates.");
    };
    if !server.desktop_environment().available() {
        return plain_text(StatusCode::CONFLICT, "Host desktop unavailable.");
    }
    let (cwd, declared_path) = if let Some(summary) = live_summary(session_id, seq).await {
        let Some(file) = summary.files.get(index) else {
            return plain_text(
                StatusCode::NOT_FOUND,
                "Changed file not found in this summary.",
            );
        };
        (summary.cwd, file.path.clone())
    } else {
        let Some(summary) = server.workspace_changes().get(session_id, seq) else {
            return plain_text(StatusCode::NOT_FOUND, "Change summary unavailable.");
        };
        let Some(declared_path) = summary
            .files
            .get(index)
            .and_then(|f| f.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
        else {
            return plain_text(
                StatusCode::NOT_FOUND,
                "Changed file not found in this summary.",
            );
        };
        (summary.cwd, declared_path)
    };
    let cwd_path = (!cwd.is_empty()).then(|| PathBuf::from(&cwd));
    let resolved = match girder_core::deliverables::resolve_session_regular_file(
        cwd_path.as_deref(),
        &declared_path,
    )
    .await
    {
        Ok(path) => path,
        Err(girder_core::deliverables::SessionFileError::Unmapped) => {
            return plain_text(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Path has no verified Host path.",
            );
        }
        Err(_) => {
            return plain_text(StatusCode::NOT_FOUND, "Changed file unavailable.");
        }
    };
    if !girder_core::e2b::host::has_verified_host_mapping() {
        let _ = resolved;
        return plain_text(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Path has no verified Host path.",
        );
    }
    let application = params
        .get("application")
        .and_then(|v| v.first())
        .map(String::as_str);
    open_or_probe_verified(&server, method, &resolved, action, application).await
}

async fn open_or_probe_verified(
    server: &RpcServer,
    method: Method,
    path: &Path,
    action: &str,
    application: Option<&str>,
) -> Response {
    if method == Method::GET {
        let environment = server.desktop_environment().clone();
        if !environment.available() {
            return no_store_json(StatusCode::OK, json!([]));
        }
        let path = path.to_path_buf();
        let applications = tokio::task::spawn_blocking(move || {
            girder_core::FileApplicationProber::applications(
                &girder_core::GioFileApplicationProber,
                &path,
                &environment,
            )
            .unwrap_or_default()
        })
        .await
        .unwrap_or_default();
        return no_store_json(
            StatusCode::OK,
            serde_json::to_value(applications).unwrap_or_else(|_| json!([])),
        );
    }
    let Ok(opener) = girder_core::SystemOpener::detect() else {
        return plain_text(StatusCode::CONFLICT, "Host desktop unavailable.");
    };
    let result = if action == "reveal" {
        girder_core::Opener::reveal(&opener, path)
    } else if let Some(application) = application.filter(|value| !value.trim().is_empty()) {
        let environment = server.desktop_environment().clone();
        let registered = tokio::task::spawn_blocking({
            let path = path.to_path_buf();
            move || {
                girder_core::FileApplicationProber::applications(
                    &girder_core::GioFileApplicationProber,
                    &path,
                    &environment,
                )
            }
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        if !registered.iter().any(|app| app.id == application) {
            return plain_text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to open file.");
        }
        girder_core::Opener::open_with_application(&opener, path, application)
    } else {
        girder_core::Opener::open(&opener, path)
    };
    match result {
        Ok(()) => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response()),
        Err(_) => plain_text(StatusCode::INTERNAL_SERVER_ERROR, "Failed to open file."),
    }
}

async fn viewed_session_files(
    server: &RpcServer,
    session_id: &str,
) -> Option<(Vec<girder_core::SessionEvent>, Option<PathBuf>)> {
    if let Some(live) = girder_core::deliverables::live_session(session_id) {
        let events = live.session.replay().await.ok()?;
        let cwd = session_cwd(
            server,
            session_id,
            &events,
            live.cwd.or_else(|| live.session.working_directory()),
        );
        return Some((events, cwd));
    }
    let catalog = server.session_catalog()?;
    let record = catalog.read(session_id).await?;
    let cwd = session_cwd(
        server,
        session_id,
        &record.events,
        catalog.working_directory(session_id),
    );
    Some((record.events, cwd))
}

fn session_cwd(
    server: &RpcServer,
    session_id: &str,
    events: &[girder_core::SessionEvent],
    recorded: Option<String>,
) -> Option<PathBuf> {
    girder_core::deliverables::cwd_from_events(events)
        .or(recorded)
        .or_else(|| {
            server
                .session_catalog()
                .and_then(|catalog| catalog.working_directory(session_id))
        })
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from)
        .or_else(|| server.workspace_root().map(Path::to_path_buf))
}

fn presented_path_at(event: &girder_core::SessionEvent, index: usize) -> Option<String> {
    let girder_core::SessionEvent::DeliverablesPresented {
        turn,
        call_id,
        files,
    } = event
    else {
        return None;
    };
    if !girder_core::deliverables::is_presented_data(*turn, call_id, files) {
        return None;
    }
    let file = files.get(index)?;
    if !girder_core::deliverables::is_presented_file(file) {
        return None;
    }
    file.get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
}

async fn live_summary(
    session_id: &str,
    seq: u64,
) -> Option<girder_core::deliverables::workspace_changes::WorkspaceChangesSummary> {
    girder_core::deliverables::workspace_changes_host()?
        .service
        .summary(session_id, seq)
        .await
}

/// Largest integer JavaScript `Number.isSafeInteger` accepts, matching upstream coordinates.
const MAX_SAFE_COORDINATE: u64 = 9_007_199_254_740_991;

fn parse_coordinate(params: &BTreeMap<String, Vec<String>>, key: &str) -> Option<usize> {
    let raw = params.get(key)?.first()?;
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = raw.parse::<u64>().ok()?;
    if value > MAX_SAFE_COORDINATE {
        return None;
    }
    usize::try_from(value).ok()
}

fn parse_changed_coordinates<'a>(
    params: &'a BTreeMap<String, Vec<String>>,
) -> Option<(&'a str, u64, usize)> {
    let session_id = params
        .get("sessionId")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())?;
    let seq = parse_coordinate(params, "seq")? as u64;
    let index = parse_coordinate(params, "index")?;
    Some((session_id, seq, index))
}

// ---------------------------------------------------------------------------
// 3. Plugin detail-file routes:
//    GET /api/plugin-market/detail-file
//    GET /api/plugin-manager/detail-file
// ---------------------------------------------------------------------------

pub(crate) async fn api_plugin_market_detail_file(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(document) = params
        .get("document")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return detail_not_found();
    };
    let Some(destination) = params
        .get("path")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return detail_not_found();
    };
    if let Some(image) =
        girder_core::boot::plugin_market_rpc::MarketCatalog::published_detail_image(
            document,
            destination,
        )
        .await
    {
        return detail_http_response(image, PUBLISHED_DETAIL_CSP);
    }
    let Some(resolved) = server
        .plugin_detail_files()
        .resolve_market(document, destination)
    else {
        return detail_not_found();
    };
    serve_detail_image(&resolved, "private, max-age=300").await
}

pub(crate) async fn api_plugin_manager_detail_file(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(bundle) = params
        .get("bundle")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return detail_not_found();
    };
    let Some(document) = params
        .get("document")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return detail_not_found();
    };
    let Some(destination) = params
        .get("path")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
    else {
        return detail_not_found();
    };
    if let Some(image) =
        girder_core::boot::plugin_entries::published_bundle_image(bundle, document, destination)
    {
        return detail_http_response(image, PUBLISHED_DETAIL_CSP);
    }
    let Some(resolved) =
        server
            .plugin_detail_files()
            .resolve_manager(bundle, document, destination)
    else {
        return detail_not_found();
    };
    serve_detail_image(&resolved, "no-store").await
}

fn detail_http_response(
    image: girder_core::boot::market_net::DetailImageHttp,
    csp: &str,
) -> Response {
    let status = StatusCode::from_u16(image.status).unwrap_or(StatusCode::BAD_GATEWAY);
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, image.content_type)
        .header(header::CONTENT_LENGTH, image.body.len().to_string())
        .header(header::CACHE_CONTROL, image.cache_control)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", csp)
        .body(Body::from(image.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn serve_detail_image(path: &Path, cache_control: &'static str) -> Response {
    let Some(mime) = detail_image_mime(path) else {
        return detail_not_found();
    };
    let Ok(meta) = tokio::fs::metadata(path).await else {
        return detail_not_found();
    };
    if !meta.is_file() {
        return detail_not_found();
    }
    if meta.len() > DEFAULT_MAX_FILE_BYTES {
        return Response::builder()
            .status(StatusCode::PAYLOAD_TOO_LARGE)
            .header(header::CACHE_CONTROL, "no-store")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::PAYLOAD_TOO_LARGE.into_response());
    }
    let Ok(bytes) = tokio::fs::read(path).await else {
        return detail_not_found();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, bytes.len().to_string())
        .header(header::CACHE_CONTROL, cache_control)
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", DETAIL_CSP)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn detail_not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NOT_FOUND.into_response())
}

fn detail_image_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "avif" => Some("image/avif"),
        "svg" => Some("image/svg+xml"),
        _ => None,
    }
}

fn strip_query_and_fragment(input: &str) -> &str {
    let no_frag = input.split('#').next().unwrap_or(input);
    no_frag.split('?').next().unwrap_or(no_frag)
}

fn resolve_detail_image_path(root: &Path, doc_rel: &Path, destination: &str) -> Option<PathBuf> {
    let cleaned = strip_query_and_fragment(destination).trim();
    if cleaned.is_empty() || cleaned.contains('\0') {
        return None;
    }
    let candidate = if let Some(from_root) = cleaned.strip_prefix('/') {
        PathBuf::from(from_root)
    } else {
        let doc_dir = doc_rel.parent().unwrap_or_else(|| Path::new(""));
        doc_dir.join(cleaned)
    };
    let normalized = normalize_relative_within_root(&candidate)?;
    let full = root.join(normalized);
    let canon_root = std::fs::canonicalize(root).ok()?;
    let canon_full = std::fs::canonicalize(&full).ok()?;
    if !canon_full.starts_with(&canon_root) {
        return None;
    }
    Some(canon_full)
}

fn normalize_relative_within_root(path: &Path) -> Option<PathBuf> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut out = PathBuf::new();
    for part in parts {
        out.push(part);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// 4. Remote connection & pairing routes:
//    POST /?login=qr
//    GET/HEAD /pairing/client.js
//    POST /pairing/request | /pairing/status | /pairing/cancel
// ---------------------------------------------------------------------------

pub(crate) fn is_qr_login_uri(uri: &Uri) -> bool {
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(modes) = params.get("login") else {
        return false;
    };
    modes.len() == 1 && modes[0] == "qr" && !params.contains_key("token")
}

pub(crate) async fn remote_qr_login(State(server): State<RpcServer>, request: Request) -> Response {
    if !is_qr_login_uri(request.uri()) {
        return qr_empty(StatusCode::METHOD_NOT_ALLOWED);
    }
    let headers = request.headers().clone();
    let essence = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase());
    if essence.as_deref() != Some("text/plain") {
        return qr_empty(StatusCode::BAD_REQUEST);
    }
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        && len > QR_TOKEN_LEN
    {
        return qr_empty(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let body = match read_bounded_body(request, QR_TOKEN_LEN).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => return qr_empty(StatusCode::PAYLOAD_TOO_LARGE),
        Err(BodyReadError::Failed) => return qr_empty(StatusCode::GONE),
    };
    let Ok(token) = String::from_utf8(body) else {
        return qr_empty(StatusCode::BAD_REQUEST);
    };
    if !is_base64url_43(&token) {
        return qr_empty(StatusCode::BAD_REQUEST);
    }
    if !server.remote_connection().consume_ticket(&token) {
        return Response::builder()
            .status(StatusCode::GONE)
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .header("referrer-policy", "no-referrer")
            .header("x-content-type-options", "nosniff")
            .header("content-security-policy", QR_CSP)
            .body(Body::from(r#"{"code":"invalid-or-expired"}"#))
            .unwrap_or_else(|_| StatusCode::GONE.into_response());
    }
    let Some(auth) = server.browser_auth_ref() else {
        return qr_empty(StatusCode::FORBIDDEN);
    };
    let Some(cookie) = auth.issue_browser_cookie(&headers, server.is_tls(), now_millis()) else {
        return qr_empty(StatusCode::FORBIDDEN);
    };
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::SET_COOKIE, cookie)
        .header(header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", QR_CSP)
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
}

fn qr_empty(status: StatusCode) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header("referrer-policy", "no-referrer")
        .header("x-content-type-options", "nosniff")
        .header("content-security-policy", QR_CSP)
        .body(Body::empty())
        .unwrap_or_else(|_| status.into_response())
}

const PAIRING_CLIENT_JS: &str = r#"(function(){
if(typeof customElements==='undefined'||customElements.get('dsh-device-pairing'))return;
function randBase64Url(){const a=new Uint8Array(32);crypto.getRandomValues(a);let s='';for(let i=0;i<a.length;i++)s+=String.fromCharCode(a[i]);return btoa(s).replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/,'');}
class DshDevicePairing extends HTMLElement{
  connectedCallback(){
    if(this.dataset.mounted)return;this.dataset.mounted='1';
    const btn=document.createElement('button');btn.type='button';btn.textContent='Request Device Pairing';
    const out=document.createElement('p');out.setAttribute('role','status');
    this.append(btn,out);
    btn.addEventListener('click',async()=>{
      btn.disabled=true;
      const id=crypto.randomUUID();const secret=randBase64Url();
      try{
        const res=await fetch('./pairing/request',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({id,secret}),credentials:'same-origin',cache:'no-store'});
        const data=await res.json();
        if(!res.ok){out.textContent=data.status||'unavailable';btn.disabled=false;return;}
        out.textContent='Pairing code: '+data.code;
        const pollMs=Math.max(500,Number(data.pollIntervalMs)||2000);
        const timer=setInterval(async()=>{
          try{
            const sr=await fetch('./pairing/status',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify({id,secret}),credentials:'same-origin',cache:'no-store'});
            const sd=await sr.json();
            if(sd.status==='completed'){clearInterval(timer);location.replace('./');}
            else if(sd.status==='denied'||sd.status==='cancelled'||sd.status==='expired'||sd.status==='unavailable'){clearInterval(timer);out.textContent=sd.status;btn.disabled=false;}
          }catch(_){}
        },pollMs);
      }catch(_){out.textContent='unavailable';btn.disabled=false;}
    });
  }
}
customElements.define('dsh-device-pairing',DshDevicePairing);
})();
"#;

pub(crate) async fn pairing_client_js(method: Method) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET, HEAD")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(PAIRING_CLIENT_JS)
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/javascript; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

pub(crate) async fn pairing_request(State(server): State<RpcServer>, request: Request) -> Response {
    handle_pairing_op(server, request, PairingOp::Request).await
}

pub(crate) async fn pairing_status(State(server): State<RpcServer>, request: Request) -> Response {
    handle_pairing_op(server, request, PairingOp::Status).await
}

pub(crate) async fn pairing_cancel(State(server): State<RpcServer>, request: Request) -> Response {
    handle_pairing_op(server, request, PairingOp::Cancel).await
}

#[derive(Clone, Copy)]
enum PairingOp {
    Request,
    Status,
    Cancel,
}

async fn handle_pairing_op(server: RpcServer, request: Request, op: PairingOp) -> Response {
    if request.method() != Method::POST {
        return pairing_json(
            StatusCode::METHOD_NOT_ALLOWED,
            json!({ "status": "invalid" }),
            Some((header::ALLOW, "POST")),
        );
    }
    let headers = request.headers().clone();
    let essence = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase());
    if essence.as_deref() != Some("application/json") {
        return pairing_json(
            StatusCode::BAD_REQUEST,
            json!({ "status": "invalid" }),
            None,
        );
    }
    let bytes = match read_bounded_body(request, MAX_PAIRING_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(BodyReadError::TooLarge) => {
            return pairing_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "status": "invalid" }),
                None,
            );
        }
        Err(BodyReadError::Failed) => {
            return pairing_json(
                StatusCode::BAD_REQUEST,
                json!({ "status": "invalid" }),
                None,
            );
        }
    };
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return pairing_json(
            StatusCode::BAD_REQUEST,
            json!({ "status": "invalid" }),
            None,
        );
    };
    let Some((id, secret)) = parse_pairing_ticket_input(&parsed) else {
        return pairing_json(
            StatusCode::BAD_REQUEST,
            json!({ "status": "invalid" }),
            None,
        );
    };
    let scheme = if server.is_tls() { "https" } else { "http" };
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return pairing_json(
            StatusCode::BAD_REQUEST,
            json!({ "status": "invalid" }),
            None,
        );
    };
    let authority = url::Url::parse(&format!("{scheme}://{host}"))
        .map(|u| u.origin().ascii_serialization())
        .unwrap_or_else(|_| format!("{scheme}://{host}"));

    match op {
        PairingOp::Request => {
            match server
                .remote_connection()
                .create_pairing_request_with_credentials(authority, None, id, secret)
            {
                Ok(ticket) => pairing_json(
                    StatusCode::OK,
                    serde_json::to_value(ticket).unwrap_or_else(|_| json!({})),
                    None,
                ),
                Err(_) => pairing_json(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({ "status": "busy" }),
                    None,
                ),
            }
        }
        PairingOp::Status => {
            let (status, should_issue_cookie) = server
                .remote_connection()
                .poll_pairing_status(&id, &secret, &authority);
            if should_issue_cookie {
                let cookie = server.browser_auth_ref().and_then(|auth| {
                    auth.issue_browser_cookie(&headers, server.is_tls(), now_millis())
                });
                if let Some(cookie) = cookie {
                    return pairing_json(
                        StatusCode::OK,
                        json!({ "status": "completed" }),
                        Some((header::SET_COOKIE, &cookie)),
                    );
                }
                return pairing_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "status": "unavailable" }),
                    None,
                );
            }
            let code = match status {
                girder_core::PairingStatus::SlowDown => StatusCode::TOO_MANY_REQUESTS,
                girder_core::PairingStatus::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::OK,
            };
            pairing_json(code, json!({ "status": status.as_str() }), None)
        }
        PairingOp::Cancel => {
            let status = server
                .remote_connection()
                .cancel_pairing_request(&id, &secret);
            let code = match status {
                girder_core::PairingStatus::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::OK,
            };
            pairing_json(code, json!({ "status": status.as_str() }), None)
        }
    }
}

fn parse_pairing_ticket_input(value: &Value) -> Option<(String, String)> {
    let obj = value.as_object()?;
    if obj.len() != 2 {
        return None;
    }
    let id = obj.get("id")?.as_str()?;
    let secret = obj.get("secret")?.as_str()?;
    if !is_uuid_like(id) || !is_base64url_43(secret) {
        return None;
    }
    Some((id.to_owned(), secret.to_owned()))
}

fn is_uuid_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (i, &b) in bytes.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if b != b'-' {
                    return false;
                }
            }
            _ => {
                if !b.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn is_base64url_43(s: &str) -> bool {
    s.len() == QR_TOKEN_LEN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn pairing_json(
    status: StatusCode,
    body: Value,
    extra: Option<(header::HeaderName, &str)>,
) -> Response {
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store");
    if let Some((name, value)) = extra
        && let Ok(val) = HeaderValue::from_str(value)
    {
        builder = builder.header(name, val);
    }
    builder
        .body(Body::from(body.to_string()))
        .unwrap_or_else(|_| status.into_response())
}

// ---------------------------------------------------------------------------
// 5. MCP OAuth callback: GET /mcp/oauth/callback/{key}
// ---------------------------------------------------------------------------

fn connector_oauth_fallback(state: &str, code: Option<&str>) -> Response {
    let Some(code) = code else {
        return oauth_html(StatusCode::GONE, OAUTH_INCOMPLETE_HTML);
    };
    match girder_core::connector_oauth::global().complete_with_code(state, code) {
        Ok(_) => oauth_html(StatusCode::OK, OAUTH_RECEIVED_HTML),
        Err(_) => oauth_html(StatusCode::GONE, OAUTH_INCOMPLETE_HTML),
    }
}

const OAUTH_RECEIVED_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>DSH</title><style>body{font:15px/1.6 system-ui,sans-serif;max-width:32em;margin:20vh auto;padding:0 1em}</style></head><body><p>已收到授权。可以关闭此页，回到 DSH 查看连接结果。</p><p>Authorization received. You can close this page and check the connection in DSH.</p></body></html>";
const OAUTH_INCOMPLETE_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\"><title>DSH</title><style>body{font:15px/1.6 system-ui,sans-serif;max-width:32em;margin:20vh auto;padding:0 1em}</style></head><body><p>授权未完成。请回到 DSH 重试。</p><p>Authorization was not completed. Return to DSH to try again.</p></body></html>";

pub(crate) async fn mcp_oauth_callback(
    State(server): State<RpcServer>,
    AxumPath(key_hash): AxumPath<String>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return oauth_html(StatusCode::BAD_REQUEST, OAUTH_INCOMPLETE_HTML);
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let states = params.get("state").map(Vec::as_slice).unwrap_or(&[]);
    let codes = params.get("code").map(Vec::as_slice).unwrap_or(&[]);
    let errors = params.get("error").map(Vec::as_slice).unwrap_or(&[]);
    let isses = params.get("iss").map(Vec::as_slice).unwrap_or(&[]);
    if states.len() != 1
        || codes.len() > 1
        || errors.len() > 1
        || isses.len() > 1
        || codes.is_empty() == errors.is_empty()
        || codes.first().is_some_and(String::is_empty)
        || errors.first().is_some_and(String::is_empty)
    {
        return oauth_html(StatusCode::BAD_REQUEST, OAUTH_INCOMPLETE_HTML);
    }
    let received_state = &states[0];
    if let Some(ok) = girder_core::mcp::oauth::complete_http(
        &key_hash,
        received_state,
        codes.first().map(String::as_str),
        isses.first().cloned(),
        errors.first().map(String::as_str),
    ) {
        return if ok {
            oauth_html(StatusCode::OK, OAUTH_RECEIVED_HTML)
        } else {
            oauth_html(StatusCode::BAD_REQUEST, OAUTH_INCOMPLETE_HTML)
        };
    }
    let outcome = {
        let mut slots = server
            .mcp_oauth_callbacks()
            .slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = slots.get_mut(&key_hash) else {
            drop(slots);
            return connector_oauth_fallback(received_state, codes.first().map(String::as_str));
        };
        let state_ok = received_state.len() == slot.expected_state.len()
            && bool::from(
                received_state
                    .as_bytes()
                    .ct_eq(slot.expected_state.as_bytes()),
            );
        if !state_ok {
            return oauth_html(StatusCode::BAD_REQUEST, OAUTH_INCOMPLETE_HTML);
        }
        if slot.consumed {
            return oauth_html(StatusCode::GONE, OAUTH_INCOMPLETE_HTML);
        }
        slot.consumed = true;
        let sender = slot.sender.take();
        if let Some(code) = codes.first() {
            if let Some(tx) = sender {
                let _ = tx.send(Ok(McpOAuthCallbackOutcome {
                    code: code.clone(),
                    iss: isses.first().cloned(),
                }));
            }
            true
        } else {
            let err = errors
                .first()
                .cloned()
                .unwrap_or_else(|| "oauth_error".to_owned());
            if let Some(tx) = sender {
                let _ = tx.send(Err(err));
            }
            false
        }
    };
    if outcome {
        oauth_html(StatusCode::OK, OAUTH_RECEIVED_HTML)
    } else {
        oauth_html(StatusCode::OK, OAUTH_INCOMPLETE_HTML)
    }
}

fn oauth_html(status: StatusCode, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .header("content-security-policy", OAUTH_CALLBACK_CSP)
        .body(Body::from(body))
        .unwrap_or_else(|_| status.into_response())
}

// ---------------------------------------------------------------------------
// Shared utilities
// ---------------------------------------------------------------------------

enum BodyReadError {
    TooLarge,
    Failed,
}

async fn read_bounded_body(request: Request, max_bytes: usize) -> Result<Vec<u8>, BodyReadError> {
    let mut out = Vec::new();
    let mut stream = request.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| BodyReadError::Failed)?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(BodyReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn parse_query_pairs(query: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        out.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    out
}

fn plain_text(status: StatusCode, text: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from(text))
        .unwrap_or_else(|_| status.into_response())
}

fn no_store_json(status: StatusCode, value: Value) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(value.to_string()))
        .unwrap_or_else(|_| status.into_response())
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn mime_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json; charset=utf-8",
        Some("txt" | "log" | "md" | "markdown") => "text/plain; charset=utf-8",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("xml") => "application/xml",
        Some("csv") => "text/csv; charset=utf-8",
        Some("mp3") => "audio/mpeg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------------------
// Session log ZIP export: GET /api/session/export?sessionId=
// ---------------------------------------------------------------------------

/// Serves a ZIP archive of one session's JSONL log (attachments when the catalog exposes them).
pub(crate) async fn api_session_export(
    State(server): State<RpcServer>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return plain_file_error(method, StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    let params = parse_query_pairs(uri.query().unwrap_or(""));
    let Some(session_id) = params
        .get("sessionId")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|id| !id.is_empty())
    else {
        return plain_file_error(method, StatusCode::BAD_REQUEST, "missing sessionId");
    };
    let Some(catalog) = server.session_catalog().cloned() else {
        return plain_file_error(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "no session catalog",
        );
    };
    let Some(record) = catalog.read(session_id).await else {
        return plain_file_error(method, StatusCode::NOT_FOUND, "session not found");
    };
    let root_header = catalog
        .session_header(session_id)
        .map(|meta| girder_core::ExportSessionHeader::from_meta(session_id, &meta))
        .unwrap_or_else(|| girder_core::ExportSessionHeader::minimal(session_id));

    // Collect subagent-origin children whose parent is this session.
    let mut subagents = Vec::new();
    for listed in catalog.list().await {
        let Some(meta) = catalog.session_header(&listed.id) else {
            continue;
        };
        if meta.origin.as_deref() != Some("subagent") {
            continue;
        }
        if meta.parent_session.as_deref() != Some(session_id) {
            continue;
        }
        let Some(child) = catalog.read(&listed.id).await else {
            continue;
        };
        subagents.push(girder_core::SubagentExportLog {
            header: girder_core::ExportSessionHeader::from_meta(&listed.id, &meta),
            events: child.events,
        });
    }
    let mut media_ids = girder_core::attachment_ids_in_events(&record.events);
    for child in &subagents {
        media_ids.extend(girder_core::attachment_ids_in_events(&child.events));
    }
    media_ids.sort();
    media_ids.dedup();

    let zip = match server.file_uploads() {
        Some(uploads) => {
            use girder_core::ImageShelf;
            let mut media_owned: Vec<(String, Vec<u8>, String)> = Vec::new();
            let mut files_owned: Vec<(String, Vec<u8>, String)> = Vec::new();
            let mut missing: Vec<girder_core::MissingAttachment> = Vec::new();
            for id in &media_ids {
                if let Some(image) = uploads.attachments.fetch(id) {
                    let ext = match image.media_type.as_str() {
                        "image/png" => "png",
                        "image/jpeg" => "jpg",
                        "image/webp" => "webp",
                        "image/gif" => "gif",
                        other => other.rsplit('/').next().unwrap_or("bin"),
                    };
                    media_owned.push((id.clone(), image.data, ext.to_owned()));
                } else if let Some(file) = uploads.attachments.fetch_file(id) {
                    if let Some(path) = uploads.attachments.file_host_path(id) {
                        match std::fs::read(&path) {
                            Ok(bytes) => files_owned.push((id.clone(), bytes, file.name)),
                            Err(_) => missing.push(girder_core::MissingAttachment {
                                path: girder_core::file_entry_path(id, &file.name),
                                reason: "File attachment object is missing.".to_owned(),
                            }),
                        }
                    } else {
                        missing.push(girder_core::MissingAttachment {
                            path: girder_core::file_entry_path(id, &file.name),
                            reason: "File attachment object is missing.".to_owned(),
                        });
                    }
                } else {
                    missing.push(girder_core::MissingAttachment {
                        path: format!("media/{id}"),
                        reason: "Attachment object is missing.".to_owned(),
                    });
                }
            }
            let media_refs: Vec<(String, Vec<u8>, &str)> = media_owned
                .iter()
                .map(|(id, bytes, ext)| (id.clone(), bytes.clone(), ext.as_str()))
                .collect();
            let file_refs: Vec<(String, Vec<u8>, &str)> = files_owned
                .iter()
                .map(|(id, bytes, name)| (id.clone(), bytes.clone(), name.as_str()))
                .collect();
            girder_core::session_log_zip_bundle(
                &root_header,
                &record.events,
                &subagents,
                &media_refs,
                &file_refs,
                &missing,
            )
        }
        None => {
            let missing: Vec<girder_core::MissingAttachment> = media_ids
                .iter()
                .map(|id| girder_core::MissingAttachment {
                    path: format!("media/{id}"),
                    reason: "Attachment object is missing.".to_owned(),
                })
                .collect();
            girder_core::session_log_zip_bundle(
                &root_header,
                &record.events,
                &subagents,
                &[],
                &[],
                &missing,
            )
        }
    };
    let filename = girder_core::session_log_zip_filename(session_id);
    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/zip")
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            )
            .header(header::CONTENT_LENGTH, zip.len())
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/zip")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{filename}\""),
        )
        .body(Body::from(zip))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
