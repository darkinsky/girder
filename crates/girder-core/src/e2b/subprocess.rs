//! E2B subprocess adapter (`@deepseek-ai/dsh-subprocess-e2b` alignment).
//!
//! Commands start asynchronously through a remote wrapper that publishes a process-group id,
//! scrubs the environment, and tears down with TERM then KILL.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use tokio::sync::Mutex;

use crate::e2b::envd::{self, encode_connect_unary_request};
use crate::e2b::environment::{
    bootstrap_environment, read_remote_environment, serialize_remote_environment,
};
use crate::e2b::output::{Base64Decoder, OUTPUT_COMPLETE_FRAME};
use crate::e2b::{
    E2BError, Runtime, SandboxInfo, e2b_control_envs, posix_resolve, quote_e2b_shell_arg,
};

const OUTPUT_ENCODER_SOURCE: &str = concat!(
    "(async () => {\n",
    "  for await (const chunk of process.stdin) {\n",
    "    if (!process.stdout.write(chunk.toString('base64') + '\\n')) {\n",
    "      await new Promise(resolve => process.stdout.once('drain', resolve))\n",
    "    }\n",
    "  }\n",
    "  if (!process.stdout.write(\"!dsh-e2b-output-complete!\" + '\\n')) {\n",
    "    await new Promise(resolve => process.stdout.once('drain', resolve))\n",
    "  }\n",
    "})().catch(() => { process.exitCode = 1 })"
);

/// Default remote status poll cadence.
pub const DEFAULT_POLL_MS: u64 = 20;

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

impl From<envd::CommandResult> for CommandResult {
    fn from(value: envd::CommandResult) -> Self {
        Self {
            exit_code: value.exit_code,
            stdout: value.stdout,
            stderr: value.stderr,
        }
    }
}

/// Spawn request for one remote process.
#[derive(Clone, Debug)]
pub struct SpawnSpec {
    /// Argument vector; `argv[0]` is the program.
    pub argv: Vec<String>,
    /// Working directory; defaults to the runtime cwd.
    pub cwd: Option<String>,
    /// Explicit environment overlays applied after scrubbing.
    pub env: Vec<(String, Option<String>)>,
    /// Optional stdin bytes written after the wrapper is ready.
    pub stdin: Option<Vec<u8>>,
    /// Cleanup grace in milliseconds.
    pub grace_ms: u64,
    /// Collect stdout/stderr spill cap; `None` keeps output in memory only.
    pub spill_bytes: Option<u64>,
}

impl Default for SpawnSpec {
    fn default() -> Self {
        Self {
            argv: Vec::new(),
            cwd: None,
            env: Vec::new(),
            stdin: None,
            grace_ms: 1_000,
            spill_bytes: None,
        }
    }
}

/// Live subprocess handle.
#[derive(Clone)]
pub struct SpawnHandle {
    runtime: Arc<Runtime>,
    spec: SpawnSpec,
    state_dir: String,
    poll_ms: u64,
    inner: Arc<Mutex<HandleState>>,
}

struct HandleState {
    pid: Option<i64>,
    pgid: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
    done: bool,
}

impl SpawnHandle {
    /// Process-group id once published.
    pub async fn pgid(&self) -> Option<i32> {
        self.inner.lock().await.pgid
    }

    /// Collected stdout so far.
    pub async fn stdout(&self) -> Vec<u8> {
        self.inner.lock().await.stdout.clone()
    }

    /// Collected stderr so far.
    pub async fn stderr(&self) -> Vec<u8> {
        self.inner.lock().await.stderr.clone()
    }

    /// Waits until the remote wrapper publishes an exit code or the sandbox disappears.
    pub async fn wait(&self) -> Result<Option<i32>, E2BError> {
        loop {
            {
                let guard = self.inner.lock().await;
                if guard.done {
                    return Ok(guard.exit_code);
                }
            }
            match self.runtime.get_sandbox().await {
                Ok(info) => {
                    if let Ok(bytes) = envd::read_file(
                        self.runtime.as_ref(),
                        &info,
                        &format!("{}/exit-code", self.state_dir),
                    )
                    .await
                    {
                        let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                        if !text.is_empty() {
                            let code = text.parse::<i32>().ok();
                            let mut guard = self.inner.lock().await;
                            guard.exit_code = code;
                            // Keep waiting for the Start stream so collected stdout/stderr land
                            // on the handle before callers read them.
                        }
                    }
                    if let Ok(bytes) = envd::read_file(
                        self.runtime.as_ref(),
                        &info,
                        &format!("{}/pid", self.state_dir),
                    )
                    .await
                    {
                        let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                        if let Ok(pgid) = text.parse::<i32>() {
                            self.inner.lock().await.pgid = Some(pgid);
                        }
                    }
                }
                Err(E2BError::Disposed) | Err(E2BError::NotFound(_)) => {
                    let mut guard = self.inner.lock().await;
                    guard.done = true;
                    return Ok(guard.exit_code);
                }
                Err(error) => return Err(error),
            }
            tokio::time::sleep(Duration::from_millis(self.poll_ms)).await;
        }
    }

