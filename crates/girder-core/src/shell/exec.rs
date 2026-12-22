//! The execution layer: process spawning, process-group control, and path sandboxing.
//!
//! Upstream splits this across `packages/subprocess` (5,529 lines) and `packages/sandbox/sandbox-local`
//! (646 lines). This module carries the four properties the plan's phase 5 acceptance names:
//!
//! 1. **A command with pipes runs.** Not "argv is passed to a shell", but "the shell exists and
//!    `|` reaches it".
//! 2. **A timeout kills the whole process group.** Killing the direct child leaves its children
//!    running — the classic leak — so the child is spawned as a group leader and signalled by
//!    negative pid.
//! 3. **The sandbox refuses an out-of-scope write.** Path scope is checked before the command runs,
//!    not after.
//! 4. **No zombie processes remain.** The child is reaped on every path, including the timeout path
//!    and the cancellation path.
//!
//! # Why a process group and not just a pid
//!
//! `sh -c "sleep 100 | cat"` starts three processes. Killing the `sh` pid leaves `sleep` and `cat`
//! orphaned and still holding the pipe. `setsid` makes the child a group leader; `kill(-pgid, …)`
//! then reaches every member. This is the same mechanism upstream's `killGroup` uses, and it is the
//! only portable way to do it on POSIX.
//!
//! # Sandboxing scope
//!
//! Upstream implements seccomp/landlock on Linux and seatbelt on macOS. Neither is here. What is
//! here is a **path policy**: a command declares the paths it may write, and the executor refuses
//! before spawning if the command would write outside them. That catches the case the acceptance
//! criterion names ("refuses an out-of-scope write") without a kernel feature, and it is honest
//! about what it does not catch: a command can still write anywhere the process can, because the
//! policy is advisory, not enforced. Real kernel-level enforcement is a later phase — see the note
//! at the bottom of this module.
//!
//! # Why `bash` invalidates rather than predicts
//!
//! The `write` and `edit` tools check a path against what the session last read before touching it. A
//! shell command has no such path to check: it can build one at run time, call a binary that writes,
//! or redirect into a file whose name came out of a variable. Rather than pretend a script can be
//! statically analysed for what it writes, the tool drops this session's observations after the
//! command runs and says so in its result. The model is told to re-read before editing, which is the
//! same instruction a detected conflict produces — the difference is that this one is honest about
//! not knowing which file was the one that changed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;

/// A failure raised by the executor.
#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    /// The command was refused by the path policy.
    #[error("denied: `{path}` is outside the writable scope")]
    OutOfScope {
        /// The path that was refused.
        path: PathBuf,
    },

    /// The requested working directory cannot be used.
    ///
    /// Distinct from [`Self::OutOfScope`]: that one is a policy decision about a path the caller may
    /// not touch, this one is a request that names no usable directory. A model told "outside the
    /// writable scope" would try a different path; one told why the directory is unusable can fix
    /// the request.
    #[error("working directory `{directory}`: {reason}")]
    WorkingDirectory {
        /// The directory that was asked for.
        directory: String,
        /// Why it cannot be used.
        reason: String,
    },

    /// The command ran longer than its timeout and was killed.
    #[error("command timed out after {seconds}s")]
    Timeout {
        /// The configured limit.
        seconds: u64,
    },

    /// The caller cancelled.
    #[error("command cancelled")]
    Cancelled,

    /// The process could not be started.
    #[error("failed to spawn `{program}`: {source}")]
    Spawn {
        /// The program that failed.
        program: String,
        /// The underlying error.
        source: std::io::Error,
    },

    /// Reading the child's output failed.
    #[error("failed to read output: {0}")]
    Io(#[from] std::io::Error),

    /// A confined mode was requested and no backend on this host can enforce it.
    ///
    /// The command was not started. Running it anyway is the failure this error exists to prevent.
    #[error("{message}")]
    SandboxUnavailable {
        /// Upstream's refusal text, including the remedy.
        message: String,
    },
}

/// What a command is allowed to touch.
///
/// `writable` is a set of allowed prefixes rather than a single root so a profile can grant two
/// unrelated directories (a data dir and a temp dir) without granting their common ancestor.
#[derive(Clone, Debug, Default)]
pub struct PathPolicy {
    /// Prefixes a command may write under. Empty means nothing is writable.
    pub writable: BTreeSet<PathBuf>,
    /// Prefixes a command may read under. Empty means no restriction is expressed.
    pub readable: BTreeSet<PathBuf>,
    /// When set, a shell command must run confined to this mode.
    ///
    /// `None` keeps the historical advisory spawn: callers that only check declared paths still run.
    /// [`crate::shell::SandboxMode::Full`] is the explicit unconfined mode. The other two refuse
    /// when this host has no usable runner, rather than starting the command anyway.
    pub confine: Option<crate::shell::SandboxMode>,
}

impl PathPolicy {
    /// A policy that allows writes only under `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let mut writable = BTreeSet::new();
        writable.insert(root.clone());
        let mut readable = BTreeSet::new();
        readable.insert(root);
        Self {
            writable,
            readable,
            confine: None,
        }
    }

    /// Requires shell commands under this policy to be confined to `mode`.
    #[must_use]
    pub fn confined(mut self, mode: crate::shell::SandboxMode) -> Self {
        self.confine = Some(mode);
        self
    }

    /// Grants an additional writable prefix.
    #[must_use]
    pub fn allow_write(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.writable.insert(path.clone());
        self.readable.insert(path);
        self
    }

    /// Whether `path` is inside a writable prefix.
    ///
    /// Comparison is on the *resolved* path, so `a/../b` cannot escape by string trickery. A path
    /// that does not exist yet is resolved through its nearest existing ancestor, which is what
    /// allows a policy to permit a file that has not been created.
    #[must_use]
    pub fn permits_write(&self, path: &Path) -> bool {
        let resolved = resolve_lenient(path);
        self.writable.iter().any(|prefix| {
            let prefix = resolve_lenient(prefix);
            resolved.starts_with(&prefix)
        })
    }

    /// Refuses when `path` is outside the writable scope.
    ///
    /// # Errors
    ///
    /// Returns [`ExecError::OutOfScope`] with the offending path.
    pub fn check_write(&self, path: &Path) -> Result<(), ExecError> {
        if self.permits_write(path) {
            Ok(())
        } else {
            Err(ExecError::OutOfScope {
                path: path.to_path_buf(),
            })
        }
    }
}

