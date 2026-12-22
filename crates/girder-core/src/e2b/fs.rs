//! E2B filesystem adapter (`@deepseek-ai/dsh-fs-e2b` alignment).
//!
//! Paths and contents stay inside the shared sandbox owned by [`crate::e2b::Runtime`].
//! When E2B is selected this type is the [`crate::fs::FileSystem`] tools and workspace RPC use.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::e2b::envd::{self, EntryInfo};
use crate::e2b::{E2BError, Runtime, posix_resolve, quote_e2b_shell_arg};
use crate::fs::{
    FileSystem, FsDirEntry, FsError, FsInfo, FsTarget, FsTargetKey, FsType, FsVersion,
};

const BINARY_SAMPLE_BYTES: usize = 8192;

/// How a write should treat an existing target (DSH `expected` / `checkWriteIntent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteIntent {
    /// Atomic overwrite (or create).
    Overwrite,
    /// Refuse if the target already exists (`createIfAbsent` / `ln -T`).
    CreateIfAbsent,
    /// Refuse unless the current version token matches.
    ReplaceIfVersion(String),
}

/// Remote filesystem backend sharing the sandbox owned by `Runtime`.
#[derive(Clone)]
pub struct E2BFileSystem {
    runtime: Arc<Runtime>,
    locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
}

impl std::fmt::Debug for E2BFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BFileSystem")
            .field("cwd", &self.runtime.cwd())
            .finish()
    }
}

/// Edit request matching upstream `FsEditRequest`.
#[derive(Clone, Debug)]
pub struct EditRequest {
    /// Text to find, after CRLF normalisation.
    pub old_string: String,
    /// Replacement text.
    pub new_string: String,
    /// Replace every match.
    pub replace_all: bool,
}

