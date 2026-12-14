//! Optional E2B tool-chain mount (`dsh-e2b` / fs / subprocess wiring).
//!
//! When `E2B_API_KEY` (or an explicit config) is present, [`try_mount`] builds a shared
//! [`Runtime`] plus filesystem and subprocess adapters. Without a key it returns `None`
//! (fail-closed: the local tool chain stays mounted; E2B is simply absent).

use std::sync::Arc;

use crate::e2b::fs::E2BFileSystem;
use crate::e2b::subprocess::E2BSubprocess;
use crate::e2b::{Config, E2BError, Runtime};

/// Mounted E2B adapters for one process.
#[derive(Clone)]
pub struct E2BMount {
    /// Shared sandbox owner.
    pub runtime: Arc<Runtime>,
    /// Filesystem adapter.
    pub fs: E2BFileSystem,
    /// Subprocess / PTY adapter.
    pub subprocess: E2BSubprocess,
}

impl std::fmt::Debug for E2BMount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2BMount")
            .field("cwd", &self.runtime.cwd())
            .finish()
    }
}

impl E2BMount {
    /// Builds adapters over an existing runtime.
    #[must_use]
    pub fn from_runtime(runtime: Arc<Runtime>) -> Self {
        Self {
            fs: E2BFileSystem::new(Arc::clone(&runtime)),
            subprocess: E2BSubprocess::new(Arc::clone(&runtime)),
            runtime,
        }
    }

    /// Ensures the sandbox exists (lazy create) so the first tool call is warm.
    pub async fn warm(&self) -> Result<(), E2BError> {
        let _ = self.runtime.get_sandbox().await?;
        Ok(())
    }

    /// Disposes the shared sandbox.
    pub async fn dispose(&self) -> Result<(), E2BError> {
        self.runtime.dispose().await
    }
}

/// Attempts to mount E2B from config / environment.
///
/// Returns `Ok(None)` when no API key is configured (local tools remain the default).
/// Returns `Err` only when a key is present but the runtime cannot be constructed.
pub fn try_mount(config: Config) -> Result<Option<E2BMount>, E2BError> {
    if config.resolved_api_key().is_none() {
        return Ok(None);
    }
    let runtime = Arc::new(Runtime::new(config)?);
    Ok(Some(E2BMount::from_runtime(runtime)))
}

/// Mounts from the environment (`E2B_API_KEY`).
pub fn try_mount_from_env() -> Result<Option<E2BMount>, E2BError> {
    try_mount(Config::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_key_returns_none() {
        let config = Config {
            api_key: Some(String::new()),
            ..Config::default()
        };
        // May still see a real env key; assert the helper error constant instead when forced.
        if config.resolved_api_key().is_none() {
            let mounted = try_mount(config).expect("ok");
            assert!(mounted.is_none());
        }
    }
}
