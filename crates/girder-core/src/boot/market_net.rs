//! Network and git reads for a plugin market index and its detail documents.
//!
//! [`crate::boot::plugin_market`] parses a document it has already been given. This module is how
//! that document is obtained: an HTTP(S) body with a timeout and no redirects, a `file:` read, or
//! a partial git clone of a `git+https` / `git+ssh` index. Detail text follows the same order as
//! upstream: a locale `meta.detail`, then a package README, then the repository README. `{status:
//! none}` is returned only after those reads miss. A transport failure is `detail-unavailable`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::boot::plugin_market::{MarketPlugin, MarketRepository, MarketSource, MarketVersion};

/// Bytes one URL read returned.
#[derive(Clone, Debug)]
pub struct FetchedBody {
    /// HTTP status, `200` for a file read, or `0` when the transport itself failed.
    pub status: u16,
    /// The body, empty when there is none.
    pub bytes: Vec<u8>,
    /// Why the transport failed, already scrubbed of userinfo.
    pub error: String,
}

impl FetchedBody {
    /// A successful body.
    #[must_use]
    pub fn ok(bytes: Vec<u8>) -> Self {
        Self {
            status: 200,
            bytes,
            error: String::new(),
        }
    }

    /// An HTTP status with no body.
    #[must_use]
    pub fn status(status: u16) -> Self {
        Self {
            status,
            bytes: Vec::new(),
            error: String::new(),
        }
    }

    /// A transport failure.
    #[must_use]
    pub fn fail(error: impl Into<String>) -> Self {
        Self {
            status: 0,
            bytes: Vec::new(),
            error: scrub_listed_url(&error.into()),
        }
    }
}

/// A caller-supplied read, so a test can answer without a registry.
pub type BodyFetch = std::sync::Arc<dyn Fn(&str, u64) -> FetchedBody + Send + Sync>;

/// Replace URL userinfo with `***` so a listed error cannot echo a credential.
#[must_use]
pub fn scrub_listed_url(text: &str) -> String {
    scrub_chars(text)
}

fn scrub_chars(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        out.push_str(&rest[..at + 3]);
        rest = &rest[at + 3..];
        let end = rest.find(['/', '?', '#', ' ', '\n']).unwrap_or(rest.len());
        let host = &rest[..end];
        if let Some(user) = host.rfind('@') {
            out.push_str("***@");
            out.push_str(&host[user + 1..]);
        } else {
            out.push_str(host);
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

const INDEX_MAX: u64 = 2 * 1024 * 1024;
const DOCUMENT_MAX: u64 = 1024 * 1024;
const IMAGE_MAX: u64 = 10 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const GIT_TIMEOUT: Duration = Duration::from_secs(20);

/// Read one index or file URL. `git+` addresses go through git. `file:` reads the disk. Anything
/// else is HTTP(S), and a redirect is an error rather than a second request.
pub async fn load_url(custom: Option<&BodyFetch>, url: &str, max_bytes: u64) -> FetchedBody {
    if let Some(custom) = custom {
        return custom(url, max_bytes);
    }
    if url.starts_with("git+") {
        let url = url.to_owned();
        let joined = tokio::task::spawn_blocking(move || read_git_index(&url, max_bytes)).await;
        return match joined {
            Ok(Ok(bytes)) => FetchedBody::ok(bytes),
            Ok(Err(error)) => FetchedBody::fail(error),
            Err(error) => FetchedBody::fail(error.to_string()),
        };
    }
    if let Some(path) = file_url_path(url) {
        return match std::fs::read(&path) {
            Ok(bytes) if bytes.len() as u64 > max_bytes => {
                FetchedBody::fail(format!("body exceeds {max_bytes} bytes"))
            }
            Ok(bytes) => FetchedBody::ok(bytes),
            Err(error) => FetchedBody::fail(error.to_string()),
        };
    }
    http_get(url, max_bytes).await
}

async fn http_get(url: &str, max_bytes: u64) -> FetchedBody {
    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FETCH_TIMEOUT)
        .build()
    {
        Ok(client) => client,
        Err(error) => return FetchedBody::fail(error.to_string()),
    };
    let response = match client
        .get(url)
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => return FetchedBody::fail(error.to_string()),
    };
    let status = response.status().as_u16();
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return FetchedBody {
            status,
            bytes: Vec::new(),
            error: format!("body exceeds {max_bytes} bytes"),
        };
    }
    if !(200..300).contains(&status) {
        return FetchedBody {
            status,
            bytes: Vec::new(),
            error: format!("HTTP {status}"),
        };
    }
    match response.bytes().await {
        Ok(bytes) if bytes.len() as u64 > max_bytes => FetchedBody {
            status,
            bytes: Vec::new(),
            error: format!("body exceeds {max_bytes} bytes"),
        },
        Ok(bytes) => FetchedBody::ok(bytes.to_vec()),
        Err(error) => FetchedBody::fail(error.to_string()),
    }
}

fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = rest.split(['?', '#']).next().unwrap_or(rest);
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

/// One detail document a later image request can open.
#[derive(Clone, Debug)]
pub struct StoredDetail {
    /// `files.key` in the document id.
    pub key: String,
    /// Repository-or-package-relative path of the markdown file.
    pub path: String,
    /// Where the bytes came from.
    pub source: DetailOrigin,
}

/// Where a stored detail's sibling images are read.
#[derive(Clone, Debug)]
pub enum DetailOrigin {
    /// A public npm package version.
    Npm { name: String, version: String },
    /// A git commit.
    Git {
        repository: String,
        commit: String,
        directory: String,
    },
}

/// The JSON `readEntryDetail` returns, plus the document to keep for images.
#[derive(Clone, Debug)]
pub struct LoadedDetail {
    /// `{status: found|none, ...}`.
    pub value: Value,
    /// Present when a document was actually read.
    pub stored: Option<StoredDetail>,
}

/// Read one listed version's long description.
///
/// # Errors
///
/// A transport failure. A 404 is not an error: it is `{status: none}` or the next candidate.
pub async fn load_entry_detail(
    custom: Option<&BodyFetch>,
    plugin: &MarketPlugin,
    version: &MarketVersion,
    languages: &[String],
) -> Result<LoadedDetail, String> {
    let repository = plugin.repository.clone();
    match &version.source {
        MarketSource::Git { url, commit, path } => {
            let directory = path.clone().unwrap_or_default();
            let source = DetailOrigin::Git {
                repository: url.clone(),
                commit: commit.clone(),
                directory: directory.clone(),
            };
            read_from_files(custom, &source, &directory, languages, repository.as_ref()).await
        }
        MarketSource::Npm { registry } => {
            if is_public_registry(registry.as_deref()) {
                let source = DetailOrigin::Npm {
                    name: plugin.name.clone(),
                    version: version.version.clone(),
                };
                read_from_files(custom, &source, "", languages, repository.as_ref()).await
            } else if let Some(repository) = repository.as_ref() {
                read_repository(custom, repository, languages).await
            } else {
                Ok(none())
            }
        }
    }
}

fn is_public_registry(registry: Option<&str>) -> bool {
    match registry {
        None => true,
        Some(url) => {
            let host = url
                .split("://")
                .nth(1)
                .unwrap_or(url)
                .split('/')
                .next()
                .unwrap_or(url);
            host == "registry.npmjs.org" || host == "registry.npmmirror.com"
        }
    }
}

fn none() -> LoadedDetail {
    LoadedDetail {
        value: json!({ "status": "none" }),
        stored: None,
    }
}

