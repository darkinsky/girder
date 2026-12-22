//! Released TypeScript backend from `@deepseek-ai/dsh-code-runtime-worker-thread`.
//!
//! Each run spawns Node, which strips types and starts a `worker_threads` Worker with an empty
//! environment and `resourceLimits.maxOldGenerationSizeMb`. The worker script is
//! [`WORKER_HOST`], embedded and written to a temp file. Program failures — including a type-strip
//! syntax error, which never counts as a substrate death — are fields on [`CodeRunResult`].
//! `run` rejects only for contract misuse (disposed runtime, invalid binding, config, or a missing
//! Node binary).
//!
//! Busy time is the worker's `performance.eventLoopUtilization().active`, sampled every
//! [`ELU_POLL_INTERVAL_MS`]. Wall time is a separate ceiling. Logs are admitted as they arrive so
//! a timeout, abort, or dispose still reports what the program already printed.

#![allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the host loop keeps each upstream frame field in scope instead of hiding the protocol in a context object"
)]

use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant as TokioInstant, sleep_until};

use crate::code_runtime::json::{self, json_string_bytes_up_to, json_value_bytes_up_to};
use crate::code_runtime::{
    AbortSignal, CodeBindingFunction, CodeBindingNamespace, CodeJsonValue, CodeRunFailure,
    CodeRunFailureKind, CodeRunRequest, CodeRunResult, CodeRuntime, CodeRuntimeError, DoneError,
    DoneErrorKind, decode_worker_json, encode_worker_json, function_names, lookup_function,
    validate_bindings,
};

const WORKER_HOST: &str = include_str!("worker_host.cjs");

/// Host sample period for `eventLoopUtilization`. Not configuration: it only bounds how late a
/// compute-budget expiry is noticed.
pub const ELU_POLL_INTERVAL_MS: u64 = 25;

/// Node's maximum `setTimeout` delay. A larger `maxWallMs` would clamp to 1ms.
pub const MAX_TIMER_DELAY_MS: f64 = 2_147_483_647.0;

/// Smallest cap that can represent `[]` plus an empty JSON failure message.
pub const MIN_OUTPUT_BYTES: i64 = 4;

const RUNTIME_PREFIX: &str = "dsh-code-runtime-worker-thread";

/// Validated execution caps. Defaults match the upstream schema: 60s busy, 10min wall, 64MiB
/// output, 512MiB old-generation heap.
#[derive(Clone, Copy, Debug)]
pub struct WorkerThreadConfig {
    pub compute_ms: f64,
    pub max_wall_ms: f64,
    pub max_output_bytes: f64,
    pub max_old_generation_size_mb: f64,
}

impl Default for WorkerThreadConfig {
    fn default() -> Self {
        Self {
            compute_ms: 60_000.0,
            max_wall_ms: 600_000.0,
            max_output_bytes: 67_108_864.0,
            max_old_generation_size_mb: 512.0,
        }
    }
}

impl WorkerThreadConfig {
    fn validate(&self) -> Result<ValidatedConfig, CodeRuntimeError> {
        for (name, value) in [
            ("computeMs", self.compute_ms),
            ("maxWallMs", self.max_wall_ms),
            ("maxOutputBytes", self.max_output_bytes),
            ("maxOldGenerationSizeMb", self.max_old_generation_size_mb),
        ] {
            if !(value.is_finite() && value > 0.0) {
                return Err(config_error(&format!(
                    "config.{name} must be a positive number, got {}",
                    json::js_number_to_string(value)
                )));
            }
        }
        if !json::is_safe_integer(self.max_output_bytes)
            || self.max_output_bytes < f64::from(u32::try_from(MIN_OUTPUT_BYTES).unwrap_or(4))
        {
            return Err(config_error(&format!(
                "config.maxOutputBytes must be a safe integer of at least {MIN_OUTPUT_BYTES}, got {}",
                json::js_number_to_string(self.max_output_bytes)
            )));
        }
        if self.max_wall_ms > MAX_TIMER_DELAY_MS {
            return Err(config_error(&format!(
                "config.maxWallMs must be at most {MAX_TIMER_DELAY_MS} (Node clamps a longer setTimeout delay to 1ms), got {}",
                json::js_number_to_string(self.max_wall_ms)
            )));
        }
        Ok(ValidatedConfig {
            compute_ms: self.compute_ms,
            max_wall_ms: self.max_wall_ms,
            wall_sleep_ms: trunc_millis(self.max_wall_ms),
            max_output_bytes: safe_integer_i64(self.max_output_bytes),
            max_old_generation_size_mb: self.max_old_generation_size_mb,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct ValidatedConfig {
    compute_ms: f64,
    max_wall_ms: f64,
    wall_sleep_ms: u64,
    max_output_bytes: i64,
    max_old_generation_size_mb: f64,
}

fn config_error(message: &str) -> CodeRuntimeError {
    CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {message}"))
}

fn i64_as_f64(value: i64) -> f64 {
    match u32::try_from(value) {
        Ok(value) => f64::from(value),
        Err(_) => {
            #[allow(
                clippy::cast_precision_loss,
                reason = "ledger widths are safe integers, which f64 stores exactly"
            )]
            {
                value as f64
            }
        }
    }
}

fn safe_integer_i64(value: f64) -> i64 {
    #[allow(
        clippy::cast_possible_truncation,
        reason = "caller proved a safe integer, and every safe integer fits in i64"
    )]
    {
        value as i64
    }
}

