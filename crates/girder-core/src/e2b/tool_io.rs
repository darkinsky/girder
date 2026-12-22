//! File and command IO for model-visible tools.
//!
//! Local tools keep their policy, schemas, and result shapes. When E2B is selected, model
//! paths use the sandbox filesystem, including full-access paths such as `/etc/passwd`.
//! Host fallback is only for attachment objects.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::e2b::E2BFileSystem;
use crate::e2b::host::{
    current_world, e2b_active, execution_cwd, host_private_attachment, host_workspace_spelling,
    reads_sandbox,
};
use crate::e2b::subprocess::SpawnSpec;
use crate::shell::exec::{ExecError, ExecOutput};

/// Remaps a Host workspace spelling onto the remote cwd. Absolute sandbox paths stay put.
#[must_use]
pub fn execution_path(path: &Path) -> PathBuf {
    if !e2b_active() {
        return path.to_path_buf();
    }
    if reads_sandbox(path) || !host_workspace_spelling(path) {
        return path.to_path_buf();
    }
    execution_cwd(path)
}

/// Session cwd spelling. Host `canonicalize` must not rewrite a remote path that also exists locally.
#[must_use]
pub fn session_cwd_spelling(path: &Path) -> PathBuf {
    if e2b_active() {
        return execution_path(path);
    }
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Reads a tool path from the selected execution world.
///
/// Host attachment objects stay on the Host even when E2B is selected.
pub async fn read_to_string(path: &Path) -> io::Result<String> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        return world
            .mount
            .fs
            .read_text_path(&path.to_string_lossy())
            .await
            .map_err(|error| io::Error::other(error.to_string()));
    }
    tokio::fs::read_to_string(path).await
}

/// Modified time in nanoseconds from the selected execution world.
pub async fn mtime_nanos(path: &Path) -> u128 {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return 0;
        };
        let Ok(Some(raw)) = world
            .mount
            .fs
            .modified_time(&path.to_string_lossy(), None)
            .await
        else {
            return 0;
        };
        return parse_modified_nanos(&raw);
    }
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

fn parse_modified_nanos(raw: &str) -> u128 {
    let raw = raw.trim();
    if raw.is_empty() {
        return 0;
    }
    if let Ok(secs) = raw.parse::<u64>() {
        return u128::from(secs).saturating_mul(1_000_000_000);
    }
    parse_rfc3339_nanos(raw).unwrap_or(0)
}

fn parse_rfc3339_nanos(raw: &str) -> Option<u128> {
    let raw = raw.strip_suffix('Z').unwrap_or(raw);
    let raw = raw.split('+').next().unwrap_or(raw);
    let (date, time) = raw.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i32 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    let (hms, frac) = match time.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (time, ""),
    };
    let mut time_parts = hms.split(':');
    let hour: u32 = time_parts.next()?.parse().ok()?;
    let minute: u32 = time_parts.next()?.parse().ok()?;
    let second: u32 = time_parts.next()?.parse().ok()?;
    let days = days_from_civil(year, month, day)?;
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .saturating_mul(86_400)
        .saturating_add(u64::from(hour) * 3_600)
        .saturating_add(u64::from(minute) * 60)
        .saturating_add(u64::from(second));
    let mut nanos = 0_u32;
    if !frac.is_empty() {
        let digits: String = frac.chars().take(9).filter(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        let padded = format!("{digits:0<9}");
        nanos = padded.parse().ok()?;
    }
    Some(u128::from(secs) * 1_000_000_000 + u128::from(nanos))
}

fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = (year - era * 400) as u32;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(i64::from(era) * 146_097 + i64::from(doe) - 719_468)
}

fn sandbox_io(path: &Path) -> bool {
    e2b_active() && !host_private_attachment(path)
}

/// Reads bytes from the selected execution world.
pub async fn read_bytes(path: &Path, max_bytes: u64) -> io::Result<Vec<u8>> {
    if sandbox_io(path) {
        if current_world().await.is_none() {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        }
        return crate::e2b::host::sandbox_read_bytes(&path.to_string_lossy(), max_bytes)
            .await
            .map_err(|error| io::Error::other(error.to_string()));
    }
    let data = tokio::fs::read(path).await?;
    if data.len() as u64 > max_bytes {
        return Err(io::Error::other(format!(
            "file exceeds the {max_bytes}-byte limit"
        )));
    }
    Ok(data)
}

/// Writes a tool path in the selected execution world.
pub async fn write_text(path: &Path, content: &str) -> io::Result<()> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        return world
            .mount
            .fs
            .write_text(&path.to_string_lossy(), content)
            .await
            .map(|_| ())
            .map_err(|error| io::Error::other(error.to_string()));
    }
    tokio::fs::write(path, content).await
}

