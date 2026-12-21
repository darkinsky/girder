//! File-backed credentials provider over `$DSH_HOME/.credentials.yaml`, layered over inherited
//! process environment and `.env` fallbacks in DSH precedence order:
//!
//! 1. `$DSH_HOME/.credentials.yaml` (`version: 1`, `refs:`) — `source: "file"`, writable
//! 2. Inherited process environment — `source: "env"`, writable (shadowed by writing file)
//! 3. `<cwd>/.env` — `source: "project-env"`, writable
//! 4. `$DSH_HOME/.env` — `source: "user-env"`, writable
//!
//! Writes take a cross-process lock, re-read the document, and patch only the
//! changed key so comments and untouched entries survive. A recognized
//! pre-release flat layout is rewritten to version 1 on open.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use serde_norway::{Mapping, Value};

use crate::credentials::ReferenceUpdated;
use crate::credentials::account::{
    ACCOUNT_GRANT_KEY, CredentialInfo, CredentialRecord, CredentialRecordEntry, CredentialSource,
    is_credential_key, is_valid_reference,
};
use crate::util::atomic_write::{Mode, with_lock_sync, write_text_atomic};

/// Filename inside the harness home directory.
pub const CREDENTIALS_FILENAME: &str = ".credentials.yaml";

/// Version number of the supported YAML credentials document.
pub const DOCUMENT_VERSION: u64 = 1;

/// How long a writer waits for the document lock. Matches upstream's 30s bound.
const DOCUMENT_LOCK_WAIT: Duration = Duration::from_secs(30);

#[cfg(unix)]
const GROUP_OTHER_BITS: u32 = 0o077;

#[derive(Clone, Debug, Default)]
struct Snapshot {
    refs: BTreeMap<String, String>,
    records: BTreeMap<String, CredentialRecord>,
    extras: Vec<(Value, Value)>,
    text: Option<String>,
    mtime: Option<SystemTime>,
    len: u64,
    exists: bool,
}

#[derive(Clone, Debug)]
enum InheritedEnv {
    Map(BTreeMap<String, String>),
}

impl InheritedEnv {
    fn get(&self, name: &str) -> Option<String> {
        let Self::Map(map) = self;
        map.get(name).cloned().filter(|value| !value.is_empty())
    }
}

/// Shared snapshot the read path, the writer, and the push watcher all lock.
struct Shared {
    path: PathBuf,
    state: Mutex<Snapshot>,
    revision: AtomicU64,
    changed: Arc<tokio::sync::Notify>,
    grant_revision: AtomicU64,
    grant_changed: Arc<tokio::sync::Notify>,
}

/// File-backed credential store reading and atomically updating `.credentials.yaml`.
pub struct LocalCredentialSource {
    path: PathBuf,
    shared: Arc<Shared>,
    inherited: InheritedEnv,
    project_env: BTreeMap<String, String>,
    user_env: BTreeMap<String, String>,
    expiry_seq: AtomicU64,
    expiry: Arc<tokio::sync::Notify>,
    watch_stop: Arc<AtomicBool>,
    watch_join: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for LocalCredentialSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalCredentialSource")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Drop for LocalCredentialSource {
    fn drop(&mut self) {
        self.watch_stop.store(true, Ordering::Release);
        if let Some(join) = self
            .watch_join
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = join.join();
        }
    }
}

impl LocalCredentialSource {
    /// Opens (without creating) a credentials document at `path`, snapshotting
    /// the inherited process environment and optional `.env` fallback maps.
    ///
    /// # Errors
    ///
    /// Returns an error if the existing document has insecure permissions (`0o077`), cannot be
    /// read, or fails schema validation.
    pub fn open(
        path: impl Into<PathBuf>,
        project_env: BTreeMap<String, String>,
        user_env: BTreeMap<String, String>,
    ) -> Result<Self, String> {
        Self::open_with_env_maps(path, snapshot_process_env(), project_env, user_env)
    }

