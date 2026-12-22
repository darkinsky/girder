//! Session-scoped regular-file resolution for `present` and Host open routes.
//!
//! Paths go through the same filesystem provider the rest of Host file access uses:
//! home expansion, Session working directory, `lstat` without following the final
//! component, then a canonical regular-file check. A process-cwd lookup is not a
//! substitute when the Session maps a different workspace.

use std::path::{Path, PathBuf};

use crate::fs::{FileSystem, LocalFileSystem};

/// Why a declared path cannot be opened as a regular file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionFileError {
    /// The path is missing, or a relative path has no Session directory to join.
    NotFound,
    /// The final component is a symlink, directory, or other non-file.
    NotRegular,
    /// The filesystem provider could not map the path onto this Host.
    Unmapped,
}

/// Resolves `declared` against the Session working directory and requires a regular file.
///
/// A relative path with no `cwd` is unmapped rather than joined onto the process cwd.
/// The final component is inspected with `lstat` semantics so a symlink is refused even
/// when its target is a regular file.
///
/// # Errors
///
/// Returns [`SessionFileError`] when the path is missing, not a regular file, or cannot
/// be mapped onto an absolute Host path.
pub async fn resolve_session_regular_file(
    cwd: Option<&Path>,
    declared: &str,
) -> Result<PathBuf, SessionFileError> {
    if declared.trim().is_empty() || declared.contains('\0') {
        return Err(SessionFileError::NotFound);
    }
    let fs = LocalFileSystem;
    let target = fs.resolve(declared, cwd);
    let resolved = PathBuf::from(&target.display_path);
    if !resolved.is_absolute() {
        return Err(if cwd.is_none() {
            SessionFileError::NotFound
        } else {
            SessionFileError::Unmapped
        });
    }
    match tokio::fs::symlink_metadata(&resolved).await {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(SessionFileError::NotRegular);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(SessionFileError::NotFound);
        }
        Err(_) => return Err(SessionFileError::NotFound),
    }
    let real = tokio::fs::canonicalize(&resolved)
        .await
        .map_err(|_| SessionFileError::NotFound)?;
    if !real.is_absolute() {
        return Err(SessionFileError::Unmapped);
    }
    let metadata = tokio::fs::metadata(&real)
        .await
        .map_err(|_| SessionFileError::NotFound)?;
    if !metadata.is_file() {
        return Err(SessionFileError::NotRegular);
    }
    Ok(real)
}

/// Working directory recorded on a Session log, preferring the latest root change.
#[must_use]
pub fn cwd_from_events(events: &[crate::session::SessionEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| match event {
        crate::session::SessionEvent::WorkspaceRootChange { cwd } if !cwd.is_empty() => {
            Some(cwd.clone())
        }
        _ => None,
    })
}
