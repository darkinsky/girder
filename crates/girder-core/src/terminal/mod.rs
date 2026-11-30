//! Terminal sessions: a shell that survives between calls.
//!
//! A one-shot command is a fresh process with no state: no `cd`, no exported variable, no history. A terminal
//! is the opposite — the working directory and environment persist, so a second command sees what the first
//! did.
//!
//! # Why a terminal is not a job
//!
//! A job runs one command and reports its output. A terminal holds a shell whose *input* is a stream of
//! commands, and whose output is interleaved with prompts and escape sequences a person's terminal would
//! interpret. Treating one as the other would either lose the shell's state or hand a model raw escape codes.
//!
//! # Why the size is part of the session
//!
//! A program that draws a table asks the terminal how wide it is. A session with no declared size gets answers
//! from whatever the host defaults to, which changes between systems and makes output that a test cannot
//! reproduce.
//!
//! # Why the transcript is bounded
//!
//! A terminal that has been open for an hour holds everything ever printed. A caller that read all of it would
//! fill a context window with a scrollback nobody wrote for it, so the retained transcript is bounded and the
//! bound is the caller's.

pub mod attach;
pub mod attach_rpc;
pub mod buffer;
pub mod controller;
pub mod env;
pub mod local;
pub mod meta;
pub mod persist;
#[cfg(unix)]
mod pty_io;
pub mod retain;
pub mod retain_rpc;
pub mod rpc;
pub mod rpc_extra;
pub mod screen_rpc;
pub mod tool;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use crate::core::scope::BoxFut;
use crate::session::retention::Omitted;

/// The dimensions of a terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    /// Columns.
    pub columns: u16,
    /// Rows.
    pub rows: u16,
}

impl Size {
    /// The size a headless session uses.
    ///
    /// 80x24 rather than the host's real size: a session that inherited whatever the launching process had
    /// would produce output a test cannot reproduce, and a program that draws a table would be as wide as
    /// somebody's window happened to be.
    #[must_use]
    pub fn headless() -> Self {
        Self {
            columns: 80,
            rows: 24,
        }
    }

    /// Builds a size.
    ///
    /// # Errors
    ///
    /// Returns `None` for a zero dimension: a terminal with no columns has nothing to print into, and a program
    /// that divided by it would fail in its own way rather than in one place.
    #[must_use]
    pub fn new(columns: u16, rows: u16) -> Option<Self> {
        (columns > 0 && rows > 0).then_some(Self { columns, rows })
    }
}

impl Default for Size {
    fn default() -> Self {
        Self::headless()
    }
}

/// Where a terminal is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// Not started.
    Stopped,
    /// Running.
    Running,
    /// Exited, with the code the shell reported.
    ///
    /// Reached both when a caller closed the session and when [`Session::status`] found a shell that had
    /// exited on its own, which is why it exists at all: a process that died by itself never calls
    /// [`Session::close`].
    Exited {
        /// The exit code, or `None` when it was signalled or the shell cannot report a code.
        code: Option<i32>,
    },
    /// Failed to start.
    Failed {
        /// Why.
        reason: String,
    },
}

impl Status {
    /// Whether the terminal can accept input.
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    /// The wire name.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running => "running",
            Self::Exited { .. } => "exited",
            Self::Failed { .. } => "failed",
        }
    }
}

/// The retained transcript.
///
/// Bounded because a terminal open for an hour holds everything ever printed, and a caller that read all of it
/// would fill a context window with scrollback nobody wrote for it.
#[derive(Debug)]
pub struct Transcript {
    chunks: VecDeque<String>,
    /// Total bytes ever appended, which is also the offset of the next one.
    total: u64,
    /// Bytes dropped from the front.
    dropped: u64,
    max_bytes: usize,
    retained: usize,
}

