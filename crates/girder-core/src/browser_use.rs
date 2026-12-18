//! Exclusive registration for one browser-use provider.
//!
//! Upstream `@deepseek-ai/dsh-browser-use` (`packages/browser-use/browser-use`). A deployment runs
//! one browser backend at a time. This module is only the slot that records which backend that is.
//! It does not open a browser, register model tools, or select a provider. Search and fetch stay on
//! [`crate::web`], which allows more than one provider; nothing here changes that.
//!
//! # The slot
//!
//! [`BrowserUseRegistry`] is the `browserUse` service. [`BrowserUseRegistry::provider_name`] is the
//! current occupant, or [`None`] when the slot is empty. [`BrowserUseRegistry::register`] takes the
//! slot and records the release as an effect on the caller's [`Scope`], labelled
//! `browserUse.register()`. That is upstream's `ctx.effect`: the effect belongs to the context that
//! called `register`, not to the service.
//!
//! A second `register` fails even when it repeats the current name. The error names that occupant,
//! because the fix is to unload *that* provider. The returned [`Registration`] releases the slot.
//! Calling it again does nothing, so a disposer that already ran cannot clear a provider that
//! registered later. Disposing the scope runs the same release, which is how a plugin drops the
//! contribution: its fiber disposer disposes the scope it passed to `register`.
//!
//! Provider names are an unchecked newtype. Upstream brands the string and does not validate it;
//! rejecting a name here would refuse a provider the TypeScript service accepts.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use crate::core::scope::Scope;
use crate::core::service::ServiceKey;

/// Service id plugins inject to depend on the browser-use slot.
///
/// The string is `browserUse`, the same name Cordis publishes on `ctx`.
pub struct BrowserUseKey;

impl ServiceKey for BrowserUseKey {
    type Service = BrowserUseRegistry;
    const ID: &'static str = "browserUse";
}

/// A provider-owned name.
///
/// Distinct from an ordinary [`String`] so a browser-use provider cannot be passed where some other
/// name is required. Constructing one does not check the contents: the provider chose the name, and
/// this slot only stores and reports it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BrowserUseProviderName(String);

impl BrowserUseProviderName {
    /// Brands `name` without changing it.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    /// The name the provider supplied.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for BrowserUseProviderName {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for BrowserUseProviderName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for BrowserUseProviderName {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for BrowserUseProviderName {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

/// Why a provider could not take the slot.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum BrowserUseError {
    /// The slot already has an occupant.
    ///
    /// `current` is the provider that holds it, including when the newcomer repeated that name.
    /// Two owners of one slot would disagree about who closes the browser.
    #[error("browser use provider \"{current}\" is already registered")]
    AlreadyRegistered {
        /// The provider that holds the slot.
        current: BrowserUseProviderName,
    },
}

/// The single browser-use slot.
///
/// Clone shares the slot. Two [`BrowserUseRegistry::new`] values do not: upstream limits
/// registration to one service instance, and a second instance is a second deployment.
#[derive(Clone, Default)]
pub struct BrowserUseRegistry {
    inner: Arc<Mutex<Slot>>,
}

#[derive(Default)]
struct Slot {
    name: Option<BrowserUseProviderName>,
    /// Bumped on every successful `register`. A release clears the name only when it still matches,
    /// so a stale disposer cannot drop a provider that took the slot afterwards.
    generation: u64,
}

impl std::fmt::Debug for BrowserUseRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserUseRegistry")
            .field("provider_name", &self.provider_name())
            .finish()
    }
}

impl BrowserUseRegistry {
    /// An empty slot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The registered provider, or [`None`] when the slot is empty.
    ///
    /// The name stays until the registration's effect runs. A scope that is disposing still
    /// reports the occupant while earlier effects in that scope are closing.
    #[must_use]
    pub fn provider_name(&self) -> Option<BrowserUseProviderName> {
        self.lock().name.clone()
    }

