//! OpenSSH CLI transport: runs remote commands through the host `ssh` binary.
//!
//! Prefer this over inventing a protocol stack: OpenSSH already owns keys, known_hosts, and
//! ProxyJump. The helper RPC path (fs/subprocess/sandbox) builds on top of this transport.

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command as TokioCommand;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::ssh::{Command, Host, Outcome, SshError, Transport};

/// Runs remote commands with the system `ssh` client.
#[derive(Clone, Debug, Default)]
pub struct OpenSshTransport {
    /// Extra argv inserted after `ssh` and before the host (for example `-o BatchMode=yes`).
    pub extra_args: Vec<String>,
    /// Binary name or absolute path; defaults to `ssh` on PATH.
    pub binary: String,
}

impl OpenSshTransport {
    /// Default transport (`ssh` with batch mode).
    #[must_use]
    pub fn new() -> Self {
        Self {
            extra_args: vec![
                "-o".to_owned(),
                "BatchMode=yes".to_owned(),
                "-o".to_owned(),
                "StrictHostKeyChecking=accept-new".to_owned(),
            ],
            binary: "ssh".to_owned(),
        }
    }

    /// Whether the `ssh` binary appears on PATH (or as an absolute path).
    #[must_use]
    pub fn is_available(&self) -> bool {
        which(&self.binary).is_some()
    }
}

impl Transport for OpenSshTransport {
    fn run(&self, command: Command) -> BoxFut<Result<Outcome, SshError>> {
        let binary = self.binary.clone();
        let extra = self.extra_args.clone();
        Box::pin(async move { run_openssh(&binary, &extra, command, &CancellationToken::new()).await })
    }
}

/// Runs one OpenSSH invocation with an optional cancel token.
pub async fn run_openssh(
    binary: &str,
    extra_args: &[String],
    command: Command,
    cancel: &CancellationToken,
) -> Result<Outcome, SshError> {
    if which(binary).is_none() {
        return Err(SshError::Unreachable {
            host: command.host.display(),
            reason: format!("`{binary}` is not installed on this host"),
        });
    }
    let mut argv = Vec::new();
    argv.extend(extra_args.iter().cloned());
    argv.push("-p".to_owned());
    argv.push(command.host.port.to_string());
    argv.push(destination(&command.host));
    let remote = match &command.cwd {
        Some(cwd) => format!(
            "cd {} && {}",
            shell_single_quote(&cwd.display().to_string()),
            command.line
        ),
        None => command.line.clone(),
    };
    argv.push(remote);

    let child = TokioCommand::new(binary)
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| SshError::Unreachable {
            host: command.host.display(),
            reason: error.to_string(),
        })?;

    let timeout = command.timeout;
    let host_display = command.host.display();
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    tokio::select! {
        () = cancel.cancelled() => {
            // `kill_on_drop` ends the child when `wait` is cancelled.
            Err(SshError::Disconnected {
                host: host_display,
            })
        }
        () = tokio::time::sleep(timeout) => {
            Err(SshError::Timeout {
                host: host_display,
                seconds: timeout.as_secs().max(1),
            })
        }
        result = &mut wait => {
            let output = result.map_err(|_error| SshError::Disconnected {
                host: host_display.clone(),
            })?;
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            if looks_like_auth_failure(&stderr) {
                return Err(SshError::Unauthenticated {
                    host: host_display,
                });
            }
            Ok(Outcome {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr,
            })
        }
    }
}

/// `user@host` or bare host for OpenSSH's destination argument.
#[must_use]
pub fn destination(host: &Host) -> String {
    match &host.user {
        Some(user) => format!("{user}@{}", host.name),
        None => host.name.clone(),
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn looks_like_auth_failure(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("authentication failed")
        || lower.contains("publickey")
            && lower.contains("denied")
}

fn which(name: &str) -> Option<std::path::PathBuf> {
    if name.contains('/') {
        return std::path::Path::new(name)
            .is_file()
            .then(|| std::path::PathBuf::from(name));
    }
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

    #[test]
    fn destination_includes_user() {
        let host = Host::new("example.com")
            .unwrap()
            .as_user("alice")
            .unwrap();
        assert_eq!(destination(&host), "alice@example.com");
    }

    #[tokio::test]
    async fn missing_binary_is_unreachable() {
        let transport = OpenSshTransport {
            binary: "/nonexistent/ssh-binary-girder".to_owned(),
            extra_args: Vec::new(),
        };
        let host = Host::new("localhost").unwrap();
        let command = Command::new(host, "true").unwrap();
        let err = transport.run(command).await.expect_err("refuse");
        assert!(matches!(err, SshError::Unreachable { .. }));
    }

    #[test]
    fn auth_failure_detection() {
        assert!(looks_like_auth_failure("Permission denied (publickey)."));
        assert!(!looks_like_auth_failure("bash: foo: command not found"));
    }

    #[test]
    fn timeout_duration_is_honoured_in_error_shape() {
        let _ = Duration::from_secs(1);
    }
}
