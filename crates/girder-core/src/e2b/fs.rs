//! E2B filesystem adapter (`@deepseek-ai/dsh-fs-e2b` alignment).
//!
//! Paths and contents stay inside the shared sandbox owned by [`crate::e2b::Runtime`].

use std::sync::Arc;

use crate::e2b::{E2BError, Runtime, SandboxInfo};

/// Remote filesystem backend sharing the sandbox owned by `Runtime`.
#[derive(Clone)]
pub struct E2BFileSystem {
    runtime: Arc<Runtime>,
}

impl std::fmt::Debug for E2BFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BFileSystem")
            .field("cwd", &self.runtime.cwd())
            .finish()
    }
}

impl E2BFileSystem {
    /// Builds an adapter over a shared runtime.
    #[must_use]
    pub fn new(runtime: Arc<Runtime>) -> Self {
        Self { runtime }
    }

    /// Resolves a path against the runtime cwd when relative, then normalizes `.` / `..`.
    ///
    /// Paths that escape the runtime cwd prefix via `..` are refused (prefix jail). Absolute
    /// paths outside the cwd are still allowed (matching DSH `posix.resolve`), but empty / NUL
    /// paths fail closed. Callers that need symlink identity should follow with
    /// [`Self::canonical_path`].
    pub fn resolve(&self, path: &str) -> Result<String, E2BError> {
        if path.trim().is_empty() || path.contains('\0') {
            return Err(E2BError::Protocol(
                "file_path must be a non-empty string".to_owned(),
            ));
        }
        let cwd = self.runtime.cwd().trim_end_matches('/');
        let joined = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("{cwd}/{path}")
        };
        let normalized = normalize_posix(&joined);
        let cwd_norm = normalize_posix(cwd);
        // Relative paths (and cwd-joined ones) must stay under cwd. Absolute paths may leave
        // cwd but must not contain `..` escapes after normalization (already collapsed).
        if !path.starts_with('/')
            && normalized != cwd_norm
            && !normalized.starts_with(&format!("{cwd_norm}/"))
        {
            return Err(E2BError::Protocol(format!(
                "path escapes workspace prefix `{cwd_norm}`: {path}"
            )));
        }
        Ok(normalized)
    }

    /// Remote `realpath -mz` identity (DSH `canonicalPath` / `FsTargetKey`).
    ///
    /// Transport: `realpath -mz -- PATH | base64 -w0`, then NUL-framed UTF-8 decode.
    pub async fn canonical_path(&self, path: &str) -> Result<String, E2BError> {
        let display = self.resolve(path)?;
        let cmd = format!(
            "set -o pipefail; realpath -mz -- {} | base64 -w0",
            crate::e2b::quote_e2b_shell_arg(&display)
        );
        let sub = crate::e2b::subprocess::E2BSubprocess::new(Arc::clone(&self.runtime));
        let result = sub.run(&cmd).await?;
        if !result.is_success() {
            return Err(E2BError::Protocol(format!(
                "canonical path failed for `{display}`: {}",
                result.stderr
            )));
        }
        decode_canonical_path(result.stdout.trim())
    }

    async fn target_key(&self, path: &str) -> Result<String, E2BError> {
        self.canonical_path(path).await
    }

    /// Reads a remote text file via envd `GET /files`.
    pub async fn read_text(&self, path: &str) -> Result<String, E2BError> {
        let bytes = self.read_bytes(path).await?;
        String::from_utf8(bytes).map_err(|error| E2BError::Protocol(error.to_string()))
    }

    /// Reads remote file bytes.
    pub async fn read_bytes(&self, path: &str) -> Result<Vec<u8>, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.target_key(path).await?;
        let base = Runtime::envd_base(&info, &self.runtime.domain());
        let url = format!("{base}/files");
        let request = self
            .runtime
            .http()
            .get(&url)
            .query(&[("path", remote.as_str())]);
        let response = self
            .runtime
            .envd_headers(request, &info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if response.status().as_u16() == 404 {
            return Err(E2BError::Protocol(format!("file not found: {remote}")));
        }
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "read failed ({status}): {text}"
            )));
        }
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|error| E2BError::Transport(error.to_string()))
    }

    /// Writes text via envd `POST /files` (octet-stream).
    pub async fn write_text(&self, path: &str, content: &str) -> Result<(), E2BError> {
        self.write_bytes(path, content.as_bytes()).await
    }

    /// Writes bytes via envd `POST /files` (direct overwrite with a fresh `dsh-version`).
    pub async fn write_bytes(&self, path: &str, content: &[u8]) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.target_key(path).await?;
        let version_id = uuid_like();
        self.write_bytes_at(&info, &remote, content, Some(&version_id))
            .await
    }

    /// Writes only when the current remote version matches `expected` (`replaceIfVersion`).
    pub async fn write_bytes_if_version(
        &self,
        path: &str,
        content: &[u8],
        expected: &str,
    ) -> Result<String, E2BError> {
        let current = self.version_of(path).await?;
        if current.as_deref() != Some(expected) {
            return Err(E2BError::Protocol(format!(
                "cannot write \"{path}\": file changed since it was read"
            )));
        }
        self.write_atomic(path, content).await
    }

    /// Atomically stages content under a private `.dsh-*.tmp` directory then renames into place
    /// (DSH `writeAtomic` / `fs-e2b` alignment), including chmod of the staging dir and file and
    /// `X-Metadata-dsh-version` on the staged bytes.
    ///
    /// Returns the new version token (`e2b:<hex>`).
    pub async fn write_atomic(&self, path: &str, content: &[u8]) -> Result<String, E2BError> {
        self.write_atomic_inner(path, content, false).await
    }

    /// Like [`Self::write_atomic`], but refuses to clobber an existing target (`ln -T` create).
    pub async fn write_atomic_create_if_absent(
        &self,
        path: &str,
        content: &[u8],
    ) -> Result<String, E2BError> {
        self.write_atomic_inner(path, content, true).await
    }

    async fn write_atomic_inner(
        &self,
        path: &str,
        content: &[u8],
        create_if_absent: bool,
    ) -> Result<String, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.target_key(path).await?;
        let parent = remote
            .rsplit_once('/')
            .map(|(p, _)| p.to_owned())
            .unwrap_or_else(|| "/".to_owned());
        let version_id = uuid_like();
        let staging = format!("{parent}/.dsh-{version_id}.tmp");
        let temporary = format!("{staging}/content");
        let existing_mode = self.stat_mode(&remote).await;
        if create_if_absent && existing_mode.is_some() {
            return Err(E2BError::Protocol(format!(
                "cannot overwrite existing \"{path}\" without reading it first"
            )));
        }
        self.make_dir_at(&info, &staging).await?;
        let sub = crate::e2b::subprocess::E2BSubprocess::new(Arc::clone(&self.runtime));
        if let Err(error) = sub
            .run(&format!(
                "chmod 700 -- {}",
                crate::e2b::quote_e2b_shell_arg(&staging)
            ))
            .await
        {
            let _ = self.remove_at(&info, &staging).await;
            return Err(error);
        }
        let write_result = self
            .write_bytes_at(&info, &temporary, content, Some(&version_id))
            .await;
        if let Err(error) = write_result {
            let _ = self.remove_at(&info, &staging).await;
            return Err(error);
        }
        let mode = existing_mode.unwrap_or(0o600) & 0o777;
        if let Err(error) = sub
            .run(&format!(
                "chmod {mode:o} -- {}",
                crate::e2b::quote_e2b_shell_arg(&temporary)
            ))
            .await
        {
            let _ = self.remove_at(&info, &staging).await;
            return Err(error);
        }
        let commit = if create_if_absent {
            let target_arg = crate::e2b::quote_e2b_shell_arg(&remote);
            let temporary_arg = crate::e2b::quote_e2b_shell_arg(&temporary);
            let publication = sub
                .run(&format!(
                    "if ln -T -- {temporary_arg} {target_arg}; then printf created; elif test -e {target_arg} || test -L {target_arg}; then printf exists; else exit 1; fi"
                ))
                .await;
            match publication {
                Ok(result) if result.stdout.trim() == "created" => Ok(()),
                Ok(result) if result.stdout.trim() == "exists" => Err(E2BError::Protocol(format!(
                    "cannot overwrite existing \"{path}\" without reading it first"
                ))),
                Ok(result) => Err(E2BError::Protocol(format!(
                    "guarded create returned an invalid publication result: {}",
                    result.stdout
                ))),
                Err(error) => Err(error),
            }
        } else {
            self.rename_at(&info, &temporary, &remote).await
        };
        match commit {
            Ok(()) => {
                let _ = self.remove_at(&info, &staging).await;
                self.version_of_resolved(&remote)
                    .await?
                    .ok_or_else(|| E2BError::Protocol(format!("missing version after write: {remote}")))
            }
            Err(error) => {
                let _ = self.remove_at(&info, &staging).await;
                Err(error)
            }
        }
    }

    /// Version token for a path (`e2b:<sha256>`), when the path exists.
    pub async fn version_of(&self, path: &str) -> Result<Option<String>, E2BError> {
        let remote = self.target_key(path).await?;
        self.version_of_resolved(&remote).await
    }

    /// Creates a remote directory (Connect `MakeDir`).
    pub async fn make_dir(&self, path: &str) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        self.make_dir_at(&info, &self.target_key(path).await?).await
    }

    /// Removes a remote path (Connect `Remove`).
    pub async fn remove(&self, path: &str) -> Result<(), E2BError> {
        let info = self.runtime.get_sandbox().await?;
        self.remove_at(&info, &self.target_key(path).await?).await
    }

    async fn write_bytes_at(
        &self,
        info: &SandboxInfo,
        remote: &str,
        content: &[u8],
        version_id: Option<&str>,
    ) -> Result<(), E2BError> {
        let base = Runtime::envd_base(info, &self.runtime.domain());
        let url = format!("{base}/files");
        let mut request = self
            .runtime
            .http()
            .post(&url)
            .query(&[("path", remote)])
            .header("Content-Type", "application/octet-stream");
        if let Some(version) = version_id {
            // envd persists `X-Metadata-*` as user-defined file metadata (DSH `dsh-version`).
            request = request.header("X-Metadata-dsh-version", version);
        }
        let response = self
            .runtime
            .envd_headers(request.body(content.to_vec()), info)
            .send()
            .await
            .map_err(|error| E2BError::Transport(error.to_string()))?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(E2BError::Protocol(format!(
                "write failed ({status}): {text}"
            )));
        }
        Ok(())
    }

    async fn make_dir_at(&self, info: &SandboxInfo, path: &str) -> Result<(), E2BError> {
        let body = serde_json::json!({ "path": path });
        let _ = connect_unary(
            self.runtime.as_ref(),
            info,
            "filesystem.Filesystem",
            "MakeDir",
            body,
        )
        .await?;
        Ok(())
    }

    async fn remove_at(&self, info: &SandboxInfo, path: &str) -> Result<(), E2BError> {
        let body = serde_json::json!({ "path": path });
        let _ = connect_unary(
            self.runtime.as_ref(),
            info,
            "filesystem.Filesystem",
            "Remove",
            body,
        )
        .await?;
        Ok(())
    }

    async fn rename_at(
        &self,
        info: &SandboxInfo,
        source: &str,
        destination: &str,
    ) -> Result<(), E2BError> {
        let body = serde_json::json!({ "source": source, "destination": destination });
        match connect_unary(
            self.runtime.as_ref(),
            info,
            "filesystem.Filesystem",
            "Move",
            body,
        )
        .await
        {
            Ok(_) => Ok(()),
            Err(_) => {
                // Fallback: shell `mv -T` when Connect Move is unavailable.
                let cmd = format!(
                    "mv -T -- {} {}",
                    crate::e2b::quote_e2b_shell_arg(source),
                    crate::e2b::quote_e2b_shell_arg(destination)
                );
                let sub = crate::e2b::subprocess::E2BSubprocess::new(Arc::clone(&self.runtime));
                let result = sub.run(&cmd).await?;
                if !result.is_success() {
                    return Err(E2BError::Protocol(format!(
                        "atomic rename failed: {}",
                        result.stderr
                    )));
                }
                Ok(())
            }
        }
    }

    /// Lists a directory via Connect `filesystem.Filesystem/ListDir`.
    pub async fn list_dir(&self, path: &str) -> Result<Vec<String>, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.target_key(path).await?;
        let body = serde_json::json!({ "path": remote });
        let response = connect_unary(self.runtime.as_ref(), &info, "filesystem.Filesystem", "ListDir", body).await?;
        let entries = response
            .get("entries")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                entry
                    .get("name")
                    .and_then(|n| n.as_str())
                    .map(str::to_owned)
            })
            .collect())
    }

    /// Whether a path exists (`Stat`).
    pub async fn exists(&self, path: &str) -> Result<bool, E2BError> {
        match self.stat(path).await {
            Ok(_) => Ok(true),
            Err(E2BError::Protocol(message)) if message.contains("not found") || message.contains("404") => {
                Ok(false)
            }
            Err(other) => Err(other),
        }
    }

    /// Stats a path via Connect `filesystem.Filesystem/Stat`.
    pub async fn stat(&self, path: &str) -> Result<serde_json::Value, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let remote = self.target_key(path).await?;
        let body = serde_json::json!({ "path": remote });
        connect_unary(self.runtime.as_ref(), &info, "filesystem.Filesystem", "Stat", body).await
    }

    async fn version_of_resolved(&self, remote: &str) -> Result<Option<String>, E2BError> {
        match self.stat_raw(remote).await {
            Ok(entry) => Ok(Some(entry_version(&entry))),
            Err(E2BError::Protocol(message))
                if message.contains("not found") || message.contains("404") =>
            {
                Ok(None)
            }
            Err(other) => Err(other),
        }
    }

    async fn stat_raw(&self, remote: &str) -> Result<serde_json::Value, E2BError> {
        let info = self.runtime.get_sandbox().await?;
        let body = serde_json::json!({ "path": remote });
        connect_unary(
            self.runtime.as_ref(),
            &info,
            "filesystem.Filesystem",
            "Stat",
            body,
        )
        .await
    }

    async fn stat_mode(&self, remote: &str) -> Option<u32> {
        let entry = self.stat_raw(remote).await.ok()?;
        entry
            .get("mode")
            .and_then(|m| m.as_u64())
            .map(|m| m as u32)
            .or_else(|| {
                entry
                    .get("permissions")
                    .and_then(|p| p.as_str())
                    .and_then(|s| u32::from_str_radix(s.trim_start_matches('0'), 8).ok())
            })
    }
}

