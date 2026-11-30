//! Browser boot graph for a DeepSeek Harness web dist.
//!
//! The Vite shell in `apps/web` does not contain the client plugins. It waits for the host to inject
//! `window.__ModuleLoader__` and `window.__DSH_BOOT__`, then loads the plugin bundles from `/plugins`.
//! This module builds that table from the workspace that owns the dist, and serves the combo scripts
//! the graph names. It does not build or rewrite the frontend.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use girder_core::host::webserver::{IndexInjection, Placement};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

const CLIENT_MODULES_ID: &str = "@deepseek-ai/dsh-client-modules";
const MAX_COMBO_URL_BYTES: usize = 3 * 1024;
const HASH_REVISION_LENGTH: usize = 12;
const COMBO_REVISION_PLACEHOLDER: &str = "000000000000";

/// One discovered web client package and the bundle the browser factory loads.
#[derive(Clone, Debug)]
struct ClientPackage {
    id: String,
    client_path: PathBuf,
    assets_dir: Option<PathBuf>,
    rev: String,
    inject: Vec<String>,
    external: Vec<String>,
    immediately: bool,
}

/// A combo URL the boot graph advertises, resolved to the bundles it concatenates.
#[derive(Clone, Debug)]
struct ComboRoute {
    files: Vec<PathBuf>,
}

/// The injection table and plugin routes for one workspace.
#[derive(Debug)]
pub struct ClientBoot {
    injections: Vec<IndexInjection>,
    routes: HashMap<String, ComboRoute>,
    packages: BTreeMap<String, ClientPackage>,
    cache: Mutex<HashMap<String, Arc<Vec<u8>>>>,
}

impl ClientBoot {
    /// How many client packages the page will load.
    #[must_use]
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Whether discovery found nothing the shell can boot.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Rows rendered into `index.html`.
    #[must_use]
    pub fn injections(&self) -> &[IndexInjection] {
        &self.injections
    }

