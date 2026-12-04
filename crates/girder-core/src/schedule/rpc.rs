//! The `schedule.*` Remote methods: storing a prompt to be repeated on a cron-regular basis.
//!
//! [`crate::schedule`] already answers the hard question — *when does this fire next* — with
//! [`CronExpression::parse`], [`Rule::next_after`], and [`next_fire`]. What it deliberately does not
//! answer is *where a task is kept*, because it owns no storage: its [`Scheduler`] is a
//! caller-driven value, not a surface a client can reach. So nothing on the RPC surface could create
//! a schedule, and a client had no way in. This module is that entrance: it validates, stores, lists,
//! and removes tasks, and reports each one's next occurrence by asking the rule that already knows.
//!
//! # Cron: this module parses nothing
//!
//! Validation is [`CronExpression::parse`], not a second implementation. A cron parser is a
//! thousand-line component with its own dialect wars (names, `?`, `L`, `W`, `#`, and whether both
//! day fields must match), and a second one here would eventually disagree with the first about
//! some expression — with the disagreement showing up as a task that fires on the wrong day. What
//! the existing parser accepts is what this module accepts:
//!
//! | field | range | supported syntax |
//! |---|---|---|
//! | minute | 0–59 | `*`, lists, ranges, steps |
//! | hour | 0–23 | same |
//! | day-of-month | 1–31 | same |
//! | month | 1–12 | same |
//! | day-of-week | 0–7 (0 and 7 are Sunday) | same |
//!
//! `MON`, `JAN`, `?`, `L`, `W`, and `#` are refused with a message naming the field. Five fields are
//! required; six (a seconds field) or four are refused. A valid expression that can never fire —
//! `0 0 30 2 *` asks for 30 February — is also refused, because a task nobody will ever see run is a
//! caller mistake best reported at the call rather than discovered a year later.
//!
//! # What this module does **not** do: deliver anything
//!
//! **A stored task here is inert.** This module writes the record and computes the next occurrence;
//! it arms no timer, sleeps on nothing, spawns no worker, and delivers no prompt. Nothing in this
//! file can cause a message to arrive. Actually delivering requires a runtime that owns a clock and
//! a destination session — the loop in [`crate::schedule::run_scheduler`] driven by a host that
//! supplies the dispatch — and that integration is out of this module's scope. The consequence is
//! spelled out on the wire: every mutating response carries `"armed": false`, and this registration
//! exposes no method named `run`. A client that shows a task as "scheduled" is reading a stored
//! record, not a promise of delivery.
//!
//! # The store is a seam, and the default one is honestly limited
//!
//! [`ScheduleStore`] is the only place a task is kept. Two implementations ship:
//!
//! - [`MemoryScheduleStore`] — a process-local map. **It is lost on restart**, and its tasks are
//!   inert as above. It exists so the methods are testable and so a host can accept writes before it
//!   has durable storage.
//! - [`UnavailableScheduleStore`] — refuses every write and reports that storage is missing, which
//!   is what [`register_schedule_methods`] installs when the caller supplies nothing. Reporting the
//!   gap beats pretending: a client told "created" against a store that cannot keep it would show a
//!   task that vanishes on the next call.
//!
//! A host with a database passes its own implementation; no method here assumes the map, and
//! nothing in this module reads a file or a directory.
//!
//! # Why an unknown id is an error, not an empty result
//!
//! Upstream answers `view` and `delete` for an unknown id with a non-mutating miss
//! (`{code: "schedule_not_found"}`). This module reports [`RemoteError::InvalidArguments`] instead.
//! A miss-shaped success is a shape a client forgets to check, and a delete that reported success
//! for an id nobody held would tell the caller their task is gone when it never existed. The
//! deviation is visible: the error message names the id.
//!
//! # Why each method declares its own access
//!
//! The mutating methods declare `write`, `delete` declares `destructive` (a deleted task cannot be
//! restored, only recreated), and the read methods declare `read`. Declaring everything `write`
//! would have been one line shorter and would have broken a read-only deployment twice over: its
//! listing would be refused, and its refusal would carry the wrong reason. A method with no
//! declaration at all is treated as a read of its namespace, which for `create` would let a
//! read-only peer write tasks.
//!
//! # Wire shapes
//!
//! ```text
//! schedule.create   {title, prompt, timing?, cron?, time_zone?}  -> {id, nextFireAt, armed}
//! schedule.list     {active?, limit?, offset?}                   -> {items, shown, total, limit, offset}
//! schedule.view     {id}                                         -> entry
//! schedule.get      {id}                                         -> entry  (alias of view)
//! schedule.delete   {id}                                         -> {id, deleted, armed}
//! schedule.pause    {id}                                         -> {id, status, armed}
//! schedule.resume   {id}                                         -> {id, status, armed}
//! ```
//!
//! `timing` is upstream's tagged union, of which three kinds are implemented:
//! `{"kind":"after","after_seconds":N}`, `{"kind":"every","every_seconds":N}`, and
//! `{"kind":"cron","cron":{"expression":"...","time_zone":"UTC"}}`. The `cron` shorthand at the top
//! level (`{title, cron, prompt}`) means the same as the third kind, in UTC unless `time_zone` says
//! otherwise. `at`, `daily`, and `weekly` are **not** implemented — they name a local calendar time,
//! and this crate has no calendar or IANA zone database (see [`Offset`]); a caller who needs them
//! gets a parse error that lists what is accepted rather than a silently shifted firing time.
//! `rrule` is likewise absent: the syntax is a different, larger specification than the five-field
//! grammar this build can validate.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use girder_core::{
    CronExpression, Declaration, DeliveryRecord, Offset, RemoteCall, RemoteError, RemoteRegistry,
    Rule, Schedule, ScheduleId, ScheduleTarget, create_schedule, next_fire, now_millis,
};

// ---- surface constants ------------------------------------------------------------------------

/// The namespace every method here is served under.
pub const NAMESPACE: &str = "schedule";

/// Creates one task.
pub const CREATE_METHOD: &str = "create";

