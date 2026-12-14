//! SSH helper connection: ControlMaster + RPC hello, lease heartbeats, and multiplexed requests.
//!
//! Aligns with DSH `SshConnection` (`packages/ssh/ssh/src/index.ts`). Without a deployed helper
//! binary the connection fails closed at hello; OpenSSH one-shot and PTY fallback remain available
//! via [`crate::ssh::openssh`] / [`crate::ssh::subprocess`].

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as TokioCommand};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::ssh::helper::HelperConfig;
use crate::ssh::openssh::{destination, OpenSshTransport};
use crate::ssh::rpc::{
    SshRpcPeer, SSH_MAX_FRAME_BYTES, SSH_MAX_PENDING, SSH_PROTOCOL_VERSION,
};
use crate::ssh::{Host, SshError};

/// How the remote helper is launched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum HelperLaunch {
    /// Self-contained helper executable with embedded Node.
    Executable,
    /// Script invoked with a remote Node binary.
    NodeScript {
        /// Absolute remote Node path.
        node: String,
        /// Optional PTC bootstrap path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bootstrap_path: Option<String>,
        /// Optional PTC bootstrap SHA-256.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bootstrap_hash: Option<String>,
    },
}

/// Connection + helper identity (deployment-owned; never chosen by the model).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionConfig {
    /// Target host.
    pub host: Host,
    /// Helper artifact identity.
    pub helper: HelperConfig,
    /// Launch kind.
    pub launch: HelperLaunch,
    /// Administrative request deadline.
    pub request_timeout: Duration,
    /// Remote lease; missed heartbeats trigger remote cleanup.
    pub lease: Duration,
    /// Max JSON payload bytes.
    pub max_frame_bytes: usize,
    /// Max ordinary pending requests.
    pub max_pending: usize,
}

impl ConnectionConfig {
    /// Builds a config with DSH defaults (`requestTimeoutMs=30s`, `leaseMs=30s`).
    #[must_use]
    pub fn new(host: Host, helper: HelperConfig, launch: HelperLaunch) -> Self {
        Self {
            host,
            helper,
            launch,
            request_timeout: Duration::from_secs(30),
            lease: Duration::from_secs(30),
            max_frame_bytes: SSH_MAX_FRAME_BYTES,
            max_pending: SSH_MAX_PENDING,
        }
    }
}

/// Verified hello from the remote helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Protocol version.
    pub protocol: u32,
    /// Helper digest.
    pub hash: String,
    /// `node-script` or `executable`.
    pub kind: String,
    /// Remote platform.
    pub platform: String,
    /// Helper-managed root.
    pub root: String,
    /// Remote workspace.
    pub workspace: String,
    /// Absolute executable path reported by the helper.
    #[serde(default)]
    pub executable: String,
    /// PTC bootstrap digest when the helper launched with a bootstrap path.
    #[serde(
        default,
        rename = "bootstrapHash",
        skip_serializing_if = "Option::is_none"
    )]
    pub bootstrap_hash: Option<String>,
}

/// Stream endpoint published by `process.prepare`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamEndpoint {
    /// Absolute remote socket / fifo path under the helper root.
    pub path: String,
    /// 64-hex capability token.
    pub capability: String,
}

/// Prepared process handle from the helper.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedProcess {
    /// Process id (UUID from helper).
    pub id: String,
    /// Authenticated stream endpoints.
    #[serde(default)]
    pub streams: PreparedStreams,
}

/// Named stream endpoints on a prepared process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedStreams {
    /// stdin endpoint.
    #[serde(default)]
    pub stdin: Option<StreamEndpoint>,
    /// stdout endpoint.
    #[serde(default)]
    pub stdout: Option<StreamEndpoint>,
    /// stderr endpoint.
    #[serde(default)]
    pub stderr: Option<StreamEndpoint>,
    /// control endpoint.
    #[serde(default)]
    pub control: Option<StreamEndpoint>,
    /// terminal (PTY) endpoint.
    #[serde(default)]
    pub terminal: Option<StreamEndpoint>,
}

/// Terminal spawn parameters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSpawn {
    /// Remote argv (absolute executable first).
    pub argv: Vec<String>,
    /// Remote cwd.
    pub cwd: String,
    /// TERM value.
    pub terminal_type: String,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

impl Default for TerminalSpawn {
    fn default() -> Self {
        Self {
            argv: vec!["/bin/sh".to_owned()],
            cwd: "/".to_owned(),
            terminal_type: "xterm".to_owned(),
            cols: 80,
            rows: 24,
        }
    }
}