    /// Answers one `/plugins` request.
    ///
    /// Combo URLs use a second `?` so the package list lives in the query string. The lookup key is
    /// the raw request target, percent-decoded, because that is the string the graph put in the page.
    #[must_use]
    pub fn respond(&self, method: &str, target: &str) -> Option<axum::response::Response> {
        use axum::body::Body;
        use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;

        if !target.starts_with("/plugins/") && !target.starts_with("/plugins?") {
            return None;
        }
        if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
            let mut response = StatusCode::METHOD_NOT_ALLOWED.into_response();
            response.headers_mut().insert(
                axum::http::header::ALLOW,
                HeaderValue::from_static("GET, HEAD"),
            );
            return Some(response);
        }
        let key = normalize_target(target);
        if let Some(route) = self.routes.get(&key) {
            let body = self.combo_body(&key, route);
            let mut response = if method.eq_ignore_ascii_case("HEAD") {
                Body::empty().into_response()
            } else {
                Body::from(body.as_slice().to_vec()).into_response()
            };
            let headers = response.headers_mut();
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("text/javascript; charset=utf-8"),
            );
            headers.insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=31536000, immutable"),
            );
            return Some(response);
        }
        if let Some(response) = self.respond_asset(method, target) {
            return Some(response);
        }
        if let Some(response) = self.respond_chunk(method, target) {
            return Some(response);
        }
        Some(StatusCode::NOT_FOUND.into_response())
    }

    fn respond_asset(&self, method: &str, target: &str) -> Option<axum::response::Response> {
        use axum::body::Body;
        use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, ETAG};
        use axum::http::{HeaderName, HeaderValue, StatusCode};
        use axum::response::IntoResponse;

        let pathname = target.split('?').next().unwrap_or(target);
        let rest = pathname.strip_prefix("/plugins/")?;
        let (package_name, asset_rest) = split_package_and_subpath(rest)?;
        let raw_asset_path = asset_rest.strip_prefix("assets/")?;
        if raw_asset_path.is_empty() {
            return Some(StatusCode::NOT_FOUND.into_response());
        }
        let package = self.packages.get(package_name)?;
        let assets_dir = package.assets_dir.as_ref()?;
        let decoded = decode_percent_strict(raw_asset_path)?;
        let rel = safe_relative_path(&decoded)?;
        let canonical_root = fs::canonicalize(assets_dir).ok()?;
        let candidate = canonical_root.join(rel);
        let canonical_file = fs::canonicalize(&candidate).ok()?;
        if !canonical_file.starts_with(&canonical_root) || !canonical_file.is_file() {
            return Some(StatusCode::NOT_FOUND.into_response());
        }
        let media_type = asset_media_type(&canonical_file)?;
        let body = if method.eq_ignore_ascii_case("HEAD") {
            Vec::new()
        } else {
            fs::read(&canonical_file).ok()?
        };
        let mut response = if method.eq_ignore_ascii_case("HEAD") {
            Body::empty().into_response()
        } else {
            Body::from(body).into_response()
        };
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(media_type));
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        if let Ok(etag) = HeaderValue::from_str(&format!("\"{raw_asset_path}\"")) {
            headers.insert(ETAG, etag);
        }
        headers.insert(
            HeaderName::from_static("x-content-type-options"),
            HeaderValue::from_static("nosniff"),
        );
        if media_type == "image/svg+xml" {
            headers.insert(
                CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("script-src 'none'"),
            );
        }
        Some(response)
    }

    fn respond_chunk(&self, method: &str, target: &str) -> Option<axum::response::Response> {
        use axum::body::Body;
        use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
        use axum::http::{HeaderValue, StatusCode};
        use axum::response::IntoResponse;

        let (pathname, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));
        let rest = pathname.strip_prefix("/plugins/")?;
        let (package_name, requested) = split_package_and_subpath(rest)?;
        if requested.contains('/') || requested.contains('\\') {
            return None;
        }
        let (file_name, source_map) = match requested.strip_suffix(".map") {
            Some(stem) => (stem, true),
            None => (requested, false),
        };
        if !is_valid_client_chunk_name(file_name) {
            return None;
        }
        let package = self.packages.get(package_name)?;
        if query != format!("rev={}", package.rev) {
            return Some(StatusCode::NOT_FOUND.into_response());
        }
        let parent = package.client_path.parent()?;
        let chunk_path = parent.join(requested);
        if !chunk_path.is_file() {
            return Some(StatusCode::NOT_FOUND.into_response());
        }
        let bytes = fs::read(&chunk_path).ok()?;
        let content_type = if source_map {
            "application/json; charset=utf-8"
        } else {
            "text/javascript; charset=utf-8"
        };
        let payload = if source_map {
            bytes
        } else {
            prepare_source(&bytes).into_bytes()
        };
        let mut response = if method.eq_ignore_ascii_case("HEAD") {
            Body::empty().into_response()
        } else {
            Body::from(payload).into_response()
        };
        let headers = response.headers_mut();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        Some(response)
    }

    fn combo_body(&self, key: &str, route: &ComboRoute) -> Arc<Vec<u8>> {
        if let Some(hit) = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
        {
            return Arc::clone(hit);
        }
        let mut source = String::new();
        for file in &route.files {
            let bytes = fs::read(file).unwrap_or_default();
            source.push_str(&prepare_source(&bytes));
            source.push_str(";\n");
        }
        let body = Arc::new(source.into_bytes());
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(key.to_owned(), Arc::clone(&body));
        body
    }
}

/// Builds a boot graph from the workspace that contains `dist_index`, when one is present.
///
/// A dist that is not inside a DeepSeek Harness checkout returns `None`. The page still serves; it
/// just has no plugin table to inject.
#[must_use]
pub fn discover_from_dist(dist_index: &Path) -> Option<ClientBoot> {
    let root = workspace_root(dist_index)?;
    match discover_workspace(&root) {
        Ok(boot) => Some(boot),
        Err(error) => {
            eprintln!("girder web client modules: {error}");
            None
        }
    }
}

/// Builds a boot graph from a workspace root that contains `packages/`.
///
/// # Errors
///
/// Returns an error when the module graph cannot be ordered or the bootstrap package is missing.
pub fn discover_workspace(root: &Path) -> Result<ClientBoot, String> {
    let mut found = BTreeMap::new();
    scan_dir(&root.join("packages"), &mut found)?;
    if !found.contains_key(CLIENT_MODULES_ID) {
        return Err(format!(
            "workspace {} has no {CLIENT_MODULES_ID} client bundle",
            root.display()
        ));
    }
    let entries = order_entries(found.values().cloned().collect())?;
    let routes = routes_for(&entries)?;
    let injections = injections_for(&entries, &routes)?;
    let packages = entries
        .into_iter()
        .map(|package| (package.id.clone(), package))
        .collect();
    Ok(ClientBoot {
        injections,
        routes: routes.lookup,
        packages,
        cache: Mutex::new(HashMap::new()),
    })
}

