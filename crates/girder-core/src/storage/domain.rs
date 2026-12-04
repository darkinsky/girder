//! Schema-checked key-value domains over a storage backend.
//!
//! Reads come from the records validated at open. A write becomes durable before the in-memory
//! record changes, and then one [`Change`] is announced. One domain runs one write at a time, so
//! `update` sees the value left by the previous write.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::storage::{KvBackend, Layout, Snapshot, StorageError, Unit, UnitDescriptor};

/// Why a domain call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DomainFailure {
    /// Stable code a caller can branch on.
    pub code: &'static str,
    /// Diagnostic text.
    pub message: String,
    /// Table and key for `invalid-record`. The global slot uses empty strings.
    pub detail: Option<(String, String)>,
}

impl std::fmt::Display for DomainFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for DomainFailure {}

type SchemaCheck = dyn Fn(&Value) -> Result<(), String> + Send + Sync;

/// A record or global validator. `Ok(())` admits the value.
#[derive(Clone)]
pub struct RecordSchema {
    check: Arc<SchemaCheck>,
}

impl RecordSchema {
    /// Builds a schema from a predicate.
    pub fn new(check: impl Fn(&Value) -> Result<(), String> + Send + Sync + 'static) -> Self {
        Self {
            check: Arc::new(check),
        }
    }

    fn check(&self, value: &Value) -> Result<(), String> {
        (self.check)(value)
    }
}

/// What `open` does with a record that fails its schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidRecords {
    /// Move the document aside and continue. A medium that cannot move one rejects the open.
    BackupAndSkip,
}

/// The global slot.
#[derive(Clone)]
pub struct GlobalSpec {
    /// Validator. It must reject JSON `null`, which means "never written".
    pub schema: RecordSchema,
    /// Value served until the first `set`. It is not written at open.
    pub initial: Value,
}

/// One declared domain.
#[derive(Clone)]
pub struct DomainSpec {
    /// Domain name. It is also the storage unit name.
    pub name: String,
    /// Current format version.
    pub version: u32,
    /// Document layout requested from the backend.
    pub layout: Layout,
    /// Older versions the current schemas still accept.
    pub compatible_versions: Vec<u32>,
    /// How a bad stored record is treated. The global slot always rejects.
    pub invalid_records: Option<InvalidRecords>,
    /// Optional singleton.
    pub global: Option<GlobalSpec>,
    /// Tables and their schemas.
    pub tables: BTreeMap<String, RecordSchema>,
}

impl DomainSpec {
    /// The unit descriptor this spec asks a backend to open.
    #[must_use]
    pub fn descriptor(&self) -> UnitDescriptor {
        let mut descriptor = UnitDescriptor::new(
            self.name.clone(),
            self.version,
            self.tables.keys().cloned().collect(),
        );
        if self.global.is_some() {
            descriptor = descriptor.with_global();
        }
        if self.layout == Layout::PerRecord {
            descriptor = descriptor.per_record();
        }
        for version in &self.compatible_versions {
            descriptor = descriptor.compatible_with(*version);
        }
        descriptor
    }
}

/// Checks a spec before any medium is opened.
///
/// # Errors
///
/// Returns a message when a name, version, layout policy, or global schema is unusable.
pub fn define_domain(spec: DomainSpec) -> Result<DomainSpec, String> {
    if !crate::storage::is_valid_unit_name(&spec.name) {
        return Err(format!(
            "domain name '{}' must match ^[a-z][a-z0-9_]*$",
            spec.name
        ));
    }
    for version in &spec.compatible_versions {
        if *version >= spec.version {
            return Err(format!(
                "domain '{}' compatibleVersions entries must be non-negative integers below version {}, got {version}",
                spec.name, spec.version
            ));
        }
    }
    for table in spec.tables.keys() {
        if !crate::storage::is_valid_unit_name(table) {
            return Err(format!(
                "domain '{}' table name '{table}' must match ^[a-z][a-z0-9_]*$",
                spec.name
            ));
        }
    }
    if let Some(global) = &spec.global
        && global.schema.check(&Value::Null).is_ok()
    {
        return Err(format!(
            "domain '{}' global schema must not accept null: null is the medium's \"never written\" sentinel",
            spec.name
        ));
    }
    Ok(spec)
}

/// One durable change. `table` and `key` are empty for the global slot.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    /// Domain name.
    pub domain: String,
    /// Table name, or empty for the global slot.
    pub table: String,
    /// Record key, or empty for the global slot.
    pub key: String,
    /// What landed.
    pub operation: Operation,
}

/// The kind of durable change.
#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    /// A record or the global slot was written.
    Put {
        /// The value now stored.
        value: Value,
    },
    /// A record was removed.
    Deleted,
}

