//! A schedule store that also arms a clock.
//!
//! [`MemoryScheduleStore`] keeps records and nothing else. This store does the same, and when a
//! task names an existing session it also puts that task on a [`Scheduler`]. The host loop in
//! [`LiveScheduleStore::run`] is what turns a due firing into a prompt. A task with no session stays
//! stored and is not armed: there is no destination to deliver to.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use rusqlite::{Connection, params};

use crate::schedule::rpc::{ScheduleStore, ScheduleStoreError};
use crate::schedule::runner::{Delivery, Pass, wait_for};
use crate::schedule::{DeliveryRecord, Firing, Instant, Schedule, Scheduler, now_millis};

/// Published after a schedule mutation is durably committed.
pub struct ScheduleChanged;

impl crate::Event for ScheduleChanged {
    const NAME: &'static str = "schedule/changed";
    type Args = ();
}

/// Delivers one firing and reports whether the prompt was accepted.
pub type AsyncDeliverer =
    Arc<dyn Fn(Firing) -> Pin<Box<dyn Future<Output = Delivery> + Send>> + Send + Sync>;

/// Process-local tasks plus the clock that fires the ones bound to a session.
#[derive(Debug)]
pub struct LiveScheduleStore {
    tasks: Mutex<BTreeMap<String, Schedule>>,
    clock: Arc<Mutex<Scheduler>>,
    /// Wakes [`LiveScheduleStore::run`] when a task is inserted, removed, or paused.
    changed: Arc<Notify>,
    /// Durable snapshot. SQLite keeps schedules beside the session catalog when selected.
    persistence: Persistence,
}

#[derive(Debug)]
enum Persistence {
    None,
    Json(PathBuf),
    Sqlite(PathBuf),
}