/// Live OpenSSH ControlMaster + helper RPC session.
pub struct HelperConnection {
    config: ConnectionConfig,
    hello: Hello,
    peer: Arc<SshRpcPeer>,
    child: Mutex<Option<Child>>,
    control_dir: PathBuf,
    cancel: CancellationToken,
    heartbeat: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl HelperConnection {
    /// Starts ControlMaster, launches the helper, verifies hello + digest, starts heartbeats.
    ///
    /// # Errors
    ///
    /// Fail-closed when `ssh` is missing, helper digest mismatches, or hello is rejected.
    pub async fn connect(config: ConnectionConfig) -> Result<Arc<Self>, SshError> {
        if !OpenSshTransport::new().is_available() {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: "`ssh` is not installed on this host".to_owned(),
            });
        }
        if config.lease < Duration::from_secs(3) || config.lease > Duration::from_secs(600) {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: "leaseMs must be between 3000 and 600000".to_owned(),
            });
        }

        let control_dir = tempfile_dir().map_err(|reason| SshError::Unreachable {
            host: config.host.display(),
            reason,
        })?;
        let control_path = control_dir.join("master");
        let remote_command = launch_command(&config.launch, &config.helper.path);
        let dest = destination(&config.host);

        let mut child = TokioCommand::new("ssh")
            .args([
                "-T",
                "-M",
                "-S",
                &control_path.display().to_string(),
                "-o",
                "ControlPersist=no",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ServerAliveInterval=10",
                "-o",
                "ServerAliveCountMax=3",
                "-p",
                &config.host.port.to_string(),
                &dest,
                &remote_command,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| SshError::Unreachable {
                host: config.host.display(),
                reason: error.to_string(),
            })?;

        let stdin = child.stdin.take().ok_or_else(|| SshError::Disconnected {
            host: config.host.display(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| SshError::Disconnected {
            host: config.host.display(),
        })?;
        // Drain stderr so the SSH child cannot block on a full pipe.
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }

        let peer = Arc::new(SshRpcPeer::start(
            stdout,
            stdin,
            config.max_frame_bytes,
            config.max_pending,
        ));

        let (bootstrap_path, expected_bootstrap_hash) = match &config.launch {
            HelperLaunch::NodeScript {
                bootstrap_path,
                bootstrap_hash,
                ..
            } => (bootstrap_path.clone(), bootstrap_hash.clone()),
            HelperLaunch::Executable => (None, None),
        };
        let mut hello_params = serde_json::json!({
            "protocol": SSH_PROTOCOL_VERSION,
            "workspace": config.helper.workspace,
            "leaseMs": config.lease.as_millis() as u64,
        });
        if let Some(path) = &bootstrap_path {
            hello_params
                .as_object_mut()
                .expect("hello params object")
                .insert("bootstrapPath".to_owned(), serde_json::json!(path));
        }
        let hello_value = peer
            .request("hello", hello_params, config.request_timeout)
            .await
            .map_err(|error| map_rpc(config.host.display(), error))?;
        let hello: Hello = serde_json::from_value(hello_value).map_err(|error| {
            SshError::Unreachable {
                host: config.host.display(),
                reason: format!("invalid hello: {error}"),
            }
        })?;
        if hello.protocol != SSH_PROTOCOL_VERSION {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: format!(
                    "SSH helper protocol {} != {}",
                    hello.protocol, SSH_PROTOCOL_VERSION
                ),
            });
        }
        if hello.hash != config.helper.hash {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: "SSH helper digest differs from the configured artifact".to_owned(),
            });
        }
        let expected_kind = match &config.launch {
            HelperLaunch::Executable => "executable",
            HelperLaunch::NodeScript { .. } => "node-script",
        };
        if hello.kind != expected_kind {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: "SSH helper runtime differs from the configured launch kind".to_owned(),
            });
        }
        // Fail-closed: a configured bootstrap hash must match the helper's reported digest.
        // Both sides absent is fine (executable launch / no PTC bootstrap).
        if hello.bootstrap_hash.as_deref() != expected_bootstrap_hash.as_deref() {
            return Err(SshError::Unreachable {
                host: config.host.display(),
                reason: "SSH PTC bootstrap digest differs from the configured artifact".to_owned(),
            });
        }

        let cancel = CancellationToken::new();
        let conn = Arc::new(Self {
            config,
            hello,
            peer: Arc::clone(&peer),
            child: Mutex::new(Some(child)),
            control_dir,
            cancel: cancel.clone(),
            heartbeat: Mutex::new(None),
        });
        conn.start_heartbeat().await;
        Ok(conn)
    }

    /// Attaches an already-verified peer (unit tests / injected transports).
    pub fn from_peer(
        config: ConnectionConfig,
        hello: Hello,
        peer: Arc<SshRpcPeer>,
        control_dir: PathBuf,
    ) -> Arc<Self> {
        let cancel = CancellationToken::new();
        Arc::new(Self {
            config,
            hello,
            peer,
            child: Mutex::new(None),
            control_dir,
            cancel,
            heartbeat: Mutex::new(None),
        })
    }

    /// Verified hello.
    #[must_use]
    pub fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Connection config.
    #[must_use]
    pub fn config(&self) -> &ConnectionConfig {
        &self.config
    }

    /// Sends a helper method.
    pub async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, SshError> {
        if self.cancel.is_cancelled() {
            return Err(SshError::Disconnected {
                host: self.config.host.display(),
            });
        }
        self.peer
            .request(method, params, self.config.request_timeout)
            .await
            .map_err(|error| map_rpc(self.config.host.display(), error))
    }

    /// Heartbeat once (also used by the background lease loop).
    ///
    /// Timeout is `lease/2`, matching DSH: a heartbeat that waits the full request timeout can
    /// outlive the remote lease and look healthy while the helper is already gone.
    pub async fn heartbeat(&self) -> Result<(), SshError> {
        if self.cancel.is_cancelled() {
            return Err(SshError::Disconnected {
                host: self.config.host.display(),
            });
        }
        let timeout = (self.config.lease / 2).max(Duration::from_millis(1));
        self.peer
            .request("heartbeat", serde_json::json!({}), timeout)
            .await
            .map_err(|error| map_rpc(self.config.host.display(), error))?;
        Ok(())
    }

    /// Prepares a terminal process on the remote helper (PTY multiplex).
    pub async fn prepare_terminal(&self, spawn: &TerminalSpawn) -> Result<PreparedProcess, SshError> {
        if spawn.argv.is_empty() {
            return Err(SshError::Unreachable {
                host: self.config.host.display(),
                reason: "blank terminal argv".to_owned(),
            });
        }
        let params = serde_json::json!({
            "argv": spawn.argv,
            "cwd": spawn.cwd,
            "graceMs": 1_000,
            "terminal": {
                "terminalType": spawn.terminal_type,
                "cols": spawn.cols,
                "rows": spawn.rows,
            }
        });
        let value = self.request("process.prepare", params).await?;
        serde_json::from_value(value).map_err(|error| SshError::Unreachable {
            host: self.config.host.display(),
            reason: format!("invalid prepared process: {error}"),
        })
    }

    /// Starts a previously prepared process.
    pub async fn process_start(&self, id: &str) -> Result<(), SshError> {
        self.request("process.start", serde_json::json!({ "id": id }))
            .await?;
        Ok(())
    }

    /// Terminates a process handle.
    pub async fn process_terminate(&self, id: &str) -> Result<(), SshError> {
        self.request("process.terminate", serde_json::json!({ "id": id }))
            .await?;
        Ok(())
    }

    /// Closes the helper (`close` RPC) then tears down ControlMaster.
    pub async fn dispose(self: &Arc<Self>) {
        self.cancel.cancel();
        if let Some(handle) = self.heartbeat.lock().await.take() {
            handle.abort();
        }
        let _ = self
            .peer
            .request(
                "close",
                serde_json::json!({}),
                self.config.request_timeout,
            )
            .await;
        self.peer
            .close(crate::ssh::rpc::RpcError::Disconnected)
            .await;
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
        let _ = tokio::fs::remove_dir_all(&self.control_dir).await;
    }

    async fn start_heartbeat(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let interval = (self.config.lease.as_millis() / 3).max(1) as u64;
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(interval));
            loop {
                ticker.tick().await;
                if this.cancel.is_cancelled() {
                    break;
                }
                if this.heartbeat().await.is_err() {
                    this.cancel.cancel();
                    break;
                }
            }
        });
        *self.heartbeat.lock().await = Some(handle);
    }
}

