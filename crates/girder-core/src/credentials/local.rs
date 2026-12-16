//! File-backed credentials provider over `$DSH_HOME/.credentials.yaml`, layered over inherited
//! process environment and `.env` fallbacks in DSH precedence order:
//!
//! 1. `$DSH_HOME/.credentials.yaml` (`version: 1`, `refs:`) — `source: "file"`, writable
//! 2. Inherited process environment — `source: "env"`, writable (shadowed by writing file)
//! 3. `<cwd>/.env` — `source: "project-env"`, writable
//! 4. `$DSH_HOME/.env` — `source: "user-env"`, writable

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use serde_norway::{Mapping, Value};

use crate::credentials::ReferenceUpdated;
use crate::credentials::account::{
    ACCOUNT_GRANT_KEY, CredentialInfo, CredentialRecord, CredentialSource, is_valid_reference,
};
use crate::util::atomic_write::{Mode, write_text_atomic};

/// Filename inside the harness home directory.
pub const CREDENTIALS_FILENAME: &str = ".credentials.yaml";

/// Version number of the supported YAML credentials document.
pub const DOCUMENT_VERSION: u64 = 1;

#[cfg(unix)]
const GROUP_OTHER_BITS: u32 = 0o077;

#[derive(Clone, Debug, Default)]
struct Snapshot {
    refs: BTreeMap<String, String>,
    /// Record objects keyed by upstream record id. Each value is `{kind, payload}` JSON.
    records: BTreeMap<String, serde_json::Value>,
    extras: Vec<(Value, Value)>,
    mtime: Option<SystemTime>,
    len: u64,
    exists: bool,
}

#[derive(Clone, Debug)]
enum InheritedEnv {
    Process,
    Map(BTreeMap<String, String>),
}

impl InheritedEnv {
    fn get(&self, name: &str) -> Option<String> {
        let value = match self {
            Self::Process => std::env::var(name).ok(),
            Self::Map(map) => map.get(name).cloned(),
        }?;
        (!value.is_empty()).then_some(value)
    }
}

/// File-backed credential store reading and atomically updating `.credentials.yaml`.
#[derive(Debug)]
pub struct LocalCredentialSource {
    path: PathBuf,
    state: Mutex<Snapshot>,
    inherited: InheritedEnv,
    project_env: BTreeMap<String, String>,
    user_env: BTreeMap<String, String>,
    revision: AtomicU64,
    changed: Arc<tokio::sync::Notify>,
    grant_revision: AtomicU64,
    grant_changed: Arc<tokio::sync::Notify>,
    expiry_seq: AtomicU64,
    expiry: Arc<tokio::sync::Notify>,
}