    /// Opens with explicit inherited, project `.env`, and user `.env` maps (for deterministic tests).
    ///
    /// # Errors
    ///
    /// Same as [`Self::open`].
    pub fn open_with_env_maps(
        path: impl Into<PathBuf>,
        inherited: BTreeMap<String, String>,
        project_env: BTreeMap<String, String>,
        user_env: BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let path = path.into();
        migrate_flat_if_needed(&path)?;
        let initial = load_snapshot(&path)?;
        let shared = Arc::new(Shared {
            path: path.clone(),
            state: Mutex::new(initial),
            revision: AtomicU64::new(0),
            changed: Arc::new(tokio::sync::Notify::new()),
            grant_revision: AtomicU64::new(0),
            grant_changed: Arc::new(tokio::sync::Notify::new()),
        });
        let watch_stop = Arc::new(AtomicBool::new(false));
        let watch_join = spawn_watcher(Arc::clone(&shared), Arc::clone(&watch_stop));
        Ok(Self {
            path,
            shared,
            inherited: InheritedEnv::Map(inherited),
            project_env,
            user_env,
            expiry_seq: AtomicU64::new(0),
            expiry: Arc::new(tokio::sync::Notify::new()),
            watch_stop,
            watch_join: Mutex::new(watch_join),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Snapshot> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Path to the backing `.credentials.yaml` file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Resolves `(value, source)` for `reference` in DSH precedence order.
    #[must_use]
    pub fn resolve(&self, reference: &str) -> Option<(String, String)> {
        if let Some(value) = self.read_file_ref(reference) {
            return Some((value, "file".to_owned()));
        }
        if let Some(value) = self.inherited.get(reference) {
            return Some((value, "env".to_owned()));
        }
        if let Some(value) = self
            .project_env
            .get(reference)
            .filter(|val| !val.is_empty())
        {
            return Some((value.clone(), "project-env".to_owned()));
        }
        if let Some(value) = self.user_env.get(reference).filter(|val| !val.is_empty()) {
            return Some((value.clone(), "user-env".to_owned()));
        }
        None
    }

    /// Resolves the raw credential value for `reference`, if configured anywhere in the stack.
    #[must_use]
    pub fn resolve_value(&self, reference: &str) -> Option<String> {
        self.resolve(reference).map(|(value, _)| value)
    }

    fn read_file_ref(&self, reference: &str) -> Option<String> {
        reload_shared(&self.shared);
        let guard = self.state();
        guard
            .refs
            .get(reference)
            .filter(|value| !value.is_empty())
            .cloned()
    }

    fn with_document_lock<T>(
        &self,
        operation: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(parent) = self.path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|error| {
                format!(
                    "credentials-local: cannot create directory {}: {error}",
                    parent.display()
                )
            })?;
        }
        match with_lock_sync(&self.path, DOCUMENT_LOCK_WAIT, || {
            Ok::<_, crate::util::atomic_write::AtomicError>(operation())
        }) {
            Ok(result) => result,
            Err(error) => Err(error.to_string()),
        }
    }
}

impl CredentialSource for LocalCredentialSource {
    fn describe(&self, reference: &str) -> CredentialInfo {
        if let Some(value) = self.read_file_ref(reference) {
            return CredentialInfo::configured("file", true).with_masked(mask_credential(&value));
        }
        if self.inherited.get(reference).is_some() {
            return CredentialInfo::configured("env", true);
        }
        if self
            .project_env
            .get(reference)
            .is_some_and(|value| !value.is_empty())
        {
            return CredentialInfo::configured("project-env", true);
        }
        if self
            .user_env
            .get(reference)
            .is_some_and(|value| !value.is_empty())
        {
            return CredentialInfo::configured("user-env", true);
        }
        CredentialInfo {
            configured: false,
            source: None,
            writable: true,
            masked: None,
        }
    }

    fn set(&self, reference: &str, value: &str) -> Result<(), String> {
        if value.is_empty() {
            return Err(format!(
                "credentials-local: an empty value cannot be stored for \"{reference}\"; use unset"
            ));
        }
        if !is_valid_reference(reference) {
            return Err(format!(
                "credential ref \"{reference}\" must match /^[A-Za-z_][A-Za-z0-9_]*$/"
            ));
        }
        self.with_document_lock(|| {
            let mut guard = self.state();
            let mut next = load_snapshot(&self.path)?;
            next.refs.insert(reference.to_owned(), value.to_owned());
            persist_ref(&self.path, &mut next, reference, Some(value))?;
            *guard = next;
            Ok(())
        })?;
        self.shared.revision.fetch_add(1, Ordering::Relaxed);
        self.shared.changed.notify_waiters();
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<ReferenceUpdated>(reference.to_owned());
        }
        Ok(())
    }

    fn unset(&self, reference: &str) -> Result<bool, String> {
        let removed = self.with_document_lock(|| {
            let mut guard = self.state();
            let mut next = load_snapshot(&self.path)?;
            if next.refs.remove(reference).is_none() {
                *guard = next;
                return Ok(false);
            }
            persist_ref(&self.path, &mut next, reference, None)?;
            *guard = next;
            Ok(true)
        })?;
        if removed {
            self.shared.revision.fetch_add(1, Ordering::Relaxed);
            self.shared.changed.notify_waiters();
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<ReferenceUpdated>(reference.to_owned());
            }
        }
        Ok(removed)
    }

    fn read_record(&self, key: &str) -> Result<Option<CredentialRecord>, String> {
        reload_shared(&self.shared);
        let guard = self.state();
        Ok(guard.records.get(key).cloned())
    }

    fn list_records(&self) -> Result<Vec<CredentialRecordEntry>, String> {
        reload_shared(&self.shared);
        let guard = self.state();
        Ok(guard
            .records
            .iter()
            .map(|(key, record)| CredentialRecordEntry {
                key: key.clone(),
                kind: record.kind.clone(),
            })
            .collect())
    }

    fn modify_record(
        &self,
        key: &str,
        mutate: &mut dyn FnMut(Option<CredentialRecord>) -> Option<CredentialRecord>,
    ) -> Result<Option<CredentialRecord>, String> {
        if !is_credential_key(key) {
            return Err(format!("credential key \"{key}\" must be \"<scope>/<id>\""));
        }
        let (written, committed) = self.with_document_lock(|| {
            let mut guard = self.state();
            let mut next = load_snapshot(&self.path)?;
            let current = next.records.get(key).cloned();
            match mutate(current.clone()) {
                None => {
                    *guard = next;
                    Ok((current, false))
                }
                Some(record) => {
                    record.validate_for_store(key)?;
                    next.records.insert(key.to_owned(), record.clone());
                    persist_record(&self.path, &mut next, key, Some(&record))?;
                    *guard = next;
                    Ok((Some(record), true))
                }
            }
        })?;
        if committed {
            if key == ACCOUNT_GRANT_KEY {
                self.shared.grant_revision.fetch_add(1, Ordering::Relaxed);
                self.shared.grant_changed.notify_waiters();
            }
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<crate::credentials::RecordUpdated>(key.to_owned());
            }
        }
        Ok(written)
    }

    fn write_record(&self, key: &str, record: &CredentialRecord) -> Result<(), String> {
        record.validate_for_store(key)?;
        self.modify_record(key, &mut |_| Some(record.clone()))
            .map(|_| ())
    }

    fn delete_record(&self, key: &str) -> Result<bool, String> {
        let removed = self.with_document_lock(|| {
            let mut guard = self.state();
            let mut next = load_snapshot(&self.path)?;
            if next.records.remove(key).is_none() {
                *guard = next;
                return Ok(false);
            }
            persist_record(&self.path, &mut next, key, None)?;
            *guard = next;
            Ok(true)
        })?;
        if removed {
            if key == ACCOUNT_GRANT_KEY {
                self.shared.grant_revision.fetch_add(1, Ordering::Relaxed);
                self.shared.grant_changed.notify_waiters();
            }
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<crate::credentials::RecordUpdated>(key.to_owned());
            }
        }
        Ok(removed)
    }

    fn grant_revision(&self) -> u64 {
        self.shared.grant_revision.load(Ordering::Relaxed)
    }

    fn grant_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.shared.grant_changed))
    }

    fn notify_session_expired(&self) {
        self.expiry_seq.fetch_add(1, Ordering::Release);
        self.expiry.notify_waiters();
    }

    fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Relaxed)
    }

    fn revision_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.shared.changed))
    }

    fn expiry_seq(&self) -> u64 {
        self.expiry_seq.load(Ordering::Acquire)
    }

    fn expiry_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.expiry))
    }

    fn reveal(&self, reference: &str) -> Option<String> {
        self.resolve_value(reference)
    }

    fn describe_record(&self, key: &str) -> crate::credentials::account::CredentialRecordInfo {
        match self.read_record(key) {
            Ok(Some(record)) => crate::credentials::account::CredentialRecordInfo {
                configured: true,
                kind: Some(record.kind),
                writable: true,
            },
            _ => crate::credentials::account::CredentialRecordInfo {
                configured: false,
                kind: None,
                writable: true,
            },
        }
    }
}

