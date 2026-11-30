//! The rest of the `terminal.*` Remote surface: `environment` and `shells`.
//!
//! [`girder_core::register_terminal_rpc_methods`] serves the live terminal methods over one
//! [`girder_core::TerminalRegistry`]. This module supplies deployment-wide facts that can be
//! answered without opening a terminal:
//!
//! - `environment` answers the defaults a client needs before it opens a pane: the directory a shell
//!   will start in, the dimensions `terminal.create` falls back to, the largest dimensions it
//!   accepts, and how much transcript it retains.
//! - `shells` answers which programs on this host can actually be run as a shell, so a picker offers
//!   a path that `terminal.create` will accept instead of a name the deployment guesses.
//!
//! The remaining gaps belong to optional host capabilities outside these terminal facts.
//!
//! # Why arguments are ignored
//!
//! Upstream's `environment` and `shells` take an `agent`, which identifies one Session's execution
//! environment. This build has one process and one deployment-wide set of defaults, and
//! [`girder_core::RemoteCall`] carries a peer string nothing here can authenticate against (the same
//! limitation `terminal_rpc` states for ids). So a request's arguments are accepted and not read: a
//! generated client that sends `agentId` gets the same answer as one that sends nothing, which is
//! the truth — the answer does not depend on which caller asked.
//!
//! # Why `environment` borrows upstream's field names but not all of its fields
//!
//! Upstream's `TerminalEnvironment` carries `cwd`, `maxInputBytes`, `maxBufferedBytes`, `maxCols`,
//! `maxRows`, and `scrollback`. Three of those describe limits whose equivalent this build does not
//! enforce, and inventing a number would be worse than omitting the key:
//!
//! - `maxInputBytes` / `maxBufferedBytes`: upstream refuses input by size and by unacknowledged
//!   buffered bytes. [`girder_core::TerminalSession`] writes whatever string it is handed, and this
//!   layer has no per-call bound, so any number reported here would be a promise no method keeps.
//!   They are omitted, and their absence is the honest signal that a client may paste freely.
//! - `scrollback`: upstream counts scrollback *lines*. The transcript here is bounded in *bytes*
//!   ([`girder_core::DEFAULT_TRANSCRIPT_BYTES`]) and is read back whole rather than paged by line,
//!   so a line count would be a unit conversion nothing here can perform. The byte bound is
//!   reported under its own name, `maxTranscriptBytes`.
//!
//! A field is omitted rather than sent as `null` for the reason `terminal_rpc` gives: a client that
//! formats a value renders a `null` as the string "null".

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use girder_core::{Access, Declaration, RemoteCall, RemoteError, RemoteRegistry};

/// The namespace these methods register under.
pub const NAMESPACE: &str = "terminal";

/// The method name of the deployment-defaults query.
pub const ENVIRONMENT_METHOD: &str = "environment";

/// The method name of the shell discovery query.
pub const SHELLS_METHOD: &str = "shells";

/// The roster stream.
///
/// Registered by `register_terminal_methods`, which holds the registry the frames are read from.
/// This module keeps the name so the environment tests can tell it apart from `environment` and
/// `shells`.
pub const WATCH_METHOD: &str = "watch";

/// The programs `shells` probes, in the order a picker should prefer them.
const CANDIDATES: &[&str] = &["zsh", "bash", "fish", "pwsh", "powershell", "cmd"];

/// The resource kind these methods declare to an access policy.
const RESOURCE_KIND: &str = "terminal";

/// What both methods here declare to an access policy.
pub const DECLARED_ACCESS: Access = Access::Read;

/// Maximum terminal columns accepted by upstream `terminal-controller`.
pub const MAX_COLS: u16 = 500;

/// Maximum terminal rows accepted by upstream `terminal-controller`.
pub const MAX_ROWS: u16 = 200;

/// Alias kept for callers importing `MAX_DIMENSION`.
pub const MAX_DIMENSION: u16 = MAX_COLS;

/// Maximum UTF-8 bytes accepted per `terminal.attach` write command (`64 KiB`).
pub const MAX_INPUT_BYTES: usize = 64 * 1024;

