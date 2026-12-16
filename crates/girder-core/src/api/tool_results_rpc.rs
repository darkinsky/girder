//! `toolResults.watch` Remote stream: live per-session tool result retention and streaming.
//!
//! Aligns with upstream `packages/client/ui-trajectory/src/index.ts` (`SessionToolResults`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::api::remote::{RemoteError, RemoteRegistry, StreamOpen};
use crate::core::events::EventBus;
use crate::guard::access::Declaration;
use crate::session::SessionDisposed;

pub const NAMESPACE: &str = "toolResults";
pub const WATCH_METHOD: &str = "watch";
pub const DEFAULT_MAX_RESULTS_PER_SESSION: usize = 1000;

#[derive(Debug, Default)]
struct SessionLiveResults {
    /// Transient values indexed by toolCallId before the durable `tool/result` event arrives.
    by_call_id: HashMap<String, Value>,
    /// Committed values indexed by durable session event sequence number.
    by_seq: BTreeMap<u64, Value>,
    /// Insertion order for bounded eviction (Either CallId or Seq).
    order: VecDeque<ResultKey>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ResultKey {
    CallId(String),
    Seq(u64),
}

/// Process-local retention store for live Session tool values.
pub struct ToolResultsStore {
    max_per_session: usize,
    sessions: Mutex<HashMap<String, SessionLiveResults>>,
    updates: broadcast::Sender<(String, Option<u64>)>,
}

impl std::fmt::Debug for ToolResultsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolResultsStore")
            .field("max_per_session", &self.max_per_session)
            .finish()
    }
}

impl Default for ToolResultsStore {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_RESULTS_PER_SESSION)
    }
}

impl ToolResultsStore {
    #[must_use]
    pub fn new(max_per_session: usize) -> Self {
        let (updates, _) = broadcast::channel(256);
        Self {
            max_per_session: max_per_session.max(1),
            sessions: Mutex::new(HashMap::new()),
            updates,
        }
    }

    /// Binds to `EventBus` so `session/disposed` clears that session's retained values.
    pub fn bind_bus(self: &Arc<Self>, bus: &EventBus) {
        let store_disp = Arc::clone(self);
        bus.on::<SessionDisposed, _>(
            "tool-results",
            crate::core::events::Order::Append,
            move |disposed| {
                store_disp.dispose_session(&disposed.session_id);
            },
        );
    }

    /// Records a tool result value by `call_id` (before its durable `tool/result` event seq is known).
    pub fn record_call(&self, session_id: &str, call_id: &str, value: Value) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let state = sessions.entry(session_id.to_owned()).or_default();
        state.by_call_id.insert(call_id.to_owned(), value);
        state.order.push_back(ResultKey::CallId(call_id.to_owned()));
        self.evict_if_needed(session_id, state);
    }

    /// Promotes a pending call value to its durable event sequence number.
    pub fn commit_call(&self, session_id: &str, call_id: &str, seq: u64) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = sessions.get_mut(session_id) else {
            return;
        };
        let Some(value) = state.by_call_id.remove(call_id) else {
            return;
        };
        state
            .order
            .retain(|k| k != &ResultKey::CallId(call_id.to_owned()));
        state.by_seq.insert(seq, value);
        state.order.push_back(ResultKey::Seq(seq));
        self.evict_if_needed(session_id, state);
        let _ = self.updates.send((session_id.to_owned(), Some(seq)));
    }

    /// Directly records a committed value by durable sequence number.
    pub fn record_seq(&self, session_id: &str, seq: u64, value: Value) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let state = sessions.entry(session_id.to_owned()).or_default();
        state.by_seq.insert(seq, value);
        state.order.push_back(ResultKey::Seq(seq));
        self.evict_if_needed(session_id, state);
        let _ = self.updates.send((session_id.to_owned(), Some(seq)));
    }

    /// Clears all retained values for a disposed session and notifies watchers.
    pub fn dispose_session(&self, session_id: &str) {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id)
            .is_some();
        if removed {
            let _ = self.updates.send((session_id.to_owned(), None));
        }
    }

    /// Reads the current retained value for `(session_id, seq)`.
    #[must_use]
    pub fn get(&self, session_id: &str, seq: u64) -> Option<Value> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(session_id)
            .and_then(|state| state.by_seq.get(&seq).cloned())
    }

    fn evict_if_needed(&self, session_id: &str, state: &mut SessionLiveResults) {
        while state.by_call_id.len() + state.by_seq.len() > self.max_per_session {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            match oldest {
                ResultKey::CallId(id) => {
                    state.by_call_id.remove(&id);
                }
                ResultKey::Seq(seq) => {
                    if state.by_seq.remove(&seq).is_some() {
                        let _ = self.updates.send((session_id.to_owned(), Some(seq)));
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WatchRequest {
    session_id: Option<String>,
    seq: Option<u64>,
    request: Option<WatchInnerRequest>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct WatchInnerRequest {
    session_id: Option<String>,
    seq: Option<u64>,
}

fn parse_watch_request(args: &Value) -> Result<(String, u64), RemoteError> {
    let parsed: WatchRequest =
        serde_json::from_value(args.clone()).map_err(|error| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: WATCH_METHOD.to_owned(),
            message: error.to_string(),
        })?;
    let session_id = parsed
        .request
        .as_ref()
        .and_then(|r| r.session_id.clone())
        .or(parsed.session_id)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: WATCH_METHOD.to_owned(),
            message: "`sessionId` is required".to_owned(),
        })?;
    let seq = parsed
        .request
        .as_ref()
        .and_then(|r| r.seq)
        .or(parsed.seq)
        .ok_or_else(|| RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: WATCH_METHOD.to_owned(),
            message: "`seq` is required".to_owned(),
        })?;
    Ok((session_id, seq))
}

fn frame_for(value: Option<Value>) -> Value {
    match value {
        Some(value) => json!({ "available": true, "value": value }),
        None => json!({ "available": false }),
    }
}

async fn watch_stream(open: StreamOpen, store: Arc<ToolResultsStore>) {
    let (session_id, seq) = match parse_watch_request(&open.call.args) {
        Ok(parsed) => parsed,
        Err(error) => {
            open.fail(error).await;
            return;
        }
    };
    let mut rx = store.updates.subscribe();
    let mut last_frame = frame_for(store.get(&session_id, seq));
    if !open.push(last_frame.clone()).await {
        return;
    }
    loop {
        tokio::select! {
            () = open.cancel.cancelled() => break,
            update = rx.recv() => {
                match update {
                    Ok((changed_session, changed_seq)) => {
                        if changed_session != session_id {
                            continue;
                        }
                        if changed_seq.is_some() && changed_seq != Some(seq) {
                            continue;
                        }
                        let next_frame = frame_for(store.get(&session_id, seq));
                        if next_frame != last_frame {
                            last_frame = next_frame.clone();
                            if !open.push(next_frame).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let next_frame = frame_for(store.get(&session_id, seq));
                        if next_frame != last_frame {
                            last_frame = next_frame.clone();
                            if !open.push(next_frame).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Registers `toolResults.watch` on `registry`.
pub fn register_tool_results_methods(registry: &mut RemoteRegistry, store: &Arc<ToolResultsStore>) {
    let store = Arc::clone(store);
    registry.declare(NAMESPACE, WATCH_METHOD, Declaration::read("session"));
    registry.register_stream(NAMESPACE, WATCH_METHOD, move |open| {
        let store = Arc::clone(&store);
        Box::pin(async move { watch_stream(open, store).await })
    });
}
