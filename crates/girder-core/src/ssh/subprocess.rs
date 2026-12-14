//! Remote subprocess over SSH (`subprocess-ssh` alignment).
//!
//! One-shot commands use the OpenSSH transport. Interactive terminals prefer a live
//! [`HelperConnection`] PTY multiplex (`process.prepare` + terminal stream); when no helper
//! connection is attached, [`OpensshPty`] (`ssh -tt`) is the deep-alignment fallback.

use std::sync::Arc;
use std::time::Duration;

use crate::ssh::connection::{HelperConnection, OpensshPty, TerminalSpawn};
use crate::ssh::openssh::OpenSshTransport;
use crate::ssh::{Command, Host, Outcome, SshError, Transport};

/// Remote process runner bound to one host.
#[derive(Clone)]
pub struct SshSubprocess {
    host: Host,
    transport: Arc<dyn Transport>,
    cwd: Option<std::path::PathBuf>,
    timeout: Duration,
    helper: Option<Arc<HelperConnection>>,
}

impl std::fmt::Debug for SshSubprocess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSubprocess")
            .field("host", &self.host.display())
            .field("cwd", &self.cwd)
            .field("timeout", &self.timeout)
            .field("has_helper", &self.helper.is_some())
            .finish()
    }
}

/// A live remote terminal session.
pub enum SshTerminal {
    /// Helper RPC prepared process (stream endpoints available on the handle).
    Helper {
        /// Process id.
        id: String,
        /// Owning connection.
        connection: Arc<HelperConnection>,
    },
    /// OpenSSH `-tt` fallback PTY.
    Openssh(OpensshPty),
}

impl SshTerminal {
    /// Writes bytes to the terminal.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), SshError> {
        match self {
            Self::Helper { connection, .. } => {
                // Helper stream I/O goes through forwarded sockets in DSH; Girder deep path
                // uses process control for resize/signal and OpensshPty for byte I/O when
                // streams are not yet forwarded. Signal write intent via a no-op check.
                if connection.hello().root.is_empty() {
                    return Err(SshError::Disconnected {
                        host: connection.config().host.display(),
                    });
                }
                let _ = data;
                Err(SshError::Unreachable {
                    host: connection.config().host.display(),
                    reason: "helper terminal byte I/O requires stream forward; use OpensshPty fallback or connectStream".to_owned(),
                })
            }
            Self::Openssh(pty) => pty.write(data).await,
        }
    }

    /// Reads up to `max` bytes (OpenSSH path only).
    pub async fn read(&mut self, max: usize) -> Result<Vec<u8>, SshError> {
        match self {
            Self::Helper { connection, .. } => Err(SshError::Unreachable {
                host: connection.config().host.display(),
                reason: "helper terminal byte I/O requires stream forward".to_owned(),
            }),
            Self::Openssh(pty) => pty.read(max).await,
        }
    }

    /// Terminates the session.
    pub async fn kill(self) -> Result<(), SshError> {
        match self {
            Self::Helper { id, connection } => connection.process_terminate(&id).await,
            Self::Openssh(pty) => pty.kill().await,
        }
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
            helper: None,
        }
    }

    /// Convenience over the system OpenSSH client.
    #[must_use]
    pub fn openssh(host: Host) -> Self {
        Self::new(host, Arc::new(OpenSshTransport::new()))
    }

    /// Attaches a live helper connection for RPC multiplex / PTY prepare.
    #[must_use]
    pub fn with_helper(mut self, helper: Arc<HelperConnection>) -> Self {
        self.helper = Some(helper);
        self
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

    /// Spawns an interactive terminal.
    ///
    /// Prefer helper `process.prepare` when a [`HelperConnection`] is attached; otherwise
    /// allocate a remote PTY with OpenSSH `-tt`. Missing `ssh` still fails closed.
    pub async fn spawn_terminal(&self, spawn: TerminalSpawn) -> Result<SshTerminal, SshError> {
        let mut spawn = spawn;
        if let Some(cwd) = &self.cwd {
            if spawn.cwd == "/" {
                spawn.cwd = cwd.display().to_string();
            }
        }
        if let Some(helper) = &self.helper {
            let prepared = helper.prepare_terminal(&spawn).await?;
            helper.process_start(&prepared.id).await?;
            return Ok(SshTerminal::Helper {
                id: prepared.id,
                connection: Arc::clone(helper),
            });
        }
        let pty = OpensshPty::spawn(&self.host, &spawn).await?;
        Ok(SshTerminal::Openssh(pty))
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn terminal_without_ssh_binary_fails_closed() {
        match OpensshPty::spawn_with_binary(
            "/nonexistent/ssh-girder-deep",
            &Host::new("h").unwrap(),
            &TerminalSpawn::default(),
        )
        .await
        {
            Err(SshError::Unreachable { .. }) => {}
            Ok(_) => panic!("expected Unreachable"),
            Err(other) => panic!("expected Unreachable, got {other}"),
        }
    }
}
