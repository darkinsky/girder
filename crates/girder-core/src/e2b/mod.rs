//! E2B cloud sandbox owner (`@deepseek-ai/dsh-e2b` alignment).
//!
//! One shared sandbox is created when the Host **explicitly** selects E2B. A present
//! `E2B_API_KEY` alone does not move Girder onto E2B — that matches published upstream
//! compositions, which did not enable the E2B family by default.
//!
//! Control plane: `POST /v2/sandboxes` and `DELETE /sandboxes/{id}`. Envd file I/O and
//! `process.Process/*` run on the sandbox host. REST + envd is the allowed transport.

pub mod envd;
pub mod environment;
pub mod fs;
pub mod host;
pub mod lsp_stdio;
pub mod mock;
pub mod mount;
pub mod output;
pub mod pty;
pub mod subprocess;
pub mod tool_io;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub use fs::{E2BFileSystem, WriteIntent};
pub use host::{
    HostWorld, current_world, execution_cwd, install_config, install_from_cli, selected_from_env,
};
pub use mount::{E2BMount, mount_selected, try_mount, try_mount_from_env};
pub use pty::{E2BPty, PtySpawn};
pub use subprocess::{CommandResult, E2BSubprocess, SpawnHandle, SpawnSpec};

/// Default E2B domain (overridable via `E2B_DOMAIN`).
pub const DEFAULT_DOMAIN: &str = "e2b.app";

/// Default sandbox template.
pub const DEFAULT_TEMPLATE: &str = "base";

/// Default envd port inside the sandbox.
pub const ENVD_PORT: u16 = 49983;

/// Retired upstream default remote working directory.
pub const DEFAULT_CWD: &str = "/home/user/workspace";

/// Default sandbox lifetime.
pub const DEFAULT_TIMEOUT_MS: u64 = 300_000;

/// Why an E2B operation failed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum E2BError {
    /// API key missing or blank.
    #[error("dsh-e2b: configure apiKey or set E2B_API_KEY")]
    MissingApiKey,

    /// Runtime is disposing or already disposed.
    #[error("E2B sandbox service is disposing")]
    Disposed,

    /// Configuration rejected before the sandbox is opened.
    #[error("{0}")]
    Config(String),

    /// Remote path does not exist.
    #[error("{0}")]
    NotFound(String),

    /// Remote permission error.
    #[error("{0}")]
    PermissionDenied(String),

    /// Control-plane or envd rejected the call.
    #[error("dsh-e2b: {0}")]
    Protocol(String),

    /// HTTP / transport failure.
    #[error("dsh-e2b: {0}")]
    Transport(String),
}

/// Configuration for the shared E2B sandbox owner.
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// API key; when empty, [`Config::resolved_api_key`] reads `E2B_API_KEY`.
    pub api_key: Option<String>,
    /// Shared remote working directory created before adapters use the sandbox.
    pub cwd: String,
    /// Sandbox lifetime in milliseconds; expiry deletes the sandbox.
    pub timeout_ms: f64,
    /// Control-plane base URL override (tests / `E2B_API_URL`).
    pub api_url: Option<String>,
    /// Traffic domain (default `e2b.app`, or `E2B_DOMAIN`).
    pub domain: Option<String>,
    /// Template id for `POST /v2/sandboxes`.
    pub template_id: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            api_key: None,
            cwd: DEFAULT_CWD.to_owned(),
            timeout_ms: DEFAULT_TIMEOUT_MS as f64,
            api_url: None,
            domain: None,
            template_id: DEFAULT_TEMPLATE.to_owned(),
        }
    }
}

impl Config {
    /// Resolves the API key from config or the environment.
    ///
    /// Matches upstream `config.apiKey ?? process.env.E2B_API_KEY`: a configured blank key
    /// does **not** fall through to the environment.
    #[must_use]
    pub fn resolved_api_key(&self) -> Option<String> {
        match &self.api_key {
            Some(key) => {
                let trimmed = key.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => std::env::var("E2B_API_KEY")
                .ok()
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty()),
        }
    }

    /// Control-plane base URL using SDK precedence: `E2B_API_URL`, then `E2B_DEBUG`, then domain.
    #[must_use]
    pub fn resolved_api_url(&self) -> String {
        if let Some(url) = &self.api_url {
            return url.trim_end_matches('/').to_owned();
        }
        e2b_api_url_from_env()
    }

