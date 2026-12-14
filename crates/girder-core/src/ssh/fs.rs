//! Remote filesystem over SSH (`fs-ssh` alignment).
//!
//! Uses OpenSSH for read/write/list when a transport is available. Paths are joined remotely
//! rather than resolved locally (see [`crate::ssh`] module docs).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ssh::openssh::{OpenSshTransport, destination};
use crate::ssh::{Command, Host, SshError, Transport};

/// Remote filesystem bound to one host.
#[derive(Clone)]
pub struct SshFileSystem {
    host: Host,
    transport: Arc<dyn Transport>,
    /// Default remote working directory for relative paths.
    cwd: Option<PathBuf>,
}

impl std::fmt::Debug for SshFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshFileSystem")
            .field("host", &self.host.display())
            .field("cwd", &self.cwd)
            .finish()
    }
}

impl SshFileSystem {
    /// Builds a filesystem over `transport` for `host`.
    #[must_use]
    pub fn new(host: Host, transport: Arc<dyn Transport>) -> Self {
        Self {
            host,
            transport,
            cwd: None,
        }
    }

    /// Convenience over the system OpenSSH client.
    #[must_use]
    pub fn openssh(host: Host) -> Self {
        Self::new(host, Arc::new(OpenSshTransport::new()))
    }

    /// Sets the remote default cwd.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Reads a remote text file.
    ///
    /// # Errors
    ///
    /// Propagates [`SshError`] from the transport; a non-zero exit becomes
    /// [`SshError::Unreachable`] with stderr detail.
    pub async fn read_text(&self, path: &str) -> Result<String, SshError> {
        let remote = self.remote_path(path);
        let line = format!("cat -- {}", shell_quote(&remote));
        let outcome = self.run(line).await?;
        if !outcome.is_success() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: outcome.stderr,
            });
        }
        Ok(outcome.stdout)
    }

    /// Writes text to a remote file (creates parent directories).
    pub async fn write_text(&self, path: &str, content: &str) -> Result<(), SshError> {
        let remote = self.remote_path(path);
        let parent = Path::new(&remote)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| ".".to_owned());
        let line = format!(
            "mkdir -p -- {parent} && cat > {path} <<'GIRDER_SSH_EOF'\n{content}\nGIRDER_SSH_EOF",
            parent = shell_quote(&parent),
            path = shell_quote(&remote),
            content = content.replace("GIRDER_SSH_EOF", "GIRDER_SSH_EOF_ESC"),
        );
        let outcome = self.run(line).await?;
        if !outcome.is_success() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: outcome.stderr,
            });
        }
        Ok(())
    }

    /// Lists a remote directory (one name per line).
    pub async fn list_dir(&self, path: &str) -> Result<Vec<String>, SshError> {
        let remote = self.remote_path(path);
        let line = format!("ls -1A -- {}", shell_quote(&remote));
        let outcome = self.run(line).await?;
        if !outcome.is_success() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: outcome.stderr,
            });
        }
        Ok(outcome
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Whether a remote path exists.
    pub async fn exists(&self, path: &str) -> Result<bool, SshError> {
        let remote = self.remote_path(path);
        let line = format!(
            "test -e {} && echo yes || echo no",
            shell_quote(&remote)
        );
        let outcome = self.run(line).await?;
        Ok(outcome.stdout.trim() == "yes")
    }

    fn remote_path(&self, path: &str) -> String {
        if Path::new(path).is_absolute() {
            return path.to_owned();
        }
        match &self.cwd {
            Some(cwd) => cwd.join(path).display().to_string(),
            None => path.to_owned(),
        }
    }

    async fn run(&self, line: String) -> Result<crate::ssh::Outcome, SshError> {
        let command = Command::new(self.host.clone(), line).ok_or_else(|| SshError::Unreachable {
            host: self.host.display(),
            reason: "blank remote command".to_owned(),
        })?;
        self.transport.run(command).await
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Copies a local file to the remote host with `scp` (BatchMode).
pub async fn scp_upload(
    host: &Host,
    local: &Path,
    remote: &str,
) -> Result<(), SshError> {
    let binary = "scp";
    if which(binary).is_none() {
        return Err(SshError::Unreachable {
            host: host.display(),
            reason: "`scp` is not installed on this host".to_owned(),
        });
    }
    let dest = format!("{}:{}", destination(host), remote);
    let port = host.port.to_string();
    let local_path = local.display().to_string();
    let child = tokio::process::Command::new(binary)
        .args([
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-P",
            &port,
            &local_path,
            &dest,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| SshError::Unreachable {
            host: host.display(),
            reason: error.to_string(),
        })?;
    let output = child
        .wait_with_output()
        .await
        .map_err(|_error| SshError::Disconnected {
            host: host.display(),
        })?;
    if !output.status.success() {
        return Err(SshError::Unreachable {
            host: host.display(),
            reason: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(())
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::Unavailable;

    #[tokio::test]
    async fn unavailable_transport_surfaces_clear_error() {
        let fs = SshFileSystem::new(Host::new("h").unwrap(), Arc::new(Unavailable));
        let err = fs.read_text("/etc/hosts").await.expect_err("refuse");
        assert!(matches!(err, SshError::Unreachable { .. }));
    }
}