fn launch_command(launch: &HelperLaunch, helper: &str) -> String {
    let quote = |value: &str| format!("'{}'", value.replace('\'', "'\\''"));
    match launch {
        HelperLaunch::Executable => {
            format!("NODE_OPTIONS='--disable-sigusr1' {}", quote(helper))
        }
        HelperLaunch::NodeScript { node, .. } => {
            format!(
                "{} --disable-sigusr1 {}",
                quote(node),
                quote(helper)
            )
        }
    }
}

fn map_rpc(host: String, error: crate::ssh::rpc::RpcError) -> SshError {
    match error {
        crate::ssh::rpc::RpcError::Disconnected | crate::ssh::rpc::RpcError::Cancelled => {
            SshError::Disconnected { host }
        }
        crate::ssh::rpc::RpcError::Timeout => SshError::Timeout {
            host,
            seconds: 30,
        },
        other => SshError::Unreachable {
            host,
            reason: other.to_string(),
        },
    }
}

fn tempfile_dir() -> Result<PathBuf, String> {
    let mut dir = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.push(format!("girder-ssh-{stamp}"));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// OpenSSH `-tt` PTY session (fallback when helper RPC streams are unavailable).
pub struct OpensshPty {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    host: String,
}

impl OpensshPty {
    /// Allocates a remote PTY via `ssh -tt` and runs `argv` under a login shell cwd.
    pub async fn spawn(host: &Host, spawn: &TerminalSpawn) -> Result<Self, SshError> {
        Self::spawn_with_binary("ssh", host, spawn).await
    }

    /// Like [`Self::spawn`] but with an explicit OpenSSH binary path/name.
    pub async fn spawn_with_binary(
        binary: &str,
        host: &Host,
        spawn: &TerminalSpawn,
    ) -> Result<Self, SshError> {
        let probe = OpenSshTransport {
            binary: binary.to_owned(),
            extra_args: Vec::new(),
        };
        if !probe.is_available() {
            return Err(SshError::Unreachable {
                host: host.display(),
                reason: format!("`{binary}` is not installed on this host"),
            });
        }
        if spawn.argv.is_empty() {
            return Err(SshError::Unreachable {
                host: host.display(),
                reason: "blank terminal argv".to_owned(),
            });
        }
        let remote = format!(
            "cd {} && exec {}",
            shell_quote(&spawn.cwd),
            spawn
                .argv
                .iter()
                .map(|a| shell_quote(a))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let dest = destination(host);
        let mut child = TokioCommand::new(binary)
            .args([
                "-tt",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-p",
                &host.port.to_string(),
                &dest,
                &remote,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| SshError::Unreachable {
                host: host.display(),
                reason: error.to_string(),
            })?;
        let stdin = child.stdin.take().ok_or_else(|| SshError::Disconnected {
            host: host.display(),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| SshError::Disconnected {
            host: host.display(),
        })?;
        if let Some(mut stderr) = child.stderr.take() {
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                loop {
                    match stderr.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
        }
        Ok(Self {
            child,
            stdin,
            stdout,
            host: host.display(),
        })
    }

    /// Writes bytes to the remote PTY.
    pub async fn write(&mut self, data: &[u8]) -> Result<(), SshError> {
        self.stdin
            .write_all(data)
            .await
            .map_err(|_| SshError::Disconnected {
                host: self.host.clone(),
            })?;
        self.stdin
            .flush()
            .await
            .map_err(|_| SshError::Disconnected {
                host: self.host.clone(),
            })?;
        Ok(())
    }

    /// Reads available output (up to `max` bytes).
    pub async fn read(&mut self, max: usize) -> Result<Vec<u8>, SshError> {
        let mut buf = vec![0u8; max.max(1)];
        let n = self
            .stdout
            .read(&mut buf)
            .await
            .map_err(|_| SshError::Disconnected {
                host: self.host.clone(),
            })?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Terminates the SSH child.
    pub async fn kill(mut self) -> Result<(), SshError> {
        let _ = self.child.kill().await;
        Ok(())
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::helper::HelperConfig;

    #[test]
    fn launch_command_quotes_helper() {
        let cmd = launch_command(&HelperLaunch::Executable, "/opt/helper");
        assert!(cmd.contains("/opt/helper"));
        assert!(cmd.contains("NODE_OPTIONS"));
    }

    #[test]
    fn lease_bounds_documented() {
        let helper = HelperConfig::new(
            "/opt/helper",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "/tmp/ws",
        )
        .unwrap();
        let config = ConnectionConfig::new(
            Host::new("localhost").unwrap(),
            helper,
            HelperLaunch::Executable,
        );
        assert_eq!(config.lease, Duration::from_secs(30));
    }
}