    /// TERM, wait grace, then KILL. Missing sandbox is quiescence.
    pub async fn terminate(&self) -> Result<(), E2BError> {
        let pgid = {
            let guard = self.inner.lock().await;
            guard.pgid.or(guard.pid.map(|pid| pid as i32))
        };
        let Some(pgid) = pgid.filter(|id| *id > 1) else {
            return Ok(());
        };
        let info = match self.runtime.get_sandbox().await {
            Ok(info) => info,
            Err(E2BError::Disposed) | Err(E2BError::NotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        signal_group(self.runtime.as_ref(), &info, pgid, "TERM").await?;
        if wait_group_exit(
            self.runtime.as_ref(),
            &info,
            pgid,
            self.spec.grace_ms,
            self.poll_ms,
        )
        .await?
        {
            return Ok(());
        }
        signal_group(self.runtime.as_ref(), &info, pgid, "KILL").await?;
        if wait_group_exit(
            self.runtime.as_ref(),
            &info,
            pgid,
            self.spec.grace_ms,
            self.poll_ms,
        )
        .await?
        {
            return Ok(());
        }
        Err(E2BError::Protocol(format!(
            "subprocess-e2b: remote process group {pgid} remained live after force termination"
        )))
    }
}

/// E2B command manager bound to a shared [`Runtime`].
#[derive(Clone)]
pub struct E2BSubprocess {
    runtime: Arc<Runtime>,
    poll_ms: u64,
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
        Self {
            runtime,
            poll_ms: DEFAULT_POLL_MS,
        }
    }

    /// Sets the poll cadence.
    #[must_use]
    pub fn with_poll_ms(mut self, poll_ms: u64) -> Self {
        self.poll_ms = poll_ms.max(1);
        self
    }

    /// Runs a command line via the scrubbed wrapper inside the sandbox.
    pub async fn run(&self, line: &str) -> Result<CommandResult, E2BError> {
        if line.trim().is_empty() {
            return Err(E2BError::Protocol("blank command".to_owned()));
        }
        let handle = self
            .spawn(SpawnSpec {
                argv: vec!["/bin/bash".to_owned(), "-c".to_owned(), line.to_owned()],
                cwd: Some(self.runtime.cwd().to_owned()),
                grace_ms: 1_000,
                ..SpawnSpec::default()
            })
            .await?;
        let code = handle.wait().await?;
        Ok(CommandResult {
            exit_code: code,
            stdout: String::from_utf8_lossy(&handle.stdout().await).into_owned(),
            stderr: String::from_utf8_lossy(&handle.stderr().await).into_owned(),
        })
    }

    /// Runs a control-plane command (realpath, chmod, probe) without the user wrapper.
    pub async fn run_control(&self, line: &str) -> Result<CommandResult, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        Ok(envd::run_control(self.runtime.as_ref(), &info, line, &[])
            .await?
            .into())
    }