/// Whether a tool path exists in the selected execution world.
pub async fn exists(path: &Path) -> bool {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return false;
        };
        return world
            .mount
            .fs
            .exists(&path.to_string_lossy())
            .await
            .unwrap_or(false);
    }
    path.exists()
}

/// Whether a tool path is a directory in the selected execution world.
pub async fn is_dir(path: &Path) -> bool {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return false;
        };
        return world
            .mount
            .fs
            .lstat(&path.to_string_lossy(), None)
            .await
            .ok()
            .flatten()
            .is_some_and(|info| info.file_type == crate::fs::FsType::Directory);
    }
    path.is_dir()
}

/// Creates parent directories in the selected execution world.
pub async fn create_dir_all(path: &Path) -> io::Result<()> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        return world
            .mount
            .fs
            .make_dir(&path.to_string_lossy())
            .await
            .map_err(|error| io::Error::other(error.to_string()));
    }
    tokio::fs::create_dir_all(path).await
}

/// Removes a file in the selected execution world.
pub async fn remove_file(path: &Path) -> io::Result<()> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        return world
            .mount
            .fs
            .remove_path(&path.to_string_lossy())
            .await
            .map_err(|error| io::Error::other(error.to_string()));
    }
    tokio::fs::remove_file(path).await
}

/// Lists directory names in the selected execution world.
pub async fn list_dir(path: &Path) -> io::Result<Vec<String>> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        return world
            .mount
            .fs
            .list_dir(&path.to_string_lossy())
            .await
            .map_err(|error| io::Error::other(error.to_string()));
    }
    let mut entries = tokio::fs::read_dir(path).await?;
    let mut names = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// Metadata kind for `str_replace_editor` view.
pub async fn metadata_is_dir(path: &Path) -> io::Result<bool> {
    if sandbox_io(path) {
        let Some(world) = current_world().await else {
            return Err(io::Error::other("E2B filesystem is unavailable"));
        };
        let listed = world
            .mount
            .fs
            .lstat(&path.to_string_lossy(), None)
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
        return match listed {
            Some(info) if info.file_type == crate::fs::FsType::Directory => Ok(true),
            Some(_) => Ok(false),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "not found")),
        };
    }
    tokio::fs::metadata(path)
        .await
        .map(|metadata| metadata.is_dir())
}

/// After a lexical resolve, refuse a sandbox path whose real target leaves the workspace.
pub async fn assert_file_contained(workspace: &Path, path: &Path, raw: &str) -> Result<(), String> {
    if !e2b_active() {
        return Ok(());
    }
    let Some(world) = current_world().await else {
        return Err("E2B filesystem is unavailable".to_owned());
    };
    let root = match world
        .mount
        .fs
        .resolve_target(&workspace.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => workspace.to_path_buf(),
    };
    let real = match world
        .mount
        .fs
        .resolve_target(&path.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => return Ok(()),
    };
    if !crate::workspace::path::contains(&root, &real) {
        return Err(format!("`file_path` = `{raw}` is outside the workspace"));
    }
    Ok(())
}

/// Search-root containment against the sandbox workspace.
pub async fn assert_search_contained(
    workspace: &Path,
    path: &Path,
    raw: &str,
) -> Result<(), String> {
    if !e2b_active() {
        return Ok(());
    }
    let Some(world) = current_world().await else {
        return Err("E2B filesystem is unavailable".to_owned());
    };
    let root = match world
        .mount
        .fs
        .resolve_target(&workspace.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => workspace.to_path_buf(),
    };
    let real = match world
        .mount
        .fs
        .resolve_target(&path.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => path.to_path_buf(),
    };
    if !crate::workspace::path::contains(&root, &real) {
        return Err(format!("`path` = `{raw}` is outside the workspace"));
    }
    Ok(())
}

/// Canonical sandbox workspace root, or the lexical spelling.
pub async fn sandbox_boundary(workspace: &Path) -> PathBuf {
    let Some(world) = current_world().await else {
        return workspace.to_path_buf();
    };
    match world
        .mount
        .fs
        .resolve_target(&workspace.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => workspace.to_path_buf(),
    }
}

/// Canonical sandbox path, or the lexical spelling.
pub async fn sandbox_real(path: &Path) -> PathBuf {
    let Some(world) = current_world().await else {
        return path.to_path_buf();
    };
    match world
        .mount
        .fs
        .resolve_target(&path.to_string_lossy(), None)
        .await
    {
        Ok(target) => PathBuf::from(E2BFileSystem::process_path(&target)),
        Err(_) => path.to_path_buf(),
    }
}