/// A medium the domain can read and write. `backup_record` returns `Ok(None)` when it cannot move
/// a single document aside.
pub trait Medium: Send + Sync {
    /// Reads the stored unit.
    fn load_all(&self) -> BoxFut<Result<Snapshot, MediumError>>;
    /// Upserts one record.
    fn put_record(
        &self,
        table: String,
        key: String,
        value: Value,
    ) -> BoxFut<Result<(), MediumError>>;
    /// Deletes the listed keys as one batch.
    fn delete_records(&self, table: String, keys: Vec<String>) -> BoxFut<Result<(), MediumError>>;
    /// Writes the global slot.
    fn set_global(&self, value: Value) -> BoxFut<Result<(), MediumError>>;
    /// Moves one bad record aside. `Ok(None)` means this medium cannot do that.
    fn backup_record(
        &self,
        table: String,
        key: String,
    ) -> BoxFut<Result<Option<String>, MediumError>>;
    /// Releases the medium.
    fn close(&self) -> BoxFut<Result<(), MediumError>>;
}

/// A medium failure. `UnknownState` quarantines the domain.
#[derive(Debug)]
pub enum MediumError {
    /// A backend error that leaves the previous records in place.
    Storage(StorageError),
    /// The medium can no longer say which records it holds.
    UnknownState(String),
}

struct UnitMedium {
    unit: Arc<AsyncMutex<Unit>>,
    cancel: CancellationToken,
}

impl UnitMedium {
    fn new(unit: Unit) -> Self {
        Self {
            unit: Arc::new(AsyncMutex::new(unit)),
            cancel: CancellationToken::new(),
        }
    }
}

impl Medium for UnitMedium {
    fn load_all(&self) -> BoxFut<Result<Snapshot, MediumError>> {
        let unit = Arc::clone(&self.unit);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            let guard = unit.lock().await;
            guard.load_all(cancel).await.map_err(MediumError::Storage)
        })
    }

    fn put_record(
        &self,
        table: String,
        key: String,
        value: Value,
    ) -> BoxFut<Result<(), MediumError>> {
        let unit = Arc::clone(&self.unit);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            let guard = unit.lock().await;
            guard
                .put_record(&table, &key, value, cancel)
                .await
                .map_err(MediumError::Storage)
        })
    }

    fn delete_records(&self, table: String, keys: Vec<String>) -> BoxFut<Result<(), MediumError>> {
        let unit = Arc::clone(&self.unit);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            let guard = unit.lock().await;
            let mut removed = false;
            for key in &keys {
                if let Err(error) = guard.delete_record(&table, key, cancel.clone()).await {
                    if removed {
                        return Err(MediumError::UnknownState(format!(
                            "unit `{table}` could not finish deleting a batch"
                        )));
                    }
                    return Err(MediumError::Storage(error));
                }
                removed = true;
            }
            Ok(())
        })
    }

    fn set_global(&self, value: Value) -> BoxFut<Result<(), MediumError>> {
        let unit = Arc::clone(&self.unit);
        let cancel = self.cancel.clone();
        Box::pin(async move {
            let guard = unit.lock().await;
            guard
                .set_global(value, cancel)
                .await
                .map_err(MediumError::Storage)
        })
    }

    fn backup_record(
        &self,
        _table: String,
        _key: String,
    ) -> BoxFut<Result<Option<String>, MediumError>> {
        Box::pin(async { Ok(None) })
    }

    fn close(&self) -> BoxFut<Result<(), MediumError>> {
        let unit = Arc::clone(&self.unit);
        Box::pin(async move {
            unit.lock().await.close();
            Ok(())
        })
    }
}

type ChangeListener = dyn Fn(&Change) + Send + Sync;

struct Observers {
    listeners: Mutex<Vec<Arc<ChangeListener>>>,
    warnings: Mutex<Vec<String>>,
}

struct State {
    name: String,
    medium: Arc<dyn Medium>,
    records: RwLock<BTreeMap<String, BTreeMap<String, Value>>>,
    global: RwLock<Option<Value>>,
    has_global: bool,
    write: AsyncMutex<()>,
    disposing: AtomicBool,
    closed: AtomicBool,
    failure: Mutex<Option<String>>,
    observers: Arc<Observers>,
    on_closed: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// An open domain.
#[derive(Clone)]
pub struct Domain {
    state: Arc<State>,
}

/// One table in an open domain.
#[derive(Clone)]
pub struct Table {
    state: Arc<State>,
    name: String,
}

/// The global slot of an open domain.
#[derive(Clone)]
pub struct Global {
    state: Arc<State>,
}

impl Domain {
    /// Domain name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.state.name
    }

    /// Returns one declared table.
    ///
    /// # Errors
    ///
    /// Returns `undeclared` when the spec has no table of that name.
    pub fn table(&self, name: &str) -> Result<Table, DomainFailure> {
        if !self
            .state
            .records
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(name)
        {
            return Err(fail(
                "undeclared",
                format!("domain '{}' declares no table '{name}'", self.state.name),
            ));
        }
        Ok(Table {
            state: Arc::clone(&self.state),
            name: name.to_owned(),
        })
    }

    /// Returns the global slot.
    ///
    /// # Errors
    ///
    /// Returns `undeclared` when the spec has no global.
    pub fn global(&self) -> Result<Global, DomainFailure> {
        if !self.state.has_global {
            return Err(fail(
                "undeclared",
                format!("domain '{}' declares no global", self.state.name),
            ));
        }
        Ok(Global {
            state: Arc::clone(&self.state),
        })
    }