impl Default for LiveScheduleStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveScheduleStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            tasks: Mutex::new(BTreeMap::new()),
            clock: Arc::new(Mutex::new(Scheduler::new())),
            changed: Arc::new(Notify::new()),
            persistence: Persistence::None,
        }
    }

    /// Opens a store and restores every task previously saved at `path`.
    ///
    /// A missing file is an empty store. A corrupt file is refused: replacing it with an empty
    /// schedule list would silently drop reminders the operator still expects to fire.
    ///
    /// # Errors
    ///
    /// Returns a backend error when the snapshot cannot be read or one restored rule is invalid.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, ScheduleStoreError> {
        let path = path.into();
        let tasks = load_tasks(&path)?;
        let store = Self {
            tasks: Mutex::new(tasks.clone()),
            clock: Arc::new(Mutex::new(Scheduler::new())),
            changed: Arc::new(Notify::new()),
            persistence: Persistence::Json(path),
        };
        for schedule in tasks.values() {
            store.arm(schedule)?;
        }
        Ok(store)
    }

    /// Opens schedules from the schedule table in the SQLite session database.
    ///
    /// The table is separate from session events but lives in the same database file, so a schedule
    /// and its delivery history survive the same restart and backup boundary as its sessions.
    pub fn open_sqlite(path: impl Into<PathBuf>) -> Result<Self, ScheduleStoreError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        }
        let connection = open_schedule_connection(&path)?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS girder_schedules (
                    id TEXT PRIMARY KEY NOT NULL,
                    schedule_json TEXT NOT NULL
                 );",
            )
            .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        let mut statement = connection
            .prepare("SELECT schedule_json FROM girder_schedules ORDER BY id")
            .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        let mut tasks = BTreeMap::new();
        for row in rows {
            let raw = row.map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
            let stored: StoredSchedule = serde_json::from_str(&raw)
                .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
            let schedule = stored.into_schedule()?;
            tasks.insert(schedule.id.as_str().to_owned(), schedule);
        }
        drop(statement);
        drop(connection);
        let store = Self {
            tasks: Mutex::new(tasks.clone()),
            clock: Arc::new(Mutex::new(Scheduler::new())),
            changed: Arc::new(Notify::new()),
            persistence: Persistence::Sqlite(path),
        };
        for schedule in tasks.values() {
            store.arm(schedule)?;
        }
        Ok(store)
    }

    /// The clock the host loop ticks. Inserts and pauses update the same clock.
    #[must_use]
    pub fn clock(&self) -> Arc<Mutex<Scheduler>> {
        Arc::clone(&self.clock)
    }

    /// Ticks once and copies one-shot exhaustion back onto the stored records.
    pub fn tick_at(&self, now: Instant, deliver: &crate::schedule::runner::Deliverer) -> Pass {
        let firings = {
            let mut clock = lock_clock(&self.clock);
            clock.tick(now).firings
        };
        let mut result = Pass::default();
        for firing in firings {
            if let Err(error) = self.deliver_one(firing, |firing| deliver(firing), &mut result) {
                result.failures.push(error.to_string());
            }
        }
        self.note_clock();
        result
    }

    /// Runs until `cancel`, delivering each firing through `deliver`.
    ///
    /// A new or edited task wakes the loop, so a long wait for an older task does not hide one that
    /// is due sooner.
    pub async fn run(self: Arc<Self>, deliver: AsyncDeliverer, cancel: CancellationToken) {
        // Crash recovery: re-deliver occurrences that were armed but never acknowledged.
        for firing in self.pending_firings() {
            if cancel.is_cancelled() {
                return;
            }
            let id = firing.id.clone();
            let due = firing.due;
            let result = deliver(firing).await;
            if let Err(error) = self.finish_delivery(id.as_str(), due, result) {
                eprintln!("[schedule] pending recovery receipt failed: {error}");
            }
        }
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let (firings, wake) = {
                let mut clock = lock_clock(&self.clock);
                let tick = clock.tick(now_millis());
                (tick.firings, tick.next_wake)
            };
            for firing in firings {
                let id = firing.id.clone();
                let due = firing.due;
                if let Err(error) = self.begin_pending(id.as_str(), due) {
                    eprintln!("[schedule] could not arm pending delivery `{id}`: {error}");
                    continue;
                }
                let result = deliver(firing).await;
                if let Err(error) = self.finish_delivery(id.as_str(), due, result) {
                    eprintln!("[schedule] delivery receipt failed for `{id}`: {error}");
                }
            }
            self.note_clock();
            let wait = wait_for(wake, now_millis());
            let changed = self.changed.notified();
            tokio::pin!(changed);
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
                () = &mut changed => {}
            }
        }
    }

    /// Occurrences left in `pending_delivery` after a previous process exit.
    #[must_use]
    pub fn pending_firings(&self) -> Vec<Firing> {
        lock_tasks(&self.tasks)
            .values()
            .filter_map(|schedule| {
                let pending = schedule.pending_delivery.as_ref()?;
                Some(Firing {
                    id: schedule.id.clone(),
                    title: schedule.title.clone(),
                    due: pending.due,
                    prompt: schedule.prompt.clone(),
                })
            })
            .collect()
    }

    fn begin_pending(&self, id: &str, due: Instant) -> Result<(), ScheduleStoreError> {
        let mut schedule = self.get(id).ok_or_else(|| {
            ScheduleStoreError::Backend(format!("schedule `{id}` disappeared before arming"))
        })?;
        schedule.begin_pending(due);
        lock_tasks(&self.tasks).insert(id.to_owned(), schedule);
        self.persist()?;
        Ok(())
    }

    fn finish_delivery(
        &self,
        id: &str,
        due: Instant,
        result: Delivery,
    ) -> Result<(), ScheduleStoreError> {
        let (delivered, error) = match result {
            Delivery::Delivered => (true, None),
            Delivery::Failed { reason } => (false, Some(reason)),
        };
        self.record_delivery(
            id,
            DeliveryRecord {
                due,
                recorded_at: now_millis(),
                delivered,
                error,
            },
        )?;
        Ok(())
    }

    fn deliver_one(
        &self,
        firing: Firing,
        deliver: impl FnOnce(Firing) -> Delivery,
        result: &mut Pass,
    ) -> Result<(), ScheduleStoreError> {
        let id = firing.id.clone();
        let due = firing.due;
        self.begin_pending(id.as_str(), due)?;
        let outcome = deliver(firing);
        match &outcome {
            Delivery::Delivered => result.delivered += 1,
            Delivery::Failed { reason } => result.failures.push(reason.clone()),
        }
        self.finish_delivery(id.as_str(), due, outcome)
    }

    fn note_clock(&self) {
        let activity: Vec<(String, bool)> = {
            let clock = lock_clock(&self.clock);
            clock
                .schedules()
                .into_iter()
                .map(|schedule| (schedule.id.as_str().to_owned(), schedule.active))
                .collect()
        };
        let mut changed = false;
        let mut tasks = lock_tasks(&self.tasks);
        for (id, active) in activity {
            if let Some(stored) = tasks.get_mut(&id) {
                if stored.active != active {
                    stored.active = active;
                    changed = true;
                }
            }
        }
        drop(tasks);
        if changed && self.persist().is_ok() {
            self.notify_changed();
        }
    }

    fn arm(&self, schedule: &Schedule) -> Result<(), ScheduleStoreError> {
        let mut clock = lock_clock(&self.clock);
        let id = schedule.id.as_str();
        clock.remove(id);
        if schedule.active && schedule.delivers() {
            clock
                .add(schedule.clone(), now_millis())
                .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        }
        Ok(())
    }

    fn notify_changed(&self) {
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<ScheduleChanged>(());
        }
    }
}

