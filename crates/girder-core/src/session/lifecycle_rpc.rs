//! Archive storage abstraction used to filter archived sessions from session listings.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};

use girder_core::SessionRecord;

/// What an [`ArchiveStore`] can fail with.
#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    /// The deployment has nowhere to record an archive mark.
    #[error("no archive storage is configured: {reason}")]
    Unavailable {
        /// What is missing, in words a host operator can act on.
        reason: String,
    },

    /// The store exists but could not record the mark.
    #[error("{0}")]
    Failed(String),
}

impl ArchiveError {
    #[must_use]
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn failed(message: impl Into<String>) -> Self {
        Self::Failed(message.into())
    }
}

/// Where archive marks live.
pub trait ArchiveStore: Send + Sync {
    /// Whether this session is archived.
    fn is_archived(&self, session_id: &str) -> bool;

    /// Marks a session archived.
    fn mark_archived(&self, session_id: &str) -> Result<bool, ArchiveError>;

    /// Every archived id.
    fn archived_ids(&self) -> Vec<String>;
}

/// The archive store a deployment gets when it supplies none.
#[derive(Debug)]
pub struct UnavailableArchiveStore {
    reason: String,
}

impl UnavailableArchiveStore {
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    #[must_use]
    pub fn default_reason() -> Self {
        Self::new("no archive store is configured")
    }
}

impl ArchiveStore for UnavailableArchiveStore {
    fn is_archived(&self, _session_id: &str) -> bool {
        false
    }

    fn mark_archived(&self, _session_id: &str) -> Result<bool, ArchiveError> {
        Err(ArchiveError::unavailable(self.reason.clone()))
    }

    fn archived_ids(&self) -> Vec<String> {
        Vec::new()
    }
}

/// An archive store held in memory.
#[derive(Debug, Default)]
pub struct MemoryArchiveStore {
    ids: Mutex<BTreeSet<String>>,
}

impl MemoryArchiveStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeSet<String>> {
        self.ids.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ArchiveStore for MemoryArchiveStore {
    fn is_archived(&self, session_id: &str) -> bool {
        self.lock().contains(session_id)
    }

    fn mark_archived(&self, session_id: &str) -> Result<bool, ArchiveError> {
        Ok(self.lock().insert(session_id.to_owned()))
    }

    fn archived_ids(&self) -> Vec<String> {
        self.lock().iter().cloned().collect()
    }
}

/// Removes archived sessions from a listing.
pub fn retain_visible(records: &mut Vec<SessionRecord>, archive: &dyn ArchiveStore) {
    records.retain(|record| !archive.is_archived(&record.id));
}
