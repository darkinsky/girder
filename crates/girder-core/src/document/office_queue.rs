//! Bounded source admission, content-addressed conversion, and caller-owned output delivery.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::office_engine::EngineError;

/// Default simultaneous conversions.
pub const DEFAULT_MAX_CONCURRENT: usize = 2;
/// Default queued jobs.
pub const DEFAULT_MAX_QUEUED: usize = 8;
/// Default outstanding readers.
pub const DEFAULT_MAX_READERS: usize = 32;
/// Default reserved source bytes.
pub const DEFAULT_MAX_SOURCE_BYTES: u64 = 104_857_600;
/// Default background conversions.
pub const DEFAULT_MAX_BACKGROUND: usize = 1;
/// Default retained outputs.
pub const DEFAULT_MAX_CACHED_ENTRIES: usize = 8;
/// Default retained output bytes.
pub const DEFAULT_MAX_CACHED_BYTES: u64 = 134_217_728;
/// Default source-version aliases.
pub const DEFAULT_MAX_SOURCE_ENTRIES: usize = 64;

/// Foreground previews precede speculative background work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    /// Open preview or explicit tool call.
    Foreground,
    /// Speculative conversion.
    Background,
}

/// Cached conversion payload.
#[derive(Clone, Debug)]
pub struct CachedOutput {
    /// PDF, file, or image bytes plus metadata JSON.
    pub payload: Vec<u8>,
    /// Extra fields such as missingFonts.
    pub meta: serde_json::Value,
}

type ConvertFn = Arc<
    dyn Fn(&[u8], &serde_json::Value, &CancellationToken) -> Result<CachedOutput, EngineError>
        + Send
        + Sync,
>;

type ReadFn = Box<dyn FnOnce() -> Result<(Vec<u8>, String), EngineError> + Send>;

struct CacheEntry {
    output: CachedOutput,
    bytes: u64,
}

struct Waiter {
    result: Mutex<Option<Result<CachedOutput, EngineError>>>,
    ready: Condvar,
    priority: Priority,
}

struct Job {
    id: u64,
    alias: String,
    aliases: Mutex<Vec<String>>,
    extension: String,
    version: String,
    priority: Mutex<Priority>,
    waiters: Mutex<Vec<Arc<Waiter>>>,
    cancel: CancellationToken,
    source_bytes: Option<u64>,
    request: serde_json::Value,
    read: Mutex<Option<ReadFn>>,
    digest: Mutex<Option<String>>,
    joined: AtomicBool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobPlace {
    Queued,
    Running,
}

struct State {
    ready: HashMap<String, CacheEntry>,
    ready_order: VecDeque<String>,
    aliases: HashMap<String, String>,
    alias_order: VecDeque<String>,
    sources: HashMap<String, Arc<Job>>,
    digests: HashMap<String, Arc<Job>>,
    queue: VecDeque<Arc<Job>>,
    running_jobs: HashMap<u64, Arc<Job>>,
    next_job: u64,
    running: usize,
    background: usize,
    readers: usize,
    cached_bytes: u64,
    source_bytes: u64,
    disposed: bool,
}

/// Queue configuration.
#[derive(Clone, Debug)]
pub struct QueueConfig {
    /// Maximum simultaneous conversions.
    pub max_concurrent: usize,
    /// Maximum queued jobs.
    pub max_queued: usize,
    /// Maximum outstanding readers.
    pub max_readers: usize,
    /// Maximum reserved source bytes.
    pub max_source_bytes: u64,
    /// Maximum background conversions.
    pub max_background: usize,
    /// Maximum retained outputs.
    pub max_cached_entries: usize,
    /// Maximum retained output bytes.
    pub max_cached_bytes: u64,
    /// Maximum source-version aliases.
    pub max_source_entries: usize,
    /// Maximum authorized source bytes.
    pub max_input_bytes: u64,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            max_queued: DEFAULT_MAX_QUEUED,
            max_readers: DEFAULT_MAX_READERS,
            max_source_bytes: DEFAULT_MAX_SOURCE_BYTES,
            max_background: DEFAULT_MAX_BACKGROUND,
            max_cached_entries: DEFAULT_MAX_CACHED_ENTRIES,
            max_cached_bytes: DEFAULT_MAX_CACHED_BYTES,
            max_source_entries: DEFAULT_MAX_SOURCE_ENTRIES,
            max_input_bytes: super::office_engine::DEFAULT_MAX_INPUT_BYTES,
        }
    }
}

/// One converter generation owns every queued source, conversion, and retained output.
pub struct ConversionQueue {
    generation: String,
    config: QueueConfig,
    convert: ConvertFn,
    state: Mutex<State>,
    wake: Condvar,
}