async fn read_from_files(
    custom: Option<&BodyFetch>,
    source: &DetailOrigin,
    directory: &str,
    languages: &[String],
    repository: Option<&MarketRepository>,
) -> Result<LoadedDetail, String> {
    for language in languages {
        let locale = join_rel(directory, &format!("locale/{language}.json"));
        match read_source(custom, source, &locale, DOCUMENT_MAX).await? {
            None => {}
            Some(bytes) => {
                if let Some(detail) = locale_detail_path(&bytes) {
                    let path = join_rel(directory, &detail);
                    let markdown = read_source(custom, source, &path, DOCUMENT_MAX)
                        .await?
                        .ok_or_else(|| {
                            format!(
                                "plugin-market/detail-unavailable: {path}, named by meta.detail, does not exist"
                            )
                        })?;
                    return Ok(found(source, &path, "locale", &markdown));
                }
            }
        }
    }
    for name in [
        "README.md",
        "readme.md",
        "Readme.md",
        "README.markdown",
        "README",
    ] {
        let path = join_rel(directory, name);
        if let Some(bytes) = read_source(custom, source, &path, DOCUMENT_MAX).await? {
            return Ok(found(source, &path, "readme", &bytes));
        }
    }
    if let Some(repository) = repository {
        return read_repository(custom, repository, languages).await;
    }
    Ok(none())
}

async fn read_repository(
    custom: Option<&BodyFetch>,
    repository: &MarketRepository,
    languages: &[String],
) -> Result<LoadedDetail, String> {
    let Some(clone) = git_clone_url(&repository.url) else {
        return Ok(none());
    };
    let directory = repository.directory.clone().unwrap_or_default();
    let source = DetailOrigin::Git {
        repository: clone,
        commit: "HEAD".to_owned(),
        directory: directory.clone(),
    };
    // The repository README is the last source. Locale files inside it are not a second package.
    let _ = languages;
    for name in [
        "README.md",
        "readme.md",
        "Readme.md",
        "README.markdown",
        "README",
    ] {
        let path = join_rel(&directory, name);
        if let Some(bytes) = read_source(custom, &source, &path, DOCUMENT_MAX).await? {
            return Ok(found(&source, &path, "repository", &bytes));
        }
    }
    Ok(none())
}

fn locale_detail_path(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let value: Value = serde_json::from_str(&text).ok()?;
    let detail = value.pointer("/meta/detail")?.as_str()?;
    if detail.is_empty() || detail.contains("..") || detail.starts_with('/') {
        return None;
    }
    Some(detail.to_owned())
}

fn found(source: &DetailOrigin, path: &str, origin: &str, bytes: &[u8]) -> LoadedDetail {
    let key = source_key(source);
    let markdown = String::from_utf8_lossy(bytes)
        .trim_start_matches('\u{feff}')
        .to_owned();
    let document = document_id(&key, path);
    LoadedDetail {
        value: json!({
            "status": "found",
            "origin": origin,
            "markdown": markdown,
            "document": document,
        }),
        stored: Some(StoredDetail {
            key,
            path: path.to_owned(),
            source: source.clone(),
        }),
    }
}

fn source_key(source: &DetailOrigin) -> String {
    match source {
        DetailOrigin::Npm { name, version } => format!("npm:{name}@{version}"),
        DetailOrigin::Git {
            repository, commit, ..
        } => format!("git:{repository}@{commit}"),
    }
}

pub fn document_id(key: &str, path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    hasher.update([0]);
    hasher.update(path.as_bytes());
    hex::encode(hasher.finalize())[..32].to_owned()
}

fn join_rel(directory: &str, name: &str) -> String {
    let directory = directory.trim_matches('/');
    if directory.is_empty() {
        name.trim_start_matches('/').to_owned()
    } else {
        format!("{directory}/{}", name.trim_start_matches('/'))
    }
}

async fn read_source(
    custom: Option<&BodyFetch>,
    source: &DetailOrigin,
    path: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    match source {
        DetailOrigin::Npm { name, version } => {
            read_npm_file(custom, name, version, path, max_bytes).await
        }
        DetailOrigin::Git {
            repository,
            commit,
            directory: _,
        } => {
            if custom.is_some() {
                let url = format!("git-blob://{repository}?commit={commit}&path={path}");
                return status_bytes(&load_url(custom, &url, max_bytes).await);
            }
            let repository = repository.clone();
            let commit = commit.clone();
            let path = path.to_owned();
            let joined = tokio::task::spawn_blocking(move || {
                read_git_blob(&repository, &commit, &path, max_bytes)
            })
            .await
            .map_err(|error| format!("plugin-market/detail-unavailable: {error}"))?;
            match joined {
                Ok(Some(bytes)) => Ok(Some(bytes)),
                Ok(None) => Ok(None),
                Err(error) => Err(format!("plugin-market/detail-unavailable: {error}")),
            }
        }
    }
}

