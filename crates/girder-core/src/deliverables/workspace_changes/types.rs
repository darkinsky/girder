//! Per-turn workspace change summaries and the Host service serving them.
//!
//! Upstream `packages/deliverables/workspace-changes/src/types.ts`.

use serde::{Deserialize, Serialize};

/// One file changed during a turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceChangedFile {
    /// Path relative to the Session working directory, or an absolute Host path outside it.
    pub path: String,
    /// Sort key and label.
    pub display: String,
    /// Lines added.
    pub added: u64,
    /// Lines deleted.
    pub deleted: u64,
    /// Present when git reported the file as binary, or a captured side holds a NUL byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<bool>,
    /// Present when a captured side exceeded `maxFileBytes`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oversized: Option<bool>,
}

/// Files changed during one top-level turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceChangesSummary {
    /// The turn whose file changes this summary describes.
    pub turn: u64,
    /// The Session working directory `path` values are relative to.
    pub cwd: String,
    /// Changed files in `display` order, capped at `maxFiles`.
    pub files: Vec<WorkspaceChangedFile>,
    /// Complete changed-file count, including files omitted by the cap.
    pub total: usize,
    /// Lines added over every changed file.
    pub added: u64,
    /// Lines deleted over every changed file.
    pub deleted: u64,
    /// Git tree ids of the turn-start and turn-end snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotIds>,
}

/// Git tree ids of a turn's snapshots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotIds {
    /// Turn-start tree.
    pub before: String,
    /// Turn-end tree.
    pub after: String,
}

/// One unified-diff hunk with three context lines.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceDiffHunk {
    /// First line of the hunk in the turn-start content, 1-based.
    #[serde(rename = "oldStart")]
    pub old_start: u64,
    /// Lines of the hunk taken from the turn-start content.
    #[serde(rename = "oldLines")]
    pub old_lines: u64,
    /// First line of the hunk in the turn-end content, 1-based.
    #[serde(rename = "newStart")]
    pub new_start: u64,
    /// Lines of the hunk taken from the turn-end content.
    #[serde(rename = "newLines")]
    pub new_lines: u64,
    /// Hunk body in order, each line prefixed with `+`, `-`, or a space.
    pub lines: Vec<String>,
}

/// The comparison of one listed file's turn-start and turn-end contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum WorkspaceFileDiff {
    /// Text comparison.
    #[serde(rename = "text")]
    Text {
        /// The listed file's `path`.
        path: String,
        /// The listed file's `display`.
        display: String,
        /// Whether the file existed at turn start.
        before: bool,
        /// Whether the file existed at turn end.
        after: bool,
        /// Hunks in file order.
        hunks: Vec<WorkspaceDiffHunk>,
        /// True when the comparison degraded to whole-file replacement.
        coarse: bool,
    },
    /// A side git reported as binary or that holds a NUL byte.
    #[serde(rename = "binary")]
    Binary {
        /// The listed file's `path`.
        path: String,
        /// The listed file's `display`.
        display: String,
    },
    /// A side larger than `maxFileBytes`.
    #[serde(rename = "oversized")]
    Oversized {
        /// The listed file's `path`.
        path: String,
        /// The listed file's `display`.
        display: String,
    },
}

/// Snapshot, capture, and comparison bounds.
#[derive(Clone, Debug)]
pub struct WorkspaceChangesConfig {
    /// Milliseconds one git command may run.
    pub timeout_ms: u64,
    /// Bytes of git output retained per command.
    pub output_max_bytes: usize,
    /// Maximum files carried by one summary.
    pub max_files: usize,
    /// Bytes a file may hold to be captured or compared.
    pub max_file_bytes: u64,
    /// Milliseconds a line comparison may run.
    pub diff_timeout_ms: u64,
}

impl Default for WorkspaceChangesConfig {
    fn default() -> Self {
        Self {
            timeout_ms: 30_000,
            output_max_bytes: 8 * 1024 * 1024,
            max_files: 500,
            max_file_bytes: 2 * 1024 * 1024,
            diff_timeout_ms: 100,
        }
    }
}

impl WorkspaceChangesConfig {
    /// Rejects a non-positive bound.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("timeoutMs", self.timeout_ms),
            ("outputMaxBytes", self.output_max_bytes as u64),
            ("maxFiles", self.max_files as u64),
            ("maxFileBytes", self.max_file_bytes),
            ("diffTimeoutMs", self.diff_timeout_ms),
        ] {
            if value < 1 {
                return Err(format!(
                    "workspace-changes requires a positive integer {field}"
                ));
            }
        }
        Ok(())
    }
}
