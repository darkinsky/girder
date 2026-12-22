//! Live stdio process in the selected E2B sandbox, used by Host LSP.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::StreamExt;
use tokio::sync::{Mutex, Notify};

use crate::e2b::envd::{self, encode_connect_unary_request};
use crate::e2b::environment::{
    bootstrap_environment, read_remote_environment, serialize_remote_environment,
};
use crate::e2b::{E2BError, Runtime, SandboxInfo, e2b_control_envs, quote_e2b_shell_arg};

/// A sandbox process with piped stdin/stdout.
pub struct E2bStdio {
    runtime: Arc<Runtime>,
    info: Arc<SandboxInfo>,
    pid: i64,
    stdout: Arc<Mutex<Vec<u8>>>,
    notify: Arc<Notify>,
    finished: Arc<AtomicBool>,
    stream_error: Arc<Mutex<Option<String>>>,
}

impl E2bStdio {
    /// Starts `argv` in the sandbox with stdin piped.
    pub async fn spawn(
        runtime: Arc<Runtime>,
        argv: &[String],
        cwd: &str,
    ) -> Result<Self, E2BError> {
        if argv.is_empty() {
            return Err(E2BError::Protocol(
                "invalid argv: expected a non-empty program name at argv[0]".to_owned(),
            ));
        }
        let info = runtime.get_sandbox().await?;
        let ambient = read_remote_environment(runtime.as_ref(), &info).await?;
        let bootstrap = bootstrap_environment(&ambient);
        let environment = serialize_remote_environment(&ambient, &[])?;
        let state_dir = format!("{}/lsp/{}", runtime.runtime_root(), uuid_like());
        envd::make_dir(runtime.as_ref(), &info, &state_dir).await?;
        envd::write_file(
            runtime.as_ref(),
            &info,
            &format!("{state_dir}/environment"),
            environment.as_bytes(),
            None,
        )
        .await?;
        let quoted = argv
            .iter()
            .map(|value| quote_e2b_shell_arg(value))
            .collect::<Vec<_>>()
            .join(" ");
        let command = format!(
            "mapfile -d '' -t dsh_e2b_env < {}; exec env -i -- \"${{dsh_e2b_env[@]}}\" {quoted}",
            quote_e2b_shell_arg(&format!("{state_dir}/environment"))
        );
        let mut envs = e2b_control_envs(&bootstrap);
        for (key, value) in &bootstrap {
            if key != "HOME" {
                envs.insert(key.clone(), value.clone());
            }
        }
        let env_map: serde_json::Map<String, serde_json::Value> = envs
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect();
        let body = serde_json::json!({
            "process": {
                "cmd": "/bin/bash",
                "args": ["-l", "-c", command],
                "envs": env_map,
                "cwd": cwd,
            },
            "stdin": true,
        });
        let url = format!("{}/process.Process/Start", runtime.envd_base(&info));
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
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Notify::new());
        let finished = Arc::new(AtomicBool::new(false));
        let stream_error = Arc::new(Mutex::new(None));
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
            let (events, consumed) = take_frames(&pending);
            if consumed > 0 {
                pending.drain(..consumed);
            }
            append_stdout(&stdout, &events).await;
            if let Some(pid) = envd::extract_pid(&events) {
                break pid;
            }
        };
        let pump_stdout = Arc::clone(&stdout);
        let pump_notify = Arc::clone(&notify);
        let pump_finished = Arc::clone(&finished);
        let pump_error = Arc::clone(&stream_error);
        let pump_runtime = Arc::clone(&runtime);
        let pump_info = Arc::clone(&info);
        tokio::spawn(async move {
            let mut ended = pump_stream(&pump_stdout, &pump_notify, byte_stream, pending).await;
            while !ended && !pump_finished.load(Ordering::SeqCst) {
                match connect_stream(&pump_runtime, &pump_info, pid).await {
                    Ok(response) if response.status().is_success() => {
                        ended = pump_stream(
                            &pump_stdout,
                            &pump_notify,
                            response.bytes_stream(),
                            Vec::new(),
                        )
                        .await;
                    }
                    Ok(response) => {
                        let status = response.status();
                        let text = response.text().await.unwrap_or_default();
                        *pump_error.lock().await =
                            Some(format!("process.Process/Connect failed ({status}): {text}"));
                        break;
                    }
                    Err(error) => {
                        *pump_error.lock().await = Some(error.to_string());
                        break;
                    }
                }
            }
            pump_finished.store(true, Ordering::SeqCst);
            pump_notify.notify_waiters();
        });
        Ok(Self {
            runtime,
            info,
            pid,
            stdout,
            notify,
            finished,
            stream_error,
        })
    }

    /// Writes bytes to the remote stdin.
    pub async fn write_all(&self, data: &[u8]) -> Result<(), String> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "input": { "stdin": String::from_utf8_lossy(data) },
        });
        let url = format!(
            "{}/process.Process/SendInput",
            self.runtime.envd_base(&self.info)
        );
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
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err("process.Process/SendInput failed".to_owned());
        }
        Ok(())
    }

    /// Reads currently buffered stdout, waiting briefly for more bytes.
    pub async fn read(&self, buf: &mut [u8]) -> Result<usize, String> {
        loop {
            {
                if let Some(error) = self.stream_error.lock().await.clone() {
                    return Err(error);
                }
                let mut stdout = self.stdout.lock().await;
                if !stdout.is_empty() {
                    let n = stdout.len().min(buf.len());
                    buf[..n].copy_from_slice(&stdout[..n]);
                    stdout.drain(..n);
                    return Ok(n);
                }
                if self.finished.load(Ordering::SeqCst) {
                    return Ok(0);
                }
            }
            self.notify.notified().await;
        }
    }

    /// Connect/stream failure, if the reconnect was rejected.
    pub async fn stream_error(&self) -> Option<String> {
        self.stream_error.lock().await.clone()
    }

    /// Whether the remote process stream has ended.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.finished.load(Ordering::SeqCst)
    }

    /// Stops the remote process.
    pub async fn terminate(&self) {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "signal": "SIGNAL_SIGKILL",
        });
        let url = format!(
            "{}/process.Process/SendSignal",
            self.runtime.envd_base(&self.info)
        );
        let request = self
            .runtime
            .http()
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Connect-Protocol-Version", "1")
            .json(&body);
        let _ = self.runtime.envd_headers(request, &self.info).send().await;
        self.finished.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