impl E2BFileSystem {
    /// Builds an adapter over a shared runtime.
    #[must_use]
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self {
            runtime,
            locks: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn with_lock<T, F, Fut>(&self, target_key: &str, operation: F) -> Result<T, E2BError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E2BError>>,
    {
        let gate = {
            let mut map = self.locks.lock().await;
            Arc::clone(
                map.entry(target_key.to_owned())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _guard = gate.lock().await;
        operation().await
    }

    /// POSIX resolve against the runtime cwd. Empty / NUL paths fail closed.
    pub fn resolve_display(&self, path: &str, cwd: Option<&str>) -> Result<String, E2BError> {
        if path.trim().is_empty() || path.contains('\0') {
            return Err(E2BError::Protocol(
                "file_path must be a non-empty string".to_owned(),
            ));
        }
        Ok(posix_resolve(cwd.unwrap_or(self.runtime.cwd()), path))
    }

    /// Remote `realpath -mz` identity.
    pub async fn canonical_path(&self, path: &str) -> Result<String, E2BError> {
        let display = self.resolve_display(path, None)?;
        self.canonical_display(&display).await
    }

    async fn canonical_display(&self, display: &str) -> Result<String, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let cmd = format!(
            "set -o pipefail; realpath -mz -- {} | base64 -w0",
            quote_e2b_shell_arg(display)
        );
        let result = envd::run_control(self.runtime.as_ref(), &info, &cmd, &[]).await?;
        if !result.is_success() {
            let detail = if result.stderr.trim().is_empty() {
                result.stdout
            } else {
                result.stderr
            };
            return Err(E2BError::Protocol(detail));
        }
        decode_canonical_path(result.stdout.trim())
    }

    /// Resolves to a canonical target, matching upstream async `resolve`.
    pub async fn resolve_target(&self, path: &str, cwd: Option<&str>) -> Result<FsTarget, FsError> {
        let display = self
            .resolve_display(path, cwd)
            .map_err(|error| fs_error_from_e2b(error, path))?;
        let key = self
            .canonical_display(&display)
            .await
            .map_err(|error| map_fs_error(error, "resolve", &display))?;
        Ok(FsTarget {
            key: FsTargetKey(key),
            display_path: display,
        })
    }

    /// Process path is the canonical target key.
    #[must_use]
    pub fn process_path(target: &FsTarget) -> &str {
        &target.key.0
    }

    /// `file://` URL for a canonical process path.
    pub fn file_url(target: &FsTarget) -> Result<String, E2BError> {
        let path = Self::process_path(target);
        if !path.starts_with('/') {
            return Err(E2BError::Protocol(format!(
                "fs-e2b: expected an absolute process path: {path:?}"
            )));
        }
        let encoded = path
            .split('/')
            .map(encode_uri_component)
            .collect::<Vec<_>>()
            .join("/");
        Ok(format!("file://{encoded}"))
    }

    /// Whether `child` is `parent` or nested under it, using process paths.
    #[must_use]
    pub fn contains(parent: &FsTarget, child: &FsTarget) -> bool {
        let relative = posix_relative(Self::process_path(parent), Self::process_path(child));
        relative.is_empty()
            || (relative != ".." && !relative.starts_with("../") && !relative.starts_with('/'))
    }

    async fn probe(&self, path: &str) -> Result<Option<EntryInfo>, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        match envd::stat(self.runtime.as_ref(), &info, path).await {
            Ok(entry) => Ok(Some(entry)),
            Err(E2BError::NotFound(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// `lstat`: does not follow the last symlink.
    pub async fn lstat(&self, path: &str, cwd: Option<&str>) -> Result<Option<FsInfo>, E2BError> {
        let display = self.resolve_display(path, cwd)?;
        let Some(entry) = self.probe(&display).await? else {
            return Ok(None);
        };
        let mut info = entry_fs_info(&entry);
        if entry.symlink_target.is_some() {
            info.file_type = FsType::Symlink;
        }
        Ok(Some(info))
    }

    async fn require_regular(&self, target: &FsTarget) -> Result<FsInfo, FsError> {
        match self.stat_entry(target).await? {
            None => Err(FsError::Missing {
                path: target.display_path.clone(),
            }),
            Some(info) if info.file_type != FsType::File => Err(FsError::WrongType {
                path: target.display_path.clone(),
                expected: FsType::File,
                actual: info.file_type,
            }),
            Some(info) => Ok(info),
        }
    }

    async fn stat_entry(&self, target: &FsTarget) -> Result<Option<FsInfo>, FsError> {
        let path = if target.key.0.starts_with('/') {
            target.key.0.clone()
        } else {
            self.canonical_display(&target.display_path)
                .await
                .map_err(|error| map_fs_error(error, "stat", &target.display_path))?
        };
        match self.probe(&path).await {
            Ok(Some(entry)) => Ok(Some(entry_fs_info(&entry))),
            Ok(None) => Ok(None),
            Err(error) => Err(map_fs_error(error, "stat", &target.display_path)),
        }
    }

    /// Reads text, rejecting binary / invalid UTF-8 with `FS_NOT_TEXT`.
    pub async fn read_text_path(&self, path: &str) -> Result<String, E2BError> {
        let target = self
            .resolve_target(path, None)
            .await
            .map_err(|error| E2BError::Protocol(error.to_string()))?;
        self.read_text_target(&target, None)
            .await
            .map_err(|error| E2BError::Protocol(error.to_string()))
    }

    async fn read_streamed(
        &self,
        target: &FsTarget,
        cancel: Option<&CancellationToken>,
        max_bytes: Option<u64>,
        range: Option<(usize, usize)>,
    ) -> Result<Vec<u8>, FsError> {
        check_cancel(cancel)?;
        let sandbox = self
            .runtime
            .get_sandbox()
            .await
            .map_err(|error| map_fs_error(error, "read", &target.display_path))?;
        let mut collected = Vec::new();
        let mut seen = 0usize;
        let path = Self::process_path(target).to_owned();
        let display = target.display_path.clone();
        envd::read_file_stream(self.runtime.as_ref(), &sandbox, &path, cancel, |chunk| {
            if let Some((offset, length)) = range {
                let start = seen;
                seen = seen.saturating_add(chunk.len());
                if seen <= offset {
                    return Ok(true);
                }
                let from = offset.saturating_sub(start);
                let already = collected.len();
                if already >= length {
                    return Ok(false);
                }
                let take = (length - already).min(chunk.len().saturating_sub(from));
                collected.extend_from_slice(&chunk[from..from + take]);
                return Ok(collected.len() < length);
            }
            collected.extend_from_slice(chunk);
            if let Some(limit) = max_bytes
                && collected.len() as u64 > limit
            {
                return Err(E2BError::Protocol(format!(
                    "cannot read \"{display}\": content exceeds the {limit}-byte limit"
                )));
            }
            Ok(true)
        })
        .await
        .map_err(|error| map_fs_error(error, "read", &target.display_path))?;
        check_cancel(cancel)?;
        Ok(collected)
    }

    async fn read_text_target(
        &self,
        target: &FsTarget,
        cancel: Option<&CancellationToken>,
    ) -> Result<String, FsError> {
        check_cancel(cancel)?;
        self.require_regular(target).await?;
        let bytes = self.read_streamed(target, cancel, None, None).await?;
        decode_text(&bytes, &target.display_path, BINARY_SAMPLE_BYTES)
    }

    /// Reads at most `max_bytes`, refusing overflow with `FS_TOO_LARGE`.
    pub async fn read_bytes_limited(
        &self,
        target: &FsTarget,
        max_bytes: u64,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FsError> {
        check_cancel(cancel)?;
        let info = self.require_regular(target).await?;
        if info.size > max_bytes {
            return Err(FsError::TooLarge {
                path: target.display_path.clone(),
                size: info.size,
                limit: max_bytes,
            });
        }
        let bytes = self
            .read_streamed(target, cancel, Some(max_bytes), None)
            .await
            .map_err(|error| match error {
                FsError::Io { source, path } if source.to_string().contains("exceeds the") => {
                    FsError::TooLarge {
                        path,
                        size: max_bytes.saturating_add(1),
                        limit: max_bytes,
                    }
                }
                other => other,
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(FsError::TooLarge {
                path: target.display_path.clone(),
                size: bytes.len() as u64,
                limit: max_bytes,
            });
        }
        Ok(bytes)
    }

    /// Streams decoded UTF-8 text after the same binary / UTF-8 checks as `readText`.
    pub async fn stream_text(
        &self,
        target: &FsTarget,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<String>, FsError> {
        check_cancel(cancel)?;
        self.require_regular(target).await?;
        let bytes = self.read_streamed(target, cancel, None, None).await?;
        let text = decode_text(&bytes, &target.display_path, BINARY_SAMPLE_BYTES)?;
        if text.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(vec![text])
        }
    }

    /// Byte-range read. Length 0 returns empty.
    pub async fn read_byte_range(
        &self,
        target: &FsTarget,
        offset: usize,
        length: usize,
        cancel: Option<&CancellationToken>,
    ) -> Result<Vec<u8>, FsError> {
        check_cancel(cancel)?;
        self.require_regular(target).await?;
        if length == 0 {
            return Ok(Vec::new());
        }
        self.read_streamed(target, cancel, None, Some((offset, length)))
            .await
    }

    /// Lists a directory with stable name order and symlink re-canonicalization.
    pub async fn list_dir_entries(&self, target: &FsTarget) -> Result<Vec<ListedEntry>, E2BError> {
        match self.stat_entry(target).await {
            Ok(None) => {
                return Err(E2BError::NotFound(format!(
                    "cannot list \"{}\": not found",
                    target.display_path
                )));
            }
            Ok(Some(info)) if info.file_type != FsType::Directory => {
                return Err(E2BError::Protocol(format!(
                    "cannot list \"{}\": not a directory",
                    target.display_path
                )));
            }
            Ok(Some(_)) => {}
            Err(error) => return Err(E2BError::Protocol(error.to_string())),
        }
        let info = self.runtime.get_sandbox().await?;
        let listed =
            envd::list_dir(self.runtime.as_ref(), &info, Self::process_path(target)).await?;
        let mut entries = Vec::new();
        for entry in listed {
            let display_path = format!(
                "{}/{}",
                target.display_path.trim_end_matches('/'),
                entry.name
            );
            let canonical = if entry.symlink_target.is_some() {
                self.canonical_display(&entry.path).await?
            } else {
                entry.path.clone()
            };
            let resolved = if entry.symlink_target.is_some() {
                self.probe(&canonical).await?
            } else {
                Some(entry.clone())
            };
            entries.push(ListedEntry {
                name: entry.name,
                file_type: resolved
                    .as_ref()
                    .map(entry_fs_type)
                    .unwrap_or(FsType::Other),
                target: FsTarget {
                    key: FsTargetKey(canonical),
                    display_path,
                },
                version: resolved.as_ref().map(entry_version),
                size: resolved
                    .as_ref()
                    .filter(|item| entry_fs_type(item) == FsType::File)
                    .map(|item| item.size),
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(entries)
    }

    /// Writes text through the locked atomic path.
    pub async fn write_text(&self, path: &str, content: &str) -> Result<String, E2BError> {
        self.write_with_intent(path, content.as_bytes(), WriteIntent::Overwrite)
            .await
    }

    /// Writes bytes through the locked atomic path.
    pub async fn write_bytes(&self, path: &str, content: &[u8]) -> Result<String, E2BError> {
        self.write_with_intent(path, content, WriteIntent::Overwrite)
            .await
    }

    /// Locked write with DSH-style intent.
    pub async fn write_with_intent(
        &self,
        path: &str,
        content: &[u8],
        intent: WriteIntent,
    ) -> Result<String, E2BError> {
        let target = self
            .resolve_target(path, None)
            .await
            .map_err(|error| E2BError::Protocol(error.to_string()))?;
        let remote = target.key.0.clone();
        let display = target.display_path.clone();
        let content = content.to_vec();
        self.with_lock(&remote, || async {
            self.write_atomic_locked(&display, &remote, &content, intent)
                .await
        })
        .await
    }

    async fn write_atomic_locked(
        &self,
        display: &str,
        remote: &str,
        content: &[u8],
        intent: WriteIntent,
    ) -> Result<String, E2BError> {
        let sandbox = self.runtime.get_sandbox().await?;
        let existing = self.probe(remote).await?;
        if let Some(entry) = &existing
            && entry_fs_type(entry) != FsType::File
        {
            return Err(E2BError::Protocol(format!(
                "cannot write \"{display}\": not a regular file"
            )));
        }
        match &intent {
            WriteIntent::CreateIfAbsent if existing.is_some() => {
                return Err(E2BError::Protocol(format!(
                    "cannot overwrite existing \"{display}\" without reading it first"
                )));
            }
            WriteIntent::ReplaceIfVersion(expected) => {
                let current = existing.as_ref().map(entry_version);
                if current.as_ref().map(|version| version.0.as_str()) != Some(expected.as_str()) {
                    return Err(E2BError::Protocol(format!(
                        "cannot write \"{display}\": file changed since it was read"
                    )));
                }
            }
            WriteIntent::Overwrite | WriteIntent::CreateIfAbsent => {}
        }
        let parent = remote
            .rsplit_once('/')
            .map(|(parent, _)| {
                if parent.is_empty() {
                    "/".to_owned()
                } else {
                    parent.to_owned()
                }
            })
            .unwrap_or_else(|| "/".to_owned());
        let version_id = uuid_like();
        let staging = format!("{parent}/.dsh-{version_id}.tmp");
        let temporary = format!("{staging}/content");
        let created = envd::make_dir(self.runtime.as_ref(), &sandbox, &staging).await?;
        if !created {
            return Err(E2BError::Protocol(
                "private staging directory already exists".to_owned(),
            ));
        }
        let cleanup = |runtime: Arc<Runtime>,
                       sandbox: Arc<crate::e2b::SandboxInfo>,
                       staging: String| async move {
            let _ = envd::remove(runtime.as_ref(), sandbox.as_ref(), &staging).await;
        };
        if let Err(error) = self
            .control_ok(
                &sandbox,
                &format!("chmod 700 -- {}", quote_e2b_shell_arg(&staging)),
            )
            .await
        {
            cleanup(Arc::clone(&self.runtime), Arc::clone(&sandbox), staging).await;
            return Err(error);
        }
        if let Err(error) = envd::write_file(
            self.runtime.as_ref(),
            &sandbox,
            &temporary,
            content,
            Some(&version_id),
        )
        .await
        {
            cleanup(Arc::clone(&self.runtime), Arc::clone(&sandbox), staging).await;
            return Err(error);
        }
        let mode = existing
            .as_ref()
            .map(|entry| entry.mode & 0o777)
            .unwrap_or(0o600);
        if let Err(error) = self
            .control_ok(
                &sandbox,
                &format!("chmod {mode:o} -- {}", quote_e2b_shell_arg(&temporary)),
            )
            .await
        {
            cleanup(Arc::clone(&self.runtime), Arc::clone(&sandbox), staging).await;
            return Err(error);
        }
        let create_if_absent = matches!(intent, WriteIntent::CreateIfAbsent);
        let commit = if create_if_absent {
            let staged = envd::stat(self.runtime.as_ref(), &sandbox, &temporary).await?;
            let publication = envd::run_control(
                self.runtime.as_ref(),
                &sandbox,
                &format!(
                    "if ln -T -- {} {}; then printf created; elif test -e {} || test -L {}; then printf exists; else exit 1; fi",
                    quote_e2b_shell_arg(&temporary),
                    quote_e2b_shell_arg(remote),
                    quote_e2b_shell_arg(remote),
                    quote_e2b_shell_arg(remote)
                ),
                &[],
            )
            .await;
            match publication {
                Ok(result) if result.stdout.trim() == "created" => {
                    let mut committed = staged;
                    committed.name = remote.rsplit('/').next().unwrap_or(remote).to_owned();
                    committed.path = remote.to_owned();
                    Ok(committed)
                }
                Ok(result) if result.stdout.trim() == "exists" => Err(E2BError::Protocol(format!(
                    "cannot overwrite existing \"{display}\" without reading it first"
                ))),
                Ok(result) => Err(E2BError::Protocol(format!(
                    "guarded create returned an invalid publication result: {}",
                    result.stdout
                ))),
                Err(error) => Err(error),
            }
        } else {
            envd::rename(self.runtime.as_ref(), &sandbox, &temporary, remote).await
        };
        match commit {
            Ok(entry) => {
                let _ = envd::remove(self.runtime.as_ref(), &sandbox, &staging).await;
                Ok(entry_version(&entry).0)
            }
            Err(error) => {
                let _ = envd::remove(self.runtime.as_ref(), &sandbox, &staging).await;
                Err(error)
            }
        }
    }

    async fn control_ok(
        &self,
        sandbox: &crate::e2b::SandboxInfo,
        command: &str,
    ) -> Result<envd::CommandResult, E2BError> {
        let result = envd::run_control(self.runtime.as_ref(), sandbox, command, &[]).await?;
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

    /// Literal edit with CRLF restoration and stale-version errors.
    pub async fn edit_text(
        &self,
        path: &str,
        edit: &EditRequest,
        expected: Option<&str>,
    ) -> Result<(String, String, String), E2BError> {
        let target = self
            .resolve_target(path, None)
            .await
            .map_err(|error| E2BError::Protocol(error.to_string()))?;
        let remote = target.key.0.clone();
        let display = target.display_path.clone();
        self.with_lock(&remote, || async {
            let existing = self.probe(&remote).await?;
            let Some(existing) = existing else {
                return Err(E2BError::Protocol(format!(
                    "cannot edit \"{display}\": file changed since it was read"
                )));
            };
            if entry_fs_type(&existing) != FsType::File {
                return Err(E2BError::Protocol(format!(
                    "cannot edit \"{display}\": not a regular file"
                )));
            }
            if let Some(expected) = expected
                && entry_version(&existing).0 != expected
            {
                return Err(E2BError::Protocol(format!(
                    "cannot edit \"{display}\": file changed since it was read"
                )));
            }
            let bytes = self
                .read_streamed(&target, None, None, None)
                .await
                .map_err(|error| E2BError::Protocol(error.to_string()))?;
            let raw = decode_text(&bytes, &display, bytes.len())
                .map_err(|error| E2BError::Protocol(error.to_string()))?;
            let before = normalize_line_endings(&raw);
            let after = literal_edit(&before, edit, &display)?;
            let storage = restore_line_endings(&after, detects_crlf(&raw));
            let version = self
                .write_atomic_locked(
                    &display,
                    &remote,
                    storage.as_bytes(),
                    WriteIntent::Overwrite,
                )
                .await?;
            Ok((version, before, after))
        })
        .await
    }

    /// Version token for a path (`e2b:<sha256>`), when the path exists.
    pub async fn version_of(&self, path: &str) -> Result<Option<String>, E2BError> {
        let remote = self.canonical_path(path).await?;
        Ok(self
            .probe(&remote)
            .await?
            .map(|entry| entry_version(&entry).0))
    }

    /// Creates a remote directory.
    pub async fn make_dir(&self, path: &str) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.resolve_display(path, None)?;
        envd::make_dir(self.runtime.as_ref(), &info, &remote)
            .await
            .map(|_| ())
    }

    /// Removes a remote path.
    pub async fn remove_path(&self, path: &str) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.canonical_path(path).await?;
        envd::remove(self.runtime.as_ref(), &info, &remote).await
    }

    /// Lists names in a directory.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<String>, E2BError> {
        let target = self
            .resolve_target(path, None)
            .await
            .map_err(|error| E2BError::Protocol(error.to_string()))?;
        Ok(self
            .list_dir_entries(&target)
            .await?
            .into_iter()
            .map(|entry| entry.name)
            .collect())
    }

    /// Whether a path exists.
    pub async fn exists(&self, path: &str) -> Result<bool, E2BError> {
        let display = self.resolve_display(path, None)?;
        Ok(self.probe(&display).await?.is_some())
    }

    /// Remote modified time from envd `Stat`, when the entry exists.
    pub async fn modified_time(
        &self,
        path: &str,
        cwd: Option<&str>,
    ) -> Result<Option<String>, E2BError> {
        let display = self.resolve_display(path, cwd)?;
        Ok(self
            .probe(&display)
            .await?
            .and_then(|entry| entry.modified_time))
    }
}

/// One listed directory entry with canonical identity.
#[derive(Clone, Debug)]
pub struct ListedEntry {
    /// Base name.
    pub name: String,
    /// Resolved type.
    pub file_type: FsType,
    /// Canonical target.
    pub target: FsTarget,
    /// Version when the resolved entry exists.
    pub version: Option<FsVersion>,
    /// Size for regular files.
    pub size: Option<u64>,
}

impl FileSystem for E2BFileSystem {
    fn resolve(&self, path: &str, cwd: Option<&Path>) -> FsTarget {
        let cwd = cwd
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.runtime.cwd().to_owned());
        let display = posix_resolve(&cwd, path);
        FsTarget {
            key: FsTargetKey(display.clone()),
            display_path: display,
        }
    }

    fn stat(
        &self,
        target: &FsTarget,
        cancel: CancellationToken,
    ) -> BoxFut<Result<Option<FsInfo>, FsError>> {
        let this = self.clone();
        let target = target.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled);
            }
            let resolved = this
                .resolve_target(&target.display_path, None)
                .await
                .map_err(|error| map_fs_error_display(error, &target.display_path))?;
            this.stat_entry(&resolved).await
        })
    }

    fn read_text(
        &self,
        target: &FsTarget,
        cancel: CancellationToken,
    ) -> BoxFut<Result<String, FsError>> {
        let this = self.clone();
        let target = target.clone();
        Box::pin(async move {
            let resolved = this
                .resolve_target(&target.display_path, None)
                .await
                .map_err(|error| map_fs_error_display(error, &target.display_path))?;
            this.read_text_target(&resolved, Some(&cancel)).await
        })
    }

    fn read_bytes(
        &self,
        target: &FsTarget,
        limit: u64,
        cancel: CancellationToken,
    ) -> BoxFut<Result<Vec<u8>, FsError>> {
        let this = self.clone();
        let target = target.clone();
        Box::pin(async move {
            let resolved = this
                .resolve_target(&target.display_path, None)
                .await
                .map_err(|error| map_fs_error_display(error, &target.display_path))?;
            this.read_bytes_limited(&resolved, limit, Some(&cancel))
                .await
        })
    }

    fn list_dir(
        &self,
        target: &FsTarget,
        cancel: CancellationToken,
    ) -> BoxFut<Result<Vec<FsDirEntry>, FsError>> {
        let this = self.clone();
        let target = target.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled);
            }
            let resolved = this
                .resolve_target(&target.display_path, None)
                .await
                .map_err(|error| map_fs_error_display(error, &target.display_path))?;
            let entries = this
                .list_dir_entries(&resolved)
                .await
                .map_err(|error| map_fs_error(error, "list", &target.display_path))?;
            Ok(entries
                .into_iter()
                .map(|entry| FsDirEntry {
                    name: entry.name,
                    file_type: entry.file_type,
                })
                .collect())
        })
    }

    fn write_text(
        &self,
        target: &FsTarget,
        contents: &str,
        expected: Option<&FsVersion>,
        cancel: CancellationToken,
    ) -> BoxFut<Result<FsVersion, FsError>> {
        let this = self.clone();
        let target = target.clone();
        let contents = contents.to_owned();
        let expected = expected.cloned();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled);
            }
            let intent = match expected {
                None => WriteIntent::CreateIfAbsent,
                Some(version) => WriteIntent::ReplaceIfVersion(version.0),
            };
            let version = this
                .write_with_intent(&target.display_path, contents.as_bytes(), intent)
                .await
                .map_err(|error| map_fs_error(error, "write", &target.display_path))?;
            Ok(FsVersion(version))
        })
    }

    fn remove(
        &self,
        target: &FsTarget,
        expected: &FsVersion,
        cancel: CancellationToken,
    ) -> BoxFut<Result<(), FsError>> {
        let this = self.clone();
        let target = target.clone();
        let expected = expected.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(FsError::Cancelled);
            }
            let resolved = this
                .resolve_target(&target.display_path, None)
                .await
                .map_err(|error| map_fs_error_display(error, &target.display_path))?;
            let current = this
                .stat_entry(&resolved)
                .await?
                .ok_or_else(|| FsError::Missing {
                    path: target.display_path.clone(),
                })?;
            if current.version != expected {
                return Err(FsError::Stale {
                    path: target.display_path.clone(),
                    expected,
                    actual: current.version,
                });
            }
            this.remove_path(&resolved.key.0)
                .await
                .map_err(|error| map_fs_error(error, "remove", &target.display_path))
        })
    }
}