fn status_bytes(body: &FetchedBody) -> Result<Option<Vec<u8>>, String> {
    if body.status == 200 {
        return Ok(Some(body.bytes.clone()));
    }
    if body.status == 404 {
        return Ok(None);
    }
    if body.error.contains("exceeds") {
        return Err(format!("plugin-market/detail-unavailable: {}", body.error));
    }
    Err(format!(
        "plugin-market/detail-unavailable: {}",
        if body.error.is_empty() {
            format!("HTTP {}", body.status)
        } else {
            body.error.clone()
        }
    ))
}

async fn read_npm_file(
    custom: Option<&BodyFetch>,
    name: &str,
    version: &str,
    path: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    let mut failures = Vec::new();
    for url in npm_file_urls(name, version, path) {
        let body = load_url(custom, &url, max_bytes).await;
        if body.status == 200 {
            return Ok(Some(body.bytes));
        }
        if body.status == 404 {
            return Ok(None);
        }
        if body.error.contains("exceeds") {
            return Err(format!("plugin-market/detail-unavailable: {}", body.error));
        }
        let reason = if body.error.is_empty() {
            format!("HTTP {}", body.status)
        } else {
            body.error
        };
        failures.push(format!("{url}: {reason}"));
    }
    Err(format!(
        "plugin-market/detail-unavailable: {}",
        failures.join("; ")
    ))
}

/// Public npm file CDNs, in upstream's default order.
#[must_use]
pub fn npm_file_urls(name: &str, version: &str, path: &str) -> Vec<String> {
    let encoded = encode_path(path);
    vec![
        format!("https://cdn.jsdelivr.net/npm/{name}@{version}/{encoded}"),
        format!("https://unpkg.com/{name}@{version}/{encoded}"),
        format!("https://registry.npmmirror.com/{name}/{version}/files/{encoded}"),
    ]
}

fn encode_path(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            let mut out = String::new();
            for byte in segment.bytes() {
                if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                    out.push(byte as char);
                } else {
                    out.push_str(&format!("%{byte:02X}"));
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn git_clone_url(page: &str) -> Option<String> {
    let trimmed = page.trim().trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        let mut path = rest.trim_end_matches(".git").to_owned();
        if path.split('/').count() < 2 {
            return None;
        }
        path.push_str(".git");
        return Some(format!("https://github.com/{path}"));
    }
    if trimmed.starts_with("https://")
        || trimmed.starts_with("ssh://")
        || trimmed.starts_with("git@")
    {
        return Some(trimmed.to_owned());
    }
    None
}

/// HTTP answer for one detail image.
#[derive(Clone, Debug)]
pub struct DetailImageHttp {
    /// Status code.
    pub status: u16,
    /// `Content-Type`.
    pub content_type: String,
    /// `Cache-Control`. Success keeps the caller's policy; failures are `no-store`.
    pub cache_control: String,
    /// Body. Failures carry the reason as text.
    pub body: Vec<u8>,
}

impl DetailImageHttp {
    fn failure(status: u16, reason: &str) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8".to_owned(),
            cache_control: "no-store".to_owned(),
            body: reason.as_bytes().to_vec(),
        }
    }

    fn image(bytes: Vec<u8>, media: &str, cache_control: &str) -> Self {
        Self {
            status: 200,
            content_type: media.to_owned(),
            cache_control: cache_control.to_owned(),
            body: bytes,
        }
    }
}

