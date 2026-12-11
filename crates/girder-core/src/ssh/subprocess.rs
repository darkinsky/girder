//! Remote subprocess over SSH (`subprocess-ssh` alignment).
//!
//! Without the full helper RPC multiplex, Girder runs one-shot remote commands through the
//! OpenSSH transport. Long-lived PTY sessions still require the helper; those calls fail closed.

use std::sync::Arc;
use std::time::Duration;

use crate::ssh::openssh::OpenSshTransport;
use crate::ssh::{Command, Host, Outcome, SshError, Transport};

/// Remote process runner bound to one host.
#[derive(Clone)]
pub struct SshSubprocess {
    host: Host,
    transport: Arc<dyn Transport>,
    cwd: Option<std::path::PathBuf>,
    timeout: Duration,
}

impl std::fmt::Debug for SshSubprocess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSubprocess")
            .field("host", &self.host.display())
            .field("cwd", &self.cwd)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl SshSubprocess {
    /// Builds a runner over `transport` for `host`.
    #[must_use]
    pub fn new(host: Host, transport: Arc<dyn Transport>) -> Self {
        Self {
            host,
            transport,
            cwd: None,
            timeout: crate::ssh::DEFAULT_TIMEOUT,
        }
    }

    /// Convenience over the system OpenSSH client.
    #[must_use]
    pub fn openssh(host: Host) -> Self {
        Self::new(host, Arc::new(OpenSshTransport::new()))
    }

    /// Sets the remote default cwd.
    #[must_use]
    pub fn with_cwd(mut self, cwd: impl Into<std::path::PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Bounds each spawn wait.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Runs a remote command line to completion.
    pub async fn run(&self, line: impl Into<String>) -> Result<Outcome, SshError> {
        let mut command = Command::new(self.host.clone(), line).ok_or_else(|| SshError::Unreachable {
            host: self.host.display(),
            reason: "blank remote command".to_owned(),
        })?;
        if let Some(cwd) = &self.cwd {
            command = command.in_directory(cwd.clone());
        }
        command = command.with_timeout(self.timeout);
        self.transport.run(command).await
    }

    /// Resolves an executable on the remote PATH (`command -v`).
    pub async fn resolve_executable(&self, name: &str) -> Result<String, SshError> {
        if name.trim().is_empty() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: "blank executable name".to_owned(),
            });
        }
        let line = format!("command -v -- {}", shell_quote(name));
        let outcome = self.run(line).await?;
        if !outcome.is_success() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: format!("remote executable `{name}` not found"),
            });
        }
        let path = outcome.stdout.lines().next().unwrap_or("").trim().to_owned();
        if path.is_empty() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: format!("remote executable `{name}` not found"),
            });
        }
        Ok(path)
    }

    /// Interactive / multiplexed terminals require the SSH helper RPC; refuse clearly.
    pub async fn spawn_terminal(&self) -> Result<(), SshError> {
        Err(SshError::Unreachable {
            host: self.host.display(),
            reason: "SSH terminal sessions require the remote helper RPC; OpenSSH one-shot run is available via `run`".to_owned(),
        })
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::Unavailable;

    #[tokio::test]
    async fn terminal_is_fail_closed() {
        let sub = SshSubprocess::new(Host::new("h").unwrap(), Arc::new(Unavailable));
        let err = sub.spawn_terminal().await.expect_err("refuse");
        assert!(matches!(err, SshError::Unreachable { .. }));
        assert!(err.to_string().contains("helper"));
    }
}