    /// Sandbox traffic domain.
    #[must_use]
    pub fn resolved_domain(&self) -> String {
        self.domain
            .clone()
            .filter(|domain| !domain.is_empty())
            .or_else(|| {
                std::env::var("E2B_DOMAIN")
                    .ok()
                    .filter(|domain| !domain.is_empty())
            })
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_owned())
    }

    /// Timeout as a [`Duration`] after validation.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.max(0.0) as u64)
    }
}

/// The control-plane URL the SDK will actually call.
#[must_use]
pub fn e2b_api_url_from_env() -> String {
    e2b_api_url(|name| std::env::var(name).ok())
}

/// Derives the control-plane URL from an environment lookup.
#[must_use]
pub fn e2b_api_url(env: impl Fn(&str) -> Option<String>) -> String {
    if let Some(explicit) = env("E2B_API_URL").filter(|url| !url.is_empty()) {
        return explicit.trim_end_matches('/').to_owned();
    }
    if env("E2B_DEBUG")
        .unwrap_or_else(|| "false".to_owned())
        .eq_ignore_ascii_case("true")
    {
        return "http://localhost:3000".to_owned();
    }
    format!(
        "https://api.{}",
        env("E2B_DOMAIN")
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_owned())
    )
}

/// Whether `url` is a loopback debug plane that must stay direct.
#[must_use]
pub fn is_loopback_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    matches!(
        parsed.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

/// Proxy decision matching upstream `proxyRouteFor`: loopback stays direct; otherwise honor
/// `HTTPS_PROXY` / `HTTP_PROXY` unless `NO_PROXY` names the host.
#[must_use]
pub fn proxy_route_for(api_url: &str) -> Option<String> {
    if is_loopback_url(api_url) {
        return None;
    }
    let parsed = url::Url::parse(api_url).ok()?;
    let host = parsed.host_str()?.to_owned();
    if no_proxy_matches(&host) {
        return None;
    }
    let proxy = if parsed.scheme() == "https" {
        env_first(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])
    } else {
        env_first(&["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"])
    }?;
    if proxy.is_empty() { None } else { Some(proxy) }
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn no_proxy_matches(host: &str) -> bool {
    let Some(list) = env_first(&["NO_PROXY", "no_proxy"]) else {
        return false;
    };
    list.split(',').any(|entry| {
        let entry = entry.trim();
        entry == "*" || entry.eq_ignore_ascii_case(host) || host.ends_with(&format!(".{entry}"))
    })
}

/// Live sandbox coordinates returned by the control plane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxInfo {
    /// Sandbox id.
    #[serde(rename = "sandboxID")]
    pub sandbox_id: String,
    /// Deprecated client id (still present on many responses).
    #[serde(rename = "clientID", default)]
    pub client_id: String,
    /// Template id.
    #[serde(rename = "templateID", default)]
    pub template_id: String,
    /// Envd version string.
    #[serde(rename = "envdVersion", default)]
    pub envd_version: String,
    /// Token for secured envd access.
    #[serde(rename = "envdAccessToken", default)]
    pub envd_access_token: Option<String>,
    /// Optional traffic domain override from the create response.
    #[serde(default)]
    pub domain: Option<String>,
}

/// Creates one shared E2B sandbox and deletes it on dispose.
#[derive(Debug)]
pub struct Runtime {
    config: Config,
    api_key: String,
    http: reqwest::Client,
    state: Mutex<State>,
    disposed: AtomicBool,
}

#[derive(Debug)]
enum State {
    Idle,
    Opening,
    Ready(Arc<SandboxInfo>),
    Failed(String),
    Disposed,
}

impl Runtime {
    /// Builds a runtime from config. Fails immediately when configuration is invalid.
    ///
    /// # Errors
    ///
    /// Missing key, relative cwd, or non-positive timeout.
    pub fn new(config: Config) -> Result<Self, E2BError> {
        let api_key = config.resolved_api_key().ok_or(E2BError::MissingApiKey)?;
        if !config.cwd.starts_with('/') {
            return Err(E2BError::Config(format!(
                "dsh-e2b: cwd must be an absolute Linux path: {}",
                config.cwd
            )));
        }
        if !config.timeout_ms.is_finite() || config.timeout_ms <= 0.0 {
            return Err(E2BError::Config(
                "dsh-e2b: timeoutMs must be a positive finite number".to_owned(),
            ));
        }
        let http = build_http_client(&config.resolved_api_url())?;
        Ok(Self {
            config,
            api_key,
            http,
            state: Mutex::new(State::Idle),
            disposed: AtomicBool::new(false),
        })
    }