fn check_cancel(cancel: Option<&CancellationToken>) -> Result<(), FsError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        Err(FsError::Cancelled)
    } else {
        Ok(())
    }
}

fn entry_fs_type(entry: &EntryInfo) -> FsType {
    if entry.symlink_target.is_some() {
        return FsType::Symlink;
    }
    match entry.file_type.as_str() {
        "file" => FsType::File,
        "dir" | "directory" => FsType::Directory,
        "symlink" => FsType::Symlink,
        _ => FsType::Other,
    }
}

fn entry_fs_info(entry: &EntryInfo) -> FsInfo {
    FsInfo {
        version: entry_version(entry),
        file_type: entry_fs_type(entry),
        size: entry.size,
    }
}

fn entry_version(entry: &EntryInfo) -> FsVersion {
    let mut hasher = Sha256::new();
    hasher.update(entry.version_facts().to_string().as_bytes());
    FsVersion(format!("e2b:{:x}", hasher.finalize()))
}

fn decode_text(bytes: &[u8], display_path: &str, sample: usize) -> Result<String, FsError> {
    if bytes.iter().take(sample).any(|byte| *byte == 0) {
        return Err(FsError::NotText {
            path: display_path.to_owned(),
        });
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| FsError::NotText {
        path: display_path.to_owned(),
    })
}