/// Resolves a path as far as it exists, then re-appends the missing tail.
///
/// `std::fs::canonicalize` fails on a path that does not exist. A policy has to judge such a path
/// (that is the whole point of checking before a write), so this walks up to the nearest ancestor
/// that does exist, canonicalizes that, and re-joins the rest.
fn resolve_lenient(path: &Path) -> PathBuf {
    if let Ok(resolved) = std::fs::canonicalize(path) {
        return resolved;
    }

    let mut missing = Vec::new();
    let mut cursor = path;
    loop {
        match cursor.parent() {
            Some(parent) => {
                if let Some(name) = cursor.file_name() {
                    missing.push(name.to_os_string());
                }
                if let Ok(resolved) = std::fs::canonicalize(parent) {
                    let mut out = resolved;
                    for component in missing.iter().rev() {
                        out.push(component);
                    }
                    return out;
                }
                cursor = parent;
            }
            None => return path.to_path_buf(),
        }
    }
}

/// How a command should be run.
#[derive(Clone, Debug)]
pub struct ExecOptions {
    /// Directory to run in.
    pub cwd: Option<PathBuf>,
    /// Session workspace root (stays fixed across `working_directory` changes).
    pub workspace: Option<PathBuf>,
    /// Hard limit. On expiry the process group is killed.
    pub timeout: Duration,
    /// Path policy. `None` disables checking, which the tests use and a real profile must not.
    pub policy: Option<PathPolicy>,
    /// Paths the command declares it will write, checked before spawning.
    pub declared_writes: Vec<PathBuf>,
    /// Whether to clear the inherited environment before adding `env`.
    ///
    /// Off by default because a command usually needs the environment it was started with. A tool that runs
    /// model-authored commands turns it on, so a child cannot read a credential the harness was launched with.
    pub clear_environment: bool,
    /// Variables to add after clearing.
    ///
    /// Clearing alone leaves a command with no `PATH`, so every tool it invokes is missing and the failure looks like a
    /// broken harness rather than a deliberate policy. The allowlist puts back what a command needs to run at all while
    /// still withholding what it must not see.
    pub environment: Vec<(String, String)>,
    /// Confines the command to this mode. `None` and [`crate::shell::SandboxMode::Full`] spawn directly.
    pub confine: Option<crate::shell::SandboxMode>,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            cwd: None,
            workspace: None,
            timeout: Duration::from_secs(120),
            policy: None,
            declared_writes: Vec::new(),
            clear_environment: false,
            environment: Vec::new(),
            confine: None,
        }
    }
}

impl ExecOptions {
    /// Requires the command to run under `mode`, or not at all.
    #[must_use]
    pub fn with_confine(mut self, mode: crate::shell::SandboxMode) -> Self {
        self.confine = Some(mode);
        self
    }
}

impl ExecOptions {
    /// Clears the inherited environment and adds the baseline a command needs to run.
    ///
    /// The baseline comes from [`crate::util::launch_environment`], which is the one place the allowlist and the forbidden
    /// prefixes are written down: a second copy here would drift, and the drift would be a credential reaching a child.
    #[must_use]
    pub fn with_baseline_environment(mut self) -> Self {
        self.clear_environment = true;
        let parent: std::collections::BTreeMap<String, String> = std::env::vars().collect();
        let resolved =
            crate::util::launch_environment::resolve(&parent, &std::collections::BTreeMap::new());
        self.environment = resolved.values.into_iter().collect();
        self
    }

    /// Clears the inherited environment, leaving only what was added explicitly.
    ///
    /// The difference between a child seeing the harness's own credentials and a child seeing only what it was told
    /// to see. A tool that runs model-authored commands turns it on.
    #[must_use]
    pub fn with_cleared_environment(mut self) -> Self {
        self.clear_environment = true;
        self
    }

    /// Sets the working directory.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Sets the workspace root.
    #[must_use]
    pub fn with_workspace(mut self, workspace: impl Into<PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    /// Sets the timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Sets the path policy.
    #[must_use]
    pub fn with_policy(mut self, policy: PathPolicy) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Declares a path this command will write.
    #[must_use]
    pub fn writing(mut self, path: impl Into<PathBuf>) -> Self {
        self.declared_writes.push(path.into());
        self
    }
}

/// The result of a completed command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecOutput {
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// The exit code, or `None` when the process was signalled.
    pub code: Option<i32>,
}

impl ExecOutput {
    /// Whether the command reported success.
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// The model-facing text, rendered through `shell_gap`.
    ///
    /// Three differences from the concatenation this replaced, and each is a fact the model needs:
    ///
    /// - **A `[stderr]` header** separates the streams. Without it a warning on stderr and a result
    ///   on stdout read as one paragraph, and a model quoting the output cannot tell which it saw.
    /// - **`(no output)`** for an empty result, so "the command printed nothing" is stated rather
    ///   than left as an empty string the reader has to interpret.
    /// - **`parse_exit_status`'s marker**, which is what `render_result` writes and what upstream's
    ///   `parseExitStatus` reads back. A model that wants the code can find it; the previous
    ///   `[exit N]` was this build's own invention and nothing parsed it.
    #[must_use]
    pub fn to_model_text(&self) -> String {
        let outcome = crate::shell::render::RunOutcome {
            exit_code: self.code,
            signal: None,
            // A timed-out run never reaches here: it is `ExecError::Timeout`, so there is no
            // outcome to render. Reporting `false` is therefore accurate rather than a default.
            timed_out: false,
            stopped: None,
            timeout_ms: 0,
            stdout: crate::shell::render::CollectedOutput::complete(self.stdout.clone()),
            stderr: crate::shell::render::CollectedOutput::complete(self.stderr.clone()),
            sandbox: None,
        };
        crate::shell::render::render_result(&outcome, &[])
    }

