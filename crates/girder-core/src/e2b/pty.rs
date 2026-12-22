//! E2B PTY sessions (`subprocess-e2b` terminal alignment).
//!
//! Official envd surface is `process.Process/*`. A failed Start or Connect is surfaced, never ignored.

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::Mutex;

use crate::e2b::envd::{self, encode_connect_unary_request};
use crate::e2b::environment::{
    bootstrap_environment, read_remote_environment, serialize_remote_environment,
};
use crate::e2b::{E2BError, Runtime, SandboxInfo, e2b_control_envs, quote_e2b_shell_arg};

const TERMINAL_RUNNER_SOURCE: &str = r#"#!/bin/bash
set -euo pipefail
dsh_state=$1
mapfile -d '' -t dsh_env < "$dsh_state/environment"
mapfile -d '' -t dsh_argv < "$dsh_state/argv"
dsh_output_marker=$(<"$dsh_state/output-marker")
rm -f -- "$dsh_state/environment" "$dsh_state/argv" "$dsh_state/output-marker" "$dsh_state/runner.bash"
if (( ${#dsh_argv[@]} == 0 )); then
  printf 'terminal runner received empty argv\n' >&2
  exit 125
fi
printf '%s' "$dsh_output_marker"
exec env -i -- "${dsh_env[@]}" "${dsh_argv[@]}"
"#;

/// Spec for one remote PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PtySpawn {
    /// Argument vector; `argv[0]` is the program.
    pub argv: Vec<String>,
    /// Command line fallback when argv is empty.
    pub command: String,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
    /// TERM.
    pub terminal_type: String,
    /// Working directory.
    pub cwd: Option<String>,
    /// Cleanup grace.
    pub grace_ms: u64,
}

impl Default for PtySpawn {
    fn default() -> Self {
        Self {
            argv: vec!["/bin/bash".to_owned()],
            command: "/bin/bash".to_owned(),
            cols: 80,
            rows: 24,
            terminal_type: "xterm-256color".to_owned(),
            cwd: None,
            grace_ms: 1_000,
        }
    }
}

#[derive(Default)]
struct PtyState {
    buffered: Vec<u8>,
    published: bool,
    marker: Vec<u8>,
    pending: Vec<u8>,
    exit_code: Option<i32>,
    finished: bool,
    finished_with_end: bool,
    stream_error: Option<String>,
}

/// Live E2B PTY handle.
pub struct E2BPty {
    runtime: Arc<Runtime>,
    info: Arc<SandboxInfo>,
    /// Process id assigned by envd.
    pub pid: i64,
    session_id: i32,
    state_dir: String,
    grace_ms: u64,
    poll_ms: u64,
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
    /// Creates a PTY, runs the bootstrap runner, and waits for the output marker.
    pub async fn create(runtime: Arc<Runtime>, spawn: PtySpawn) -> Result<Self, E2BError> {
        let argv = if spawn.argv.is_empty() {
            if spawn.command.trim().is_empty() {
                return Err(E2BError::Protocol(
                    "subprocess-e2b: terminal argv must contain a program".to_owned(),
                ));
            }
            vec![spawn.command.clone()]
        } else {
            spawn.argv.clone()
        };
        if argv.iter().any(|value| value.contains('\0')) {
            return Err(E2BError::Protocol(
                "subprocess-e2b: terminal argv must not contain NUL bytes".to_owned(),
            ));
        }
        let info = runtime.get_sandbox().await?;
        let state_dir = format!("{}/terminals/{}", runtime.runtime_root(), uuid_like());
        let marker = format!("dsh-e2b-bootstrap:{}", uuid_like());
        let ambient = read_remote_environment(runtime.as_ref(), &info).await?;
        let bootstrap = bootstrap_environment(&ambient);
        envd::make_dir(runtime.as_ref(), &info, &state_dir).await?;
        let chmod_dir = envd::run_control(
            runtime.as_ref(),
            &info,
            &format!("chmod 700 -- {}", quote_e2b_shell_arg(&state_dir)),
            &bootstrap,
        )
        .await?;
        if !chmod_dir.is_success() {
            return Err(E2BError::Protocol(format!(
                "chmod 700 failed for terminal state directory: {}",
                chmod_dir.stderr.trim()
            )));
        }
        let environment = serialize_remote_environment(&ambient, &[])?;
        let argv_bytes: Vec<u8> = argv
            .iter()
            .flat_map(|value| {
                let mut bytes = value.as_bytes().to_vec();
                bytes.push(0);
                bytes
            })
            .collect();
        envd::write_file(
            runtime.as_ref(),
            &info,
            &format!("{state_dir}/runner.bash"),
            TERMINAL_RUNNER_SOURCE.as_bytes(),
            None,
        )
        .await?;
        envd::write_file(
            runtime.as_ref(),
            &info,
            &format!("{state_dir}/environment"),
            environment.as_bytes(),
            None,
        )
        .await?;
        envd::write_file(
            runtime.as_ref(),
            &info,
            &format!("{state_dir}/argv"),
            &argv_bytes,
            None,
        )
        .await?;
        envd::write_file(
            runtime.as_ref(),
            &info,
            &format!("{state_dir}/output-marker"),
            marker.as_bytes(),
            None,
        )
        .await?;
        let chmod_files = envd::run_control(
            runtime.as_ref(),
            &info,
            &format!(
                "chmod 600 -- {} {} {} {}",
                quote_e2b_shell_arg(&format!("{state_dir}/runner.bash")),
                quote_e2b_shell_arg(&format!("{state_dir}/environment")),
                quote_e2b_shell_arg(&format!("{state_dir}/argv")),
                quote_e2b_shell_arg(&format!("{state_dir}/output-marker"))
            ),
            &bootstrap,
        )
        .await?;
        if !chmod_files.is_success() {
            return Err(E2BError::Protocol(format!(
                "chmod 600 failed for terminal private files: {}",
                chmod_files.stderr.trim()
            )));
        }

        let mut envs = e2b_control_envs(&bootstrap);
        envs.insert("TERM".to_owned(), spawn.terminal_type.clone());
        for (key, value) in &bootstrap {
            if key != "HOME" {
                envs.insert(key.clone(), value.clone());
            }
        }
        let cwd = spawn
            .cwd
            .clone()
            .unwrap_or_else(|| runtime.cwd().to_owned());
        let env_map: serde_json::Map<String, serde_json::Value> = envs
            .iter()
            .map(|(key, value)| (key.clone(), serde_json::Value::String(value.clone())))
            .collect();
        let body = serde_json::json!({
            "process": {
                "cmd": "/bin/bash",
                "args": ["-l"],
                "envs": env_map,
                "cwd": cwd,
            },
            "pty": { "size": { "cols": spawn.cols, "rows": spawn.rows } },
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

        let state = Arc::new(Mutex::new(PtyState {
            marker: marker.into_bytes(),
            ..PtyState::default()
        }));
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
            if let Some(pid) = envd::extract_pid(&events) {
                break pid;
            }
            if state.lock().await.finished {
                return Err(E2BError::Protocol(
                    "process.Process/Start ended before pid".to_owned(),
                ));
            }
        };
        if pid <= 0 {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: E2B returned invalid terminal pid {pid}"
            )));
        }

        let pump_state = Arc::clone(&state);
        let pump_runtime = Arc::clone(&runtime);
        let pump_info = Arc::clone(&info);
        tokio::spawn(async move {
            pump_byte_stream(&pump_state, byte_stream, pending).await;
            let needs_connect = {
                let guard = pump_state.lock().await;
                guard.exit_code.is_none() && !guard.finished_with_end
            };
            if needs_connect {
                loop {
                    match connect_process_stream(&pump_runtime, &pump_info, pid).await {
                        Ok(response) if response.status().is_success() => {
                            pump_byte_stream(&pump_state, response.bytes_stream(), Vec::new())
                                .await;
                        }
                        Ok(response) => {
                            let status = response.status();
                            let text = response.text().await.unwrap_or_default();
                            pump_state.lock().await.stream_error =
                                Some(format!("process.Process/Connect failed ({status}): {text}"));
                            break;
                        }
                        Err(error) => {
                            pump_state.lock().await.stream_error = Some(error.to_string());
                            break;
                        }
                    }
                    let done = {
                        let guard = pump_state.lock().await;
                        guard.finished_with_end || guard.exit_code.is_some()
                    };
                    if done {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }
            pump_state.lock().await.finished = true;
        });

        let runner = format!(
            "exec /bin/bash {} {}\r",
            quote_e2b_shell_arg(&format!("{state_dir}/runner.bash")),
            quote_e2b_shell_arg(&state_dir)
        );
        send_pty_input(runtime.as_ref(), &info, pid, runner.as_bytes()).await?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            {
                let guard = state.lock().await;
                if guard.published {
                    break;
                }
                if guard.finished_with_end {
                    return Err(E2BError::Protocol(
                        "subprocess-e2b: terminal exited before publishing its output boundary"
                            .to_owned(),
                    ));
                }
                if let Some(error) = &guard.stream_error {
                    return Err(E2BError::Protocol(error.clone()));
                }
            }
            if std::time::Instant::now() >= deadline {
                return Err(E2BError::Protocol(
                    "subprocess-e2b: terminal exited before publishing its output boundary"
                        .to_owned(),
                ));
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let session_id = terminal_session_id(runtime.as_ref(), &info, pid).await?;
        Ok(Self {
            runtime,
            info,
            pid,
            session_id,
            state_dir,
            grace_ms: spawn.grace_ms,
            poll_ms: 20,
            state,
        })
    }

    /// Drains buffered PTY data after the bootstrap marker.
    pub async fn data(&self) -> Vec<u8> {
        let mut guard = self.state.lock().await;
        std::mem::take(&mut guard.buffered)
    }

    /// Stream error from a failed Connect, if any.
    pub async fn stream_error(&self) -> Option<String> {
        self.state.lock().await.stream_error.clone()
    }

    /// Sends input to the PTY.
    pub async fn send_input(&self, data: &[u8]) -> Result<(), E2BError> {
        send_pty_input(self.runtime.as_ref(), &self.info, self.pid, data).await
    }

    /// Resizes the PTY.
    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), E2BError> {
        let body = serde_json::json!({
            "process": { "pid": self.pid },
            "pty": { "size": { "cols": cols, "rows": rows } },
        });
        process_unary(self.runtime.as_ref(), &self.info, "Update", body).await
    }

    /// Inspects the foreground process group.
    pub async fn inspect_foreground(&self) -> Result<Option<i32>, E2BError> {
        match envd::run_control(
            self.runtime.as_ref(),
            &self.info,
            &format!("ps -o tpgid= -p {}", self.pid),
            &[],
        )
        .await
        {
            Ok(result) if result.is_success() => {
                let raw = result.stdout.trim();
                let id = raw.parse::<i32>().map_err(|_| {
                    E2BError::Protocol(format!(
                        "subprocess-e2b: cannot resolve foreground process group for terminal {}",
                        self.pid
                    ))
                })?;
                Ok(Some(id))
            }
            Ok(_) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Signals the foreground process group. Refuses SIGKILL of the terminal shell.
    pub async fn signal_foreground(&self, signal: &str) -> Result<i32, E2BError> {
        let Some(pgid) = self.inspect_foreground().await? else {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: cannot resolve foreground process group for terminal {}",
                self.pid
            )));
        };
        let signal = signal.trim().trim_start_matches("SIG");
        if signal.eq_ignore_ascii_case("KILL") && pgid as i64 == self.pid {
            return Err(E2BError::Protocol(
                "refusing to SIGKILL the terminal shell; terminate the terminal session instead"
                    .to_owned(),
            ));
        }
        envd::run_control(
            self.runtime.as_ref(),
            &self.info,
            &format!("kill -{signal} -- -{pgid}"),
            &[],
        )
        .await?;
        Ok(pgid)
    }

    /// Sends a signal to the PTY process.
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
        process_unary(self.runtime.as_ref(), &self.info, "SendSignal", body).await
    }

    /// Waits until the stream reports an end event.
    pub async fn wait(&self) -> Result<Option<i32>, E2BError> {
        loop {
            {
                let guard = self.state.lock().await;
                if let Some(error) = &guard.stream_error {
                    return Err(E2BError::Protocol(error.clone()));
                }
                if let Some(code) = guard.exit_code {
                    return Ok(Some(code));
                }
                if guard.finished {
                    return Ok(guard.exit_code);
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Session teardown: TERM then KILL remaining groups, then prove the session is gone.
    pub async fn terminate(&self) -> Result<(), E2BError> {
        let mut groups =
            session_process_groups(self.runtime.as_ref(), &self.info, self.session_id).await?;
        if !groups.is_empty() {
            signal_session_groups(self.runtime.as_ref(), &self.info, &groups, "TERM").await?;
            groups = await_session_empty(
                self.runtime.as_ref(),
                &self.info,
                self.session_id,
                self.grace_ms,
                self.poll_ms,
                false,
            )
            .await?;
        }
        let mut top_level_exited = self.top_level_exited().await;
        if groups.is_empty() && !top_level_exited {
            let _ =
                tokio::time::timeout(std::time::Duration::from_millis(self.grace_ms), self.wait())
                    .await;
            top_level_exited = self.top_level_exited().await;
        }
        if !groups.is_empty() || !top_level_exited {
            if !top_level_exited {
                self.kill("SIGKILL").await?;
            }
            groups = await_session_empty(
                self.runtime.as_ref(),
                &self.info,
                self.session_id,
                self.grace_ms,
                self.poll_ms,
                true,
            )
            .await?;
            if !self.top_level_exited().await {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(self.grace_ms),
                    self.wait(),
                )
                .await;
            }
        }
        if !groups.is_empty() {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: terminal cleanup failed; surviving process groups: {}",
                groups
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
        if !self.top_level_exited().await {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: terminal cleanup failed; surviving pid: {}",
                self.pid
            )));
        }
        let _ = envd::remove(self.runtime.as_ref(), &self.info, &self.state_dir).await;
        Ok(())
    }

    async fn top_level_exited(&self) -> bool {
        let guard = self.state.lock().await;
        guard.finished || guard.exit_code.is_some()
    }
}

async fn send_pty_input(
    runtime: &Runtime,
    info: &SandboxInfo,
    pid: i64,
    data: &[u8],
) -> Result<(), E2BError> {
    let body = serde_json::json!({
        "process": { "pid": pid },
        "input": { "pty": String::from_utf8_lossy(data) },
    });
    process_unary(runtime, info, "SendInput", body).await
}

async fn process_unary(
    runtime: &Runtime,
    info: &SandboxInfo,
    method: &str,
    body: serde_json::Value,
) -> Result<(), E2BError> {
    let url = format!("{}/process.Process/{method}", runtime.envd_base(info));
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
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(E2BError::Protocol(format!(
            "process.Process/{method} failed ({status}): {text}"
        )));
    }
    Ok(())
}