impl LocalCredentialSource {
    /// Opens (without creating) a credentials document at `path`, reading inherited process env
    /// dynamically and optional `.env` fallback maps.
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
        let path = path.into();
        let initial = load_snapshot(&path)?;
        Ok(Self {
            path,
            state: Mutex::new(initial),
            inherited: InheritedEnv::Process,
            project_env,
            user_env,
            revision: AtomicU64::new(0),
            changed: Arc::new(tokio::sync::Notify::new()),
            grant_revision: AtomicU64::new(0),
            grant_changed: Arc::new(tokio::sync::Notify::new()),
            expiry_seq: AtomicU64::new(0),
            expiry: Arc::new(tokio::sync::Notify::new()),
        })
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
        let initial = load_snapshot(&path)?;
        Ok(Self {
            path,
            state: Mutex::new(initial),
            inherited: InheritedEnv::Map(inherited),
            project_env,
            user_env,
            revision: AtomicU64::new(0),
            changed: Arc::new(tokio::sync::Notify::new()),
            grant_revision: AtomicU64::new(0),
            grant_changed: Arc::new(tokio::sync::Notify::new()),
            expiry_seq: AtomicU64::new(0),
            expiry: Arc::new(tokio::sync::Notify::new()),
        })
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
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = reconcile_snapshot(&self.path, &mut guard);
        guard
            .refs
            .get(reference)
            .filter(|value| !value.is_empty())
            .cloned()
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
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = load_snapshot(&self.path)?;
        next.refs.insert(reference.to_owned(), value.to_owned());
        persist_snapshot(&self.path, &mut next)?;
        *guard = next;
        drop(guard);
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_waiters();
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<ReferenceUpdated>(reference.to_owned());
        }
        Ok(())
    }

    fn unset(&self, reference: &str) -> Result<bool, String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = load_snapshot(&self.path)?;
        if next.refs.remove(reference).is_none() {
            *guard = next;
            return Ok(false);
        }
        persist_snapshot(&self.path, &mut next)?;
        *guard = next;
        drop(guard);
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_waiters();
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<ReferenceUpdated>(reference.to_owned());
        }
        Ok(true)
    }

    fn read_record(&self, key: &str) -> Result<Option<CredentialRecord>, String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        reconcile_snapshot(&self.path, &mut guard)?;
        match guard.records.get(key) {
            None => Ok(None),
            Some(value) => parse_record(value).map(Some),
        }
    }

    fn write_record(&self, key: &str, record: &CredentialRecord) -> Result<(), String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = load_snapshot(&self.path)?;
        next.records.insert(
            key.to_owned(),
            serde_json::json!({ "kind": record.kind, "payload": record.payload }),
        );
        persist_snapshot(&self.path, &mut next)?;
        *guard = next;
        drop(guard);
        if key == ACCOUNT_GRANT_KEY {
            self.grant_revision.fetch_add(1, Ordering::Relaxed);
            self.grant_changed.notify_waiters();
        }
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<crate::credentials::RecordUpdated>(key.to_owned());
        }
        Ok(())
    }

    fn delete_record(&self, key: &str) -> Result<bool, String> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut next = load_snapshot(&self.path)?;
        if next.records.remove(key).is_none() {
            *guard = next;
            return Ok(false);
        }
        persist_snapshot(&self.path, &mut next)?;
        *guard = next;
        drop(guard);
        if key == ACCOUNT_GRANT_KEY {
            self.grant_revision.fetch_add(1, Ordering::Relaxed);
            self.grant_changed.notify_waiters();
        }
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<crate::credentials::RecordUpdated>(key.to_owned());
        }
        Ok(true)
    }

    fn grant_revision(&self) -> u64 {
        self.grant_revision.load(Ordering::Relaxed)
    }

    fn grant_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.grant_changed))
    }

    fn notify_session_expired(&self) {
        self.expiry_seq.fetch_add(1, Ordering::Release);
        self.expiry.notify_waiters();
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    fn revision_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.changed))
    }

    fn expiry_seq(&self) -> u64 {
        self.expiry_seq.load(Ordering::Acquire)
    }

    fn expiry_wake(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.expiry))
    }

    fn reveal(&self, reference: &str) -> Option<String> {
        self.read_file_ref(reference)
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

fn reconcile_snapshot(path: &Path, current: &mut Snapshot) -> Result<(), String> {
    let stat = assert_owner_only(path)?;
    match stat {
        None => {
            if current.exists {
                *current = Snapshot::default();
            }
            Ok(())
        }
        Some((mtime, len)) => {
            if !current.exists || current.mtime != mtime || current.len != len {
                *current = load_snapshot(path)?;
            }
            Ok(())
        }
    }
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
        // Accept pre-release flat scalar mapping seamlessly as refs.
        let mut refs = BTreeMap::new();
        for (k, v) in &map {
            let Some(name) = k.as_str() else {
                return Err(format!(
                    "credentials-local: {} uses invalid key in flat layout",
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
                    "credentials-local: {} entry `{name}` must be a non-empty string",
                    path.display()
                ));
            };
            refs.insert(name.to_owned(), secret.to_owned());
        }
        return Ok(Snapshot {
            refs,
            records: BTreeMap::new(),
            extras: Vec::new(),
            mtime: None,
            len: 0,
            exists: true,
        });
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
            records.insert(name.to_owned(), yaml_to_json(v));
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
        mtime: None,
        len: 0,
        exists: true,
    })
}

