//! Cordis runtime container wired into the main harness boot path.
//!
//! Unifies the Cordis primitives ported in `core/{registry, service, scope, fiber, intercept, events}`
//! into a single host container (`CordisHost`) that owns:
//! - Typed service publication & resolution via [`Registry`] and [`ServiceKey`]
//! - Plugin lifecycle & reverse-order async teardown via [`Scope`] and [`Fiber`]
//! - Event bus (`EventBus`) and cooperative interceptors (`InterceptTable`)
//! - Managed timers automatically cancelled when the root [`Scope`] disposes

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::api::remote::{RemoteRegistry, SessionCatalog};
use crate::api::remote_connection_rpc::RemoteConnectionService;
use crate::browser_use::{BrowserUseKey, BrowserUseRegistry};
use crate::core::events::EventBus;
use crate::core::fiber::Fiber;
use crate::core::intercept::Intercepts;
use crate::core::registry::{Registry, RegistryContext, RegistryError};
use crate::core::runtime::AgentRuntime;
use crate::core::scope::{BoxFut, Scope};
use crate::core::service::ServiceKey;
use crate::core::system_prompt::ScopedRegistry;
use crate::settings::config_schema::SettingsSchemaRegistry;
use crate::settings::rpc::SettingsStore;

// ---------------------------------------------------------------------------
// Core ServiceKeys matching upstream Cordis `Context` services
// ---------------------------------------------------------------------------

pub struct EventBusKey;
impl ServiceKey for EventBusKey {
    type Service = EventBus;
    const ID: &'static str = "events";
}

pub use crate::core::tools::ToolsKey;

pub struct RemoteKey;
impl ServiceKey for RemoteKey {
    type Service = RemoteRegistry;
    const ID: &'static str = "remote";
}

pub struct SessionCatalogKey;
impl ServiceKey for SessionCatalogKey {
    type Service = dyn SessionCatalog;
    const ID: &'static str = "sessions";
}

pub struct SettingsStoreKey;
impl ServiceKey for SettingsStoreKey {
    type Service = dyn SettingsStore;
    const ID: &'static str = "settings";
}

pub struct SettingsSchemasKey;
impl ServiceKey for SettingsSchemasKey {
    type Service = Mutex<SettingsSchemaRegistry>;
    const ID: &'static str = "settingsSchemas";
}

pub struct AgentRuntimeKey;
impl ServiceKey for AgentRuntimeKey {
    type Service = AgentRuntime;
    const ID: &'static str = "runtime";
}

pub struct SystemPromptKey;
impl ServiceKey for SystemPromptKey {
    type Service = Mutex<ScopedRegistry>;
    const ID: &'static str = "systemPrompt";
}

pub struct RemoteConnectionKey;
impl ServiceKey for RemoteConnectionKey {
    type Service = RemoteConnectionService;
    const ID: &'static str = "remoteConnection";
}

// ---------------------------------------------------------------------------
// CordisHost container
// ---------------------------------------------------------------------------

/// The root Cordis runtime container hosting services, fibers, interceptors, and scoped timers.
pub struct CordisHost {
    registry: Registry,
    scope: Scope,
    bus: Arc<EventBus>,
    intercepts: Arc<Intercepts>,
    fibers: Mutex<Vec<(&'static str, Arc<Fiber>)>>,
    cancel: CancellationToken,
}

impl Default for CordisHost {
    fn default() -> Self {
        Self::new()
    }
}

impl CordisHost {
    /// Creates a new root Cordis runtime container with a fresh [`EventBus`] already provided under
    /// [`EventBusKey`], and an empty browser-use slot under [`BrowserUseKey`].
    #[must_use]
    pub fn new() -> Self {
        let registry = Registry::new();
        let bus = Arc::new(EventBus::new());
        let ctx = registry.context("cordis-root");
        let _ = ctx.register::<EventBusKey>(Arc::clone(&bus));
        // The browser-use slot starts empty. A provider plugin injects `browserUse` and occupies
        // it; publishing the service here is what makes that injection resolvable.
        registry
            .context("browser-use")
            .register::<BrowserUseKey>(Arc::new(BrowserUseRegistry::new()))
            .expect("browserUse is published once, at startup");
        Self {
            registry,
            scope: Scope::new(),
            bus,
            intercepts: Arc::new(Intercepts::root()),
            fibers: Mutex::new(Vec::new()),
            cancel: CancellationToken::new(),
        }
    }