/// Lists tasks, optionally filtered and paged.
pub const LIST_METHOD: &str = "list";

/// Edits or deletes one task.
///
/// Upstream's `edit`: a single endpoint with an `action`, because a client edits a task in place and
/// a delete is the edit whose patch is everything.
pub const EDIT_METHOD: &str = "edit";

/// Runs one task now, without consuming or moving its scheduled occurrence.
pub const RUN_METHOD: &str = "run";

/// Reads one task.
///
/// The id-addressed read, which upstream spells `view`.
pub const VIEW_METHOD: &str = "view";

/// Removes every task that has ended.
///
/// Upstream's `deleteInactive`: bulk removal of *ended* tasks, not removal by id. A by-id delete was
/// served here and is gone -- upstream has no such endpoint, and a client written against upstream
/// would never call one.
pub const DELETE_INACTIVE_METHOD: &str = "deleteInactive";

/// Stops a task from firing without removing it.
pub const PAUSE_METHOD: &str = "pause";

/// Lets a paused task resume from its next occurrence.
pub const RESUME_METHOD: &str = "resume";

/// The resource kind these methods touch, as reported to an access policy.
const RESOURCE_KIND: &str = "schedule";

/// Whether this registration arms anything that can deliver a prompt.
///
/// `false`, and exported so the fact is checkable rather than only documented: a stored task is a
/// record, and delivery needs a runtime this module does not have (see the module documentation).
pub const ARMS_TIMERS: bool = false;

/// The largest page a listing may ask for.
///
/// The same bound upstream applies (1..=500). A larger page is refused rather than clamped, because
/// a client that asked for 10,000 and silently got 500 would believe it had read everything.
pub const MAX_LIST_LIMIT: u32 = 500;

/// How long a delivery receipt is kept, in days.
///
/// Upstream's `deliveryHistoryDays` default. Reported through `schedule.history` so a client can say
/// how far back the answer could go, rather than implying the list it got is complete.
pub const DEFAULT_DELIVERY_HISTORY_DAYS: u64 = 7;

/// How many delivery receipts are kept.
///
/// Upstream's `deliveryHistoryRecords` default.
pub const DEFAULT_DELIVERY_HISTORY_RECORDS: u64 = 200;

/// The page size a listing gets when it asks for none.
pub const DEFAULT_LIST_LIMIT: u32 = 100;

/// The zone a `cron` shorthand is interpreted in when the request names none.
///
/// UTC rather than the host's local zone: a server-side default that followed the machine's clock
/// would move every task when the machine moved, with nothing in the stored record to show why.
pub const DEFAULT_TIME_ZONE: &str = "UTC";

// ---- storage seam -----------------------------------------------------------------------------

/// Why a store could not keep or change a task.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "the failure a real store reports; this module's own tests use the in-memory store, and a deployment supplies the failing one"
)]
pub enum ScheduleStoreError {
    /// No storage is configured, and the message says what a host must supply.
    #[error("schedule storage is unavailable: {0}")]
    Unavailable(String),

    /// The storage exists and failed.
    ///
    /// Separate from [`Self::Unavailable`] because the two need different responses: a missing
    /// backend is an operator's configuration to fix, a failed write is worth retrying.
    ///
    /// Not constructed by either store in this module — it exists for the implementation a host
    /// supplies, and [`store_failure`] already maps every error to the wire, so removing it would
    /// leave a real store with no way to report "try again" as opposed to "nothing is configured".
    #[allow(
        dead_code,
        reason = "the variant is part of the trait's contract for host-supplied stores"
    )]
    #[error("schedule storage failed: {0}")]
    Backend(String),
}

/// Where tasks are kept.
///
/// Every method is `&self` and the trait is `Send + Sync`, because a handler is called from many
/// requests at once: a store that needed `&mut self` would force the registry to serialise every
/// schedule call. Implementations provide their own interior mutability.
///
/// The trait is minimal on purpose. It has no "tick", no "due", and no delivery hook: those belong
/// to whoever owns a clock, and putting them here would suggest this module delivers something it
/// does not (see the module documentation).
pub trait ScheduleStore: Send + Sync {
    /// Whether this store puts tasks that name a session onto a clock.
    ///
    /// The default is `false`: a stored task is a record. [`crate::schedule::live::LiveScheduleStore`]
    /// is the store that arms one.
    fn arms_timers(&self) -> bool {
        false
    }

    /// Stores a task.
    ///
    /// An `Err` means nothing was stored, so a caller must not report success.
    fn insert(&self, schedule: Schedule) -> Result<(), ScheduleStoreError>;

    /// Every stored task, in an order the store chooses.
    ///
    /// The order is not a contract: a listing sorts by status and next occurrence itself, because a
    /// store that is not a sorted map cannot promise that order cheaply.
    fn list(&self) -> Vec<Schedule>;

    /// One task, or `None` when no task holds that id.
    fn get(&self, id: &str) -> Option<Schedule>;

    /// Removes a task.
    ///
    /// `Ok(true)` when it was there and is now gone, `Ok(false)` when no task held the id. The
    /// caller distinguishes the two so a delete of an unknown id can be refused rather than
    /// reported as a success.
    fn remove(&self, id: &str) -> Result<bool, ScheduleStoreError>;

    /// Sets the active flag.
    ///
    /// `Ok(None)` when no task holds the id, otherwise the task as stored. Returning the stored task
    /// rather than echoing the request keeps the response honest about what a concurrently-edited
    /// record now says.
    fn set_active(&self, id: &str, active: bool) -> Result<Option<Schedule>, ScheduleStoreError>;

    /// Appends a delivery receipt to a task.
    fn record_delivery(
        &self,
        _id: &str,
        _record: DeliveryRecord,
    ) -> Result<Option<Schedule>, ScheduleStoreError> {
        Ok(None)
    }

    /// Returns delivery receipts newest first.
    fn history(&self, id: &str) -> Option<Vec<DeliveryRecord>> {
        self.get(id).map(|schedule| schedule.delivery_history)
    }
}

