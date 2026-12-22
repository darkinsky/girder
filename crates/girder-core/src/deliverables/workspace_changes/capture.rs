//! Whole-file captures around file-tool edits.
//!
//! Upstream `packages/deliverables/workspace-changes/src/capture.ts`.

use std::path::{Path, PathBuf};

/// Bytes git inspects for a NUL byte before treating content as binary.
const BINARY_PROBE_BYTES: usize = 8000;

/// One captured side of a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Capture {
    /// No file at the path.
    Absent,
    /// A regular file larger than the configured cap.
    Oversized,
    /// A stored copy, named by the SHA-1 of its bytes.
    File {
        /// Content-addressed copy.
        file: PathBuf,
        /// Whether the first 8000 bytes contain a NUL.
        binary: bool,
    },
}

/// Store the current content of one path.
pub async fn capture_file(
    absolute: &Path,
    directory: &Path,
    max_bytes: u64,
) -> Result<Option<Capture>, String> {
    let metadata = match tokio::fs::symlink_metadata(absolute).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(Capture::Absent));
        }
        Err(error) => return Err(error.to_string()),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let bytes = match tokio::fs::read(absolute).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Some(Capture::Absent));
        }
        Err(error) => return Err(error.to_string()),
    };
    if bytes.len() as u64 > max_bytes {
        return Ok(Some(Capture::Oversized));
    }
    tokio::fs::create_dir_all(directory)
        .await
        .map_err(|error| error.to_string())?;
    let digest = hex::encode(openssl::sha::sha1(&bytes));
    let file = directory.join(digest);
    match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .await
    {
        Ok(mut handle) => {
            use tokio::io::AsyncWriteExt as _;
            handle
                .write_all(&bytes)
                .await
                .map_err(|error| error.to_string())?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    let probe = bytes.len().min(BINARY_PROBE_BYTES);
    Ok(Some(Capture::File {
        file,
        binary: bytes[..probe].contains(&0),
    }))
}

/// Whether two captures are known to hold the same content.
#[must_use]
pub fn same_capture(a: &Capture, b: &Capture) -> bool {
    match (a, b) {
        (Capture::Absent, Capture::Absent) => true,
        (Capture::File { file: left, .. }, Capture::File { file: right, .. }) => left == right,
        _ => false,
    }
}

/// Whether a captured side holds binary content.
#[must_use]
pub fn is_binary(capture: &Capture) -> bool {
    matches!(capture, Capture::File { binary: true, .. })
}