    /// Closes the domain. A second call waits for the first and then returns.
    ///
    /// # Errors
    ///
    /// Returns the medium's close error. The name is released only after a successful close.
    pub async fn close(&self) -> Result<(), DomainFailure> {
        if self.state.closed.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.state.disposing.store(true, Ordering::Relaxed);
        let _write = self.state.write.lock().await;
        if self.state.closed.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.state.medium.close().await.map_err(map_medium)?;
        self.state.closed.store(true, Ordering::Relaxed);
        if let Some(hook) = self
            .state
            .on_closed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            hook();
        }
        Ok(())
    }
}

impl Table {
    /// Reads one record.
    ///
    /// # Errors
    ///
    /// Returns `closed` after close, or `unknown-state` after a batch lost its place.
    pub fn get(&self, key: &str) -> Result<Option<Value>, DomainFailure> {
        self.state.readable()?;
        Ok(self.snapshot().get(key).cloned())
    }

    /// Snapshot of the records, in key order.
    ///
    /// # Errors
    ///
    /// Same as [`Table::get`].
    pub fn entries(&self) -> Result<Vec<(String, Value)>, DomainFailure> {
        self.state.readable()?;
        Ok(self.snapshot().into_iter().collect())
    }

    /// How many records are present.
    ///
    /// # Errors
    ///
    /// Same as [`Table::get`].
    pub fn len(&self) -> Result<usize, DomainFailure> {
        self.state.readable()?;
        Ok(self.snapshot().len())
    }

    /// Whether the table has no records.
    ///
    /// # Errors
    ///
    /// Same as [`Table::get`].
    pub fn is_empty(&self) -> Result<bool, DomainFailure> {
        Ok(self.len()? == 0)
    }

    /// Inserts or replaces one record.
    ///
    /// # Errors
    ///
    /// Returns `closed` once close has started, or the medium's error. A rejected write leaves the
    /// previous record in memory.
    pub async fn put(&self, key: &str, value: Value) -> Result<(), DomainFailure> {
        let key = key.to_owned();
        let state = Arc::clone(&self.state);
        let table = self.name.clone();
        let queued = Arc::clone(&state);
        state
            .enqueue(move || {
                let state = queued;
                async move {
                    state
                        .medium
                        .put_record(table.clone(), key.clone(), value.clone())
                        .await
                        .map_err(map_medium)?;
                    state.insert_record(&table, key.clone(), value.clone());
                    state.emit(&Change {
                        domain: state.name.clone(),
                        table,
                        key,
                        operation: Operation::Put { value },
                    });
                    Ok(())
                }
            })
            .await
    }

    /// Deletes one record. An absent key does not write and does not announce a change.
    ///
    /// # Errors
    ///
    /// Returns `closed` once close has started, or the medium's error.
    pub async fn delete(&self, key: &str) -> Result<bool, DomainFailure> {
        Ok(self.delete_many([key]).await? == 1)
    }

    /// Deletes every present key in one write. Duplicates count once.
    ///
    /// # Errors
    ///
    /// Returns `closed` once close has started. A medium error leaves every record in place unless
    /// the medium reports `unknown-state`, which quarantines later reads and writes.
    pub async fn delete_many<'a>(
        &self,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> Result<usize, DomainFailure> {
        let mut ordered = Vec::new();
        let mut seen = BTreeSet::new();
        for key in keys {
            if seen.insert(key.to_owned()) {
                ordered.push(key.to_owned());
            }
        }
        let state = Arc::clone(&self.state);
        let table = self.name.clone();
        let queued = Arc::clone(&state);
        state
            .enqueue(move || {
                let state = queued;
                async move {
                    let present: Vec<String> = {
                        let records = state.table_snapshot(&table);
                        ordered
                            .into_iter()
                            .filter(|key| records.contains_key(key))
                            .collect()
                    };
                    if present.is_empty() {
                        return Ok(0);
                    }
                    let count = present.len();
                    state
                        .medium
                        .delete_records(table.clone(), present.clone())
                        .await
                        .map_err(map_medium)?;
                    state.remove_records(&table, &present);
                    for key in present {
                        state.emit(&Change {
                            domain: state.name.clone(),
                            table: table.clone(),
                            key,
                            operation: Operation::Deleted,
                        });
                    }
                    Ok(count)
                }
            })
            .await
    }

    /// Replaces a record with `transform(current)` once earlier writes on this domain have landed.
    ///
    /// # Errors
    ///
    /// Returns `missing-key` when the record is absent at this write's turn.
    pub async fn update<F>(&self, key: &str, transform: F) -> Result<Value, DomainFailure>
    where
        F: FnOnce(Value) -> Value + Send + 'static,
    {
        let key = key.to_owned();
        let state = Arc::clone(&self.state);
        let table = self.name.clone();
        let queued = Arc::clone(&state);
        state
            .enqueue(move || {
                let state = queued;
                async move {
                    let current = state.table_snapshot(&table).get(&key).cloned().ok_or_else(
                        || {
                            fail(
                                "missing-key",
                                format!(
                                    "domain '{}' table '{table}' has no record '{key}' to update",
                                    state.name
                                ),
                            )
                        },
                    )?;
                    let next = transform(current);
                    state
                        .medium
                        .put_record(table.clone(), key.clone(), next.clone())
                        .await
                        .map_err(map_medium)?;
                    state.insert_record(&table, key.clone(), next.clone());
                    state.emit(&Change {
                        domain: state.name.clone(),
                        table,
                        key,
                        operation: Operation::Put {
                            value: next.clone(),
                        },
                    });
                    Ok(next)
                }
            })
            .await
    }