    /// Resolves an executable: absolute `-x`, reject relative paths, PATH search, one absolute result.
    pub async fn resolve_executable(
        &self,
        command: &str,
        path_env: Option<&str>,
    ) -> Result<String, E2BError> {
        if command.is_empty() {
            return Err(E2BError::Protocol(
                "subprocess-e2b: executable name must be non-empty".to_owned(),
            ));
        }
        let info = self.runtime.get_sandbox().await?;
        if command.starts_with('/') {
            let quoted = quote_e2b_shell_arg(command);
            let result = envd::run_control(
                self.runtime.as_ref(),
                &info,
                &format!("test -f {quoted} -a -x {quoted}"),
                &[],
            )
            .await?;
            if !result.is_success() {
                return Err(E2BError::Protocol(format!(
                    "subprocess-e2b: executable {command:?} is not an executable file"
                )));
            }
            return Ok(command.to_owned());
        }
        if command.contains('/') {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: command {command:?} is a relative path; use an absolute path or a bare PATH name"
            )));
        }
        let prefix = path_env
            .map(|path| format!("PATH={} ", quote_e2b_shell_arg(path)))
            .unwrap_or_default();
        let result = envd::run_control(
            self.runtime.as_ref(),
            &info,
            &format!("{prefix}command -v -- {}", quote_e2b_shell_arg(command)),
            &[],
        )
        .await?;
        if !result.is_success() {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: executable {command:?} did not resolve to one absolute path"
            )));
        }
        let executable = result.stdout.trim().to_owned();
        if executable.contains('\n') || (!executable.starts_with('/') && !executable.contains('/'))
        {
            return Err(E2BError::Protocol(format!(
                "subprocess-e2b: executable {command:?} did not resolve to one absolute path"
            )));
        }
        Ok(posix_resolve(self.runtime.cwd(), &executable))
    }

    /// Starts a command asynchronously and returns a handle immediately.
    pub async fn spawn(&self, spec: SpawnSpec) -> Result<SpawnHandle, E2BError> {
        let program = spec.argv.first().map(String::as_str).unwrap_or("");
        if program.is_empty() {
            return Err(E2BError::Protocol(
                "invalid argv: expected a non-empty program name at argv[0]".to_owned(),
            ));
        }
        if spec.grace_ms == 0 {
            return Err(E2BError::Protocol(
                "subprocess graceMs must be a positive finite number".to_owned(),
            ));
        }
        for value in &spec.argv {
            if value.contains('\0') {
                return Err(E2BError::Protocol(
                    "argument must be a string without null bytes".to_owned(),
                ));
            }
        }
        let info = self.runtime.get_sandbox().await?;
        let state_dir = format!("{}/processes/{}", self.runtime.runtime_root(), uuid_like());
        envd::make_dir(self.runtime.as_ref(), &info, &state_dir).await?;
        let ambient = read_remote_environment(self.runtime.as_ref(), &info).await?;
        let bootstrap = bootstrap_environment(&ambient);
        control_ok(
            self.runtime.as_ref(),
            &info,
            &format!("chmod 700 -- {}", quote_e2b_shell_arg(&state_dir)),
            &bootstrap,
        )
        .await?;
        let environment = serialize_remote_environment(&ambient, &spec.env)?;
        let mut private_files = vec![
            format!("{state_dir}/pid"),
            format!("{state_dir}/exit-code"),
            format!("{state_dir}/environment"),
        ];
        envd::write_file(self.runtime.as_ref(), &info, &private_files[0], b"", None).await?;
        envd::write_file(self.runtime.as_ref(), &info, &private_files[1], b"", None).await?;
        envd::write_file(
            self.runtime.as_ref(),
            &info,
            &private_files[2],
            environment.as_bytes(),
            None,
        )
        .await?;
        if spec.spill_bytes.is_some() {
            private_files.push(format!("{state_dir}/stdout.log"));
            private_files.push(format!("{state_dir}/stderr.log"));
            envd::write_file(self.runtime.as_ref(), &info, &private_files[3], b"", None).await?;
            envd::write_file(self.runtime.as_ref(), &info, &private_files[4], b"", None).await?;
        }
        let chmod_files = private_files
            .iter()
            .map(|path| quote_e2b_shell_arg(path))
            .collect::<Vec<_>>()
            .join(" ");
        control_ok(
            self.runtime.as_ref(),
            &info,
            &format!("chmod 600 -- {chmod_files}"),
            &bootstrap,
        )
        .await?;
        let cwd = spec
            .cwd
            .clone()
            .unwrap_or_else(|| self.runtime.cwd().to_owned());
        let command = wrapper_command(&spec, &state_dir);
        let mut envs = e2b_control_envs(&bootstrap);
        for (key, value) in &bootstrap {
            if key != "HOME" {
                envs.insert(key.clone(), value.clone());
            }
        }
        let inner = Arc::new(Mutex::new(HandleState {
            pid: None,
            pgid: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_code: None,
            done: false,
        }));
        let runtime = Arc::clone(&self.runtime);
        let poll_ms = self.poll_ms;
        let state_dir_clone = state_dir.clone();
        let stdin = spec.stdin.clone();
        let inner_task = Arc::clone(&inner);
        let info_task = Arc::clone(&info);
        tokio::spawn(async move {
            let result = run_background(
                runtime.as_ref(),
                &info_task,
                &command,
                &envs,
                &cwd,
                stdin.as_deref(),
                Some(Arc::clone(&inner_task)),
            )
            .await;
            let mut guard = inner_task.lock().await;
            match result {
                Ok(output) => {
                    guard.pid = output.pid;
                    guard.stdout = output.stdout;
                    guard.stderr = output.stderr;
                    if guard.exit_code.is_none() {
                        guard.exit_code = output.exit_code;
                    }
                    guard.done = true;
                }
                Err(_) => {
                    guard.done = true;
                }
            }
            let _ = (poll_ms, state_dir_clone);
        });
        // Wait briefly for pid publication so terminate() has a group to signal.
        for _ in 0..50 {
            if let Ok(bytes) =
                envd::read_file(self.runtime.as_ref(), &info, &format!("{state_dir}/pid")).await
            {
                let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                if let Ok(pgid) = text.parse::<i32>() {
                    if pgid <= 1 {
                        return Err(E2BError::Protocol(format!(
                            "subprocess-e2b: unsafe published process-group id {pgid}"
                        )));
                    }
                    inner.lock().await.pgid = Some(pgid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(self.poll_ms)).await;
        }
        Ok(SpawnHandle {
            runtime: Arc::clone(&self.runtime),
            spec,
            state_dir,
            poll_ms: self.poll_ms,
            inner,
        })
    }

    /// Spawns an interactive PTY in the shared sandbox.
    pub async fn spawn_terminal(
        &self,
        spawn: crate::e2b::pty::PtySpawn,
    ) -> Result<crate::e2b::pty::E2BPty, E2BError> {
        crate::e2b::pty::E2BPty::create(Arc::clone(&self.runtime), spawn).await
    }
}

struct BackgroundOutput {
    pid: Option<i64>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
}

async fn run_background(
    runtime: &Runtime,
    info: &SandboxInfo,
    command: &str,
    envs: &std::collections::HashMap<String, String>,
    cwd: &str,
    stdin: Option<&[u8]>,
    live: Option<Arc<Mutex<HandleState>>>,
) -> Result<BackgroundOutput, E2BError> {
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
        "stdin": stdin.is_some(),
    });
    let url = format!("{}/process.Process/Start", runtime.envd_base(info));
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
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(E2BError::Protocol(format!(
            "process.Process/Start failed ({status}): {text}"
        )));
    }
    if stdin.is_none() {
        return stream_background(response, live).await;
    }
    let stdin = stdin.unwrap_or(&[]);
    let mut stream = response.bytes_stream();
    let mut pending = Vec::new();
    let mut collected = Vec::new();
    let pid = loop {
        let Some(chunk) = futures::StreamExt::next(&mut stream).await else {
            return Err(E2BError::Protocol(
                "process.Process/Start closed before pid".to_owned(),
            ));
        };
        let chunk = chunk.map_err(|error| E2BError::Transport(error.to_string()))?;
        pending.extend_from_slice(&chunk);
        collected.extend_from_slice(&chunk);
        let events = envd::parse_connect_json_messages(&pending);
        if let Some(pid) = envd::extract_pid(&events) {
            break pid;
        }
    };
    let input = serde_json::json!({
        "process": { "pid": pid },
        "input": { "stdin": String::from_utf8_lossy(stdin) },
    });
    let url = format!("{}/process.Process/SendInput", runtime.envd_base(info));
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .json(&input);
    let send = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if !send.status().is_success() {
        return Err(E2BError::Protocol(
            "process.Process/SendInput failed".to_owned(),
        ));
    }
    let close = serde_json::json!({ "process": { "pid": pid } });
    let url = format!("{}/process.Process/CloseStdin", runtime.envd_base(info));
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .json(&close);
    let _ = runtime.envd_headers(request, info).send().await;
    while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|error| E2BError::Transport(error.to_string()))?;
        collected.extend_from_slice(&chunk);
    }
    let mut parsed = envd::parse_process_stream(&collected)?;
    if parsed.exit_code.is_none() {
        let connect_body = serde_json::json!({ "process": { "pid": pid } });
        let url = format!("{}/process.Process/Connect", runtime.envd_base(info));
        let request = runtime
            .http()
            .post(&url)
            .header("Content-Type", "application/connect+json")
            .header("Connect-Protocol-Version", "1")
            .body(encode_connect_unary_request(&connect_body));
        let connect = runtime
            .envd_headers(request, info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !connect.status().is_success() {
            let status = connect.status();
            let text = connect.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "process.Process/Connect failed ({status}): {text}"
            )));
        }
        let more = connect
            .bytes()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        let extra = envd::parse_process_stream(&more)?;
        parsed.stdout_bytes.extend_from_slice(&extra.stdout_bytes);
        parsed.stdout = String::from_utf8_lossy(&parsed.stdout_bytes).into_owned();
        if !extra.stderr.is_empty() {
            parsed.stderr.push_str(&extra.stderr);
        }
        parsed.exit_code = extra.exit_code.or(parsed.exit_code);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while parsed.exit_code.is_none() && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let request = runtime
                .http()
                .post(&url)
                .header("Content-Type", "application/connect+json")
                .header("Connect-Protocol-Version", "1")
                .body(encode_connect_unary_request(&connect_body));
            let connect = runtime
                .envd_headers(request, info)
                .send()
                .await
                .map_err(|error| E2BError::Transport(error.to_string()))?;
            if !connect.status().is_success() {
                let status = connect.status();
                let text = connect.text().await.unwrap_or_default();
                return Err(E2BError::Protocol(format!(
                    "process.Process/Connect failed ({status}): {text}"
                )));
            }
            let more = connect
                .bytes()
                .await
                .map_err(|error| E2BError::Transport(error.to_string()))?;
            let extra = envd::parse_process_stream(&more)?;
            parsed.stdout_bytes.extend_from_slice(&extra.stdout_bytes);
            if !extra.stderr.is_empty() {
                parsed.stderr.push_str(&extra.stderr);
            }
            parsed.exit_code = extra.exit_code.or(parsed.exit_code);
        }
        parsed.stdout = String::from_utf8_lossy(&parsed.stdout_bytes).into_owned();
    }
    decode_background(BackgroundOutput {
        pid: Some(pid),
        stdout: parsed.stdout_bytes,
        stderr: parsed.stderr.into_bytes(),
        exit_code: parsed.exit_code,
    })
}

