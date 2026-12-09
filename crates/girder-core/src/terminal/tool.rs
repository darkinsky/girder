//! Launcher trait for starting terminal shells on the host.

use std::sync::Arc;

use crate::core::scope::BoxFut;
use crate::terminal::{Launch, Shell};

/// Builds the shells terminal sessions run.
pub trait TerminalLauncher: Send + Sync {
    /// Starts a shell for `spec`.
    fn launch(&self, spec: Launch) -> BoxFut<Result<Arc<dyn Shell>, String>>;
}

/// A launcher that refuses every request, with a reason.
#[derive(Clone, Debug)]
pub struct UnavailableLauncher {
    reason: String,
}

impl UnavailableLauncher {
    /// Refuses every launch with `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// Refuses because this build has no [`Shell`] implementation to start.
    #[must_use]
    pub fn no_shell() -> Self {
        Self::new(
            "no `Shell` implementation is wired into this deployment, so no terminal can be started; \
             the host must supply a `TerminalLauncher`",
        )
    }
}

impl Default for UnavailableLauncher {
    fn default() -> Self {
        Self::no_shell()
    }
}

impl TerminalLauncher for UnavailableLauncher {
    fn launch(&self, _spec: Launch) -> BoxFut<Result<Arc<dyn Shell>, String>> {
        let reason = self.reason.clone();
        Box::pin(async move { Err(reason) })
    }
}