impl ScheduleStore for LiveScheduleStore {
    fn arms_timers(&self) -> bool {
        true
    }

    fn insert(&self, schedule: Schedule) -> Result<(), ScheduleStoreError> {
        let id = schedule.id.as_str().to_owned();
        let previous = lock_tasks(&self.tasks).get(&id).cloned();
        if let Err(error) = self.arm(&schedule) {
            if let Some(previous) = previous {
                let _ = self.arm(&previous);
            }
            return Err(error);
        }
        lock_tasks(&self.tasks).insert(id, schedule);
        self.persist()?;
        self.changed.notify_one();
        self.notify_changed();
        Ok(())
    }

    fn list(&self) -> Vec<Schedule> {
        lock_tasks(&self.tasks).values().cloned().collect()
    }

    fn get(&self, id: &str) -> Option<Schedule> {
        lock_tasks(&self.tasks).get(id).cloned()
    }

    fn remove(&self, id: &str) -> Result<bool, ScheduleStoreError> {
        lock_clock(&self.clock).remove(id);
        let removed = lock_tasks(&self.tasks).remove(id).is_some();
        if removed {
            self.persist()?;
            self.changed.notify_one();
            self.notify_changed();
        }
        Ok(removed)
    }

    fn set_active(&self, id: &str, active: bool) -> Result<Option<Schedule>, ScheduleStoreError> {
        let Some(mut schedule) = self.get(id) else {
            return Ok(None);
        };
        schedule.active = active;
        self.insert(schedule.clone())?;
        Ok(Some(schedule))
    }

    fn record_delivery(
        &self,
        id: &str,
        record: DeliveryRecord,
    ) -> Result<Option<Schedule>, ScheduleStoreError> {
        let mut schedule = self.get(id).ok_or_else(|| {
            ScheduleStoreError::Backend(format!("schedule `{id}` disappeared before receipt"))
        })?;
        schedule.record_delivery(record);
        lock_tasks(&self.tasks).insert(id.to_owned(), schedule.clone());
        self.persist()?;
        self.notify_changed();
        Ok(Some(schedule))
    }
}

impl LiveScheduleStore {
    fn persist(&self) -> Result<(), ScheduleStoreError> {
        let tasks = lock_tasks(&self.tasks);
        match &self.persistence {
            Persistence::None => Ok(()),
            Persistence::Json(path) => save_tasks(path, &tasks),
            Persistence::Sqlite(path) => save_tasks_sqlite(path, &tasks),
        }
    }
}

fn load_tasks(path: &Path) -> Result<BTreeMap<String, Schedule>, ScheduleStoreError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(ScheduleStoreError::Backend(error.to_string())),
    };
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let stored: Vec<StoredSchedule> = serde_json::from_str(&text)
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    stored
        .into_iter()
        .map(|stored| {
            let schedule = stored.into_schedule()?;
            Ok((schedule.id.as_str().to_owned(), schedule))
        })
        .collect()
}

fn save_tasks(path: &Path, tasks: &BTreeMap<String, Schedule>) -> Result<(), ScheduleStoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    }
    let stored = tasks
        .values()
        .map(StoredSchedule::from_schedule)
        .collect::<Vec<_>>();
    let text = serde_json::to_string_pretty(&stored)
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    let staging = path.with_extension("json.tmp");
    std::fs::write(&staging, text)
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    std::fs::rename(&staging, path)
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    Ok(())
}