    // `to_text` used to live here: it concatenated stdout and stderr with no separator, printed an
    // empty string for no output, and wrote `[exit N]` -- a marker nothing parsed. `to_model_text`
    // replaces it, through `shell_gap`, which owns upstream's contract. The old method is deleted
    // rather than kept as a second answer to "what does the model see".
}

/// Runs `script` through `sh -c`.
///
/// A shell is used rather than splitting argv because the acceptance criterion is "a command with
/// pipes works" — pipes are shell syntax. The security consequence is real and belongs to the
/// sandbox, not here: a script is arbitrary code, and the only defences are the path policy and
/// (later) kernel isolation.
///
/// # Errors
///
/// Returns [`ExecError::OutOfScope`] when a declared write is refused, [`ExecError::Timeout`] when
/// the limit expires, and [`ExecError::Cancelled`] when the token is cancelled first.
pub async fn run_shell(
    script: &str,
    options: &ExecOptions,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    run_shell_program("sh", script, options, cancel).await
}

/// Runs a `bash` script, using `bash` when available and `sh` otherwise.
///
/// Kept separate from [`run_shell`] so the executor can report which shell it actually used: a
/// profile that assumes `bash` semantics (process substitution, `[[`) must not silently get `sh`.
///
/// # Errors
///
/// Same as [`run_shell`].
pub async fn run_bash(
    script: &str,
    options: &ExecOptions,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    let program = if has_program("bash") { "bash" } else { "sh" };
    run_shell_program(program, script, options, cancel).await
}

/// The platform name `platform_chain` expects.
fn host_os() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "unknown"
    }
}

async fn run_shell_program(
    program: &str,
    script: &str,
    options: &ExecOptions,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    run_program(
        program,
        &["-c".to_owned(), script.to_owned()],
        options,
        cancel,
    )
    .await
}

/// The argv that starts `program` under the same confinement as a shell command.
///
/// `None` and `danger-full-access` return the program unchanged. Every other mode is wrapped by
/// the host's sandbox runner. A host with no usable backend refuses.
pub(crate) fn launch_argv(
    program: &str,
    args: &[String],
    options: &ExecOptions,
) -> Result<(String, Vec<String>), ExecError> {
    let direct = (program.to_owned(), args.to_vec());
    let Some(mode) = options.confine else {
        return Ok(direct);
    };
    if mode == crate::shell::SandboxMode::Full {
        return Ok(direct);
    }
    let root = options
        .workspace
        .clone()
        .or_else(|| options.cwd.clone())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let policy = crate::sandbox::policy::ExecutionPolicy {
        mode,
        workspace_root: root,
        additional_writable_roots: None,
        session_id: None,
    };
    let mut argv = vec![program.to_owned()];
    argv.extend(args.iter().cloned());
    let confined = crate::sandbox::policy::confine(
        &argv,
        &policy,
        crate::sandbox::policy::platform_chain(host_os()),
        |runner| match runner {
            crate::sandbox::policy::Runner::Bwrap if bwrap_usable() => {
                Some(crate::sandbox::policy::static_enforcement(runner))
            }
            crate::sandbox::policy::Runner::Landlock => crate::sandbox::landlock::probe(),
            crate::sandbox::policy::Runner::Seatbelt
            | crate::sandbox::policy::Runner::WindowsAcl
                if runner.program().is_some_and(has_program) =>
            {
                Some(crate::sandbox::policy::static_enforcement(runner))
            }
            _ => None,
        },
    )
    .map_err(|error| ExecError::SandboxUnavailable {
        message: error.to_string(),
    })?;
    let mut parts = confined.argv.into_iter();
    let wrapped = parts.next().unwrap_or_default();
    Ok((wrapped, parts.collect()))
}

/// Prepares the same policy, working directory and environment for a foreground run or a job.
pub(crate) fn prepare_spawn(
    program: &str,
    args: &[String],
    options: &ExecOptions,
) -> Result<crate::shell::subprocess::SpawnOptions, ExecError> {
    // The policy check runs before anything is spawned: refusing after the fact is not refusing.
    if let Some(policy) = &options.policy {
        for path in &options.declared_writes {
            policy.check_write(path)?;
        }
    }

    let (program, args) = launch_argv(program, args, options)?;

    let mut spawn =
        crate::shell::subprocess::SpawnOptions::new(program, args).with_timeout(options.timeout);
    if let Some(cwd) = &options.cwd {
        // The change is *validated* before it is used: `working_dir_gap` owns upstream's rules for
        // what a working-directory change may be (absolute after normalization, existing, a
        // directory), and a spawn that failed with its own message would name a syscall rather than
        // the request. `validate_change` answers the resolved path or the reason.
        let requested = cwd.to_string_lossy();
        let base = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        match crate::shell::working_dir::validate_change(&base, &requested) {
            Ok(resolved) => spawn = spawn.with_cwd(std::path::PathBuf::from(resolved)),
            // An unusable directory is reported as the tool's error, not as a panic: the model asked
            // for it and can be told why it cannot have it.
            Err(error) => {
                return Err(ExecError::WorkingDirectory {
                    directory: requested.into_owned(),
                    reason: error.to_string(),
                });
            }
        }
    }
    if options.clear_environment {
        spawn = spawn.with_cleared_environment();
    }
    for (name, value) in &options.environment {
        spawn = spawn.with_env(name.clone(), value.clone());
    }

    Ok(spawn)
}