impl ConversionQueue {
    /// Builds a queue for `generation`.
    #[must_use]
    pub fn new(generation: String, config: QueueConfig, convert: ConvertFn) -> Arc<Self> {
        Arc::new(Self {
            generation,
            config,
            convert,
            state: Mutex::new(State {
                ready: HashMap::new(),
                ready_order: VecDeque::new(),
                aliases: HashMap::new(),
                alias_order: VecDeque::new(),
                sources: HashMap::new(),
                digests: HashMap::new(),
                queue: VecDeque::new(),
                running_jobs: HashMap::new(),
                next_job: 1,
                running: 0,
                background: 0,
                readers: 0,
                cached_bytes: 0,
                source_bytes: 0,
                disposed: false,
            }),
            wake: Condvar::new(),
        })
    }

    /// Current generation; cache keys include it so a replacement cannot reuse stale output.
    #[must_use]
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// Looks up a completed alias without reading source bytes.
    #[must_use]
    pub fn cached_alias(&self, alias: &str) -> Option<CachedOutput> {
        let mut state = self.lock();
        let key = state.aliases.get(alias)?.clone();
        let entry = state.ready.get(&key)?;
        let output = entry.output.clone();
        touch_ready(&mut state, &key);
        touch_alias(&mut state, alias);
        Some(output)
    }

    /// Admits metadata, then runs `read` only after the job drains.
    ///
    /// # Errors
    ///
    /// `busy`, `unavailable`, `input-too-large`, conversion failures, or cancellation.
    pub fn convert<R>(
        self: &Arc<Self>,
        alias: &str,
        extension: &str,
        version: &str,
        operation: &serde_json::Value,
        priority: Priority,
        source_bytes: Option<u64>,
        cancel: &CancellationToken,
        read: R,
    ) -> Result<CachedOutput, EngineError>
    where
        R: FnOnce() -> Result<(Vec<u8>, String), EngineError> + Send + 'static,
    {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        {
            let state = self.lock();
            if state.disposed {
                return Err(unavailable());
            }
        }
        if source_bytes.is_some_and(|bytes| bytes > self.config.max_input_bytes) {
            return Err(EngineError {
                code: "input-too-large",
                message: "The Office source exceeds maxInputBytes.".to_owned(),
            });
        }
        if let Some(cached) = self.cached_alias(alias) {
            return Ok(cached);
        }
        self.admit(
            alias,
            extension,
            version,
            priority,
            source_bytes,
            operation.clone(),
            cancel,
            Box::new(read),
        )
    }