fn workspace_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start.parent()?;
    for _ in 0..12 {
        if dir.join("packages/client/modules/package.json").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
    None
}

fn scan_dir(dir: &Path, found: &mut BTreeMap<String, ClientPackage>) -> Result<(), String> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("reading {}: {error}", dir.display())),
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    children.sort();
    for path in children {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        if matches!(
            name,
            "node_modules" | "dist" | "target" | ".git" | "coverage" | "tests" | "fixtures"
        ) {
            continue;
        }
        if path.is_dir() {
            if path.join("package.json").is_file() {
                if let Some(package) = read_package(&path)? {
                    found.entry(package.id.clone()).or_insert(package);
                }
            }
            scan_dir(&path, found)?;
        }
    }
    Ok(())
}

fn read_package(dir: &Path) -> Result<Option<ClientPackage>, String> {
    let manifest_path = dir.join("package.json");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|error| format!("reading {}: {error}", manifest_path.display()))?;
    let manifest: Value = match serde_json::from_str(&raw) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    let Some(name) = manifest.get("name").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(client) = manifest
        .pointer("/dsh/client")
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let platform = client.get("platform").and_then(Value::as_str).unwrap_or("");
    if platform != "web" {
        return Ok(None);
    }
    let Some(relative) = client_export(manifest.get("exports")) else {
        eprintln!(
            "girder web client modules: {name} declares dsh.client but exports no \"./client\" bundle"
        );
        return Ok(None);
    };
    let client_path = dir.join(relative);
    if !client_path.is_file() {
        return Ok(None);
    }
    let assets_dir = assets_export(manifest.get("exports")).map(|rel| dir.join(rel));
    let meta = fs::metadata(&client_path)
        .map_err(|error| format!("stat {}: {error}", client_path.display()))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|time| time.as_millis())
        .unwrap_or(0);
    let rev = short_hash(
        "plugin-artifact",
        &[&mtime.to_string(), &meta.len().to_string()],
    );
    Ok(Some(ClientPackage {
        id: name.to_owned(),
        client_path,
        assets_dir,
        rev,
        inject: string_list(client.get("inject")),
        external: string_list(client.get("external")),
        immediately: client
            .get("immediately")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }))
}