fn normalize_posix(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

fn uuid_like() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // Printable US-ASCII uuid-shaped token for `X-Metadata-dsh-version`.
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (nanos >> 96) as u32,
        (nanos >> 80) as u16,
        ((nanos >> 64) as u16) & 0x0fff,
        ((nanos >> 48) as u16) & 0x0fff,
        nanos as u64 & 0x0000_ffff_ffff_ffff
    )
}

fn entry_version(entry: &serde_json::Value) -> String {
    use sha2::{Digest, Sha256};
    let dsh_version = entry
        .pointer("/metadata/dsh-version")
        .cloned()
        .or_else(|| entry.pointer("/metadata/Dsh-Version").cloned())
        .unwrap_or(serde_json::Value::Null);
    let facts = serde_json::json!([
        dsh_version,
        entry.get("path").cloned().unwrap_or(serde_json::Value::Null),
        entry.get("type").cloned().unwrap_or(serde_json::Value::Null),
        entry.get("size").cloned().unwrap_or(serde_json::Value::Null),
        entry.get("mode").cloned().unwrap_or(serde_json::Value::Null),
        entry.get("modifiedTime").cloned().unwrap_or(serde_json::Value::Null),
        entry.get("symlinkTarget").cloned().unwrap_or(serde_json::Value::Null),
    ]);
    let mut hasher = Sha256::new();
    hasher.update(facts.to_string().as_bytes());
    format!("e2b:{:x}", hasher.finalize())
}