async fn terminal_session_id(
    runtime: &Runtime,
    info: &SandboxInfo,
    pid: i64,
) -> Result<i32, E2BError> {
    let result = envd::run_control(runtime, info, &format!("ps -o sid= -p {pid}"), &[]).await?;
    result.stdout.trim().parse::<i32>().map_err(|_| {
        E2BError::Protocol(format!(
            "subprocess-e2b: cannot resolve process session for terminal {pid}"
        ))
    })
}

async fn session_process_groups(
    runtime: &Runtime,
    info: &SandboxInfo,
    session_id: i32,
) -> Result<Vec<i32>, E2BError> {
    let result = match envd::run_control(
        runtime,
        info,
        &format!(
            "set -o pipefail; ps -eo sid=,pgid=,stat= | awk '$1 == {session_id} && $3 !~ /^[ZXx]/ {{ print $2 }}'"
        ),
        &[],
    )
    .await
    {
        Ok(result) => result,
        Err(E2BError::NotFound(_)) | Err(E2BError::Disposed) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut groups = Vec::new();
    for raw in result.stdout.split_whitespace() {
        let group = raw.parse::<i32>().map_err(|_| {
            E2BError::Protocol(format!(
                "subprocess-e2b: invalid process group {raw:?} in terminal session {session_id}"
            ))
        })?;
        if group <= 1 {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: unsafe process group {group} in terminal session {session_id}"
            )));
        }
        if !groups.contains(&group) {
            groups.push(group);
        }
    }
    Ok(groups)
}

