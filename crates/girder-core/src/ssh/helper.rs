//! SSH helper identity and digest probe (`ssh` / `ssh-helper-runtime` alignment).
//!
//! DSH installs a version-matched POSIX helper on the remote host and refuses the connection when
//! the SHA-256 digest differs. Girder keeps the same fail-closed contract: without a matching
//! helper, fs/sandbox/subprocess multiplex paths stay unavailable; OpenSSH one-shot commands may
//! still run through [`crate::ssh::openssh::OpenSshTransport`].

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ssh::{Command, Host, SshError, Transport};

/// Expected remote helper artifact.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperConfig {
    /// Absolute path to the installed helper on the remote host.
    pub path: String,
    /// Lowercase hex SHA-256 of that artifact.
    pub hash: String,
    /// Remote workspace root the helper may operate under.
    pub workspace: String,
}

impl HelperConfig {
    /// Builds a config after validating shape (absolute path, 64-hex digest).
    ///
    /// # Errors
    ///
    /// Returns `None` when the path is not absolute or the hash is not a 64-char hex digest.
    #[must_use]
    pub fn new(
        path: impl Into<String>,
        hash: impl Into<String>,
        workspace: impl Into<String>,
    ) -> Option<Self> {
        let path = path.into();
        let hash = hash.into().to_ascii_lowercase();
        let workspace = workspace.into();
        if !path.starts_with('/') || path.contains('\0') {
            return None;
        }
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        if workspace.trim().is_empty() {
            return None;
        }
        Some(Self {
            path,
            hash,
            workspace,
        })
    }
}

/// What a verified helper reports on hello.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperHello {
    /// SHA-256 the remote helper computed for itself.
    pub hash: String,
    /// Runtime kind (`executable` or `script`).
    pub kind: String,
    /// Remote root the helper manages.
    pub root: String,
}

/// Probes a remote helper over an SSH transport without starting the full RPC multiplex.
#[derive(Clone)]
pub struct HelperProbe {
    host: Host,
    transport: Arc<dyn Transport>,
    config: HelperConfig,
}

impl std::fmt::Debug for HelperProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HelperProbe")
            .field("host", &self.host.display())
            .field("config", &self.config)
            .finish()
    }
}

impl HelperProbe {
    /// Builds a probe for `host` with the expected helper identity.
    #[must_use]
    pub fn new(host: Host, transport: Arc<dyn Transport>, config: HelperConfig) -> Self {
        Self {
            host,
            transport,
            config,
        }
    }

    /// Verifies the remote file exists and its digest matches [`HelperConfig::hash`].
    ///
    /// Uses `sha256sum` / `shasum` on the remote host. A mismatch or missing tool fails closed.
    pub async fn verify(&self) -> Result<HelperHello, SshError> {
        let path = shell_quote(&self.config.path);
        let line = format!(
            "test -x {path} && (sha256sum -- {path} 2>/dev/null || shasum -a 256 -- {path}) | awk '{{print $1}}'"
        );
        let command =
            Command::new(self.host.clone(), line).ok_or_else(|| SshError::Unreachable {
                host: self.host.display(),
                reason: "blank helper probe command".to_owned(),
            })?;
        let outcome = self.transport.run(command).await?;
        if !outcome.is_success() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: format!(
                    "SSH helper at `{}` is missing or not executable: {}",
                    self.config.path,
                    outcome.stderr.trim()
                ),
            });
        }
        let remote_hash = outcome
            .stdout
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if remote_hash != self.config.hash {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: format!(
                    "SSH helper digest differs from the configured artifact (expected {}, got {})",
                    self.config.hash,
                    if remote_hash.is_empty() {
                        "<empty>"
                    } else {
                        &remote_hash
                    }
                ),
            });
        }
        Ok(HelperHello {
            hash: remote_hash,
            kind: "openssh-probe".to_owned(),
            root: self.config.workspace.clone(),
        })
    }

    /// Expected helper configuration.
    #[must_use]
    pub fn config(&self) -> &HelperConfig {
        &self.config
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::Unavailable;

    #[test]
    fn rejects_bad_hash() {
        assert!(HelperConfig::new("/opt/helper", "abc", "/tmp/ws").is_none());
        assert!(
            HelperConfig::new(
                "/opt/helper",
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "/tmp/ws",
            )
            .is_some()
        );
    }

    #[tokio::test]
    async fn unavailable_transport_fails_closed() {
        let config = HelperConfig::new(
            "/opt/helper",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "/tmp/ws",
        )
        .unwrap();
        let probe = HelperProbe::new(Host::new("h").unwrap(), Arc::new(Unavailable), config);
        let err = probe.verify().await.expect_err("refuse");
        assert!(matches!(err, SshError::Unreachable { .. }));
    }
}