fn decode_canonical_path(encoded: &str) -> Result<String, E2BError> {
    if encoded.is_empty() || !encoded.bytes().all(is_b64_byte) {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path transport returned invalid base64".to_owned(),
        ));
    }
    let framed = decode_base64(encoded).ok_or_else(|| {
        E2BError::Protocol("fs-e2b: canonical path transport returned invalid base64".to_owned())
    })?;
    if framed.len() < 2 || *framed.last().unwrap_or(&1) != 0 || framed[..framed.len() - 1].contains(&0)
    {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path transport returned invalid NUL framing".to_owned(),
        ));
    }
    let path = std::str::from_utf8(&framed[..framed.len() - 1]).map_err(|_| {
        E2BError::Protocol("fs-e2b: canonical path is not valid UTF-8".to_owned())
    })?;
    if !path.starts_with('/') {
        return Err(E2BError::Protocol(
            "fs-e2b: canonical path is not absolute".to_owned(),
        ));
    }
    Ok(path.to_owned())
}

fn is_b64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks_exact(4) {
        let (b0, b1) = (value(chunk[0])?, value(chunk[1])?);
        let b2 = if chunk[2] == b'=' {
            None
        } else {
            Some(value(chunk[2])?)
        };
        let b3 = if chunk[3] == b'=' {
            None
        } else {
            Some(value(chunk[3])?)
        };
        out.push((b0 << 2) | (b1 >> 4));
        if let Some(b2) = b2 {
            out.push((b1 << 4) | (b2 >> 2));
            if let Some(b3) = b3 {
                out.push((b2 << 6) | b3);
            }
        }
    }
    Some(out)
}

