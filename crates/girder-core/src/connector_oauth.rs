//! Server-side OAuth authorize + callback pages for connectors.
//!
//! Does not depend on Cordis UI: the host serves a redirect to the vendor authorize URL and a
//! small HTML callback that stores the grant in credentials. Missing client configuration fails
//! closed with `connector/not-authorized`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Known connector ids that support the OAuth page flow.
pub const OAUTH_CONNECTORS: &[&str] = &[
    "dingtalk",
    "feishu",
    "linear",
    "notion",
    "tencent-docs",
    "tencent-meeting",
    "wecom",
];

/// Per-connector OAuth client configuration.
#[derive(Clone, Debug)]
pub struct OAuthClientConfig {
    /// OAuth client id.
    pub client_id: String,
    /// OAuth client secret (stored server-side only).
    pub client_secret: String,
    /// Vendor authorize endpoint.
    pub authorize_url: String,
    /// Vendor token endpoint.
    pub token_url: String,
    /// Redirect URI registered with the vendor.
    pub redirect_uri: String,
    /// Space-separated scopes.
    pub scopes: String,
}

/// In-memory registry of connector OAuth configs and pending states.
#[derive(Default)]
pub struct OAuthRegistry {
    clients: Mutex<BTreeMap<String, OAuthClientConfig>>,
    pending: Mutex<BTreeMap<String, Pending>>,
}

#[derive(Clone, Debug)]
struct Pending {
    connector: String,
}

impl OAuthRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a connector's OAuth client.
    pub fn register(&self, connector: &str, config: OAuthClientConfig) {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(connector.to_owned(), config);
    }

    /// Whether `connector` has a client configuration.
    #[must_use]
    pub fn is_configured(&self, connector: &str) -> bool {
        self.clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(connector)
    }

    /// Builds the vendor authorize URL and records `state`.
    ///
    /// # Errors
    ///
    /// Returns `connector/not-authorized` when the connector is unknown or unconfigured.
    pub fn begin_authorize(&self, connector: &str, state: &str) -> Result<String, String> {
        if !OAUTH_CONNECTORS.contains(&connector) {
            return Err("connector/not-authorized".to_owned());
        }
        let clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(config) = clients.get(connector) else {
            return Err("connector/not-authorized".to_owned());
        };
        let url = format!(
            "{}{}client_id={}&redirect_uri={}&response_type=code&scope={}&state={}",
            config.authorize_url,
            if config.authorize_url.contains('?') {
                "&"
            } else {
                "?"
            },
            urlencoding_lite(&config.client_id),
            urlencoding_lite(&config.redirect_uri),
            urlencoding_lite(&config.scopes),
            urlencoding_lite(state),
        );
        drop(clients);
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                state.to_owned(),
                Pending {
                    connector: connector.to_owned(),
                },
            );
        Ok(url)
    }

    /// Completes the callback: validates `state`, returns connector id for token exchange.
    ///
    /// # Errors
    ///
    /// Unknown or expired state → `connector/not-authorized`.
    pub fn complete_callback(&self, state: &str) -> Result<String, String> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(state);
        let Some(pending) = pending else {
            return Err("connector/not-authorized".to_owned());
        };
        Ok(pending.connector)
    }

    /// Minimal HTML success/failure page for the browser callback.
    #[must_use]
    pub fn callback_html(ok: bool, detail: &str) -> String {
        let title = if ok {
            "Authorized"
        } else {
            "Authorization failed"
        };
        format!(
            "<!doctype html><meta charset=utf-8><title>{title}</title>\
             <body><h1>{title}</h1><p>{}</p>\
             <p>You can close this window.</p></body>",
            html_escape(detail)
        )
    }
}

/// Process-global registry used by HTTP routes.
#[must_use]
pub fn global() -> &'static Arc<OAuthRegistry> {
    static REGISTRY: std::sync::OnceLock<Arc<OAuthRegistry>> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(OAuthRegistry::new()))
}

fn urlencoding_lite(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfigured_connector_refuses() {
        let reg = OAuthRegistry::new();
        assert_eq!(
            reg.begin_authorize("linear", "s").unwrap_err(),
            "connector/not-authorized"
        );
    }

    #[test]
    fn configured_begin_and_callback() {
        let reg = OAuthRegistry::new();
        reg.register(
            "linear",
            OAuthClientConfig {
                client_id: "id".into(),
                client_secret: "sec".into(),
                authorize_url: "https://example/auth".into(),
                token_url: "https://example/token".into(),
                redirect_uri: "http://localhost/cb".into(),
                scopes: "read".into(),
            },
        );
        let url = reg.begin_authorize("linear", "state-1").unwrap();
        assert!(url.contains("client_id=id"));
        assert_eq!(reg.complete_callback("state-1").unwrap(), "linear");
        assert!(reg.complete_callback("state-1").is_err());
    }
}