    fn snapshot(&self) -> BTreeMap<String, Value> {
        self.state.table_snapshot(&self.name)
    }
}

impl Global {
    /// The current value. Before the first `set` this is the spec's initial value.
    ///
    /// # Errors
    ///
    /// Returns `closed` after close, or `unknown-state` while the domain is quarantined.
    pub fn get(&self) -> Result<Value, DomainFailure> {
        self.state.readable()?;
        Ok(self
            .state
            .global
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or(Value::Null))
    }

    /// Stores a new global value.
    ///
    /// # Errors
    ///
    /// Returns `closed` once close has started. A rejected write keeps the previous value.
    pub async fn set(&self, value: Value) -> Result<(), DomainFailure> {
        let state = Arc::clone(&self.state);
        let queued = Arc::clone(&state);
        state
            .enqueue(move || {
                let state = queued;
                async move {
                    state
                        .medium
                        .set_global(value.clone())
                        .await
                        .map_err(map_medium)?;
                    *state
                        .global
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(value.clone());
                    state.emit(&Change {
                        domain: state.name.clone(),
                        table: String::new(),
                        key: String::new(),
                        operation: Operation::Put { value },
                    });
                    Ok(())
                }
            })
            .await
    }
}

impl State {
    fn readable(&self) -> Result<(), DomainFailure> {
        if self.closed.load(Ordering::Relaxed) {
            return Err(fail("closed", format!("domain '{}' is closed", self.name)));
        }
        if let Some(message) = self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(fail("unknown-state", message));
        }
        Ok(())
    }

    fn table_snapshot(&self, table: &str) -> BTreeMap<String, Value> {
        self.records
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(table)
            .cloned()
            .unwrap_or_default()
    }

    fn insert_record(&self, table: &str, key: String, value: Value) {
        self.records
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_mut(table)
            .expect("declared table")
            .insert(key, value);
    }

    fn remove_records(&self, table: &str, keys: &[String]) {
        let mut records = self
            .records
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(table) = records.get_mut(table) else {
            return;
        };
        for key in keys {
            table.remove(key);
        }
    }

    async fn enqueue<F, Fut, T>(&self, job: F) -> Result<T, DomainFailure>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, DomainFailure>>,
    {
        if self.disposing.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
            return Err(fail("closed", format!("domain '{}' is closed", self.name)));
        }
        let _write = self.write.lock().await;
        if self.disposing.load(Ordering::Relaxed) || self.closed.load(Ordering::Relaxed) {
            return Err(fail("closed", format!("domain '{}' is closed", self.name)));
        }
        if let Some(message) = self
            .failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return Err(fail("unknown-state", message));
        }
        match job().await {
            Ok(value) => Ok(value),
            Err(error) => {
                if error.code == "unknown-state" {
                    *self
                        .failure
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        Some(error.message.clone());
                }
                Err(error)
            }
        }
    }

    fn emit(&self, change: &Change) {
        let listeners = self
            .observers
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        for listener in listeners {
            let announced =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(change)));
            if announced.is_err() {
                self.observers
                    .warnings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(format!(
                        "domain '{}': domain/changed listener failed",
                        self.name
                    ));
            }
        }
    }
}

/// Routes domain names to backends and keeps the open set.
pub struct Facility {
    default_backend: String,
    routes: BTreeMap<String, String>,
    backends: BTreeMap<String, Option<Arc<dyn KvBackend>>>,
    reserved: Arc<Mutex<BTreeSet<String>>>,
    observers: Arc<Observers>,
}

