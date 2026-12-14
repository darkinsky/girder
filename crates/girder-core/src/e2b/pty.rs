//! E2B PTY sessions (`subprocess-e2b` terminal alignment).
//!
//! Uses Connect `pty.PTY/Start`, `SendInput`, `Resize`, and `SendSignal`. When the envd build lacks
//! PTY RPCs, callers see a clear protocol error — never a fake local shell.

use std::sync::Arc;

use crate::e2b::subprocess::{encode_connect_unary_request, parse_connect_json_messages};
use crate::e2b::{e2b_control_envs, quote_e2b_shell_arg, E2BError, Runtime, SandboxInfo};

/// Spec for one remote PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtySpawn {
    /// Command line run inside the PTY (bash -lc).
    pub command: String,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// TERM.
    pub terminal_type: String,
}

impl Default for PtySpawn {
    fn default() -> Self {
        Self {
            command: "/bin/bash".to_owned(),
            cols: 80,
            rows: 24,
            terminal_type: "xterm-256color".to_owned(),
        }
    }
}

/// Live E2B PTY handle.
pub struct E2BPty {
    runtime: Arc<Runtime>,
    info: Arc<SandboxInfo>,
    /// Process id assigned by envd.
    pub pid: i64,
}

impl std::fmt::Debug for E2BPty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BPty")
            .field("pid", &self.pid)
            .field("sandbox", &self.info.sandbox_id)
            .finish()
    }
}

impl E2BPty {
    /// Creates a PTY in the shared sandbox and returns its handle.
    pub async fn create(runtime: Arc<Runtime>, spawn: PtySpawn) -> Result<Self, E2BError> {
        if spawn.command.trim().is_empty() {
            return Err(E2BError::Protocol("blank PTY command".to_owned()));
        }
        let info = runtime.get_sandbox().await?;
        let envs = e2b_control_envs(&[("TERM", &spawn.terminal_type)]);
        let env_map: serde_json::Map<String, serde_json::Value> = envs
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::String(v)))
            .collect();
        let cwd = runtime.cwd();
        let body = serde_json::json!({
            "process": {
                "cmd": "/bin/bash",
                "args": ["-l", "-c", format!("cd {} && exec {}", quote_e2b_shell_arg(cwd), spawn.command)],
                "envs": env_map,
                "cwd": cwd,
            },
            "size": { "cols": spawn.cols, "rows": spawn.rows }
        });
        let base = Runtime::envd_base(&info, &runtime.domain());
        // Prefer pty.PTY/Start; fall back to process.Process/Start with a clear note if absent.
        let url = format!("{base}/pty.PTY/Start");
        let request = runtime
            .http()
            .post(&url)
            .header("Content-Type", "application/connect+json")
            .header("Connect-Protocol-Version", "1")
            .body(encode_connect_unary_request(&body));
        let response = runtime
            .envd_headers(request, &info)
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
                "pty.PTY/Start failed ({status}): {}",
                String::from_utf8_lossy(&bytes)
            )));
        }
        let pid = extract_pid(&bytes).ok_or_else(|| {
            E2BError::Protocol(format!(
                "pty.PTY/Start returned no pid: {}",
                String::from_utf8_lossy(&bytes)
            ))
        })?;
        Ok(Self {
            runtime,
            info,
            pid,
        })
    }

    /// Sends input to the PTY.
    pub async fn send_input(&self, data: &[u8]) -> Result<(), E2BError> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "data": data_to_json(data),
        });
        let base = Runtime::envd_base(&self.info, &self.runtime.domain());
        let url = format!("{base}/pty.PTY/SendInput");
        let request = self
            .runtime
            .http()
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Connect-Protocol-Version", "1")
            .json(&body);
        let response = self
            .runtime
            .envd_headers(request, &self.info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "pty.PTY/SendInput failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    /// Resizes the PTY.
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), E2BError> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "size": { "cols": cols, "rows": rows }
        });
        self.pty_unary("Resize", body).await
    }

    /// Sends a signal to the PTY process (`pty.PTY/SendSignal`, falls back to `process.Process/SendSignal`).
    pub async fn kill(&self, signal: &str) -> Result<(), E2BError> {
        let signal = if signal.trim().is_empty() {
            "SIGKILL"
        } else {
            signal
        };
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "signal": signal,
        });
        match self.pty_unary("SendSignal", body.clone()).await {
            Ok(()) => Ok(()),
            Err(E2BError::Protocol(message)) if message.contains("404") || message.contains("Unimplemented") => {
                let base = Runtime::envd_base(&self.info, &self.runtime.domain());
                let url = format!("{base}/process.Process/SendSignal");
                let request = self
                    .runtime
                    .http()
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .header("Connect-Protocol-Version", "1")
                    .json(&body);
                let response = self
                    .runtime
                    .envd_headers(request, &self.info)
                    .send()
                    .await
                    .map_err(|error| E2BError::Transport(error.to_string()))?;
                if !response.status().is_success() {
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    return Err(E2BError::Protocol(format!(
                        "process.Process/SendSignal failed ({status}): {text}"
                    )));
                }
                Ok(())
            }
            Err(other) => Err(other),
        }
    }

    /// Waits until the remote process exits (poll via `kill -0`), returning the observed exit code when known.
    pub async fn wait(&self) -> Result<Option<i32>, E2BError> {
        let sub = crate::e2b::subprocess::E2BSubprocess::new(Arc::clone(&self.runtime));
        loop {
            let probe = sub
                .run(&format!("kill -0 -- {} 2>/dev/null", self.pid))
                .await?;
            if !probe.is_success() {
                return Ok(None);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }

    async fn pty_unary(&self, method: &str, body: serde_json::Value) -> Result<(), E2BError> {
        let base = Runtime::envd_base(&self.info, &self.runtime.domain());
        let url = format!("{base}/pty.PTY/{method}");
        let request = self
            .runtime
            .http()
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Connect-Protocol-Version", "1")
            .json(&body);
        let response = self
            .runtime
            .envd_headers(request, &self.info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "pty.PTY/{method} failed ({status}): {text}"
            )));
        }
        Ok(())
    }
}