/// Renders a fixed-length preview matching DSH `maskCredential`.
#[must_use]
pub fn mask_credential(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let provider_end = chars
        .iter()
        .position(|ch| *ch == '-' || *ch == '_')
        .map_or(0, |index| index + 1);
    let total = isize::try_from(chars.len()).unwrap_or(isize::MAX);
    let p_end = isize::try_from(provider_end).unwrap_or(isize::MAX);
    let hidden = total - p_end - 5 - 4;
    if hidden < 8 {
        "•".repeat(chars.len())
    } else {
        let hidden_usize = usize::try_from(hidden).unwrap_or(0);
        let prefix: String = chars[..provider_end + 5].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        format!("{prefix}{}{suffix}", "•".repeat(hidden_usize))
    }
}

fn snapshot_process_env() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

fn assert_owner_only(path: &Path) -> Result<Option<(Option<SystemTime>, u64)>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "credentials-local: cannot stat {}: {error}",
                path.display()
            ));
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = meta.permissions().mode();
        if mode & GROUP_OTHER_BITS != 0 {
            return Err(format!(
                "credentials-local: {} is readable beyond its owner (mode {:o}); run \"chmod 600 {}\" before starting again",
                path.display(),
                mode & 0o777,
                path.display()
            ));
        }
    }
    Ok(Some((meta.modified().ok(), meta.len())))
}

fn disk_text(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!(
            "credentials-local: cannot read {}: {error}",
            path.display()
        )),
    }
}

fn reconcile_snapshot(path: &Path, current: &mut Snapshot) -> Result<(), String> {
    let _ = assert_owner_only(path)?;
    let text = match disk_text(path) {
        Ok(text) => text,
        Err(error) => {
            // Hot reload keeps the last good snapshot. A write path
            // calls `load_snapshot` itself and fails closed.
            if current.exists {
                let _ = error;
                return Ok(());
            }
            return Err(error);
        }
    };
    if current.text.as_deref() == text.as_deref() && current.exists == text.is_some() {
        return Ok(());
    }
    match load_snapshot(path) {
        Ok(next) => {
            *current = next;
            Ok(())
        }
        Err(error) => {
            if current.exists {
                let _ = error;
                return Ok(());
            }
            Err(error)
        }
    }
}

fn publish_reload(shared: &Shared, previous: &Snapshot, next: &Snapshot) {
    let mut refs_changed = false;
    for key in previous.refs.keys().chain(next.refs.keys()) {
        if previous.refs.get(key) != next.refs.get(key) {
            refs_changed = true;
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<ReferenceUpdated>(key.clone());
            }
        }
    }
    let mut records_changed = false;
    for key in previous.records.keys().chain(next.records.keys()) {
        if previous.records.get(key) != next.records.get(key) {
            records_changed = true;
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<crate::credentials::RecordUpdated>(key.clone());
            }
            if key == ACCOUNT_GRANT_KEY {
                shared.grant_revision.fetch_add(1, Ordering::Relaxed);
                shared.grant_changed.notify_waiters();
            }
        }
    }
    if refs_changed || records_changed || previous.text != next.text {
        shared.revision.fetch_add(1, Ordering::Relaxed);
        shared.changed.notify_waiters();
    }
}