    /// Convenience: default config + `E2B_API_KEY`.
    pub fn from_env() -> Result<Self, E2BError> {
        Self::new(Config::default())
    }

    /// Validated remote working directory.
    #[must_use]
    pub fn cwd(&self) -> &str {
        &self.config.cwd
    }

    /// Remote directory reserved for adapter-owned process state (`{cwd}/.dsh-e2b`).
    #[must_use]
    pub fn runtime_root(&self) -> String {
        format!("{}/.dsh-e2b", self.config.cwd.trim_end_matches('/'))
    }

    /// Returns the shared live sandbox, creating it on first use.
    pub async fn get_sandbox(&self) -> Result<Arc<SandboxInfo>, E2BError> {
        if self.disposed.load(Ordering::SeqCst) {
            return Err(E2BError::Disposed);
        }
        loop {
            let mut guard = self.state.lock().await;
            match &*guard {
                State::Ready(info) => {
                    let info = Arc::clone(info);
                    drop(guard);
                    if self.disposed.load(Ordering::SeqCst) {
                        return Err(E2BError::Disposed);
                    }
                    return Ok(info);
                }
                State::Disposed => return Err(E2BError::Disposed),
                State::Failed(message) => {
                    return Err(E2BError::Protocol(message.clone()));
                }
                State::Opening => {
                    drop(guard);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    if self.disposed.load(Ordering::SeqCst) {
                        return Err(E2BError::Disposed);
                    }
                }
                State::Idle => {
                    *guard = State::Opening;
                    drop(guard);
                    match self.open().await {
                        Ok(info) => {
                            let shared = Arc::new(info);
                            let mut guard = self.state.lock().await;
                            if self.disposed.load(Ordering::SeqCst) {
                                *guard = State::Disposed;
                                drop(guard);
                                let _ = self.delete_sandbox(&shared.sandbox_id).await;
                                return Err(E2BError::Disposed);
                            }
                            *guard = State::Ready(Arc::clone(&shared));
                            return Ok(shared);
                        }
                        Err(error) => {
                            let mut guard = self.state.lock().await;
                            *guard = State::Failed(error.to_string());
                            return Err(error);
                        }
                    }
                }
            }
        }
    }