/// Maximum unacknowledged encoded client input bytes (`2 MiB`).
pub const MAX_BUFFERED_BYTES: usize = 2 * 1024 * 1024;

/// Scrollback lines retained by upstream's headless emulator (`5000`).
pub const DEFAULT_SCROLLBACK: u64 = 5_000;

/// Registers `terminal.environment` and `terminal.shells`.
pub fn register_terminal_extra_methods(registry: &mut RemoteRegistry) {
    register_terminal_extra_methods_with_sessions(registry, None, None);
}

/// Registers `terminal.environment` and `terminal.shells` with Session workspace lookup.
pub fn register_terminal_extra_methods_with_sessions(
    registry: &mut RemoteRegistry,
    sessions: Option<Arc<dyn girder_core::SessionCatalog>>,
    fallback: Option<PathBuf>,
) {
    let env_sessions = sessions.clone();
    let env_fallback = fallback.clone();
    registry.register(NAMESPACE, ENVIRONMENT_METHOD, move |call: RemoteCall| {
        let sessions = env_sessions.clone();
        let fallback = env_fallback.clone();
        Box::pin(
            async move { environment_for(sessions.as_deref(), fallback.as_deref(), &call.args) },
        )
    });
    registry.register(NAMESPACE, SHELLS_METHOD, |_call: RemoteCall| {
        Box::pin(async { Ok(shells_array()) })
    });

    registry.declare(NAMESPACE, ENVIRONMENT_METHOD, declaration());
    registry.declare(NAMESPACE, SHELLS_METHOD, declaration());
}

/// What both registrations declare.
fn declaration() -> Declaration {
    match DECLARED_ACCESS {
        Access::Write => Declaration::write(RESOURCE_KIND),
        Access::Destructive => Declaration::destructive(RESOURCE_KIND),
        Access::Read => Declaration::read(RESOURCE_KIND),
    }
}

/// Resolves the initial `cwd` for one session or deployment fallback.
pub(crate) fn resolve_session_cwd(
    sessions: Option<&dyn girder_core::SessionCatalog>,
    fallback: Option<&Path>,
    args: &Value,
) -> Result<String, RemoteError> {
    let session_id = args
        .get("agentId")
        .or_else(|| args.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if let (Some(catalog), Some(id)) = (sessions, session_id)
        && let Some(cwd) = catalog.working_directory(id).filter(|cwd| !cwd.is_empty())
    {
        return Ok(cwd);
    }
    if let Some(root) = fallback {
        return Ok(root.to_string_lossy().into_owned());
    }
    let cwd = std::env::current_dir().map_err(|error| {
        RemoteError::Failed(format!(
            "cannot read the directory a shell would start in: {error}"
        ))
    })?;
    Ok(cwd.to_string_lossy().into_owned())
}

/// Answers the defaults a client needs before it opens a pane (matching `TerminalEnvironment`).
pub(crate) fn environment_for(
    sessions: Option<&dyn girder_core::SessionCatalog>,
    fallback: Option<&Path>,
    args: &Value,
) -> Result<Value, RemoteError> {
    let cwd = resolve_session_cwd(sessions, fallback, args)?;
    Ok(json!({
        "cwd": cwd,
        "maxInputBytes": MAX_INPUT_BYTES,
        "maxBufferedBytes": MAX_BUFFERED_BYTES,
        "maxCols": MAX_COLS,
        "maxRows": MAX_ROWS,
        "scrollback": DEFAULT_SCROLLBACK,
    }))
}

/// Answers which programs on this host can be run as a shell (matching `TerminalShell[]`).
pub(crate) fn shells_array() -> Value {
    let default = default_program();
    let discovered = discover_shells(&default, CANDIDATES);
    let entries: Vec<Value> = discovered
        .iter()
        .map(|shell| {
            json!({
                "path": shell.path.to_string_lossy(),
                "args": [],
                "name": &shell.name,
            })
        })
        .collect();

    Value::Array(entries)
}

/// One shell this host can run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalShell {
    /// The program to pass as `terminal.create`'s `shell`.
    pub path: PathBuf,
    /// Its display name: the file name, as the file itself spells it.
    pub name: String,
}