/// Runs `program` with `args` under the same policy and confinement as [`run_bash`].
pub(crate) async fn run_program(
    program: &str,
    args: &[String],
    options: &ExecOptions,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    let spawn = prepare_spawn(program, args, options)?;
    match crate::shell::subprocess::run(spawn, cancel.clone()).await {
        Ok(outcome) => Ok(ExecOutput {
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            code: outcome.code,
        }),
        Err(crate::shell::subprocess::ProcessError::Timeout { seconds }) => {
            Err(ExecError::Timeout { seconds })
        }
        Err(crate::shell::subprocess::ProcessError::Cancelled) => Err(ExecError::Cancelled),
        Err(crate::shell::subprocess::ProcessError::Spawn { program, source }) => {
            Err(ExecError::Spawn { program, source })
        }
        Err(crate::shell::subprocess::ProcessError::Io(error)) => Err(ExecError::Io(error)),
    }
}

#[must_use]
pub fn has_program(program: &str) -> bool {
    crate::terminal::env::resolve(program).is_some()
}

/// Performs a functional bwrap probe instead of treating a binary on `PATH` as enforcement.
///
/// Distributions may ship bubblewrap while disabling unprivileged user namespaces; in that case
/// merely discovering the executable would make a supposedly confined command run and fail later
/// with a misleading shell error.
#[must_use]
pub fn bwrap_usable() -> bool {
    let policy = crate::sandbox::policy::ExecutionPolicy::read_only("/");
    let Ok(args) = crate::sandbox::policy::bwrap_profile_args(&policy) else {
        return false;
    };
    std::process::Command::new("bwrap")
        .args(args)
        .args(["--", "/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn shell_tool_parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "description": { "type": "string", "description": "Short human-readable description of what the command does" },
            "command": { "type": "string", "description": "The command to run" },
            "timeoutMs": { "type": "number", "description": "Maximum execution time in milliseconds" },
            "workdir": { "type": "string", "description": "Working directory for this command" },
            "run_in_background": { "type": "boolean", "description": "Run the command in the background as a job and return its jobId immediately" },
            "sandbox_permissions": {
                "type": "string",
                "enum": ["workspace-write", "danger-full-access"],
                "description": "A strictly wider sandbox mode to ask for. Requires justification."
            },
            "justification": {
                "type": "string",
                "description": "Why the wider mode is needed. Required together with sandbox_permissions."
            }
        },
        "required": ["description", "command"]
    })
}

fn parse_shell_timeout_ms(args: &serde_json::Value) -> Result<Option<u64>, String> {
    let Some(raw) = args.get("timeoutMs") else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let ms = if let Some(n) = raw.as_u64() {
        n
    } else if let Some(f) = raw.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return Err("`timeoutMs` must be a finite positive number".to_owned());
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            f.round() as u64
        }
    } else {
        return Err("`timeoutMs` must be a finite positive number".to_owned());
    };
    if ms == 0 {
        return Err("`timeoutMs` must be a finite positive number".to_owned());
    }
    Ok(Some(ms))
}

fn foreground_value(
    cwd: &Path,
    output: &ExecOutput,
    timeout_ms: u64,
    sandbox_mode: Option<crate::shell::SandboxMode>,
) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "kind": "foreground",
        "cwd": cwd.display().to_string(),
        "exitCode": output.code,
        "signal": serde_json::Value::Null,
        "timedOut": false,
        "aborted": false,
        "timeoutMs": timeout_ms,
        "stdout": {
            "text": output.stdout,
            "truncated": false
        },
        "stderr": {
            "text": output.stderr,
            "truncated": false
        }
    });
    if let Some(mode) = sandbox_mode {
        obj["sandbox"] = serde_json::json!({
            "mode": mode.as_str(),
            "denied": false
        });
    }
    obj
}