async fn connect_unary(
    runtime: &Runtime,
    info: &SandboxInfo,
    service: &str,
    method: &str,
    body: serde_json::Value,
) -> Result<serde_json::Value, E2BError> {
    let base = Runtime::envd_base(info, &runtime.domain());
    let url = format!("{base}/{service}/{method}");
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
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if !status.is_success() {
        return Err(E2BError::Protocol(format!(
            "{service}/{method} failed ({status}): {text}"
        )));
    }
    if text.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str(&text).map_err(|error| {
        E2BError::Protocol(format!("{service}/{method} decode: {error}; body={text}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_collapses_dotdot() {
        assert_eq!(normalize_posix("/home/user/../user/a"), "/home/user/a");
        assert_eq!(normalize_posix("/a/./b"), "/a/b");
    }

    #[test]
    fn entry_version_is_stable_for_same_facts() {
        let entry = serde_json::json!({
            "path": "/x",
            "type": "file",
            "size": 1,
            "mode": 420,
            "metadata": { "dsh-version": "abc" },
        });
        assert_eq!(entry_version(&entry), entry_version(&entry));
        assert!(entry_version(&entry).starts_with("e2b:"));
        let without = serde_json::json!({
            "path": "/x",
            "type": "file",
            "size": 1,
            "mode": 420,
        });
        assert_ne!(entry_version(&entry), entry_version(&without));
    }

    #[test]
    fn decode_canonical_path_accepts_nul_framed_utf8() {
        // "/tmp\0" base64
        let encoded = "L3RtcAA=";
        assert_eq!(decode_canonical_path(encoded).unwrap(), "/tmp");
    }
}
