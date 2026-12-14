//! E2B subprocess adapter (`@deepseek-ai/dsh-subprocess-e2b` alignment).
//!
//! One-shot commands run through Connect `process.Process/Start` inside the shared sandbox.
//! Interactive PTY sessions use [`crate::e2b::pty::E2BPty`] (Start/SendInput/Update/SendSignal/wait).

use std::sync::Arc;

use crate::e2b::{quote_e2b_shell_arg, e2b_control_envs, E2BError, Runtime, SandboxInfo};

/// Result of one remote command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandResult {
    /// Exit code when the process exited normally.
    pub exit_code: Option<i32>,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
}

impl CommandResult {
    /// Whether the process reported success.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// E2B command manager bound to a shared [`Runtime`].
#[derive(Clone)]
pub struct E2BSubprocess {
    runtime: Arc<Runtime>,
}

impl std::fmt::Debug for E2BSubprocess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BSubprocess")
            .field("cwd", &self.runtime.cwd())
            .finish()
    }
}

impl E2BSubprocess {
    /// Builds an adapter over a shared runtime.
    #[must_use]
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }

    /// Runs a command line via `/bin/bash -l -c` inside the sandbox.
    pub async fn run(&self, line: &str) -> Result<CommandResult, E2BError> {
        if line.trim().is_empty() {
            return Err(E2BError::Protocol("blank command".to_owned()));
        }
        let info = self.runtime.get_sandbox().await?;
        let cwd = self.runtime.cwd();
        let wrapped = format!(
            "cd {} && {}",
            quote_e2b_shell_arg(cwd),
            line
        );
        start_and_wait(self.runtime.as_ref(), &info, &wrapped).await
    }

    /// Resolves an executable on the remote PATH.
    pub async fn resolve_executable(&self, name: &str) -> Result<String, E2BError> {
        if name.trim().is_empty() {
            return Err(E2BError::Protocol("blank executable name".to_owned()));
        }
        let result = self
            .run(&format!("command -v -- {}", quote_e2b_shell_arg(name)))
            .await?;
        if !result.is_success() {
            return Err(E2BError::Protocol(format!(
                "remote executable `{name}` not found"
            )));
        }
        let path = result.stdout.lines().next().unwrap_or("").trim().to_owned();
        if path.is_empty() {
            return Err(E2BError::Protocol(format!(
                "remote executable `{name}` not found"
            )));
        }
        Ok(path)
    }

    /// Spawns an interactive PTY in the shared sandbox.
    pub async fn spawn_terminal(
        &self,
        spawn: crate::e2b::pty::PtySpawn,
    ) -> Result<crate::e2b::pty::E2BPty, E2BError> {
        crate::e2b::pty::E2BPty::create(Arc::clone(&self.runtime), spawn).await
    }
}

async fn start_and_wait(
    runtime: &Runtime,
    info: &SandboxInfo,
    command: &str,
) -> Result<CommandResult, E2BError> {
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
    let base = Runtime::envd_base(info, &runtime.domain());
    let url = format!("{base}/process.Process/Start");
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/connect+json")
        .header("Connect-Protocol-Version", "1")
        .body(encode_connect_unary_request(&body));
    let response = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if !status.is_success() {
        return Err(E2BError::Protocol(format!(
            "process.Process/Start failed ({status}): {}",
            String::from_utf8_lossy(&bytes)
        )));
    }
    parse_process_stream(&bytes)
}

/// Connect unary-request envelope: 1 flag byte + 4-byte big-endian length + JSON.
#[must_use]
pub(crate) fn encode_connect_unary_request(body: &serde_json::Value) -> Vec<u8> {
    let json = serde_json::to_vec(body).unwrap_or_default();
    let mut out = Vec::with_capacity(5 + json.len());
    out.push(0); // flags: uncompressed
    let len = u32::try_from(json.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&json);
    out
}

/// Parses Connect-framed JSON messages from an envd response body.
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_connect_json_messages(bytes: &[u8]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        offset += 1; // flags
        let len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        offset += 4;
        if offset + len > bytes.len() {
            break;
        }
        let chunk = &bytes[offset..offset + len];
        offset += len;
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(chunk) {
            out.push(value);
        }
    }
    if out.is_empty() {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
            out.push(value);
        }
    }
    out
}

fn parse_process_stream(bytes: &[u8]) -> Result<CommandResult, E2BError> {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut exit_code = None;
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        let _flags = bytes[offset];
        offset += 1;
        let len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        offset += 4;
        if offset + len > bytes.len() {
            break;
        }
        let chunk = &bytes[offset..offset + len];
        offset += len;
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(chunk) {
            if let Some(event) = value.get("event") {
                if let Some(data) = event.get("data") {
                    if let Some(text) = data
                        .get("stdout")
                        .and_then(|s| s.as_str())
                        .or_else(|| {
                            data.get("stdout")
                                .and_then(|s| s.get("data"))
                                .and_then(|s| s.as_str())
                        })
                    {
                        stdout.push_str(text);
                    }
                    if let Some(text) = data
                        .get("stderr")
                        .and_then(|s| s.as_str())
                        .or_else(|| {
                            data.get("stderr")
                                .and_then(|s| s.get("data"))
                                .and_then(|s| s.as_str())
                        })
                    {
                        stderr.push_str(text);
                    }
                }
                if let Some(end) = event.get("end") {
                    if let Some(code) = end.get("exitCode").and_then(|c| c.as_i64()) {
                        exit_code = Some(code as i32);
                    } else if let Some(code) = end.get("exit_code").and_then(|c| c.as_i64()) {
                        exit_code = Some(code as i32);
                    } else {
                        exit_code = exit_code.or(Some(0));
                    }
                }
            }
            // Some envd builds return a final result object instead of events.
            if let Some(code) = value.get("exitCode").and_then(|c| c.as_i64()) {
                exit_code = Some(code as i32);
            }
            if let Some(text) = value.get("stdout").and_then(|s| s.as_str()) {
                stdout.push_str(text);
            }
            if let Some(text) = value.get("stderr").and_then(|s| s.as_str()) {
                stderr.push_str(text);
            }
        } else if let Ok(text) = std::str::from_utf8(chunk) {
            // Fallback: treat plain JSON-lines without envelope.
            let _ = text;
        }
    }
    // Fallback when the server returned raw JSON (not envelope-framed).
    if exit_code.is_none() && stdout.is_empty() && stderr.is_empty() {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) {
            if let Some(text) = value.get("stdout").and_then(|s| s.as_str()) {
                stdout = text.to_owned();
            }
            if let Some(text) = value.get("stderr").and_then(|s| s.as_str()) {
                stderr = text.to_owned();
            }
            if let Some(code) = value.get("exitCode").and_then(|c| c.as_i64()) {
                exit_code = Some(code as i32);
            }
        } else if !bytes.is_empty() {
            return Err(E2BError::Protocol(format!(
                "unrecognised process stream: {}",
                String::from_utf8_lossy(bytes)
            )));
        }
    }
    Ok(CommandResult {
        exit_code,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_connect_frame_roundtrip_length() {
        let body = serde_json::json!({"ok": true});
        let json = serde_json::to_vec(&body).unwrap();
        let framed = encode_connect_unary_request(&body);
        assert_eq!(framed[0], 0);
        let len = u32::from_be_bytes([framed[1], framed[2], framed[3], framed[4]]) as usize;
        assert_eq!(len, json.len());
        assert_eq!(&framed[5..], json.as_slice());
    }

    #[test]
    fn parse_connect_messages_empty_is_empty() {
        assert!(parse_connect_json_messages(b"").is_empty());
    }
}