/// Registers `pwsh` on the same confinement path as `bash`.
///
/// A host without `pwsh` gets `code=no_pwsh`. A host that has it still refuses when the sandbox
/// runner cannot be enforced.
pub fn register_pwsh_tool(tools: &crate::core::tools::ToolRegistry) {
    use std::sync::Arc;

    let execute: crate::core::tools::ToolBody = Arc::new(
        |args: serde_json::Value, ctx: crate::core::tools::ToolRunContext| {
            Box::pin(async move {
                if !crate::e2b::host::e2b_active() && !has_program("pwsh") {
                    return Ok(crate::core::tools::ToolResult::error(
                        "code=no_pwsh; PowerShell is not installed on this host",
                    ));
                }
                if crate::e2b::host::e2b_active()
                    && crate::e2b::tool_io::resolve_executable("pwsh")
                        .await
                        .is_err()
                {
                    return Ok(crate::core::tools::ToolResult::error(
                        "code=no_pwsh; PowerShell is not installed in the E2B sandbox",
                    ));
                }
                let Some(command) = args
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .filter(|command| !command.trim().is_empty())
                else {
                    return Ok(crate::core::tools::ToolResult::error(
                        "`command` is required",
                    ));
                };
                if args
                    .get("description")
                    .and_then(serde_json::Value::as_str)
                    .is_none_or(|description| description.trim().is_empty())
                {
                    return Ok(crate::core::tools::ToolResult::error(
                        "`description` is required",
                    ));
                }
                let timeout_override = match parse_shell_timeout_ms(&args) {
                    Ok(ms) => ms,
                    Err(message) => return Ok(crate::core::tools::ToolResult::error(message)),
                };
                let run_in_background = match args.get("run_in_background") {
                    None | Some(serde_json::Value::Null) => false,
                    Some(serde_json::Value::Bool(v)) => *v,
                    Some(_) => {
                        return Ok(crate::core::tools::ToolResult::error(
                            "`run_in_background` must be a boolean",
                        ));
                    }
                };
                let workspace = ctx
                    .workspace
                    .clone()
                    .or_else(|| ctx.cwd.clone())
                    .or_else(|| std::env::current_dir().ok());
                let Some(workspace) = workspace else {
                    return Ok(crate::core::tools::ToolResult::error(
                        "pwsh requires a workspace",
                    ));
                };
                let effective = ctx
                    .session_sandbox
                    .or(Some(crate::shell::SandboxMode::WorkspaceWrite));
                let escalated = match escalate_shell("pwsh", &args, effective, &ctx).await {
                    Ok(mode) => mode,
                    Err(message) => return Ok(crate::core::tools::ToolResult::error(message)),
                };
                if escalated.is_none()
                    && let Some(permissions) = &ctx.permissions
                    && permissions.knobs().sandbox == crate::shell::SandboxMode::ReadOnly
                {
                    return Ok(crate::core::tools::ToolResult::error(
                        "this session is read-only, so a shell command may not run",
                    ));
                }
                let mode = escalated
                    .or(effective)
                    .unwrap_or(crate::shell::SandboxMode::WorkspaceWrite);
                let base_dir = ctx.cwd.clone().or_else(|| Some(workspace.clone()));
                let effective_cwd = args
                    .get("workdir")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(|workdir| {
                        crate::workspace::path::normalize(&crate::workspace::path::resolve(
                            base_dir.as_deref(),
                            workdir,
                        ))
                    })
                    .or(base_dir)
                    .unwrap_or_else(|| workspace.clone());

                let argv = [
                    "-NoProfile".to_owned(),
                    "-NoLogo".to_owned(),
                    "-NonInteractive".to_owned(),
                    "-Command".to_owned(),
                    command.to_owned(),
                ];
                let cwd = crate::e2b::tool_io::execution_path(&effective_cwd);
                let workspace = crate::e2b::tool_io::execution_path(&workspace);
                let mut options = ExecOptions::default()
                    .with_cwd(&cwd)
                    .with_workspace(&workspace)
                    .with_policy(PathPolicy::new(&workspace).confined(mode))
                    .with_confine(mode)
                    .with_baseline_environment();
                if run_in_background {
                    let Some(jobs) = ctx.jobs.as_ref() else {
                        return Ok(crate::core::tools::ToolResult::error(
                            "background jobs are not configured for this session",
                        ));
                    };
                    let label = args
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(command);
                    match crate::jobs::job_tools::spawn_background_shell_job(
                        jobs,
                        "pwsh",
                        &argv,
                        label,
                        &options,
                        Some(ctx.execution.agent_id.as_str()),
                    )
                    .await
                    {
                        Ok(job_id) => {
                            let id = job_id.as_str().to_owned();
                            return Ok(crate::core::tools::ToolResult::with_value(
                                format!("started background job {id}"),
                                serde_json::json!({
                                    "kind": "background",
                                    "jobId": id,
                                    "cwd": cwd.display().to_string(),
                                }),
                            ));
                        }
                        Err(error) => return Ok(crate::core::tools::ToolResult::error(error)),
                    }
                }

                if let Some(ms) = timeout_override {
                    options.timeout = Duration::from_millis(ms);
                }
                let timeout_ms = u64::try_from(options.timeout.as_millis()).unwrap_or(u64::MAX);
                if crate::e2b::host::e2b_active() {
                    let mut pwsh_argv = vec!["pwsh".to_owned()];
                    pwsh_argv.extend(argv.iter().cloned());
                    match crate::e2b::tool_io::run_argv(
                        pwsh_argv,
                        &cwd,
                        options.timeout,
                        &ctx.cancel,
                    )
                    .await
                    {
                        Ok(output) => {
                            let _ = ctx.forget_all();
                            let value = foreground_value(&cwd, &output, timeout_ms, Some(mode));
                            return Ok(crate::core::tools::ToolResult::with_value(
                                output.to_model_text(),
                                value,
                            ));
                        }
                        Err(error) => {
                            return Ok(crate::core::tools::ToolResult::error(error.to_string()));
                        }
                    }
                }
                match run_program("pwsh", &argv, &options, &ctx.cancel).await {
                    Ok(output) => {
                        let _ = ctx.forget_all();
                        let value =
                            foreground_value(&effective_cwd, &output, timeout_ms, Some(mode));
                        Ok(crate::core::tools::ToolResult::with_value(
                            output.to_model_text(),
                            value,
                        ))
                    }
                    Err(error) => Ok(crate::core::tools::ToolResult::error(error.to_string())),
                }
            })
        },
    );
    tools.register(
        crate::core::tools::ToolDefinition::new(
            "pwsh",
            "Run a PowerShell command under the session sandbox. Refuses when pwsh or the sandbox runner is unavailable.",
            shell_tool_parameters(),
            execute,
        )
        .with_call_kind(crate::core::presentation::CallKind::Execute),
    );
}

/// One startup line describing whether `workspace-write` can be enforced on this host.
#[must_use]
pub fn sandbox_host_line() -> String {
    match host_os() {
        "linux" => {}
        "darwin" if has_program("sandbox-exec") => {
            return "sandbox: workspace-write uses macOS sandbox-exec (Seatbelt)".to_owned();
        }
        "darwin" => {
            return "sandbox: workspace-write is unavailable (sandbox-exec is not installed)"
                .to_owned();
        }
        "win32" => {
            return "sandbox: workspace-write uses the Windows ACL restricted-token runner (partial enforcement)".to_owned();
        }
        _ => return "sandbox: workspace-write has no runner on this platform".to_owned(),
    }
    if bwrap_usable() {
        return "sandbox: workspace-write is enforced with bubblewrap".to_owned();
    }
    match crate::sandbox::landlock::probe() {
        Some(crate::shell::render::SandboxEnforcement::Full) => {
            "sandbox: workspace-write is enforced with landlock".to_owned()
        }
        Some(crate::shell::render::SandboxEnforcement::Partial) => {
            "sandbox: workspace-write is enforced with landlock (older ABI, partial)".to_owned()
        }
        None => {
            let bwrap = if has_program("bwrap") {
                "bubblewrap is installed but its confinement probe failed"
            } else {
                "bubblewrap is not installed"
            };
            let landlock = if landlock_abi().is_some() {
                "Landlock is present but the launcher probe failed"
            } else {
                "this kernel has no Landlock"
            };
            format!(
                "sandbox: workspace-write is unavailable ({bwrap}; {landlock}); confined commands will be refused"
            )
        }
    }
}