impl Transcript {
    /// Creates a transcript bounded at `max_bytes`.
    ///
    /// A zero bound is treated as one byte rather than unbounded: a transcript that grew without limit is a
    /// memory leak wearing a configuration option.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            chunks: VecDeque::new(),
            total: 0,
            dropped: 0,
            max_bytes: max_bytes.max(1),
            retained: 0,
        }
    }

    /// Appends one chunk, dropping the head when the bound is exceeded.
    pub fn push(&mut self, chunk: impl Into<String>) {
        let chunk = chunk.into();
        let length = chunk.len();
        self.total = self.total.saturating_add(length as u64);
        self.retained += length;
        self.chunks.push_back(chunk);
        while self.retained > self.max_bytes && self.chunks.len() > 1 {
            if let Some(removed) = self.chunks.pop_front() {
                self.retained -= removed.len();
                self.dropped = self.dropped.saturating_add(removed.len() as u64);
            }
        }
    }

    /// The retained text, in order.
    #[must_use]
    pub fn text(&self) -> String {
        self.chunks.iter().map(String::as_str).collect()
    }

    /// The offset of the next byte appended.
    #[must_use]
    pub fn end_offset(&self) -> u64 {
        self.total
    }

    /// What was dropped.
    #[must_use]
    pub fn omitted(&self) -> Omitted {
        if self.dropped == 0 {
            Omitted::None
        } else {
            Omitted::Exact {
                count: self.dropped,
            }
        }
    }

    /// How many bytes are retained.
    #[must_use]
    pub fn retained_bytes(&self) -> usize {
        self.retained
    }
}

/// Why a terminal operation failed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum TerminalError {
    /// No such session.
    #[error("no terminal `{id}`")]
    Unknown {
        /// The id.
        id: String,
    },

    /// The session is not running.
    #[error("terminal `{id}` is {status}")]
    NotRunning {
        /// The id.
        id: String,
        /// Its state.
        status: &'static str,
    },

    /// The shell could not be started.
    #[error("cannot start terminal `{id}`: {reason}")]
    Spawn {
        /// The id.
        id: String,
        /// Why.
        reason: String,
    },
}

/// How to start a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    /// The id a caller uses.
    pub id: String,
    /// The shell to run, or the host default when absent.
    pub shell: Option<String>,
    /// Where to start it.
    pub cwd: Option<PathBuf>,
    /// Its dimensions.
    pub size: Size,
    /// How much transcript to retain.
    pub max_bytes: usize,
}

/// The default transcript bound.
///
/// 256 KiB: far more than a session's useful scrollback and far below a context window.
pub const DEFAULT_MAX_BYTES: usize = 256 * 1024;

impl Launch {
    /// Builds a launch request.
    ///
    /// # Errors
    ///
    /// Returns `None` for a blank id: an unnamed session cannot be addressed.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Option<Self> {
        let id = id.into();
        if id.trim().is_empty() {
            return None;
        }
        Some(Self {
            id,
            shell: None,
            cwd: None,
            size: Size::headless(),
            max_bytes: DEFAULT_MAX_BYTES,
        })
    }

    /// Runs a specific shell.
    #[must_use]
    pub fn with_shell(mut self, shell: impl Into<String>) -> Self {
        self.shell = Some(shell.into());
        self
    }

    /// Starts in a directory.
    #[must_use]
    pub fn in_directory(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Sets the dimensions.
    #[must_use]
    pub fn with_size(mut self, size: Size) -> Self {
        self.size = size;
        self
    }

    /// Sets the transcript bound.
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }
}

/// A running terminal.
///
/// The transport behind it writes to a process and reads what it printed. Separated so the session bookkeeping
/// — status, transcript, identification — is the same over a local process and a remote one.
pub trait Shell: Send + Sync {
    /// Writes a command or keystrokes.
    fn write(&self, input: &str) -> BoxFut<Result<(), TerminalError>>;

    /// Reads what is available, waiting no longer than `wait`.
    fn read(&self, wait: std::time::Duration) -> BoxFut<Result<Option<String>, TerminalError>>;

    /// Ends the session.
    fn close(&self) -> BoxFut<Result<(), TerminalError>>;

    /// Whether the process behind this shell is still running.
    ///
    /// A shell that exited on its own is not something [`Shell::close`] can report, because nobody called
    /// it. Without this the session's status would stay [`Status::Running`] after the process died, and a
    /// reader would be told a terminal is available when it is not.
    ///
    /// Synchronous on purpose: the question is a local observation of a handle the shell already holds, and
    /// a future here would let a status read block a turn on a probe that is meant to be cheap.
    ///
    /// Optional so a shell written against the earlier trait still compiles. The default reports `true`,
    /// which is the answer that changes nothing: a shell that cannot say whether it is alive keeps the
    /// behaviour it had before this method existed, and only a shell that overrides it gains detection.
    fn is_alive(&self) -> bool {
        // A shell that cannot observe its process is assumed live: assuming dead would fail every session
        // the moment this method was added, which is a worse answer than never noticing an exit.
        true
    }