impl Facility {
    /// Builds a facility. A backend value of `None` is registered without a key-value facet.
    #[must_use]
    pub fn new(
        default_backend: impl Into<String>,
        backends: BTreeMap<String, Option<Arc<dyn KvBackend>>>,
        routes: BTreeMap<String, String>,
    ) -> Self {
        Self {
            default_backend: default_backend.into(),
            routes,
            backends,
            reserved: Arc::new(Mutex::new(BTreeSet::new())),
            observers: Arc::new(Observers {
                listeners: Mutex::new(Vec::new()),
                warnings: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Receives each durable change. A panicking listener is recorded and does not reject the write.
    pub fn subscribe(&self, listener: impl Fn(&Change) + Send + Sync + 'static) {
        self.observers
            .listeners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(Arc::new(listener));
    }

    /// Listener failures contained since the facility was built.
    #[must_use]
    pub fn listener_warnings(&self) -> Vec<String> {
        self.observers
            .warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Opens a domain on the routed backend.
    ///
    /// # Errors
    ///
    /// Returns `already-open`, `backend-not-found`, `facet-unsupported`, `invalid-record`, or a
    /// backend code such as `version-mismatch`.
    pub async fn open(&self, spec: &DomainSpec) -> Result<Domain, DomainFailure> {
        let backend_name = self
            .routes
            .get(&spec.name)
            .unwrap_or(&self.default_backend)
            .clone();
        let Some(registered) = self.backends.get(&backend_name) else {
            return Err(fail(
                "backend-not-found",
                format!("backend '{backend_name}' is not registered"),
            ));
        };
        let Some(backend) = registered else {
            return Err(fail(
                "facet-unsupported",
                format!(
                    "backend '{backend_name}' routed for domain '{}' has no kv facet",
                    spec.name
                ),
            ));
        };
        self.reserve(&spec.name)?;
        let opened = backend
            .open(spec.descriptor(), CancellationToken::new())
            .await
            .map_err(|error| from_storage(&error));
        let unit = match opened {
            Ok(unit) => unit,
            Err(error) => {
                self.release(&spec.name);
                return Err(error);
            }
        };
        self.finish_open(spec, Arc::new(UnitMedium::new(unit)))
            .await
    }

    /// Opens a domain on a caller-supplied medium. The routing table is not consulted.
    ///
    /// # Errors
    ///
    /// Returns `already-open` or `invalid-record`.
    pub async fn open_medium(
        &self,
        spec: &DomainSpec,
        medium: Arc<dyn Medium>,
    ) -> Result<Domain, DomainFailure> {
        self.reserve(&spec.name)?;
        self.finish_open(spec, medium).await
    }

    async fn finish_open(
        &self,
        spec: &DomainSpec,
        medium: Arc<dyn Medium>,
    ) -> Result<Domain, DomainFailure> {
        let loaded = match medium.load_all().await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let _ = medium.close().await;
                self.release(&spec.name);
                return Err(map_medium(error));
            }
        };
        let mut records = BTreeMap::new();
        for (table, schema) in &spec.tables {
            let mut admitted = BTreeMap::new();
            let stored = loaded.tables.get(table).cloned().unwrap_or_default();
            for (key, value) in stored {
                if let Err(reason) = schema.check(&value) {
                    if spec.invalid_records == Some(InvalidRecords::BackupAndSkip) {
                        if let Ok(Some(moved)) =
                            medium.backup_record(table.clone(), key.clone()).await
                        {
                            self.note_backup(&spec.name, table, &key, &moved, &reason);
                            continue;
                        }
                    }
                    let _ = medium.close().await;
                    self.release(&spec.name);
                    return Err(invalid_record(&spec.name, table, &key, &reason));
                }
                admitted.insert(key, value);
            }
            records.insert(table.clone(), admitted);
        }
        let global = if let Some(global) = &spec.global {
            match loaded.global {
                None => Some(global.initial.clone()),
                Some(value) => match global.schema.check(&value) {
                    Ok(()) => Some(value),
                    Err(reason) => {
                        let _ = medium.close().await;
                        self.release(&spec.name);
                        return Err(invalid_record(&spec.name, "", "", &reason));
                    }
                },
            }
        } else {
            None
        };
        let reserved = Arc::clone(&self.reserved);
        let name = spec.name.clone();
        let domain = Domain {
            state: Arc::new(State {
                name: name.clone(),
                medium,
                records: RwLock::new(records),
                global: RwLock::new(global),
                has_global: spec.global.is_some(),
                write: AsyncMutex::new(()),
                disposing: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                failure: Mutex::new(None),
                observers: Arc::clone(&self.observers),
                on_closed: Mutex::new(Some(Box::new(move || {
                    reserved
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&name);
                }))),
            }),
        };
        Ok(domain)
    }

    fn note_backup(&self, domain: &str, table: &str, key: &str, moved: &str, reason: &str) {
        self.observers
            .warnings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(format!(
                "domain '{domain}': stored record '{key}' in table '{table}' failed schema validation; moved to '{moved}' and treated as absent. Cause: {reason}"
            ));
    }

    fn reserve(&self, name: &str) -> Result<(), DomainFailure> {
        let mut reserved = self
            .reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !reserved.insert(name.to_owned()) {
            return Err(fail(
                "already-open",
                format!("domain '{name}' is already open"),
            ));
        }
        Ok(())
    }

    fn release(&self, name: &str) {
        self.reserved
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(name);
    }
}

fn invalid_record(domain: &str, table: &str, key: &str, reason: &str) -> DomainFailure {
    let slot = if table.is_empty() {
        "global".to_owned()
    } else {
        format!("record '{key}' in table '{table}'")
    };
    let error = fail(
        "invalid-record",
        format!("domain '{domain}': stored {slot} does not match its schema: {reason}"),
    );
    DomainFailure {
        detail: Some((table.to_owned(), key.to_owned())),
        ..error
    }
}

fn fail(code: &'static str, message: String) -> DomainFailure {
    DomainFailure {
        code,
        message,
        detail: None,
    }
}

fn from_storage(error: &StorageError) -> DomainFailure {
    let code = match error {
        StorageError::VersionMismatch { .. } => "version-mismatch",
        StorageError::Malformed { .. } => "malformed-medium",
        StorageError::Closed { .. } => "closed",
        StorageError::InvalidName { .. } => "invalid-name",
        StorageError::InvalidKey { .. } => "invalid-key",
        StorageError::UnknownTable { .. } => "unknown-table",
        StorageError::Io { .. } => "io",
        StorageError::Sql { .. } => "sqlite",
    };
    fail(code, error.to_string())
}

fn map_medium(error: MediumError) -> DomainFailure {
    match error {
        MediumError::Storage(error) => from_storage(&error),
        MediumError::UnknownState(message) => fail("unknown-state", message),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use serde_json::json;

    use super::*;

    fn object_schema() -> RecordSchema {
        RecordSchema::new(|value| {
            value
                .get("n")
                .and_then(Value::as_i64)
                .map(|_| ())
                .ok_or_else(|| "expected n".to_owned())
        })
    }

    fn global_schema() -> RecordSchema {
        RecordSchema::new(|value| {
            if value.is_null() {
                Err("null is never written".to_owned())
            } else if value.get("ready").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err("expected ready".to_owned())
            }
        })
    }

    fn spec(name: &str) -> DomainSpec {
        let mut tables = BTreeMap::new();
        tables.insert("items".to_owned(), object_schema());
        define_domain(DomainSpec {
            name: name.to_owned(),
            version: 1,
            layout: Layout::Single,
            compatible_versions: Vec::new(),
            invalid_records: None,
            global: Some(GlobalSpec {
                schema: global_schema(),
                initial: json!({"ready": true}),
            }),
            tables,
        })
        .expect("spec")
    }

    struct Memory {
        snap: Mutex<Snapshot>,
        fail_put: AtomicBool,
        unknown_delete: AtomicBool,
        can_backup: AtomicBool,
        global_writes: AtomicU64,
    }

    impl Memory {
        fn new(snapshot: Snapshot) -> Self {
            Self {
                snap: Mutex::new(snapshot),
                fail_put: AtomicBool::new(false),
                unknown_delete: AtomicBool::new(false),
                can_backup: AtomicBool::new(false),
                global_writes: AtomicU64::new(0),
            }
        }
    }

    impl Medium for Memory {
        fn load_all(&self) -> BoxFut<Result<Snapshot, MediumError>> {
            let snapshot = self
                .snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            Box::pin(async move { Ok(snapshot) })
        }

        fn put_record(
            &self,
            table: String,
            key: String,
            value: Value,
        ) -> BoxFut<Result<(), MediumError>> {
            if self.fail_put.load(Ordering::Relaxed) {
                return Box::pin(async {
                    Err(MediumError::Storage(StorageError::Io {
                        path: "memory".to_owned(),
                        source: std::io::Error::other("refused"),
                    }))
                });
            }
            let snap = self
                .snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut next = snap.clone();
            drop(snap);
            next.tables.entry(table).or_default().insert(key, value);
            *self
                .snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
            Box::pin(async { Ok(()) })
        }

        fn delete_records(
            &self,
            table: String,
            keys: Vec<String>,
        ) -> BoxFut<Result<(), MediumError>> {
            if self.unknown_delete.load(Ordering::Relaxed) {
                return Box::pin(async {
                    Err(MediumError::UnknownState(
                        "memory lost the batch".to_owned(),
                    ))
                });
            }
            let mut snap = self
                .snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(records) = snap.tables.get_mut(&table) {
                for key in keys {
                    records.remove(&key);
                }
            }
            Box::pin(async { Ok(()) })
        }

        fn set_global(&self, value: Value) -> BoxFut<Result<(), MediumError>> {
            self.global_writes.fetch_add(1, Ordering::Relaxed);
            self.snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .global = Some(value);
            Box::pin(async { Ok(()) })
        }

        fn backup_record(
            &self,
            table: String,
            key: String,
        ) -> BoxFut<Result<Option<String>, MediumError>> {
            if !self.can_backup.load(Ordering::Relaxed) {
                return Box::pin(async { Ok(None) });
            }
            let mut snap = self
                .snap
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(records) = snap.tables.get_mut(&table) {
                records.remove(&key);
            }
            let moved = format!("backup/{table}/{key}");
            Box::pin(async move { Ok(Some(moved)) })
        }

        fn close(&self) -> BoxFut<Result<(), MediumError>> {
            Box::pin(async { Ok(()) })
        }
    }

    fn facility() -> Facility {
        Facility::new("memory", BTreeMap::new(), BTreeMap::new())
    }

    #[test]
    fn define_domain_rejects_a_bad_name_a_high_compatible_version_and_a_null_global() {
        let bad_name = define_domain(DomainSpec {
            name: "Items".to_owned(),
            version: 1,
            layout: Layout::Single,
            compatible_versions: Vec::new(),
            invalid_records: None,
            global: None,
            tables: BTreeMap::new(),
        });
        let Err(bad_name) = bad_name else {
            panic!("bad name");
        };
        assert!(bad_name.contains("^[a-z][a-z0-9_]*$"));

        let mut tables = BTreeMap::new();
        tables.insert("items".to_owned(), object_schema());
        let high = define_domain(DomainSpec {
            name: "notes".to_owned(),
            version: 1,
            layout: Layout::Single,
            compatible_versions: vec![1],
            invalid_records: None,
            global: None,
            tables,
        });
        let Err(high) = high else {
            panic!("compatible version");
        };
        assert!(
            high.contains("compatibleVersions entries must be non-negative integers below version")
        );

        let mut tables = BTreeMap::new();
        tables.insert("items".to_owned(), object_schema());
        let accepts_null = define_domain(DomainSpec {
            name: "notes".to_owned(),
            version: 1,
            layout: Layout::Single,
            compatible_versions: Vec::new(),
            invalid_records: None,
            global: Some(GlobalSpec {
                schema: RecordSchema::new(|_| Ok(())),
                initial: Value::Null,
            }),
            tables,
        });
        let Err(accepts_null) = accepts_null else {
            panic!("null global");
        };
        assert!(accepts_null.contains("never written\" sentinel"));
    }

    #[tokio::test]
    async fn a_domain_reads_what_it_wrote_and_refuses_a_second_open() {
        let facility = facility();
        let spec = spec("notes");
        let domain = facility
            .open_medium(&spec, Arc::new(Memory::new(Snapshot::default())))
            .await
            .expect("open");
        let table = domain.table("items").expect("table");
        table.put("a", json!({"n": 1})).await.expect("put");
        assert_eq!(table.get("a").expect("get"), Some(json!({"n": 1})));
        let again = facility
            .open_medium(&spec, Arc::new(Memory::new(Snapshot::default())))
            .await;
        let Err(again) = again else {
            panic!("second open");
        };
        assert_eq!(again.code, "already-open");
        domain.close().await.expect("close");
        let reopened = facility
            .open_medium(&spec, Arc::new(Memory::new(Snapshot::default())))
            .await
            .expect("reopen");
        reopened.close().await.expect("close again");
    }

    #[tokio::test]
    async fn routing_reports_a_missing_backend_and_a_backend_without_kv() {
        let facility = facility();
        let missing = facility.open(&spec("notes")).await;
        let Err(missing) = missing else {
            panic!("backend");
        };
        assert_eq!(missing.code, "backend-not-found");
        assert!(missing.message.contains("is not registered"));

        let mut backends = BTreeMap::new();
        backends.insert("plain".to_owned(), None);
        let facility = Facility::new("plain", backends, BTreeMap::new());
        let unsupported = facility.open(&spec("notes")).await;
        let Err(unsupported) = unsupported else {
            panic!("facet");
        };
        assert_eq!(unsupported.code, "facet-unsupported");
        assert!(unsupported.message.contains("has no kv facet"));
    }

    #[tokio::test]
    async fn a_bad_stored_record_rejects_open_unless_it_can_be_moved_aside() {
        let mut snapshot = Snapshot::default();
        snapshot
            .tables
            .entry("items".to_owned())
            .or_default()
            .insert("bad".to_owned(), json!(1));
        snapshot
            .tables
            .get_mut("items")
            .expect("items")
            .insert("good".to_owned(), json!({"n": 2}));
        let facility = facility();
        let spec = spec("notes");
        let rejected = facility
            .open_medium(&spec, Arc::new(Memory::new(snapshot.clone())))
            .await;
        let Err(rejected) = rejected else {
            panic!("invalid");
        };
        assert_eq!(rejected.code, "invalid-record");
        assert_eq!(
            rejected.detail,
            Some(("items".to_owned(), "bad".to_owned()))
        );

        let memory = Memory::new(snapshot);
        memory.can_backup.store(true, Ordering::Relaxed);
        let mut skipping = spec.clone();
        skipping.invalid_records = Some(InvalidRecords::BackupAndSkip);
        let domain = facility
            .open_medium(&skipping, Arc::new(memory))
            .await
            .expect("skipped");
        let table = domain.table("items").expect("table");
        assert_eq!(table.get("bad").expect("get"), None);
        assert_eq!(table.get("good").expect("get"), Some(json!({"n": 2})));
        assert!(
            facility
                .listener_warnings()
                .iter()
                .any(|warning| warning.contains("moved to"))
        );
        domain.close().await.expect("close");
    }

    #[tokio::test]
    async fn a_unit_that_cannot_move_one_record_still_rejects_backup_and_skip() {
        let dir = std::env::temp_dir().join(format!(
            "girder-domain-backup-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let backend: Arc<dyn KvBackend> = Arc::new(crate::storage::FileBackend::new(&dir));
        let spec = spec("notes");
        let mut unit = backend
            .open(spec.descriptor(), CancellationToken::new())
            .await
            .expect("unit");
        unit.put_record("items", "bad", json!(1), CancellationToken::new())
            .await
            .expect("seed");
        unit.close();
        let mut backends = BTreeMap::new();
        backends.insert("files".to_owned(), Some(backend));
        let facility = Facility::new("files", backends, BTreeMap::new());
        let mut skipping = spec.clone();
        skipping.invalid_records = Some(InvalidRecords::BackupAndSkip);
        let rejected = facility.open(&skipping).await;
        let Err(rejected) = rejected else {
            panic!("still invalid");
        };
        assert_eq!(rejected.code, "invalid-record");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn updates_deletes_and_a_failed_write_keep_the_memory_picture() {
        let facility = facility();
        let changes = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&changes);
        facility.subscribe(move |change| {
            recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(change.clone());
        });
        let memory = Arc::new(Memory::new(Snapshot::default()));
        let domain = facility
            .open_medium(&spec("notes"), Arc::clone(&memory) as Arc<dyn Medium>)
            .await
            .expect("open");
        let table = domain.table("items").expect("table");
        let missing = table.update("gone", |value| value).await;
        let Err(missing) = missing else {
            panic!("missing");
        };
        assert_eq!(missing.code, "missing-key");
        table.put("a", json!({"n": 1})).await.expect("put a");
        table.put("b", json!({"n": 2})).await.expect("put b");
        assert_eq!(table.delete("missing").await.expect("absent"), false);
        assert!(
            changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .all(|change| !matches!(change.operation, Operation::Deleted))
        );
        let removed = table
            .delete_many(["b", "a", "b", "missing"])
            .await
            .expect("many");
        assert_eq!(removed, 2);
        assert!(table.get("a").expect("gone a").is_none());
        let deleted: Vec<_> = changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter_map(|change| match &change.operation {
                Operation::Deleted => Some(change.key.clone()),
                Operation::Put { .. } => None,
            })
            .collect();
        assert_eq!(deleted, vec!["b".to_owned(), "a".to_owned()]);

        table.put("c", json!({"n": 3})).await.expect("put c");
        memory.fail_put.store(true, Ordering::Relaxed);
        let before = changes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        let refused = table.put("c", json!({"n": 9})).await;
        let Err(refused) = refused else {
            panic!("refused");
        };
        assert_eq!(refused.code, "io");
        assert_eq!(table.get("c").expect("kept"), Some(json!({"n": 3})));
        assert_eq!(
            changes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            before
        );
        domain.close().await.expect("close");
    }

    #[tokio::test]
    async fn unknown_state_blocks_later_reads_and_writes_but_close_still_works() {
        let facility = facility();
        let memory = Arc::new(Memory::new(Snapshot::default()));
        let domain = facility
            .open_medium(&spec("notes"), Arc::clone(&memory) as Arc<dyn Medium>)
            .await
            .expect("open");
        let table = domain.table("items").expect("table");
        table.put("a", json!({"n": 1})).await.expect("put");
        memory.unknown_delete.store(true, Ordering::Relaxed);
        let lost = table.delete("a").await;
        let Err(lost) = lost else {
            panic!("lost");
        };
        assert_eq!(lost.code, "unknown-state");
        let read = table.get("a");
        let Err(read) = read else {
            panic!("read");
        };
        assert_eq!(read.code, "unknown-state");
        let write = table.put("b", json!({"n": 2})).await;
        let Err(write) = write else {
            panic!("write");
        };
        assert_eq!(write.code, "unknown-state");
        domain.close().await.expect("close");
    }

    #[tokio::test]
    async fn the_global_slot_stays_at_its_initial_value_until_the_first_set() {
        let facility = facility();
        let memory = Arc::new(Memory::new(Snapshot::default()));
        let domain = facility
            .open_medium(&spec("notes"), Arc::clone(&memory) as Arc<dyn Medium>)
            .await
            .expect("open");
        let global = domain.global().expect("global");
        assert_eq!(global.get().expect("initial"), json!({"ready": true}));
        assert_eq!(memory.global_writes.load(Ordering::Relaxed), 0);
        global
            .set(json!({"ready": true, "n": 1}))
            .await
            .expect("set");
        assert_eq!(memory.global_writes.load(Ordering::Relaxed), 1);
        domain.close().await.expect("close");
    }

    #[tokio::test]
    async fn a_closed_domain_rejects_reads_and_writes() {
        let facility = facility();
        let domain = facility
            .open_medium(&spec("notes"), Arc::new(Memory::new(Snapshot::default())))
            .await
            .expect("open");
        let table = domain.table("items").expect("table");
        domain.close().await.expect("close");
        let read = table.get("a");
        let Err(read) = read else {
            panic!("read");
        };
        assert_eq!(read.code, "closed");
        let write = table.put("a", json!({"n": 1})).await;
        let Err(write) = write else {
            panic!("write");
        };
        assert_eq!(write.code, "closed");
    }

    #[tokio::test]
    async fn a_panicking_listener_does_not_fail_the_write() {
        let facility = facility();
        facility.subscribe(|_| panic!("listener"));
        let domain = facility
            .open_medium(&spec("notes"), Arc::new(Memory::new(Snapshot::default())))
            .await
            .expect("open");
        domain
            .table("items")
            .expect("table")
            .put("a", json!({"n": 1}))
            .await
            .expect("put");
        assert!(
            facility
                .listener_warnings()
                .iter()
                .any(|warning| warning.contains("listener failed"))
        );
        domain.close().await.expect("close");
    }

    #[tokio::test]
    async fn a_file_backend_round_trips_a_record() {
        let dir = std::env::temp_dir().join(format!(
            "girder-domain-file-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("scratch");
        let backend: Arc<dyn KvBackend> = Arc::new(crate::storage::FileBackend::new(&dir));
        let mut backends = BTreeMap::new();
        backends.insert("files".to_owned(), Some(backend));
        let facility = Facility::new("files", backends, BTreeMap::new());
        let spec = spec("notes");
        let domain = facility.open(&spec).await.expect("open");
        domain
            .table("items")
            .expect("table")
            .put("a", json!({"n": 4}))
            .await
            .expect("put");
        domain.close().await.expect("close");
        let domain = facility.open(&spec).await.expect("reopen");
        assert_eq!(
            domain.table("items").expect("table").get("a").expect("get"),
            Some(json!({"n": 4}))
        );
        domain.close().await.expect("close");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
