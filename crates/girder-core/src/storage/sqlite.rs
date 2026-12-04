//! SQLite-backed [`KvBackend`].
//!
//! The connection is kept behind one mutex on purpose. SQLite can service concurrent readers, but
//! the storage contract promises serialized writes and this backend must preserve that promise
//! across the unit operations rather than relying on whichever caller happens to schedule first.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::core::scope::BoxFut;
use crate::storage::{KvBackend, Records, Snapshot, StorageError, Unit, UnitDescriptor};

/// A SQLite database implementing the storage backend contract.
#[derive(Clone)]
pub struct SqliteBackend {
    path: PathBuf,
    connection: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for SqliteBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteBackend")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SqliteBackend {
    /// Opens or creates a database and enables WAL mode.
    ///
    /// # Errors
    ///
    /// Returns a storage error when the database cannot be initialized.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| StorageError::io(parent, error))?;
        }
        let connection = Connection::open(&path).map_err(|error| Self::sql_error(&path, error))?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| Self::sql_error(&path, error))?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| Self::sql_error(&path, error))?;
        connection
            .pragma_update(None, "foreign_keys", "ON")
            .map_err(|error| Self::sql_error(&path, error))?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS girder_units (
                    name TEXT PRIMARY KEY NOT NULL,
                    version INTEGER NOT NULL,
                    global_value TEXT
                 );
                 CREATE TABLE IF NOT EXISTS girder_records (
                    unit_name TEXT NOT NULL,
                    table_name TEXT NOT NULL,
                    record_key TEXT NOT NULL,
                    value TEXT NOT NULL,
                    PRIMARY KEY (unit_name, table_name, record_key),
                    FOREIGN KEY (unit_name) REFERENCES girder_units(name) ON DELETE CASCADE
                 );
                 CREATE INDEX IF NOT EXISTS girder_records_lookup
                    ON girder_records(unit_name, table_name);",
            )
            .map_err(|error| Self::sql_error(&path, error))?;
        Ok(Self {
            path,
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    fn sql_error(path: &Path, error: rusqlite::Error) -> StorageError {
        StorageError::Sql {
            path: path.display().to_string(),
            message: error.to_string(),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StorageError> {
        self.connection.lock().map_err(|_| StorageError::Sql {
            path: self.path.display().to_string(),
            message: "sqlite connection mutex was poisoned".to_owned(),
        })
    }

    fn version_error(descriptor: &UnitDescriptor, stored: u32) -> StorageError {
        StorageError::VersionMismatch {
            name: descriptor.name.clone(),
            stored,
            declared: descriptor.version,
        }
    }

    fn check_version(
        connection: &Connection,
        descriptor: &UnitDescriptor,
        path: &Path,
    ) -> Result<(), StorageError> {
        let stored: Option<i64> = connection
            .query_row(
                "SELECT version FROM girder_units WHERE name = ?1",
                params![descriptor.name],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| Self::sql_error(path, error))?;
        let Some(stored) = stored else {
            return Err(StorageError::Malformed {
                name: descriptor.name.clone(),
                reason: "unit is missing from the SQLite catalog".to_owned(),
            });
        };
        let stored = u32::try_from(stored).unwrap_or(u32::MAX);
        if descriptor.accepts_version(stored) {
            Ok(())
        } else {
            Err(Self::version_error(descriptor, stored))
        }
    }

    fn promote_version(
        connection: &Connection,
        descriptor: &UnitDescriptor,
        path: &Path,
    ) -> Result<(), StorageError> {
        connection
            .execute(
                "UPDATE girder_units SET version = ?1 WHERE name = ?2",
                params![i64::from(descriptor.version), descriptor.name],
            )
            .map_err(|error| Self::sql_error(path, error))?;
        Ok(())
    }
}

impl KvBackend for SqliteBackend {
    fn open(
        &self,
        descriptor: UnitDescriptor,
        cancel: CancellationToken,
    ) -> BoxFut<Result<Unit, StorageError>> {
        let backend = self.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(StorageError::Closed {
                    name: descriptor.name,
                });
            }
            descriptor.validate()?;
            let name = descriptor.name.clone();
            let version = i64::from(descriptor.version);
            let task_backend = backend.clone();
            let task_descriptor = descriptor.clone();
            let path = backend.path.display().to_string();
            tokio::task::spawn_blocking(move || {
                let connection = task_backend.lock()?;
                let existing: Option<i64> = connection
                    .query_row(
                        "SELECT version FROM girder_units WHERE name = ?1",
                        params![name],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| Self::sql_error(&task_backend.path, error))?;
                match existing {
                    Some(stored) => {
                        let stored = u32::try_from(stored).unwrap_or(u32::MAX);
                        if !task_descriptor.accepts_version(stored) {
                            return Err(Self::version_error(&task_descriptor, stored));
                        }
                    }
                    None => {
                        connection
                            .execute(
                                "INSERT INTO girder_units(name, version) VALUES (?1, ?2)",
                                params![task_descriptor.name, version],
                            )
                            .map_err(|error| Self::sql_error(&task_backend.path, error))?;
                    }
                }
                Ok::<_, StorageError>(())
            })
            .await
            .map_err(|error| StorageError::Sql {
                path,
                message: error.to_string(),
            })??;
            Ok(Unit {
                descriptor: descriptor.clone(),
                backend: Arc::new(backend),
                closed: false,
            })
        })
    }

    fn load(
        &self,
        descriptor: &UnitDescriptor,
        cancel: CancellationToken,
    ) -> BoxFut<Result<Snapshot, StorageError>> {
        let backend = self.clone();
        let descriptor = descriptor.clone();
        let path = backend.path.display().to_string();
        Box::pin(async move {
            let result = tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(StorageError::Closed {
                        name: descriptor.name.clone(),
                    });
                }
                let connection = backend.lock()?;
                let stored: Option<i64> = connection
                    .query_row(
                        "SELECT version FROM girder_units WHERE name = ?1",
                        params![descriptor.name],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                if let Some(stored) = stored {
                    let stored = u32::try_from(stored).unwrap_or(u32::MAX);
                    if !descriptor.accepts_version(stored) {
                        return Err(Self::version_error(&descriptor, stored));
                    }
                }
                let mut tables = BTreeMap::<String, Records>::new();
                let mut statement = connection
                    .prepare(
                        "SELECT table_name, record_key, value
                         FROM girder_records WHERE unit_name = ?1
                         ORDER BY table_name, record_key",
                    )
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                let rows = statement
                    .query_map(params![descriptor.name], |row| {
                        let table: String = row.get(0)?;
                        let key: String = row.get(1)?;
                        let raw: String = row.get(2)?;
                        Ok((table, key, raw))
                    })
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                for row in rows {
                    let (table, key, raw) =
                        row.map_err(|error| Self::sql_error(&backend.path, error))?;
                    let value =
                        serde_json::from_str(&raw).map_err(|error| StorageError::Malformed {
                            name: descriptor.name.clone(),
                            reason: error.to_string(),
                        })?;
                    tables.entry(table).or_default().insert(key, value);
                }
                let global = connection
                    .query_row(
                        "SELECT global_value FROM girder_units WHERE name = ?1",
                        params![descriptor.name],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .map_err(|error| Self::sql_error(&backend.path, error))?
                    .flatten()
                    .map(|raw| serde_json::from_str(&raw))
                    .transpose()
                    .map_err(|error| StorageError::Malformed {
                        name: descriptor.name.clone(),
                        reason: error.to_string(),
                    })?;
                Ok::<_, StorageError>(Snapshot { tables, global })
            })
            .await
            .map_err(|error| StorageError::Sql {
                path,
                message: error.to_string(),
            })??;
            Ok(result)
        })
    }

    fn put(
        &self,
        descriptor: &UnitDescriptor,
        table: &str,
        key: &str,
        value: Value,
        cancel: CancellationToken,
    ) -> BoxFut<Result<(), StorageError>> {
        let backend = self.clone();
        let descriptor = descriptor.clone();
        let table = table.to_owned();
        let key = key.to_owned();
        let path = backend.path.display().to_string();
        Box::pin(async move {
            let raw = serde_json::to_string(&value).map_err(|error| StorageError::Malformed {
                name: descriptor.name.clone(),
                reason: error.to_string(),
            })?;
            tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(StorageError::Closed {
                        name: descriptor.name.clone(),
                    });
                }
                let connection = backend.lock()?;
                Self::check_version(&connection, &descriptor, &backend.path)?;
                Self::promote_version(&connection, &descriptor, &backend.path)?;
                connection
                    .execute(
                        "INSERT INTO girder_records(unit_name, table_name, record_key, value)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(unit_name, table_name, record_key)
                         DO UPDATE SET value = excluded.value",
                        params![descriptor.name, table, key, raw],
                    )
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                Ok(())
            })
            .await
            .map_err(|error| StorageError::Sql {
                path,
                message: error.to_string(),
            })?
        })
    }

    fn delete(
        &self,
        descriptor: &UnitDescriptor,
        table: &str,
        key: &str,
        cancel: CancellationToken,
    ) -> BoxFut<Result<(), StorageError>> {
        let backend = self.clone();
        let descriptor = descriptor.clone();
        let table = table.to_owned();
        let key = key.to_owned();
        let path = backend.path.display().to_string();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(StorageError::Closed {
                        name: descriptor.name.clone(),
                    });
                }
                let connection = backend.lock()?;
                Self::check_version(&connection, &descriptor, &backend.path)?;
                let deleted = connection
                    .execute(
                        "DELETE FROM girder_records
                         WHERE unit_name = ?1 AND table_name = ?2 AND record_key = ?3",
                        params![descriptor.name, table, key],
                    )
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                if deleted > 0 {
                    Self::promote_version(&connection, &descriptor, &backend.path)?;
                }
                Ok(())
            })
            .await
            .map_err(|error| StorageError::Sql {
                path,
                message: error.to_string(),
            })?
        })
    }

    fn set_global(
        &self,
        descriptor: &UnitDescriptor,
        value: Value,
        cancel: CancellationToken,
    ) -> BoxFut<Result<(), StorageError>> {
        let backend = self.clone();
        let descriptor = descriptor.clone();
        let path = backend.path.display().to_string();
        Box::pin(async move {
            let raw = serde_json::to_string(&value).map_err(|error| StorageError::Malformed {
                name: descriptor.name.clone(),
                reason: error.to_string(),
            })?;
            tokio::task::spawn_blocking(move || {
                if cancel.is_cancelled() {
                    return Err(StorageError::Closed {
                        name: descriptor.name.clone(),
                    });
                }
                let connection = backend.lock()?;
                Self::check_version(&connection, &descriptor, &backend.path)?;
                Self::promote_version(&connection, &descriptor, &backend.path)?;
                connection
                    .execute(
                        "UPDATE girder_units SET global_value = ?1 WHERE name = ?2",
                        params![raw, descriptor.name],
                    )
                    .map_err(|error| Self::sql_error(&backend.path, error))?;
                Ok(())
            })
            .await
            .map_err(|error| StorageError::Sql {
                path,
                message: error.to_string(),
            })?
        })
    }
}
