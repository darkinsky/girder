//! Retained PTC worker pool and per-session / global quotas.
//!
//! Each pooled worker is a warm Node process kept between `run_code` calls. When the pool is
//! exhausted or a session exceeds its quota, the caller gets a stable refuse code instead of
//! silently spawning unbounded processes.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Why a pool checkout was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolError {
    /// Global live workers already at [`PoolConfig::max_workers`].
    GlobalQuota,
    /// This session already holds [`PoolConfig::max_per_session`] workers.
    SessionQuota {
        /// Session id.
        session: String,
    },
    /// Pool closed.
    Closed,
}

impl std::fmt::Display for PoolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GlobalQuota => write!(f, "ptc/global-quota"),
            Self::SessionQuota { session } => write!(f, "ptc/session-quota:{session}"),
            Self::Closed => write!(f, "ptc/pool-closed"),
        }
    }
}

impl std::error::Error for PoolError {}

/// Pool sizing and idle policy.
#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Maximum concurrent workers process-wide.
    pub max_workers: usize,
    /// Maximum workers checked out by one session.
    pub max_per_session: usize,
    /// Idle workers older than this are dropped on the next checkout/return.
    pub idle_ttl: Duration,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_workers: 8,
            max_per_session: 2,
            idle_ttl: Duration::from_secs(60),
        }
    }
}

/// One idle worker slot (process handle is opaque so tests need no Node).
#[derive(Debug)]
struct IdleWorker {
    id: u64,
    idle_since: Instant,
}

/// Checked-out worker the caller returns or drops (drop returns it to the pool).
#[derive(Debug)]
pub struct PooledWorker {
    id: u64,
    session: String,
    pool: Arc<Mutex<PoolState>>,
    returned: bool,
}

impl PooledWorker {
    /// Stable id for logs.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Session that checked this worker out.
    #[must_use]
    pub fn session(&self) -> &str {
        &self.session
    }

    /// Returns the worker to the idle list (or drops it if the pool is closed).
    pub fn release(mut self) {
        self.return_inner();
    }

    fn return_inner(&mut self) {
        if self.returned {
            return;
        }
        self.returned = true;
        let mut state = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            state.live = state.live.saturating_sub(1);
            *state.per_session.entry(self.session.clone()).or_insert(0) = state
                .per_session
                .get(&self.session)
                .copied()
                .unwrap_or(0)
                .saturating_sub(1);
            return;
        }
        state.idle.push_back(IdleWorker {
            id: self.id,
            idle_since: Instant::now(),
        });
        *state.per_session.entry(self.session.clone()).or_insert(0) = state
            .per_session
            .get(&self.session)
            .copied()
            .unwrap_or(0)
            .saturating_sub(1);
    }
}

impl Drop for PooledWorker {
    fn drop(&mut self) {
        self.return_inner();
    }
}

#[derive(Debug)]
struct PoolState {
    config: PoolConfig,
    next_id: u64,
    live: usize,
    idle: VecDeque<IdleWorker>,
    per_session: HashMap<String, usize>,
    closed: bool,
}

/// Process-wide PTC worker pool.
#[derive(Clone, Debug)]
pub struct WorkerPool {
    state: Arc<Mutex<PoolState>>,
}

impl WorkerPool {
    /// Builds a pool with `config`.
    #[must_use]
    pub fn new(config: PoolConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(PoolState {
                config,
                next_id: 1,
                live: 0,
                idle: VecDeque::new(),
                per_session: HashMap::new(),
                closed: false,
            })),
        }
    }

    /// Checks out a worker for `session`, reusing an idle one when possible.
    ///
    /// # Errors
    ///
    /// Returns [`PoolError`] when quotas are exceeded or the pool is closed.
    pub fn checkout(&self, session: &str) -> Result<PooledWorker, PoolError> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return Err(PoolError::Closed);
        }
        self.reap_locked(&mut state);
        let session_count = state.per_session.get(session).copied().unwrap_or(0);
        if session_count >= state.config.max_per_session {
            return Err(PoolError::SessionQuota {
                session: session.to_owned(),
            });
        }
        let id = if let Some(idle) = state.idle.pop_front() {
            idle.id
        } else {
            if state.live >= state.config.max_workers {
                return Err(PoolError::GlobalQuota);
            }
            let id = state.next_id;
            state.next_id += 1;
            state.live += 1;
            id
        };
        *state.per_session.entry(session.to_owned()).or_insert(0) += 1;
        Ok(PooledWorker {
            id,
            session: session.to_owned(),
            pool: Arc::clone(&self.state),
            returned: false,
        })
    }

    /// Idle + live counts for diagnostics.
    #[must_use]
    pub fn stats(&self) -> (usize, usize) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.live, state.idle.len())
    }

    /// Stops handing out workers; returned workers are dropped.
    pub fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.idle.clear();
    }

    fn reap_locked(&self, state: &mut PoolState) {
        let ttl = state.config.idle_ttl;
        let now = Instant::now();
        while let Some(front) = state.idle.front() {
            if now.duration_since(front.idle_since) < ttl {
                break;
            }
            state.idle.pop_front();
            state.live = state.live.saturating_sub(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_quota_refuses_third_checkout() {
        let pool = WorkerPool::new(PoolConfig {
            max_workers: 8,
            max_per_session: 2,
            idle_ttl: Duration::from_secs(60),
        });
        let a = pool.checkout("s1").unwrap();
        let b = pool.checkout("s1").unwrap();
        assert!(matches!(
            pool.checkout("s1"),
            Err(PoolError::SessionQuota { .. })
        ));
        drop(a);
        drop(b);
    }

    #[test]
    fn idle_worker_is_reused() {
        let pool = WorkerPool::new(PoolConfig::default());
        let first = pool.checkout("s").unwrap();
        let id = first.id();
        first.release();
        let second = pool.checkout("s").unwrap();
        assert_eq!(second.id(), id);
    }
}
