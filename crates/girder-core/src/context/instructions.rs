//! Workspace instruction files: discovery, rendering, digest, and durable baseline identity.
//!
//! Upstream `packages/context/agent-instructions`. `dsh-base` mounts this by default: the first
//! request of a session carries one durable user-role baseline, and a later `read`/`write`/`edit`
//! refreshes nested, changed, or removed files.
//!
//! # Discovery
//!
//! User-global files come first: `$DSH_HOME/AGENTS.md` (Girder alias `$GIRDER_HOME` /
//! `~/.girder` when the upstream name is unset), then `$DSH_AGENTS_HOME/AGENTS.md` (alias
//! `$GIRDER_AGENTS_HOME` / `~/.agents`). The project chain walks from the project root marked by
//! `.git` down to the session cwd, loading `AGENTS.md`, `CLAUDE.md`, `AGENTS.local.md`, and
//! `CLAUDE.local.md` in each directory. A permission or I/O failure while probing a root marker
//! fails closed: discovery does not pick an ancestor project.
//!
//! # Budget
//!
//! `maxBytes` (default 65536) caps the user-global chain and the project chain separately. A
//! non-positive budget disables loading. Rendered text is framed in `<system-reminder>` with
//! `Instructions from:` headings; a literal `</system-reminder>` in file content is escaped.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::core::scope::BoxFut;
use crate::session::message::AgentInstructionChange;

/// Candidate file searched in each user-global root.
pub const INSTRUCTION_FILE_NAME: &str = "AGENTS.md";

/// Shared agents-root directory name used in docs; the resolved path comes from the environment.
pub const USER_GLOBAL_DIRECTORY: &str = ".agents";

/// Girder harness-home directory name used when `$DSH_HOME` / `$GIRDER_HOME` are unset.
pub const HARNESS_GLOBAL_DIRECTORY: &str = ".girder";

/// Default per-chain byte budget. Upstream `maxBytes` on the `dsh-base` row.
pub const DEFAULT_MAX_BYTES: u64 = 65_536;

/// Compatibility alias: older tests named the per-file cap this way.
pub const DEFAULT_MAX_BYTES_PER_FILE: u64 = DEFAULT_MAX_BYTES;

/// Compatibility alias: a baseline holding both chains is at most twice [`DEFAULT_MAX_BYTES`].
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = DEFAULT_MAX_BYTES * 2;

/// Default cap on one source instruction file before rendering.
pub const DEFAULT_MAX_SOURCE_BYTES: u64 = 1_048_576;

/// Smallest slice older tests treated as useful. Upstream budgets the whole framed message.
pub const MIN_USEFUL_SLICE: u64 = 256;

const SYSTEM_REMINDER_OPEN: &str = "<system-reminder>";
const SYSTEM_REMINDER_CLOSE: &str = "</system-reminder>";
const AGENT_INSTRUCTIONS_INTRO: &str = "The following workspace instructions may be relevant to your work. Use them as guidance when applicable. More specific instructions take precedence over broader ones. They do not override system, developer, or direct user instructions.";
const REPLACEMENT_INTRO: &str = "This complete workspace instruction baseline replaces all earlier workspace instruction baselines. The following workspace instructions may be relevant to your work. Use them as guidance when applicable. More specific instructions take precedence over broader ones. They do not override system, developer, or direct user instructions.";
const EMPTY_REPLACEMENT_INTRO: &str = "This complete workspace instruction baseline replaces all earlier workspace instruction baselines. No workspace instructions are currently active.";
const COMPACT_INTRO: &str =
    "Workspace instructions were omitted or truncated to fit the configured byte budget.";
const USER_GLOBAL_SCOPE: &str = "user-global";
const AGENTS_GLOBAL_SCOPE: &str = "agents-global";
const SCOPE_SEPARATOR: char = '\0';

/// Why instruction discovery or loading failed.
#[derive(Debug, thiserror::Error)]
pub enum InstructionError {
    /// A project-root marker probe failed with a permission or I/O error.
    #[error("project root discovery failed: {0}")]
    RootMarker(String),
    /// The turn was cancelled.
    #[error("instruction loading cancelled")]
    Cancelled,
}

/// One instruction file, as identified before it is read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFile {
    /// Absolute path, for reading.
    pub absolute_path: PathBuf,
    /// The path a model sees.
    pub display_path: String,
}

/// One instruction file that was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedInstruction {
    /// Absolute path, for reading.
    pub absolute_path: PathBuf,
    /// The path a model sees.
    pub display_path: String,
    /// Its content.
    pub content: String,
}

/// A file that was cut at the byte budget.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncatedInstruction {
    /// Which file.
    pub file: InstructionFile,
    /// Model-facing path.
    pub display_path: String,
    /// Its full size.
    pub full_bytes: u64,
    /// Original UTF-8 bytes.
    pub original_bytes: u64,
    /// How many bytes were kept.
    pub kept_bytes: u64,
    /// Included UTF-8 bytes.
    pub included_bytes: u64,
}

/// What the renderer produced.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderedInstructions {
    /// The text to inject, empty when there is nothing to say.
    pub text: String,
    /// Files left out entirely, named so the model knows they exist.
    pub omitted: Vec<InstructionFile>,
    /// Files included but cut.
    pub truncated: Vec<TruncatedInstruction>,
}

impl RenderedInstructions {
    /// Whether there is anything to inject.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// How discovery and rendering are bounded.
#[derive(Clone, Debug)]
pub struct InstructionLimits {
    /// Per-chain byte budget. Non-positive disables loading.
    pub max_bytes: i64,
    /// Compatibility: older tests set a per-file cap; rendering uses [`Self::max_bytes`].
    pub max_bytes_per_file: u64,
    /// Compatibility: older tests set a total cap; rendering uses [`Self::max_bytes`].
    pub max_total_bytes: u64,
    /// Cap on one source file.
    pub max_source_bytes: u64,
    /// Whether to search the global directories.
    pub include_global: bool,
    /// Directory names that mark the project root.
    pub project_root_markers: Vec<String>,
    /// Base candidate file names.
    pub instruction_file_candidates: Vec<String>,
    /// Local overlay candidate file names.
    pub local_instruction_file_candidates: Vec<String>,
}

impl Default for InstructionLimits {
    fn default() -> Self {
        Self {
            max_bytes: i64::try_from(DEFAULT_MAX_BYTES).unwrap_or(65_536),
            max_bytes_per_file: DEFAULT_MAX_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
            include_global: true,
            project_root_markers: vec![".git".to_owned()],
            instruction_file_candidates: vec!["AGENTS.md".to_owned(), "CLAUDE.md".to_owned()],
            local_instruction_file_candidates: vec![
                "AGENTS.local.md".to_owned(),
                "CLAUDE.local.md".to_owned(),
            ],
        }
    }
}

impl InstructionLimits {
    /// Effective per-chain budget. Older tests that only set `max_total_bytes` still bound rendering.
    #[must_use]
    pub fn budget(&self) -> i64 {
        if self.max_bytes != i64::try_from(DEFAULT_MAX_BYTES).unwrap_or(65_536) {
            return self.max_bytes;
        }
        if self.max_total_bytes != DEFAULT_MAX_TOTAL_BYTES {
            return i64::try_from(self.max_total_bytes).unwrap_or(i64::MAX);
        }
        if self.max_bytes_per_file != DEFAULT_MAX_BYTES {
            return i64::try_from(self.max_bytes_per_file).unwrap_or(i64::MAX);
        }
        self.max_bytes
    }