fn wrapper_command(spec: &SpawnSpec, state_dir: &str) -> String {
    let argv = spec
        .argv
        .iter()
        .map(|value| quote_e2b_shell_arg(value))
        .collect::<Vec<_>>()
        .join(" ");
    let pid = quote_e2b_shell_arg(&format!("{state_dir}/pid"));
    let status = quote_e2b_shell_arg(&format!("{state_dir}/exit-code"));
    let environment = quote_e2b_shell_arg(&format!("{state_dir}/environment"));
    let stdout_path = quote_e2b_shell_arg(&format!("{state_dir}/stdout.log"));
    let stderr_path = quote_e2b_shell_arg(&format!("{state_dir}/stderr.log"));
    let encoder = format!(
        "\"$dsh_e2b_env_bin\" -i \"$dsh_e2b_node\" -e {}",
        quote_e2b_shell_arg(OUTPUT_ENCODER_SOURCE)
    );
    let stdout_redirect = match spec.spill_bytes {
        Some(max) => format!(
            "> >(\"$dsh_e2b_tee\" --output-error=warn-nopipe >(\"$dsh_e2b_head\" -c {max} > {stdout_path}) | {encoder} 2>/dev/null)"
        ),
        None => format!("> >({encoder} 2>/dev/null)"),
    };
    let stderr_redirect = match spec.spill_bytes {
        Some(max) => format!(
            "2> >(\"$dsh_e2b_tee\" --output-error=warn-nopipe >(\"$dsh_e2b_head\" -c {max} > {stderr_path}) | {encoder} >&2 2>/dev/null)"
        ),
        None => format!("2> >({encoder} >&2 2>/dev/null)"),
    };
    let inner = [
        "set +e".to_owned(),
        "dsh_e2b_env_bin=$1".to_owned(),
        "dsh_e2b_node=$2".to_owned(),
        "dsh_e2b_ps=$3".to_owned(),
        "dsh_e2b_tr=$4".to_owned(),
        "dsh_e2b_tee=$5".to_owned(),
        "dsh_e2b_head=$6".to_owned(),
        "dsh_e2b_rm=$7".to_owned(),
        "shift 7".to_owned(),
        "dsh_e2b_pgid=\"$(\"$dsh_e2b_ps\" -o pgid= -p \"$$\" | \"$dsh_e2b_tr\" -d \" \")\""
            .to_owned(),
        format!("printf '%s\\n' \"$dsh_e2b_pgid\" > {pid}"),
        format!("mapfile -d '' -t dsh_e2b_env < {environment}"),
        format!("\"$dsh_e2b_rm\" -f -- {environment}"),
        format!(
            "\"$dsh_e2b_env_bin\" -i -- \"${{dsh_e2b_env[@]}}\" \"$@\" {stdout_redirect} {stderr_redirect}"
        ),
        "dsh_e2b_status=$?".to_owned(),
        format!("printf '%s\\n' \"$dsh_e2b_status\" > {status}"),
        "wait".to_owned(),
        "exit \"$dsh_e2b_status\"".to_owned(),
    ]
    .join("\n");
    [
        format!("mapfile -d '' -t dsh_e2b_env < {environment}"),
        "dsh_e2b_env_bin=\"$(command -v env)\"".to_owned(),
        "dsh_e2b_setsid=\"$(command -v setsid)\"".to_owned(),
        "dsh_e2b_bash=\"$(command -v bash)\"".to_owned(),
        "dsh_e2b_node=\"$(command -v node)\"".to_owned(),
        "dsh_e2b_ps=\"$(command -v ps)\"".to_owned(),
        "dsh_e2b_tr=\"$(command -v tr)\"".to_owned(),
        "dsh_e2b_tee=\"$(command -v tee)\"".to_owned(),
        "dsh_e2b_head=\"$(command -v head)\"".to_owned(),
        "dsh_e2b_rm=\"$(command -v rm)\"".to_owned(),
        "for dsh_e2b_tool in \"$dsh_e2b_env_bin\" \"$dsh_e2b_setsid\" \"$dsh_e2b_bash\" \"$dsh_e2b_node\" \"$dsh_e2b_ps\" \"$dsh_e2b_tr\" \"$dsh_e2b_tee\" \"$dsh_e2b_head\" \"$dsh_e2b_rm\"; do".to_owned(),
        "  [[ \"$dsh_e2b_tool\" == /* && -x \"$dsh_e2b_tool\" ]] || exit 125".to_owned(),
        "done".to_owned(),
        format!(
            "exec \"$dsh_e2b_env_bin\" -i -- \"${{dsh_e2b_env[@]}}\" \"$dsh_e2b_setsid\" --wait -- \"$dsh_e2b_bash\" -c {} dsh-e2b \"$dsh_e2b_env_bin\" \"$dsh_e2b_node\" \"$dsh_e2b_ps\" \"$dsh_e2b_tr\" \"$dsh_e2b_tee\" \"$dsh_e2b_head\" \"$dsh_e2b_rm\" {argv}",
            quote_e2b_shell_arg(&inner)
        ),
    ]
    .join("\n")
}