fn reload_shared(shared: &Shared) {
    let mut guard = shared
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let previous = guard.clone();
    if reconcile_snapshot(&shared.path, &mut guard).is_ok() && previous.text != guard.text {
        let next = guard.clone();
        drop(guard);
        publish_reload(shared, &previous, &next);
    }
}

fn spawn_watcher(shared: Arc<Shared>, stop: Arc<AtomicBool>) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("credentials-watch".to_owned())
        .spawn(move || watch_loop(&shared, &stop))
        .ok()
}

fn watch_loop(shared: &Shared, stop: &AtomicBool) {
    #[cfg(target_os = "linux")]
    {
        if watch_loop_inotify(shared, stop) {
            return;
        }
    }
    watch_loop_poll(shared, stop);
}

fn watch_loop_poll(shared: &Shared, stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        reload_shared(shared);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(target_os = "linux")]
fn watch_loop_inotify(shared: &Shared, stop: &AtomicBool) -> bool {
    use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};

    let Ok(inotify) = Inotify::init(InitFlags::IN_CLOEXEC | InitFlags::IN_NONBLOCK) else {
        return false;
    };
    let parent = shared
        .path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mask = AddWatchFlags::IN_MODIFY
        | AddWatchFlags::IN_CLOSE_WRITE
        | AddWatchFlags::IN_MOVED_TO
        | AddWatchFlags::IN_MOVED_FROM
        | AddWatchFlags::IN_CREATE
        | AddWatchFlags::IN_DELETE
        | AddWatchFlags::IN_ATTRIB
        | AddWatchFlags::IN_DELETE_SELF
        | AddWatchFlags::IN_MOVE_SELF;
    if inotify.add_watch(parent, mask).is_err() {
        return false;
    }
    let filename = shared.path.file_name().map(std::ffi::OsString::from);
    // Close the race between the initial snapshot and the watch becoming active.
    reload_shared(shared);
    while !stop.load(Ordering::Acquire) {
        match inotify.read_events() {
            Ok(events) => {
                let relevant = events.iter().any(|event| match (&event.name, &filename) {
                    (Some(name), Some(wanted)) => name == wanted,
                    (None, _) => true,
                    _ => false,
                });
                if relevant {
                    std::thread::sleep(Duration::from_millis(100));
                    reload_shared(shared);
                }
            }
            Err(nix::errno::Errno::EAGAIN) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    true
}

fn load_snapshot(path: &Path) -> Result<Snapshot, String> {
    let Some((mtime, len)) = assert_owner_only(path)? else {
        return Ok(Snapshot::default());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("credentials-local: cannot read {}: {error}", path.display()))?;
    let mut parsed = parse_document(&text, path)?;
    parsed.mtime = mtime;
    parsed.len = len;
    parsed.exists = true;
    parsed.text = Some(text);
    Ok(parsed)
}

fn parse_document(text: &str, path: &Path) -> Result<Snapshot, String> {
    if text.trim().is_empty() {
        return Ok(Snapshot::default());
    }
    let root: Value = serde_norway::from_str(text).map_err(|error| {
        let where_text = error.location().map_or_else(String::new, |loc| {
            format!(" at line {}, column {}", loc.line(), loc.column())
        });
        format!(
            "credentials-local: invalid document at {}{}",
            path.display(),
            where_text
        )
    })?;
    if root.is_null() {
        return Ok(Snapshot::default());
    }
    let Value::Mapping(map) = root else {
        return Err(format!(
            "credentials-local: {} must be a mapping",
            path.display()
        ));
    };
    if map.is_empty() {
        return Ok(Snapshot::default());
    }

    let version_key = Value::String("version".to_owned());
    let Some(version_val) = map.get(&version_key) else {
        return Err(format!(
            "credentials-local: {} uses the pre-release flat layout. Add `version: {DOCUMENT_VERSION}` and nest the existing entries under `refs:`. No values need to change.",
            path.display()
        ));
    };

    if version_val.as_u64() != Some(DOCUMENT_VERSION) {
        return Err(format!(
            "credentials-local: {} declares unsupported version; this build reads version {DOCUMENT_VERSION}",
            path.display()
        ));
    }

    let refs_key = Value::String("refs".to_owned());
    let records_key = Value::String("records".to_owned());
    let mut refs = BTreeMap::new();
    if let Some(refs_val) = map.get(&refs_key)
        && !refs_val.is_null()
    {
        let Value::Mapping(refs_map) = refs_val else {
            return Err(format!(
                "credentials-local: {} `refs` must be a mapping",
                path.display()
            ));
        };
        for (k, v) in refs_map {
            let Some(name) = k.as_str() else {
                return Err(format!(
                    "credentials-local: {} `refs` keys must be strings",
                    path.display()
                ));
            };
            if !is_valid_reference(name) {
                return Err(format!(
                    "credentials-local: {} uses invalid reference `{name}`",
                    path.display()
                ));
            }
            let Some(secret) = v.as_str().filter(|s| !s.is_empty()) else {
                return Err(format!(
                    "credentials-local: {} ref `{name}` must be a non-empty string",
                    path.display()
                ));
            };
            refs.insert(name.to_owned(), secret.to_owned());
        }
    }

    let mut records = BTreeMap::new();
    if let Some(records_val) = map.get(&records_key)
        && !records_val.is_null()
    {
        let Value::Mapping(records_map) = records_val else {
            return Err(format!(
                "credentials-local: {} `records` must be a mapping",
                path.display()
            ));
        };
        for (k, v) in records_map {
            let Some(name) = k.as_str() else {
                return Err(format!(
                    "credentials-local: {} `records` keys must be strings",
                    path.display()
                ));
            };
            if !is_credential_key(name) {
                return Err(format!(
                    "credential key \"{name}\" must be \"<scope>/<id>\""
                ));
            }
            records.insert(
                name.to_owned(),
                CredentialRecord::from_stored_json(name, &yaml_to_json(v))?,
            );
        }
    }
    let extras = map
        .into_iter()
        .filter(|(k, _)| k != &version_key && k != &refs_key && k != &records_key)
        .collect();

    Ok(Snapshot {
        refs,
        records,
        extras,
        text: None,
        mtime: None,
        len: 0,
        exists: true,
    })
}

/// Render the version-1 layout for a recognized pre-release flat document.
#[must_use]
pub fn render_flat_layout_migration(text: &str) -> Option<String> {
    if text.trim().is_empty() {
        return None;
    }
    for line in text.split('\n') {
        if line.starts_with('%') || line.starts_with("---") || line.starts_with("...") {
            return None;
        }
    }
    let root: Value = serde_norway::from_str(text).ok()?;
    let Value::Mapping(map) = root else {
        return None;
    };
    if map.is_empty() || map.contains_key(Value::String("version".to_owned())) {
        return None;
    }
    for (key, value) in &map {
        let name = key.as_str()?;
        if !is_valid_reference(name) {
            return None;
        }
        let secret = value.as_str().filter(|item| !item.is_empty())?;
        let _ = secret;
    }
    let body = text
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                line.to_owned()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut rendered = format!("version: {DOCUMENT_VERSION}\nrefs:\n{body}");
    if !text.ends_with('\n') {
        rendered.push('\n');
    }
    Some(rendered)
}

fn migrate_flat_if_needed(path: &Path) -> Result<(), String> {
    let Some(_) = assert_owner_only(path)? else {
        return Ok(());
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "credentials-local: cannot read {}: {error}",
                path.display()
            ));
        }
    };
    if render_flat_layout_migration(&text).is_none() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "credentials-local: cannot create directory {}: {error}",
                parent.display()
            )
        })?;
    }
    match with_lock_sync(path, DOCUMENT_LOCK_WAIT, || {
        Ok::<_, crate::util::atomic_write::AtomicError>((|| {
            let current = std::fs::read_to_string(path).map_err(|error| {
                format!("credentials-local: cannot read {}: {error}", path.display())
            })?;
            let Some(migrated) = render_flat_layout_migration(&current) else {
                return Ok(());
            };
            write_private(path, &migrated)
        })())
    }) {
        Ok(result) => result,
        Err(error) => Err(error.to_string()),
    }
}