fn assets_export(exports: Option<&Value>) -> Option<String> {
    let assets = exports?.get("./assets/*")?;
    let raw = if let Some(path) = assets.as_str() {
        path
    } else {
        assets.get("default").and_then(Value::as_str)?
    };
    let trimmed = raw.strip_suffix("/*").unwrap_or(raw).trim_end_matches('/');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn client_export(exports: Option<&Value>) -> Option<String> {
    let client = exports?.get("./client")?;
    if let Some(path) = client.as_str() {
        return Some(path.to_owned());
    }
    client
        .get("default")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn order_entries(entries: Vec<ClientPackage>) -> Result<Vec<ClientPackage>, String> {
    let by_id: BTreeMap<String, ClientPackage> = entries
        .into_iter()
        .map(|entry| (entry.id.clone(), entry))
        .collect();
    let mut ordered = Vec::new();
    let mut placed = std::collections::BTreeSet::new();
    let mut open = Vec::new();
    for id in by_id.keys() {
        visit(id, &by_id, &mut ordered, &mut placed, &mut open)?;
    }
    Ok(ordered)
}

fn visit(
    id: &str,
    by_id: &BTreeMap<String, ClientPackage>,
    ordered: &mut Vec<ClientPackage>,
    placed: &mut std::collections::BTreeSet<String>,
    open: &mut Vec<String>,
) -> Result<(), String> {
    if placed.contains(id) {
        return Ok(());
    }
    if let Some(start) = open.iter().position(|item| item == id) {
        let mut cycle = open[start..].to_vec();
        cycle.push(id.to_owned());
        return Err(format!("client module graph cycle {}", cycle.join(" -> ")));
    }
    let Some(entry) = by_id.get(id) else {
        return Ok(());
    };
    open.push(id.to_owned());
    // Module order follows `external` only. `inject` is the Cordis service edge and may be cyclic.
    for spec in &entry.external {
        let dependency = strip_client_suffix(spec);
        if dependency == id {
            return Err(format!(
                "{id} requests module {spec} that it answers itself"
            ));
        }
        if by_id.contains_key(&dependency) {
            visit(&dependency, by_id, ordered, placed, open)?;
        }
    }
    open.pop();
    placed.insert(id.to_owned());
    if let Some(entry) = by_id.get(id) {
        ordered.push(entry.clone());
    }
    Ok(())
}

fn strip_client_suffix(spec: &str) -> String {
    spec.strip_suffix("/client").unwrap_or(spec).to_owned()
}

struct BuiltRoutes {
    lookup: HashMap<String, ComboRoute>,
    batches: Vec<BootBatch>,
}

fn routes_for(entries: &[ClientPackage]) -> Result<BuiltRoutes, String> {
    let mut lookup = HashMap::new();
    let mut batches = Vec::new();
    let bootstrap: Vec<&ClientPackage> = entries
        .iter()
        .filter(|entry| entry.id == CLIENT_MODULES_ID)
        .collect();
    let application: Vec<&ClientPackage> = entries
        .iter()
        .filter(|entry| entry.id != CLIENT_MODULES_ID)
        .collect();
    for chunk in partition(&bootstrap)? {
        push_batch("bootstrap", &chunk, &mut lookup, &mut batches);
    }
    for chunk in partition(&application)? {
        push_batch("application", &chunk, &mut lookup, &mut batches);
    }
    for entry in entries {
        let _ = insert_combo(std::slice::from_ref(&entry), &entry.rev, &mut lookup);
    }
    Ok(BuiltRoutes { lookup, batches })
}

fn push_batch(
    phase: &'static str,
    entries: &[&ClientPackage],
    lookup: &mut HashMap<String, ComboRoute>,
    batches: &mut Vec<BootBatch>,
) {
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    let revs: Vec<&str> = entries.iter().map(|entry| entry.rev.as_str()).collect();
    let rev = combo_revision(&ids, &revs);
    let reference = insert_combo(entries, &rev, lookup);
    batches.push(BootBatch {
        phase,
        url: reference.trim_start_matches('/').to_owned(),
        rev,
        entries: ids,
    });
}

fn insert_combo(
    entries: &[&ClientPackage],
    rev: &str,
    lookup: &mut HashMap<String, ComboRoute>,
) -> String {
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    let reference = combo_reference(&ids, rev, false);
    let route = ComboRoute {
        files: entries
            .iter()
            .map(|entry| entry.client_path.clone())
            .collect(),
    };
    lookup.insert(reference.clone(), route);
    reference
}

fn partition<'a>(entries: &[&'a ClientPackage]) -> Result<Vec<Vec<&'a ClientPackage>>, String> {
    let mut chunks = Vec::new();
    let mut current: Vec<&ClientPackage> = Vec::new();
    for entry in entries {
        let mut candidate = current.clone();
        candidate.push(*entry);
        if projected_url_bytes(&candidate) <= MAX_COMBO_URL_BYTES {
            current = candidate;
            continue;
        }
        if current.is_empty() {
            return Err(format!(
                "{} exceeds the {MAX_COMBO_URL_BYTES}-byte combo URL limit",
                entry.id
            ));
        }
        chunks.push(std::mem::take(&mut current));
        current.push(*entry);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    Ok(chunks)
}

fn projected_url_bytes(entries: &[&ClientPackage]) -> usize {
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    combo_reference(&ids, COMBO_REVISION_PLACEHOLDER, true).len()
}

fn combo_reference(ids: &[String], rev: &str, source_map: bool) -> String {
    let suffix = if source_map { ".map" } else { "" };
    let resources = ids
        .iter()
        .map(|id| format!("{id}/client.js{suffix}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("/plugins/??{resources}&rev={rev}")
}

fn combo_revision(ids: &[String], revs: &[&str]) -> String {
    let mut parts = Vec::new();
    for (id, rev) in ids.iter().zip(revs.iter()) {
        parts.push(id.as_str());
        parts.push(*rev);
    }
    short_hash("combo", &parts)
}

#[derive(Serialize)]
struct BootEntry {
    id: String,
    url: String,
    rev: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inject: Vec<String>,
    #[serde(skip_serializing_if = "is_false")]
    immediately: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    external: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Serialize)]
struct BootBatch {
    phase: &'static str,
    url: String,
    rev: String,
    entries: Vec<String>,
}

#[derive(Serialize)]
struct BootGraph<'a> {
    rev: String,
    entries: Vec<BootEntry>,
    batches: &'a [BootBatch],
}

