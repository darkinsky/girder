//! `pluginEvents.follow` Remote stream: baseline-and-increment stream of client module graph and
//! rebuild notifications.
//!
//! Aligns with upstream `packages/client/hmr/src/plugin-events.ts`.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::api::remote::{RemoteRegistry, StreamOpen};
use crate::guard::access::Declaration;

pub const NAMESPACE: &str = "pluginEvents";
pub const FOLLOW_METHOD: &str = "follow";

/// Broadcast hub for client plugin graph updates and HMR rebuild notifications.
pub struct PluginEventsHub {
    graph: Mutex<Value>,
    updates: broadcast::Sender<Value>,
}

impl std::fmt::Debug for PluginEventsHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginEventsHub").finish()
    }
}

impl Default for PluginEventsHub {
    fn default() -> Self {
        Self::new(json!({ "modules": [], "entries": [] }))
    }
}

impl PluginEventsHub {
    #[must_use]
    pub fn new(initial_graph: Value) -> Self {
        let (updates, _) = broadcast::channel(128);
        Self {
            graph: Mutex::new(initial_graph),
            updates,
        }
    }

    #[must_use]
    pub fn current_graph(&self) -> Value {
        self.graph
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replaces the current client graph snapshot and broadcasts a `graph` increment frame.
    pub fn publish_graph(&self, graph: Value) {
        *self.graph.lock().unwrap_or_else(PoisonError::into_inner) = graph.clone();
        let _ = self
            .updates
            .send(json!({ "type": "graph", "graph": graph }));
    }

    /// Broadcasts a `rebuilt` increment frame for one client module id and revision.
    pub fn publish_rebuilt(&self, id: &str, rev: u64) {
        let _ = self
            .updates
            .send(json!({ "type": "rebuilt", "id": id, "rev": rev }));
    }
}

async fn follow_stream(open: StreamOpen, hub: Arc<PluginEventsHub>) {
    let mut rx = hub.updates.subscribe();
    let baseline = json!({
        "type": "baseline",
        "graph": hub.current_graph(),
    });
    if !open.push(baseline).await {
        return;
    }
    loop {
        tokio::select! {
            () = open.cancel.cancelled() => break,
            frame = rx.recv() => {
                match frame {
                    Ok(frame) => {
                        if !open.push(frame).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let refresh = json!({
                            "type": "graph",
                            "graph": hub.current_graph(),
                        });
                        if !open.push(refresh).await {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// Registers `pluginEvents.follow` on `registry`.
pub fn register_plugin_events_methods(registry: &mut RemoteRegistry, hub: &Arc<PluginEventsHub>) {
    let hub = Arc::clone(hub);
    registry.declare(NAMESPACE, FOLLOW_METHOD, Declaration::read("plugin"));
    registry.register_stream(NAMESPACE, FOLLOW_METHOD, move |open| {
        let hub = Arc::clone(&hub);
        Box::pin(async move { follow_stream(open, hub).await })
    });
}
