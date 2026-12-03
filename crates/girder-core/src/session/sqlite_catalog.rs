//! SQLite session catalog and append-only event store.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use tokio::sync::Notify;

use crate::api::remote::{RemoteError, SessionCatalog, SessionHeaderMeta, SessionRecord};
use crate::core::scope::BoxFut;
use crate::session::log_integrity::Integrity;
use crate::session::{Session, SessionEvent};

/// One legacy session that could not be imported into SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionImportFailure {
    /// Session id derived from the log filename.
    pub id: String,
    /// Why the import was refused.
    pub reason: String,
}

/// Result of importing the current directory-log format into SQLite.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionImportReport {
    /// Number of logs copied into SQLite.
    pub imported: usize,
    /// Number of logs already represented by a SQLite row.
    pub skipped_existing: usize,
    /// Logs that were refused instead of being guessed into the current format.
    pub refused: Vec<SessionImportFailure>,
}

/// A durable session catalog backed by one SQLite file.
#[derive(Clone)]
pub struct SqliteSessionCatalog {
    path: PathBuf,
    connection: Arc<Mutex<Connection>>,
    changed: Arc<Notify>,
}

impl std::fmt::Debug for SqliteSessionCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteSessionCatalog")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SqliteSessionCatalog {
    /// Opens or creates the catalog and its session/event tables.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, RemoteError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
        }
        let connection =
            Connection::open(&path).map_err(|error| RemoteError::Failed(error.to_string()))?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE IF NOT EXISTS sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS session_events (
                    session_id TEXT NOT NULL,
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    event TEXT NOT NULL,
                    event_time INTEGER,
                    FOREIGN KEY(session_id) REFERENCES sessions(id) ON DELETE CASCADE
                 );
                 CREATE INDEX IF NOT EXISTS session_events_by_session
                    ON session_events(session_id, seq);",
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        ensure_column(&connection, "title", "TEXT")?;
        ensure_column(&connection, "header_json", "TEXT")?;
        Ok(Self {
            path,
            connection: Arc::new(Mutex::new(connection)),
            changed: Arc::new(Notify::new()),
        })
    }

    fn poke(&self) {
        self.changed.notify_one();
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, RemoteError> {
        self.connection
            .lock()
            .map_err(|_| RemoteError::Failed("sqlite catalog mutex was poisoned".to_owned()))
    }

    fn record_from_rows(
        &self,
        id: &str,
        updated_at: u64,
        rows: Vec<(String, Option<u64>)>,
    ) -> Result<SessionRecord, RemoteError> {
        let mut events = Vec::with_capacity(rows.len());
        for (raw, _) in &rows {
            events.push(
                serde_json::from_str(raw)
                    .map_err(|error| RemoteError::Failed(error.to_string()))?,
            );
        }
        Ok(SessionRecord {
            id: id.to_owned(),
            updated_at,
            blank: events.is_empty(),
            integrity: if events.is_empty() {
                Integrity::Empty
            } else {
                Integrity::Readable {
                    events: events.len(),
                }
            },
            events,
        })
    }

    fn read_record_sync(&self, id: &str) -> Result<Option<SessionRecord>, RemoteError> {
        let connection = self.lock()?;
        let Some(updated_at) = connection
            .query_row(
                "SELECT updated_at FROM sessions WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|error| RemoteError::Failed(error.to_string()))?
        else {
            return Ok(None);
        };
        let mut statement = connection
            .prepare(
                "SELECT event, event_time FROM session_events
                 WHERE session_id = ?1 ORDER BY seq",
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        let rows = statement
            .query_map(params![id], |row| {
                let time = row.get::<_, Option<i64>>(1)?;
                Ok((
                    row.get::<_, String>(0)?,
                    time.and_then(|value| u64::try_from(value).ok()),
                ))
            })
            .map_err(|error| RemoteError::Failed(error.to_string()))?
            .map(|row| row.map_err(|error| RemoteError::Failed(error.to_string())))
            .collect::<Result<Vec<_>, _>>()?;
        self.record_from_rows(id, sql_millis(updated_at), rows)
            .map(Some)
    }

    fn header_sync(&self, id: &str) -> Result<Option<SessionHeaderMeta>, RemoteError> {
        let connection = self.lock()?;
        let row = connection
            .query_row(
                "SELECT created_at, header_json FROM sessions WHERE id = ?1",
                params![id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Option<String>>(1)?)),
            )
            .optional()
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        let Some((created_at, raw)) = row else {
            return Ok(None);
        };
        if let Some(raw) = raw {
            if let Ok(header) = serde_json::from_str::<SessionHeaderMeta>(&raw) {
                return Ok(Some(header));
            }
        }
        Ok(Some(SessionHeaderMeta {
            created_at: sql_millis(created_at),
            ..SessionHeaderMeta::default()
        }))
    }

    fn store_header_sync(&self, id: &str, header: &SessionHeaderMeta) -> Result<(), RemoteError> {
        let raw = serde_json::to_string(header)
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        let connection = self.lock()?;
        let changed = connection
            .execute(
                "UPDATE sessions SET header_json = ?1 WHERE id = ?2",
                params![raw, id],
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        if changed == 0 {
            return Err(RemoteError::Failed(format!("no session `{id}`")));
        }
        Ok(())
    }

    fn contains_sync(&self, id: &str) -> Result<bool, RemoteError> {
        let connection = self.lock()?;
        connection
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .map(|value| value.is_some())
            .map_err(|error| RemoteError::Failed(error.to_string()))
    }

    fn import_one_sync(
        &self,
        id: &str,
        events: &[SessionEvent],
        header: SessionHeaderMeta,
        updated_at: u64,
    ) -> Result<bool, RemoteError> {
        let raw_header = serde_json::to_string(&header)
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        let connection = self.lock()?;
        let tx = connection
            .unchecked_transaction()
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO sessions(id, created_at, updated_at, header_json)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    id,
                    millis_sql(header.created_at),
                    millis_sql(updated_at),
                    raw_header
                ],
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        if inserted == 0 {
            tx.rollback()
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            return Ok(false);
        }
        for event in events {
            let raw = serde_json::to_string(event)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            tx.execute(
                "INSERT INTO session_events(session_id, event, event_time)
                 VALUES (?1, ?2, ?3)",
                params![id, raw, millis_sql(updated_at)],
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        }
        tx.commit()
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
        Ok(true)
    }

    /// Imports current-format directory logs without deleting or rewriting the originals.
    ///
    /// Logs that require an unsupported migration, contain a newer format, or are corrupt are
    /// returned in `refused`. They are never decoded as today's events and never partially copied.
    ///
    /// # Errors
    ///
    /// Returns an error only when directory enumeration or SQLite writes fail. A bad individual
    /// log is represented as a refusal so one damaged session cannot hide the other sessions.
    pub fn import_directory(
        &self,
        root: impl AsRef<std::path::Path>,
    ) -> Result<SessionImportReport, RemoteError> {
        let root = root.as_ref();
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionImportReport::default());
            }
            Err(error) => return Err(RemoteError::Failed(error.to_string())),
        };
        let mut report = SessionImportReport::default();
        for entry in entries {
            let entry = entry.map_err(|error| RemoteError::Failed(error.to_string()))?;
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("zst") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            let Some(id) = stem.strip_suffix(".jsonl") else {
                continue;
            };
            if id.contains(".archive-") || crate::session::layout::validate_id(id).is_err() {
                continue;
            }
            if self.contains_sync(id)? {
                report.skipped_existing += 1;
                continue;
            }
            let updated_at = entry
                .metadata()
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| {
                    u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
                });
            let header_value = match crate::session::read_session_header(&path) {
                Ok(value) => value,
                Err(error) => {
                    report.refused.push(SessionImportFailure {
                        id: id.to_owned(),
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
            if let Some(value) = &header_value
                && value.get("version").and_then(serde_json::Value::as_u64) != Some(4)
            {
                let version = value
                    .get("version")
                    .and_then(serde_json::Value::as_u64)
                    .map_or_else(|| "unknown".to_owned(), |version| version.to_string());
                report.refused.push(SessionImportFailure {
                    id: id.to_owned(),
                    reason: format!(
                        "session format v{version} requires the migration chain; SQLite import only accepts current v4 logs"
                    ),
                });
                continue;
            }
            let header =
                match header_value {
                    Some(value) => serde_json::from_value::<SessionHeaderMeta>(value)
                        .unwrap_or_else(|_| SessionHeaderMeta {
                            created_at: updated_at,
                            ..SessionHeaderMeta::default()
                        }),
                    None => SessionHeaderMeta {
                        created_at: updated_at,
                        ..SessionHeaderMeta::default()
                    },
                };
            let header = if header.created_at == 0 {
                SessionHeaderMeta {
                    created_at: updated_at,
                    ..header
                }
            } else {
                header
            };
            let events = match crate::session::read_session_file(&path) {
                Ok(events) => events,
                Err(error) => {
                    report.refused.push(SessionImportFailure {
                        id: id.to_owned(),
                        reason: error.to_string(),
                    });
                    continue;
                }
            };
            if self.import_one_sync(id, &events, header, updated_at)? {
                report.imported += 1;
                self.poke();
            } else {
                report.skipped_existing += 1;
            }
        }
        Ok(report)
    }
}

impl SessionCatalog for SqliteSessionCatalog {
    fn list(&self) -> BoxFut<Vec<SessionRecord>> {
        let catalog = self.clone();
        Box::pin(async move {
            let ids = {
                let Ok(connection) = catalog.lock() else {
                    return Vec::new();
                };
                let Ok(mut statement) = connection.prepare(
                    "SELECT id, updated_at,
                            (SELECT COUNT(*) FROM session_events WHERE session_id = sessions.id)
                     FROM sessions ORDER BY updated_at DESC, id",
                ) else {
                    return Vec::new();
                };
                let Ok(rows) = statement.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                }) else {
                    return Vec::new();
                };
                rows.filter_map(Result::ok).collect::<Vec<_>>()
            };
            ids.into_iter()
                .map(|(id, updated_at, count)| {
                    let events = usize::try_from(count).unwrap_or(usize::MAX);
                    SessionRecord {
                        id,
                        updated_at: sql_millis(updated_at),
                        blank: events == 0,
                        integrity: if events == 0 {
                            Integrity::Empty
                        } else {
                            Integrity::Readable { events }
                        },
                        events: Vec::new(),
                    }
                })
                .collect()
        })
    }

    fn read(&self, id: &str) -> BoxFut<Option<SessionRecord>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move { catalog.read_record_sync(&id).ok().flatten() })
    }

    fn create(&self, id: &str) -> BoxFut<Result<SessionRecord, RemoteError>> {
        self.create_with_header(
            id,
            SessionHeaderMeta {
                created_at: crate::now_millis(),
                ..SessionHeaderMeta::default()
            },
        )
    }

    fn create_with_header(
        &self,
        id: &str,
        header: SessionHeaderMeta,
    ) -> BoxFut<Result<SessionRecord, RemoteError>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move {
            let now = header.created_at;
            let raw = serde_json::to_string(&header)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            let connection = catalog.lock()?;
            let inserted = connection
                .execute(
                    "INSERT OR IGNORE INTO sessions(id, created_at, updated_at, header_json)
                     VALUES (?1, ?2, ?2, ?3)",
                    params![id, millis_sql(now), raw],
                )
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            drop(connection);
            if inserted > 0 {
                catalog.poke();
            }
            catalog
                .read_record_sync(&id)?
                .ok_or_else(|| RemoteError::Failed("created session disappeared".to_owned()))
        })
    }

    fn session_header(&self, id: &str) -> Option<SessionHeaderMeta> {
        self.header_sync(id).ok().flatten()
    }

    fn store_session_header(
        &self,
        id: &str,
        header: &SessionHeaderMeta,
    ) -> Result<(), RemoteError> {
        self.store_header_sync(id, header)?;
        self.poke();
        Ok(())
    }

    fn working_directory(&self, id: &str) -> Option<String> {
        let moved = self.read_record_sync(id).ok().flatten().and_then(|record| {
            record
                .events
                .into_iter()
                .rev()
                .find_map(|event| match event {
                    SessionEvent::WorkspaceRootChange { cwd }
                        if crate::shell::working_dir::is_absolute(&cwd) =>
                    {
                        Some(cwd)
                    }
                    _ => None,
                })
        });
        moved
            .or_else(|| self.session_header(id).and_then(|header| header.cwd))
            .filter(|cwd| !cwd.is_empty())
    }

    fn read_times(&self, id: &str) -> BoxFut<Vec<Option<u64>>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move {
            let Ok(connection) = catalog.lock() else {
                return Vec::new();
            };
            let Ok(mut statement) = connection.prepare(
                "SELECT event_time FROM session_events WHERE session_id = ?1 ORDER BY seq",
            ) else {
                return Vec::new();
            };
            let Ok(rows) = statement.query_map(params![id], |row| row.get::<_, Option<i64>>(0))
            else {
                return Vec::new();
            };
            rows.filter_map(Result::ok)
                .map(|time| time.and_then(|value| u64::try_from(value).ok()))
                .collect()
        })
    }

    fn changes(&self) -> Option<Arc<Notify>> {
        Some(Arc::clone(&self.changed))
    }

    fn rename(&self, id: &str, title: &str) -> BoxFut<Result<String, RemoteError>> {
        let catalog = self.clone();
        let id = id.to_owned();
        let title = title.trim().to_owned();
        Box::pin(async move {
            if title.is_empty() {
                return Err(RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "rename".to_owned(),
                    message: "a title cannot be blank".to_owned(),
                });
            }
            let connection = catalog.lock()?;
            let changed = connection
                .execute(
                    "UPDATE sessions SET title = ?1 WHERE id = ?2",
                    params![title, id],
                )
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            drop(connection);
            if changed == 0 {
                return Err(RemoteError::UnknownMethod {
                    namespace: "session".to_owned(),
                    method: format!("rename `{id}`"),
                });
            }
            catalog.poke();
            Ok(title)
        })
    }

    fn title(&self, id: &str) -> BoxFut<Option<String>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move {
            let stored = catalog.lock().ok().and_then(|connection| {
                connection
                    .query_row(
                        "SELECT title FROM sessions WHERE id = ?1",
                        params![id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()
                    .ok()
                    .flatten()
                    .flatten()
            });
            if let Some(title) = stored.filter(|title| !title.trim().is_empty()) {
                return Some(title);
            }
            catalog
                .read_record_sync(&id)
                .ok()
                .flatten()
                .and_then(|record| {
                    record
                        .events
                        .into_iter()
                        .rev()
                        .find_map(|event| match event {
                            SessionEvent::SessionTitle { title, .. }
                                if !title.trim().is_empty() =>
                            {
                                Some(title)
                            }
                            _ => None,
                        })
                })
        })
    }

    fn fork(&self, id: &str, at_seq: Option<u64>) -> BoxFut<Result<String, RemoteError>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move {
            let Some(source) = catalog.read_record_sync(&id)? else {
                return Err(RemoteError::InvalidArguments {
                    namespace: "session".to_owned(),
                    method: "fork".to_owned(),
                    message: format!("no session `{id}`"),
                });
            };
            let events = source.events;
            let cut = if events.is_empty() {
                0
            } else {
                let end_inclusive = match at_seq {
                    Some(seq) => usize::try_from(seq)
                        .unwrap_or(usize::MAX)
                        .min(events.len() - 1),
                    None => events.len() - 1,
                };
                (0..=end_inclusive)
                    .rev()
                    .find(|index| matches!(events.get(*index), Some(SessionEvent::TurnEnd { .. })))
                    .map_or(0, |index| index + 1)
            };
            let now = crate::now_millis();
            let forked_id = format!("{id}-fork-{now}");
            let mut header = catalog.header_sync(&id)?.unwrap_or_default();
            header.created_at = now;
            header.cwd = header.cwd.or(catalog.working_directory(&id));
            header.is_seeded = true;
            header.parent_session = None;
            header.origin = None;
            let raw_header = serde_json::to_string(&header)
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            let connection = catalog.lock()?;
            let tx = connection
                .unchecked_transaction()
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            tx.execute(
                "INSERT INTO sessions(id, created_at, updated_at, header_json)
                 VALUES (?1, ?2, ?2, ?3)",
                params![forked_id, millis_sql(now), raw_header],
            )
            .map_err(|error| RemoteError::Failed(error.to_string()))?;
            for event in events.into_iter().take(cut) {
                let raw = serde_json::to_string(&event)
                    .map_err(|error| RemoteError::Failed(error.to_string()))?;
                tx.execute(
                    "INSERT INTO session_events(session_id, event, event_time)
                     VALUES (?1, ?2, ?3)",
                    params![forked_id, raw, millis_sql(now)],
                )
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            }
            tx.commit()
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            drop(connection);
            catalog.poke();
            Ok(forked_id)
        })
    }

    fn delete(&self, id: &str) -> BoxFut<Result<bool, RemoteError>> {
        let catalog = self.clone();
        let id = id.to_owned();
        Box::pin(async move {
            let connection = catalog.lock()?;
            let removed = connection
                .execute("DELETE FROM sessions WHERE id = ?1", params![id])
                .map_err(|error| RemoteError::Failed(error.to_string()))?;
            drop(connection);
            if removed > 0 {
                catalog.poke();
            }
            Ok(removed > 0)
        })
    }

    fn open(&self, id: &str) -> Option<Arc<dyn Session>> {
        let connection = self.lock().ok()?;
        let exists = connection
            .query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |row| {
                row.get::<_, i64>(0)
            })
            .optional()
            .ok()?
            .is_some();
        exists.then(|| {
            Arc::new(SqliteSession {
                connection: Arc::clone(&self.connection),
                changed: Arc::clone(&self.changed),
                id: id.to_owned(),
            }) as Arc<dyn Session>
        })
    }
}

