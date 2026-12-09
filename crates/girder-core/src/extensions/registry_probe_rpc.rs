//! `pluginRegistryProbe.fastest` Remote method: races public npm registry ping endpoints with
//! bounded timeout and process-local TTL caching.
//!
//! Aligns with upstream `packages/client/ui-plugin-manager/src/index.ts` (`PluginRegistryProbe`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::Mutex;

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::guard::access::Declaration;

pub const NAMESPACE: &str = "pluginRegistryProbe";
pub const FASTEST_METHOD: &str = "fastest";

pub const DEFAULT_PROBE_TIMEOUT_MS: u64 = 1_500;
pub const DEFAULT_PROBE_CACHE_TTL_MS: u64 = 300_000;

const CANDIDATE_ENDPOINTS: &[(&str, &str)] = &[
    (
        "https://registry.npmjs.org/",
        "https://registry.npmjs.org/-/ping",
    ),
    (
        "https://registry.npmmirror.com/",
        "https://registry.npmmirror.com/-/ping",
    ),
];

#[derive(Clone, Debug)]
struct CachedProbe {
    registry: Option<String>,
    expires_at: Instant,
}

/// Compares public npm registry ping latencies on the Host.
pub struct PluginRegistryProbe {
    enabled: bool,
    timeout: Duration,
    cache_ttl: Duration,
    cached: Mutex<Option<CachedProbe>>,
}

impl std::fmt::Debug for PluginRegistryProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRegistryProbe")
            .field("enabled", &self.enabled)
            .field("timeout", &self.timeout)
            .field("cache_ttl", &self.cache_ttl)
            .finish()
    }
}

impl Default for PluginRegistryProbe {
    fn default() -> Self {
        Self::new(
            true,
            Duration::from_millis(DEFAULT_PROBE_TIMEOUT_MS),
            Duration::from_millis(DEFAULT_PROBE_CACHE_TTL_MS),
        )
    }
}

impl PluginRegistryProbe {
    #[must_use]
    pub fn new(enabled: bool, timeout: Duration, cache_ttl: Duration) -> Self {
        Self {
            enabled,
            timeout,
            cache_ttl,
            cached: Mutex::new(None),
        }
    }

    /// Races npm and npmmirror ping responses and caches the winner (or `None`).
    pub async fn fastest(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let mut guard = self.cached.lock().await;
        if let Some(cached) = guard.as_ref()
            && cached.expires_at > Instant::now()
        {
            return cached.registry.clone();
        }
        let winner = self.probe().await;
        *guard = Some(CachedProbe {
            registry: winner.clone(),
            expires_at: Instant::now() + self.cache_ttl,
        });
        winner
    }

    async fn probe(&self) -> Option<String> {
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;

        let mut set = tokio::task::JoinSet::new();
        for &(registry, endpoint) in CANDIDATE_ENDPOINTS {
            let client = client.clone();
            set.spawn(async move {
                let response = client.get(endpoint).send().await.ok()?;
                response.status().is_success().then(|| registry.to_owned())
            });
        }

        let mut winner = None;
        while let Some(res) = set.join_next().await {
            if let Ok(Some(registry)) = res {
                winner = Some(registry);
                set.abort_all();
                break;
            }
        }
        winner
    }
}

/// Registers `pluginRegistryProbe.fastest` on `registry`.
pub fn register_plugin_registry_probe_methods(
    registry: &mut RemoteRegistry,
    probe: &Arc<PluginRegistryProbe>,
) {
    let probe = Arc::clone(probe);
    registry.declare(NAMESPACE, FASTEST_METHOD, Declaration::read("plugin"));
    registry.register(NAMESPACE, FASTEST_METHOD, move |_call: RemoteCall| {
        let probe = Arc::clone(&probe);
        Box::pin(async move {
            let value = match probe.fastest().await {
                Some(url) => Value::String(url),
                None => Value::Null,
            };
            Ok::<Value, RemoteError>(value)
        })
    });
}
