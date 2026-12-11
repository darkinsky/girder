//! OTLP/HTTP export for session telemetry records.
//!
//! Gated behind the `otel` feature so deployments without an collector stay lean. When the feature
//! is off, [`export_records`] returns [`OtelError::Disabled`]. When on but `OTEL_EXPORTER_OTLP_ENDPOINT`
//! is unset, export is refused rather than silently dropped — callers must choose an endpoint.

use crate::session::telemetry::Record;

/// Why an OTLP export did not run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OtelError {
    /// Built without the `otel` feature.
    Disabled,
    /// Feature on but no endpoint configured.
    NoEndpoint,
    /// HTTP transport failed.
    Transport(String),
}

impl std::fmt::Display for OtelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "otel feature is not enabled"),
            Self::NoEndpoint => write!(
                f,
                "OTEL_EXPORTER_OTLP_ENDPOINT is unset; refusing to pretend export succeeded"
            ),
            Self::Transport(message) => write!(f, "otlp transport: {message}"),
        }
    }
}

impl std::error::Error for OtelError {}

/// Exports `records` to the configured OTLP/HTTP endpoint as a JSON log payload.
///
/// # Errors
///
/// Returns [`OtelError`] when disabled, unconfigured, or the HTTP call fails.
pub async fn export_records(records: &[Record]) -> Result<(), OtelError> {
    #[cfg(not(feature = "otel"))]
    {
        let _ = records;
        return Err(OtelError::Disabled);
    }
    #[cfg(feature = "otel")]
    {
        export_records_enabled(records).await
    }
}

#[cfg(feature = "otel")]
async fn export_records_enabled(records: &[Record]) -> Result<(), OtelError> {
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").map_err(|_| OtelError::NoEndpoint)?;
    if endpoint.trim().is_empty() {
        return Err(OtelError::NoEndpoint);
    }
    let url = format!(
        "{}/v1/logs",
        endpoint.trim_end_matches('/')
    );
    let body = serde_json::json!({
        "resourceLogs": [{
            "scopeLogs": [{
                "logRecords": records.iter().map(|record| {
                    serde_json::json!({
                        "body": { "stringValue": record.body.to_string() },
                        "attributes": record.attributes.iter().map(|(k, v)| {
                            serde_json::json!({ "key": k, "value": { "stringValue": v.as_wire() } })
                        }).collect::<Vec<_>>(),
                    })
                }).collect::<Vec<_>>(),
            }],
        }],
    });
    let client = reqwest::Client::new();
    let response = client
        .post(&url)
        .header("content-type", "application/json")
        .json(&body)
        .send()
        .await
        .map_err(|error| OtelError::Transport(error.to_string()))?;
    if !response.status().is_success() {
        return Err(OtelError::Transport(format!(
            "status {}",
            response.status()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn disabled_or_unconfigured_refuses() {
        let err = export_records(&[]).await.expect_err("must refuse");
        assert!(matches!(
            err,
            OtelError::Disabled | OtelError::NoEndpoint
        ));
    }
}
