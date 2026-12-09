//! Upstream `packages/extensions` (`cordis-host-runner`, `plugin-recommendations`, `tool-cordis`).

pub mod dynamic_runner_rpc;
pub mod plugin_events_rpc;
pub mod plugin_recommendations_rpc;
pub mod registry_probe_rpc;

/// Published when a `cordis` dynamic runner request starts.
pub struct CordisRequestRun;

impl crate::Event for CordisRequestRun {
    const NAME: &'static str = "cordis/request-run";
    type Args = serde_json::Value;
}

/// Published when a `cordis` dynamic runner request settles.
pub struct CordisRequestRunResolved;

impl crate::Event for CordisRequestRunResolved {
    const NAME: &'static str = "cordis/request-run-resolved";
    type Args = serde_json::Value;
}

/// Published when a `cordis` dynamic package is mounted.
pub struct CordisDynamicPackage;

impl crate::Event for CordisDynamicPackage {
    const NAME: &'static str = "cordis/dynamic-package";
    type Args = serde_json::Value;
}

/// Published when a `cordis` dynamic package is retracted.
pub struct CordisDynamicRetract;

impl crate::Event for CordisDynamicRetract {
    const NAME: &'static str = "cordis/dynamic-retract";
    type Args = serde_json::Value;
}

/// Published when a `cordis` inspection query is issued.
pub struct CordisInspectQuery;

impl crate::Event for CordisInspectQuery {
    const NAME: &'static str = "cordis/inspect-query";
    type Args = serde_json::Value;
}

/// Published when a `cordis` inspection query settles.
pub struct CordisInspectQueryResolved;

impl crate::Event for CordisInspectQueryResolved {
    const NAME: &'static str = "cordis/inspect-query-resolved";
    type Args = serde_json::Value;
}
