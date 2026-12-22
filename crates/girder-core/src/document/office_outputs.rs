//! Private, bounded, Session-owned files for converted and recalculated Office outputs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::office_engine::EngineError;

/// Default retention: 24 hours.
pub const DEFAULT_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
/// Default store budget: 512 MiB.
pub const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;

struct Entry {
    path: PathBuf,
    directory: PathBuf,
    owner: String,
    bytes: u64,
    saved_at: Instant,
}

/// Session-owned converted files.
pub struct OutputStore {
    root: PathBuf,
    retention: Duration,
    max_bytes: u64,
    inner: Mutex<Inner>,
    saving: Mutex<()>,
}

struct Inner {
    entries: HashMap<PathBuf, Entry>,
    bytes: u64,
}

impl OutputStore {
    /// Opens a store at `root`, creating it on first save.
    #[must_use]
    pub fn new(root: PathBuf, retention: Duration, max_bytes: u64) -> Self {
        let store = Self {
            root,
            retention,
            max_bytes,
            inner: Mutex::new(Inner {
                entries: HashMap::new(),
                bytes: 0,
            }),
            saving: Mutex::new(()),
        };
        store.sweep_expired();
        store
    }

    /// Default Host location: `$GIRDER_HOME/office-kit/outputs` or `~/.girder/office-kit/outputs`.
    #[must_use]
    pub fn default_root() -> PathBuf {
        crate::attachment::file::environment_root()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("office-kit")
            .join("outputs")
    }

    /// Absolute directory holding retained outputs.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Saves one output for `owner`.
    ///
    /// # Errors
    ///
    /// `output-too-large` when the file alone exceeds the budget, `unavailable` when older files
    /// cannot be deleted to make room.
    pub fn save(&self, owner: &str, name: &str, data: &[u8]) -> Result<PathBuf, EngineError> {
        let _saving = self
            .saving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.evict_expired();
        if data.len() as u64 > self.max_bytes {
            return Err(EngineError {
                code: "output-too-large",
                message: format!(
                    "The output exceeds the {}-byte output store limit.",
                    self.max_bytes
                ),
            });
        }
        {
            let mut inner = self.lock();
            while inner.bytes + data.len() as u64 > self.max_bytes {
                let Some(oldest) = inner
                    .entries
                    .values()
                    .min_by_key(|entry| entry.saved_at)
                    .map(|entry| entry.path.clone())
                else {
                    break;
                };
                self.remove_locked(&mut inner, &oldest);
            }
            if inner.bytes + data.len() as u64 > self.max_bytes {
                return Err(EngineError {
                    code: "unavailable",
                    message: "Earlier outputs could not be deleted to make room for this output."
                        .to_owned(),
                });
            }
        }
        let owner_dir = self.root.join(owner_directory(owner));
        mkdir_owner_only(&self.root)?;
        mkdir_owner_only(&owner_dir)?;
        let directory = owner_dir.join(uuid_v4());
        mkdir_owner_only(&directory)?;
        let file_name = Path::new(name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("output.bin");
        let path = directory.join(file_name);
        if let Err(error) = write_owner_only(&path, data) {
            let _ = std::fs::remove_dir_all(&directory);
            return Err(error);
        }
        let mut inner = self.lock();
        inner.bytes += data.len() as u64;
        inner.entries.insert(
            path.clone(),
            Entry {
                path: path.clone(),
                directory,
                owner: owner.to_owned(),
                bytes: data.len() as u64,
                saved_at: Instant::now(),
            },
        );
        Ok(path)
    }

    /// Deletes every file saved for `owner`.
    pub fn release(&self, owner: &str) {
        let mut inner = self.lock();
        let paths: Vec<PathBuf> = inner
            .entries
            .values()
            .filter(|entry| entry.owner == owner)
            .map(|entry| entry.path.clone())
            .collect();
        for path in paths {
            self.remove_locked(&mut inner, &path);
        }
        let owner_dir = self.root.join(owner_directory(owner));
        let _ = std::fs::remove_dir(&owner_dir);
    }

    fn evict_expired(&self) {
        let mut inner = self.lock();
        let expired: Vec<PathBuf> = inner
            .entries
            .values()
            .filter(|entry| entry.saved_at.elapsed() >= self.retention)
            .map(|entry| entry.path.clone())
            .collect();
        for path in expired {
            self.remove_locked(&mut inner, &path);
        }
    }

    fn sweep_expired(&self) {
        let cutoff = std::time::SystemTime::now()
            .checked_sub(self.retention)
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let Ok(owners) = std::fs::read_dir(&self.root) else {
            return;
        };
        for owner in owners.flatten() {
            let name = owner.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !is_owner_directory(name) {
                continue;
            }
            let Ok(owner_meta) = std::fs::symlink_metadata(owner.path()) else {
                continue;
            };
            if !owner_meta.file_type().is_dir() {
                continue;
            }
            let Ok(outputs) = std::fs::read_dir(owner.path()) else {
                continue;
            };
            for output in outputs.flatten() {
                let output_name = output.file_name();
                let Some(output_name) = output_name.to_str() else {
                    continue;
                };
                if !is_output_directory(output_name) {
                    continue;
                }
                let Ok(meta) = std::fs::symlink_metadata(output.path()) else {
                    continue;
                };
                if !meta.file_type().is_dir() {
                    continue;
                }
                if meta
                    .modified()
                    .ok()
                    .is_some_and(|modified| modified < cutoff)
                {
                    let _ = std::fs::remove_dir_all(output.path());
                }
            }
        }
    }

    fn remove_locked(&self, inner: &mut Inner, path: &Path) {
        if let Some(entry) = inner.entries.remove(path) {
            let _ = std::fs::remove_dir_all(&entry.directory);
            inner.bytes = inner.bytes.saturating_sub(entry.bytes);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Shared process store.
#[must_use]
pub fn shared() -> Arc<OutputStore> {
    static STORE: std::sync::OnceLock<Arc<OutputStore>> = std::sync::OnceLock::new();
    STORE
        .get_or_init(|| {
            Arc::new(OutputStore::new(
                OutputStore::default_root(),
                DEFAULT_RETENTION,
                DEFAULT_MAX_BYTES,
            ))
        })
        .clone()
}

fn mkdir_owner_only(path: &Path) -> Result<(), EngineError> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|error| EngineError {
        code: "failed",
        message: error.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).map_err(
            |error| EngineError {
                code: "failed",
                message: error.to_string(),
            },
        )?;
    }
    Ok(())
}

fn write_owner_only(path: &Path, data: &[u8]) -> Result<(), EngineError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| EngineError {
        code: "failed",
        message: error.to_string(),
    })?;
    use std::io::Write;
    file.write_all(data).map_err(|error| EngineError {
        code: "failed",
        message: error.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| EngineError {
                code: "failed",
                message: error.to_string(),
            },
        )?;
    }
    Ok(())
}