    /// Cancels every reader and waits until running conversions finish.
    pub fn dispose(&self) {
        {
            let mut state = self.lock();
            state.disposed = true;
            let queued: Vec<Arc<Job>> = state.queue.drain(..).collect();
            for job in queued {
                fail_job_locked(&mut state, &job, unavailable());
            }
            let running: Vec<Arc<Job>> = state.running_jobs.values().cloned().collect();
            for job in running {
                fail_job_locked(&mut state, &job, unavailable());
            }
            state.ready.clear();
            state.aliases.clear();
            state.digests.clear();
            state.cached_bytes = 0;
        }
        self.wake.notify_all();
        let mut state = self.lock();
        while state.running > 0 {
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn admit(
        self: &Arc<Self>,
        alias: &str,
        extension: &str,
        version: &str,
        priority: Priority,
        source_bytes: Option<u64>,
        request: serde_json::Value,
        cancel: &CancellationToken,
        read: ReadFn,
    ) -> Result<CachedOutput, EngineError> {
        let waiter = Arc::new(Waiter {
            result: Mutex::new(None),
            ready: Condvar::new(),
            priority,
        });
        {
            let mut state = self.lock();
            if state.disposed {
                return Err(unavailable());
            }
            let reader_limit = if priority == Priority::Background {
                self.config.max_readers.saturating_sub(1)
            } else {
                self.config.max_readers
            };
            if state.readers >= reader_limit {
                return Err(busy());
            }
            if priority == Priority::Background && self.config.max_background == 0 {
                return Err(busy());
            }
            if let Some(job) = state.sources.get(alias).cloned() {
                if priority == Priority::Foreground {
                    *job.priority
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Priority::Foreground;
                }
                job.waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Arc::clone(&waiter));
                state.readers += 1;
            } else {
                if state.queue.len() >= self.config.max_queued {
                    if priority == Priority::Foreground {
                        if let Some(index) = state.queue.iter().position(|job| {
                            *job.priority
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                == Priority::Background
                        }) {
                            if let Some(evicted) = state.queue.remove(index) {
                                fail_job_locked(&mut state, &evicted, busy());
                            }
                        } else {
                            return Err(busy());
                        }
                    } else {
                        return Err(busy());
                    }
                }
                let id = state.next_job;
                state.next_job += 1;
                let job = Arc::new(Job {
                    id,
                    alias: alias.to_owned(),
                    aliases: Mutex::new(vec![alias.to_owned()]),
                    extension: extension.to_owned(),
                    version: version.to_owned(),
                    priority: Mutex::new(priority),
                    waiters: Mutex::new(vec![Arc::clone(&waiter)]),
                    cancel: CancellationToken::new(),
                    source_bytes,
                    request,
                    read: Mutex::new(Some(read)),
                    digest: Mutex::new(None),
                    joined: AtomicBool::new(false),
                });
                state.sources.insert(alias.to_owned(), Arc::clone(&job));
                state.queue.push_back(job);
                state.readers += 1;
            }
        }
        self.drain();
        loop {
            if cancel.is_cancelled() {
                self.cancel_waiter(&waiter);
                return Err(cancelled());
            }
            let guard = waiter
                .result
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some() {
                drop(guard);
                break;
            }
            let _ = waiter
                .ready
                .wait_timeout(guard, std::time::Duration::from_millis(20))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let mut slot = waiter
            .result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        slot.take().unwrap_or_else(|| Err(cancelled()))
    }

    fn drain(self: &Arc<Self>) {
        loop {
            let job = {
                let mut state = self.lock();
                if state.disposed || state.running >= self.config.max_concurrent {
                    return;
                }
                let foreground_waiting = state.queue.iter().any(|job| {
                    *job.priority
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        == Priority::Foreground
                });
                let index = state.queue.iter().position(|job| {
                    let reserved = reservation(job.source_bytes, self.config.max_input_bytes);
                    let priority = *job
                        .priority
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.source_bytes + reserved <= self.config.max_source_bytes
                        && (!foreground_waiting || priority == Priority::Foreground)
                        && (priority == Priority::Foreground
                            || state.background
                                < self
                                    .config
                                    .max_background
                                    .min(self.config.max_concurrent.saturating_sub(1).max(1)))
                });
                let Some(index) = index else {
                    return;
                };
                let job = state.queue.remove(index).expect("queued job");
                let reserved = reservation(job.source_bytes, self.config.max_input_bytes);
                let priority = *job
                    .priority
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.running += 1;
                state.source_bytes += reserved;
                if priority == Priority::Background {
                    state.background += 1;
                }
                state.running_jobs.insert(job.id, Arc::clone(&job));
                job
            };
            let convert = Arc::clone(&self.convert);
            let queue = Arc::clone(self);
            let generation = self.generation.clone();
            std::thread::spawn(move || {
                let reserved = reservation(job.source_bytes, queue.config.max_input_bytes);
                let result = execute_job(&queue, &job, &generation, reserved, convert.as_ref());
                queue.finish_job(job, result);
            });
        }
    }

    fn finish_job(self: &Arc<Self>, job: Arc<Job>, result: Result<CachedOutput, EngineError>) {
        let waiters;
        {
            let mut state = self.lock();
            state.running = state.running.saturating_sub(1);
            let reserved = reservation(job.source_bytes, self.config.max_input_bytes);
            state.source_bytes = state.source_bytes.saturating_sub(reserved);
            let priority = *job
                .priority
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if priority == Priority::Background {
                state.background = state.background.saturating_sub(1);
            }
            state.running_jobs.remove(&job.id);
            if job.joined.load(Ordering::SeqCst) {
                waiters = Vec::new();
            } else {
                forget_job_sources(&mut state, &job);
                waiters = job
                    .waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain(..)
                    .collect::<Vec<_>>();
                state.readers = state.readers.saturating_sub(waiters.len());
                if let Some(key) = job
                    .digest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone()
                {
                    if state
                        .digests
                        .get(&key)
                        .is_some_and(|owner| owner.id == job.id)
                    {
                        state.digests.remove(&key);
                    }
                    if let Ok(output) = &result {
                        retain(
                            &mut state,
                            &key,
                            output.clone(),
                            self.config.max_cached_entries,
                            self.config.max_cached_bytes,
                        );
                        for alias in job_aliases(&job) {
                            remember_alias(
                                &mut state,
                                &alias,
                                &key,
                                self.config.max_source_entries,
                            );
                        }
                    }
                }
            }
        }
        for waiter in waiters {
            finish_waiter(&waiter, result.clone());
        }
        self.drain();
        self.wake.notify_all();
    }

    fn cancel_waiter(self: &Arc<Self>, waiter: &Arc<Waiter>) {
        let mut state = self.lock();
        let mut target: Option<(Arc<Job>, JobPlace)> = None;
        for job in &state.queue {
            let waiters = job
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if waiters
                .iter()
                .any(|candidate| Arc::ptr_eq(candidate, waiter))
            {
                target = Some((Arc::clone(job), JobPlace::Queued));
                break;
            }
        }
        if target.is_none() {
            for job in state.running_jobs.values() {
                let waiters = job
                    .waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if waiters
                    .iter()
                    .any(|candidate| Arc::ptr_eq(candidate, waiter))
                {
                    target = Some((Arc::clone(job), JobPlace::Running));
                    break;
                }
            }
        }
        if let Some((job, place)) = target {
            {
                let mut waiters = job
                    .waiters
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                waiters.retain(|candidate| !Arc::ptr_eq(candidate, waiter));
                if place == JobPlace::Queued {
                    let foreground = waiters
                        .iter()
                        .any(|remaining| remaining.priority == Priority::Foreground);
                    *job.priority
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = if foreground {
                        Priority::Foreground
                    } else {
                        Priority::Background
                    };
                }
                if waiters.is_empty() {
                    job.cancel.cancel();
                    if place == JobPlace::Queued {
                        state.queue.retain(|queued| queued.id != job.id);
                        forget_job_sources(&mut state, &job);
                    }
                }
            }
            state.readers = state.readers.saturating_sub(1);
        }
        drop(state);
        finish_waiter(waiter, Err(cancelled()));
        self.drain();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn execute_job(
    queue: &ConversionQueue,
    job: &Arc<Job>,
    generation: &str,
    reserved: u64,
    convert: &(
         dyn Fn(&[u8], &serde_json::Value, &CancellationToken) -> Result<CachedOutput, EngineError>
             + Send
             + Sync
     ),
) -> Result<CachedOutput, EngineError> {
    if job.cancel.is_cancelled() {
        return Err(cancelled());
    }
    let read = job
        .read
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let Some(read) = read else {
        return Err(cancelled());
    };
    let (bytes, version) = read()?;
    if job.cancel.is_cancelled() {
        return Err(cancelled());
    }
    if version != job.version {
        return Err(EngineError {
            code: "source-changed",
            message: "The source changed while waiting for conversion.".to_owned(),
        });
    }
    if bytes.len() as u64 > reserved {
        return Err(EngineError {
            code: "input-too-large",
            message: "The source exceeds its reserved read capacity.".to_owned(),
        });
    }
    let key = content_key(generation, &job.extension, &job.request, &bytes);
    *job.digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(key.clone());
    if let Some(cached) = queue.cached_key(&key) {
        return Ok(cached);
    }
    if queue.join_or_claim_digest(job, &key) {
        job.joined.store(true, Ordering::SeqCst);
        return Ok(CachedOutput {
            payload: Vec::new(),
            meta: serde_json::Value::Null,
        });
    }
    if let Some(cached) = queue.cached_key(&key) {
        return Ok(cached);
    }
    convert(&bytes, &job.request, &job.cancel)
}

impl ConversionQueue {
    fn cached_key(&self, key: &str) -> Option<CachedOutput> {
        let mut state = self.lock();
        let entry = state.ready.get(key)?;
        let output = entry.output.clone();
        touch_ready(&mut state, key);
        Some(output)
    }

    /// Joins `job` onto an in-flight conversion of the same digest, or claims the digest.
    fn join_or_claim_digest(&self, job: &Arc<Job>, key: &str) -> bool {
        let mut state = self.lock();
        if let Some(existing) = state.digests.get(key).cloned()
            && existing.id != job.id
            && !existing.cancel.is_cancelled()
        {
            if *job
                .priority
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                == Priority::Foreground
            {
                *existing
                    .priority
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Priority::Foreground;
            }
            let incoming = job
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect::<Vec<_>>();
            existing
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(incoming);
            let aliases = job
                .aliases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain(..)
                .collect::<Vec<_>>();
            for alias in &aliases {
                state.sources.insert(alias.clone(), Arc::clone(&existing));
            }
            existing
                .aliases
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(aliases);
            return true;
        }
        state.digests.insert(key.to_owned(), Arc::clone(job));
        false
    }
}

fn fail_job_locked(state: &mut State, job: &Arc<Job>, error: EngineError) {
    job.cancel.cancel();
    forget_job_sources(state, job);
    if let Some(key) = job
        .digest
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        && state
            .digests
            .get(&key)
            .is_some_and(|owner| owner.id == job.id)
    {
        state.digests.remove(&key);
    }
    let waiters = job
        .waiters
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain(..)
        .collect::<Vec<_>>();
    state.readers = state.readers.saturating_sub(waiters.len());
    for waiter in waiters {
        finish_waiter(&waiter, Err(error.clone()));
    }
}

fn finish_waiter(waiter: &Waiter, result: Result<CachedOutput, EngineError>) {
    let mut slot = waiter
        .result
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_none() {
        *slot = Some(result);
        waiter.ready.notify_all();
    }
}

fn retain(state: &mut State, key: &str, output: CachedOutput, max_entries: usize, max_bytes: u64) {
    let bytes = output.payload.len() as u64;
    if bytes > max_bytes {
        return;
    }
    while state.ready.len() >= max_entries || state.cached_bytes + bytes > max_bytes {
        let Some(oldest) = state.ready_order.front().cloned() else {
            break;
        };
        state.ready_order.retain(|candidate| candidate != &oldest);
        if let Some(entry) = state.ready.remove(&oldest) {
            state.cached_bytes = state.cached_bytes.saturating_sub(entry.bytes);
        }
        state.aliases.retain(|_, digest| digest != &oldest);
        state
            .alias_order
            .retain(|alias| state.aliases.contains_key(alias));
    }
    state.cached_bytes += bytes;
    if state
        .ready
        .insert(key.to_owned(), CacheEntry { output, bytes })
        .is_none()
    {
        state.ready_order.push_back(key.to_owned());
    } else {
        touch_ready(state, key);
    }
}

fn remember_alias(state: &mut State, alias: &str, key: &str, max_entries: usize) {
    state.aliases.insert(alias.to_owned(), key.to_owned());
    touch_alias(state, alias);
    while state.aliases.len() > max_entries {
        if let Some(oldest) = state.alias_order.pop_front() {
            state.aliases.remove(&oldest);
        } else {
            break;
        }
    }
}

fn touch_ready(state: &mut State, key: &str) {
    state.ready_order.retain(|candidate| candidate != key);
    if state.ready.contains_key(key) {
        state.ready_order.push_back(key.to_owned());
    }
}

fn touch_alias(state: &mut State, alias: &str) {
    state.alias_order.retain(|candidate| candidate != alias);
    if state.aliases.contains_key(alias) {
        state.alias_order.push_back(alias.to_owned());
    }
}

fn job_aliases(job: &Job) -> Vec<String> {
    let aliases = job
        .aliases
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if aliases.is_empty() {
        vec![job.alias.clone()]
    } else {
        aliases
    }
}

fn forget_job_sources(state: &mut State, job: &Job) {
    for alias in job_aliases(job) {
        if state
            .sources
            .get(&alias)
            .is_some_and(|owner| owner.id == job.id)
        {
            state.sources.remove(&alias);
        }
    }
}

fn reservation(bytes: Option<u64>, max_input_bytes: u64) -> u64 {
    bytes.unwrap_or(max_input_bytes).max(1)
}

fn content_key(
    generation: &str,
    extension: &str,
    operation: &serde_json::Value,
    bytes: &[u8],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(extension.as_bytes());
    hasher.update([0]);
    hasher.update(operation.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(bytes);
    format!("{generation}:{}", hex::encode(hasher.finalize()))
}

/// Alias used before the source is read: session, path, version, extension, operation.
#[must_use]
pub fn source_alias(
    scope: &str,
    path: &str,
    version: &str,
    extension: &str,
    operation: &serde_json::Value,
) -> String {
    serde_json::json!([scope, path, version, extension, operation]).to_string()
}

fn busy() -> EngineError {
    EngineError {
        code: "busy",
        message: "The document converter has reached its admission limit.".to_owned(),
    }
}

fn unavailable() -> EngineError {
    EngineError {
        code: "unavailable",
        message: "The document converter is unavailable.".to_owned(),
    }
}

fn cancelled() -> EngineError {
    EngineError {
        code: "failed",
        message: "Office conversion cancelled".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn pdf_output() -> CachedOutput {
        CachedOutput {
            payload: b"%PDF-1.4\n%%EOF\n".to_vec(),
            meta: json!({ "missingFonts": [] }),
        }
    }

    #[test]
    fn cache_is_invalidated_by_generation_in_the_key() {
        let hits = Arc::new(AtomicUsize::new(0));
        let convert_hits = Arc::clone(&hits);
        let queue = ConversionQueue::new(
            "gen-a".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, _cancel| {
                convert_hits.fetch_add(1, Ordering::SeqCst);
                Ok(pdf_output())
            }),
        );
        let cancel = CancellationToken::new();
        let alias = source_alias("s", "/tmp/a.docx", "1:1", "docx", &json!({"kind":"pdf"}));
        let first = queue
            .convert(
                &alias,
                "docx",
                "1:1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || Ok((b"abc".to_vec(), "1:1".to_owned())),
            )
            .expect("first");
        let second = queue
            .convert(
                &alias,
                "docx",
                "1:1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || panic!("cache hit must not reread"),
            )
            .expect("cached");
        assert_eq!(first.payload, second.payload);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(queue.generation(), "gen-a");
    }

    #[test]
    fn a_new_generation_misses_the_previous_cache() {
        let hits = Arc::new(AtomicUsize::new(0));
        let convert = {
            let hits = Arc::clone(&hits);
            Arc::new(
                move |_bytes: &[u8], _request: &serde_json::Value, _cancel: &CancellationToken| {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Ok(pdf_output())
                },
            ) as ConvertFn
        };
        let first = ConversionQueue::new(
            "gen-a".to_owned(),
            QueueConfig::default(),
            Arc::clone(&convert),
        );
        let cancel = CancellationToken::new();
        let alias = source_alias("s", "/tmp/a.docx", "1:1", "docx", &json!({"kind":"pdf"}));
        first
            .convert(
                &alias,
                "docx",
                "1:1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || Ok((b"abc".to_vec(), "1:1".to_owned())),
            )
            .expect("first");
        let second = ConversionQueue::new("gen-b".to_owned(), QueueConfig::default(), convert);
        second
            .convert(
                &alias,
                "docx",
                "1:1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || Ok((b"abc".to_vec(), "1:1".to_owned())),
            )
            .expect("second generation");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_full_queue_reports_busy_before_reading_source() {
        let started = Arc::new(AtomicUsize::new(0));
        let convert_started = Arc::clone(&started);
        let queue = ConversionQueue::new(
            "gen-b".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                max_queued: 1,
                max_readers: 2,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, cancel| {
                convert_started.fetch_add(1, Ordering::SeqCst);
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(pdf_output())
            }),
        );
        let cancel = CancellationToken::new();
        let worker_queue = Arc::clone(&queue);
        let worker_cancel = cancel.clone();
        let worker = std::thread::spawn(move || {
            let _ = worker_queue.convert(
                "alias-1",
                "docx",
                "v",
                &json!({"kind":"pdf","n":1}),
                Priority::Foreground,
                Some(1),
                &worker_cancel,
                || Ok((b"a".to_vec(), "v".to_owned())),
            );
        });
        wait_until(|| started.load(Ordering::SeqCst) >= 1);
        let queued_queue = Arc::clone(&queue);
        let queued_cancel = cancel.clone();
        let queued_read = Arc::new(AtomicBool::new(false));
        let queued_flag = Arc::clone(&queued_read);
        let queued = std::thread::spawn(move || {
            queued_queue.convert(
                "alias-2",
                "docx",
                "v",
                &json!({"kind":"pdf","n":2}),
                Priority::Foreground,
                Some(1),
                &queued_cancel,
                move || {
                    queued_flag.store(true, Ordering::SeqCst);
                    Ok((b"b".to_vec(), "v".to_owned()))
                },
            )
        });
        wait_until(|| {
            let state = queue.lock();
            state.queue.len() == 1
        });
        let busy_read = Arc::new(AtomicBool::new(false));
        let busy_flag = Arc::clone(&busy_read);
        let busy = queue.convert(
            "alias-3",
            "docx",
            "v",
            &json!({"kind":"pdf","n":3}),
            Priority::Foreground,
            Some(1),
            &cancel,
            move || {
                busy_flag.store(true, Ordering::SeqCst);
                Ok((b"c".to_vec(), "v".to_owned()))
            },
        );
        let queued_loaded_while_busy = queued_read.load(Ordering::SeqCst);
        cancel.cancel();
        let _ = worker.join();
        let _ = queued.join();
        assert_eq!(busy.expect_err("busy").code, "busy");
        assert!(
            !busy_read.load(Ordering::SeqCst),
            "busy must not load source bytes"
        );
        assert!(
            !queued_loaded_while_busy,
            "queued job must not load source while another conversion holds the only slot"
        );
    }

    #[test]
    fn last_reader_cancel_aborts_a_running_job() {
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let convert_flag = Arc::clone(&saw_cancel);
        let started = Arc::new(AtomicBool::new(false));
        let convert_started = Arc::clone(&started);
        let queue = ConversionQueue::new(
            "gen-c".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, cancel| {
                convert_started.store(true, Ordering::SeqCst);
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                convert_flag.store(true, Ordering::SeqCst);
                Err(cancelled())
            }),
        );
        let cancel = CancellationToken::new();
        let worker_queue = Arc::clone(&queue);
        let worker_cancel = cancel.clone();
        let worker = std::thread::spawn(move || {
            worker_queue.convert(
                "alias-run",
                "docx",
                "v",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(1),
                &worker_cancel,
                || Ok((b"a".to_vec(), "v".to_owned())),
            )
        });
        wait_until(|| started.load(Ordering::SeqCst));
        cancel.cancel();
        let result = worker.join().expect("join");
        wait_until(|| saw_cancel.load(Ordering::SeqCst));
        assert_eq!(result.expect_err("cancelled").code, "failed");
        assert!(saw_cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn last_reader_cancel_drops_a_queued_job_without_reading() {
        let started = Arc::new(AtomicBool::new(false));
        let convert_started = Arc::clone(&started);
        let queue = ConversionQueue::new(
            "gen-d".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                max_queued: 2,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, cancel| {
                convert_started.store(true, Ordering::SeqCst);
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(cancelled())
            }),
        );
        let running_cancel = CancellationToken::new();
        let worker_queue = Arc::clone(&queue);
        let worker_token = running_cancel.clone();
        let worker = std::thread::spawn(move || {
            let _ = worker_queue.convert(
                "alias-run",
                "docx",
                "v",
                &json!({"kind":"pdf","n":1}),
                Priority::Foreground,
                Some(1),
                &worker_token,
                || Ok((b"a".to_vec(), "v".to_owned())),
            );
        });
        wait_until(|| started.load(Ordering::SeqCst));
        let queued_cancel = CancellationToken::new();
        let queued_queue = Arc::clone(&queue);
        let queued_token = queued_cancel.clone();
        let queued_read = Arc::new(AtomicBool::new(false));
        let queued_flag = Arc::clone(&queued_read);
        let queued = std::thread::spawn(move || {
            queued_queue.convert(
                "alias-queued",
                "docx",
                "v",
                &json!({"kind":"pdf","n":2}),
                Priority::Foreground,
                Some(1),
                &queued_token,
                move || {
                    queued_flag.store(true, Ordering::SeqCst);
                    Ok((b"b".to_vec(), "v".to_owned()))
                },
            )
        });
        wait_until(|| queue.lock().queue.len() == 1);
        queued_cancel.cancel();
        let queued_result = queued.join().expect("join");
        running_cancel.cancel();
        let _ = worker.join();
        assert_eq!(queued_result.expect_err("cancelled").code, "failed");
        assert!(!queued_read.load(Ordering::SeqCst));
    }

    #[test]
    fn dispose_cancels_readers_and_waits_for_running_work() {
        let started = Arc::new(AtomicBool::new(false));
        let convert_started = Arc::clone(&started);
        let finished = Arc::new(AtomicBool::new(false));
        let convert_finished = Arc::clone(&finished);
        let queue = ConversionQueue::new(
            "gen-e".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, cancel| {
                convert_started.store(true, Ordering::SeqCst);
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                convert_finished.store(true, Ordering::SeqCst);
                Err(cancelled())
            }),
        );
        let cancel = CancellationToken::new();
        let worker_queue = Arc::clone(&queue);
        let worker = std::thread::spawn(move || {
            worker_queue.convert(
                "alias-dispose",
                "docx",
                "v",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(1),
                &cancel,
                || Ok((b"a".to_vec(), "v".to_owned())),
            )
        });
        wait_until(|| started.load(Ordering::SeqCst));
        queue.dispose();
        assert!(finished.load(Ordering::SeqCst));
        let result = worker.join().expect("join");
        assert_eq!(result.expect_err("disposed").code, "unavailable");
    }

    #[test]
    fn source_changed_after_admission_is_refused() {
        let queue = ConversionQueue::new(
            "gen-f".to_owned(),
            QueueConfig::default(),
            Arc::new(|_bytes, _request, _cancel| Ok(pdf_output())),
        );
        let cancel = CancellationToken::new();
        let error = queue
            .convert(
                "alias-changed",
                "docx",
                "1:1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || Ok((b"abc".to_vec(), "2:2".to_owned())),
            )
            .expect_err("changed");
        assert_eq!(error.code, "source-changed");
    }

    #[test]
    fn foreground_evicts_background_when_the_queue_is_full() {
        let started = Arc::new(AtomicUsize::new(0));
        let convert_started = Arc::clone(&started);
        let queue = ConversionQueue::new(
            "gen-g".to_owned(),
            QueueConfig {
                max_concurrent: 1,
                max_queued: 1,
                max_readers: 8,
                max_background: 1,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, cancel| {
                convert_started.fetch_add(1, Ordering::SeqCst);
                while !cancel.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(cancelled())
            }),
        );
        let cancel = CancellationToken::new();
        let worker_queue = Arc::clone(&queue);
        let worker_cancel = cancel.clone();
        let worker = std::thread::spawn(move || {
            let _ = worker_queue.convert(
                "alias-run",
                "docx",
                "v",
                &json!({"kind":"pdf","n":1}),
                Priority::Foreground,
                Some(1),
                &worker_cancel,
                || Ok((b"a".to_vec(), "v".to_owned())),
            );
        });
        wait_until(|| started.load(Ordering::SeqCst) >= 1);
        let background_queue = Arc::clone(&queue);
        let background_cancel = cancel.clone();
        let background = std::thread::spawn(move || {
            background_queue.convert(
                "alias-bg",
                "docx",
                "v",
                &json!({"kind":"pdf","n":2}),
                Priority::Background,
                Some(1),
                &background_cancel,
                || Ok((b"b".to_vec(), "v".to_owned())),
            )
        });
        wait_until(|| queue.lock().queue.len() == 1);
        let foreground_queue = Arc::clone(&queue);
        let foreground_cancel = cancel.clone();
        let foreground = std::thread::spawn(move || {
            foreground_queue.convert(
                "alias-fg",
                "docx",
                "v",
                &json!({"kind":"pdf","n":3}),
                Priority::Foreground,
                Some(1),
                &foreground_cancel,
                || Ok((b"c".to_vec(), "v".to_owned())),
            )
        });
        wait_until(|| {
            background.is_finished() || queue.lock().queue.iter().any(|job| job.alias == "alias-fg")
        });
        cancel.cancel();
        let _ = worker.join();
        let background_result = background.join().expect("join");
        let _ = foreground.join();
        assert_eq!(background_result.expect_err("evicted").code, "busy");
    }

    #[test]
    fn shares_in_flight_content_across_distinct_source_paths() {
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let convert_started = Arc::clone(&started);
        let convert_release = Arc::clone(&release);
        let hits = Arc::new(AtomicUsize::new(0));
        let convert_hits = Arc::clone(&hits);
        let queue = ConversionQueue::new(
            "gen-digest".to_owned(),
            QueueConfig {
                max_concurrent: 2,
                ..QueueConfig::default()
            },
            Arc::new(move |_bytes, _request, _cancel| {
                convert_hits.fetch_add(1, Ordering::SeqCst);
                convert_started.store(true, Ordering::SeqCst);
                while !convert_release.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Ok(pdf_output())
            }),
        );
        let cancel = CancellationToken::new();
        let first_queue = Arc::clone(&queue);
        let first_cancel = cancel.clone();
        let first = std::thread::spawn(move || {
            first_queue.convert(
                "alias-a",
                "docx",
                "v1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &first_cancel,
                || Ok((b"abc".to_vec(), "v1".to_owned())),
            )
        });
        wait_until(|| started.load(Ordering::SeqCst));
        let second_read = Arc::new(AtomicBool::new(false));
        let second_flag = Arc::clone(&second_read);
        let second_queue = Arc::clone(&queue);
        let second_cancel = cancel.clone();
        let second = std::thread::spawn(move || {
            second_queue.convert(
                "alias-b",
                "docx",
                "v1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &second_cancel,
                move || {
                    second_flag.store(true, Ordering::SeqCst);
                    Ok((b"abc".to_vec(), "v1".to_owned()))
                },
            )
        });
        wait_until(|| second_read.load(Ordering::SeqCst));
        wait_until(|| hits.load(Ordering::SeqCst) == 1 && second_read.load(Ordering::SeqCst));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        release.store(true, Ordering::SeqCst);
        let first_out = first.join().expect("first").expect("first output");
        let second_out = second.join().expect("second").expect("second output");
        assert_eq!(first_out.payload, second_out.payload);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        let cached = queue
            .convert(
                "alias-b",
                "docx",
                "v1",
                &json!({"kind":"pdf"}),
                Priority::Foreground,
                Some(3),
                &cancel,
                || panic!("joined alias must hit the retained digest"),
            )
            .expect("cached alias");
        assert_eq!(cached.payload, first_out.payload);
    }

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let started = std::time::Instant::now();
        while !ready() {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "timed out waiting for queue state"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}