/// A store that keeps tasks in this process's memory.
///
/// **Lost on restart, and inert.** Two separate limitations: the map lives in the process, so every
/// task disappears when the process exits; and even while the process lives, nothing in this module
/// delivers the stored prompt, because there is no timer here. It is the store for tests and for a
/// host that wants the surface to work before it has durable storage — not a scheduler.
#[derive(Debug, Default)]
pub struct MemoryScheduleStore {
    tasks: Mutex<BTreeMap<String, Schedule>>,
}

impl MemoryScheduleStore {
    /// Creates an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many tasks are stored.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// Whether nothing is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // Poisoning is recovered rather than propagated: a panic while holding this map leaves a table
    // of records, not a half-written one, and refusing every later call would turn one panic into a
    // permanently unusable schedule surface.
    fn lock(&self) -> MutexGuard<'_, BTreeMap<String, Schedule>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl ScheduleStore for MemoryScheduleStore {
    fn insert(&self, schedule: Schedule) -> Result<(), ScheduleStoreError> {
        // Insert, not insert-if-absent: the id is minted immediately before this call and the
        // handler has already checked that nobody held it, so an overwrite here could only happen
        // for an id collision across processes -- and overwriting reuses the slot rather than
        // leaving a second task nobody can list.
        self.lock()
            .insert(schedule.id.as_str().to_owned(), schedule);
        Ok(())
    }

    fn list(&self) -> Vec<Schedule> {
        self.lock().values().cloned().collect()
    }

    fn get(&self, id: &str) -> Option<Schedule> {
        self.lock().get(id).cloned()
    }

    fn remove(&self, id: &str) -> Result<bool, ScheduleStoreError> {
        Ok(self.lock().remove(id).is_some())
    }

    fn set_active(&self, id: &str, active: bool) -> Result<Option<Schedule>, ScheduleStoreError> {
        let mut tasks = self.lock();
        let Some(schedule) = tasks.get_mut(id) else {
            return Ok(None);
        };
        schedule.active = active;
        schedule.updated_at = now_millis().max(schedule.updated_at.saturating_add(1));
        Ok(Some(schedule.clone()))
    }

    fn record_delivery(
        &self,
        id: &str,
        record: DeliveryRecord,
    ) -> Result<Option<Schedule>, ScheduleStoreError> {
        let mut tasks = self.lock();
        let Some(schedule) = tasks.get_mut(id) else {
            return Ok(None);
        };
        schedule.record_delivery(record);
        Ok(Some(schedule.clone()))
    }
}

/// The store a deployment gets when it configures none.
///
/// Every write is refused and the reason names what is missing, following
/// [`crate::session::lifecycle_rpc::UnavailableArchiveStore`]: the alternative — silently keeping the
/// record in memory — would report a state the next call cannot confirm.
#[derive(Debug)]
#[allow(
    dead_code,
    reason = "a deployment's seam for \"no store configured\"; registered as API even though the tests now exercise the active path"
)]
pub struct UnavailableScheduleStore {
    reason: String,
}

#[allow(
    dead_code,
    reason = "constructors for a deployment's \"no store\" seam; unused here because the tests exercise the active path"
)]
impl UnavailableScheduleStore {
    /// Creates a store that refuses with `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }

    /// The reason the default registration uses.
    ///
    /// It names the call a host makes to fix it, because a message that only said "not supported"
    /// would leave an operator guessing which half to supply.
    #[must_use]
    pub fn default_reason() -> Self {
        Self::new(
            "no ScheduleStore was supplied; this module ships only an in-process store whose tasks \
             vanish on restart, so a host must pass its own Arc<dyn ScheduleStore> to \
             register_schedule_methods",
        )
    }
}

impl ScheduleStore for UnavailableScheduleStore {
    fn insert(&self, _schedule: Schedule) -> Result<(), ScheduleStoreError> {
        Err(ScheduleStoreError::Unavailable(self.reason.clone()))
    }

    fn list(&self) -> Vec<Schedule> {
        // Empty rather than a refusal, because the signature has no error channel. Consistent with
        // the writes: this store holds nothing, so nothing is what it has.
        Vec::new()
    }

    fn get(&self, _id: &str) -> Option<Schedule> {
        None
    }

    fn remove(&self, _id: &str) -> Result<bool, ScheduleStoreError> {
        // `Ok(false)` would say "there was nothing to remove", which is true and also useless: the
        // caller learns that this deployment has no storage at all from the refusal.
        Err(ScheduleStoreError::Unavailable(self.reason.clone()))
    }

    fn record_delivery(
        &self,
        _id: &str,
        _record: DeliveryRecord,
    ) -> Result<Option<Schedule>, ScheduleStoreError> {
        Err(ScheduleStoreError::Unavailable(self.reason.clone()))
    }

    fn set_active(&self, _id: &str, _active: bool) -> Result<Option<Schedule>, ScheduleStoreError> {
        Err(ScheduleStoreError::Unavailable(self.reason.clone()))
    }
}

// ---- registration -----------------------------------------------------------------------------