async fn stream_background(
    response: reqwest::Response,
    live: Option<Arc<Mutex<HandleState>>>,
) -> Result<BackgroundOutput, E2BError> {
    let mut stream = response.bytes_stream();
    let mut pending = Vec::new();
    let mut collected = Vec::new();
    let mut live_decode = LiveDecode::default();
    let mut pid = None;
    let mut exit_code = None;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| E2BError::Transport(error.to_string()))?;
        pending.extend_from_slice(&chunk);
        collected.extend_from_slice(&chunk);
        let (events, consumed) = take_connect_messages(&pending);
        if consumed > 0 {
            pending.drain(..consumed);
        }
        if pid.is_none() {
            pid = envd::extract_pid(&events);
        }
        let mut stdout_delta = Vec::new();
        let mut stderr_delta = Vec::new();
        for value in &events {
            if let Some(code) = extract_stream_exit(value) {
                exit_code = Some(code);
            }
            stdout_delta.extend(live_decode.push_stdout(&stream_channel_bytes(value, "stdout"))?);
            stderr_delta.extend(live_decode.push_stderr(&stream_channel_bytes(value, "stderr"))?);
        }
        publish_live(&live, pid, &stdout_delta, &stderr_delta).await;
    }
    if !pending.is_empty() {
        let parsed = envd::parse_process_stream(&collected)?;
        if pid.is_none() {
            pid = envd::extract_pid(&envd::parse_connect_json_messages(&collected));
        }
        exit_code = parsed.exit_code.or(exit_code);
    }
    let published_stdout = live_decode.published_stdout;
    let published_stderr = live_decode.published_stderr;
    let output = live_decode.finish(pid, exit_code)?;
    publish_live(
        &live,
        output.pid,
        output
            .stdout
            .get(published_stdout.min(output.stdout.len())..)
            .unwrap_or(&[]),
        output
            .stderr
            .get(published_stderr.min(output.stderr.len())..)
            .unwrap_or(&[]),
    )
    .await;
    Ok(output)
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