fn trunc_millis(value: f64) -> u64 {
    let truncated = value.trunc();
    if truncated <= 0.0 {
        return 0;
    }
    // `maxWallMs` is rejected above `MAX_TIMER_DELAY_MS`, which fits in u32.
    u64::from(u32::try_from(safe_integer_i64(truncated.min(MAX_TIMER_DELAY_MS))).unwrap_or(0))
}

#[derive(Debug)]
struct Gate {
    disposed: bool,
    inflight: usize,
}

#[derive(Debug)]
struct Shared {
    config: ValidatedConfig,
    gate: Mutex<Gate>,
    idle: Notify,
    stop: tokio_util::sync::CancellationToken,
}

/// `ctx.codeRuntime` for the released worker-thread backend.
#[derive(Clone, Debug)]
pub struct WorkerThreadCodeRuntime {
    inner: Arc<Shared>,
}

impl WorkerThreadCodeRuntime {
    pub fn new(config: WorkerThreadConfig) -> Result<Self, CodeRuntimeError> {
        Ok(Self {
            inner: Arc::new(Shared {
                config: config.validate()?,
                gate: Mutex::new(Gate {
                    disposed: false,
                    inflight: 0,
                }),
                idle: Notify::new(),
                stop: tokio_util::sync::CancellationToken::new(),
            }),
        })
    }

    pub fn with_defaults() -> Self {
        Self::new(WorkerThreadConfig::default())
            .unwrap_or_else(|_| unreachable!("the default worker-thread config passes validation"))
    }