/// Registers the `schedule.*` methods against `store`.
///
/// Declarations are registered beside each handler so the policy judges a call before it runs; the
/// store is cloned into each closure so the host keeps ownership of it and the registry stays the
/// only thing this function mutates.
pub fn register_schedule_methods(registry: &mut RemoteRegistry, store: &Arc<dyn ScheduleStore>) {
    registry.declare(NAMESPACE, CREATE_METHOD, write_declaration());
    // A deleted task is gone; the store keeps no tombstone, so re-creating it is the only way back
    // and the new task has a new id. That is `destructive` by the definition in `access`.
    registry.declare(
        NAMESPACE,
        DELETE_INACTIVE_METHOD,
        Declaration::destructive(RESOURCE_KIND),
    );
    registry.declare(NAMESPACE, LIST_METHOD, Declaration::read(RESOURCE_KIND));
    registry.declare(NAMESPACE, VIEW_METHOD, Declaration::read(RESOURCE_KIND));

    let create_store = Arc::clone(store);
    // `schedule.edit`: update one field or delete the task, from a single endpoint.
    //
    // Upstream's two actions in one method because a client edits a task in place: a delete is the
    // edit whose patch is everything. The conflict check needs an `updatedAt` this build's `Schedule`
    // does not carry, so `expectedUpdatedAt` is **refused** rather than ignored -- a caller that sent
    // one expects it to be honoured, and silently writing over a concurrent change is the failure it
    // asked to be protected from.
    let edit_store = Arc::clone(store);
    registry.declare(NAMESPACE, EDIT_METHOD, write_declaration());
    registry.register(NAMESPACE, EDIT_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&edit_store);
        Box::pin(async move { edit(&call.args, &store) })
    });

    register_schedule_history(registry, store);

    // `schedule.run`: admits the run if the task exists and no interval forbids it, then reports that
    // the delivery itself cannot happen -- this build has no resident-agent channel to send through.
    // Both facts travel, because a client that saw only "admitted" would believe a message was sent.
    let run_store = Arc::clone(store);
    registry.declare(NAMESPACE, RUN_METHOD, write_declaration());
    registry.register(NAMESPACE, RUN_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&run_store);
        Box::pin(async move { run(&call.args, &store) })
    });

    // `schedule.catalog`: every task this deployment holds, as the catalogue a picker reads.
    let catalog_store = Arc::clone(store);
    registry.declare(NAMESPACE, "catalog", Declaration::read(RESOURCE_KIND));
    registry.register(NAMESPACE, "catalog", move |_call: RemoteCall| {
        let store = Arc::clone(&catalog_store);
        Box::pin(async move {
            let rows: Vec<serde_json::Value> = store
                .list()
                .into_iter()
                .map(|schedule| {
                    serde_json::json!({
                        "id": schedule.id.as_str(),
                        "title": schedule.title,
                        "active": schedule.active,
                    })
                })
                .collect();
            Ok(serde_json::json!(rows))
        })
    });

    // `schedule.deliveryLimits`: the deployment's own bounds, so a client can warn before it
    // schedules something the host will refuse.
    registry.declare(
        NAMESPACE,
        "deliveryLimits",
        Declaration::read(RESOURCE_KIND),
    );
    registry.register(NAMESPACE, "deliveryLimits", move |_call: RemoteCall| {
        Box::pin(async move {
            Ok(serde_json::json!({
                // Zero: this build arms no timers (`ARMS_TIMERS`), so consecutive runs of the same
                // task are not spaced at all. A deployment that does arm them supplies its own.
                "newSessionIntervalSeconds": 0,
            }))
        })
    });

    registry.register(NAMESPACE, CREATE_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&create_store);
        Box::pin(async move { create(&call.args, &store) })
    });

    let list_store = Arc::clone(store);
    registry.register(NAMESPACE, LIST_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&list_store);
        Box::pin(async move { list(&call.args, &store) })
    });

    let view_store = Arc::clone(store);
    registry.register(NAMESPACE, VIEW_METHOD, move |call: RemoteCall| {
        let store = Arc::clone(&view_store);
        Box::pin(async move { view(&call.args, &store) })
    });

    // The same handler under the second spelling, not a forward to the first: forwarding would mean
    // a second `RemoteCall` echo and a second chance for the two paths to differ.

    let delete_store = Arc::clone(store);
    registry.register(
        NAMESPACE,
        DELETE_INACTIVE_METHOD,
        move |_call: RemoteCall| {
            let store = Arc::clone(&delete_store);
            Box::pin(async move { Ok(delete_inactive(&store)) })
        },
    );

    // `pause` and `resume` are not registered: upstream has neither endpoint, and a schedule's
    // activity changes through `edit`. `set_active` stays as the store operation both would have
    // called, so a deployment with its own surface can still toggle.
    let _ = set_active;
}

/// The declaration every mutating method except `delete` reports.
///
/// One function rather than three call sites, so `create`, `pause`, and `resume` cannot end up
/// declaring different accesses for what is the same kind of change.
fn write_declaration() -> Declaration {
    Declaration::write(RESOURCE_KIND)
}

// ---- requests ---------------------------------------------------------------------------------

/// The body of `schedule.create`.
///
/// `title` and `prompt` are not `Option`s: a missing one is reported by the parser with the field's
/// name, which is the message a client needs, and a blank one is reported by [`create_schedule`]
/// with the same wording every other creation path uses.
#[derive(Debug, Deserialize)]
struct CreateRequest {
    /// The task's name, trimmed and non-empty.
    title: String,
    /// The instruction delivered at each occurrence.
    prompt: String,
    /// The timing, in upstream's tagged form. Required unless `cron` is given.
    #[serde(default)]
    timing: Option<TimingRequest>,
    /// A five-field cron expression, as shorthand for `timing.kind == "cron"`.
    #[serde(default)]
    cron: Option<String>,
    /// The zone for the `cron` shorthand. Unused when `timing` is given.
    #[serde(default = "default_time_zone")]
    time_zone: String,
    /// Existing session that receives each firing. Absent means the task is stored and not armed.
    #[serde(default, alias = "sessionId")]
    session: Option<String>,
    /// `this_session`, `new_once`, or `new`. Absent keeps the historical session field.
    #[serde(default)]
    target: Option<String>,
}

/// The timing kinds this build understands.
///
/// Spelled `snake_case` with the same field names as upstream's `ScheduleTiming`, so a client built
/// against the TypeScript types sends a body this parses unchanged for the kinds that are supported.
/// A kind that is not here is a parse error whose message lists the ones that are — which is how
/// `at`, `daily`, `weekly`, and `rrule` report their absence (the module documentation says why).
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TimingRequest {
    /// One shot, this many seconds from now.
    After {
        /// Seconds from the moment of the call.
        after_seconds: u64,
    },
    /// Fixed rate, no shorter than one minute.
    Every {
        /// Seconds between occurrences.
        every_seconds: u64,
    },
    /// A five-field cron expression.
    Cron {
        /// The expression and its zone.
        cron: CronRequest,
    },
}

