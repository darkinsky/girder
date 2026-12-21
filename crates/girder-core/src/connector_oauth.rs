//! Server-side OAuth authorize + callback pages for connectors.
//!
//! Does not depend on Cordis UI: the host serves a redirect to the vendor authorize URL and a
//! small HTML callback that stores the grant in credentials. Missing client configuration fails
//! closed with `connector/not-authorized`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::sync::oneshot;

use crate::credentials::account::CredentialSource;

/// How long a browser `state` stays valid. Upstream authorization waits are longer; this bound
/// only covers the redirect back to the host.
const STATE_TTL_MS: u64 = 10 * 60 * 1000;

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

struct Pending {
    connector: String,
    created_ms: u64,
    code_tx: Option<oneshot::Sender<Result<String, String>>>,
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
        self.begin(connector, state, None)
    }

    /// Builds the authorize URL and returns a one-shot receiver for the browser code.
    ///
    /// The code is delivered to the waiter. It is not written into the error string.
    ///
    /// # Errors
    ///
    /// Returns `connector/not-authorized` when the connector is unknown or unconfigured.
    pub fn begin_session(
        &self,
        connector: &str,
        state: &str,
    ) -> Result<(String, oneshot::Receiver<Result<String, String>>), String> {
        let (tx, rx) = oneshot::channel();
        let url = self.begin(connector, state, Some(tx))?;
        Ok((url, rx))
    }

    /// Drops a pending state that an operation will not wait on.
    pub fn abandon(&self, state: &str) {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(state);
    }

    /// Completes the callback: validates `state`, returns connector id for token exchange.
    ///
    /// # Errors
    ///
    /// Unknown or expired state → `connector/not-authorized`.
    pub fn complete_callback(&self, state: &str) -> Result<String, String> {
        Ok(self.take_pending(state)?.connector)
    }

    /// Delivers `code` to the waiter started by [`Self::begin_session`].
    ///
    /// # Errors
    ///
    /// Unknown, expired, or empty `code` → `connector/not-authorized`. The code is not copied into
    /// the error.
    pub fn complete_with_code(&self, state: &str, code: &str) -> Result<String, String> {
        let pending = self.take_pending(state)?;
        let acceptable =
            !code.is_empty() && code.len() <= 2048 && !code.chars().any(char::is_control);
        if let Some(tx) = pending.code_tx {
            let sent = if acceptable {
                Ok(code.to_owned())
            } else {
                Err("connector/not-authorized".to_owned())
            };
            let _ = tx.send(sent);
        }
        if acceptable {
            Ok(pending.connector)
        } else {
            Err("connector/not-authorized".to_owned())
        }
    }

    /// Exchanges `code` at the connector's token URL.
    ///
    /// # Errors
    ///
    /// Any transport, HTTP, or body failure is `connector/not-authorized`. The message does not
    /// include the client secret, the code, or the response body.
    pub async fn exchange_code(&self, connector: &str, code: &str) -> Result<Value, String> {
        if code.is_empty() || code.len() > 2048 {
            return Err("connector/not-authorized".to_owned());
        }
        let config = {
            let clients = self
                .clients
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            clients
                .get(connector)
                .cloned()
                .ok_or_else(|| "connector/not-authorized".to_owned())?
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| "connector/not-authorized".to_owned())?;
        let body = format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&client_secret={}",
            urlencoding_lite(code),
            urlencoding_lite(&config.redirect_uri),
            urlencoding_lite(&config.client_id),
            urlencoding_lite(&config.client_secret),
        );
        let response = client
            .post(&config.token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| "connector/not-authorized".to_owned())?;
        if !response.status().is_success() {
            return Err("connector/not-authorized".to_owned());
        }
        let value: Value = response
            .json()
            .await
            .map_err(|_| "connector/not-authorized".to_owned())?;
        let access = value
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        if access.is_empty() {
            return Err("connector/not-authorized".to_owned());
        }
        Ok(value)
    }

    /// Registers clients named by `GIRDER_<NAME>_OAUTH_*` when every required value is present.
    ///
    /// A client secret is read from `GIRDER_<NAME>_OAUTH_CLIENT_SECRET_REF` through
    /// [`CredentialSource::reveal`], or from `GIRDER_<NAME>_OAUTH_CLIENT_SECRET` when no reference
    /// is set. A missing secret leaves the connector unconfigured.
    pub fn load_from_env(&self, credentials: &dyn CredentialSource) {
        for connector in OAUTH_CONNECTORS {
            let name = connector.replace('-', "_").to_ascii_uppercase();
            let Some(client_id) = env_nonempty(&format!("GIRDER_{name}_OAUTH_CLIENT_ID")) else {
                continue;
            };
            let Some(authorize_url) = env_https(&format!("GIRDER_{name}_OAUTH_AUTHORIZE_URL"))
            else {
                continue;
            };
            let Some(token_url) = env_https(&format!("GIRDER_{name}_OAUTH_TOKEN_URL")) else {
                continue;
            };
            let Some(redirect_uri) = env_http(&format!("GIRDER_{name}_OAUTH_REDIRECT_URI")) else {
                continue;
            };
            let secret = if let Some(reference) =
                env_nonempty(&format!("GIRDER_{name}_OAUTH_CLIENT_SECRET_REF"))
            {
                credentials.reveal(&reference).unwrap_or_default()
            } else {
                env_nonempty(&format!("GIRDER_{name}_OAUTH_CLIENT_SECRET")).unwrap_or_default()
            };
            if secret.is_empty() {
                continue;
            }
            let scopes = std::env::var(format!("GIRDER_{name}_OAUTH_SCOPES")).unwrap_or_default();
            self.register(
                connector,
                OAuthClientConfig {
                    client_id,
                    client_secret: secret,
                    authorize_url,
                    token_url,
                    redirect_uri,
                    scopes,
                },
            );
        }
    }

    fn begin(
        &self,
        connector: &str,
        state: &str,
        code_tx: Option<oneshot::Sender<Result<String, String>>>,
    ) -> Result<String, String> {
        if state.is_empty() || state.len() > 256 || !OAUTH_CONNECTORS.contains(&connector) {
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
        let now = crate::now_millis();
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|_, entry| now.saturating_sub(entry.created_ms) <= STATE_TTL_MS);
        pending.insert(
            state.to_owned(),
            Pending {
                connector: connector.to_owned(),
                created_ms: now,
                code_tx,
            },
        );
        Ok(url)
    }

    fn take_pending(&self, state: &str) -> Result<Pending, String> {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = pending.remove(state) else {
            return Err("connector/not-authorized".to_owned());
        };
        if crate::now_millis().saturating_sub(entry.created_ms) > STATE_TTL_MS {
            return Err("connector/not-authorized".to_owned());
        }
        Ok(entry)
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

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_https(key: &str) -> Option<String> {
    env_nonempty(key).filter(|value| value.starts_with("https://") && !value.contains([' ', '@']))
}

fn env_http(key: &str) -> Option<String> {
    env_nonempty(key).filter(|value| {
        (value.starts_with("https://") || value.starts_with("http://"))
            && !value.chars().any(char::is_whitespace)
    })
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
        assert!(!url.contains("client_secret"));
        assert_eq!(reg.complete_callback("state-1").unwrap(), "linear");
        assert!(reg.complete_callback("state-1").is_err());
    }

    #[tokio::test]
    async fn token_exchange_errors_omit_the_secret_and_the_code() {
        let reg = OAuthRegistry::new();
        reg.register(
            "linear",
            OAuthClientConfig {
                client_id: "id".into(),
                client_secret: "super-secret-value".into(),
                authorize_url: "https://example.test/auth".into(),
                token_url: "http://127.0.0.1:1/token".into(),
                redirect_uri: "http://127.0.0.1/cb".into(),
                scopes: "read".into(),
            },
        );
        let (url, rx) = reg.begin_session("linear", "state-2").unwrap();
        assert!(url.contains("client_id=id"));
        assert!(!url.contains("super-secret-value"));
        assert_eq!(
            reg.complete_with_code("state-2", "auth-code-secret")
                .unwrap(),
            "linear"
        );
        assert_eq!(rx.await.unwrap().unwrap(), "auth-code-secret");
        let error = reg
            .exchange_code("linear", "auth-code-secret")
            .await
            .unwrap_err();
        assert_eq!(error, "connector/not-authorized");
        assert!(!error.contains("super-secret-value"));
        assert!(!error.contains("auth-code-secret"));
    }
}