fn parse_record(value: &serde_json::Value) -> Result<CredentialRecord, String> {
    let kind = value
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .filter(|kind| !kind.is_empty())
        .ok_or_else(|| "credentials-local: a record needs a non-empty `kind`".to_owned())?;
    let payload = value
        .get("payload")
        .cloned()
        .ok_or_else(|| "credentials-local: a record needs a `payload`".to_owned())?;
    Ok(CredentialRecord {
        kind: kind.to_owned(),
        payload,
    })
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

fn persist_snapshot(path: &Path, snapshot: &mut Snapshot) -> Result<(), String> {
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
        for (key, value) in &snapshot.records {
            records_map.insert(Value::String(key.clone()), json_to_yaml(value));
        }
        root.insert(
            Value::String("records".to_owned()),
            Value::Mapping(records_map),
        );
    }
    for (k, v) in &snapshot.extras {
        root.insert(k.clone(), v.clone());
    }

    let rendered = serde_norway::to_string(&Value::Mapping(root))
        .map_err(|error| format!("credentials-local: failed to serialize document: {error}"))?;
    write_text_atomic(path, &rendered, Mode::PRIVATE).map_err(|error| error.to_string())?;
    if let Ok(meta) = std::fs::metadata(path) {
        snapshot.mtime = meta.modified().ok();
        snapshot.len = meta.len();
        snapshot.exists = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::credentials::account::CredentialSource as _;

    use super::{LocalCredentialSource, mask_credential};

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

    use std::path::PathBuf;

    #[test]
    fn precedence_and_persistence_follow_dsh_rules() {
        let path = scratch_path("precedence");
        let inherited =
            BTreeMap::from([("DEEPSEEK_API_KEY".to_owned(), "env-key-value".to_owned())]);
        let project = BTreeMap::from([("PROJ_KEY".to_owned(), "proj-key-value".to_owned())]);
        let user = BTreeMap::from([("USER_KEY".to_owned(), "user-key-value".to_owned())]);

        let source = LocalCredentialSource::open_with_env_maps(&path, inherited, project, user)
            .expect("open");

        let env_info = source.describe("DEEPSEEK_API_KEY");
        assert!(env_info.configured);
        assert_eq!(env_info.source.as_deref(), Some("env"));
        assert!(env_info.masked.is_none());
        assert_eq!(
            source.resolve("DEEPSEEK_API_KEY"),
            Some(("env-key-value".to_owned(), "env".to_owned()))
        );
        assert_eq!(
            source.resolve("PROJ_KEY"),
            Some(("proj-key-value".to_owned(), "project-env".to_owned()))
        );
        assert_eq!(
            source.resolve("USER_KEY"),
            Some(("user-key-value".to_owned(), "user-env".to_owned()))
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
                &CredentialRecord {
                    kind: "grant".to_owned(),
                    payload: serde_json::json!({
                        "version": 1,
                        "token": "tok_visible",
                        "issuer": "https://platform.deepseek.com"
                    }),
                },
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
        assert_eq!(record.payload["token"], "tok_visible");
        let text = std::fs::read_to_string(&path).expect("yaml");
        assert!(text.contains("records:"));
        assert!(text.contains("deepseek-account-platform/default"));
        assert!(text.contains("tok_visible"));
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
    fn insecure_mode_is_refused() {
        use std::os::unix::fs::PermissionsExt as _;
        let path = scratch_path("mode");
        std::fs::write(
            &path,
            "version: 1\nrefs:\n  DEEPSEEK_API_KEY: sk-test-12345678\n",
        )
        .expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let err = LocalCredentialSource::open(&path, BTreeMap::new(), BTreeMap::new())
            .expect_err("must reject 0644");
        assert!(err.contains("chmod 600"), "{err}");
        let _ = std::fs::remove_dir_all(path.parent().expect("parent"));
    }
}