fn normalize_line_endings(value: &str) -> String {
    value.replace("\r\n", "\n")
}

fn detects_crlf(value: &str) -> bool {
    let sample: String = value.chars().take(4096).collect();
    let crlf = sample.matches("\r\n").count();
    let lf = sample.matches('\n').count().saturating_sub(crlf);
    crlf > lf
}

fn restore_line_endings(value: &str, crlf: bool) -> String {
    if crlf {
        normalize_line_endings(value).replace('\n', "\r\n")
    } else {
        value.to_owned()
    }
}

fn literal_edit(content: &str, request: &EditRequest, display: &str) -> Result<String, E2BError> {
    let old = normalize_line_endings(&request.old_string);
    let new = normalize_line_endings(&request.new_string);
    if old.is_empty() {
        return Err(E2BError::Protocol(format!(
            "cannot edit \"{display}\": old_string must be non-empty"
        )));
    }
    let matches = content.matches(&old).count();
    if matches == 0 {
        return Err(E2BError::Protocol(format!(
            "cannot edit \"{display}\": old_string was not found"
        )));
    }
    if !request.replace_all && matches != 1 {
        return Err(E2BError::Protocol(format!(
            "cannot edit \"{display}\": old_string matched {matches} times"
        )));
    }
    Ok(if request.replace_all {
        content.replace(&old, &new)
    } else {
        content.replacen(&old, &new, 1)
    })
}