/// Asks before this command runs under a wider sandbox than the session has.
///
/// `Ok(None)` means the call did not ask to widen. `Ok(Some)` is the mode the person approved.
/// `Err` is the sentence the model should read: a malformed pair, a refusal, or no one to ask.
async fn escalate_shell(
    tool_name: &str,
    args: &serde_json::Value,
    effective: Option<crate::shell::SandboxMode>,
    ctx: &crate::core::tools::ToolRunContext,
) -> Result<Option<crate::shell::SandboxMode>, String> {
    let requested_name = args
        .get("sandbox_permissions")
        .and_then(serde_json::Value::as_str);
    let justification = args
        .get("justification")
        .and_then(serde_json::Value::as_str);
    if requested_name.is_none() && justification.is_none() {
        return Ok(None);
    }
    crate::sandbox::policy::validate_escalation_args(requested_name, justification)
        .map_err(|error| error.to_string())?;
    let requested_name = requested_name.unwrap_or_default();
    let justification = justification.unwrap_or_default();
    let Some(requested) = crate::sandbox::policy::parse_mode(requested_name) else {
        return Err(format!(
            "`sandbox_permissions` = `{requested_name}` is not a sandbox mode"
        ));
    };
    let effective = effective.unwrap_or(crate::shell::SandboxMode::WorkspaceWrite);
    let bridge = ctx.escalation.clone();
    let approver: Option<&dyn crate::sandbox::policy::EscalationApprover> = bridge
        .as_ref()
        .map(|item| item.as_ref() as &dyn crate::sandbox::policy::EscalationApprover);
    let agent = ctx.execution.agent_id.as_str();
    let call_id = ctx.execution.call_id.as_str();
    let approval = crate::sandbox::policy::EscalationApproval {
        approver,
        agent: Some(agent),
        call_id,
        tool_name,
        signal: Some(&ctx.cancel),
    };
    let request = crate::sandbox::policy::EscalationRequest {
        requested_mode: requested,
        justification: justification.to_owned(),
        effective_mode: effective,
        subject: "command".to_owned(),
    };
    crate::sandbox::policy::approve_escalation(&request, &approval)
        .await
        .map(Some)
        .map_err(|error| error.to_string())
}

/// A `bash` tool: runs a script and returns its output.
///
/// Aligned field-for-field with upstream `deepseek-harness/packages/shell/tool-bash/src/index.ts`.
pub fn bash_tool(policy: PathPolicy) -> crate::core::tools::ToolDefinition {
    bash_tool_with_jobs(policy, None)
}

/// Builds the `bash` tool bound to an optional shared [`crate::jobs::JobRegistry`] for `run_in_background`.
pub fn bash_tool_with_jobs(
    policy: PathPolicy,
    default_jobs: Option<std::sync::Arc<crate::jobs::JobRegistry>>,
) -> crate::core::tools::ToolDefinition {
    bash_tool_with_persistent_shell(policy, default_jobs, None)
}