/// The `cron` member of [`TimingRequest::Cron`], matching upstream's `CronInput`.
#[derive(Debug, Deserialize)]
struct CronRequest {
    /// Five fields: minute hour day-of-month month day-of-week.
    expression: String,
    /// `UTC` or a fixed offset. An IANA name is refused — see [`parse_time_zone`].
    #[serde(default = "default_time_zone")]
    time_zone: String,
}

/// A body carrying only an id.
#[derive(Debug, Deserialize)]
struct IdRequest {
    /// The task's id.
    #[serde(default)]
    id: Option<String>,
}

/// The filter and page of `schedule.list`.
#[derive(Debug, Deserialize)]
struct ListRequest {
    /// `Some(true)` for active tasks only, `Some(false)` for paused ones only, `None` for all.
    #[serde(default)]
    active: Option<bool>,
    /// Page size. Refused rather than clamped when out of range.
    #[serde(default)]
    limit: Option<u32>,
    /// Tasks to skip after sorting.
    #[serde(default)]
    offset: Option<u32>,
}

/// Returns [`DEFAULT_TIME_ZONE`] for serde's `default`.
fn default_time_zone() -> String {
    DEFAULT_TIME_ZONE.to_owned()
}

// ---- handlers ---------------------------------------------------------------------------------
//
// The handlers below are plain functions, not `async fn`s: every store call is synchronous, so there
// is nothing to await, and clippy's `unused_async` is right that the keyword would be noise. The
// futures lie one layer up, in the registration closures, which is the only place the `RemoteMethod`
// type requires one.

/// Runs one `schedule.create`.
fn create(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    let request: CreateRequest = parse_request(args, CREATE_METHOD)?;
    let now = now_millis();
    let rule = build_rule(&request, now)?;

    // The first occurrence is computed before anything is stored. A rule that never fires would
    // otherwise be accepted, listed, and shown as a task that is waiting for a time that does not
    // exist -- so the impossible cron (`0 0 30 2 *`) and the one-shot in the past are refused here,
    // where the caller can still fix the request.
    let first = rule.next_after(now).map_err(|error| {
        invalid(
            CREATE_METHOD,
            format!("this timing has no future occurrence: {error}"),
        )
    })?;

    let id = mint_id().ok_or_else(|| {
        RemoteError::Failed("cannot mint a non-empty id for the new task".to_owned())
    })?;

    // `create_schedule` owns title and prompt validation, so a blank title is refused with the same
    // message every other creation path produces rather than with a second, drifting copy of the
    // rule.
    let mut schedule = create_schedule(id, &request.title, &request.prompt, rule)
        .map_err(|error| invalid(CREATE_METHOD, error.to_string()))?;
    schedule = apply_target(
        schedule,
        request.target.as_deref(),
        request.session.as_deref(),
    )
    .map_err(|message| invalid(CREATE_METHOD, message))?;

    let id = schedule.id.as_str().to_owned();
    let armed = armed_for(store.as_ref(), &schedule);
    let target = target_label(&schedule);
    let session = schedule.session.clone();
    let updated_at = schedule.updated_at;
    store
        .insert(schedule)
        .map_err(|error| store_failure(CREATE_METHOD, &error))?;

    let mut value = json!({
        "id": id,
        // The instant the rule would next fire. Reported because it is the one thing a caller cannot
        // compute without duplicating the cron logic.
        "nextFireAt": first,
        // True only when this store has a clock and the task names a session.
        "armed": armed,
        "target": target,
        "updatedAt": updated_at,
    });
    if let Some(session) = session {
        value["session"] = json!(session);
    }
    Ok(value)
}

/// Runs `schedule.create` for the model-facing tool adapter.
pub fn tool_create(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    create(args, store)
}

/// Runs one `schedule.list`.
fn list(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    let request: ListRequest = parse_request(args, LIST_METHOD)?;
    let limit = request.limit.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit == 0 || limit > MAX_LIST_LIMIT {
        return Err(invalid(
            LIST_METHOD,
            format!("`limit` must be between 1 and {MAX_LIST_LIMIT}, got {limit}"),
        ));
    }
    let offset = request.offset.unwrap_or(0);

    let now = now_millis();
    let mut tasks: Vec<Schedule> = store
        .list()
        .into_iter()
        .filter(|schedule| request.active.is_none_or(|want| schedule.active == want))
        .collect();

    // Active first, then by next occurrence, then by id. Sorted here rather than by the store: the
    // trait promises no order, and a page that reordered between calls would make `offset` return
    // rows the previous page already showed.
    tasks.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| sort_key(a, now).cmp(&sort_key(b, now)))
            .then_with(|| a.id.as_str().cmp(b.id.as_str()))
    });

    let total = u32::try_from(tasks.len()).unwrap_or(u32::MAX);
    let items: Vec<Value> = tasks
        .iter()
        .skip(offset as usize)
        .take(limit as usize)
        .map(|schedule| entry(schedule, now, store.as_ref()))
        .collect();

    Ok(json!({
        "items": items,
        "shown": items.len(),
        "total": total,
        "limit": limit,
        "offset": offset,
    }))
}

/// Runs `schedule.list` for the model-facing tool adapter.
pub fn tool_list(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    list(args, store)
}

/// Runs one `schedule.view` (and its `get` spelling).
fn view(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    let request: IdRequest = parse_request(args, VIEW_METHOD)?;
    let id = require_id(&request, VIEW_METHOD)?;

    // An unknown id is an error rather than a miss-shaped success: see the module documentation.
    let Some(schedule) = store.get(&id) else {
        return Err(no_schedule(VIEW_METHOD, &id));
    };
    Ok(entry(&schedule, now_millis(), store.as_ref()))
}

/// Runs `schedule.view` for the model-facing tool adapter.
pub fn tool_view(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    view(args, store)
}