fn map_fs_error(error: E2BError, operation: &str, display: &str) -> FsError {
    match error {
        E2BError::Disposed => FsError::Cancelled,
        E2BError::Protocol(text) if text.contains("FS_ABORTED") => FsError::Cancelled,
        E2BError::NotFound(_) => FsError::Missing {
            path: display.to_owned(),
        },
        E2BError::PermissionDenied(_) => FsError::Io {
            path: display.to_owned(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "permission denied"),
        },
        other => {
            let text = other.to_string();
            if text.contains("not found") || text.contains("FS_NOT_FOUND") {
                FsError::Missing {
                    path: display.to_owned(),
                }
            } else if text.contains("permission denied") {
                FsError::Io {
                    path: display.to_owned(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "permission denied",
                    ),
                }
            } else if text.contains("binary file") || text.contains("invalid UTF-8") {
                FsError::NotText {
                    path: display.to_owned(),
                }
            } else if text.contains("not a directory") {
                FsError::WrongType {
                    path: display.to_owned(),
                    expected: FsType::Directory,
                    actual: FsType::File,
                }
            } else if text.contains("FS_ABORTED") {
                FsError::Cancelled
            } else if text.contains("exceeds the") {
                FsError::TooLarge {
                    path: display.to_owned(),
                    size: 0,
                    limit: 0,
                }
            } else {
                FsError::Io {
                    path: display.to_owned(),
                    source: std::io::Error::other(format!(
                        "cannot {operation} \"{display}\": {text}"
                    )),
                }
            }
        }
    }
}