fn yaml_to_json(value: &Value) -> serde_json::Value {
    match value {
        Value::Null => serde_json::Value::Null,
        Value::Bool(flag) => serde_json::Value::Bool(*flag),
        Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                serde_json::Value::Number(value.into())
            } else if let Some(value) = number.as_i64() {
                serde_json::Value::Number(value.into())
            } else if let Some(value) = number.as_f64() {
                serde_json::Number::from_f64(value)
                    .map(serde_json::Value::Number)
                    .unwrap_or(serde_json::Value::Null)
            } else {
                serde_json::Value::Null
            }
        }
        Value::String(text) => serde_json::Value::String(text.clone()),
        Value::Sequence(items) => {
            serde_json::Value::Array(items.iter().map(yaml_to_json).collect())
        }
        Value::Mapping(map) => {
            let mut object = serde_json::Map::new();
            for (key, item) in map {
                if let Some(name) = key.as_str() {
                    object.insert(name.to_owned(), yaml_to_json(item));
                }
            }
            serde_json::Value::Object(object)
        }
        Value::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

fn json_to_yaml(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(flag) => Value::Bool(*flag),
        serde_json::Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                Value::Number(serde_norway::Number::from(value))
            } else if let Some(value) = number.as_i64() {
                Value::Number(serde_norway::Number::from(value))
            } else if let Some(value) = number.as_f64() {
                serde_norway::from_str::<Value>(&value.to_string()).unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        serde_json::Value::String(text) => Value::String(text.clone()),
        serde_json::Value::Array(items) => {
            Value::Sequence(items.iter().map(json_to_yaml).collect())
        }
        serde_json::Value::Object(map) => {
            let mut mapping = Mapping::new();
            for (key, item) in map {
                mapping.insert(Value::String(key.clone()), json_to_yaml(item));
            }
            Value::Mapping(mapping)
        }
    }
}

fn persist_ref(
    path: &Path,
    snapshot: &mut Snapshot,
    reference: &str,
    value: Option<&str>,
) -> Result<(), String> {
    let next = match snapshot.text.as_deref() {
        Some(text) => {
            patch_ref(text, reference, value).unwrap_or_else(|| render_snapshot(snapshot))
        }
        None => render_snapshot(snapshot),
    };
    write_snapshot(path, snapshot, next)
}

fn persist_record(
    path: &Path,
    snapshot: &mut Snapshot,
    key: &str,
    record: Option<&CredentialRecord>,
) -> Result<(), String> {
    let next = match snapshot.text.as_deref() {
        Some(text) => patch_record(text, key, record).unwrap_or_else(|| render_snapshot(snapshot)),
        None => render_snapshot(snapshot),
    };
    write_snapshot(path, snapshot, next)
}