/// Resolve an image beside a stored detail. `None` means this catalog does not know `id`.
pub async fn stored_image(
    custom: Option<&BodyFetch>,
    stored: &StoredDetail,
    id: &str,
    destination: &str,
    cache_control: &str,
) -> Option<DetailImageHttp> {
    if document_id(&stored.key, &stored.path) != id {
        return None;
    }
    let Some((path, media)) = detail_image_path(&stored.path, destination) else {
        return Some(DetailImageHttp::failure(400, "invalid"));
    };
    match read_source(custom, &stored.source, &path, IMAGE_MAX).await {
        Ok(Some(bytes)) => Some(DetailImageHttp::image(bytes, &media, cache_control)),
        Ok(None) => Some(DetailImageHttp::failure(404, "not found")),
        Err(error) if error.contains("exceeds") => Some(DetailImageHttp::failure(413, "too-large")),
        Err(error) if error.contains("unavailable on the Host") => {
            Some(DetailImageHttp::failure(503, "git-unavailable"))
        }
        Err(error) if error.contains("denied") || error.contains("authentication") => {
            Some(DetailImageHttp::failure(403, "denied"))
        }
        Err(_) => Some(DetailImageHttp::failure(502, "network")),
    }
}

/// An image inside an installed package directory. Missing files are 404, not another store.
#[must_use]
pub fn local_detail_image(root: &Path, document: &str, destination: &str) -> DetailImageHttp {
    let Some((relative, media)) = detail_image_path(document, destination) else {
        return DetailImageHttp::failure(400, "invalid");
    };
    let path = root.join(&relative);
    let Ok(meta) = std::fs::metadata(&path) else {
        return DetailImageHttp::failure(404, "not found");
    };
    if !meta.is_file() {
        return DetailImageHttp::failure(404, "not found");
    }
    if meta.len() > IMAGE_MAX {
        return DetailImageHttp::failure(413, "too-large");
    }
    match std::fs::read(&path) {
        Ok(bytes) => DetailImageHttp::image(bytes, &media, "no-store"),
        Err(_) => DetailImageHttp::failure(404, "not found"),
    }
}

fn detail_image_path(document: &str, authored: &str) -> Option<(String, String)> {
    let cut = authored.split(['?', '#']).next().unwrap_or(authored);
    let decoded = percent_decode(cut)?;
    if decoded.contains('\\') || decoded.contains('\0') {
        return None;
    }
    let relative = if let Some(from_root) = decoded.strip_prefix('/') {
        normalize_rel(from_root)?
    } else {
        let parent = document.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        normalize_rel(&join_rel(parent, &decoded))?
    };
    let media = image_media(&relative)?;
    Some((relative, media))
}

fn normalize_rel(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop()?;
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn image_media(path: &str) -> Option<String> {
    let ext = path.rsplit('.').next()?.to_ascii_lowercase();
    let media = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => return None,
    };
    Some(media.to_owned())
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn read_git_index(url: &str, max_bytes: u64) -> Result<Vec<u8>, String> {
    let source = crate::boot::plugin_market::parse_git_market_index(url)
        .map_err(|error| scrub_listed_url(&error))?;
    let git_ref = source.git_ref.unwrap_or_else(|| "HEAD".to_owned());
    read_git_blob(&source.repository, &git_ref, &source.path, max_bytes)?
        .ok_or_else(|| format!("No regular index file at {}", source.path))
}

fn read_git_blob(
    repository: &str,
    git_ref: &str,
    path: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    if git_version().is_err() {
        return Err("Git is unavailable on the Host".to_owned());
    }
    let cache = git_cache_dir(repository);
    ensure_partial_clone(&cache, repository)?;
    let target = if git_ref == "HEAD" {
        "HEAD".to_owned()
    } else {
        git_ref.to_owned()
    };
    git_run(
        &cache,
        &[
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--filter=blob:none",
            "--no-tags",
            "--",
            "origin",
            &target,
        ],
        repository_allows_file(repository),
    )?;
    let spec = format!("FETCH_HEAD:{path}");
    match git_bytes(
        &cache,
        &["cat-file", "blob", &spec],
        repository_allows_file(repository),
        max_bytes,
    ) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.contains("Not a valid object") || error.contains("does not exist") => {
            Ok(None)
        }
        Err(error) if error.contains("exceeds") => Err(error),
        Err(error) => Err(error),
    }
}

fn repository_allows_file(repository: &str) -> bool {
    repository.starts_with("file:") || repository.starts_with('/') || Path::new(repository).is_dir()
}

fn git_cache_dir(repository: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(repository.as_bytes());
    let name = hex::encode(hasher.finalize());
    std::env::temp_dir().join(format!("girder-market-git-{}", &name[..16]))
}

