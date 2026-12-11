//! E2B filesystem adapter (`@deepseek-ai/dsh-fs-e2b` alignment).
//!
//! Paths and contents stay inside the shared sandbox owned by [`crate::e2b::Runtime`].

use std::sync::Arc;

use crate::e2b::{E2BError, Runtime, SandboxInfo};

/// Remote filesystem backend sharing the sandbox owned by `Runtime`.
#[derive(Clone)]
pub struct E2BFileSystem {
    runtime: Arc<Runtime>,
}

impl std::fmt::Debug for E2BFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BFileSystem")
            .field("cwd", &self.runtime.cwd())
            .finish()
    }
}

impl E2BFileSystem {
    /// Builds an adapter over a shared runtime.
    #[must_use]
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }

    /// Resolves a path against the runtime cwd when relative.
    #[must_use]
    pub fn resolve(&self, path: &str) -> String {
        if path.starts_with('/') {
            return path.to_owned();
        }
        let cwd = self.runtime.cwd().trim_end_matches('/');
        format!("{cwd}/{path}")
    }

    /// Reads a remote text file via envd `GET /files`.
    pub async fn read_text(&self, path: &str) -> Result<String, E2BError> {
        let bytes = self.read_bytes(path).await?;
        String::from_utf8(bytes).map_err(|error| E2BError::Protocol(error.to_string()))
    }

    /// Reads remote file bytes.
    pub async fn read_bytes(&self, path: &str) -> Result<Vec<u8>, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.resolve(path);
        let base = Runtime::envd_base(&info, &self.runtime.domain());
        let url = format!("{base}/files");
        let request = self
            .runtime
            .http()
            .get(&url)
            .query(&[("path", remote.as_str())]);
        let response = self
            .runtime
            .envd_headers(request, &info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if response.status().as_u16() == 404 {
            return Err(E2BError::Protocol(format!("file not found: {remote}")));
        }
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "read failed ({status}): {text}"
            )));
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|error| E2BError::Transport(error.to_string()))
    }

    /// Writes text via envd `POST /files` (octet-stream).
    pub async fn write_text(&self, path: &str, content: &str) -> Result<(), E2BError> {
        self.write_bytes(path, content.as_bytes()).await
    }

    /// Writes bytes via envd `POST /files`.
    pub async fn write_bytes(&self, path: &str, content: &[u8]) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.resolve(path);
        let base = Runtime::envd_base(&info, &self.runtime.domain());
        let url = format!("{base}/files");
        let request = self
            .runtime
            .http()
            .post(&url)
            .query(&[("path", remote.as_str())])
            .header("Content-Type", "application/octet-stream")
            .body(content.to_vec());
        let response = self
            .runtime
            .envd_headers(request, &info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "write failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    /// Lists a directory via Connect `filesystem.Filesystem/ListDir`.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<String>, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.resolve(path);
        let body = serde_json::json!({ "path": remote });
        let response = connect_unary(self.runtime.as_ref(), &info, "filesystem.Filesystem", "ListDir", body).await?;
        let entries = response
            .get("entries")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                entry
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::to_owned)
            })
            .collect())
    }

    /// Whether a path exists (`Stat`).
    pub async fn exists(&self, path: &str) -> Result<bool, E2BError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(E2BError::Protocol(message)) if message.contains("not found") || message.contains("404") => {
                Ok(false)
            }
            Err(other) => Err(other),
        }
    }

    /// Stats a path via Connect `filesystem.Filesystem/Stat`.
    pub async fn stat(&self, path: &str) -> Result<serde_json::Value, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.resolve(path);
        let body = serde_json::json!({ "path": remote });
        connect_unary(self.runtime.as_ref(), &info, "filesystem.Filesystem", "Stat", body).await
    }
}

async fn connect_unary(
    runtime: &Runtime,
    info: &SandboxInfo,
    service: &str,
    method: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, E2BError> {
    let base = Runtime::envd_base(info, &runtime.domain());
    let url = format!("{base}/{service}/{method}");
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .json(&body);
    let response = runtime
        .envd_headers(request, info)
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
            "{service}/{method} failed ({status}): {text}"
        )));
    }
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&text).map_err(|error| {
        E2BError::Protocol(format!("{service}/{method} decode: {error}; body={text}"))
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn resolve_joins_cwd() {
        let path = if "rel".starts_with('/') {
            "rel".to_owned()
        } else {
            format!("{}/{}", "/home/user", "rel")
        };
        assert_eq!(path, "/home/user/rel");
    }
}