fn write_snapshot(path: &Path, snapshot: &mut Snapshot, rendered: String) -> Result<(), String> {
    write_private(path, &rendered)?;
    snapshot.text = Some(rendered);
    if let Ok(meta) = std::fs::metadata(path) {
        snapshot.mtime = meta.modified().ok();
        snapshot.len = meta.len();
        snapshot.exists = true;
    }
    Ok(())
}

fn write_private(path: &Path, rendered: &str) -> Result<(), String> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|error| {
            format!(
                "credentials-local: cannot create directory {}: {error}",
                parent.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    write_text_atomic(path, rendered, Mode::PRIVATE).map_err(|error| error.to_string())
}

fn render_snapshot(snapshot: &Snapshot) -> String {
    let mut root = Mapping::new();
    root.insert(
        Value::String("version".to_owned()),
        Value::Number(serde_norway::Number::from(DOCUMENT_VERSION)),
    );
    if !snapshot.refs.is_empty() {
        let mut refs_map = Mapping::new();
        for (k, v) in &snapshot.refs {
            refs_map.insert(Value::String(k.clone()), Value::String(v.clone()));
        }
        root.insert(Value::String("refs".to_owned()), Value::Mapping(refs_map));
    }
    if !snapshot.records.is_empty() {
        let mut records_map = Mapping::new();
        for (key, record) in &snapshot.records {
            records_map.insert(
                Value::String(key.clone()),
                json_to_yaml(&record.to_stored_json()),
            );
        }
        root.insert(
            Value::String("records".to_owned()),
            Value::Mapping(records_map),
        );
    }
    for (k, v) in &snapshot.extras {
        root.insert(k.clone(), v.clone());
    }
    serde_norway::to_string(&Value::Mapping(root))
        .unwrap_or_else(|_| format!("version: {DOCUMENT_VERSION}\n"))
}

fn patch_ref(text: &str, reference: &str, value: Option<&str>) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let refs_at = lines.iter().position(|line| line.trim() == "refs:")?;
    let mut index = refs_at + 1;
    let mut found = None;
    while index < lines.len() {
        let line = &lines[index];
        if !line.is_empty()
            && !line.starts_with(' ')
            && !line.starts_with('\t')
            && !line.trim_start().starts_with('#')
        {
            break;
        }
        if let Some(name) = ref_line_name(line)
            && name == reference
        {
            found = Some(index);
            break;
        }
        index += 1;
    }
    match (found, value) {
        (Some(at), Some(secret)) => {
            let indent = leading_ws(&lines[at]);
            lines[at] = format!("{indent}{reference}: {}", yaml_scalar(secret));
        }
        (Some(at), None) => {
            lines.remove(at);
        }
        (None, Some(secret)) => {
            lines.insert(
                refs_at + 1,
                format!("  {reference}: {}", yaml_scalar(secret)),
            );
        }
        (None, None) => {}
    }
    let mut rendered = lines.join("\n");
    if text.ends_with('\n') {
        rendered.push('\n');
    }
    Some(rendered)
}

fn patch_record(text: &str, key: &str, record: Option<&CredentialRecord>) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let records_at = lines.iter().position(|line| line.trim() == "records:");
    match (records_at, record) {
        (None, None) => Some(ensure_trailing_newline(text)),
        (None, Some(record)) => {
            let mut rendered = text.trim_end().to_owned();
            rendered.push_str("\nrecords:\n");
            rendered.push_str(&render_record_block(key, record));
            Some(rendered)
        }
        (Some(at), value) => {
            let mut index = at + 1;
            let mut start = None;
            let mut end = None;
            while index < lines.len() {
                let line = &lines[index];
                if !line.is_empty()
                    && !line.starts_with(' ')
                    && !line.starts_with('\t')
                    && !line.trim_start().starts_with('#')
                {
                    break;
                }
                if record_line_name(line).as_deref() == Some(key) {
                    start = Some(index);
                    let mut cursor = index + 1;
                    while cursor < lines.len() {
                        let next = &lines[cursor];
                        if record_line_name(next).is_some()
                            || (!next.is_empty()
                                && !next.starts_with(' ')
                                && !next.starts_with('\t')
                                && !next.trim_start().starts_with('#'))
                        {
                            break;
                        }
                        cursor += 1;
                    }
                    end = Some(cursor);
                    break;
                }
                index += 1;
            }
            match (start, end, value) {
                (Some(from), Some(to), Some(record)) => {
                    let block: Vec<String> = render_record_block(key, record)
                        .trim_end()
                        .lines()
                        .map(str::to_owned)
                        .collect();
                    lines.splice(from..to, block);
                }
                (Some(from), Some(to), None) => {
                    lines.drain(from..to);
                }
                (None, _, Some(record)) => {
                    let block: Vec<String> = render_record_block(key, record)
                        .trim_end()
                        .lines()
                        .map(str::to_owned)
                        .collect();
                    lines.splice(at + 1..at + 1, block);
                }
                (None, _, None) | (Some(_), None, _) => {}
            }
            let mut rendered = lines.join("\n");
            if text.ends_with('\n') {
                rendered.push('\n');
            }
            Some(rendered)
        }
    }
}