    /// The code the process exited with, once it is gone.
    ///
    /// `Some(0)` is a clean exit and `Some(code)` a failure; `None` means either the shell is still
    /// running or the transport cannot see a code (a signalled process, a remote session that dropped).
    /// Callers must not read `None` as success.
    ///
    /// Optional for the same reason as [`Shell::is_alive`]: the default reports no code, which renders as
    /// [`Status::Exited`] with `code: None` rather than as a fabricated zero.
    fn exit_code(&self) -> Option<i32> {
        None
    }

    /// Changes the terminal's window size.
    ///
    /// The default accepts the size and does nothing else, so a shell that has no terminal device
    /// still lets the session record what the client asked for. A local pty overrides this and
    /// applies the size to the device.
    fn resize(&self, columns: u16, rows: u16) -> BoxFut<Result<(), TerminalError>> {
        let _ = (columns, rows);
        Box::pin(async { Ok(()) })
    }
}

/// Launch-time shell identity displayed in `WebTerminalInfo.shell`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellMetadata {
    /// Executable path.
    pub path: String,
    /// Launch arguments.
    pub args: Vec<String>,
    /// Display name.
    pub name: String,
}

impl Default for ShellMetadata {
    fn default() -> Self {
        let program = std::env::var("SHELL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        let name = std::path::Path::new(&program)
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("sh")
            .to_owned();
        Self {
            path: program,
            args: Vec::new(),
            name,
        }
    }
}

/// One managed terminal.
pub struct Session {
    id: String,
    owner_session_id: std::sync::Mutex<Option<String>>,
    shell: Arc<dyn Shell>,
    status: std::sync::Mutex<Status>,
    transcript: std::sync::Mutex<Transcript>,
    size: std::sync::Mutex<Size>,
    /// What a person called this terminal.
    ///
    /// `None` until it is renamed, which is what a client shows as "Terminal 3" from the id rather
    /// than as an empty label. Upstream's `rename` sets it on the live terminal and broadcasts the
    /// change; here it is a plain field because a session's state has no watchers of its own.
    title: std::sync::Mutex<Option<String>>,
    shell_meta: std::sync::Mutex<ShellMetadata>,
    cwd: std::sync::Mutex<String>,
    origin: std::sync::Mutex<String>,
    control: std::sync::Mutex<String>,
    sandbox_mode: std::sync::Mutex<Option<String>>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("status", &self.status())
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

impl Session {
    /// Creates a session around a shell.
    #[must_use]
    pub fn new(id: impl Into<String>, shell: Arc<dyn Shell>, size: Size, max_bytes: usize) -> Self {
        let default_cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".to_owned());
        Self {
            id: id.into(),
            owner_session_id: std::sync::Mutex::new(None),
            shell,
            status: std::sync::Mutex::new(Status::Running),
            transcript: std::sync::Mutex::new(Transcript::new(max_bytes)),
            size: std::sync::Mutex::new(size),
            title: std::sync::Mutex::new(None),
            shell_meta: std::sync::Mutex::new(ShellMetadata::default()),
            cwd: std::sync::Mutex::new(default_cwd),
            origin: std::sync::Mutex::new("user".to_owned()),
            control: std::sync::Mutex::new("user".to_owned()),
            sandbox_mode: std::sync::Mutex::new(None),
        }
    }

    /// Records launch-time metadata (`shell`, `cwd`, `origin`, `control`, `sandboxMode`).
    pub fn set_launch_metadata(
        &self,
        shell_meta: ShellMetadata,
        cwd: impl Into<String>,
        origin: impl Into<String>,
        control: impl Into<String>,
        sandbox_mode: Option<String>,
    ) {
        if let Ok(mut guard) = self.shell_meta.lock() {
            *guard = shell_meta;
        }
        if let Ok(mut guard) = self.cwd.lock() {
            *guard = cwd.into();
        }
        if let Ok(mut guard) = self.origin.lock() {
            *guard = origin.into();
        }
        if let Ok(mut guard) = self.control.lock() {
            *guard = control.into();
        }
        if let Ok(mut guard) = self.sandbox_mode.lock() {
            *guard = sandbox_mode;
        }
    }