fn owner_directory(owner: &str) -> String {
    let digest = Sha256::digest(owner.as_bytes());
    format!("session-{}", hex::encode(&digest[..12]))
}

fn is_owner_directory(name: &str) -> bool {
    name.len() == 32
        && name.starts_with("session-")
        && name[8..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn is_output_directory(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[14] == b'4'
        && bytes[18] == b'-'
        && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
        && bytes[23] == b'-'
}

pub(crate) fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = file.read_exact(&mut bytes);
    } else {
        let now = crate::now_millis().to_le_bytes();
        bytes[..8].copy_from_slice(&now);
        bytes[8..].copy_from_slice(&(std::process::id() as u64).to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retain_and_release_are_owner_scoped() {
        let root = std::env::temp_dir().join(format!("girder-office-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = OutputStore::new(root.clone(), DEFAULT_RETENTION, DEFAULT_MAX_BYTES);
        let first = store
            .save("session-a", "report.pdf", b"%PDF-1.4\n%%EOF\n")
            .expect("save");
        let second = store
            .save("session-b", "other.pdf", b"%PDF-1.4\n%%EOF\n")
            .expect("save");
        assert!(first.is_file());
        store.release("session-a");
        assert!(!first.exists());
        assert!(second.is_file());
        store.release("session-b");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_output_is_refused() {
        let root =
            std::env::temp_dir().join(format!("girder-office-out-small-{}", std::process::id()));
        let store = OutputStore::new(root.clone(), DEFAULT_RETENTION, 4);
        let error = store.save("s", "a.pdf", b"12345").expect_err("too large");
        assert_eq!(error.code, "output-too-large");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn saved_outputs_are_owner_only() {
        let root = std::env::temp_dir().join(format!("girder-office-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = OutputStore::new(root.clone(), DEFAULT_RETENTION, DEFAULT_MAX_BYTES);
        let path = store
            .save("session-mode", "report.pdf", b"%PDF-1.4\n%%EOF\n")
            .expect("save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = std::fs::metadata(&path).expect("file").permissions().mode() & 0o777;
            let dir_mode = std::fs::metadata(path.parent().expect("dir"))
                .expect("dir")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        store.release("session-mode");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sweep_does_not_follow_store_named_symlinks() {
        let root = std::env::temp_dir().join(format!("girder-office-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let outside =
            std::env::temp_dir().join(format!("girder-office-sweep-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(outside.join("keep.txt"), b"keep").expect("keep");
        let owner = root.join("session-0123456789abcdef01234567");
        std::os::unix::fs::symlink(&outside, &owner).expect("symlink");
        let _store = OutputStore::new(root.clone(), Duration::from_secs(0), DEFAULT_MAX_BYTES);
        assert!(outside.join("keep.txt").is_file());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn expired_outputs_leave_when_retention_elapses() {
        let root =
            std::env::temp_dir().join(format!("girder-office-expire-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = OutputStore::new(root.clone(), Duration::from_millis(1), DEFAULT_MAX_BYTES);
        let path = store
            .save("session-expire", "report.pdf", b"%PDF-1.4\n%%EOF\n")
            .expect("save");
        std::thread::sleep(Duration::from_millis(5));
        store.evict_expired();
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn older_outputs_leave_when_the_byte_budget_is_full() {
        let root =
            std::env::temp_dir().join(format!("girder-office-budget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = OutputStore::new(root.clone(), DEFAULT_RETENTION, 8);
        let first = store.save("s", "a.pdf", b"1234").expect("first");
        std::thread::sleep(Duration::from_millis(2));
        let second = store.save("s", "b.pdf", b"5678").expect("second");
        let third = store.save("s", "c.pdf", b"abcd").expect("third");
        assert!(!first.exists());
        assert!(second.is_file() || third.is_file());
        assert!(third.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