    /// Returns the shared [`EventBus`].
    #[must_use]
    pub fn bus(&self) -> Arc<EventBus> {
        Arc::clone(&self.bus)
    }

    /// Returns the shared [`Intercepts`] table.
    #[must_use]
    pub fn intercepts(&self) -> Arc<Intercepts> {
        Arc::clone(&self.intercepts)
    }

    /// Returns the host's root [`CancellationToken`], cancelled on [`Self::dispose`].
    #[must_use]
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Returns a plugin-scoped [`RegistryContext`] for publishing or resolving services.
    #[must_use]
    pub fn plugin_context(&self, plugin: &'static str) -> RegistryContext {
        self.registry.context(plugin)
    }

    /// Publishes a typed service on behalf of `plugin`.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Duplicate`] if another plugin already owns `K::ID`.
    pub fn provide<K: ServiceKey>(
        &self,
        plugin: &'static str,
        service: Arc<K::Service>,
    ) -> Result<(), RegistryError> {
        self.registry.context(plugin).register::<K>(service)
    }

    /// Resolves a published service by its typed [`ServiceKey`].
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Missing`] if no plugin published `K::ID`.
    pub fn get<K: ServiceKey>(&self) -> Result<Arc<K::Service>, RegistryError> {
        self.registry.get::<K>()
    }

    /// Registers a reverse-order cleanup effect on the root [`Scope`].
    pub fn effect<F>(&self, label: &'static str, dispose: F)
    where
        F: FnOnce() -> BoxFut<()> + Send + 'static,
    {
        self.scope.effect(label, dispose);
    }

    /// Registers a managed plugin [`Fiber`] that will be disposed when the host shuts down.
    pub fn register_fiber(&self, name: &'static str, fiber: Arc<Fiber>) {
        self.fibers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name, fiber));
    }

    /// Spawns a Cordis-scoped interval timer that stops automatically when [`Self::dispose`] runs.
    pub fn set_interval<F>(&self, label: &'static str, interval: Duration, mut tick: F)
    where
        F: FnMut() + Send + 'static,
    {
        let token = self.cancel.child_token();
        let stop_token = token.clone();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = token.cancelled() => break,
                    _ = ticker.tick() => tick(),
                }
            }
        });
        self.scope.effect(label, move || {
            Box::pin(async move {
                stop_token.cancel();
                handle.abort();
            })
        });
    }

    /// Unwinds all managed fibers, timers, scoped effects, and registry services in reverse order.
    pub async fn dispose(&self) {
        self.cancel.cancel();
        let fibers: Vec<_> = {
            let mut guard = self.fibers.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for (_, fiber) in fibers.into_iter().rev() {
            fiber.dispose().await;
        }
        self.scope.dispose().await;
        self.registry.dispose().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn host_provides_resolves_and_disposes_in_reverse_order() {
        let host = CordisHost::new();
        assert!(host.get::<EventBusKey>().is_ok());
        assert!(
            host.get::<super::BrowserUseKey>()
                .expect("browserUse")
                .provider_name()
                .is_none()
        );

        let tools: Arc<dyn crate::core::tools::ToolRegistryView> =
            Arc::new(crate::core::tools::ToolRegistry::new());
        host.provide::<ToolsKey>("core-tools", Arc::clone(&tools))
            .unwrap();
        assert!(Arc::ptr_eq(&host.get::<ToolsKey>().unwrap(), &tools));

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let o1 = Arc::clone(&order);
        host.effect("first", move || {
            Box::pin(async move {
                o1.lock().unwrap().push("first");
            })
        });
        let o2 = Arc::clone(&order);
        host.effect("second", move || {
            Box::pin(async move {
                o2.lock().unwrap().push("second");
            })
        });

        let ticks = Arc::new(AtomicUsize::new(0));
        let t = Arc::clone(&ticks);
        host.set_interval("heartbeat", Duration::from_millis(5), move || {
            t.fetch_add(1, Ordering::Relaxed);
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(ticks.load(Ordering::Relaxed) >= 1);

        host.dispose().await;
        assert_eq!(*order.lock().unwrap(), vec!["second", "first"]);
    }
}
