//! Process-wide credential lookup for per-request key resolution.
//!
//! Providers re-resolve on every request so `unset` and rotation take effect
//! without a restart. The installed source is the Host store; when none is
//! installed, callers keep the key they were built with.

use std::sync::{Arc, Mutex, PoisonError};

use super::account::{CredentialRecord, CredentialSource};

static SOURCE: Mutex<Option<Arc<dyn CredentialSource>>> = Mutex::new(None);

/// Installs the Host credential source used by per-request lookups.
pub fn install(source: Arc<dyn CredentialSource>) {
    *SOURCE.lock().unwrap_or_else(PoisonError::into_inner) = Some(source);
}

/// Clears the installed source. Tests use this so one case cannot leak into the next.
pub fn clear() {
    *SOURCE.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// The installed Host credential source, if any.
#[must_use]
pub fn installed() -> Option<Arc<dyn CredentialSource>> {
    SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Resolves `reference` through the installed source, if any.
#[must_use]
pub fn resolve(reference: &str) -> Option<String> {
    SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|source| source.reveal(reference))
        .filter(|value| !value.is_empty())
}

/// Reads one stored record through the installed source, if any.
///
/// # Errors
///
/// Returns the store error. A missing install is `Ok(None)`.
pub fn read_record(key: &str) -> Result<Option<CredentialRecord>, String> {
    let source = SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    match source {
        Some(source) => source.read_record(key),
        None => Ok(None),
    }
}

/// Bearer token from a stored grant, preferring pi-ai `access` then MCP `access_token`.
#[must_use]
pub fn grant_bearer(record_key: &str) -> Option<String> {
    let record = read_record(record_key).ok().flatten()?;
    crate::credentials::pi_ai_oauth::grant_access_token(&record).or_else(|| {
        crate::mcp::config::grant_access_token(&record)
    })
}

/// The live key for `reference`, or `fallback` when no source is installed.
///
/// After a source is installed, a missing reference is absent: the startup key
/// is not reused as a sticky fallback.
#[must_use]
pub fn live_or_fallback(reference: &str, fallback: &str) -> Option<String> {
    let installed = SOURCE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some();
    if installed {
        resolve(reference)
    } else if fallback.is_empty() {
        None
    } else {
        Some(fallback.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::MemoryCredentialSource;

    #[test]
    fn installed_lookup_does_not_reuse_startup_fallback_after_unset() {
        clear();
        let store = Arc::new(MemoryCredentialSource::new());
        store.set("OPENAI_API_KEY", "fake-live-one").unwrap();
        install(Arc::clone(&store) as Arc<dyn CredentialSource>);
        assert_eq!(
            live_or_fallback("OPENAI_API_KEY", "fake-startup").as_deref(),
            Some("fake-live-one")
        );
        store.set("OPENAI_API_KEY", "fake-live-two").unwrap();
        assert_eq!(
            live_or_fallback("OPENAI_API_KEY", "fake-startup").as_deref(),
            Some("fake-live-two")
        );
        store.unset("OPENAI_API_KEY").unwrap();
        assert!(live_or_fallback("OPENAI_API_KEY", "fake-startup").is_none());
        clear();
        assert_eq!(
            live_or_fallback("OPENAI_API_KEY", "fake-startup").as_deref(),
            Some("fake-startup")
        );
    }

    #[test]
    fn read_record_uses_the_installed_store() {
        clear();
        let store = Arc::new(MemoryCredentialSource::new());
        store
            .write_record(
                "mcp-client/linear",
                &crate::credentials::account::CredentialRecord::grant(serde_json::json!({
                    "tokens": { "access_token": "fake-mcp-grant" }
                })),
            )
            .unwrap();
        install(Arc::clone(&store) as Arc<dyn CredentialSource>);
        let record = read_record("mcp-client/linear").unwrap().expect("stored");
        assert_eq!(record.kind, "grant");
        clear();
        assert!(read_record("mcp-client/linear").unwrap().is_none());
    }
}
