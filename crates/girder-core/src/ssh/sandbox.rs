//! Remote sandbox confinement over SSH (`sandbox-ssh` alignment).
//!
//! Full DSH sandbox-ssh forwards seatbelt/bwrap through the helper RPC. Girder exposes the same
//! decision surface: when a helper is not configured, confinement requests fail closed rather
//! than pretending the remote host is sandboxed.

use std::sync::Arc;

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

/// Remote sandbox gate for one host.
#[derive(Clone)]
pub struct SshSandbox {
    host: Host,
    transport: Arc<dyn Transport>,
    helper: Option<HelperConfig>,
}

impl std::fmt::Debug for SshSandbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshSandbox")
            .field("host", &self.host.display())
            .field("helper", &self.helper)
            .finish()
    }
}

impl SshSandbox {
    /// Builds a sandbox gate. Without `helper`, every confine request is denied.
    #[must_use]
    pub fn new(host: Host, transport: Arc<dyn Transport>) -> Self {
        Self {
            host,
            transport,
            helper: None,
        }
    }

    /// Attaches expected helper identity (path + SHA-256).
    #[must_use]
    pub fn with_helper(mut self, helper: HelperConfig) -> Self {
        self.helper = Some(helper);
        self
    }

    /// Probes the remote helper and returns whether confinement is allowed.
    pub async fn check(&self) -> Result<SshSandboxVerdict, SshError> {
        let Some(helper) = &self.helper else {
            return Ok(SshSandboxVerdict::Denied {
                reason: "no SSH helper is configured; remote sandbox confinement is unavailable"
                    .to_owned(),
            });
        };
        let probe = HelperProbe::new(self.host.clone(), Arc::clone(&self.transport), helper.clone());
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
}