fn map_fs_error_display(error: FsError, _display: &str) -> FsError {
    error
}

fn fs_error_from_e2b(error: E2BError, path: &str) -> FsError {
    map_fs_error(error, "resolve", path)
}

fn posix_relative(parent: &str, child: &str) -> String {
    let parent = parent.trim_end_matches('/');
    let child = child.trim_end_matches('/');
    if child == parent {
        return String::new();
    }
    if let Some(rest) = child.strip_prefix(&format!("{parent}/")) {
        return rest.to_owned();
    }
    child.to_owned()
}

fn encode_uri_component(segment: &str) -> String {
    let mut out = String::new();
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (nanos >> 96) as u32,
        (nanos >> 80) as u16,
        ((nanos >> 64) as u16) & 0x0fff,
        ((nanos >> 48) as u16) & 0x0fff,
        nanos as u64 & 0x0000_ffff_ffff_ffff
    )
}

/// Decode the canonical-path transport: strict base64, NUL framing, absolute UTF-8 path.
pub fn decode_canonical_path(encoded: &str) -> Result<String, E2BError> {
    let strict = regex_base64(encoded);
    if encoded.is_empty() || !strict {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path transport returned invalid base64".to_owned(),
        ));
    }
    let framed = crate::e2b::decode_base64(encoded).ok_or_else(|| {
        E2BError::Protocol("fs-e2b: canonical path transport returned invalid base64".to_owned())
    })?;
    if crate::e2b::encode_base64(&framed) != encoded
        || framed.len() < 2
        || framed.last().copied() != Some(0)
        || framed[..framed.len() - 1].contains(&0)
    {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path transport returned invalid NUL framing".to_owned(),
        ));
    }
    let path = std::str::from_utf8(&framed[..framed.len() - 1])
        .map_err(|_| E2BError::Protocol("fs-e2b: canonical path is not valid UTF-8".to_owned()))?;
    if !path.starts_with('/') {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path is not absolute".to_owned(),
        ));
    }
    Ok(path.to_owned())
}

fn regex_base64(encoded: &str) -> bool {
    // `/^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$/`
    let bytes = encoded.as_bytes();
    if bytes.is_empty() {
        return true;
    }
    let (body, pad) = if bytes.ends_with(b"==") {
        (&bytes[..bytes.len() - 2], 2)
    } else if bytes.ends_with(b"=") {
        (&bytes[..bytes.len() - 1], 1)
    } else {
        (bytes, 0)
    };
    if !body
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'+' || *byte == b'/')
    {
        return false;
    }
    match pad {
        0 => body.len() % 4 == 0,
        1 => body.len() % 4 == 3,
        2 => body.len() % 4 == 2,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_canonical_path_accepts_nul_framed_utf8() {
        assert_eq!(decode_canonical_path("L3RtcAA=").unwrap(), "/tmp");
    }

    #[test]
    fn decode_canonical_path_rejects_bad_framing() {
        assert!(decode_canonical_path("L3RtcA==").is_err());
        assert!(decode_canonical_path("!!!!").is_err());
        assert!(decode_canonical_path("").is_err());
    }
}