    pub fn language(&self) -> &'static str {
        "typescript"
    }

    pub fn isolation(&self) -> &'static str {
        "worker-thread"
    }

    pub async fn run(&self, request: CodeRunRequest) -> Result<CodeRunResult, CodeRuntimeError> {
        self.run_inner(request).await
    }

    async fn run_inner(&self, request: CodeRunRequest) -> Result<CodeRunResult, CodeRuntimeError> {
        let _guard = self.enter()?;
        validate_bindings(&request.bindings)?;
        if let Some(signal) = &request.signal {
            if signal.is_aborted() {
                return Ok(self.failure_before_worker(CodeRunFailure {
                    kind: CodeRunFailureKind::Abort,
                    message: signal.reason(),
                }));
            }
        }
        if self.inner.stop.is_cancelled() {
            return Ok(self.failure_before_worker(CodeRunFailure {
                kind: CodeRunFailureKind::Abort,
                message: "runtime disposed".to_owned(),
            }));
        }
        self.execute(request).await
    }

    /// Mark the runtime unusable, fail in-flight runs as `abort`, and wait until each Node
    /// process has been reaped.
    pub async fn dispose(&self) {
        {
            let mut gate = lock_gate(&self.inner.gate);
            gate.disposed = true;
        }
        self.inner.stop.cancel();
        self.wait_idle().await;
    }

    fn enter(&self) -> Result<InflightGuard<'_>, CodeRuntimeError> {
        let mut gate = lock_gate(&self.inner.gate);
        if gate.disposed {
            return Err(CodeRuntimeError::new(format!(
                "{RUNTIME_PREFIX}: run() after disposal"
            )));
        }
        gate.inflight += 1;
        Ok(InflightGuard {
            gate: &self.inner.gate,
            idle: &self.inner.idle,
        })
    }

    async fn wait_idle(&self) {
        loop {
            let notified = self.inner.idle.notified();
            if lock_gate(&self.inner.gate).inflight == 0 {
                return;
            }
            notified.await;
        }
    }

    fn failure_before_worker(&self, error: CodeRunFailure) -> CodeRunResult {
        OutputLedger::new(self.inner.config.max_output_bytes).failure(Vec::new(), error)
    }

    async fn execute(&self, request: CodeRunRequest) -> Result<CodeRunResult, CodeRuntimeError> {
        if crate::e2b::host::e2b_active() {
            return self.execute_remote(request).await;
        }
        let script = worker_script_path()?;
        let mut command = Command::new("node");
        command
            .arg(&script)
            .env("NODE_NO_WARNINGS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            let detail = if error.kind() == std::io::ErrorKind::NotFound {
                "node is not installed, so there is no worker-thread runtime".to_owned()
            } else {
                error.to_string()
            };
            CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {detail}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: node has no stdin")))?;
        let stdout = child.stdout.take().ok_or_else(|| {
            CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: node has no stdout"))
        })?;
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(drain_stderr(stderr));
        }
        let mut pipes = WorkerPipes::Local {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
        };
        if let Err(error) = pipes.write_boot(&request, &self.inner.config).await {
            pipes.shutdown().await;
            return Err(error);
        }
        drive_worker(self, &request, pipes).await
    }

    async fn execute_remote(
        &self,
        request: CodeRunRequest,
    ) -> Result<CodeRunResult, CodeRuntimeError> {
        let Some(world) = crate::e2b::host::current_world().await else {
            return Err(CodeRuntimeError::new(format!(
                "{RUNTIME_PREFIX}: E2B filesystem is unavailable"
            )));
        };
        let script = format!(
            "{}/code-runtime-worker.cjs",
            world.mount.runtime.runtime_root()
        );
        world
            .mount
            .fs
            .write_text(&script, WORKER_HOST)
            .await
            .map_err(|error| {
                CodeRuntimeError::new(format!(
                    "{RUNTIME_PREFIX}: cannot place the worker in the sandbox: {error}"
                ))
            })?;
        let node = world
            .mount
            .subprocess
            .resolve_executable("node", None)
            .await
            .map_err(|error| {
                CodeRuntimeError::new(format!(
                    "{RUNTIME_PREFIX}: sandbox cannot run node: {error}"
                ))
            })?;
        let remote = crate::e2b::lsp_stdio::E2bStdio::spawn(
            Arc::clone(&world.mount.runtime),
            &[node, script],
            world.mount.runtime.cwd(),
        )
        .await
        .map_err(|error| {
            CodeRuntimeError::new(format!(
                "{RUNTIME_PREFIX}: sandbox worker failed to start: {error}"
            ))
        })?;
        let mut pipes = WorkerPipes::Remote {
            io: Arc::new(remote),
            pending: Vec::new(),
        };
        if let Err(error) = pipes.write_boot(&request, &self.inner.config).await {
            pipes.shutdown().await;
            return Err(error);
        }
        drive_worker(self, &request, pipes).await
    }
}

impl CodeRuntime for WorkerThreadCodeRuntime {
    fn language(&self) -> &'static str {
        "typescript"
    }

    fn isolation(&self) -> &'static str {
        "worker-thread"
    }

    fn run(
        &self,
        request: CodeRunRequest,
    ) -> impl std::future::Future<Output = Result<CodeRunResult, CodeRuntimeError>> + Send {
        self.run_inner(request)
    }
}

struct InflightGuard<'a> {
    gate: &'a Mutex<Gate>,
    idle: &'a Notify,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        let mut gate = lock_gate(self.gate);
        gate.inflight = gate.inflight.saturating_sub(1);
        drop(gate);
        self.idle.notify_waiters();
    }
}

