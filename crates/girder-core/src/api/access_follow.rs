//! Access follow / capability graph: the mount-and-snapshot half of remote-access.
//!
//! Complements [`crate::api::remote_access`] (per-call resource resolution) with:
//! - a peer-visible **capability graph** (method → required capabilities);
//! - [`when_allowed`] install/dispose of side effects while an access answer stays true.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use serde_json::Value;

/// One capability a peer may hold (for example `session.catalog` or `attachment.store`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Capability(String);

impl Capability {
    /// Builds a capability name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Option<Self> {
        let name = name.into();
        (!name.is_empty()).then_some(Self(name))
    }

    /// The wire name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Maps Remote methods to the capabilities calling them requires.
#[derive(Clone, Debug, Default)]
pub struct CapabilityGraph {
    methods: BTreeMap<String, BTreeSet<Capability>>,
}

impl CapabilityGraph {
    /// Empty graph.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares that `namespace/method` needs `capabilities`.
    pub fn require(
        &mut self,
        namespace: &str,
        method: &str,
        capabilities: impl IntoIterator<Item = Capability>,
    ) {
        let key = format!("{namespace}/{method}");
        self.methods
            .entry(key)
            .or_default()
            .extend(capabilities);
    }

    /// Capabilities required for one method, if declared.
    #[must_use]
    pub fn required(&self, namespace: &str, method: &str) -> Option<&BTreeSet<Capability>> {
        self.methods.get(&format!("{namespace}/{method}"))
    }

    /// Whether `held` covers every capability `namespace/method` needs.
    ///
    /// Undeclared methods are allowed: the graph is additive, not a deny-by-default firewall —
    /// [`crate::api::remote::RemoteRegistry`] already refuses unknown methods.
    #[must_use]
    pub fn allows(
        &self,
        namespace: &str,
        method: &str,
        held: &BTreeSet<Capability>,
    ) -> bool {
        match self.required(namespace, method) {
            None => true,
            Some(needed) => needed.iter().all(|cap| held.contains(cap)),
        }
    }

    /// Snapshot of every declared method → capability set, for peer reconnect baseline.
    #[must_use]
    pub fn snapshot(&self) -> BTreeMap<String, Vec<String>> {
        self.methods
            .iter()
            .map(|(method, caps)| {
                (
                    method.clone(),
                    caps.iter().map(|c| c.as_str().to_owned()).collect(),
                )
            })
            .collect()
    }
}

/// A disposable effect installed while access stays allowed.
pub type Effect = Box<dyn FnOnce() + Send>;

/// Installs `on_allow` while `allowed` is true; runs dispose callbacks in reverse when it turns false.
///
/// Returns the disposer that tears down whatever was installed. Calling dispose twice is a no-op.
pub fn when_allowed(
    allowed: bool,
    on_allow: impl FnOnce() -> Vec<Effect> + Send,
) -> WhenAllowedHandle {
    let effects = if allowed {
        on_allow()
    } else {
        Vec::new()
    };
    WhenAllowedHandle {
        inner: Arc::new(Mutex::new(Some(effects))),
        was_allowed: allowed,
    }
}

/// Handle returned by [`when_allowed`].
pub struct WhenAllowedHandle {
    inner: Arc<Mutex<Option<Vec<Effect>>>>,
    was_allowed: bool,
}

impl WhenAllowedHandle {
    /// Whether effects were installed.
    #[must_use]
    pub fn active(&self) -> bool {
        self.was_allowed && self.inner.lock().ok().is_some_and(|g| g.is_some())
    }

    /// Re-evaluates access: installs when turning true, disposes when turning false.
    pub fn update(&mut self, allowed: bool, on_allow: impl FnOnce() -> Vec<Effect> + Send) {
        if allowed == self.was_allowed {
            return;
        }
        if self.was_allowed && !allowed {
            self.dispose();
        } else if !self.was_allowed && allowed {
            let effects = on_allow();
            *self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(effects);
        }
        self.was_allowed = allowed;
    }

    /// Runs dispose callbacks in reverse order.
    pub fn dispose(&self) {
        let Some(mut effects) = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        while let Some(effect) = effects.pop() {
            effect();
        }
    }
}

impl Drop for WhenAllowedHandle {
    fn drop(&mut self) {
        self.dispose();
    }
}

/// Baseline + upsert/remove frames a reconnecting peer receives for access state.
#[derive(Clone, Debug, Default)]
pub struct AccessSnapshot {
    /// Full capability graph at baseline time.
    pub capabilities: BTreeMap<String, Vec<String>>,
    /// Opaque grants the peer already holds (JSON values from the host).
    pub grants: Vec<Value>,
}

impl AccessSnapshot {
    /// Builds a baseline snapshot from a graph and grants.
    #[must_use]
    pub fn baseline(graph: &CapabilityGraph, grants: Vec<Value>) -> Self {
        Self {
            capabilities: graph.snapshot(),
            grants,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn capability_graph_requires_all_held() {
        let mut graph = CapabilityGraph::new();
        graph.require(
            "session",
            "delete",
            [
                Capability::new("session.catalog").unwrap(),
                Capability::new("session.write").unwrap(),
            ],
        );
        let mut held = BTreeSet::new();
        held.insert(Capability::new("session.catalog").unwrap());
        assert!(!graph.allows("session", "delete", &held));
        held.insert(Capability::new("session.write").unwrap());
        assert!(graph.allows("session", "delete", &held));
        assert!(graph.allows("session", "list", &held));
    }

    #[test]
    fn when_allowed_disposes_in_reverse() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let order_c = Arc::clone(&order);
        let handle = when_allowed(true, move || {
            let a = Arc::clone(&order_c);
            let b = Arc::clone(&order_c);
            vec![
                Box::new(move || a.lock().unwrap().push(1)),
                Box::new(move || b.lock().unwrap().push(2)),
            ]
        });
        assert!(handle.active());
        handle.dispose();
        assert_eq!(*order.lock().unwrap(), vec![2, 1]);
    }

    #[test]
    fn when_allowed_update_installs_and_tears_down() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_c = Arc::clone(&count);
        let mut handle = when_allowed(false, || Vec::new());
        handle.update(true, move || {
            let c = Arc::clone(&count_c);
            vec![Box::new(move || {
                c.fetch_add(1, Ordering::SeqCst);
            })]
        });
        assert!(handle.active());
        handle.update(false, || Vec::new());
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