    /// Launch-time shell identity.
    #[must_use]
    pub fn shell_metadata(&self) -> ShellMetadata {
        self.shell_meta
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// Initial working directory recorded at creation.
    #[must_use]
    pub fn cwd(&self) -> String {
        self.cwd
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| "/".to_owned())
    }

    /// Party that opened the terminal (`"user"` or `"agent"`).
    #[must_use]
    pub fn origin(&self) -> String {
        self.origin
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| "user".to_owned())
    }

    /// Input owner (`"user"` or `"agent"`).
    #[must_use]
    pub fn control(&self) -> String {
        self.control
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| "user".to_owned())
    }

    /// Updates the input owner (`"user"` or `"agent"`).
    pub fn set_control(&self, control: &str) {
        if let Ok(mut guard) = self.control.lock() {
            *guard = control.to_owned();
        }
    }

    /// Optional sandbox mode for agent-opened terminals.
    #[must_use]
    pub fn sandbox_mode(&self) -> Option<String> {
        self.sandbox_mode
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
    }

    /// Names this terminal, or clears the name.
    ///
    /// Upstream's `rename`, whose validation is the caller's: `terminalTitle` in the controller trims
    /// and refuses a blank or over-long title, and this stores what it is given. A blank title is
    /// stored as `None` rather than `Some("")`, because a client that read an empty string would
    /// render a nameless terminal as one whose name was erased.
    pub fn rename(&self, title: Option<&str>) {
        let trimmed = title.map(str::trim).filter(|title| !title.is_empty());
        if let Ok(mut held) = self.title.lock() {
            *held = trimmed.map(str::to_owned);
        }
    }

    /// What a person called this terminal, when they named it.
    #[must_use]
    pub fn title(&self) -> Option<String> {
        self.title.lock().ok().and_then(|held| held.clone())
    }

    /// Its id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Associates this terminal with the Session that created it.
    ///
    /// The owner is optional for callers that use the lower-level registry directly. Remote
    /// `terminal.create` calls always set it when a `sessionId` is supplied, allowing roster
    /// streams to isolate one Session's terminals.
    pub fn set_owner_session_id(&self, session_id: Option<&str>) {
        if let Ok(mut owner) = self.owner_session_id.lock() {
            *owner = session_id.map(str::to_owned);
        }
    }

    /// The owning Session, when this terminal was created through a Session-scoped API.
    #[must_use]
    pub fn owner_session_id(&self) -> Option<String> {
        self.owner_session_id
            .lock()
            .ok()
            .and_then(|owner| owner.clone())
    }

    /// Its dimensions.
    #[must_use]
    pub fn size(&self) -> Size {
        self.size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Applies a new window size and remembers it when the shell accepts it.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalError::NotRunning`] when the shell has exited, or whatever [`Shell::resize`]
    /// reports when the device rejects the size. A rejected size leaves the remembered dimensions
    /// unchanged.
    pub async fn resize(&self, size: Size) -> Result<(), TerminalError> {
        let status = self.status();
        if !status.is_running() {
            return Err(TerminalError::NotRunning {
                id: self.id.clone(),
                status: status.as_str(),
            });
        }
        self.shell.resize(size.columns, size.rows).await?;
        *self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = size;
        Ok(())
    }

    /// Its state.
    ///
    /// This is an observation, not a stored fact: when the shell has exited on its own since the last
    /// call, the status is advanced to [`Status::Exited`] before it is returned. A shell that died without
    /// anyone calling [`Session::close`] would otherwise read as [`Status::Running`] forever, and a caller
    /// would be told a terminal is available when the process behind it is gone.
    #[must_use]
    pub fn status(&self) -> Status {
        self.observe()
    }

    /// Brings the recorded status in line with the shell, and returns it.
    ///
    /// The correction happens here rather than in a background watcher because a watcher would need a task
    /// and a shutdown path per session, while the stale state only matters at the moment somebody asks. The
    /// lock is held across [`Shell::is_alive`] so two concurrent observations cannot both decide to
    /// transition; the probe is a local read of a process handle, not a round trip.
    fn observe(&self) -> Status {
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Only `Running` can be corrected. A session that is already `Stopped` or `Failed` was ended by a
        // caller, and rewriting that to `Exited` would claim the process died on its own when it did not.
        if status.is_running() && !self.shell.is_alive() {
            *status = Status::Exited {
                code: self.shell.exit_code(),
            };
        }
        status.clone()
    }

    /// Sends input.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalError::NotRunning`] when the shell has exited.
    pub async fn send(&self, input: &str) -> Result<(), TerminalError> {
        let status = self.status();
        if !status.is_running() {
            return Err(TerminalError::NotRunning {
                id: self.id.clone(),
                status: status.as_str(),
            });
        }
        self.shell.write(input).await
    }

