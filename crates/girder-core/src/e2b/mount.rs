//! E2B tool-chain mount (`dsh-e2b` / fs / subprocess wiring).
//!
//! Mounting is an explicit Host selection equivalent to loading `@deepseek-ai/dsh-e2b` +
//! `dsh-fs-e2b` + `dsh-subprocess-e2b`. A present `E2B_API_KEY` alone does **not** mount.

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

    /// Ensures the sandbox exists so the first tool call is warm.
    pub async fn warm(&self) -> Result<(), E2BError> {
        let _ = self.runtime.get_sandbox().await?;
        Ok(())
    }

    /// Disposes the shared sandbox. A missing sandbox is quiescence.
    pub async fn dispose(&self) -> Result<(), E2BError> {
        self.runtime.dispose().await
    }
}

/// Mounts E2B because the Host explicitly selected it.
///
/// Missing/blank key, relative cwd, or non-positive timeout fail immediately.
pub fn mount_selected(config: Config) -> Result<E2BMount, E2BError> {
    let runtime = Arc::new(Runtime::new(config)?);
    Ok(E2BMount::from_runtime(runtime))
}

/// Legacy helper: never mounts from a key alone. Prefer [`mount_selected`].
///
/// Returns `Ok(None)` so callers that have not selected E2B stay local even when
/// `E2B_API_KEY` is set.
pub fn try_mount(_config: Config) -> Result<Option<E2BMount>, E2BError> {
    Ok(None)
}

/// Does not mount from the environment key. Selection is explicit.
pub fn try_mount_from_env() -> Result<Option<E2BMount>, E2BError> {
    try_mount(Config::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_alone_does_not_mount() {
        let config = Config {
            api_key: Some("present-but-not-selected".to_owned()),
            ..Config::default()
        };
        let mounted = try_mount(config).expect("ok");
        assert!(mounted.is_none());
    }

    #[test]
    fn selected_empty_key_fails_with_upstream_text() {
        let config = Config {
            api_key: Some(String::new()),
            ..Config::default()
        };
        let error = mount_selected(config).unwrap_err();
        assert_eq!(
            error.to_string(),
            "dsh-e2b: configure apiKey or set E2B_API_KEY"
        );
    }
}