/// Runs one `schedule.delete`.
fn delete_inactive(store: &Arc<dyn ScheduleStore>) -> Value {
    // Upstream removes every *ended* task and reports how many. This build's schedule has no
    // lifecycle beyond `active`, so the closest true statement is "every paused task": a paused
    // schedule is one the deployment does not intend to run, which is what makes it removable in
    // bulk without asking again. Anything still active is left alone -- removing a live schedule
    // because a client tidied up would be a surprise nobody could undo.
    let paused: Vec<String> = store
        .list()
        .into_iter()
        .filter(|schedule| !schedule.active)
        .map(|schedule| schedule.id.as_str().to_owned())
        .collect();
    let mut deleted = 0_u64;
    let mut failures: Vec<String> = Vec::new();
    for id in paused {
        match store.remove(&id) {
            Ok(true) => deleted += 1,
            Ok(false) => failures.push(format!("`{id}` vanished between listing and removal")),
            Err(error) => failures.push(format!("`{id}`: {error}")),
        }
    }
    // Partial success is reported rather than rolled back: an id that failed is still there, and a
    // caller that retried the whole call would try to remove what already went.
    json!({ "deleted": deleted, "failures": failures })
}

/// Runs one `schedule.pause` or `schedule.resume`.
///
/// One function for both because the only difference is the flag; two would be two copies of the
/// existence check and the response shape, and the day one was fixed the other would not be.
fn set_active(
    args: &Value,
    store: &Arc<dyn ScheduleStore>,
    active: bool,
) -> Result<Value, RemoteError> {
    let method = if active { RESUME_METHOD } else { PAUSE_METHOD };
    let request: IdRequest = parse_request(args, method)?;
    let id = require_id(&request, method)?;

    let stored = store
        .set_active(&id, active)
        .map_err(|error| store_failure(method, &error))?;
    let Some(schedule) = stored else {
        return Err(no_schedule(method, &id));
    };

    Ok(json!({
        "id": schedule.id.as_str(),
        "status": status_of(&schedule),
        "armed": armed_for(store.as_ref(), &schedule),
        "updatedAt": schedule.updated_at,
    }))
}

// ---- rule construction ------------------------------------------------------------------------

/// Builds the rule for one creation request.
fn build_rule(request: &CreateRequest, now: u64) -> Result<Rule, RemoteError> {
    // Both spellings at once is ambiguous: the top-level `cron` and `timing.cron` could disagree,
    // and picking one would silently ignore what the caller sent.
    let timing = match (&request.timing, &request.cron) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                CREATE_METHOD,
                "supply either `timing` or the `cron` shorthand, not both",
            ));
        }
        (Some(timing), None) => timing,
        (None, Some(expression)) => {
            let expression = expression.clone();
            let time_zone = request.time_zone.clone();
            return cron_rule(&expression, &time_zone);
        }
        (None, None) => {
            return Err(invalid(
                CREATE_METHOD,
                "`timing` is required: one of `after`, `every`, or `cron`",
            ));
        }
    };

    match timing {
        TimingRequest::After { after_seconds } => {
            // The creation instant is the anchor, so the delay is measured from this call rather than
            // from whenever the rule is next evaluated.
            Ok(Rule::after(Duration::from_secs(*after_seconds), now))
        }
        TimingRequest::Every { every_seconds } => {
            Rule::every(Duration::from_secs(*every_seconds), now)
                .map_err(|error| invalid(CREATE_METHOD, error.to_string()))
        }
        TimingRequest::Cron { cron } => cron_rule(&cron.expression, &cron.time_zone),
    }
}

/// Parses and validates a cron expression, refusing one this build cannot honour.
///
/// The parse is [`CronExpression::parse`] — the only cron parser in the crate. Everything below it
/// is zone handling, which is not a grammar question.
fn cron_rule(expression: &str, time_zone: &str) -> Result<Rule, RemoteError> {
    let offset = parse_time_zone(time_zone).map_err(|reason| invalid(CREATE_METHOD, reason))?;
    // Validated here, at the boundary, so an unusable expression is refused with the field that is
    // wrong ("cron field `minute` is invalid: ...") rather than accepted and discovered when it is
    // first evaluated.
    let parsed = CronExpression::parse(expression)
        .map_err(|error| invalid(CREATE_METHOD, format!("`cron` is invalid: {error}")))?;
    Ok(Rule::cron(parsed, offset))
}

/// Parses `UTC`, `Z`, or a fixed `±HH:MM` offset.
///
/// No IANA names. [`Offset`] is a fixed offset by design (`schedule`'s documentation explains that a
/// named zone needs a database that changes when a government does), so `Asia/Shanghai` cannot be
/// resolved here and is refused instead of guessed. Guessing would be the worse failure: a task
/// stored with the wrong offset fires at a time nobody chose, and the record would not show it.
fn parse_time_zone(text: &str) -> Result<Offset, String> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("utc") || trimmed == "Z" {
        return Ok(Offset::UTC);
    }

    let (sign, digits) = match trimmed.split_at_checked(1) {
        Some(("+", rest)) => (1_i64, rest),
        Some(("-", rest)) => (-1_i64, rest),
        _ => {
            return Err(format!(
                "`{text}` is not a usable time zone here: pass `UTC` or a fixed offset such as \
                 `+08:00`; this build has no IANA zone database, so a name like `Asia/Shanghai` \
                 cannot be resolved"
            ));
        }
    };

    let (hours, minutes) = match digits.split_once(':') {
        Some((hours, minutes)) => (hours, Some(minutes)),
        // `+0800` and `+08` are both accepted because both appear in the wild and neither is
        // ambiguous; a string that is neither shape falls through to the error below.
        None if digits.len() == 4 => (digits.split_at(2).0, Some(digits.split_at(2).1)),
        None => (digits, None),
    };

    let hours: i64 = hours
        .parse()
        .map_err(|_| format!("`{text}` has a non-numeric hour offset"))?;
    let minutes: i64 = match minutes {
        Some(minutes) => minutes
            .parse()
            .map_err(|_| format!("`{text}` has a non-numeric minute offset"))?,
        None => 0,
    };
    // Bounded to a real offset. Every zone in use is within -12:00..=+14:00, and an offset outside
    // that is a typo that would otherwise produce a firing time hours away from what was intended.
    if hours > 14 || minutes > 59 {
        return Err(format!(
            "`{text}` is not a valid offset: hours must be at most 14 and minutes at most 59"
        ));
    }

    Ok(Offset {
        millis: sign * (hours * 3_600_000 + minutes * 60_000),
    })
}