impl Drop for E2bStdio {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

async fn append_stdout(stdout: &Arc<Mutex<Vec<u8>>>, events: &[serde_json::Value]) {
    let mut guard = stdout.lock().await;
    for value in events {
        for pointer in ["/event/data/stdout", "/event/stdout"] {
            if let Some(text) = value.pointer(pointer).and_then(|item| item.as_str()) {
                guard.extend_from_slice(&envd::decode_connect_payload(text));
            }
        }
    }
}

async fn pump_stream<S, B>(
    stdout: &Arc<Mutex<Vec<u8>>>,
    notify: &Arc<Notify>,
    mut byte_stream: S,
    mut pending: Vec<u8>,
) -> bool
where
    S: futures::Stream<Item = Result<B, reqwest::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    while let Some(chunk) = byte_stream.next().await {
        let Ok(chunk) = chunk else { break };
        pending.extend_from_slice(chunk.as_ref());
        let (events, consumed) = take_frames(&pending);
        if consumed > 0 {
            pending.drain(..consumed);
        }
        append_stdout(stdout, &events).await;
        notify.notify_waiters();
        if events
            .iter()
            .any(|value| value.pointer("/event/end").is_some())
        {
            return true;
        }
    }
    false
}

async fn connect_stream(
    runtime: &Runtime,
    info: &SandboxInfo,
    pid: i64,
) -> Result<reqwest::Response, E2BError> {
    let body = serde_json::json!({ "process": { "pid": pid } });
    let url = format!("{}/process.Process/Connect", runtime.envd_base(info));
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

fn take_frames(bytes: &[u8]) -> (Vec<serde_json::Value>, usize) {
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
        if let Ok(value) =
            serde_json::from_slice::<serde_json::Value>(&bytes[offset + 5..offset + 5 + len])
        {
            out.push(value);
        }
        offset += 5 + len;
    }
    (out, offset)
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}