/// Runs a bash command in the sandbox with the local tool's cancel and timeout.
pub async fn run_bash(
    command: &str,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let Some(world) = current_world().await else {
        return Err(ExecError::Spawn {
            program: "bash".to_owned(),
            source: io::Error::other("E2B filesystem is unavailable"),
        });
    };
    let handle = world
        .mount
        .subprocess
        .spawn(SpawnSpec {
            argv: vec!["/bin/bash".to_owned(), "-c".to_owned(), command.to_owned()],
            cwd: Some(cwd.to_string_lossy().into_owned()),
            grace_ms: 1_000,
            ..SpawnSpec::default()
        })
        .await
        .map_err(|error| ExecError::Spawn {
            program: "bash".to_owned(),
            source: io::Error::other(error.to_string()),
        })?;
    let timeout_secs = timeout.as_secs().max(1);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = handle.terminate().await;
            Err(ExecError::Cancelled)
        }
        () = tokio::time::sleep(timeout) => {
            let _ = handle.terminate().await;
            Err(ExecError::Timeout { seconds: timeout_secs })
        }
        waited = handle.wait() => {
            let code = waited.map_err(|error| ExecError::Spawn {
                program: "bash".to_owned(),
                source: io::Error::other(error.to_string()),
            })?;
            Ok(ExecOutput {
                stdout: String::from_utf8_lossy(&handle.stdout().await).into_owned(),
                stderr: String::from_utf8_lossy(&handle.stderr().await).into_owned(),
                code,
            })
        }
    }
}

/// Runs a sandbox command and returns stdout, used by glob/grep.
pub async fn run_search(
    command: &str,
    cwd: &Path,
) -> Result<(Option<i32>, String, String), String> {
    let spelled = format!(
        "cd {} && {command}",
        crate::e2b::quote_e2b_shell_arg(&cwd.to_string_lossy())
    );
    run_command(&spelled).await
}

/// Starts a sandbox process and returns immediately.
pub async fn spawn_argv(
    argv: Vec<String>,
    cwd: &Path,
) -> Result<crate::e2b::subprocess::SpawnHandle, String> {
    let Some(world) = current_world().await else {
        return Err("E2B filesystem is unavailable".to_owned());
    };
    world
        .mount
        .subprocess
        .spawn(SpawnSpec {
            argv,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            grace_ms: 1_000,
            ..SpawnSpec::default()
        })
        .await
        .map_err(|error| error.to_string())
}

/// Resolves an executable inside the sandbox.
pub async fn resolve_executable(command: &str) -> Result<String, String> {
    let Some(world) = current_world().await else {
        return Err("E2B filesystem is unavailable".to_owned());
    };
    world
        .mount
        .subprocess
        .resolve_executable(command, None)
        .await
        .map_err(|error| error.to_string())
}

/// Runs argv in the sandbox with the local tool's cancel and timeout.
pub async fn run_argv(
    argv: Vec<String>,
    cwd: &Path,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<ExecOutput, ExecError> {
    if cancel.is_cancelled() {
        return Err(ExecError::Cancelled);
    }
    let program = argv
        .first()
        .cloned()
        .unwrap_or_else(|| "command".to_owned());
    let handle = spawn_argv(argv, cwd)
        .await
        .map_err(|error| ExecError::Spawn {
            program: program.clone(),
            source: io::Error::other(error),
        })?;
    let timeout_secs = timeout.as_secs().max(1);
    tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = handle.terminate().await;
            Err(ExecError::Cancelled)
        }
        () = tokio::time::sleep(timeout) => {
            let _ = handle.terminate().await;
            Err(ExecError::Timeout { seconds: timeout_secs })
        }
        waited = handle.wait() => {
            let code = waited.map_err(|error| ExecError::Spawn {
                program,
                source: io::Error::other(error.to_string()),
            })?;
            Ok(ExecOutput {
                stdout: String::from_utf8_lossy(&handle.stdout().await).into_owned(),
                stderr: String::from_utf8_lossy(&handle.stderr().await).into_owned(),
                code,
            })
        }
    }
}

/// Runs a sandbox command line in the remote cwd.
pub async fn run_command(command: &str) -> Result<(Option<i32>, String, String), String> {
    let Some(world) = current_world().await else {
        return Err("E2B filesystem is unavailable".to_owned());
    };
    match world.mount.subprocess.run(command).await {
        Ok(result) => Ok((result.exit_code, result.stdout, result.stderr)),
        Err(error) => Err(error.to_string()),
    }
}

/// Sync read used by observation checks.
#[must_use]
pub fn read_to_string_blocking(path: &Path) -> Option<String> {
    if !e2b_active() {
        return std::fs::read_to_string(path).ok();
    }
    let path = path.to_path_buf();
    crate::e2b::host::block_on(async move { read_to_string(&path).await.ok() })
}

/// Sync exists used by observation checks.
#[must_use]
pub fn exists_blocking(path: &Path) -> bool {
    if !sandbox_io(path) {
        return path.exists();
    }
    let path = path.to_path_buf();
    crate::e2b::host::block_on(async move { exists(&path).await })
}
