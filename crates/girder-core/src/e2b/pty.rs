//! E2B PTY sessions (`subprocess-e2b` terminal alignment).
//!
//! Official envd surface is `process.Process/*` (Start / SendInput / Update / SendSignal / Connect).
//! There is no `pty.PTY` service — callers that hit a missing RPC see a clear protocol error,
//! never a fake local shell.

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::Mutex;

use crate::e2b::subprocess::encode_connect_unary_request;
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

#[derive(Default)]
struct PtyState {
    buffered: Vec<u8>,
    exit_code: Option<i32>,
    /// Stream pump stopped (Start and any Connect attempts done).
    finished: bool,
    /// An `end` event was observed (exit known); do not Connect again.
    finished_with_end: bool,
}

/// Live E2B PTY handle.
pub struct E2BPty {
    runtime: Arc<Runtime>,
    info: Arc<SandboxInfo>,
    /// Process id assigned by envd.
    pub pid: i64,
    state: Arc<Mutex<PtyState>>,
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
    /// Creates a PTY via `process.Process/Start` and keeps the server stream for data/wait.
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
            "pty": { "size": { "cols": spawn.cols, "rows": spawn.rows } },
        });
        let base = Runtime::envd_base(&info, &runtime.domain());
        let url = format!("{base}/process.Process/Start");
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
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "process.Process/Start failed ({status}): {text}"
            )));
        }

        let state = Arc::new(Mutex::new(PtyState::default()));
        let mut byte_stream = response.bytes_stream();
        let mut pending = Vec::new();
        let pid = loop {
            let Some(chunk) = byte_stream.next().await else {
                return Err(E2BError::Protocol(
                    "process.Process/Start closed before pid".to_owned(),
                ));
            };
            let chunk = chunk.map_err(|error| E2BError::Transport(error.to_string()))?;
            pending.extend_from_slice(&chunk);
            let (events, consumed) = take_connect_messages(&pending);
            if consumed > 0 {
                pending.drain(..consumed);
            }
            apply_events(&state, &events).await;
            if let Some(pid) = extract_pid_from_events(&events) {
                break pid;
            }
            let guard = state.lock().await;
            if guard.finished {
                return Err(E2BError::Protocol(
                    "process.Process/Start ended before pid".to_owned(),
                ));
            }
        };

        let pump_state = Arc::clone(&state);
        let pump_runtime = Arc::clone(&runtime);
        let pump_info = Arc::clone(&info);
        tokio::spawn(async move {
            pump_byte_stream(&pump_state, byte_stream, pending).await;
            // Start stream ended without an end event — reconnect via process.Process/Connect.
            let needs_connect = {
                let guard = pump_state.lock().await;
                guard.exit_code.is_none() && !guard.finished_with_end
            };
            if needs_connect {
                if let Ok(response) = connect_process_stream(&pump_runtime, &pump_info, pid).await {
                    if response.status().is_success() {
                        pump_byte_stream(&pump_state, response.bytes_stream(), Vec::new()).await;
                    }
                }
            }
            let mut guard = pump_state.lock().await;
            guard.finished = true;
        });

        Ok(Self {
            runtime,
            info,
            pid,
            state,
        })
    }

    /// Drains buffered PTY/stdout data collected from the Start stream so far.
    pub async fn data(&self) -> Vec<u8> {
        let mut guard = self.state.lock().await;
        std::mem::take(&mut guard.buffered)
    }

    /// Sends input to the PTY (`process.Process/SendInput` with `input.pty`).
    pub async fn send_input(&self, data: &[u8]) -> Result<(), E2BError> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "input": { "pty": String::from_utf8_lossy(data) },
        });
        self.process_unary("SendInput", body).await
    }

    /// Resizes the PTY (`process.Process/Update` with `pty.size`).
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), E2BError> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "pty": { "size": { "cols": cols, "rows": rows } },
        });
        self.process_unary("Update", body).await
    }

    /// Sends a signal (`process.Process/SendSignal`).
    pub async fn kill(&self, signal: &str) -> Result<(), E2BError> {
        let signal = match signal.trim() {
            "" | "SIGKILL" | "9" => "SIGNAL_SIGKILL",
            "SIGTERM" | "15" => "SIGNAL_SIGTERM",
            "SIGINT" | "2" => "SIGNAL_SIGINT",
            other if other.starts_with("SIGNAL_") => other,
            other => other,
        };
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "signal": signal,
        });
        self.process_unary("SendSignal", body).await
    }

    /// Waits until the Start stream reports an end event (or the process disappears).
    pub async fn wait(&self) -> Result<Option<i32>, E2BError> {
        loop {
            {
                let guard = self.state.lock().await;
                if let Some(code) = guard.exit_code {
                    return Ok(Some(code));
                }
                if guard.finished {
                    return Ok(guard.exit_code);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    async fn process_unary(&self, method: &str, body: serde_json::Value) -> Result<(), E2BError> {
        let base = Runtime::envd_base(&self.info, &self.runtime.domain());
        let url = format!("{base}/process.Process/{method}");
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
                "process.Process/{method} failed ({status}): {text}"
            )));
        }
        Ok(())
    }
}