struct SqliteSession {
    connection: Arc<Mutex<Connection>>,
    changed: Arc<Notify>,
    id: String,
}

impl Session for SqliteSession {
    fn append(&self, event: SessionEvent) -> BoxFut<Result<(), crate::session::SessionError>> {
        let connection = Arc::clone(&self.connection);
        let changed = Arc::clone(&self.changed);
        let id = self.id.clone();
        Box::pin(async move {
            let raw = serde_json::to_string(&event).map_err(|error| {
                crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
            })?;
            let connection = connection.lock().map_err(|_| {
                crate::session::SessionError::Io(std::io::Error::other(
                    "sqlite catalog mutex was poisoned",
                ))
            })?;
            let now = crate::now_millis();
            let tx = connection.unchecked_transaction().map_err(|error| {
                crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
            })?;
            tx.execute(
                "INSERT INTO session_events(session_id, event, event_time)
                 VALUES (?1, ?2, ?3)",
                params![id, raw, millis_sql(now)],
            )
            .map_err(|error| {
                crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
            })?;
            tx.execute(
                "UPDATE sessions SET updated_at = ?1 WHERE id = ?2",
                params![millis_sql(now), id],
            )
            .map_err(|error| {
                crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
            })?;
            tx.commit().map_err(|error| {
                crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
            })?;
            changed.notify_one();
            Ok(())
        })
    }