    /// Reserves the slot until `scope` is disposed or the returned handle is disposed once.
    ///
    /// The effect is labelled `browserUse.register()`. Dropping the handle does not release the
    /// slot; the scope owns that effect, which is what makes a discarded return value still unwind
    /// when the plugin disposes the scope.
    ///
    /// # Errors
    ///
    /// Returns [`BrowserUseError::AlreadyRegistered`] when the slot is taken. The message includes
    /// the current provider name.
    pub fn register(
        &self,
        scope: &Scope,
        name: impl Into<BrowserUseProviderName>,
    ) -> Result<Registration, BrowserUseError> {
        let name = name.into();
        let generation = {
            let mut slot = self.lock();
            if let Some(current) = slot.name.clone() {
                return Err(BrowserUseError::AlreadyRegistered { current });
            }
            slot.generation = slot.generation.wrapping_add(1);
            let generation = slot.generation;
            slot.name = Some(name);
            generation
        };

        let registration = Registration {
            slot: Arc::downgrade(&self.inner),
            generation,
            released: Arc::new(AtomicBool::new(false)),
        };
        let release = registration.clone();
        scope.effect("browserUse.register()", move || {
            Box::pin(async move {
                release.dispose();
            })
        });
        Ok(registration)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One occupation of the browser-use slot.
///
/// [`Registration::dispose`] and the scope effect passed to [`BrowserUseRegistry::register`] share
/// this handle. The first release clears the slot. A later call is a no-op, including when another
/// provider has registered in between.
#[derive(Clone, Debug)]
pub struct Registration {
    slot: Weak<Mutex<Slot>>,
    generation: u64,
    released: Arc<AtomicBool>,
}

impl Registration {
    /// Releases this occupation if it still holds the slot.
    ///
    /// The first call clears the name. Every later call returns without writing, so the disposer a
    /// provider already ran cannot erase the provider that registered next.
    pub fn dispose(&self) {
        // Swap, not a load-then-store: two scope effects can enter together, and only one of them
        // may clear the name.
        if self.released.swap(true, Ordering::AcqRel) {
            return;
        }
        let Some(slot) = self.slot.upgrade() else {
            return;
        };
        let mut slot = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.generation == self.generation {
            slot.name = None;
        }
    }

    /// A fiber disposer that releases this occupation.
    ///
    /// A plugin returns it from its body when the scope it registered against also holds other
    /// effects that should outlive this provider. Disposing that scope still releases the slot if
    /// this disposer has not run.
    #[must_use]
    pub fn into_disposer(self) -> crate::core::fiber::Disposer {
        Box::new(move || Box::pin(async move { self.dispose() }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::core::fiber::{Disposer, Fiber, FiberState, PluginSpec};
    use crate::{Registry, Scope};

    use super::*;

    #[test]
    fn the_service_id_is_the_cordis_name() {
        assert_eq!(BrowserUseKey::ID, "browserUse");
    }

    #[test]
    fn a_name_is_stored_unchanged() {
        let name = BrowserUseProviderName::new("playwright-mcp");
        assert_eq!(name.as_str(), "playwright-mcp");
        assert_eq!(name.to_string(), "playwright-mcp");
        assert_eq!(
            BrowserUseProviderName::from(String::from("stagehand")).as_str(),
            "stagehand"
        );
    }

    #[tokio::test]
    async fn register_rejects_a_second_provider_until_the_first_disposer_runs() {
        let registry = BrowserUseRegistry::new();
        let services = Registry::new();
        services
            .context("browser-use")
            .register::<BrowserUseKey>(Arc::new(registry.clone()))
            .expect("publish");
        let resolved = services.get::<BrowserUseKey>().expect("resolve browserUse");

        let scope = Scope::new();
        assert!(resolved.provider_name().is_none());

        let mcp = resolved.register(&scope, "playwright-mcp").expect("first");
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("playwright-mcp")
        );

        let same = resolved
            .register(&scope, "playwright-mcp")
            .expect_err("the same name is still a second provider");
        assert_eq!(
            same.to_string(),
            "browser use provider \"playwright-mcp\" is already registered"
        );
        let other = resolved
            .register(&scope, "stagehand")
            .expect_err("a different name is still a second provider");
        assert!(other.to_string().contains("playwright-mcp"));
        assert!(other.to_string().contains("already registered"));

        mcp.dispose();
        assert!(registry.provider_name().is_none());

        let native = resolved
            .register(&scope, "stagehand")
            .expect("after release");
        mcp.dispose();
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("stagehand"),
            "the disposer that already ran must not clear the provider that registered later"
        );

        native.dispose();
        assert!(registry.provider_name().is_none());
        scope.dispose().await;
        assert!(registry.provider_name().is_none());
    }

    /// A provider plugin, matching upstream's `inject: ['browserUse']` apply that discards the
    /// handle `register` returns. The scope owns the effect; the fiber disposer disposes that scope.
    fn provider_plugin(registry: BrowserUseRegistry, provider: &'static str) -> Arc<Fiber> {
        Fiber::new(
            1,
            PluginSpec {
                name: "test-browser-use-provider".to_owned(),
                inject: vec![BrowserUseKey::ID],
                run: Box::new(move || {
                    let registry = registry.clone();
                    let provider = provider.to_owned();
                    Box::pin(async move {
                        let scope = Scope::new();
                        // Discarded on purpose: upstream's apply does not keep the disposer.
                        // Unload releases the slot because this scope is what the fiber disposes.
                        registry
                            .register(&scope, provider)
                            .expect("the browser-use slot is free");
                        let dispose: Disposer = Box::new(move || {
                            Box::pin(async move {
                                scope.dispose().await;
                            })
                        });
                        Ok(dispose)
                    })
                }),
            },
        )
    }

    #[tokio::test]
    async fn a_plugin_unload_releases_the_provider_contribution() {
        let registry = BrowserUseRegistry::new();
        let plugin = provider_plugin(registry.clone(), "playwright-mcp");

        plugin.start().await.expect("waiting is not a failure");
        assert_eq!(plugin.state(), FiberState::Pending);
        assert!(registry.provider_name().is_none());

        plugin.observe_services([BrowserUseKey::ID]).await;
        plugin.start().await.expect("browserUse is published");
        assert_eq!(plugin.state(), FiberState::Active);
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("playwright-mcp")
        );

        plugin.dispose().await;
        assert_eq!(plugin.state(), FiberState::Disposed);
        assert!(registry.provider_name().is_none());

        let scope = Scope::new();
        registry
            .register(&scope, "stagehand")
            .expect("the slot is free after the plugin unloads");
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("stagehand")
        );
        scope.dispose().await;
    }

    #[tokio::test]
    async fn losing_browser_use_unloads_the_provider_and_frees_the_slot() {
        let registry = BrowserUseRegistry::new();
        let plugin = provider_plugin(registry.clone(), "playwright-mcp");
        plugin.observe_services([BrowserUseKey::ID]).await;
        plugin.start().await.expect("start");
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("playwright-mcp")
        );

        plugin.observe_services(std::iter::empty()).await;
        assert_eq!(plugin.state(), FiberState::Pending);
        assert!(
            registry.provider_name().is_none(),
            "the plugin disposer runs on unload, and that disposer owns the registration effect"
        );

        let scope = Scope::new();
        registry.register(&scope, "stagehand").expect("slot free");
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("stagehand")
        );
        scope.dispose().await;
    }

    #[tokio::test]
    async fn disposing_the_scope_releases_a_discarded_registration_once() {
        let registry = BrowserUseRegistry::new();
        let scope = Scope::new();
        let stale = registry.register(&scope, "playwright-mcp").expect("first");
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("playwright-mcp"),
            "dropping is not required; the scope owns the effect either way"
        );

        scope.dispose().await;
        assert!(registry.provider_name().is_none());

        let later = Scope::new();
        registry
            .register(&later, "stagehand")
            .expect("after scope dispose");
        // The scope effect already ran this handle. Running it again must leave the new provider.
        stale.dispose();
        assert_eq!(
            registry
                .provider_name()
                .as_ref()
                .map(BrowserUseProviderName::as_str),
            Some("stagehand")
        );
        later.dispose().await;
    }

    #[tokio::test]
    async fn the_registration_disposer_releases_the_slot_without_the_rest_of_the_scope() {
        let registry = BrowserUseRegistry::new();
        let scope = Scope::new();
        let other = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&other);
        scope.effect("other", move || {
            let flag = Arc::clone(&flag);
            Box::pin(async move {
                flag.store(true, Ordering::SeqCst);
            })
        });
        let registration = registry
            .register(&scope, "playwright-mcp")
            .expect("register");
        let release = registration.into_disposer();
        release().await;
        assert!(registry.provider_name().is_none());
        assert!(
            !other.load(Ordering::SeqCst),
            "the registration disposer releases only that occupation"
        );

        registry
            .register(&scope, "stagehand")
            .expect("the slot is free");
        scope.dispose().await;
        assert!(other.load(Ordering::SeqCst));
        assert!(registry.provider_name().is_none());
    }
}