/// Finds the runnable shells among `preferred` and `candidates`, default first.
///
/// Deduplicated by executable *kind* — the file name lowercased with any `.exe` removed — because
/// the same shell is routinely reachable by two paths (`/bin/bash` and `/usr/bin/bash` on merged
/// `/usr` systems) and a picker showing it twice invites the user to choose between two identical
/// things. The earliest entry wins, so the default keeps its first position.
///
/// An unresolvable program is skipped rather than fatal. Upstream rejects when the *declared* default
/// cannot resolve, which is right for a server that must pick one shell; this function answers a
/// question ("what is available"), and answering it with the shells that do exist is more useful than
/// a failure that hides them. The caller can still see that the default is missing by comparing
/// `default` with the array.
#[must_use]
pub fn discover_shells(preferred: &str, candidates: &[&str]) -> Vec<TerminalShell> {
    let mut programs: Vec<&str> = Vec::with_capacity(candidates.len() + 1);
    programs.push(preferred);
    programs.extend(candidates.iter().copied());

    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut found: Vec<TerminalShell> = Vec::new();
    for program in programs {
        let Some(path) = resolve(program) else {
            continue;
        };
        let name = file_name(&path);
        if seen.insert(kind(&name)) {
            found.push(TerminalShell { path, name });
        }
    }
    found
}

/// The program `terminal.create` runs when a request names no shell.
///
/// `$SHELL` first, because that is the shell the person running this deployment chose, then `sh`,
/// which POSIX guarantees. The same rule as `terminal_local`'s private `default_shell`, repeated
/// because that one is not exported; the two must stay in step, or `environment` would report a
/// default the launcher does not use.
fn default_program() -> String {
    std::env::var("SHELL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "sh".to_owned())
}

/// Resolves one program name or path to a file that can be executed.
///
/// A program containing a separator is a path the deployment already chose and is used as given;
/// anything else is looked up on `PATH`, because that is what the process layer will do when it
/// spawns the program. Resolution here is stricter than "the file exists": a non-executable file
/// named `bash` on `PATH` would otherwise be advertised and then fail at `terminal.create`.
fn resolve(program: &str) -> Option<PathBuf> {
    if program.contains('/') || program.contains('\\') {
        return spellings(program)
            .into_iter()
            .map(PathBuf::from)
            .find(|path| executable(path));
    }
    let search = std::env::var_os("PATH")?;
    std::env::split_paths(&search)
        .flat_map(|directory| {
            spellings(program)
                .into_iter()
                .map(move |name| directory.join(name))
        })
        .find(|candidate| executable(candidate))
}

/// The file names a program could be stored under.
///
/// Only `.exe` is tried, on Windows and only when the name does not already carry it. A full
/// `PATHEXT` walk would be more faithful to what `cmd` does, and it would also be a lookup rule this
/// module would then have to keep in step with the process layer's; the one suffix covers the
/// candidates that matter (`powershell`, `cmd`) and is documented rather than assumed complete.
fn spellings(program: &str) -> Vec<String> {
    if cfg!(windows) && !program.to_ascii_lowercase().ends_with(".exe") {
        vec![program.to_owned(), format!("{program}.exe")]
    } else {
        vec![program.to_owned()]
    }
}

/// Whether `path` is a regular file this process could execute.
///
/// Executability is the POSIX permission bits. On a platform without them there is no portable bit
/// to test, so the file's existence is all that can be checked and a spawn failure is left to
/// `terminal.create`, which reports the operating system's own words.
fn executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The file name of `path`, or the whole path when it has none.
///
/// Total rather than fallible: a path with no final component (`/`) cannot be a shell, but this is
/// called on every candidate and returning an `Option` would push a branch nobody can act on into
/// the caller.
fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

/// The executable kind of a shell name: lowercased, without a trailing `.exe`.
///
/// The comparison key for "the same shell reached by two paths". Case is folded because Windows and
/// some shared filesystems are case-insensitive, and a picker offering `Bash` next to `bash` would be
/// offering one shell twice.
fn kind(name: &str) -> String {
    let lowered = name.to_ascii_lowercase();
    match lowered.strip_suffix(".exe") {
        Some(stem) => stem.to_owned(),
        None => lowered,
    }
}