fn save_tasks_sqlite(
    path: &Path,
    tasks: &BTreeMap<String, Schedule>,
) -> Result<(), ScheduleStoreError> {
    let mut connection = open_schedule_connection(path)?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS girder_schedules (
                 id TEXT PRIMARY KEY NOT NULL,
                 schedule_json TEXT NOT NULL
             );",
        )
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    let tx = connection
        .transaction()
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    tx.execute("DELETE FROM girder_schedules", [])
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    for schedule in tasks.values() {
        let raw = serde_json::to_string(&StoredSchedule::from_schedule(schedule))
            .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        tx.execute(
            "INSERT INTO girder_schedules(id, schedule_json) VALUES (?1, ?2)",
            params![schedule.id.as_str(), raw],
        )
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    }
    tx.commit()
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    Ok(())
}

fn open_schedule_connection(path: &Path) -> Result<Connection, ScheduleStoreError> {
    let connection =
        Connection::open(path).map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
    Ok(connection)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct StoredSchedule {
    id: String,
    title: String,
    prompt: String,
    active: bool,
    session: Option<String>,
    updated_at: u64,
    delivery_history: Vec<StoredDelivery>,
    rule: StoredRule,
    #[serde(default)]
    target: StoredTarget,
    /// Due time of an in-flight occurrence, when the previous process exited mid-delivery.
    #[serde(default)]
    pending_due: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct StoredDelivery {
    due: u64,
    recorded_at: u64,
    delivered: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StoredTarget {
    #[default]
    Unbound,
    Session {
        id: String,
    },
    NewOnce {
        session: Option<String>,
    },
    Fresh,
}

impl StoredTarget {
    fn from_target(target: &crate::schedule::ScheduleTarget) -> Self {
        match target {
            crate::schedule::ScheduleTarget::Unbound => Self::Unbound,
            crate::schedule::ScheduleTarget::Session(id) => Self::Session { id: id.clone() },
            crate::schedule::ScheduleTarget::NewOnce { session } => Self::NewOnce {
                session: session.clone(),
            },
            crate::schedule::ScheduleTarget::Fresh => Self::Fresh,
        }
    }

    fn into_target(self) -> crate::schedule::ScheduleTarget {
        match self {
            Self::Unbound => crate::schedule::ScheduleTarget::Unbound,
            Self::Session { id } => crate::schedule::ScheduleTarget::Session(id),
            Self::NewOnce { session } => crate::schedule::ScheduleTarget::NewOnce { session },
            Self::Fresh => crate::schedule::ScheduleTarget::Fresh,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StoredRule {
    After {
        delay_ms: u64,
        created_at: u64,
    },
    At {
        at: u64,
    },
    Every {
        interval_ms: u64,
        anchor: u64,
    },
    Daily {
        hour: u32,
        minute: u32,
        second: u32,
        offset_ms: i64,
    },
    Weekly {
        hour: u32,
        minute: u32,
        second: u32,
        weekdays: Vec<u32>,
        offset_ms: i64,
    },
    Cron {
        expression: String,
        offset_ms: i64,
    },
}

impl StoredSchedule {
    fn from_schedule(schedule: &Schedule) -> Self {
        Self {
            id: schedule.id.as_str().to_owned(),
            title: schedule.title.clone(),
            prompt: schedule.prompt.clone(),
            active: schedule.active,
            session: schedule.session.clone(),
            updated_at: schedule.updated_at,
            delivery_history: schedule
                .delivery_history
                .iter()
                .map(|record| StoredDelivery {
                    due: record.due,
                    recorded_at: record.recorded_at,
                    delivered: record.delivered,
                    error: record.error.clone(),
                })
                .collect(),
            rule: StoredRule::from_rule(&schedule.rule),
            target: StoredTarget::from_target(&schedule.target),
            pending_due: schedule
                .pending_delivery
                .as_ref()
                .map(|pending| pending.due),
        }
    }

    fn into_schedule(self) -> Result<Schedule, ScheduleStoreError> {
        let id = crate::schedule::ScheduleId::new(self.id)
            .ok_or_else(|| ScheduleStoreError::Backend("schedule id is empty".to_owned()))?;
        let mut schedule =
            crate::schedule::create(id, &self.title, &self.prompt, self.rule.into_rule()?)
                .map_err(|error| ScheduleStoreError::Backend(error.to_string()))?;
        schedule.active = self.active;
        schedule.session = self.session.clone();
        schedule.target = self.target.into_target();
        if matches!(schedule.target, crate::schedule::ScheduleTarget::Unbound)
            && let Some(session) = self.session.filter(|session| !session.is_empty())
        {
            schedule.target = crate::schedule::ScheduleTarget::Session(session);
        }
        schedule.updated_at = self.updated_at;
        schedule.delivery_history = self
            .delivery_history
            .into_iter()
            .map(|record| DeliveryRecord {
                due: record.due,
                recorded_at: record.recorded_at,
                delivered: record.delivered,
                error: record.error,
            })
            .collect();
        schedule.pending_delivery = self
            .pending_due
            .map(|due| crate::schedule::PendingDelivery { due });
        Ok(schedule)
    }
}

impl StoredRule {
    fn from_rule(rule: &crate::schedule::Rule) -> Self {
        match rule {
            crate::schedule::Rule::After { delay, created_at } => Self::After {
                delay_ms: u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                created_at: *created_at,
            },
            crate::schedule::Rule::At { at } => Self::At { at: *at },
            crate::schedule::Rule::Every { interval, anchor } => Self::Every {
                interval_ms: u64::try_from(interval.as_millis()).unwrap_or(u64::MAX),
                anchor: *anchor,
            },
            crate::schedule::Rule::Daily { time, offset } => Self::Daily {
                hour: time.hour,
                minute: time.minute,
                second: time.second,
                offset_ms: offset.millis,
            },
            crate::schedule::Rule::Weekly {
                time,
                weekdays,
                offset,
            } => Self::Weekly {
                hour: time.hour,
                minute: time.minute,
                second: time.second,
                weekdays: weekdays.clone(),
                offset_ms: offset.millis,
            },
            crate::schedule::Rule::Cron { expression, offset } => Self::Cron {
                expression: expression.source.clone(),
                offset_ms: offset.millis,
            },
        }
    }

    fn into_rule(self) -> Result<crate::schedule::Rule, ScheduleStoreError> {
        let invalid = |message: String| ScheduleStoreError::Backend(message);
        match self {
            Self::After {
                delay_ms,
                created_at,
            } => Ok(crate::schedule::Rule::after(
                Duration::from_millis(delay_ms),
                created_at,
            )),
            Self::At { at } => Ok(crate::schedule::Rule::At { at }),
            Self::Every {
                interval_ms,
                anchor,
            } => crate::schedule::Rule::every(Duration::from_millis(interval_ms), anchor)
                .map_err(|error| invalid(error.to_string())),
            Self::Daily {
                hour,
                minute,
                second,
                offset_ms,
            } => {
                let time = crate::schedule::TimeOfDay::new(hour, minute, second)
                    .ok_or_else(|| invalid("stored daily time is invalid".to_owned()))?;
                Ok(crate::schedule::Rule::daily(
                    time,
                    crate::schedule::Offset { millis: offset_ms },
                ))
            }
            Self::Weekly {
                hour,
                minute,
                second,
                weekdays,
                offset_ms,
            } => {
                let time = crate::schedule::TimeOfDay::new(hour, minute, second)
                    .ok_or_else(|| invalid("stored weekly time is invalid".to_owned()))?;
                crate::schedule::Rule::weekly(
                    time,
                    weekdays,
                    crate::schedule::Offset { millis: offset_ms },
                )
                .map_err(|error| invalid(error.to_string()))
            }
            Self::Cron {
                expression,
                offset_ms,
            } => Ok(crate::schedule::Rule::cron(
                crate::schedule::CronExpression::parse(&expression)
                    .map_err(|error| invalid(error.to_string()))?,
                crate::schedule::Offset { millis: offset_ms },
            )),
        }
    }
}

fn lock_tasks(
    tasks: &Mutex<BTreeMap<String, Schedule>>,
) -> MutexGuard<'_, BTreeMap<String, Schedule>> {
    tasks.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lock_clock(clock: &Mutex<Scheduler>) -> MutexGuard<'_, Scheduler> {
    clock.lock().unwrap_or_else(PoisonError::into_inner)
}