fn take_connect_messages(bytes: &[u8]) -> (Vec<serde_json::Value>, usize) {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        let len = u32::from_be_bytes([
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
        ]) as usize;
        if offset + 5 + len > bytes.len() {
            break;
        }
        let chunk = &bytes[offset + 5..offset + 5 + len];
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(chunk) {
            out.push(value);
        }
        offset += 5 + len;
    }
    (out, offset)
}

async fn pump_byte_stream<S, B>(
    state: &Arc<Mutex<PtyState>>,
    mut byte_stream: S,
    mut pending: Vec<u8>,
) where
    S: futures::Stream<Item = Result<B, reqwest::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    while let Some(chunk) = byte_stream.next().await {
        let Ok(chunk) = chunk else { break };
        pending.extend_from_slice(chunk.as_ref());
        let (events, consumed) = take_connect_messages(&pending);
        if consumed > 0 {
            pending.drain(..consumed);
        }
        apply_events(state, &events).await;
        let done = {
            let guard = state.lock().await;
            guard.finished_with_end
        };
        if done {
            break;
        }
    }
}

async fn connect_process_stream(
    runtime: &Runtime,
    info: &SandboxInfo,
    pid: i64,
) -> Result<reqwest::Response, E2BError> {
    let body = serde_json::json!({ "process": { "pid": pid } });
    let base = Runtime::envd_base(info, &runtime.domain());
    let url = format!("{base}/process.Process/Connect");
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/connect+json")
        .header("Connect-Protocol-Version", "1")
        .body(encode_connect_unary_request(&body));
    runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))
}

async fn apply_events(state: &Arc<Mutex<PtyState>>, events: &[serde_json::Value]) {
    if events.is_empty() {
        return;
    }
    let mut guard = state.lock().await;
    for value in events {
        append_event_bytes(&mut guard.buffered, value);
        if let Some(code) = extract_exit_code_one(value) {
            guard.exit_code = Some(code);
            guard.finished_with_end = true;
            guard.finished = true;
        }
    }
}

fn append_event_bytes(out: &mut Vec<u8>, value: &serde_json::Value) {
    for pointer in [
        "/event/data/pty",
        "/event/data/stdout",
        "/event/data/stderr",
        "/event/pty",
        "/event/stdout",
        "/event/stderr",
    ] {
        if let Some(text) = value.pointer(pointer).and_then(|v| v.as_str()) {
            out.extend_from_slice(text.as_bytes());
        }
    }
}

fn extract_pid_from_events(events: &[serde_json::Value]) -> Option<i64> {
    for value in events {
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

fn extract_exit_code_one(value: &serde_json::Value) -> Option<i32> {
    value
        .pointer("/event/end/exitCode")
        .and_then(|c| c.as_i64())
        .or_else(|| value.pointer("/end/exitCode").and_then(|c| c.as_i64()))
        .or_else(|| value.get("exitCode").and_then(|c| c.as_i64()))
        .map(|code| code as i32)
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

    #[test]
    fn take_connect_messages_parses_frames() {
        let body = serde_json::json!({"event":{"start":{"pid":9}}});
        let framed = encode_connect_unary_request(&body);
        let (events, consumed) = take_connect_messages(&framed);
        assert_eq!(consumed, framed.len());
        assert_eq!(extract_pid_from_events(&events), Some(9));
    }
}