fn render_record_block(key: &str, record: &CredentialRecord) -> String {
    let yaml = json_to_yaml(&record.to_stored_json());
    let dumped = serde_norway::to_string(&yaml).unwrap_or_else(|_| "kind: grant\n".to_owned());
    let mut out = format!("  {key}:\n");
    for line in dumped.lines() {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn ref_line_name(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with('#') || trimmed.is_empty() {
        return None;
    }
    let (name, _) = trimmed.split_once(':')?;
    let name = name.trim();
    is_valid_reference(name).then_some(name)
}

fn record_line_name(line: &str) -> Option<String> {
    if !line.starts_with("  ") || line.starts_with("    ") {
        return None;
    }
    let trimmed = line.trim();
    let (name, rest) = trimmed.split_once(':')?;
    if rest.trim().is_empty() && is_credential_key(name) {
        Some(name.to_owned())
    } else {
        None
    }
}

fn leading_ws(line: &str) -> &str {
    let trimmed = line.trim_start();
    &line[..line.len() - trimmed.len()]
}

fn yaml_scalar(value: &str) -> String {
    if value
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '/'))
        && !value.is_empty()
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

fn ensure_trailing_newline(text: &str) -> String {
    if text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use crate::credentials::account::CredentialSource as _;

    use super::{LocalCredentialSource, mask_credential, render_flat_layout_migration};

    fn scratch_path(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "girder-creds-{label}-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir.join(".credentials.yaml")
    }

    fn write_private(path: &std::path::Path, text: &str) {
        std::fs::write(path, text).expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        }
    }

    #[test]
    fn precedence_and_persistence_follow_dsh_rules() {
        let path = scratch_path("precedence");
        let inherited =
            BTreeMap::from([("DEEPSEEK_API_KEY".to_owned(), "fake-env-key".to_owned())]);
        let project = BTreeMap::from([("PROJ_KEY".to_owned(), "fake-proj-key".to_owned())]);
        let user = BTreeMap::from([("USER_KEY".to_owned(), "fake-user-key".to_owned())]);

        let source = LocalCredentialSource::open_with_env_maps(&path, inherited, project, user)
            .expect("open");

        let env_info = source.describe("DEEPSEEK_API_KEY");
        assert!(env_info.configured);
        assert_eq!(env_info.source.as_deref(), Some("env"));
        assert!(env_info.masked.is_none());
        assert_eq!(
            source.resolve("DEEPSEEK_API_KEY"),
            Some(("fake-env-key".to_owned(), "env".to_owned()))
        );
        assert_eq!(
            source.resolve("PROJ_KEY"),
            Some(("fake-proj-key".to_owned(), "project-env".to_owned()))
        );
        assert_eq!(
            source.resolve("USER_KEY"),
            Some(("fake-user-key".to_owned(), "user-env".to_owned()))
        );
        assert_eq!(
            source.reveal("DEEPSEEK_API_KEY").as_deref(),
            Some("fake-env-key")
        );

        source
            .set("DEEPSEEK_API_KEY", "sk-1234567890abcdefgh")
            .expect("set");
        let file_info = source.describe("DEEPSEEK_API_KEY");
        assert_eq!(file_info.source.as_deref(), Some("file"));
        assert_eq!(file_info.masked.as_deref(), Some("sk-12345•••••••••efgh"));
        assert_eq!(
            source.resolve_value("DEEPSEEK_API_KEY").as_deref(),
            Some("sk-1234567890abcdefgh")
        );

        let reopened = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("reopen");
        assert_eq!(
            reopened.resolve_value("DEEPSEEK_API_KEY").as_deref(),
            Some("sk-1234567890abcdefgh")
        );

        assert!(reopened.unset("DEEPSEEK_API_KEY").expect("unset"));
        assert!(!reopened.unset("DEEPSEEK_API_KEY").expect("second unset"));
        assert!(reopened.resolve_value("DEEPSEEK_API_KEY").is_none());

        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn four_layer_resolve_prefers_file_then_env_then_project_then_user() {
        let path = scratch_path("layers");
        write_private(&path, "version: 1\nrefs:\n  SHARED: fake-file\n");
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::from([
                ("SHARED".to_owned(), "fake-env".to_owned()),
                ("ONLY_ENV".to_owned(), "fake-env-only".to_owned()),
            ]),
            BTreeMap::from([
                ("ONLY_ENV".to_owned(), "fake-proj".to_owned()),
                ("ONLY_PROJ".to_owned(), "fake-proj-only".to_owned()),
            ]),
            BTreeMap::from([("ONLY_USER".to_owned(), "fake-user-only".to_owned())]),
        )
        .expect("open");
        assert_eq!(source.resolve("SHARED").unwrap().1, "file");
        assert_eq!(source.resolve("ONLY_ENV").unwrap().1, "env");
        assert_eq!(source.resolve("ONLY_PROJ").unwrap().1, "project-env");
        assert_eq!(source.resolve("ONLY_USER").unwrap().1, "user-env");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn grant_records_round_trip_beside_refs() {
        use crate::credentials::account::{ACCOUNT_GRANT_KEY, CredentialRecord, CredentialSource};

        let path = scratch_path("records");
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        source
            .set("DEEPSEEK_API_KEY", "sk-1234567890abcdefgh")
            .expect("ref");
        source
            .write_record(
                ACCOUNT_GRANT_KEY,
                &CredentialRecord::grant(serde_json::json!({
                    "version": 1,
                    "token": "tok_fake",
                    "issuer": "https://platform.deepseek.com"
                })),
            )
            .expect("record");
        let reopened = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("reopen");
        assert_eq!(
            reopened.resolve_value("DEEPSEEK_API_KEY").as_deref(),
            Some("sk-1234567890abcdefgh")
        );
        let record = reopened
            .read_record(ACCOUNT_GRANT_KEY)
            .expect("read")
            .expect("grant");
        assert_eq!(record.kind, "grant");
        assert_eq!(record.payload["token"], "tok_fake");
        let listed = reopened.list_records().expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].kind, "grant");
        let text = std::fs::read_to_string(&path).expect("yaml");
        assert!(text.contains("records:"));
        assert!(text.contains("deepseek-account-platform/default"));
        assert!(text.contains("kind: grant") || text.contains("kind:grant"));
        assert!(!text.contains("oauth-grant"));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn api_key_record_round_trips_upstream_shape() {
        use crate::credentials::account::{CredentialRecord, CredentialSource};
        let path = scratch_path("apikey-record");
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        let mut env = BTreeMap::new();
        env.insert("AWS_PROFILE".to_owned(), "dev".to_owned());
        source
            .write_record(
                "llm-pi-ai/amazon-bedrock",
                &CredentialRecord::api_key(None, env),
            )
            .expect("write");
        let record = source
            .read_record("llm-pi-ai/amazon-bedrock")
            .expect("read")
            .expect("stored");
        assert_eq!(record.kind, "api-key");
        assert_eq!(
            record.env.get("AWS_PROFILE").map(String::as_str),
            Some("dev")
        );
        let text = std::fs::read_to_string(&path).expect("yaml");
        assert!(text.contains("api-key"));
        assert!(!text.contains("payload:"));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn unknown_record_kind_is_rejected() {
        let path = scratch_path("unknown-kind");
        write_private(
            &path,
            "version: 1\nrecords:\n  mcp-client/linear:\n    kind: oauth-grant\n    payload: {}\n",
        );
        let err = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect_err("unknown kind");
        assert!(err.contains("unknown kind"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn comments_survive_a_ref_write() {
        let path = scratch_path("comments");
        write_private(
            &path,
            "# keep this header\nversion: 1\nrefs:\n  KEEP_ME: fake-keep\n  ROTATE_ME: fake-old\n",
        );
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        source.set("ROTATE_ME", "fake-new").expect("set");
        let text = std::fs::read_to_string(&path).expect("yaml");
        assert!(text.contains("# keep this header"), "{text}");
        assert!(text.contains("KEEP_ME: fake-keep"), "{text}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn flat_layout_migrates_to_version_one() {
        let path = scratch_path("flat");
        write_private(&path, "# stored early\nDEEPSEEK_API_KEY: fake-flat\n");
        let migrated =
            render_flat_layout_migration("# stored early\nDEEPSEEK_API_KEY: fake-flat\n")
                .expect("recognized");
        assert!(migrated.starts_with("version: 1\nrefs:\n"));
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        assert_eq!(
            source.resolve_value("DEEPSEEK_API_KEY").as_deref(),
            Some("fake-flat")
        );
        let text = std::fs::read_to_string(&path).expect("yaml");
        assert!(text.contains("version: 1"), "{text}");
        assert!(text.contains("refs:"), "{text}");
        assert!(text.contains("# stored early"), "{text}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn versioned_refs_reject_non_posix_names() {
        let path = scratch_path("posix");
        write_private(&path, "version: 1\nrefs:\n  not-a-posix: fake\n");
        let err = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect_err("posix");
        assert!(err.contains("invalid reference"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn corrupt_reload_keeps_last_good_and_refuses_writes() {
        let path = scratch_path("reload");
        write_private(&path, "version: 1\nrefs:\n  KEEP: fake-keep\n");
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        write_private(&path, "version: 1\nrefs:\n  KEEP: [\n");
        assert!(source.describe("KEEP").configured);
        let err = source.set("KEEP", "fake-next").expect_err("write fails");
        assert!(
            err.contains("invalid document") || err.contains("credentials-local"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[test]
    fn mask_credential_matches_dsh_preview_lengths() {
        assert_eq!(mask_credential("sk-short"), "••••••••");
        assert_eq!(
            mask_credential("sk-1234567890abcdefgh"),
            "sk-12345•••••••••efgh"
        );
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_directory_fails_closed() {
        let path = scratch_path("dir-open");
        let dir = path.parent().expect("parent").to_path_buf();
        let err = LocalCredentialSource::open_with_env_maps(
            &dir,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect_err("directory is not a credentials document");
        assert!(
            err.contains("credentials-local") || err.contains("cannot"),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn same_length_rewrite_is_observed_without_waiting_for_a_read() {
        let path = scratch_path("same-len");
        write_private(&path, "version: 1\nrefs:\n  TOKEN: fake-aaa\n");
        let source = LocalCredentialSource::open_with_env_maps(
            &path,
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
        .expect("open");
        assert_eq!(source.resolve_value("TOKEN").as_deref(), Some("fake-aaa"));
        let before = source.revision();
        write_private(&path, "version: 1\nrefs:\n  TOKEN: fake-bbb\n");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while source.revision() == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_ne!(
            source.revision(),
            before,
            "watcher must observe a same-length rewrite without a read"
        );
        assert_eq!(source.resolve_value("TOKEN").as_deref(), Some("fake-bbb"));
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }

    #[cfg(unix)]
    #[test]
    fn insecure_mode_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch_path("mode");
        std::fs::write(
            &path,
            "version: 1\nrefs:\n  DEEPSEEK_API_KEY: fake-mode-key\n",
        )
        .expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let err = LocalCredentialSource::open(&path, BTreeMap::new(), BTreeMap::new())
            .expect_err("must reject 0644");
        assert!(err.contains("chmod 600"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