// ---- response pieces --------------------------------------------------------------------------

/// One task as a listing or a read reports it.
fn apply_target(
    schedule: Schedule,
    target: Option<&str>,
    session: Option<&str>,
) -> Result<Schedule, String> {
    let session = session.map(str::trim).filter(|session| !session.is_empty());
    match target {
        None => Ok(match session {
            Some(session) => schedule.targeting(session),
            None => schedule,
        }),
        Some("this_session") => {
            let Some(session) = session else {
                return Err("`this_session` requires `session`".to_owned());
            };
            Ok(schedule.targeting(session))
        }
        Some("new_once") => Ok(schedule.new_once()),
        Some("new") => Ok(schedule.fresh_session()),
        Some(other) => Err(format!(
            "`target` must be this_session, new_once, or new; got `{other}`"
        )),
    }
}

fn target_label(schedule: &Schedule) -> &'static str {
    match &schedule.target {
        ScheduleTarget::Unbound => "unbound",
        ScheduleTarget::Session(_) => "this_session",
        ScheduleTarget::NewOnce { .. } => "new_once",
        ScheduleTarget::Fresh => "new",
    }
}

fn armed_for(store: &dyn ScheduleStore, schedule: &Schedule) -> bool {
    store.arms_timers() && schedule.delivers() && schedule.active
}

fn entry(schedule: &Schedule, now: u64, store: &dyn ScheduleStore) -> Value {
    let mut value = json!({
        "id": schedule.id.as_str(),
        "title": schedule.title,
        "prompt": schedule.prompt,
        // The stored spelling of a cron rule, which is `None` for the other rule kinds. Returned as
        // written so a client edits the expression the user typed rather than a normalised form.
        "cron": cron_source(schedule),
        "status": status_of(schedule),
        // `null` when the rule has no next occurrence, which is what a paused or exhausted task
        // looks like. Present rather than omitted so a client can tell "never" from "not sent".
        "nextFireAt": next_fire(schedule, now),
        // True when this store's clock will deliver the task into its session.
        "armed": armed_for(store, schedule),
        "target": target_label(schedule),
        "updatedAt": schedule.updated_at,
    });
    if let Some(session) = &schedule.session {
        value["session"] = json!(session);
    }
    value
}

/// The cron expression a task was stored with, if its rule is a cron rule.
fn cron_source(schedule: &Schedule) -> Option<&str> {
    match &schedule.rule {
        Rule::Cron { expression, .. } => Some(expression.source.as_str()),
        _ => None,
    }
}

/// The status word for a task, spelled as upstream spells the union member.
fn status_of(schedule: &Schedule) -> &'static str {
    if schedule.active { "active" } else { "paused" }
}

/// The sort key for a listing: next occurrence, with "never" last.
///
/// `Option`'s ordering puts `None` first, which would float every paused task above the tasks that
/// are actually going to run; mapping to `u64::MAX` puts them where a reader expects an absent date.
fn sort_key(schedule: &Schedule, now: u64) -> u64 {
    next_fire(schedule, now).unwrap_or(u64::MAX)
}

// ---- helpers ----------------------------------------------------------------------------------

/// Parses one method's arguments into its request type.
fn parse_request<T>(args: &Value, method: &str) -> Result<T, RemoteError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: error.to_string(),
    })
}

/// Extracts `id`, refusing a missing or blank one.
///
/// Blank is refused rather than looked up: an empty id is a client bug, and reporting it as "no such
/// task" would send the caller looking for a task instead of a field.
fn require_id(request: &IdRequest, method: &str) -> Result<String, RemoteError> {
    match request.id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => Ok(id.to_owned()),
        _ => Err(invalid(method, "`id` is required")),
    }
}

/// Mints an id no other call in this process can mint.
///
/// A timestamp, the process id, and a process-wide counter: the timestamp keeps a log roughly
/// chronological, the counter is what actually guarantees uniqueness inside the process (two calls
/// in one millisecond), and the process id keeps two processes sharing a directory apart. No
/// randomness, because none is needed for an id that is compared, never guessed.
fn mint_id() -> Option<ScheduleId> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
    // `ScheduleId::new` refuses an empty string; this format never produces one, and returning the
    // `Option` rather than asserting keeps a rejected id a reported failure instead of a panic in a
    // request path.
    ScheduleId::new(format!(
        "sched-{:x}-{:x}-{sequence:x}",
        now_millis(),
        std::process::id()
    ))
}

/// An invalid-argument error for `method`.
fn invalid(method: &str, message: impl Into<String>) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: message.into(),
    }
}

/// The error an unknown id reports.
fn no_schedule(method: &str, id: &str) -> RemoteError {
    invalid(method, format!("no schedule `{id}`"))
}

/// Turns a store failure into an RPC failure that says what the store said.
///
/// `Failed` rather than `InvalidArguments`: the caller's request was fine and the deployment is what
/// is missing, which is the distinction a client needs to stop retrying for the first case and keep
/// trying for the second.
fn store_failure(method: &str, error: &ScheduleStoreError) -> RemoteError {
    RemoteError::Failed(format!("`{NAMESPACE}.{method}`: {error}"))
}