fn stream_channel_bytes(value: &serde_json::Value, channel: &str) -> Vec<u8> {
    let pointers = [
        format!("/event/data/{channel}"),
        format!("/event/{channel}"),
        format!("/{channel}"),
    ];
    let mut out = Vec::new();
    for pointer in pointers {
        if let Some(text) = value.pointer(&pointer).and_then(serde_json::Value::as_str) {
            out.extend_from_slice(&envd::decode_connect_payload(text));
        }
    }
    out
}

fn extract_stream_exit(value: &serde_json::Value) -> Option<i32> {
    value
        .pointer("/event/end/exitCode")
        .or_else(|| value.pointer("/event/end/exit_code"))
        .or_else(|| value.pointer("/end/exitCode"))
        .or_else(|| value.get("exitCode"))
        .and_then(serde_json::Value::as_i64)
        .map(|code| code as i32)
}

async fn publish_live(
    live: &Option<Arc<Mutex<HandleState>>>,
    pid: Option<i64>,
    stdout_delta: &[u8],
    stderr_delta: &[u8],
) {
    let Some(live) = live else {
        return;
    };
    if pid.is_none() && stdout_delta.is_empty() && stderr_delta.is_empty() {
        return;
    }
    let mut guard = live.lock().await;
    if let Some(pid) = pid {
        guard.pid = Some(pid);
    }
    if !stdout_delta.is_empty() {
        guard.stdout.extend_from_slice(stdout_delta);
    }
    if !stderr_delta.is_empty() {
        guard.stderr.extend_from_slice(stderr_delta);
    }
}