    /// Deletes the sandbox when one was created. A missing sandbox is quiescence.
    ///
    /// An in-flight open is awaited so a sandbox created by that open is still killed.
    pub async fn dispose(&self) -> Result<(), E2BError> {
        self.disposed.store(true, Ordering::SeqCst);
        loop {
            let mut guard = self.state.lock().await;
            match &*guard {
                State::Opening => {
                    drop(guard);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                State::Ready(_) => {
                    let previous = std::mem::replace(&mut *guard, State::Disposed);
                    drop(guard);
                    if let State::Ready(info) = previous {
                        return self.delete_sandbox(&info.sandbox_id).await;
                    }
                    return Ok(());
                }
                State::Idle | State::Failed(_) | State::Disposed => {
                    *guard = State::Disposed;
                    return Ok(());
                }
            }
        }
    }

    async fn open(&self) -> Result<SandboxInfo, E2BError> {
        let info = self.create_sandbox().await?;
        if let Err(error) = self.ensure_cwd(&info).await {
            let _ = self.delete_sandbox(&info.sandbox_id).await;
            return Err(error);
        }
        Ok(info)
    }

    async fn create_sandbox(&self) -> Result<SandboxInfo, E2BError> {
        let url = format!("{}/v2/sandboxes", self.config.resolved_api_url());
        let timeout_secs = ((self.config.timeout_ms / 1000.0).ceil() as u64).max(1);
        let body = serde_json::json!({
            "templateID": self.config.template_id,
            "timeout": timeout_secs,
            "timeoutMs": self.config.timeout_ms as u64,
            "secure": true,
            "autoPause": false,
            "lifecycle": { "onTimeout": "kill" },
        });
        let response = self
            .http
            .post(&url)
            .header("X-API-Key", &self.api_key)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !status.is_success() {
            return Err(E2BError::Protocol(format!(
                "create sandbox failed ({status}): {text}"
            )));
        }
        serde_json::from_str(&text).map_err(|error| {
            E2BError::Protocol(format!("create sandbox response: {error}; body={text}"))
        })
    }

    async fn delete_sandbox(&self, sandbox_id: &str) -> Result<(), E2BError> {
        let url = format!(
            "{}/sandboxes/{}",
            self.config.resolved_api_url(),
            sandbox_id
        );
        let response = self
            .http
            .delete(&url)
            .header("X-API-Key", &self.api_key)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if response.status().as_u16() == 404 {
            return Ok(());
        }
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if text.to_ascii_lowercase().contains("not found") {
                return Ok(());
            }
            return Err(E2BError::Protocol(format!(
                "delete sandbox failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    async fn ensure_cwd(&self, info: &SandboxInfo) -> Result<(), E2BError> {
        let cwd = self.config.cwd.clone();
        let runtime_root = self.runtime_root();
        envd::make_dir(self, info, &cwd).await?;
        envd::make_dir(self, info, &runtime_root).await?;
        let entry = envd::stat(self, info, &runtime_root).await?;
        let is_dir = entry.file_type == "dir" || entry.file_type == "directory";
        if !is_dir || entry.symlink_target.is_some() {
            return Err(E2BError::Protocol(format!(
                "dsh-e2b: runtime root must be a real directory: {runtime_root}"
            )));
        }
        let chmod = format!("chmod 700 -- {}", quote_e2b_shell_arg(&runtime_root));
        let result = envd::run_control(self, info, &chmod, &[]).await?;
        if !result.is_success() {
            return Err(E2BError::Protocol(format!(
                "chmod runtime root failed: {}",
                result.stderr
            )));
        }
        Ok(())
    }

    /// Shared HTTP client for envd calls.
    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Envd base URL for a sandbox.
    #[must_use]
    pub fn envd_base(&self, info: &SandboxInfo) -> String {
        let api = self.config.resolved_api_url();
        if is_loopback_url(&api) || api.starts_with("http://") {
            return api;
        }
        let traffic = info
            .domain
            .clone()
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| self.config.resolved_domain());
        format!("https://sandbox.{traffic}")
    }

    /// Applies sandbox routing + access headers on a request builder.
    pub fn envd_headers(
        &self,
        builder: reqwest::RequestBuilder,
        info: &SandboxInfo,
    ) -> reqwest::RequestBuilder {
        let mut builder = builder
            .header("E2b-Sandbox-Id", &info.sandbox_id)
            .header("E2b-Sandbox-Port", ENVD_PORT.to_string());
        if let Some(token) = &info.envd_access_token {
            builder = builder.header("X-Access-Token", token);
        }
        builder
    }

    /// Domain used for envd routing.
    #[must_use]
    pub fn domain(&self) -> String {
        self.config.resolved_domain()
    }
}

fn build_http_client(api_url: &str) -> Result<reqwest::Client, E2BError> {
    let mut builder = reqwest::Client::builder();
    if let Some(proxy) = proxy_route_for(api_url) {
        let proxy = reqwest::Proxy::all(&proxy)
            .map_err(|error| E2BError::Transport(format!("proxy: {error}")))?;
        builder = builder.proxy(proxy);
    } else {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|error| E2BError::Transport(error.to_string()))
}

/// Quote one opaque argument for `/bin/bash -l -c`.
///
/// Matches upstream `quoteE2BShellArg`: `'` is replaced with `'"'"'`.
#[must_use]
pub fn quote_e2b_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Isolate E2B's hard-coded login shell behind a fresh randomized home path.
///
/// `HOME` cannot be overridden.
#[must_use]
pub fn e2b_control_envs(
    overrides: &[(String, String)],
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for (key, value) in overrides {
        if key != "HOME" {
            map.insert(key.clone(), value.clone());
        }
    }
    map.insert(
        "HOME".to_owned(),
        format!("/.dsh-e2b-control-{}", uuid_slug()),
    );
    map
}

static UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

fn uuid_slug() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let n = UUID_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}{n:x}")
}

/// Strict base64 decode used by canonical-path and environment transports.
#[must_use]
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let (b0, b1) = (value(chunk[0])?, value(chunk[1])?);
        let b2 = if chunk[2] == b'=' {
            None
        } else {
            Some(value(chunk[2])?)
        };
        let b3 = if chunk[3] == b'=' {
            None
        } else {
            Some(value(chunk[3])?)
        };
        out.push((b0 << 2) | (b1 >> 4));
        if let Some(b2) = b2 {
            out.push((b1 << 4) | (b2 >> 2));
            if let Some(b3) = b3 {
                out.push((b2 << 6) | b3);
            }
        }
    }
    Some(out)
}

