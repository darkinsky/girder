//! Default model selection for an agent without a session-specific selection.
//!
//! Upstream `packages/core/agent-default-model`. Cordis `Volatile` config and the config editor
//! are out of scope; this Host keeps the same `currentSelection` / `saveSelection` surface.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use crate::core::agent::ModelSelection;

/// Owns the default model selection independently of any Host transport.
pub struct AgentDefaultModel {
    current: Mutex<ModelSelection>,
    path: Option<PathBuf>,
}

impl AgentDefaultModel {
    /// Builds a store with `initial` as the composition default.
    #[must_use]
    pub fn new(initial: ModelSelection) -> Self {
        Self {
            current: Mutex::new(initial),
            path: None,
        }
    }

    /// Persists later [`Self::save_selection`] writes to `path`.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        if let Some(path) = &self.path
            && let Ok(bytes) = std::fs::read(path)
            && let Ok(saved) = serde_json::from_slice::<ModelSelection>(&bytes)
        {
            *self.current.lock().unwrap_or_else(PoisonError::into_inner) = saved;
        }
        self
    }

    /// Read the current default model selection.
    #[must_use]
    pub fn current_selection(&self) -> ModelSelection {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Save the complete default model selection.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when a configured path cannot be written. A store without a path
    /// keeps the in-memory selection.
    pub fn save_selection(&self, next: ModelSelection) -> Result<(), String> {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = next.clone();
        let Some(path) = &self.path else {
            return Ok(());
        };
        write_selection(path, &next)
    }
}

fn write_selection(path: &Path, selection: &ModelSelection) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(selection).map_err(|error| error.to_string())?;
    std::fs::write(path, bytes).map_err(|error| error.to_string())
}