fn injections_for(
    entries: &[ClientPackage],
    routes: &BuiltRoutes,
) -> Result<Vec<IndexInjection>, String> {
    let rows: Vec<BootEntry> = entries
        .iter()
        .map(|entry| BootEntry {
            id: entry.id.clone(),
            url: combo_reference(std::slice::from_ref(&entry.id), &entry.rev, false)
                .trim_start_matches('/')
                .to_owned(),
            rev: entry.rev.clone(),
            inject: entry.inject.clone(),
            immediately: entry.immediately,
            external: entry.external.clone(),
        })
        .collect();
    let hashed = serde_json::json!({
        "entries": &rows,
        "batches": &routes.batches,
    });
    let text = serde_json::to_string(&hashed).map_err(|error| error.to_string())?;
    let graph = BootGraph {
        rev: short_hash_text(&text),
        entries: rows,
        batches: &routes.batches,
    };
    let value = serde_json::to_value(&graph).map_err(|error| error.to_string())?;
    let mut rows = vec![IndexInjection::Script {
        placement: Placement::Head,
        text: module_loader_queue(),
    }];
    for batch in routes
        .batches
        .iter()
        .filter(|batch| batch.phase == "application")
    {
        rows.push(IndexInjection::ScriptPreload {
            src: batch.url.clone(),
        });
    }
    for batch in routes
        .batches
        .iter()
        .filter(|batch| batch.phase == "bootstrap")
    {
        rows.push(IndexInjection::ScriptSrc {
            placement: Placement::Head,
            src: batch.url.clone(),
        });
    }
    rows.push(IndexInjection::Global {
        name: "__DSH_BOOT__".to_owned(),
        value: Some(value),
    });
    Ok(rows)
}

fn module_loader_queue() -> String {
    format!(
        r#"(()=>{{
const pendingQueue=[]
window.__ModuleLoader__={{
  mode:"queue",
  pendingQueue,
  load(registration){{pendingQueue.push(registration)}},
  create(options){{
    if(this.mode!=="queue")throw new Error("client-modules: window.__ModuleLoader__.create called after module-system boot")
    const index=pendingQueue.findIndex(registration=>registration.id==={id})
    const registration=pendingQueue[index]
    if(registration===undefined)throw new Error("client-modules: HTML did not preload {plain}/client.js")
    pendingQueue.splice(index,1)
    const exports=registration.factory(specifier=>{{
      throw new Error("client-modules: {plain}/client.js requested external \""+specifier+"\" before the module system existed")
    }})
    if(typeof exports!=="object"||exports===null||typeof exports.createClientModuleSystem!=="function"||typeof exports.apply!=="function"){{
      throw new Error("client-modules: {plain}/client.js did not export the bootstrap module face")
    }}
    return exports.createClientModuleSystem(this,{{id:registration.id,exports}},options)
  }}
}}
}})()"#,
        id = serde_json::to_string(CLIENT_MODULES_ID).unwrap_or_else(|_| "\"\"".to_owned()),
        plain = CLIENT_MODULES_ID,
    )
}

fn prepare_source(bytes: &[u8]) -> String {
    let mut source = String::from_utf8_lossy(bytes).into_owned();
    source = strip_trailer(&source, "//# sourceURL=");
    source = strip_trailer(&source, "//# sourceMappingURL=");
    if !source.is_empty() && !source.ends_with('\n') {
        source.push('\n');
    }
    source
}

fn strip_trailer(source: &str, prefix: &str) -> String {
    let trimmed = source.trim_end_matches(['\r', '\n']);
    let line = trimmed.rsplit('\n').next().unwrap_or(trimmed).trim();
    if line.starts_with(prefix) {
        let end = trimmed.len() - line.len();
        return trimmed[..end].trim_end_matches(['\r', '\n']).to_owned();
    }
    source.to_owned()
}

fn short_hash(domain: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0]);
    for part in parts {
        hasher.update(format!("{}:", part.len()).as_bytes());
        hasher.update(part.as_bytes());
    }
    hex12(&hasher.finalize())
}

fn short_hash_text(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hex12(&hasher.finalize())
}