async fn signal_session_groups(
    runtime: &Runtime,
    info: &SandboxInfo,
    groups: &[i32],
    signal: &str,
) -> Result<(), E2BError> {
    let list = groups
        .iter()
        .map(|group| format!("-{group}"))
        .collect::<Vec<_>>()
        .join(" ");
    envd::run_control(runtime, info, &format!("kill -{signal} -- {list}"), &[]).await?;
    Ok(())
}

async fn await_session_empty(
    runtime: &Runtime,
    info: &SandboxInfo,
    session_id: i32,
    grace_ms: u64,
    poll_ms: u64,
    kill: bool,
) -> Result<Vec<i32>, E2BError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(grace_ms);
    loop {
        let groups = session_process_groups(runtime, info, session_id).await?;
        if groups.is_empty() {
            return Ok(groups);
        }
        if kill {
            signal_session_groups(runtime, info, &groups, "KILL").await?;
            if std::time::Instant::now() >= deadline {
                return session_process_groups(runtime, info, session_id).await;
            }
        } else if std::time::Instant::now() >= deadline {
            return Ok(groups);
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let sleep_ms = poll_ms.min(remaining.as_millis() as u64).max(1);
        tokio::time::sleep(std::time::Duration::from_millis(sleep_ms)).await;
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
        if state.lock().await.finished_with_end {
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

async fn apply_events(state: &Arc<Mutex<PtyState>>, events: &[serde_json::Value]) {
    if events.is_empty() {
        return;
    }
    let mut guard = state.lock().await;
    for value in events {
        let mut chunk = Vec::new();
        append_event_bytes(&mut chunk, value);
        filter_bootstrap(&mut guard, &chunk);
        if let Some(code) = extract_exit_code_one(value) {
            guard.exit_code = Some(code);
            guard.finished_with_end = true;
            guard.finished = true;
        }
    }
}

fn filter_bootstrap(state: &mut PtyState, data: &[u8]) {
    if state.published {
        state.buffered.extend_from_slice(data);
        return;
    }
    state.pending.extend_from_slice(data);
    if let Some(offset) = find_slice(&state.pending, &state.marker) {
        state.published = true;
        let rest = state.pending[offset + state.marker.len()..].to_vec();
        state.pending.clear();
        state.buffered.extend_from_slice(&rest);
    } else {
        let keep = state.marker.len().saturating_sub(1);
        if state.pending.len() > keep {
            let drop = state.pending.len() - keep;
            state.pending.drain(..drop);
        }
    }
}

fn find_slice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
        if let Some(text) = value.pointer(pointer).and_then(|item| item.as_str()) {
            out.extend_from_slice(&envd::decode_connect_payload(text));
        }
    }
}

fn extract_exit_code_one(value: &serde_json::Value) -> Option<i32> {
    value
        .pointer("/event/end/exitCode")
        .and_then(|code| code.as_i64())
        .or_else(|| {
            value
                .pointer("/end/exitCode")
                .and_then(|code| code.as_i64())
        })
        .or_else(|| value.get("exitCode").and_then(|code| code.as_i64()))
        .map(|code| code as i32)
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_spawn_shape() {
        let spawn = PtySpawn::default();
        assert_eq!(spawn.cols, 80);
        assert!(!spawn.argv.is_empty());
    }
}