#[derive(Default)]
struct LiveDecode {
    stdout_raw: Vec<u8>,
    stderr_raw: Vec<u8>,
    stdout_decoded: Vec<u8>,
    stderr_decoded: Vec<u8>,
    stdout_dec: Base64Decoder,
    stderr_dec: Base64Decoder,
    stdout_transport: Option<bool>,
    stderr_transport: Option<bool>,
    published_stdout: usize,
    published_stderr: usize,
}

impl LiveDecode {
    fn push_stdout(&mut self, bytes: &[u8]) -> Result<Vec<u8>, E2BError> {
        let delta = push_live_channel(
            bytes,
            &mut self.stdout_raw,
            &mut self.stdout_decoded,
            &mut self.stdout_dec,
            &mut self.stdout_transport,
        )?;
        self.published_stdout = self.stdout_decoded.len();
        Ok(delta)
    }

    fn push_stderr(&mut self, bytes: &[u8]) -> Result<Vec<u8>, E2BError> {
        let delta = push_live_channel(
            bytes,
            &mut self.stderr_raw,
            &mut self.stderr_decoded,
            &mut self.stderr_dec,
            &mut self.stderr_transport,
        )?;
        self.published_stderr = self.stderr_decoded.len();
        Ok(delta)
    }

    fn finish(
        mut self,
        pid: Option<i64>,
        exit_code: Option<i32>,
    ) -> Result<BackgroundOutput, E2BError> {
        let stdout = finish_live_channel(
            &self.stdout_raw,
            &mut self.stdout_decoded,
            &mut self.stdout_dec,
            self.stdout_transport,
            exit_code,
        )?;
        let stderr = finish_live_channel(
            &self.stderr_raw,
            &mut self.stderr_decoded,
            &mut self.stderr_dec,
            self.stderr_transport,
            exit_code,
        )?;
        Ok(BackgroundOutput {
            pid,
            stdout,
            stderr,
            exit_code,
        })
    }
}