fn hex12(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(HASH_REVISION_LENGTH);
    for byte in bytes.iter().take(HASH_REVISION_LENGTH / 2) {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn normalize_target(target: &str) -> String {
    let mut out = Vec::with_capacity(target.len());
    let bytes = target.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(value) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or(""),
                16,
            ) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_package_and_subpath(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('@') {
        let first_slash = rest.find('/')?;
        let after_scope = &rest[first_slash + 1..];
        let second_slash = after_scope.find('/')?;
        let pkg_end = first_slash + 1 + second_slash;
        Some((&rest[..pkg_end], &rest[pkg_end + 1..]))
    } else {
        rest.split_once('/')
    }
}

fn is_valid_client_chunk_name(file_name: &str) -> bool {
    if file_name == "client.node.js" || file_name.starts_with("client.node.") {
        return false;
    }
    let Some(middle) = file_name
        .strip_prefix("client.")
        .and_then(|rest| rest.strip_suffix(".js"))
    else {
        return false;
    };
    let mut chars = middle.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn decode_percent_strict(input: &str) -> Option<String> {
    let mut out = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text.contains('\0')).then_some(text)
}

fn safe_relative_path(decoded: &str) -> Option<PathBuf> {
    let mut rel = PathBuf::new();
    for segment in decoded.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
            return None;
        }
        rel.push(segment);
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

fn asset_media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_boot_graph_names_the_bootstrap_package_and_serves_its_combo() {
        let root = std::env::temp_dir().join(format!("girder-client-boot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let package = root.join("packages/client/modules");
        fs::create_dir_all(package.join("lib")).expect("package dir");
        fs::write(
            package.join("package.json"),
            r#"{
              "name": "@deepseek-ai/dsh-client-modules",
              "exports": { "./client": "./lib/client.js" },
              "dsh": { "client": { "platform": "web", "immediately": true } }
            }"#,
        )
        .expect("manifest");
        fs::write(
            package.join("lib/client.js"),
            "window.__ModuleLoader__.load({id:1})\n//# sourceMappingURL=client.js.map\n",
        )
        .expect("bundle");
        let term = root.join("packages/client/ui-sidebar-terminal");
        fs::create_dir_all(term.join("lib/assets")).expect("term dir");
        fs::write(
            term.join("package.json"),
            r#"{
              "name": "@deepseek-ai/dsh-client-ui-sidebar-terminal",
              "exports": {
                "./client": "./lib/client.js",
                "./assets/*": "./lib/assets/*"
              },
              "dsh": { "client": { "platform": "web" } }
            }"#,
        )
        .expect("term manifest");
        fs::write(
            term.join("lib/client.js"),
            "window.__ModuleLoader__.load({id:'term'})",
        )
        .expect("term client");
        fs::write(
            term.join("lib/client.terminal.js"),
            "window.__ModuleLoader__.load({id:'term/client.terminal.js'})",
        )
        .expect("term chunk");
        fs::write(term.join("lib/assets/logo.1234567890ab.svg"), "<svg/>").expect("asset");

        let boot = discover_workspace(&root).expect("boot");
        assert_eq!(boot.len(), 2);
        let html = girder_core::host::webserver::render_index_injections(
            "<head></head><body></body>",
            boot.injections(),
        );
        assert!(html.contains("window.__ModuleLoader__"));
        assert!(html.contains("__DSH_BOOT__"));
        let key = boot.routes.keys().next().expect("route");
        let response = boot.respond("GET", key).expect("combo");
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let term_pkg = boot
            .packages
            .get("@deepseek-ai/dsh-client-ui-sidebar-terminal")
            .expect("term pkg");
        let chunk_target = format!(
            "/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/client.terminal.js?rev={}",
            term_pkg.rev
        );
        let chunk_resp = boot.respond("GET", &chunk_target).expect("chunk");
        assert_eq!(chunk_resp.status(), axum::http::StatusCode::OK);

        let asset_resp = boot
            .respond(
                "GET",
                "/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/assets/logo.1234567890ab.svg",
            )
            .expect("asset");
        assert_eq!(asset_resp.status(), axum::http::StatusCode::OK);

        let missing = boot
            .respond(
                "GET",
                "/plugins/@deepseek-ai/dsh-client-ui-sidebar-terminal/assets/../package.json",
            )
            .expect("traversal blocked");
        assert_eq!(missing.status(), axum::http::StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(&root);
    }
}