    /// Reads what the shell printed, recording it in the transcript.
    ///
    /// Returns `None` when nothing arrived before the wait expired, which is the normal answer for a shell
    /// sitting at a prompt.
    ///
    /// # Errors
    ///
    /// Returns whatever the shell reports.
    pub async fn read(&self, wait: std::time::Duration) -> Result<Option<String>, TerminalError> {
        let chunk = self.shell.read(wait).await?;
        if let Some(chunk) = &chunk {
            self.transcript
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(chunk.clone());
        }
        Ok(chunk)
    }

    /// The retained transcript.
    #[must_use]
    pub fn transcript(&self) -> String {
        self.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .text()
    }

    /// What the transcript dropped.
    #[must_use]
    pub fn omitted(&self) -> Omitted {
        self.transcript
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .omitted()
    }

    /// Ends the session.
    ///
    /// A session whose shell was already seen to exit on its own keeps [`Status::Exited`] and its code:
    /// closing a process that is already gone does not change how it ended, and reporting `stopped` would
    /// throw away the one fact a caller can use to tell a clean exit from a crashed one.
    ///
    /// # Errors
    ///
    /// Returns whatever the shell reports.
    pub async fn close(&self) -> Result<(), TerminalError> {
        let result = self.shell.close().await;
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !matches!(*status, Status::Exited { .. }) {
            *status = if result.is_ok() {
                Status::Stopped
            } else {
                Status::Failed {
                    reason: result
                        .as_ref()
                        .err()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                }
            };
        }
        drop(status);
        result
    }
}

/// The terminals this deployment holds.
#[derive(Default)]
pub struct Registry {
    sessions: std::sync::Mutex<std::collections::BTreeMap<String, Arc<Session>>>,
    changed: tokio::sync::Notify,
}

impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registry")
            .field("sessions", &self.ids())
            .finish()
    }
}

impl Registry {
    /// Creates an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a running session.
    ///
    /// # Errors
    ///
    /// Returns the id when it is taken: two sessions under one id would make a read go to the wrong shell.
    pub fn add(&self, session: Arc<Session>) -> Result<(), String> {
        let id = session.id().to_owned();
        let mut sessions = self.lock();
        if sessions.contains_key(&id) {
            return Err(id);
        }
        sessions.insert(id, session);
        drop(sessions);
        self.changed.notify_waiters();
        Ok(())
    }

    /// Wakes every `terminal.watch` stream.
    ///
    /// `add` and `remove` already do this. A change that keeps the same id, such as a rename, has
    /// to say so itself.
    pub fn poke(&self) {
        self.changed.notify_waiters();
    }

    /// Resolves when [`Self::poke`], [`Self::add`], or [`Self::remove`] runs.
    pub fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// One session.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        self.lock().get(id).cloned()
    }

    /// Every id, sorted.
    #[must_use]
    pub fn ids(&self) -> Vec<String> {
        self.lock().keys().cloned().collect()
    }

    /// The sessions still running.
    #[must_use]
    pub fn running(&self) -> Vec<String> {
        self.lock()
            .values()
            .filter(|session| session.status().is_running())
            .map(|session| session.id().to_owned())
            .collect()
    }

    /// Removes a session, closing it first.
    ///
    /// A session removed without being closed would leave a process with nothing left that could stop it.
    ///
    /// # Errors
    ///
    /// Returns [`TerminalError::Unknown`] for an unknown id, and whatever the shell reports on close.
    pub async fn remove(&self, id: &str) -> Result<(), TerminalError> {
        let session = self
            .lock()
            .remove(id)
            .ok_or_else(|| TerminalError::Unknown { id: id.to_owned() })?;
        self.changed.notify_waiters();
        session.close().await
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, std::collections::BTreeMap<String, Arc<Session>>> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