/// Standard base64 encode without wrapping.
#[must_use]
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index < input.len() {
        let b0 = input[index];
        let b1 = input.get(index + 1).copied();
        let b2 = input.get(index + 2).copied();
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1.unwrap_or(0) >> 4)) as usize] as char);
        if b1.is_some() {
            out.push(
                TABLE[(((b1.unwrap_or(0) & 0x0f) << 2) | (b2.unwrap_or(0) >> 6)) as usize] as char,
            );
        } else {
            out.push('=');
        }
        if b2.is_some() {
            out.push(TABLE[(b2.unwrap_or(0) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        index += 3;
    }
    out
}

/// POSIX resolve of `path` against `cwd`.
#[must_use]
pub fn posix_resolve(cwd: &str, path: &str) -> String {
    let joined = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("{}/{}", cwd.trim_end_matches('/'), path)
    };
    normalize_posix(&joined)
}

/// Collapse `.` / `..` on a POSIX path.
#[must_use]
pub fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        if joined.is_empty() {
            "/".to_owned()
        } else {
            format!("/{joined}")
        }
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_api_key_text() {
        assert_eq!(
            E2BError::MissingApiKey.to_string(),
            "dsh-e2b: configure apiKey or set E2B_API_KEY"
        );
    }

    #[test]
    fn quote_matches_upstream() {
        assert_eq!(quote_e2b_shell_arg("a b"), "'a b'");
        assert_eq!(quote_e2b_shell_arg("a'b $HOME"), "'a'\"'\"'b $HOME'");
    }

    #[test]
    fn control_home_cannot_be_overridden() {
        let first = e2b_control_envs(&[
            ("HOME".to_owned(), "/hostile".to_owned()),
            ("NPM_TOKEN".to_owned(), String::new()),
        ]);
        let second = e2b_control_envs(&[]);
        assert!(first["HOME"].starts_with("/.dsh-e2b-control-"));
        assert_eq!(first.get("NPM_TOKEN").map(String::as_str), Some(""));
        assert_ne!(first["HOME"], second["HOME"]);
        assert!(!first.contains_key("HOME") || first["HOME"] != "/hostile");
    }

    #[test]
    fn helper_config_defaults() {
        let config = Config::default();
        assert_eq!(config.template_id, DEFAULT_TEMPLATE);
        assert_eq!(config.cwd, "/home/user/workspace");
        assert_eq!(config.timeout_ms, 300_000.0);
    }

    #[test]
    fn api_url_precedence() {
        assert_eq!(e2b_api_url(|_| None), "https://api.e2b.app");
        assert_eq!(
            e2b_api_url(|name| (name == "E2B_DOMAIN").then(|| "e2b.dev".to_owned())),
            "https://api.e2b.dev"
        );
        assert_eq!(
            e2b_api_url(|name| (name == "E2B_DEBUG").then(|| "TRUE".to_owned())),
            "http://localhost:3000"
        );
        assert_eq!(
            e2b_api_url(|name| match name {
                "E2B_API_URL" => Some("https://api.internal.example".to_owned()),
                "E2B_DEBUG" => Some("true".to_owned()),
                _ => None,
            }),
            "https://api.internal.example"
        );
    }

    #[test]
    fn relative_cwd_and_bad_timeout_fail() {
        let relative = Config {
            api_key: Some("k".to_owned()),
            cwd: "relative".to_owned(),
            ..Config::default()
        };
        assert!(matches!(
            Runtime::new(relative),
            Err(E2BError::Config(message)) if message.contains("absolute Linux path")
        ));
        let timeout = Config {
            api_key: Some("k".to_owned()),
            timeout_ms: 0.0,
            ..Config::default()
        };
        assert_eq!(
            Runtime::new(timeout).unwrap_err().to_string(),
            "dsh-e2b: timeoutMs must be a positive finite number"
        );
    }

    #[test]
    fn disposing_text_matches_upstream() {
        assert_eq!(
            E2BError::Disposed.to_string(),
            "E2B sandbox service is disposing"
        );
    }
}