/// Builds the `bash` tool with optional background job registry and optional [`crate::shell::persistent_shell::PersistentShell`].
///
/// When `persistent` is supplied and the call runs in foreground without workspace confinement,
/// commands execute inside the persistent shell so environment and working directory state carry
/// across calls. Confined or background calls continue to use isolated execution.
pub fn bash_tool_with_persistent_shell(
    policy: PathPolicy,
    default_jobs: Option<std::sync::Arc<crate::jobs::JobRegistry>>,
    persistent: Option<
        std::sync::Arc<tokio::sync::Mutex<crate::shell::persistent_shell::PersistentShell>>,
    >,
) -> crate::core::tools::ToolDefinition {
    use std::sync::Arc;

    if let Some(root) = policy.writable.iter().next() {
        crate::e2b::host::remember_host_workspace(root);
    }
    let description = if persistent.is_some() {
        "Run commands in a persistent bash shell. State, including the current directory and exported environment variables, persists across calls for this agent."
    } else {
        "Runs a shell command in a fresh bash process and returns its stdout and stderr"
    };
    crate::core::tools::ToolDefinition::new(
        "bash",
        description,
        shell_tool_parameters(),
        Arc::new(
            move |args: serde_json::Value, ctx: crate::core::tools::ToolRunContext| {
                let policy = policy.clone();
                let default_jobs = default_jobs.clone();
                let persistent = persistent.clone();
                Box::pin(async move {
                    let description = args
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if description.trim().is_empty() {
                        return Ok(crate::core::tools::ToolResult::error(
                            "`description` is required",
                        ));
                    }
                    let command = args
                        .get("command")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if command.trim().is_empty() {
                        return Ok(crate::core::tools::ToolResult::error(
                            "`command` is required",
                        ));
                    }
                    let timeout_override = match parse_shell_timeout_ms(&args) {
                        Ok(ms) => ms,
                        Err(message) => {
                            return Ok(crate::core::tools::ToolResult::error(message));
                        }
                    };
                    let run_in_background = match args.get("run_in_background") {
                        None | Some(serde_json::Value::Null) => false,
                        Some(serde_json::Value::Bool(v)) => *v,
                        Some(_) => {
                            return Ok(crate::core::tools::ToolResult::error(
                                "`run_in_background` must be a boolean",
                            ));
                        }
                    };

                    let effective = ctx.session_sandbox.or(policy.confine);
                    let escalated = match escalate_shell("bash", &args, effective, &ctx).await {
                        Ok(mode) => mode,
                        Err(message) => {
                            return Ok(crate::core::tools::ToolResult::error(message));
                        }
                    };
                    if !crate::e2b::host::e2b_active()
                        && !run_in_background
                        && matches!(escalated, None | Some(crate::shell::SandboxMode::Full))
                        && let Some(shell) = persistent.as_ref()
                    {
                        let mut guard = shell.lock().await;
                        match guard.run(&command).await {
                            Ok(output) => {
                                let mut combined = output.stdout().to_owned();
                                if !output.stderr().is_empty() {
                                    if !combined.is_empty() && !combined.ends_with('\n') {
                                        combined.push('\n');
                                    }
                                    combined.push_str(output.stderr());
                                }
                                let text = if combined.is_empty() {
                                    format!("exit {}", output.code())
                                } else {
                                    combined
                                };
                                return Ok(if output.code() == 0 {
                                    crate::core::tools::ToolResult::text(text)
                                } else {
                                    crate::core::tools::ToolResult::error(text)
                                });
                            }
                            Err(error) => {
                                return Ok(crate::core::tools::ToolResult::error(
                                    error.to_string(),
                                ));
                            }
                        }
                    }

                    if escalated.is_none()
                        && let Some(permissions) = &ctx.permissions
                        && permissions.knobs().sandbox == crate::shell::SandboxMode::ReadOnly
                    {
                        return Ok(crate::core::tools::ToolResult::error(
                            "this session is read-only, so a shell command may not run",
                        ));
                    }

                    let effective_policy = match ctx.workspace.as_deref() {
                        Some(session_workspace) => {
                            let mut scoped = PathPolicy::new(session_workspace);
                            scoped.confine = policy.confine;
                            scoped
                        }
                        None => policy.clone(),
                    };

                    let mut options = ExecOptions::default()
                        .with_policy(effective_policy)
                        .with_baseline_environment();
                    if let Some(ms) = timeout_override {
                        options = options.with_timeout(Duration::from_millis(ms));
                    }
                    let effective_mode = escalated.or(effective);
                    if let Some(mode) = effective_mode {
                        options = options.with_confine(mode);
                    }
                    if let Some(workspace) = ctx.workspace.clone() {
                        options = options.with_workspace(workspace);
                    }
                    let base_dir = ctx
                        .cwd
                        .clone()
                        .or_else(|| ctx.workspace.clone())
                        .or_else(|| policy.writable.iter().next().cloned())
                        .or_else(|| policy.readable.iter().next().cloned());
                    let requested_workdir = args
                        .get("workdir")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty());
                    let effective_cwd = if let Some(workdir) = requested_workdir {
                        crate::workspace::path::normalize(&crate::workspace::path::resolve(
                            base_dir.as_deref(),
                            workdir,
                        ))
                    } else if let Some(cwd) = base_dir {
                        cwd
                    } else {
                        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                    };
                    options = options.with_cwd(effective_cwd.clone());

                    if crate::e2b::host::e2b_active() && !run_in_background {
                        let cwd = crate::e2b::tool_io::execution_path(&effective_cwd);
                        let timeout = timeout_override
                            .map(Duration::from_millis)
                            .unwrap_or(options.timeout);
                        let timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
                        match crate::e2b::tool_io::run_bash(&command, &cwd, timeout, &ctx.cancel)
                            .await
                        {
                            Ok(output) => {
                                let _ = ctx.forget_all();
                                let value =
                                    foreground_value(&cwd, &output, timeout_ms, effective_mode);
                                return Ok(crate::core::tools::ToolResult::with_value(
                                    output.to_model_text(),
                                    value,
                                ));
                            }
                            Err(ExecError::Timeout { seconds }) => {
                                let _ = ctx.forget_all();
                                return Ok(crate::core::tools::ToolResult::error(format!(
                                    "command timed out after {seconds}s"
                                )));
                            }
                            Err(ExecError::Cancelled) => {
                                let _ = ctx.forget_all();
                                return Ok(crate::core::tools::ToolResult::error("cancelled"));
                            }
                            Err(error) => {
                                if !matches!(error, ExecError::Spawn { .. }) {
                                    let _ = ctx.forget_all();
                                }
                                return Ok(crate::core::tools::ToolResult::error(
                                    error.to_string(),
                                ));
                            }
                        }
                    }

                    if run_in_background {
                        let Some(jobs) = ctx.jobs.as_ref().or(default_jobs.as_ref()) else {
                            return Ok(crate::core::tools::ToolResult::error(
                                "background jobs are not configured for this session",
                            ));
                        };
                        let cwd = crate::e2b::tool_io::execution_path(&effective_cwd);
                        if crate::e2b::host::e2b_active() {
                            options = options.with_cwd(cwd.clone());
                        }
                        let shell = if crate::e2b::host::e2b_active() {
                            "/bin/bash"
                        } else if has_program("bash") {
                            "bash"
                        } else {
                            "sh"
                        };
                        match crate::jobs::job_tools::spawn_background_shell_job(
                            jobs,
                            shell,
                            &["-c".to_owned(), command.clone()],
                            &description,
                            &options,
                            Some(ctx.execution.agent_id.as_str()),
                        )
                        .await
                        {
                            Ok(job_id) => {
                                let id = job_id.as_str().to_owned();
                                return Ok(crate::core::tools::ToolResult::with_value(
                                    format!("started background job {id}"),
                                    serde_json::json!({
                                        "kind": "background",
                                        "jobId": id,
                                        "cwd": cwd.display().to_string(),
                                    }),
                                ));
                            }
                            Err(error) => return Ok(crate::core::tools::ToolResult::error(error)),
                        }
                    }

                    let timeout_ms = u64::try_from(options.timeout.as_millis()).unwrap_or(u64::MAX);
                    match run_bash(&command, &options, &ctx.cancel).await {
                        Ok(output) => {
                            let _ = ctx.forget_all();
                            // Upstream: non-zero exit codes are NOT tool errors; they are conveyed via `[exit code: N]` and `value.exitCode`.
                            let value = foreground_value(
                                &effective_cwd,
                                &output,
                                timeout_ms,
                                effective_mode,
                            );
                            Ok(crate::core::tools::ToolResult::with_value(
                                output.to_model_text(),
                                value,
                            ))
                        }
                        Err(ExecError::Timeout { seconds }) => {
                            let _ = ctx.forget_all();
                            Ok(crate::core::tools::ToolResult::error(format!(
                                "command timed out after {seconds}s"
                            )))
                        }
                        Err(ExecError::SandboxUnavailable { message }) => {
                            Ok(crate::core::tools::ToolResult::error(message))
                        }
                        Err(ExecError::OutOfScope { path }) => {
                            Ok(crate::core::tools::ToolResult::error(format!(
                                "denied: `{}` is outside the writable scope",
                                path.display()
                            )))
                        }
                        Err(ExecError::Cancelled) => {
                            let _ = ctx.forget_all();
                            Ok(crate::core::tools::ToolResult::error("cancelled"))
                        }
                        Err(error) => {
                            if !matches!(error, ExecError::Spawn { .. }) {
                                let _ = ctx.forget_all();
                            }
                            Ok(crate::core::tools::ToolResult::error(error.to_string()))
                        }
                    }
                })
            },
        ),
    )
    .with_call_kind(crate::core::presentation::CallKind::Execute)
}