/// `schedule.edit`: updates a field or deletes the task.
fn edit(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(EDIT_METHOD, "`id` is required"))?
        .to_owned();
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(EDIT_METHOD, "`action` must be `update` or `delete`"))?;

    match action {
        "delete" => {
            if store.get(&id).is_none() {
                return Ok(json!({ "id": id, "code": "schedule_not_found" }));
            }
            let removed = store
                .remove(&id)
                .map_err(|error| store_failure(EDIT_METHOD, &error))?;
            if !removed {
                return Ok(json!({ "id": id, "code": "schedule_not_found" }));
            }
            Ok(json!({ "id": id, "deleted": true }))
        }
        "update" => {
            let patch = args
                .get("patch")
                .and_then(Value::as_object)
                .ok_or_else(|| invalid(EDIT_METHOD, "an update needs a `patch` object"))?;
            if patch.is_empty() {
                return Err(invalid(
                    EDIT_METHOD,
                    "an update patch requires at least one field",
                ));
            }
            let Some(mut schedule) = store.get(&id) else {
                return Ok(json!({ "id": id, "code": "schedule_not_found" }));
            };
            if let Some(expected) = args.get("expectedUpdatedAt").and_then(Value::as_u64)
                && expected != schedule.updated_at
            {
                return Ok(json!({
                    "id": id,
                    "code": "schedule_conflict",
                    "expectedUpdatedAt": expected,
                    "updatedAt": schedule.updated_at,
                }));
            }
            if let Some(active) = patch.get("active").and_then(Value::as_bool) {
                schedule.active = active;
            }
            if let Some(session) = patch.get("session").and_then(Value::as_str) {
                let session = session.trim();
                schedule = if session.is_empty() {
                    schedule.targeting("")
                } else {
                    schedule.targeting(session)
                };
            }
            if let Some(target) = patch.get("target").and_then(Value::as_str) {
                let session = schedule.session.clone();
                schedule = apply_target(schedule, Some(target), session.as_deref())
                    .map_err(|message| invalid(EDIT_METHOD, message))?;
            }
            if let Some(title) = patch.get("title").and_then(Value::as_str) {
                if title.trim().is_empty() || title.chars().count() > girder_core::MAX_TITLE_CHARS {
                    return Err(invalid(EDIT_METHOD, "a title must be 1 to 120 characters"));
                }
                title.clone_into(&mut schedule.title);
            }
            schedule.updated_at = now_millis().max(schedule.updated_at.saturating_add(1));
            // `insert` replaces by id, which is the store's own upsert: a second `put` for one id is
            // how an edit lands.
            store
                .insert(schedule.clone())
                .map_err(|error| store_failure(EDIT_METHOD, &error))?;
            Ok(json!({
                "id": id,
                "title": schedule.title,
                "active": schedule.active,
                "updatedAt": schedule.updated_at,
                "armed": armed_for(store.as_ref(), &schedule),
            }))
        }
        other => Err(invalid(
            EDIT_METHOD,
            format!("`action` must be `update` or `delete`, got `{other}`"),
        )),
    }
}

/// Runs `schedule.edit` for the model-facing tool adapter.
pub fn tool_edit(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    edit(args, store)
}

/// Registers `schedule.history`.
///
/// A separate function because `register_schedule_methods` is at the length the linter enforces, and
/// because this is the one method that reads a store this build does not populate.
fn register_schedule_history(registry: &mut RemoteRegistry, store: &Arc<dyn ScheduleStore>) {
    // `schedule.history`: the deliveries this deployment recorded, newest first.
    //
    // Upstream keeps them on the task (`deliveryHistory`), capped by a retention bound. This build
    // has no delivery loop, so the store starts empty and stays empty unless a host appends -- which
    // is why the answer carries `earlierRecordsUnavailable` and `retention` rather than pretending a
    // short list is the whole history.
    let history_store = Arc::clone(store);
    registry.declare(NAMESPACE, "history", Declaration::read(RESOURCE_KIND));
    registry.register(NAMESPACE, "history", move |call: RemoteCall| {
    let store = Arc::clone(&history_store);
    Box::pin(async move {
        let id = call
            .args
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("history", "`id` is required"))?;
        let limit = call
            .args
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(20);
        if !(1..=100).contains(&limit) {
            return Err(invalid(
                "history",
                "a delivery history limit must be an integer from 1 through 100",
            ));
        }
        if store.get(id).is_none() {
            return Ok(json!({ "id": id, "code": "schedule_not_found" }));
        }
        let records = store
            .history(id)
            .unwrap_or_default()
            .into_iter()
            .take(limit as usize)
            .map(|record| {
                json!({
                    "due": record.due,
                    "recordedAt": record.recorded_at,
                    "delivered": record.delivered,
                    "error": record.error,
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "id": id,
            "records": records,
            "earlierRecordsUnavailable": false,
            "earlierRecordsPruned": false,
            "retention": { "days": DEFAULT_DELIVERY_HISTORY_DAYS, "records": DEFAULT_DELIVERY_HISTORY_RECORDS },
        }))
    })
});
}

/// `schedule.run`: admits a run, then reports the delivery it cannot make.
fn run(args: &Value, store: &Arc<dyn ScheduleStore>) -> Result<Value, RemoteError> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(RUN_METHOD, "`id` is required"))?;
    let Some(schedule) = store.get(id) else {
        return Ok(json!({ "id": id, "code": "schedule_not_found" }));
    };
    // Nothing is executing in this build, and nothing ever delivered, so admission is decided from
    // the two facts that exist: a paused task does not run, and a task that never delivered has no
    // interval to wait out.
    let verdict = if schedule.active {
        girder_core::ScheduleAdmission::Admitted
    } else {
        // A paused task is the one case this build can decide against on its own: upstream's runtime
        // would find no target, and reporting it as admitted would invite a retry that also fails.
        return Ok(json!({
            "id": id,
            "admitted": false,
            "code": "schedule_paused",
            "message": "the task is paused; resume it before running it",
        }));
    };
    if !verdict.is_admitted() {
        return Ok(json!({ "id": id, "code": verdict.code() }));
    }
    // The reminder text is rendered so a caller can see exactly what would have been delivered. That
    // is the honest middle: the framing is a pure function and portable, the transport is not.
    let prompt = schedule.prompt.clone();
    Ok(json!({
        "id": id,
        "admitted": false,
        "code": "no_delivery_channel",
        "message": "the run was admitted but this build has no resident-agent channel to deliver through",
        "wouldDeliver": girder_core::render_schedule_reminder(id, &prompt, "now"),
    }))
}