fn push_live_channel(
    bytes: &[u8],
    raw: &mut Vec<u8>,
    decoded: &mut Vec<u8>,
    decoder: &mut Base64Decoder,
    transport: &mut Option<bool>,
) -> Result<Vec<u8>, E2BError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    raw.extend_from_slice(bytes);
    if transport.is_none() {
        *transport = Some(looks_like_transport(raw));
    }
    if *transport == Some(false) {
        decoded.extend_from_slice(bytes);
        return Ok(bytes.to_vec());
    }
    let text = String::from_utf8_lossy(bytes);
    match decoder.push(&text) {
        Ok(delta) => {
            decoded.extend_from_slice(&delta);
            Ok(delta)
        }
        Err(_) if transport.is_none() || *transport == Some(false) => {
            *transport = Some(false);
            decoded.clear();
            decoded.extend_from_slice(raw);
            Ok(decoded.clone())
        }
        Err(error) => Err(error),
    }
}

fn finish_live_channel(
    raw: &[u8],
    decoded: &mut Vec<u8>,
    decoder: &mut Base64Decoder,
    transport: Option<bool>,
    exit_code: Option<i32>,
) -> Result<Vec<u8>, E2BError> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if transport == Some(false) || !looks_like_transport(raw) {
        return Ok(raw.to_vec());
    }
    let text = String::from_utf8_lossy(raw);
    let require_complete = exit_code == Some(0) || text.contains(OUTPUT_COMPLETE_FRAME);
    decoder.finish(require_complete)?;
    Ok(decoded.clone())
}

fn looks_like_transport(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    if text.contains(OUTPUT_COMPLETE_FRAME) {
        return true;
    }
    let complete = if let Some(end) = text.rfind('\n') {
        &text[..=end]
    } else {
        return true;
    };
    complete.lines().all(|line| {
        line.is_empty()
            || line.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
            })
    })
}

fn decode_background(mut output: BackgroundOutput) -> Result<BackgroundOutput, E2BError> {
    output.stdout = decode_transport(&output.stdout, output.exit_code)?;
    output.stderr = decode_transport(&output.stderr, output.exit_code)?;
    Ok(output)
}

fn decode_transport(bytes: &[u8], exit_code: Option<i32>) -> Result<Vec<u8>, E2BError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(bytes);
    if !text.contains(OUTPUT_COMPLETE_FRAME)
        && !text.lines().all(|line| {
            line.is_empty()
                || line.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
                })
        })
    {
        return Ok(bytes.to_vec());
    }
    let mut decoder = Base64Decoder::default();
    let decoded = decoder.push(&text)?;
    let require_complete = exit_code == Some(0) || text.contains(OUTPUT_COMPLETE_FRAME);
    decoder.finish(require_complete)?;
    Ok(decoded)
}

async fn control_ok(
    runtime: &Runtime,
    info: &SandboxInfo,
    command: &str,
    extra_envs: &[(String, String)],
) -> Result<envd::CommandResult, E2BError> {
    let result = envd::run_control(runtime, info, command, extra_envs).await?;
    if result.is_success() {
        return Ok(result);
    }
    let detail = if result.stderr.trim().is_empty() {
        result.stdout
    } else {
        result.stderr
    };
    Err(E2BError::Protocol(if detail.trim().is_empty() {
        format!("{command} failed")
    } else {
        detail
    }))
}

async fn signal_group(
    runtime: &Runtime,
    info: &SandboxInfo,
    pgid: i32,
    signal: &str,
) -> Result<(), E2BError> {
    let _ = envd::run_control(runtime, info, &format!("kill -{signal} -- -{pgid}"), &[]).await;
    Ok(())
}

async fn wait_group_exit(
    runtime: &Runtime,
    info: &SandboxInfo,
    pgid: i32,
    grace_ms: u64,
    poll_ms: u64,
) -> Result<bool, E2BError> {
    let deadline = std::time::Instant::now() + Duration::from_millis(grace_ms);
    loop {
        if !group_alive(runtime, info, pgid).await? {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(poll_ms)).await;
    }
}

async fn group_alive(runtime: &Runtime, info: &SandboxInfo, pgid: i32) -> Result<bool, E2BError> {
    match envd::run_control(
        runtime,
        info,
        &format!(
            "set -o pipefail; ps -eo pgid=,stat= | awk '$1 == {pgid} && $2 !~ /^[ZXx]/ {{ live=1 }} END {{ if (live) print \"live\" }}'"
        ),
        &[],
    )
    .await
    {
        Ok(result) => Ok(result.stdout.trim() == "live"),
        Err(E2BError::NotFound(_)) | Err(E2BError::Disposed) => Ok(false),
        Err(error) => Err(error),
    }
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{nanos:x}")
}

/// Re-export connect helpers used by PTY and runtime setup.
pub use crate::e2b::envd::parse_connect_json_messages;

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
}