/// Reads a file, refusing paths outside the readable scope.
///
/// # Errors
///
/// Returns [`ExecError::OutOfScope`] when the path is not readable, and [`ExecError::Io`] when the
/// read fails.
pub async fn read_file(path: &Path, policy: &PathPolicy) -> Result<String, ExecError> {
    let resolved = resolve_lenient(path);
    if !policy.readable.is_empty()
        && !policy
            .readable
            .iter()
            .any(|prefix| resolved.starts_with(resolve_lenient(prefix)))
    {
        return Err(ExecError::OutOfScope {
            path: path.to_path_buf(),
        });
    }
    let content = tokio::fs::read_to_string(path).await?;
    Ok(content)
}

// ---- what this module does not do ----------------------------------------------------------------
//
// Declared-path checks are not kernel confinement. Linux confinement is the bwrap or landlock
// wrap in `launch_argv`; a host with neither refuses the command. What remains advisory:
//
// - A path policy checks *declared* writes before the process exists. `launch_argv` additionally
//   wraps the process in bubblewrap or Landlock when this host can enforce one, and refuses the
//   spawn when it cannot.

// ---- the sandbox interface ----------------------------------------------------------------------

/// How much a sandbox actually enforces.
///
/// This is part of the interface, not a doc comment, because an `Advisory` sandbox and a `Kernel`
/// sandbox are indistinguishable to a caller otherwise. Reporting the level is what keeps a
/// development harness from being mistaken for isolation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Enforcement {
    /// Only *declared* paths are checked, before the process starts. A command that writes somewhere
    /// it did not declare is **not** stopped.
    Advisory,

    /// The kernel refuses out-of-scope access. `mechanism` names the facility (`landlock`,
    /// `seatbelt`).
    Kernel {
        /// The kernel facility enforcing the policy.
        mechanism: &'static str,
    },
}

impl Enforcement {
    /// Whether this level actually confines the process.
    #[must_use]
    pub fn is_kernel(&self) -> bool {
        matches!(self, Self::Kernel { .. })
    }

    /// A short description for logs and tool results.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Advisory => "advisory (declared paths only; not enforced)".to_owned(),
            Self::Kernel { mechanism } => format!("kernel ({mechanism})"),
        }
    }
}

/// A strategy for running a command under a policy.
///
/// The seam a kernel implementation slots into. Phase 5 shipped only the policy; this trait exists so
/// the call sites are honest about what they get and a landlock/seatbelt backend is a new
/// implementation rather than a change everywhere.
pub trait Sandbox: Send + Sync {
    /// What this sandbox enforces.
    fn enforcement(&self) -> Enforcement;

    /// Runs a shell script under the policy.
    fn run(
        &self,
        script: &str,
        policy: &PathPolicy,
        cancel: CancellationToken,
    ) -> BoxFut<Result<ExecOutput, ExecError>>;
}

/// The only sandbox this build ships: it checks declared writes and otherwise runs the command as
/// the harness user.
///
/// Named rather than anonymous so that a caller reading its `enforcement()` cannot mistake it for
/// confinement.
pub struct AdvisorySandbox {
    /// Working directory for commands.
    pub cwd: Option<PathBuf>,
    /// Hard limit per command.
    pub timeout: Duration,
}

impl Default for AdvisorySandbox {
    fn default() -> Self {
        Self {
            cwd: None,
            timeout: Duration::from_secs(120),
        }
    }
}

impl AdvisorySandbox {
    /// A sandbox with the given working directory.
    #[must_use]
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: Some(cwd.into()),
            timeout: Duration::from_secs(120),
        }
    }

    /// Sets the timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Sandbox for AdvisorySandbox {
    fn enforcement(&self) -> Enforcement {
        Enforcement::Advisory
    }

    fn run(
        &self,
        script: &str,
        policy: &PathPolicy,
        cancel: CancellationToken,
    ) -> BoxFut<Result<ExecOutput, ExecError>> {
        let options = ExecOptions {
            cwd: self.cwd.clone(),
            workspace: None,
            timeout: self.timeout,
            policy: Some(policy.clone()),
            declared_writes: Vec::new(),
            // A test harness that spawns a shell must not hand it the environment the suite was started in.
            clear_environment: true,
            // Nor must it leave the command without the environment any command needs, and what it needs is the same
            // baseline a model-facing tool gets.
            environment: crate::util::launch_environment::resolve(
                &std::env::vars().collect(),
                &std::collections::BTreeMap::new(),
            )
            .values
            .into_iter()
            .collect(),
            confine: policy.confine,
        };
        let script = script.to_owned();
        Box::pin(async move { run_shell(&script, &options, &cancel).await })
    }
}

/// Detects whether the running kernel offers Landlock, and which ABI version.
///
/// Returns `None` when the facility is absent — a kernel built without `CONFIG_SECURITY_LANDLOCK`
/// answers `ENOSYS` to the version probe. This exists so a future kernel backend can decide at
/// startup instead of failing per command, and so a caller can report honestly why it is not
/// confined.
#[must_use]
pub fn landlock_abi() -> Option<u32> {
    crate::sandbox::landlock::abi()
}
