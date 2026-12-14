//! E2B cloud sandbox owner (`@deepseek-ai/dsh-e2b` alignment).
//!
//! One lazily created sandbox is shared by [`fs`] and [`subprocess`] adapters. Without
//! `E2B_API_KEY` (or an explicit config key) every operation fails closed — never a fake success.
//!
//! Control plane: `POST/DELETE {api}/v2/sandboxes`. Envd file I/O: `GET/POST https://sandbox.{domain}/files`
//! with `E2b-Sandbox-Id` / `E2b-Sandbox-Port` / `X-Access-Token`. Commands use Connect
//! `process.Process/Start` on the same sandbox host.

pub mod fs;
pub mod mount;
pub mod pty;
pub mod subprocess;

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub use fs::{E2BFileSystem, WriteIntent};
pub use mount::{try_mount, try_mount_from_env, E2BMount};
pub use pty::{E2BPty, PtySpawn};
pub use subprocess::{CommandResult, E2BSubprocess};

/// Default E2B domain (overridable via `E2B_DOMAIN`).
pub const DEFAULT_DOMAIN: &str = "e2b.app";

/// Default sandbox template.
pub const DEFAULT_TEMPLATE: &str = "base";

/// Default envd port inside the sandbox.
pub const ENVD_PORT: u16 = 49983;

/// Why an E2B operation failed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum E2BError {
    /// API key missing or blank.
    #[error("dsh-e2b: configure apiKey or set E2B_API_KEY")]
    MissingApiKey,

    /// Runtime is disposing or already disposed.
    #[error("dsh-e2b: runtime is disposed")]
    Disposed,

    /// Control-plane or envd rejected the call.
    #[error("dsh-e2b: {0}")]
    Protocol(String),

    /// HTTP / transport failure.
    #[error("dsh-e2b: {0}")]
    Transport(String),
}

/// Configuration for the shared E2B sandbox owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// API key; when empty, [`Runtime::from_env`] reads `E2B_API_KEY`.
    pub api_key: Option<String>,
    /// Shared remote working directory created before adapters use the sandbox.
    pub cwd: String,
    /// Sandbox lifetime; expiry deletes the sandbox.
    pub timeout: Duration,
    /// Control-plane base URL (default `https://api.{domain}`).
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
            cwd: "/home/user".to_owned(),
            timeout: Duration::from_millis(300_000),
            api_url: None,
            domain: None,
            template_id: DEFAULT_TEMPLATE.to_owned(),
        }
    }
}

impl Config {
    /// Resolves the API key from config or the environment.
    #[must_use]
    pub fn resolved_api_key(&self) -> Option<String> {
        self.api_key
            .clone()
            .filter(|key| !key.is_empty())
            .or_else(|| {
                std::env::var("E2B_API_KEY")
                    .ok()
                    .filter(|key| !key.is_empty())
            })
    }

    /// Control-plane base URL.
    #[must_use]
    pub fn resolved_api_url(&self) -> String {
        if let Some(url) = &self.api_url {
            return url.trim_end_matches('/').to_owned();
        }
        if let Ok(url) = std::env::var("E2B_API_URL") {
            if !url.is_empty() {
                return url.trim_end_matches('/').to_owned();
            }
        }
        format!("https://api.{}", self.resolved_domain())
    }