    fn replay(&self) -> BoxFut<Result<Vec<SessionEvent>, crate::session::SessionError>> {
        let connection = Arc::clone(&self.connection);
        let id = self.id.clone();
        Box::pin(async move {
            let connection = connection.lock().map_err(|_| {
                crate::session::SessionError::Io(std::io::Error::other(
                    "sqlite catalog mutex was poisoned",
                ))
            })?;
            let mut statement = connection
                .prepare("SELECT event FROM session_events WHERE session_id = ?1 ORDER BY seq")
                .map_err(|error| {
                    crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
                })?;
            let rows = statement
                .query_map(params![id], |row| row.get::<_, String>(0))
                .map_err(|error| {
                    crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
                })?;
            rows.map(|row| {
                let raw = row.map_err(|error| {
                    crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
                })?;
                serde_json::from_str(&raw).map_err(|error| {
                    crate::session::SessionError::Io(std::io::Error::other(error.to_string()))
                })
            })
            .collect()
        })
    }

    fn flush(&self) -> BoxFut<Result<(), crate::session::SessionError>> {
        Box::pin(async { Ok(()) })
    }
}

fn ensure_column(
    connection: &Connection,
    column: &str,
    declaration: &str,
) -> Result<(), RemoteError> {
    let mut statement = connection
        .prepare("PRAGMA table_info(sessions)")
        .map_err(|error| RemoteError::Failed(error.to_string()))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|error| RemoteError::Failed(error.to_string()))?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    if names.iter().any(|name| name == column) {
        return Ok(());
    }
    connection
        .execute_batch(&format!(
            "ALTER TABLE sessions ADD COLUMN {column} {declaration}"
        ))
        .map_err(|error| RemoteError::Failed(error.to_string()))?;
    Ok(())
}

fn millis_sql(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn sql_millis(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}
