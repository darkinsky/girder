//! `productAnalytics.{enabled, watchPolicy, report}` Remote methods.
//!
//! Aligns with upstream `packages/client/product-analytics/src/index.ts`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry, StreamOpen};
use crate::guard::access::Declaration;

pub const NAMESPACE: &str = "productAnalytics";
pub const ENABLED_METHOD: &str = "enabled";
pub const WATCH_POLICY_METHOD: &str = "watchPolicy";
pub const REPORT_METHOD: &str = "report";

const MAX_RETAINED_EVENTS: usize = 256;

/// One reported product analytics event (structured metadata only, no credentials/contents).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProductEvent {
    pub event_name: String,
    #[serde(default)]
    pub timestamp: Option<u64>,
    #[serde(default)]
    pub attributes: serde_json::Map<String, Value>,
}

/// Host product analytics collection policy and intake buffer.
pub struct ProductAnalyticsService {
    enabled: AtomicBool,
    app_version: Option<String>,
    policy_updates: broadcast::Sender<bool>,
    recorded: Mutex<Vec<ProductEvent>>,
}

impl std::fmt::Debug for ProductAnalyticsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProductAnalyticsService")
            .field("enabled", &self.enabled())
            .field("app_version", &self.app_version)
            .finish()
    }
}

impl Default for ProductAnalyticsService {
    fn default() -> Self {
        let disabled_env = std::env::var("DSH_TELEMETRY_DISABLED")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        Self::new(!disabled_env, None)
    }
}

impl ProductAnalyticsService {
    #[must_use]
    pub fn new(enabled: bool, app_version: Option<String>) -> Self {
        let (policy_updates, _) = broadcast::channel(32);
        Self {
            enabled: AtomicBool::new(enabled),
            app_version,
            policy_updates,
            recorded: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub fn set_enabled(&self, enabled: bool) {
        let previous = self.enabled.swap(enabled, Ordering::SeqCst);
        if previous != enabled {
            let _ = self.policy_updates.send(enabled);
        }
    }

    /// Accepts one product event when collection is enabled.
    pub fn report(&self, mut event: ProductEvent) {
        if !self.enabled() {
            return;
        }
        if let Some(version) = &self.app_version {
            event
                .attributes
                .entry("app_version".to_owned())
                .or_insert_with(|| Value::String(version.clone()));
        }
        let mut recorded = self.recorded.lock().unwrap_or_else(PoisonError::into_inner);
        if recorded.len() >= MAX_RETAINED_EVENTS {
            recorded.remove(0);
        }
        recorded.push(event);
    }

    /// Returns a snapshot of locally accepted events (useful for tests & diagnostics).
    #[must_use]
    pub fn recorded_events(&self) -> Vec<ProductEvent> {
        self.recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn parse_event(args: &Value) -> Result<ProductEvent, RemoteError> {
    let candidate = args.get("event").unwrap_or(args);
    let event: ProductEvent = serde_json::from_value(candidate.clone()).map_err(|error| {
        RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: REPORT_METHOD.to_owned(),
            message: error.to_string(),
        }
    })?;
    if event.event_name.trim().is_empty() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: REPORT_METHOD.to_owned(),
            message: "`eventName` must be a non-empty string".to_owned(),
        });
    }
    Ok(event)
}

async fn watch_policy_stream(open: StreamOpen, service: Arc<ProductAnalyticsService>) {
    let mut rx = service.policy_updates.subscribe();
    let mut last = service.enabled();
    if !open.push(Value::Bool(last)).await {
        return;
    }
    loop {
        tokio::select! {
            () = open.cancel.cancelled() => break,
            update = rx.recv() => {
                match update {
                    Ok(next) => {
                        if next != last {
                            last = next;
                            if !open.push(Value::Bool(next)).await {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let next = service.enabled();
                        if next != last {
                            last = next;
                            if !open.push(Value::Bool(next)).await {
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

/// Registers `productAnalytics.{enabled, watchPolicy, report}` on `registry`.
pub fn register_product_analytics_methods(
    registry: &mut RemoteRegistry,
    service: &Arc<ProductAnalyticsService>,
) {
    registry.declare(NAMESPACE, ENABLED_METHOD, Declaration::read("analytics"));
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, ENABLED_METHOD, move |_call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move { Ok(Value::Bool(svc.enabled())) })
    });

    registry.declare(
        NAMESPACE,
        WATCH_POLICY_METHOD,
        Declaration::read("analytics"),
    );
    let svc = Arc::clone(service);
    registry.register_stream(NAMESPACE, WATCH_POLICY_METHOD, move |open| {
        let svc = Arc::clone(&svc);
        Box::pin(async move { watch_policy_stream(open, svc).await })
    });

    registry.declare(NAMESPACE, REPORT_METHOD, Declaration::write("analytics"));
    let svc = Arc::clone(service);
    registry.register_optional(NAMESPACE, REPORT_METHOD, move |call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move {
            let event = parse_event(&call.args)?;
            svc.report(event);
            Ok(None)
        })
    });
}