    /// Whether loading is disabled.
    #[must_use]
    pub fn disabled(&self) -> bool {
        self.budget() <= 0
    }
}

/// Resolved harness and agents homes plus display labels.
#[derive(Clone, Debug)]
pub struct ResolvedHomes {
    /// Absolute harness home.
    pub dsh_home: PathBuf,
    /// Absolute shared agents root.
    pub agents_home: PathBuf,
    /// Model-facing harness-home label.
    pub dsh_display: String,
    /// Model-facing agents-root label.
    pub agents_display: String,
}

/// Resolves instruction homes from the process environment.
///
/// Prefers `$DSH_HOME` then `$GIRDER_HOME` then `~/.dsh` then `~/.girder`. Agents root prefers
/// `$DSH_AGENTS_HOME` then `$GIRDER_AGENTS_HOME` then `~/.agents`.
#[must_use]
pub fn resolve_homes() -> ResolvedHomes {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let dsh_home = env_path("DSH_HOME")
        .or_else(|| env_path("GIRDER_HOME"))
        .or_else(|| home.as_ref().map(|h| h.join(".dsh")))
        .or_else(|| home.as_ref().map(|h| h.join(".girder")))
        .unwrap_or_else(|| PathBuf::from(".dsh"));
    let agents_home = env_path("DSH_AGENTS_HOME")
        .or_else(|| env_path("GIRDER_AGENTS_HOME"))
        .or_else(|| home.as_ref().map(|h| h.join(".agents")))
        .unwrap_or_else(|| PathBuf::from(".agents"));
    let dsh_display = display_home(&dsh_home, home.as_deref(), "~/.dsh", "$DSH_HOME");
    let agents_display = display_home(
        &agents_home,
        home.as_deref(),
        "~/.agents",
        "$DSH_AGENTS_HOME",
    );
    ResolvedHomes {
        dsh_home,
        agents_home,
        dsh_display,
        agents_display,
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn display_home(
    path: &Path,
    home: Option<&Path>,
    default_display: &str,
    env_display: &str,
) -> String {
    if let Some(home) = home {
        if path == home.join(".dsh") || path == home.join(".girder") {
            return default_display.to_owned();
        }
        if path == home.join(".agents") {
            return "~/.agents".to_owned();
        }
    }
    if path.as_os_str() == default_display.trim_start_matches("~/") {
        return default_display.to_owned();
    }
    let _ = env_display;
    path.display().to_string()
}

/// SHA-1 hex digest of instruction content. Upstream `instructionContentSha1`.
#[must_use]
pub fn digest(content: &str) -> String {
    hex_sha1(content.as_bytes())
}

/// SHA-1 of trimmed content, used for per-group duplicate suppression.
#[must_use]
pub fn trimmed_digest(content: &str) -> String {
    hex_sha1(content.trim().as_bytes())
}

fn hex_sha1(bytes: &[u8]) -> String {
    crate::host::webserver::sha1(bytes)
        .iter()
        .fold(String::with_capacity(40), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// Baseline identity used to validate a resumed session. Upstream `workspaceBaselineIdentity`.
#[must_use]
pub fn baseline_identity(limits: &InstructionLimits, cwd: &Path, project_root: &Path) -> String {
    let relative = pathdiff(cwd, project_root);
    serde_json::json!({
        "projectRoot": relative,
        "projectRootMarkers": limits.project_root_markers,
        "maxBytes": limits.budget(),
        "maxSourceBytes": limits.max_source_bytes,
        "instructionFileCandidates": limits.instruction_file_candidates,
        "localInstructionFileCandidates": limits.local_instruction_file_candidates,
    })
    .to_string()
}

fn pathdiff(cwd: &Path, root: &Path) -> String {
    pathdiff_relative(cwd, root).unwrap_or_else(|| root.display().to_string())
}

fn pathdiff_relative(from: &Path, to: &Path) -> Option<String> {
    let from = world_realpath(from);
    let to = world_realpath(to);
    let mut from_parts = from.components();
    let mut to_parts = to.components();
    loop {
        match (from_parts.clone().next(), to_parts.clone().next()) {
            (Some(a), Some(b)) if a == b => {
                from_parts.next();
                to_parts.next();
            }
            _ => break,
        }
    }
    let mut ups = 0usize;
    for _ in from_parts {
        ups += 1;
    }
    let mut parts: Vec<String> = (0..ups).map(|_| "..".to_owned()).collect();
    for component in to_parts {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    if parts.is_empty() {
        Some(String::new())
    } else {
        Some(parts.join("/"))
    }
}

/// Walks upward to the first directory containing a configured root marker.
///
/// Climbing continues only when a marker is confirmed absent. A permission or I/O failure stops
/// discovery and returns the error instead of selecting an ancestor project.
///
/// # Errors
///
/// [`InstructionError::RootMarker`] when a marker probe is unavailable.
pub fn find_project_root(cwd: &Path, markers: &[String]) -> Result<PathBuf, InstructionError> {
    if crate::e2b::host::sandbox_instruction_path(cwd) {
        let cwd = cwd.to_path_buf();
        let markers = markers.to_vec();
        return crate::e2b::host::block_on(
            async move { find_project_root_async(&cwd, &markers).await },
        );
    }
    find_project_root_host(cwd, markers)
}

/// Project-root walk against the execution world.
pub async fn find_project_root_async(
    cwd: &Path,
    markers: &[String],
) -> Result<PathBuf, InstructionError> {
    if !crate::e2b::host::sandbox_instruction_path(cwd) {
        return find_project_root_host(cwd, markers);
    }
    let Some(world) = crate::e2b::host::current_world().await else {
        return Ok(cwd.to_path_buf());
    };
    let mut current = match world
        .mount
        .fs
        .resolve_target(&cwd.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(crate::e2b::E2BFileSystem::process_path(&target)),
        Err(_) => cwd.to_path_buf(),
    };
    loop {
        for marker in markers {
            let candidate = current.join(marker);
            match world
                .mount
                .fs
                .lstat(&candidate.to_string_lossy(), None)
                .await
            {
                Ok(Some(_)) => return Ok(current),
                Ok(None) => {}
                Err(error) => {
                    return Err(InstructionError::RootMarker(error.to_string()));
                }
            }
        }
        let Some(parent) = current.parent() else {
            return Ok(cwd.to_path_buf());
        };
        if parent == current {
            return Ok(cwd.to_path_buf());
        }
        current = parent.to_path_buf();
    }
}

fn find_project_root_host(cwd: &Path, markers: &[String]) -> Result<PathBuf, InstructionError> {
    let mut current = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    loop {
        for marker in markers {
            match std::fs::metadata(current.join(marker)) {
                Ok(_) => return Ok(current),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => {}
                Err(error) => {
                    return Err(InstructionError::RootMarker(error.to_string()));
                }
            }
        }
        let Some(parent) = current.parent() else {
            return Ok(cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()));
        };
        if parent == current {
            return Ok(cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf()));
        }
        current = parent.to_path_buf();
    }
}

fn world_realpath(path: &Path) -> PathBuf {
    if crate::e2b::host::sandbox_instruction_path(path) {
        let spelled = path.to_string_lossy().into_owned();
        return PathBuf::from(crate::e2b::host::block_on(async move {
            crate::e2b::host::sandbox_canonical(&spelled).await
        }));
    }
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn ancestor_chain(root: &Path, cwd: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = world_realpath(cwd);
    let resolved_root = world_realpath(root);
    while current != resolved_root {
        chain.push(current.clone());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent.to_path_buf();
    }
    chain.push(resolved_root);
    chain.reverse();
    chain
}

/// Descendant directories crossed between a cwd and a touched file.
#[must_use]
pub fn descendant_dirs_between(root: &Path, touched: &Path) -> Vec<PathBuf> {
    let resolved_root = world_realpath(root);
    let target = if touched.is_absolute() {
        world_realpath(touched)
    } else {
        resolved_root.join(touched)
    };
    let target_dir = target.parent().unwrap_or(&target).to_path_buf();
    let target_dir = world_realpath(&target_dir);
    let Ok(relative) = target_dir.strip_prefix(&resolved_root) else {
        return Vec::new();
    };
    if relative.as_os_str().is_empty() {
        return Vec::new();
    }
    ancestor_chain(&resolved_root, &target_dir)
        .into_iter()
        .skip(1)
        .collect()
}

fn relative_display(root: &Path, path: &Path) -> String {
    let relative = path
        .strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string());
    escape_project_display_path(&relative)
}

fn escape_project_display_path(relative: &str) -> String {
    let first = relative.split(['/', '\\']).next().unwrap_or(relative);
    if first == USER_GLOBAL_SCOPE || first == AGENTS_GLOBAL_SCOPE {
        format!("./{relative}")
    } else {
        relative.to_owned()
    }
}

fn probe_file(path: &Path) -> Result<bool, InstructionError> {
    if crate::e2b::host::sandbox_instruction_path(path) {
        let path = path.to_path_buf();
        return crate::e2b::host::block_on(async move { probe_file_async(&path).await });
    }
    probe_file_host(path)
}

async fn probe_file_async(path: &Path) -> Result<bool, InstructionError> {
    if !crate::e2b::host::sandbox_instruction_path(path) {
        return probe_file_host(path);
    }
    let Some(world) = crate::e2b::host::current_world().await else {
        return Ok(false);
    };
    match world.mount.fs.lstat(&path.to_string_lossy(), None).await {
        Ok(Some(info)) => Ok(info.file_type == crate::fs::FsType::File),
        Ok(None) => Ok(false),
        Err(_) => Ok(false),
    }
}

/// Reads one instruction file from the execution world.
pub async fn read_instruction_bytes(path: &Path, max_bytes: u64) -> Option<String> {
    read_instruction_source(path, max_bytes).await
}

async fn read_instruction_source(path: &Path, max_bytes: u64) -> Option<String> {
    if crate::e2b::host::sandbox_instruction_path(path) {
        let listed = crate::e2b::host::current_world()
            .await?
            .mount
            .fs
            .lstat(&path.to_string_lossy(), None)
            .await
            .ok()
            .flatten()?;
        if listed.file_type != crate::fs::FsType::File || listed.size > max_bytes {
            return None;
        }
        return crate::e2b::host::sandbox_read_to_string(&path.to_string_lossy())
            .await
            .ok();
    }
    let meta = tokio::fs::metadata(path).await.ok()?;
    if meta.len() > max_bytes {
        return None;
    }
    tokio::fs::read_to_string(path).await.ok()
}

fn probe_file_host(path: &Path) -> Result<bool, InstructionError> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => Ok(false),
        Err(_) => Ok(false),
    }
}

/// Finds instruction files governing `cwd`, nearest last.
///
/// Compatibility wrapper: I/O failures during root discovery yield an empty list rather than
/// panicking. Production loading uses [`discover_checked`].
#[must_use]
pub fn discover(
    cwd: &Path,
    home: Option<&Path>,
    limits: &InstructionLimits,
) -> Vec<InstructionFile> {
    discover_checked(cwd, home, limits).unwrap_or_default()
}

/// Discovers instruction candidates, failing closed on a root-marker I/O error.
///
/// # Errors
///
/// [`InstructionError::RootMarker`] when project-root discovery cannot probe a marker.
pub fn discover_checked(
    cwd: &Path,
    home: Option<&Path>,
    limits: &InstructionLimits,
) -> Result<Vec<InstructionFile>, InstructionError> {
    if limits.disabled() {
        return Ok(Vec::new());
    }
    let homes = resolve_homes();
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |file: InstructionFile| {
        if seen.insert(file.absolute_path.clone()) {
            found.push(file);
        }
    };

    if limits.include_global {
        let dsh = home
            .map(|h| h.join(".dsh"))
            .filter(|p| p.join(INSTRUCTION_FILE_NAME).is_file())
            .or_else(|| {
                home.map(|h| h.join(".girder"))
                    .filter(|p| p.join(INSTRUCTION_FILE_NAME).is_file())
            })
            .unwrap_or_else(|| homes.dsh_home.clone());
        let agents = home
            .map(|h| h.join(".agents"))
            .unwrap_or_else(|| homes.agents_home.clone());
        for (root, display) in [
            (dsh, homes.dsh_display.clone()),
            (agents, homes.agents_display.clone()),
        ] {
            let candidate = root.join(INSTRUCTION_FILE_NAME);
            if probe_file(&candidate)? {
                add(InstructionFile {
                    display_path: format!("{display}/{INSTRUCTION_FILE_NAME}"),
                    absolute_path: candidate,
                });
            }
        }
    }

    let project_root = find_project_root(cwd, &limits.project_root_markers)?;
    for directory in ancestor_chain(&project_root, cwd) {
        for candidates in [
            &limits.instruction_file_candidates,
            &limits.local_instruction_file_candidates,
        ] {
            for name in candidates {
                if name.is_empty()
                    || name.contains('/')
                    || name.contains('\\')
                    || name == "."
                    || name == ".."
                {
                    continue;
                }
                let candidate = directory.join(name);
                if probe_file(&candidate)? {
                    add(InstructionFile {
                        display_path: relative_display(&project_root, &candidate),
                        absolute_path: candidate,
                    });
                }
            }
        }
    }
    Ok(found)
}

/// Discovers instruction candidates in specific directories under `project_root`.
///
/// Used after a `read`/`write`/`edit` so nested files below the session cwd enter the refresh
/// batch. Upstream `descendantDirsBetween` plus the same per-directory candidate lists.
#[must_use]
pub fn discover_in_directories(
    directories: &[PathBuf],
    project_root: &Path,
    limits: &InstructionLimits,
) -> Vec<InstructionFile> {
    if limits.disabled() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for directory in directories {
        for candidates in [
            &limits.instruction_file_candidates,
            &limits.local_instruction_file_candidates,
        ] {
            for name in candidates {
                if name.is_empty()
                    || name.contains('/')
                    || name.contains('\\')
                    || name == "."
                    || name == ".."
                {
                    continue;
                }
                let candidate = directory.join(name);
                if probe_file(&candidate).unwrap_or(false) && seen.insert(candidate.clone()) {
                    found.push(InstructionFile {
                        display_path: relative_display(project_root, &candidate),
                        absolute_path: candidate,
                    });
                }
            }
        }
    }
    found
}

fn byte_length(value: &str) -> usize {
    value.len()
}

fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let mut end = max_bytes.min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

fn escape_frame(body: &str) -> String {
    body.replace(SYSTEM_REMINDER_CLOSE, "<\\/system-reminder>")
}

fn section_text(file: &LoadedInstruction) -> String {
    format!(
        "Instructions from: {}\n\n{}",
        file.display_path, file.content
    )
}

fn scope_for_display_path(display_path: &str, homes: &ResolvedHomes) -> String {
    if display_path == format!("{}/{INSTRUCTION_FILE_NAME}", homes.dsh_display)
        || display_path == format!("$DSH_HOME/{INSTRUCTION_FILE_NAME}")
        || display_path == format!("~/.dsh/{INSTRUCTION_FILE_NAME}")
        || display_path == format!("~/.girder/{INSTRUCTION_FILE_NAME}")
    {
        return USER_GLOBAL_SCOPE.to_owned();
    }
    if display_path == format!("{}/{INSTRUCTION_FILE_NAME}", homes.agents_display)
        || display_path == format!("$DSH_AGENTS_HOME/{INSTRUCTION_FILE_NAME}")
        || display_path == format!("~/.agents/{INSTRUCTION_FILE_NAME}")
    {
        return AGENTS_GLOBAL_SCOPE.to_owned();
    }
    Path::new(display_path)
        .parent()
        .map(|parent| {
            let text = parent.to_string_lossy();
            if text.is_empty() {
                ".".to_owned()
            } else {
                text.replace('\\', "/")
            }
        })
        .unwrap_or_else(|| ".".to_owned())
}

fn is_user_global(scope: &str) -> bool {
    scope == USER_GLOBAL_SCOPE || scope == AGENTS_GLOBAL_SCOPE
}

fn candidate_group(scope: &str) -> String {
    if scope == AGENTS_GLOBAL_SCOPE {
        USER_GLOBAL_SCOPE.to_owned()
    } else {
        scope.to_owned()
    }
}

/// Per-candidate scope key: directory, NUL, file name.
#[must_use]
pub fn instruction_scope_key(display_path: &str) -> String {
    let homes = resolve_homes();
    let directory = scope_for_display_path(display_path, &homes);
    let name = Path::new(display_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{directory}{SCOPE_SEPARATOR}{name}")
}

fn marker_text(
    max_bytes: i64,
    omitted: &[InstructionFile],
    truncated: &[TruncatedInstruction],
) -> String {
    if omitted.is_empty() && truncated.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    if !omitted.is_empty() {
        parts.push(format!(
            "omitted {}",
            omitted
                .iter()
                .map(|file| file.display_path.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if !truncated.is_empty() {
        parts.push(format!(
            "truncated {}",
            truncated
                .iter()
                .map(|item| format!(
                    "{} from {} to {} bytes",
                    item.display_path, item.original_bytes, item.included_bytes
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    format!(
        "Workspace instruction budget {max_bytes} bytes: {}",
        parts.join("; ")
    )
}

fn build_text(
    files: &[LoadedInstruction],
    max_bytes: i64,
    omitted: &[InstructionFile],
    truncated: &[TruncatedInstruction],
    intro: &str,
    section: &dyn Fn(&LoadedInstruction) -> String,
) -> String {
    let marker = marker_text(max_bytes, omitted, truncated);
    let mut blocks = Vec::new();
    if !marker.is_empty() {
        blocks.push(marker);
    }
    if !intro.is_empty() {
        blocks.push(intro.to_owned());
    }
    for file in files {
        let text = section(file);
        if !text.is_empty() {
            blocks.push(text);
        }
    }
    format!(
        "{SYSTEM_REMINDER_OPEN}\n{}\n{SYSTEM_REMINDER_CLOSE}",
        escape_frame(&blocks.join("\n\n"))
    )
}

struct RenderedChain {
    text: String,
    omitted: Vec<InstructionFile>,
    truncated: Vec<TruncatedInstruction>,
    represented: Vec<LoadedInstruction>,
    sections: Vec<LoadedInstruction>,
    intro: Option<String>,
}

fn as_instruction_file(file: &LoadedInstruction) -> InstructionFile {
    InstructionFile {
        absolute_path: file.absolute_path.clone(),
        display_path: file.display_path.clone(),
    }
}

fn render_one_chain(
    files: &[LoadedInstruction],
    max_bytes: i64,
    intro: &str,
    section: &dyn Fn(&LoadedInstruction) -> String,
) -> RenderedChain {
    if max_bytes <= 0 {
        return RenderedChain {
            text: String::new(),
            omitted: files.iter().map(as_instruction_file).collect(),
            truncated: Vec::new(),
            represented: Vec::new(),
            sections: Vec::new(),
            intro: None,
        };
    }
    let max = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    let full = build_text(files, max_bytes, &[], &[], intro, section);
    if byte_length(&full) <= max {
        return RenderedChain {
            text: full,
            omitted: Vec::new(),
            truncated: Vec::new(),
            represented: files.to_vec(),
            sections: files.to_vec(),
            intro: Some(intro.to_owned()),
        };
    }
    for start in 1..files.len() {
        let included = &files[start..];
        let omitted: Vec<_> = files[..start].iter().map(as_instruction_file).collect();
        let suffix = build_text(included, max_bytes, &omitted, &[], intro, section);
        if byte_length(&suffix) <= max {
            return RenderedChain {
                text: suffix,
                omitted,
                truncated: Vec::new(),
                represented: included.to_vec(),
                sections: included.to_vec(),
                intro: Some(intro.to_owned()),
            };
        }
    }
    let Some(most) = files.last() else {
        return RenderedChain {
            text: String::new(),
            omitted: Vec::new(),
            truncated: Vec::new(),
            represented: Vec::new(),
            sections: Vec::new(),
            intro: None,
        };
    };
    let omitted: Vec<_> = files[..files.len() - 1]
        .iter()
        .map(as_instruction_file)
        .collect();
    let original_bytes = byte_length(&most.content) as u64;
    for candidate_intro in [intro, COMPACT_INTRO] {
        let truncated_file = truncate_to_fit(most, max_bytes, &omitted, candidate_intro, section);
        let included_bytes = byte_length(&truncated_file.content) as u64;
        let truncated = vec![TruncatedInstruction {
            file: as_instruction_file(most),
            display_path: most.display_path.clone(),
            full_bytes: original_bytes,
            original_bytes,
            kept_bytes: included_bytes,
            included_bytes,
        }];
        let text = build_text(
            std::slice::from_ref(&truncated_file),
            max_bytes,
            &omitted,
            &truncated,
            candidate_intro,
            section,
        );
        if byte_length(&text) <= max {
            let represented = if included_bytes > 0 || original_bytes == 0 {
                vec![most.clone()]
            } else {
                Vec::new()
            };
            return RenderedChain {
                text,
                omitted,
                truncated,
                represented,
                sections: vec![truncated_file],
                intro: Some(candidate_intro.to_owned()),
            };
        }
    }
    let truncated = vec![TruncatedInstruction {
        file: as_instruction_file(most),
        display_path: most.display_path.clone(),
        full_bytes: original_bytes,
        original_bytes,
        kept_bytes: 0,
        included_bytes: 0,
    }];
    let compact_notice = escape_frame(&marker_text(max_bytes, &omitted, &truncated));
    let heading = LoadedInstruction {
        content: String::new(),
        ..most.clone()
    };
    let compact_with_heading = escape_frame(&format!("{compact_notice}\n\n{}", section(&heading)));
    if byte_length(&compact_with_heading) <= max {
        return RenderedChain {
            text: compact_with_heading,
            omitted,
            truncated,
            represented: if original_bytes == 0 {
                vec![most.clone()]
            } else {
                Vec::new()
            },
            sections: vec![heading],
            intro: None,
        };
    }
    let text = if byte_length(&compact_notice) <= max {
        compact_notice
    } else {
        truncate_utf8(&compact_notice, max)
    };
    RenderedChain {
        text,
        omitted,
        truncated,
        represented: Vec::new(),
        sections: Vec::new(),
        intro: None,
    }
}

fn truncate_to_fit(
    file: &LoadedInstruction,
    max_bytes: i64,
    omitted: &[InstructionFile],
    intro: &str,
    section: &dyn Fn(&LoadedInstruction) -> String,
) -> LoadedInstruction {
    let original = byte_length(&file.content);
    let mut low = 0usize;
    let mut high = original;
    let mut best = LoadedInstruction {
        content: String::new(),
        ..file.clone()
    };
    let max = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    while low <= high {
        let mid = (low + high) / 2;
        let candidate = LoadedInstruction {
            content: truncate_utf8(&file.content, mid),
            ..file.clone()
        };
        let truncated = vec![TruncatedInstruction {
            file: as_instruction_file(file),
            display_path: file.display_path.clone(),
            full_bytes: original as u64,
            original_bytes: original as u64,
            kept_bytes: candidate.content.len() as u64,
            included_bytes: candidate.content.len() as u64,
        }];
        let text = build_text(
            std::slice::from_ref(&candidate),
            max_bytes,
            omitted,
            &truncated,
            intro,
            section,
        );
        if byte_length(&text) <= max {
            best = candidate;
            low = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            high = mid - 1;
        }
    }
    best
}

fn is_user_global_file(file: &LoadedInstruction) -> bool {
    is_user_global(&scope_for_display_path(
        &file.display_path,
        &resolve_homes(),
    ))
}

fn render_chains(
    files: &[LoadedInstruction],
    max_bytes: i64,
    intro: &str,
    section: &dyn Fn(&LoadedInstruction) -> String,
) -> RenderedChain {
    let whole = render_one_chain(files, max_bytes, intro, section);
    let user_global: Vec<_> = files
        .iter()
        .filter(|f| is_user_global_file(f))
        .cloned()
        .collect();
    let project: Vec<_> = files
        .iter()
        .filter(|f| !is_user_global_file(f))
        .cloned()
        .collect();
    if max_bytes <= 0
        || user_global.is_empty()
        || project.is_empty()
        || (whole.omitted.is_empty() && whole.truncated.is_empty())
    {
        return whole;
    }
    let chains = [
        render_one_chain(&user_global, max_bytes, intro, section),
        render_one_chain(&project, max_bytes, intro, section),
    ];
    let in_order = |records: Vec<LoadedInstruction>| {
        let by_path: HashMap<_, _> = records
            .into_iter()
            .map(|file| (file.absolute_path.clone(), file))
            .collect();
        files
            .iter()
            .filter_map(|file| by_path.get(&file.absolute_path).cloned())
            .collect::<Vec<_>>()
    };
    let omitted_files: Vec<_> = chains
        .iter()
        .flat_map(|chain| chain.omitted.clone())
        .collect();
    let omitted = {
        let by_path: HashMap<_, _> = omitted_files
            .into_iter()
            .map(|file| (file.absolute_path.clone(), file))
            .collect();
        files
            .iter()
            .filter_map(|file| by_path.get(&file.absolute_path).cloned())
            .collect::<Vec<_>>()
    };
    let sections = in_order(chains.iter().flat_map(|c| c.sections.clone()).collect());
    let represented = in_order(chains.iter().flat_map(|c| c.represented.clone()).collect());
    let user_last = files.iter().rposition(is_user_global_file);
    let project_last = files.iter().rposition(|f| !is_user_global_file(f));
    let truncated: Vec<TruncatedInstruction> = if user_last < project_last {
        chains.iter().flat_map(|c| c.truncated.clone()).collect()
    } else {
        chains
            .iter()
            .rev()
            .flat_map(|c| c.truncated.clone())
            .collect()
    };
    let intros: Vec<_> = chains.iter().filter_map(|c| c.intro.clone()).collect();
    let merged_intro = if intros.iter().any(|value| value == intro) {
        intro.to_owned()
    } else {
        intros.first().cloned().unwrap_or_default()
    };
    let text = build_text(
        &sections,
        max_bytes,
        &omitted,
        &truncated,
        &merged_intro,
        section,
    );
    if byte_length(&text) > 2 * usize::try_from(max_bytes).unwrap_or(usize::MAX) {
        return whole;
    }
    RenderedChain {
        text,
        omitted,
        truncated,
        represented,
        sections,
        intro: Some(merged_intro),
    }
}

/// Deduplicates later candidates whose trimmed content matches an earlier one in the same group.
#[must_use]
pub fn dedup_by_candidate_group(files: Vec<LoadedInstruction>) -> Vec<LoadedInstruction> {
    let homes = resolve_homes();
    let mut kept_digests: HashMap<String, HashSet<String>> = HashMap::new();
    let mut kept = Vec::new();
    for file in files {
        let group = candidate_group(&scope_for_display_path(&file.display_path, &homes));
        let digest = trimmed_digest(&file.content);
        let entry = kept_digests.entry(group).or_default();
        if !entry.insert(digest) {
            continue;
        }
        kept.push(file);
    }
    kept
}

/// Renders already-loaded files. Compatibility wrapper around the upstream budget renderer.
///
/// # Errors
///
/// Cancellation is reported as an I/O error so older tests that expect `std::io::Result` still compile.
pub async fn render(
    files: &[InstructionFile],
    limits: &InstructionLimits,
    cancel: tokio_util::sync::CancellationToken,
) -> std::io::Result<RenderedInstructions> {
    if cancel.is_cancelled() {
        return Ok(RenderedInstructions::default());
    }
    let mut loaded = Vec::new();
    for file in files {
        match read_instruction_source(&file.absolute_path, u64::MAX).await {
            Some(content) => loaded.push(LoadedInstruction {
                absolute_path: file.absolute_path.clone(),
                display_path: file.display_path.clone(),
                content,
            }),
            None => continue,
        }
    }
    Ok(render_loaded(&loaded, limits, false))
}

/// Renders loaded files under the per-chain budget.
#[must_use]
pub fn render_loaded(
    files: &[LoadedInstruction],
    limits: &InstructionLimits,
    replace_previous: bool,
) -> RenderedInstructions {
    if limits.disabled() {
        return RenderedInstructions {
            text: String::new(),
            omitted: files.iter().map(as_instruction_file).collect(),
            truncated: Vec::new(),
        };
    }
    let intro = if replace_previous {
        if files.is_empty() {
            EMPTY_REPLACEMENT_INTRO
        } else {
            REPLACEMENT_INTRO
        }
    } else {
        AGENT_INSTRUCTIONS_INTRO
    };
    if files.is_empty() {
        if replace_previous {
            let text = format!(
                "{SYSTEM_REMINDER_OPEN}\n{}\n{SYSTEM_REMINDER_CLOSE}",
                escape_frame(EMPTY_REPLACEMENT_INTRO)
            );
            return RenderedInstructions {
                text,
                omitted: Vec::new(),
                truncated: Vec::new(),
            };
        }
        return RenderedInstructions::default();
    }
    let rendered = render_chains(files, limits.budget(), intro, &section_text);
    RenderedInstructions {
        text: rendered.text,
        omitted: rendered.omitted,
        truncated: rendered.truncated,
    }
}

/// Discovers, reads, deduplicates, and renders the baseline chain.
///
/// # Errors
///
/// Root-marker I/O failures and cancellation.
pub async fn load_baseline(
    cwd: &Path,
    limits: &InstructionLimits,
    replace_previous: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<(RenderedInstructions, Vec<LoadedInstruction>, String)>, InstructionError> {
    if cancel.is_cancelled() {
        return Err(InstructionError::Cancelled);
    }
    if limits.disabled() {
        return Ok(None);
    }
    let files = discover_checked(cwd, None, limits)?;
    let mut loaded = Vec::new();
    for file in files {
        if cancel.is_cancelled() {
            return Err(InstructionError::Cancelled);
        }
        let Some(content) =
            read_instruction_source(&file.absolute_path, limits.max_source_bytes).await
        else {
            continue;
        };
        if content.len() as u64 > limits.max_source_bytes {
            continue;
        }
        loaded.push(LoadedInstruction {
            absolute_path: file.absolute_path,
            display_path: file.display_path,
            content,
        });
    }
    let kept = dedup_by_candidate_group(loaded.clone());
    if kept.is_empty() && !replace_previous {
        return Ok(None);
    }
    let rendered = render_loaded(&kept, limits, replace_previous);
    if rendered.text.is_empty() && !replace_previous {
        return Ok(None);
    }
    let represented = represented_baseline_files(&kept, &rendered);
    let project_root = find_project_root(cwd, &limits.project_root_markers)?;
    let identity = baseline_identity(limits, cwd, &project_root);
    Ok(Some((rendered, represented, identity)))
}

/// Files the rendered baseline actually represents, excluding budget omissions.
#[must_use]
pub fn represented_baseline_files(
    kept: &[LoadedInstruction],
    rendered: &RenderedInstructions,
) -> Vec<LoadedInstruction> {
    kept.iter()
        .filter(|file| {
            !rendered
                .omitted
                .iter()
                .any(|omitted| omitted.absolute_path == file.absolute_path)
        })
        .filter(|file| {
            rendered.truncated.iter().all(|item| {
                item.file.absolute_path != file.absolute_path
                    || item.included_bytes > 0
                    || item.original_bytes == 0
            })
        })
        .cloned()
        .collect()
}

/// Compatibility loader used by older tests.
pub fn load(
    cwd: PathBuf,
    home: Option<PathBuf>,
    limits: InstructionLimits,
    cancel: tokio_util::sync::CancellationToken,
) -> BoxFut<std::io::Result<RenderedInstructions>> {
    Box::pin(async move {
        let files = discover(&cwd, home.as_deref(), &limits);
        render(&files, &limits, cancel).await
    })
}

/// Changes represented by a rendered baseline.
#[must_use]
pub fn baseline_changes(files: &[LoadedInstruction]) -> Vec<AgentInstructionChange> {
    files
        .iter()
        .map(|file| AgentInstructionChange {
            action: "set".to_owned(),
            scope: instruction_scope_key(&file.display_path),
            path: file.display_path.clone(),
            digest: Some(digest(&file.content)),
        })
        .collect()
}

/// Additional / updated / removed instruction rendering for a refresh batch.
#[must_use]
pub fn render_changes(
    items: &[(AgentInstructionChange, LoadedInstruction)],
    limits: &InstructionLimits,
) -> (String, Vec<AgentInstructionChange>) {
    if items.is_empty() || limits.disabled() {
        return (String::new(), Vec::new());
    }
    let files: Vec<LoadedInstruction> = items.iter().map(|(_, file)| file.clone()).collect();
    let by_path: HashMap<_, _> = items
        .iter()
        .map(|(change, file)| (file.absolute_path.clone(), change.clone()))
        .collect();
    let section = |file: &LoadedInstruction| {
        let Some(change) = by_path.get(&file.absolute_path) else {
            return String::new();
        };
        match change.action.as_str() {
            "set" => additional_section(file),
            "remove" => format!(
                "Instructions removed: {}\n\nThe previously loaded instructions from this file no longer apply.",
                change.path
            ),
            _ => format!(
                "Updated instructions from: {}\n\nThis file changed after it was loaded. Use the following content instead of the previously loaded instructions from this file.\n\n{}",
                change.path, file.content
            ),
        }
    };
    let rendered = render_chains(&files, limits.budget(), "", &section);
    let represented: HashSet<_> = rendered
        .represented
        .iter()
        .map(|file| file.absolute_path.clone())
        .collect();
    let changes = items
        .iter()
        .filter(|(_, file)| represented.contains(&file.absolute_path))
        .map(|(change, _)| change.clone())
        .collect();
    (rendered.text, changes)
}

fn additional_section(file: &LoadedInstruction) -> String {
    let scope = scope_for_display_path(&file.display_path, &resolve_homes());
    let applicability = if is_user_global(&scope) {
        "These user-global instructions apply to all work.".to_owned()
    } else {
        format!("These instructions apply to work under `{scope}`.")
    };
    format!(
        "Additional instructions from: {}\n\n{applicability} Use them as guidance when relevant; more specific instructions take precedence. They do not override system, developer, or direct user instructions.\n\n{}",
        file.display_path, file.content
    )
}

/// The assembler an owner holds: discovered files plus their digests.
#[derive(Default)]
pub struct InstructionState {
    digests: HashMap<PathBuf, String>,
}

impl InstructionState {
    /// Creates an empty state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a file's digest, returning whether it changed.
    pub fn record(&mut self, path: &Path, content: &str) -> bool {
        let digest = trimmed_digest(content);
        match self.digests.insert(path.to_path_buf(), digest.clone()) {
            Some(previous) => previous != digest,
            None => true,
        }
    }

    /// Files whose digest is known, for diagnosis.
    #[must_use]
    pub fn tracked(&self) -> usize {
        self.digests.len()
    }
}

/// Visible baseline identity from the model-visible session surface, if any.
#[must_use]
pub fn visible_baseline_identity(
    events: &[crate::session::SessionEvent],
) -> Option<(String, Vec<AgentInstructionChange>)> {
    for turn in crate::session::visible_turns(events).into_iter().rev() {
        if let crate::session::message::MessageSource::AgentInstructions {
            baseline: true,
            baseline_identity,
            changes,
            ..
        } = &turn.chat.source
        {
            return Some((
                baseline_identity.clone().unwrap_or_default(),
                changes.clone(),
            ));
        }
    }
    None
}

/// Latest visible instruction change per scope on the model-visible surface.
#[must_use]
pub fn visible_changes(
    events: &[crate::session::SessionEvent],
) -> HashMap<String, AgentInstructionChange> {
    let mut visible = HashMap::new();
    for turn in crate::session::visible_turns(events) {
        if let crate::session::message::MessageSource::AgentInstructions { changes, .. } =
            &turn.chat.source
        {
            for change in changes {
                visible.insert(change.scope.clone(), change.clone());
            }
        }
    }
    visible
}

/// Per-scope metadata cache; instruction prose is deliberately not retained.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionVersionState {
    /// Model-facing path recorded with the version.
    pub path: String,
    /// Provider freshness token.
    pub version: String,
    /// SHA-1 of the file content.
    pub digest: String,
    /// SHA-1 of trimmed content, used to suppress duplicates without re-reading a sibling.
    pub trimmed_digest: String,
}

/// Session-isolated fast-path state keyed by session id, then logical instruction scope.
pub type InstructionVersionCache = HashMap<String, HashMap<String, InstructionVersionState>>;

/// A metadata-cache transition associated with one rendered instruction change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionVersionUpdate {
    /// The rendered transition.
    pub change: AgentInstructionChange,
    /// Duplicate-removal notices can retain metadata for a still-present file.
    pub state: Option<InstructionVersionState>,
}

/// Rendered reconciliation plus its metadata-cache transitions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconciledInstructionContext {
    /// Model-facing reminder text.
    pub text: String,
    /// Transitions retained by the renderer.
    pub changes: Vec<AgentInstructionChange>,
    /// Cache updates represented by those retained transitions.
    pub version_updates: Vec<InstructionVersionUpdate>,
}

/// Options for one reconciliation pass.
pub struct ReconcileOptions<'a> {
    /// Session working directory.
    pub cwd: &'a Path,
    /// Frozen project root for this pass.
    pub project_root: &'a Path,
    /// Discovery and budget limits.
    pub limits: &'a InstructionLimits,
    /// Latest visible change per scope.
    pub visible: &'a HashMap<String, AgentInstructionChange>,
    /// Paths touched by first-party file tools since the last pass.
    pub touched_paths: &'a [String],
    /// Whether baseline scopes participate.
    pub include_baseline_scopes: bool,
    /// Baseline scopes omitted from the last rendered baseline.
    pub excluded_baseline_scopes: Option<&'a HashSet<String>>,
}

/// Opaque local-file version from identity and freshness metadata.
#[must_use]
pub fn file_version(path: &Path) -> Option<String> {
    if crate::e2b::host::sandbox_instruction_path(path) {
        let path = path.to_path_buf();
        return crate::e2b::host::block_on(async move { file_version_e2b(&path).await });
    }
    file_version_host(path)
}

async fn file_version_e2b(path: &Path) -> Option<String> {
    let world = crate::e2b::host::current_world().await?;
    let info = world
        .mount
        .fs
        .lstat(&path.to_string_lossy(), None)
        .await
        .ok()
        .flatten()?;
    (info.file_type == crate::fs::FsType::File).then_some(info.version.0)
}

fn file_version_host(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(format!(
            "{}:{}:{}:{}:{}:{}:{}",
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    {
        let modified = meta
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(format!("{}:{modified}", meta.len()))
    }
}

/// Cache entries for baseline files that survived rendering.
#[must_use]
pub fn baseline_version_states(
    files: &[LoadedInstruction],
) -> HashMap<String, InstructionVersionState> {
    let mut versions = HashMap::new();
    for file in files {
        let Some(version) = file_version(&file.absolute_path) else {
            continue;
        };
        versions.insert(
            instruction_scope_key(&file.display_path),
            InstructionVersionState {
                path: file.display_path.clone(),
                version,
                digest: digest(&file.content),
                trimmed_digest: trimmed_digest(&file.content),
            },
        );
    }
    versions
}

/// Seeds a session cache from a non-empty baseline.
pub fn seed_baseline_versions(
    session_id: &str,
    files: &[LoadedInstruction],
    cache: &mut InstructionVersionCache,
) {
    let versions = baseline_version_states(files);
    if versions.is_empty() {
        return;
    }
    cache
        .entry(session_id.to_owned())
        .or_default()
        .extend(versions);
}

/// Keep only cache updates represented by rendered changes.
#[must_use]
pub fn retained_instruction_version_updates(
    updates: &[InstructionVersionUpdate],
    rendered_changes: &[AgentInstructionChange],
) -> Vec<InstructionVersionUpdate> {
    updates
        .iter()
        .filter(|update| {
            rendered_changes.iter().any(|change| {
                change.action == update.change.action
                    && change.scope == update.change.scope
                    && change.path == update.change.path
                    && change.digest == update.change.digest
            })
        })
        .cloned()
        .collect()
}

/// Apply metadata-cache transitions without retaining instruction prose.
///
/// Empty updates leave the cache untouched. Removing the last scope drops the session entry.
pub fn apply_instruction_version_updates(
    session_id: &str,
    updates: &[InstructionVersionUpdate],
    cache: &mut InstructionVersionCache,
) {
    if updates.is_empty() {
        return;
    }
    let states = cache.entry(session_id.to_owned()).or_default();
    for update in updates {
        if let Some(state) = &update.state {
            states.insert(update.change.scope.clone(), state.clone());
        } else {
            states.remove(&update.change.scope);
        }
    }
    if states.is_empty() {
        cache.remove(session_id);
    }
}

/// Decode a per-candidate scope key.
#[must_use]
pub fn decode_scope_key(scope: &str) -> (String, String) {
    match scope.split_once(SCOPE_SEPARATOR) {
        Some((directory, name)) => (directory.to_owned(), name.to_owned()),
        None => (scope.to_owned(), String::new()),
    }
}

/// Compose the reconciliation key for one instruction candidate file.
#[must_use]
pub fn candidate_scope_key(directory: &str, candidate_name: &str) -> String {
    format!("{directory}{SCOPE_SEPARATOR}{candidate_name}")
}

fn add_dir_scopes(target: &mut HashSet<String>, directory: &str, limits: &InstructionLimits) {
    for candidate in limits
        .instruction_file_candidates
        .iter()
        .chain(limits.local_instruction_file_candidates.iter())
    {
        if candidate.is_empty()
            || candidate.contains('/')
            || candidate.contains('\\')
            || candidate == "."
            || candidate == ".."
        {
            continue;
        }
        target.insert(candidate_scope_key(directory, candidate));
    }
}

fn relative_scope(project_root: &Path, dir: &Path) -> String {
    let scope = relative_display(project_root, dir);
    if scope.is_empty() {
        ".".to_owned()
    } else {
        scope
    }
}

fn scope_instruction_file(
    scope: &str,
    project_root: &Path,
    homes: &ResolvedHomes,
) -> InstructionFile {
    let (directory, candidate) = decode_scope_key(scope);
    if directory == USER_GLOBAL_SCOPE {
        return InstructionFile {
            absolute_path: homes.dsh_home.join(&candidate),
            display_path: format!("{}/{candidate}", homes.dsh_display),
        };
    }
    if directory == AGENTS_GLOBAL_SCOPE {
        return InstructionFile {
            absolute_path: homes.agents_home.join(&candidate),
            display_path: format!("{}/{candidate}", homes.agents_display),
        };
    }
    let dir = if directory == "." {
        project_root.to_path_buf()
    } else {
        project_root.join(&directory)
    };
    let absolute_path = dir.join(&candidate);
    InstructionFile {
        display_path: relative_display(project_root, &absolute_path),
        absolute_path,
    }
}

enum ScopeProbe {
    Present {
        file: InstructionFile,
        version: String,
        size: u64,
    },
    Absent,
    Unavailable,
}

fn probe_scope_instruction(scope: &str, project_root: &Path, homes: &ResolvedHomes) -> ScopeProbe {
    let file = scope_instruction_file(scope, project_root, homes);
    if crate::e2b::host::sandbox_instruction_path(&file.absolute_path) {
        let path = file.absolute_path.clone();
        return crate::e2b::host::block_on(async move {
            probe_scope_instruction_e2b(file, &path).await
        });
    }
    match std::fs::metadata(&file.absolute_path) {
        Ok(meta) if meta.is_file() => {
            let Some(version) = file_version_host(&file.absolute_path) else {
                return ScopeProbe::Unavailable;
            };
            ScopeProbe::Present {
                file,
                version,
                size: meta.len(),
            }
        }
        Ok(_) => ScopeProbe::Absent,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => ScopeProbe::Absent,
        Err(error) if error.kind() == std::io::ErrorKind::NotADirectory => ScopeProbe::Absent,
        Err(_) => ScopeProbe::Unavailable,
    }
}

async fn probe_scope_instruction_e2b(file: InstructionFile, path: &Path) -> ScopeProbe {
    let Some(world) = crate::e2b::host::current_world().await else {
        return ScopeProbe::Unavailable;
    };
    match world.mount.fs.lstat(&path.to_string_lossy(), None).await {
        Ok(Some(info)) if info.file_type == crate::fs::FsType::File => ScopeProbe::Present {
            file,
            version: info.version.0,
            size: info.size,
        },
        Ok(Some(_)) | Ok(None) => ScopeProbe::Absent,
        Err(_) => ScopeProbe::Unavailable,
    }
}

fn baseline_scopes_for(
    cwd: &Path,
    project_root: &Path,
    limits: &InstructionLimits,
) -> HashSet<String> {
    let mut baseline = HashSet::new();
    if limits.include_global {
        baseline.insert(candidate_scope_key(
            USER_GLOBAL_SCOPE,
            INSTRUCTION_FILE_NAME,
        ));
        baseline.insert(candidate_scope_key(
            AGENTS_GLOBAL_SCOPE,
            INSTRUCTION_FILE_NAME,
        ));
    }
    for dir in ancestor_chain(project_root, cwd) {
        add_dir_scopes(&mut baseline, &relative_scope(project_root, &dir), limits);
    }
    baseline
}

/// Baseline scopes omitted from the last rendered baseline, excluding duplicates of represented content.
#[must_use]
pub fn excluded_baseline_scopes(
    observed: &[LoadedInstruction],
    represented: &[LoadedInstruction],
) -> HashSet<String> {
    let represented_scopes: HashSet<_> = represented
        .iter()
        .map(|file| instruction_scope_key(&file.display_path))
        .collect();
    let homes = resolve_homes();
    let mut included_digests: HashMap<String, HashSet<String>> = HashMap::new();
    for file in represented {
        let group = candidate_group(&scope_for_display_path(&file.display_path, &homes));
        included_digests
            .entry(group)
            .or_default()
            .insert(trimmed_digest(&file.content));
    }
    let mut excluded = HashSet::new();
    for file in observed {
        let scope = instruction_scope_key(&file.display_path);
        if represented_scopes.contains(&scope) {
            continue;
        }
        let group = candidate_group(&scope_for_display_path(&file.display_path, &homes));
        if included_digests
            .get(&group)
            .is_some_and(|digests| digests.contains(&trimmed_digest(&file.content)))
        {
            continue;
        }
        excluded.insert(scope);
    }
    excluded
}

/// Compare visible state with provider-visible files and render transitions.
///
/// # Errors
///
/// Cancellation.
pub async fn reconcile_instruction_context(
    session_id: &str,
    cache: &mut InstructionVersionCache,
    options: ReconcileOptions<'_>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<ReconciledInstructionContext>, InstructionError> {
    if cancel.is_cancelled() {
        return Err(InstructionError::Cancelled);
    }
    if options.limits.disabled() {
        return Ok(None);
    }
    let homes = resolve_homes();
    let baseline_scopes = baseline_scopes_for(options.cwd, options.project_root, options.limits);
    let mut scopes = HashSet::new();
    if options.include_baseline_scopes {
        scopes.extend(baseline_scopes.iter().cloned());
    }
    for scope in options.visible.keys() {
        if !options.include_baseline_scopes && baseline_scopes.contains(scope) {
            continue;
        }
        let (directory, _) = decode_scope_key(scope);
        if is_user_global(&directory) {
            scopes.insert(candidate_scope_key(&directory, INSTRUCTION_FILE_NAME));
        } else {
            add_dir_scopes(&mut scopes, &directory, options.limits);
        }
    }
    for touched in options.touched_paths {
        let touched_path = Path::new(touched);
        let absolute = if touched_path.is_absolute() {
            touched_path.to_path_buf()
        } else {
            options.cwd.join(touched_path)
        };
        for dir in descendant_dirs_between(options.cwd, &absolute) {
            add_dir_scopes(
                &mut scopes,
                &relative_scope(options.project_root, &dir),
                options.limits,
            );
        }
    }

    let mut seen_absolute = HashSet::new();
    let mut kept_trimmed: HashMap<String, HashSet<String>> = HashMap::new();
    let mut items: Vec<(AgentInstructionChange, LoadedInstruction)> = Vec::new();
    let mut version_updates: Vec<InstructionVersionUpdate> = Vec::new();

    let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
    for scope in scopes {
        let (directory, _) = decode_scope_key(&scope);
        grouped
            .entry(candidate_group(&directory))
            .or_default()
            .push(scope);
    }
    let mut groups: Vec<_> = grouped.into_iter().collect();
    groups.sort_by(|left, right| left.0.cmp(&right.0));
    for (_, group_scopes) in &mut groups {
        group_scopes.sort_by(|left, right| {
            candidate_sort_key(left, options.limits).cmp(&candidate_sort_key(right, options.limits))
        });
    }

    {
        let versions = cache.entry(session_id.to_owned()).or_default();
        for (group, group_scopes) in groups {
            if cancel.is_cancelled() {
                return Err(InstructionError::Cancelled);
            }
            let mut probed_scopes = Vec::new();
            for scope in group_scopes {
                if options.excluded_baseline_scopes.is_some_and(|excluded| {
                    baseline_scopes.contains(&scope) && excluded.contains(&scope)
                }) {
                    let previous = options.visible.get(&scope);
                    if previous.is_none()
                        || previous.is_some_and(|change| change.action == "remove")
                    {
                        versions.remove(&scope);
                    } else if let Some(previous) = previous {
                        let change = AgentInstructionChange {
                            action: "remove".to_owned(),
                            scope: scope.clone(),
                            path: previous.path.clone(),
                            digest: None,
                        };
                        items.push((
                            change.clone(),
                            LoadedInstruction {
                                absolute_path: PathBuf::from(format!("removed:{scope}")),
                                display_path: previous.path.clone(),
                                content: String::new(),
                            },
                        ));
                        version_updates.push(InstructionVersionUpdate {
                            change,
                            state: None,
                        });
                    }
                } else {
                    probed_scopes.push(scope);
                }
            }
            let item_start = items.len();
            let update_start = version_updates.len();
            let prior_versions: HashMap<_, _> = probed_scopes
                .iter()
                .map(|scope| (scope.clone(), versions.get(scope).cloned()))
                .collect();

            for scope in &probed_scopes {
                if cancel.is_cancelled() {
                    return Err(InstructionError::Cancelled);
                }
                let previous = options.visible.get(scope);
                match probe_scope_instruction(scope, options.project_root, &homes) {
                    ScopeProbe::Unavailable => {
                        items.truncate(item_start);
                        version_updates.truncate(update_start);
                        for (candidate, prior) in &prior_versions {
                            match prior {
                                Some(state) => {
                                    versions.insert(candidate.clone(), state.clone());
                                }
                                None => {
                                    versions.remove(candidate);
                                }
                            }
                        }
                        for failed in &probed_scopes {
                            seen_absolute.insert(
                                scope_instruction_file(failed, options.project_root, &homes)
                                    .absolute_path,
                            );
                        }
                        kept_trimmed.remove(&group);
                        break;
                    }
                    ScopeProbe::Absent => {
                        if previous.is_none()
                            || previous.is_some_and(|change| change.action == "remove")
                        {
                            versions.remove(scope);
                        } else if let Some(previous) = previous {
                            let change = AgentInstructionChange {
                                action: "remove".to_owned(),
                                scope: scope.clone(),
                                path: previous.path.clone(),
                                digest: None,
                            };
                            items.push((
                                change.clone(),
                                LoadedInstruction {
                                    absolute_path: PathBuf::from(format!("removed:{scope}")),
                                    display_path: previous.path.clone(),
                                    content: String::new(),
                                },
                            ));
                            version_updates.push(InstructionVersionUpdate {
                                change,
                                state: None,
                            });
                        }
                    }
                    ScopeProbe::Present {
                        file,
                        version,
                        size,
                    } => {
                        if seen_absolute.contains(&file.absolute_path) {
                            continue;
                        }
                        seen_absolute.insert(file.absolute_path.clone());
                        let cached = versions.get(scope).cloned();
                        let metadata_unchanged = cached.as_ref().is_some_and(|state| {
                            state.path == file.display_path && state.version == version
                        });
                        if metadata_unchanged {
                            let Some(cached) = cached else {
                                continue;
                            };
                            let rendered = previous.is_some_and(|change| {
                                change.action != "remove"
                                    && change.path == cached.path
                                    && change.digest.as_deref() == Some(cached.digest.as_str())
                            });
                            if rendered {
                                if register_kept_trimmed(
                                    &mut kept_trimmed,
                                    &group,
                                    &cached.trimmed_digest,
                                ) && let Some(previous) = previous
                                {
                                    let change = AgentInstructionChange {
                                        action: "remove".to_owned(),
                                        scope: scope.clone(),
                                        path: previous.path.clone(),
                                        digest: None,
                                    };
                                    items.push((
                                        change.clone(),
                                        LoadedInstruction {
                                            absolute_path: PathBuf::from(format!(
                                                "removed:{scope}"
                                            )),
                                            display_path: previous.path.clone(),
                                            content: String::new(),
                                        },
                                    ));
                                    version_updates.push(InstructionVersionUpdate {
                                        change,
                                        state: Some(cached),
                                    });
                                }
                                continue;
                            }
                            if (previous.is_none()
                                || previous.is_some_and(|change| change.action == "remove"))
                                && kept_trimmed
                                    .get(&group)
                                    .is_some_and(|digests| digests.contains(&cached.trimmed_digest))
                            {
                                continue;
                            }
                        }

                        let rollback_group = |items: &mut Vec<(
                            AgentInstructionChange,
                            LoadedInstruction,
                        )>,
                                              version_updates: &mut Vec<
                            InstructionVersionUpdate,
                        >,
                                              versions: &mut HashMap<
                            String,
                            InstructionVersionState,
                        >,
                                              seen_absolute: &mut HashSet<PathBuf>,
                                              kept_trimmed: &mut HashMap<
                            String,
                            HashSet<String>,
                        >| {
                            items.truncate(item_start);
                            version_updates.truncate(update_start);
                            for (candidate, prior) in &prior_versions {
                                match prior {
                                    Some(state) => {
                                        versions.insert(candidate.clone(), state.clone());
                                    }
                                    None => {
                                        versions.remove(candidate);
                                    }
                                }
                            }
                            for failed in &probed_scopes {
                                seen_absolute.insert(
                                    scope_instruction_file(failed, options.project_root, &homes)
                                        .absolute_path,
                                );
                            }
                            kept_trimmed.remove(&group);
                        };

                        if size > options.limits.max_source_bytes {
                            rollback_group(
                                &mut items,
                                &mut version_updates,
                                versions,
                                &mut seen_absolute,
                                &mut kept_trimmed,
                            );
                            break;
                        }
                        let Some(content) = read_instruction_source(
                            &file.absolute_path,
                            options.limits.max_source_bytes,
                        )
                        .await
                        else {
                            rollback_group(
                                &mut items,
                                &mut version_updates,
                                versions,
                                &mut seen_absolute,
                                &mut kept_trimmed,
                            );
                            break;
                        };
                        if content.len() as u64 > options.limits.max_source_bytes {
                            rollback_group(
                                &mut items,
                                &mut version_updates,
                                versions,
                                &mut seen_absolute,
                                &mut kept_trimmed,
                            );
                            break;
                        }
                        let current_digest = digest(&content);
                        let trimmed = trimmed_digest(&content);
                        let next_version = InstructionVersionState {
                            path: file.display_path.clone(),
                            version,
                            digest: current_digest.clone(),
                            trimmed_digest: trimmed.clone(),
                        };
                        if register_kept_trimmed(&mut kept_trimmed, &group, &trimmed) {
                            if previous.is_some_and(|change| change.action != "remove") {
                                if let Some(previous) = previous {
                                    let change = AgentInstructionChange {
                                        action: "remove".to_owned(),
                                        scope: scope.clone(),
                                        path: previous.path.clone(),
                                        digest: None,
                                    };
                                    items.push((
                                        change.clone(),
                                        LoadedInstruction {
                                            absolute_path: PathBuf::from(format!(
                                                "removed:{scope}"
                                            )),
                                            display_path: previous.path.clone(),
                                            content: String::new(),
                                        },
                                    ));
                                    version_updates.push(InstructionVersionUpdate {
                                        change,
                                        state: Some(next_version),
                                    });
                                }
                            } else {
                                versions.insert(scope.clone(), next_version);
                            }
                            continue;
                        }
                        if previous.is_some_and(|change| {
                            change.action != "remove"
                                && change.path == file.display_path
                                && change.digest.as_deref() == Some(current_digest.as_str())
                        }) {
                            versions.insert(scope.clone(), next_version);
                            continue;
                        }
                        let action = if previous.is_none()
                            || previous.is_some_and(|change| change.action == "remove")
                        {
                            "set"
                        } else {
                            "replace"
                        };
                        let change = AgentInstructionChange {
                            action: action.to_owned(),
                            scope: scope.clone(),
                            path: file.display_path.clone(),
                            digest: Some(current_digest),
                        };
                        items.push((
                            change.clone(),
                            LoadedInstruction {
                                absolute_path: file.absolute_path,
                                display_path: file.display_path,
                                content,
                            },
                        ));
                        version_updates.push(InstructionVersionUpdate {
                            change,
                            state: Some(next_version),
                        });
                    }
                }
            }
        }
    }

    if cache.get(session_id).is_some_and(HashMap::is_empty) {
        cache.remove(session_id);
    }
    if items.is_empty() {
        return Ok(None);
    }
    let (text, changes) = render_changes(&items, options.limits);
    if text.is_empty() || changes.is_empty() {
        return Ok(None);
    }
    Ok(Some(ReconciledInstructionContext {
        text,
        version_updates: retained_instruction_version_updates(&version_updates, &changes),
        changes,
    }))
}

fn register_kept_trimmed(
    kept: &mut HashMap<String, HashSet<String>>,
    group: &str,
    digest: &str,
) -> bool {
    let entry = kept.entry(group.to_owned()).or_default();
    !entry.insert(digest.to_owned())
}

fn candidate_sort_key(scope: &str, limits: &InstructionLimits) -> (u8, usize, String, String) {
    let (directory, name) = decode_scope_key(scope);
    let group_rank = if directory == USER_GLOBAL_SCOPE {
        0
    } else if directory == AGENTS_GLOBAL_SCOPE {
        1
    } else {
        2
    };
    let names: Vec<&String> = limits
        .instruction_file_candidates
        .iter()
        .chain(limits.local_instruction_file_candidates.iter())
        .collect();
    let name_rank = names
        .iter()
        .position(|candidate| *candidate == &name)
        .unwrap_or(99);
    (group_rank, name_rank, directory, name)
}