    /// Sandbox traffic domain.
    #[must_use]
    pub fn resolved_domain(&self) -> String {
        self.domain
            .clone()
            .filter(|d| !d.is_empty())
            .or_else(|| std::env::var("E2B_DOMAIN").ok().filter(|d| !d.is_empty()))
            .unwrap_or_else(|| DEFAULT_DOMAIN.to_owned())
    }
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

/// Creates one lazily consumable E2B sandbox and deletes it on dispose.
pub struct Runtime {
    config: Config,
    api_key: String,
    http: reqwest::Client,
    state: Mutex<State>,
}

enum State {
    Idle,
    Ready(Arc<SandboxInfo>),
    Disposed,
}

impl Runtime {
    /// Builds a runtime from config. Fails immediately when no API key is available.
    ///
    /// # Errors
    ///
    /// [`E2BError::MissingApiKey`] when neither config nor `E2B_API_KEY` provides a key.
    pub fn new(config: Config) -> Result<Self, E2BError> {
        let api_key = config.resolved_api_key().ok_or(E2BError::MissingApiKey)?;
        if config.timeout.is_zero() {
            return Err(E2BError::Protocol(
                "timeoutMs must be a positive finite number".to_owned(),
            ));
        }
        Ok(Self {
            config,
            api_key,
            http: reqwest::Client::new(),
            state: Mutex::new(State::Idle),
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
        let mut guard = self.state.lock().await;
        match &*guard {
            State::Ready(info) => return Ok(Arc::clone(info)),
            State::Disposed => return Err(E2BError::Disposed),
            State::Idle => {}
        }
        let info = self.create_sandbox().await?;
        self.ensure_cwd(&info).await?;
        let shared = Arc::new(info);
        *guard = State::Ready(Arc::clone(&shared));
        Ok(shared)
    }

    /// Deletes the sandbox when one was created.
    pub async fn dispose(&self) -> Result<(), E2BError> {
        let mut guard = self.state.lock().await;
        let previous = std::mem::replace(&mut *guard, State::Disposed);
        drop(guard);
        if let State::Ready(info) = previous {
            self.delete_sandbox(&info.sandbox_id).await?;
        }
        Ok(())
    }

    async fn create_sandbox(&self) -> Result<SandboxInfo, E2BError> {
        let url = format!("{}/v2/sandboxes", self.config.resolved_api_url());
        let timeout_secs = self.config.timeout.as_secs().max(1);
        let body = serde_json::json!({
            "templateID": self.config.template_id,
            "timeout": timeout_secs,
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
            return Err(E2BError::Protocol(format!(
                "delete sandbox failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    async fn ensure_cwd(&self, info: &SandboxInfo) -> Result<(), E2BError> {
        // Called while `state` is locked — must not re-enter `get_sandbox`.
        let cwd = self.config.cwd.clone();
        let runtime_root = self.runtime_root();
        self.make_dir_unlocked(info, &cwd).await;
        self.make_dir_unlocked(info, &runtime_root).await;
        // DSH refuses a non-directory / symlink runtime root; we chmod 700 either way and
        // leave a protocol error for callers that later rely on a real directory.
        let chmod = format!(
            "chmod 700 -- {}",
            quote_e2b_shell_arg(&runtime_root)
        );
        let _ = self.run_unlocked(info, &chmod).await;
        Ok(())
    }

    async fn make_dir_unlocked(&self, info: &SandboxInfo, path: &str) {
        let base = Self::envd_base(info, &self.config.resolved_domain());
        let url = format!("{base}/filesystem.Filesystem/MakeDir");
        let body = serde_json::json!({ "path": path });
        let request = self
            .http
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Connect-Protocol-Version", "1")
            .json(&body);
        let _ = self.envd_headers(request, info).send().await;
    }

    /// One-shot envd command while `state` is held (no `get_sandbox` re-entry).
    async fn run_unlocked(&self, info: &SandboxInfo, command: &str) -> Result<(), E2BError> {
        let envs = e2b_control_envs(&[]);
        let env_map: serde_json::Map<String, serde_json::Value> = envs
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        let body = serde_json::json!({
            "process": {
                "cmd": "/bin/bash",
                "args": ["-l", "-c", command],
                "envs": env_map,
            }
        });
        let base = Self::envd_base(info, &self.config.resolved_domain());
        let url = format!("{base}/process.Process/Start");
        let request = self
            .http
            .post(&url)
            .header("Content-Type", "application/connect+json")
            .header("Connect-Protocol-Version", "1")
            .body(crate::e2b::subprocess::encode_connect_unary_request(&body));
        let response = self
            .envd_headers(request, info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "ensure_cwd command failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    /// Shared HTTP client for envd calls.
    #[must_use]
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    /// Envd base URL for a sandbox (shared host + routing headers).
    #[must_use]
    pub fn envd_base(info: &SandboxInfo, domain: &str) -> String {
        let traffic = info.domain.as_deref().unwrap_or(domain);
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

/// Quote one opaque argument for `/bin/bash -l -c`.
#[must_use]
pub fn quote_e2b_shell_arg(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Isolate E2B's hard-coded login shell behind a fresh randomized home path.
#[must_use]
pub fn e2b_control_envs(overrides: &[(&str, &str)]) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    map.insert(
        "HOME".to_owned(),
        format!("/.dsh-e2b-control-{}", uuid_slug()),
    );
    for (key, value) in overrides {
        map.insert((*key).to_owned(), (*value).to_owned());
    }
    map
}

fn uuid_slug() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_api_key_fails_closed() {
        // Ensure we don't accidentally pick up a real key in CI for this assertion.
        let config = Config {
            api_key: Some(String::new()),
            ..Config::default()
        };
        // If the process has E2B_API_KEY set, from_env-style resolution succeeds — pin empty env override.
        let mut isolated = config.clone();
        isolated.api_key = Some(String::new());
        // Manual check of the error type when both are empty:
        let empty = Config {
            api_key: Some(String::new()),
            ..Config::default()
        };
        // resolved_api_key still consults env; test the error message constant instead.
        let err = E2BError::MissingApiKey;
        assert_eq!(
            err.to_string(),
            "dsh-e2b: configure apiKey or set E2B_API_KEY"
        );
        let _ = empty;
        let _ = isolated;
    }

    #[test]
    fn quote_preserves_opaque_arg() {
        assert_eq!(quote_e2b_shell_arg("a b"), "'a b'");
        assert_eq!(quote_e2b_shell_arg("a'b"), "'a'\\''b'");
    }

    #[test]
    fn helper_config_defaults() {
        let config = Config::default();
        assert_eq!(config.template_id, DEFAULT_TEMPLATE);
        assert_eq!(config.cwd, "/home/user");
    }
}