fn lock_gate(gate: &Mutex<Gate>) -> std::sync::MutexGuard<'_, Gate> {
    gate.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn drain_stderr(mut stderr: tokio::process::ChildStderr) {
    let mut reader = BufReader::new(&mut stderr);
    let mut buf = [0_u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn worker_script_path() -> Result<PathBuf, CodeRuntimeError> {
    static CELL: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    CELL.get_or_init(|| {
        let path = std::env::temp_dir().join(format!(
            "girder-code-runtime-worker-{}.cjs",
            std::process::id()
        ));
        std::fs::write(&path, WORKER_HOST)
            .map(|()| path)
            .map_err(|error| error.to_string())
    })
    .clone()
    .map_err(CodeRuntimeError::new)
}

fn boot_line(program: &str, bindings: &[CodeBindingNamespace], config: &ValidatedConfig) -> String {
    let namespaces = CodeJsonValue::Array(
        bindings
            .iter()
            .map(|namespace| {
                let mut fields = vec![
                    (
                        "global".to_owned(),
                        CodeJsonValue::string(&namespace.global),
                    ),
                    (
                        "names".to_owned(),
                        CodeJsonValue::Array(
                            function_names(&namespace.functions)
                                .into_iter()
                                .map(CodeJsonValue::String)
                                .collect(),
                        ),
                    ),
                ];
                if let Some(error_class) = &namespace.error_class {
                    fields.push((
                        "errorClass".to_owned(),
                        CodeJsonValue::object(vec![
                            ("name", CodeJsonValue::string(&error_class.name)),
                            (
                                "memberNameProperty",
                                CodeJsonValue::string(&error_class.member_name_property),
                            ),
                        ]),
                    ));
                }
                CodeJsonValue::Object(fields)
            })
            .collect(),
    );
    json::stringify_json(&CodeJsonValue::object(vec![
        ("code", CodeJsonValue::string(program)),
        ("namespaces", namespaces),
        (
            "maxOutputBytes",
            CodeJsonValue::Number(i64_as_f64(config.max_output_bytes)),
        ),
        (
            "maxOldGenerationSizeMb",
            CodeJsonValue::Number(config.max_old_generation_size_mb),
        ),
    ]))
}

enum Stop {
    Result(CodeRunResult),
    Fail(CodeRuntimeError),
}

enum WorkerPipes {
    Local {
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    },
    Remote {
        io: Arc<crate::e2b::lsp_stdio::E2bStdio>,
        pending: Vec<u8>,
    },
}

impl WorkerPipes {
    async fn write_boot(
        &mut self,
        request: &CodeRunRequest,
        config: &ValidatedConfig,
    ) -> Result<(), CodeRuntimeError> {
        let boot = boot_line(&request.program, &request.bindings, config);
        self.write_line(&boot).await
    }

    async fn write_line(&mut self, line: &str) -> Result<(), CodeRuntimeError> {
        match self {
            Self::Local { stdin, .. } => {
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
                stdin
                    .write_all(b"\n")
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
                stdin
                    .flush()
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
            }
            Self::Remote { io, .. } => {
                io.write_all(line.as_bytes())
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
                io.write_all(b"\n")
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
            }
        }
        Ok(())
    }

    async fn next_line(&mut self) -> Result<Option<String>, CodeRuntimeError> {
        match self {
            Self::Local { stdout, .. } => stdout
                .next_line()
                .await
                .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}"))),
            Self::Remote { io, pending } => loop {
                if let Some(index) = pending.iter().position(|byte| *byte == b'\n') {
                    let mut line = pending.drain(..=index).collect::<Vec<_>>();
                    if line.last() == Some(&b'\n') {
                        line.pop();
                    }
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
                }
                let mut buf = [0_u8; 4096];
                let read = io
                    .read(&mut buf)
                    .await
                    .map_err(|error| CodeRuntimeError::new(format!("{RUNTIME_PREFIX}: {error}")))?;
                if read == 0 {
                    if pending.is_empty() {
                        return Ok(None);
                    }
                    let rest = std::mem::take(pending);
                    return Ok(Some(String::from_utf8_lossy(&rest).into_owned()));
                }
                pending.extend_from_slice(&buf[..read]);
            },
        }
    }

    async fn shutdown(self) {
        match self {
            Self::Local {
                mut child, stdin, ..
            } => {
                drop(stdin);
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            Self::Remote { io, .. } => {
                io.terminate().await;
            }
        }
    }
}

async fn drive_worker(
    runtime: &WorkerThreadCodeRuntime,
    request: &CodeRunRequest,
    mut pipes: WorkerPipes,
) -> Result<CodeRunResult, CodeRuntimeError> {
    let config = runtime.inner.config;
    let mut ledger = OutputLedger::new(config.max_output_bytes);
    let mut logs = Vec::new();
    let mut stray = Vec::new();
    let mut answered = HashSet::new();
    let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<String>();
    let settled = Arc::new(AtomicBool::new(false));
    let mut deadline: Option<TokioInstant> = None;
    let mut started = false;
    let dispose = runtime.inner.stop.clone();
    let user_signal = request.signal.clone();
    let user_token = user_signal.as_ref().map(|signal| signal.token().clone());

    let stop = loop {
        let wall_deadline = deadline;
        let wall = async move {
            match wall_deadline {
                Some(instant) => sleep_until(instant).await,
                None => std::future::pending().await,
            }
        };
        let user_abort = async {
            match &user_token {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = dispose.cancelled() => {
                break Stop::Result(ledger.failure(combined(&logs, &stray), CodeRunFailure {
                    kind: CodeRunFailureKind::Abort,
                    message: "runtime disposed".to_owned(),
                }));
            }
            () = user_abort => {
                break Stop::Result(ledger.failure(combined(&logs, &stray), CodeRunFailure {
                    kind: CodeRunFailureKind::Abort,
                    message: user_signal.as_ref().map(AbortSignal::reason).unwrap_or_default(),
                }));
            }
            () = wall => {
                break Stop::Result(ledger.failure(combined(&logs, &stray), CodeRunFailure {
                    kind: CodeRunFailureKind::Timeout,
                    message: format!(
                        "wall-clock ceiling reached ({}ms)",
                        json::js_number_to_string(config.max_wall_ms)
                    ),
                }));
            }
            reply = reply_rx.recv() => {
                if let Some(line) = reply {
                    if !settled.load(Ordering::Relaxed) {
                        let _ = pipes.write_line(&line).await;
                    }
                }
            }
            line = pipes.next_line() => {
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => {
                        break if started {
                            Stop::Result(ledger.failure(combined(&logs, &stray), CodeRunFailure {
                                kind: CodeRunFailureKind::WorkerExit,
                                message: "worker exited with code null before completing".to_owned(),
                            }))
                        } else {
                            Stop::Fail(CodeRuntimeError::new(format!(
                                "{RUNTIME_PREFIX}: node exited before the worker started"
                            )))
                        };
                    }
                    Err(error) => {
                        break Stop::Fail(error);
                    }
                };
                if line.is_empty() {
                    continue;
                }
                let Ok(value) = json::parse_code_json(&line) else {
                    continue;
                };
                match on_host_line(
                    &value,
                    &config,
                    &mut ledger,
                    &mut logs,
                    &mut stray,
                    &mut answered,
                    &reply_tx,
                    &settled,
                    &request.bindings,
                    &mut started,
                    &mut deadline,
                ) {
                    HostAction::Continue => {}
                    HostAction::Finish(result) => break Stop::Result(result),
                    HostAction::Fail(error) => break Stop::Fail(error),
                }
            }
        }
    };
    settled.store(true, Ordering::Relaxed);
    pipes.shutdown().await;
    match stop {
        Stop::Result(result) => Ok(result),
        Stop::Fail(error) => Err(error),
    }
}

enum HostAction {
    Continue,
    Finish(CodeRunResult),
    Fail(CodeRuntimeError),
}

fn on_host_line(
    value: &CodeJsonValue,
    config: &ValidatedConfig,
    ledger: &mut OutputLedger,
    logs: &mut Vec<String>,
    stray: &mut Vec<String>,
    answered: &mut HashSet<u64>,
    reply_tx: &mpsc::UnboundedSender<String>,
    settled: &Arc<AtomicBool>,
    bindings: &[CodeBindingNamespace],
    started: &mut bool,
    deadline: &mut Option<TokioInstant>,
) -> HostAction {
    let Some(kind) = value.get("type").and_then(CodeJsonValue::as_str) else {
        return HostAction::Continue;
    };
    match kind {
        "strip-error" => {
            let message = value
                .get("message")
                .and_then(CodeJsonValue::as_str)
                .unwrap_or("type strip failed")
                .to_owned();
            HostAction::Finish(ledger.failure(
                Vec::new(),
                CodeRunFailure {
                    kind: CodeRunFailureKind::Exception,
                    message,
                },
            ))
        }
        "spawn-error" => {
            let message = value
                .get("message")
                .and_then(CodeJsonValue::as_str)
                .unwrap_or("worker failed to start")
                .to_owned();
            HostAction::Fail(CodeRuntimeError::new(format!(
                "{RUNTIME_PREFIX}: {message}"
            )))
        }
        "started" => {
            *started = true;
            arm_wall(deadline, config.wall_sleep_ms);
            HostAction::Continue
        }
        "elu" => {
            *started = true;
            arm_wall(deadline, config.wall_sleep_ms);
            let active = value
                .get("active")
                .and_then(CodeJsonValue::as_f64)
                .unwrap_or(0.0);
            if active > config.compute_ms {
                HostAction::Finish(ledger.failure(
                    combined(logs, stray),
                    CodeRunFailure {
                        kind: CodeRunFailureKind::Timeout,
                        message: format!(
                            "compute budget exhausted ({}ms busy)",
                            json::js_number_to_string(config.compute_ms)
                        ),
                    },
                ))
            } else {
                HostAction::Continue
            }
        }
        "stray" => {
            *started = true;
            arm_wall(deadline, config.wall_sleep_ms);
            let text = value
                .get("text")
                .and_then(CodeJsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            admit_or_limit(ledger, logs, stray, text, false)
        }
        "port" => {
            *started = true;
            arm_wall(deadline, config.wall_sleep_ms);
            let Some(message) = value.get("message") else {
                return HostAction::Continue;
            };
            let Some(parsed) = parse_worker_message(message) else {
                return HostAction::Continue;
            };
            on_worker_message(
                parsed, ledger, logs, stray, answered, reply_tx, settled, bindings,
            )
        }
        "worker-error" => {
            *started = true;
            let message = value
                .get("message")
                .and_then(CodeJsonValue::as_str)
                .unwrap_or("unknown")
                .to_owned();
            HostAction::Finish(ledger.failure(
                combined(logs, stray),
                CodeRunFailure {
                    kind: CodeRunFailureKind::WorkerExit,
                    message: format!("worker error: {message}"),
                },
            ))
        }
        "exit" => {
            *started = true;
            let code = value.get("code").cloned().unwrap_or(CodeJsonValue::Null);
            HostAction::Finish(ledger.failure(
                combined(logs, stray),
                CodeRunFailure {
                    kind: CodeRunFailureKind::WorkerExit,
                    message: format!(
                        "worker exited with code {} before completing",
                        exit_code_text(&code)
                    ),
                },
            ))
        }
        _ => HostAction::Continue,
    }
}

fn arm_wall(deadline: &mut Option<TokioInstant>, wall_sleep_ms: u64) {
    if deadline.is_none() {
        *deadline = Some(TokioInstant::now() + Duration::from_millis(wall_sleep_ms));
    }
}

fn on_worker_message(
    message: WorkerToHost,
    ledger: &mut OutputLedger,
    logs: &mut Vec<String>,
    stray: &mut Vec<String>,
    answered: &mut HashSet<u64>,
    reply_tx: &mpsc::UnboundedSender<String>,
    settled: &Arc<AtomicBool>,
    bindings: &[CodeBindingNamespace],
) -> HostAction {
    match message {
        WorkerToHost::Log { text } => admit_or_limit(ledger, logs, stray, text, true),
        WorkerToHost::OutputLimit => HostAction::Finish(ledger.limit(&combined(logs, stray))),
        WorkerToHost::Call {
            id,
            global,
            name,
            args,
        } => {
            dispatch_call(
                id, &global, &name, args, bindings, answered, reply_tx, settled,
            );
            HostAction::Continue
        }
        WorkerToHost::Done { value, error } => {
            let logs = combined(logs, stray);
            if let Some(error) = error {
                return HostAction::Finish(ledger.failure(
                    logs,
                    CodeRunFailure {
                        kind: match error.kind {
                            DoneErrorKind::Exception => CodeRunFailureKind::Exception,
                            DoneErrorKind::InvalidOutput => CodeRunFailureKind::InvalidOutput,
                            DoneErrorKind::OutputLimit => CodeRunFailureKind::OutputLimit,
                        },
                        message: error.message,
                    },
                ));
            }
            let Some(value) = value else {
                return HostAction::Finish(ledger.success(logs, None));
            };
            match decode_worker_json(&value) {
                Some(value) => HostAction::Finish(ledger.success(logs, Some(value))),
                None => HostAction::Finish(ledger.failure(
                    logs,
                    CodeRunFailure {
                        kind: CodeRunFailureKind::InvalidOutput,
                        message: "program completion must be lossless JSON".to_owned(),
                    },
                )),
            }
        }
    }
}

fn admit_or_limit(
    ledger: &mut OutputLedger,
    logs: &mut Vec<String>,
    stray: &mut Vec<String>,
    text: String,
    port_log: bool,
) -> HostAction {
    let sink = if port_log { &mut *logs } else { &mut *stray };
    if ledger.admit(&text, sink) {
        HostAction::Continue
    } else {
        let mut all = combined(logs, stray);
        all.push(text);
        HostAction::Finish(ledger.limit(&all))
    }
}

fn dispatch_call(
    id: f64,
    global: &str,
    name: &str,
    args: Option<CodeJsonValue>,
    bindings: &[CodeBindingNamespace],
    answered: &mut HashSet<u64>,
    reply_tx: &mpsc::UnboundedSender<String>,
    settled: &Arc<AtomicBool>,
) {
    if settled.load(Ordering::Relaxed) || !answered.insert(id_key(id)) {
        return;
    }
    let function = bindings
        .iter()
        .find(|namespace| namespace.global == global)
        .and_then(|namespace| lookup_function(&namespace.functions, name))
        .cloned();
    let reply_tx = reply_tx.clone();
    let settled = Arc::clone(settled);
    let global = global.to_owned();
    let name = name.to_owned();
    tokio::spawn(async move {
        if settled.load(Ordering::Relaxed) {
            return;
        }
        let line = match function {
            None => reply_err(
                id,
                &format!(
                    "unknown binding {}",
                    json::json_string_literal(&format!("{global}.{name}"))
                ),
            ),
            Some(function) => answer_call(id, args, function).await,
        };
        if !settled.load(Ordering::Relaxed) {
            let _ = reply_tx.send(line);
        }
    });
}

async fn answer_call(
    id: f64,
    args: Option<CodeJsonValue>,
    function: Arc<dyn CodeBindingFunction>,
) -> String {
    let Some(args) = args.as_ref().and_then(decode_worker_json) else {
        return reply_err(id, "binding arguments must be lossless JSON");
    };
    match function.call(args).await {
        Ok(value) => {
            if let Some(value) = json::snapshot_code_json(&value) {
                reply_ok(id, &encode_worker_json(&value))
            } else {
                reply_err(id, "binding resolution must be lossless JSON")
            }
        }
        Err(message) => reply_err(id, &message),
    }
}

fn reply_ok(id: f64, wire: &CodeJsonValue) -> String {
    format!(
        "{{\"type\":\"reply\",\"id\":{},\"ok\":true,\"value\":{}}}",
        json::js_number_to_string(id),
        json::stringify_json(wire)
    )
}

fn reply_err(id: f64, message: &str) -> String {
    format!(
        "{{\"type\":\"reply\",\"id\":{},\"ok\":false,\"message\":{}}}",
        json::js_number_to_string(id),
        json::json_string_literal(message)
    )
}

fn combined(logs: &[String], stray: &[String]) -> Vec<String> {
    let mut out = logs.to_vec();
    out.extend(stray.iter().cloned());
    out
}

fn id_key(id: f64) -> u64 {
    if id.is_nan() {
        f64::NAN.to_bits()
    } else if id.to_bits() == 0 || json::is_neg_zero(id) {
        0
    } else {
        id.to_bits()
    }
}

fn exit_code_text(code: &CodeJsonValue) -> String {
    match code {
        CodeJsonValue::Null => "null".to_owned(),
        CodeJsonValue::Number(number) => json::js_number_to_string(*number),
        CodeJsonValue::String(text) => text.clone(),
        CodeJsonValue::Bool(flag) => flag.to_string(),
        other => json::stringify_json(other),
    }
}

/// Rebuilt worker → host message. Junk is `None`. A `done` frame with `error` drops `value`,
/// matching `parseWorkerMessage`.
#[derive(Clone, Debug, PartialEq)]
pub enum WorkerToHost {
    Call {
        id: f64,
        global: String,
        name: String,
        args: Option<CodeJsonValue>,
    },
    Log {
        text: String,
    },
    OutputLimit,
    Done {
        value: Option<CodeJsonValue>,
        error: Option<DoneError>,
    },
}

pub fn parse_worker_message(raw: &CodeJsonValue) -> Option<WorkerToHost> {
    let entries = raw.as_object()?;
    let type_name = object_str(entries, "type")?;
    match type_name {
        "call" => {
            let id = object_number(entries, "id")?;
            let global = object_str(entries, "global")?.to_owned();
            let name = object_str(entries, "name")?.to_owned();
            let args = raw.get("args").cloned();
            Some(WorkerToHost::Call {
                id,
                global,
                name,
                args,
            })
        }
        "log" => {
            let text = object_str(entries, "text")?.to_owned();
            Some(WorkerToHost::Log { text })
        }
        "output-limit" => Some(WorkerToHost::OutputLimit),
        "done" => {
            if raw.get("error").is_none() {
                return Some(WorkerToHost::Done {
                    value: raw.get("value").cloned(),
                    error: None,
                });
            }
            let error = raw.get("error")?;
            let fields = error.as_object()?;
            let message = object_str(fields, "message")?.to_owned();
            let kind = match object_str(fields, "kind")? {
                "exception" => DoneErrorKind::Exception,
                "invalid-output" => DoneErrorKind::InvalidOutput,
                "output-limit" => DoneErrorKind::OutputLimit,
                _ => return None,
            };
            Some(WorkerToHost::Done {
                value: None,
                error: Some(DoneError { kind, message }),
            })
        }
        _ => None,
    }
}

fn object_str<'a>(entries: &'a [(String, CodeJsonValue)], key: &str) -> Option<&'a str> {
    entries.iter().find(|(name, _)| name == key)?.1.as_str()
}

fn object_number(entries: &[(String, CodeJsonValue)], key: &str) -> Option<f64> {
    entries.iter().find(|(name, _)| name == key)?.1.as_f64()
}

struct OutputLedger {
    max_bytes: i64,
    bytes: i64,
    entries: usize,
}

impl OutputLedger {
    fn new(max_bytes: i64) -> Self {
        Self {
            max_bytes,
            bytes: 2,
            entries: 0,
        }
    }

    fn admit(&mut self, text: &str, sink: &mut Vec<String>) -> bool {
        let separator = i64::from(self.entries > 0);
        let room = self.max_bytes - self.bytes - separator;
        let Some(string_bytes) = json_string_bytes_up_to(text, room) else {
            return false;
        };
        self.bytes += i64::try_from(string_bytes).unwrap_or(i64::MAX) + separator;
        self.entries += 1;
        sink.push(text.to_owned());
        true
    }

    fn success(&self, logs: Vec<String>, value: Option<CodeJsonValue>) -> CodeRunResult {
        if let Some(value) = &value {
            if json_value_bytes_up_to(value, self.max_bytes - self.bytes).is_none() {
                return self.limit(&logs);
            }
        }
        CodeRunResult {
            value,
            logs,
            error: None,
        }
    }

    fn failure(&self, logs: Vec<String>, error: CodeRunFailure) -> CodeRunResult {
        if json_string_bytes_up_to(&error.message, self.max_bytes - self.bytes).is_none() {
            return self.limit(&logs);
        }
        CodeRunResult {
            value: None,
            logs,
            error: Some(error),
        }
    }

    fn limit(&self, logs: &[String]) -> CodeRunResult {
        let full_message = format!("outer output exceeded {} bytes", self.max_bytes);
        let message_bytes = i64::try_from(full_message.len() + 2).unwrap_or(i64::MAX);
        let mut retained = Vec::new();
        let mut retained_bytes = 2_i64;
        let log_budget = self.max_bytes - message_bytes;
        for text in logs {
            let separator = i64::from(!retained.is_empty());
            let available = log_budget - retained_bytes - separator;
            if let Some(string_bytes) = json_string_bytes_up_to(text, available) {
                retained.push(text.clone());
                retained_bytes += i64::try_from(string_bytes).unwrap_or(i64::MAX) + separator;
                continue;
            }
            let prefix = json::truncate_json_string_bytes(text, available);
            if !prefix.is_empty() {
                if let Some(prefix_bytes) = json_string_bytes_up_to(&prefix, available) {
                    retained.push(prefix);
                    retained_bytes += i64::try_from(prefix_bytes).unwrap_or(i64::MAX) + separator;
                }
            }
            break;
        }
        let message =
            json::truncate_json_string_bytes(&full_message, self.max_bytes - retained_bytes);
        CodeRunResult {
            value: None,
            logs: retained,
            error: Some(CodeRunFailure {
                kind: CodeRunFailureKind::OutputLimit,
                message,
            }),
        }
    }
}
