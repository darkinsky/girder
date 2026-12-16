//! Remote sandbox confinement over SSH (`sandbox-ssh` alignment).
//!
//! DSH `sandbox-ssh` resolves each confinement request through the helper RPC method `sandbox`
//! with `{ argv, policy }`, returning a confined argv plus enforcement metadata. Without a live
//! helper connection Girder fails closed (`Denied` / `Unreachable`) rather than pretending the
//! remote host is sandboxed.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ssh::connection::HelperConnection;
use crate::ssh::helper::{HelperConfig, HelperProbe};
use crate::ssh::{Host, SshError, Transport};

/// Why a remote sandbox request was refused or accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SshSandboxVerdict {
    /// Remote helper verified; confinement may proceed through helper methods.
    Allowed {
        /// Verified helper root on the remote host.
        helper_root: String,
    },
    /// No helper / digest mismatch / transport missing — do not run unconfined.
    Denied {
        /// Human-readable reason (never empty).
        reason: String,
    },
}

/// Confined argv returned by the remote helper (`sandbox` RPC result).
///
/// Named distinctly from the local [`crate::sandbox::policy::ConfinedArgv`] so both can coexist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshConfinedArgv {
    /// Argv the subprocess should actually execute.
    pub argv: Vec<String>,
    /// Enforcement completeness claimed by the remote runner.
    pub enforcement: String,
    /// Denial signatures the runner emits when a confinement rule trips.
    #[serde(rename = "denialSignatures", default)]
    pub denial_signatures: Vec<String>,
    /// Rules that classify runner exit codes / fatal lines.
    #[serde(rename = "runnerFailureRules", default)]
    pub runner_failure_rules: Vec<Value>,
}

/// Remote sandbox gate for one host.
#[derive(Clone)]
pub struct SshSandbox {
    host: Host,
    transport: Arc<dyn Transport>,
    helper: Option<HelperConfig>,
    connection: Option<Arc<HelperConnection>>,
}

impl std::fmt::Debug for SshSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSandbox")
            .field("host", &self.host.display())
            .field("helper", &self.helper)
            .field("has_connection", &self.connection.is_some())
            .finish()
    }
}

impl SshSandbox {
    /// Builds a sandbox gate. Without `helper` / connection, every confine request is denied.
    #[must_use]
    pub fn new(host: Host, transport: Arc<dyn Transport>) -> Self {
        Self {
            host,
            transport,
            helper: None,
            connection: None,
        }
    }

    /// Attaches expected helper identity (path + SHA-256) for digest probes.
    #[must_use]
    pub fn with_helper(mut self, helper: HelperConfig) -> Self {
        self.helper = Some(helper);
        self
    }

    /// Attaches a live helper RPC connection so [`Self::confine`] can call `sandbox`.
    #[must_use]
    pub fn with_connection(mut self, connection: Arc<HelperConnection>) -> Self {
        self.connection = Some(connection);
        self
    }

    /// Probes the remote helper and returns whether confinement is allowed.
    pub async fn check(&self) -> Result<SshSandboxVerdict, SshError> {
        if let Some(connection) = &self.connection {
            let root = connection.hello().root.clone();
            if root.is_empty() {
                return Ok(SshSandboxVerdict::Denied {
                    reason: "SSH helper hello reported an empty root".to_owned(),
                });
            }
            return Ok(SshSandboxVerdict::Allowed { helper_root: root });
        }
        let Some(helper) = &self.helper else {
            return Ok(SshSandboxVerdict::Denied {
                reason: "no SSH helper is configured; remote sandbox confinement is unavailable"
                    .to_owned(),
            });
        };
        let probe = HelperProbe::new(
            self.host.clone(),
            Arc::clone(&self.transport),
            helper.clone(),
        );
        match probe.verify().await {
            Ok(hello) => Ok(SshSandboxVerdict::Allowed {
                helper_root: hello.root,
            }),
            Err(SshError::Unreachable { reason, .. }) => Ok(SshSandboxVerdict::Denied { reason }),
            Err(other) => Err(other),
        }
    }

    /// Requires an allowed verdict or returns [`SshError::Unreachable`].
    pub async fn require(&self) -> Result<String, SshError> {
        match self.check().await? {
            SshSandboxVerdict::Allowed { helper_root } => Ok(helper_root),
            SshSandboxVerdict::Denied { reason } => Err(SshError::Unreachable {
                host: self.host.display(),
                reason,
            }),
        }
    }

    /// Resolves `argv` + `policy` through the helper `sandbox` RPC (DSH sandbox-ssh).
    ///
    /// # Errors
    ///
    /// Fail-closed when no live helper connection is attached, the helper refuses the request, or
    /// the result shape is invalid. Never returns the original argv as if it were confined.
    pub async fn confine(
        &self,
        argv: &[String],
        policy: &Value,
    ) -> Result<SshConfinedArgv, SshError> {
        if argv.is_empty() {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: "sandbox confinement requires a non-empty argv".to_owned(),
            });
        }
        let Some(connection) = &self.connection else {
            return Err(SshError::Unreachable {
                host: self.host.display(),
                reason: "no SSH helper connection; remote sandbox confinement is unavailable"
                    .to_owned(),
            });
        };
        let _ = self.require().await?;
        let value = connection
            .request(
                "sandbox",
                serde_json::json!({
                    "argv": argv,
                    "policy": policy,
                }),
            )
            .await?;
        serde_json::from_value(value).map_err(|error| SshError::Unreachable {
            host: self.host.display(),
            reason: format!("invalid sandbox confinement result: {error}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh::Unavailable;

    #[tokio::test]
    async fn without_helper_is_denied() {
        let sandbox = SshSandbox::new(Host::new("h").unwrap(), Arc::new(Unavailable));
        let verdict = sandbox.check().await.expect("ok");
        assert!(matches!(verdict, SshSandboxVerdict::Denied { .. }));
    }

    #[tokio::test]
    async fn confine_without_connection_fails_closed() {
        let sandbox = SshSandbox::new(Host::new("h").unwrap(), Arc::new(Unavailable));
        let err = sandbox
            .confine(
                &["true".to_owned()],
                &serde_json::json!({ "mode": "read-only" }),
            )
            .await
            .expect_err("no connection");
        assert!(matches!(err, SshError::Unreachable { .. }));
    }
}