fn ensure_partial_clone(dir: &Path, repository: &str) -> Result<(), String> {
    if dir.join("HEAD").is_file() || dir.join("config").is_file() {
        return Ok(());
    }
    if dir.exists() {
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let allow_file = repository_allows_file(repository);
    git_run(
        dir,
        &["init", "--quiet", "--bare", "--template="],
        allow_file,
    )?;
    git_run(
        dir,
        &["config", "remote.origin.url", repository],
        allow_file,
    )?;
    git_run(
        dir,
        &["config", "remote.origin.promisor", "true"],
        allow_file,
    )?;
    git_run(
        dir,
        &["config", "remote.origin.partialclonefilter", "blob:none"],
        allow_file,
    )?;
    Ok(())
}

fn git_version() -> Result<(), String> {
    git_run(std::env::temp_dir().as_path(), &["--version"], false)
}

fn git_run(dir: &Path, args: &[&str], allow_file: bool) -> Result<(), String> {
    let _ = git_bytes(dir, args, allow_file, 64 * 1024)?;
    Ok(())
}

fn git_bytes(
    dir: &Path,
    args: &[&str],
    allow_file: bool,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    command.arg("-c").arg("core.hooksPath=/dev/null");
    if allow_file {
        command.arg("-c").arg("protocol.file.allow=always");
    } else {
        command.arg("-c").arg("protocol.file.allow=never");
    }
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "Git is unavailable on the Host".to_owned()
        } else {
            error.to_string()
        }
    })?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        let stdout_thread = scope.spawn(|| {
            let mut stdout = Vec::new();
            let Some(pipe) = stdout_pipe.as_mut() else {
                return Ok(stdout);
            };
            let mut chunk = [0_u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if (stdout.len() + n) as u64 > max_bytes {
                            return Err(());
                        }
                        stdout.extend_from_slice(&chunk[..n]);
                    }
                    Err(_) => break,
                }
            }
            Ok(stdout)
        });
        let stderr_thread = scope.spawn(|| {
            let mut stderr = String::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            stderr
        });
        loop {
            if started.elapsed() > GIT_TIMEOUT {
                let _ = child.kill();
                let _ = child.wait();
                return Err("git timed out".to_owned());
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let stdout = stdout_thread.join().unwrap_or(Err(()));
                    let stderr = stderr_thread.join().unwrap_or_default();
                    return match stdout {
                        Err(()) => Err(format!("body exceeds {max_bytes} bytes")),
                        Ok(bytes) if status.success() => Ok(bytes),
                        Ok(_) => Err(scrub_listed_url(&stderr)),
                    };
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => return Err(error.to_string()),
            }
        }
    })
}

/// The largest index body a fetch will accept.
#[must_use]
pub fn index_max_bytes() -> u64 {
    INDEX_MAX
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_replaces_userinfo_and_keeps_the_host() {
        assert_eq!(
            scrub_listed_url("https://user:secret@registry.example/pkg"),
            "https://***@registry.example/pkg"
        );
        assert_eq!(scrub_listed_url("plain text"), "plain text");
    }

    #[test]
    fn a_relative_image_stays_inside_the_document_directory() {
        let image = detail_image_path("docs/README.md", "img/diagram.svg");
        assert_eq!(
            image,
            Some((
                "docs/img/diagram.svg".to_owned(),
                "image/svg+xml".to_owned()
            ))
        );
        assert!(detail_image_path("README.md", "../secret.svg").is_none());
        assert!(detail_image_path("README.md", "notes.txt").is_none());
    }

    #[test]
    fn a_local_package_image_fails_closed_when_missing() {
        let dir = std::env::temp_dir().join(format!(
            "girder-detail-img-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("img")).expect("dir");
        std::fs::write(dir.join("img/diagram.svg"), b"<svg/>").expect("svg");
        let found = local_detail_image(&dir, "README.md", "img/diagram.svg");
        assert_eq!(found.status, 200);
        assert_eq!(found.body, b"<svg/>");
        let missing = local_detail_image(&dir, "README.md", "img/nope.png");
        assert_eq!(missing.status, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
