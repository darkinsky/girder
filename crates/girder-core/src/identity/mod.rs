//! Per-harness-home anonymous user id.
//!
//! Upstream `packages/identity/anonymous-user-id`: a random UUID persisted as a bare line in
//! `.anonymous-user-id` under the harness home. Shared by feedback (and any future telemetry) so
//! every process that shares one home reports the same id, without deriving it from hostname,
//! network, or git remotes.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use crate::util::home_paths::Paths;

/// File inside the harness home that stores the id.
pub const ANONYMOUS_USER_ID_FILE_NAME: &str = ".anonymous-user-id";

const UUID_PATTERN_LEN: usize = 36;

/// Process-lifetime memo keyed by resolved file path.
fn memo() -> &'static Mutex<HashMap<PathBuf, String>> {
    static MEMO: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns the harness home's anonymous user id, creating and persisting one on first use.
///
/// Persistence is best-effort: a read-only home still yields a usable in-memory id for this run.
#[must_use]
pub fn get_or_create_anonymous_user_id(paths: &Paths) -> String {
    get_or_create_at(&paths.root().join(ANONYMOUS_USER_ID_FILE_NAME), None)
}

/// Resolves the harness home from the environment, then returns its anonymous user id.
#[must_use]
pub fn get_or_create_from_environment() -> String {
    let paths = match Paths::from_environment(
        std::env::var_os("HOME")
            .as_ref()
            .and_then(|v| v.to_str()),
        std::env::var_os("GIRDER_HOME")
            .as_ref()
            .and_then(|v| v.to_str()),
    ) {
        Ok(paths) => paths,
        Err(_) => Paths::under(std::env::temp_dir().join("girder"))
            .unwrap_or_else(|_| Paths::under("/tmp/girder").expect("absolute")),
    };
    get_or_create_anonymous_user_id(&paths)
}

/// Same as [`get_or_create_anonymous_user_id`], with an injectable UUID for tests.
#[must_use]
pub fn get_or_create_at(file: &Path, random_uuid: Option<&str>) -> String {
    {
        let guard = memo()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = guard.get(file) {
            return cached.clone();
        }
    }

    let mut id = read_persisted(file);
    if id.is_none() {
        let created = random_uuid
            .map(str::to_owned)
            .unwrap_or_else(uuid_v4);
        if let Some(parent) = file.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)
        {
            Ok(mut handle) => {
                let _ = writeln!(handle, "{created}");
                id = Some(created);
            }
            Err(_) => {
                id = read_persisted(file);
                if id.is_none() {
                    if let Ok(mut handle) = File::create(file) {
                        let _ = writeln!(handle, "{created}");
                    }
                    id = Some(created);
                }
            }
        }
    }

    let id = id.expect("created above");
    memo()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(file.to_path_buf(), id.clone());
    id
}

/// Clears the process memo. Tests that share a home across cases call this between them.
pub fn clear_memo_for_test() {
    memo()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

fn read_persisted(file: &Path) -> Option<String> {
    let mut text = String::new();
    File::open(file).ok()?.read_to_string(&mut text).ok()?;
    let value = text.trim();
    is_uuid(value).then(|| value.to_owned())
}

fn is_uuid(value: &str) -> bool {
    if value.len() != UUID_PATTERN_LEN {
        return false;
    }
    let bytes = value.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn uuid_v4() -> String {
    let mut bytes = [0_u8; 16];
    if let Ok(mut file) = File::open("/dev/urandom") {
        let _ = file.read_exact(&mut bytes);
    } else {
        // Last resort when urandom is unavailable: mix time into a fixed pattern so the process
        // still gets a distinct-looking id rather than all zeroes.
        let now = crate::now_millis();
        for (i, slot) in bytes.iter_mut().enumerate() {
            *slot = ((now >> ((i % 8) * 8)) as u8).wrapping_add(i as u8);
        }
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
    fn mints_and_reuses_persisted_id() {
        clear_memo_for_test();
        let root = std::env::temp_dir().join(format!(
            "girder-anon-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp home");
        let file = root.join(ANONYMOUS_USER_ID_FILE_NAME);
        let first = get_or_create_at(
            &file,
            Some("11111111-1111-4111-8111-111111111111"),
        );
        clear_memo_for_test();
        let second = get_or_create_at(&file, Some("22222222-2222-4222-8222-222222222222"));
        assert_eq!(first, second);
        assert_eq!(first, "11111111-1111-4111-8111-111111111111");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_corrupt_file_and_overwrites() {
        clear_memo_for_test();
        let root = std::env::temp_dir().join(format!(
            "girder-anon-bad-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp home");
        let file = root.join(ANONYMOUS_USER_ID_FILE_NAME);
        fs::write(&file, "not-a-uuid\n").expect("seed");
        let id = get_or_create_at(
            &file,
            Some("33333333-3333-4333-8333-333333333333"),
        );
        assert_eq!(id, "33333333-3333-4333-8333-333333333333");
        let _ = fs::remove_dir_all(&root);
    }
}