fn data_to_json(data: &[u8]) -> serde_json::Value {
    match std::str::from_utf8(data) {
        Ok(text) => serde_json::Value::String(text.to_owned()),
        Err(_) => {
            const TABLE: &[u8] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            let mut i = 0;
            while i < data.len() {
                let b0 = data[i];
                let b1 = if i + 1 < data.len() { data[i + 1] } else { 0 };
                let b2 = if i + 2 < data.len() { data[i + 2] } else { 0 };
                let n = if i + 2 < data.len() {
                    3
                } else if i + 1 < data.len() {
                    2
                } else {
                    1
                };
                let triple = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
                out.push(TABLE[((triple >> 18) & 63) as usize] as char);
                out.push(TABLE[((triple >> 12) & 63) as usize] as char);
                out.push(if n > 1 {
                    TABLE[((triple >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if n > 2 {
                    TABLE[(triple & 63) as usize] as char
                } else {
                    '='
                });
                i += 3;
            }
            serde_json::json!({ "base64": out })
        }
    }
}

fn extract_pid(bytes: &[u8]) -> Option<i64> {
    for value in parse_connect_json_messages(bytes) {
        if let Some(pid) = value.get("pid").and_then(|p| p.as_i64()) {
            return Some(pid);
        }
        if let Some(pid) = value
            .pointer("/event/start/pid")
            .and_then(|p| p.as_i64())
            .or_else(|| value.pointer("/process/pid").and_then(|p| p.as_i64()))
        {
            return Some(pid);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_spawn_shape() {
        let spawn = PtySpawn::default();
        assert_eq!(spawn.cols, 80);
        assert!(!spawn.command.is_empty());
    }
}
