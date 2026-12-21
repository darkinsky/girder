//! DeepSeek request authentication: an API key and the account sign-in.
//!
//! A caller names the kinds its API accepts and how the request is billed. This module orders those
//! kinds, binds each to the deployment its credential belongs to, and releases the headers of the
//! first kind that has a credential. Messages name the failure and never include a secret.

use std::sync::{Arc, Mutex, PoisonError};

use super::account::CredentialSource;
use super::account_signin::Hub;

/// Base URL of the official DeepSeek API.
pub const OFFICIAL_BASE_URL: &str = "https://api.deepseek.com";

/// Route name of the official API-key deployment.
///
/// [`authorize_inference`] connects this route when no API-key route is connected yet.
/// [`crate::llm::deepseek::DeepSeekProvider::with_auth_route`]`(OFFICIAL_API_KEY_ROUTE)` bills
/// that route as API-key only. The provider's default route stays unset, so an unconnected
/// request still tries the API key and then the account token.
pub const OFFICIAL_API_KEY_ROUTE: &str = "deepseek-official";

/// Credential reference of the official API key.
pub const DEEPSEEK_API_KEY: &str = "DEEPSEEK_API_KEY";

const BASE_URL_ENV: &str = "DEEPSEEK_BASE_URL";

/// API key or account sign-in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AuthKind {
    /// `DEEPSEEK_API_KEY`, or the reference a connection names.
    ApiKey,
    /// The stored account grant, sent as `x-dsh-auth-token`.
    Account,
}

impl std::fmt::Display for AuthKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::ApiKey => "api-key",
            Self::Account => "account",
        })
    }
}

/// Which credential pays. `Auto` follows the conversation route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Billing {
    /// Account route tries the account then the API key. An API-key route tries only the key.
    /// Everything else tries the key, then the account.
    Auto,
    /// One kind, with no fallback.
    Kind(AuthKind),
}

/// Where an API key is written. `Authorization` is `Bearer <key>`. `XApiKey` is the bare key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiKeyHeader {
    /// `authorization: Bearer <key>`.
    Authorization,
    /// `x-api-key: <key>`.
    XApiKey,
}

/// Deployment a kind's credential belongs to.
#[derive(Clone, Debug)]
pub struct AuthConnection {
    /// Base URL. The credential is sent only to this origin.
    pub base_url: String,
    /// API key reference. `DEEPSEEK_API_KEY` when absent.
    pub reference: Option<String>,
    /// Name prefixed to an unusable-key diagnostic. The request consumer when absent.
    pub owner: Option<String>,
}

/// Why reading a connected deployment failed. The text must not contain a secret.
#[derive(Clone, Debug)]
pub enum ConnectionFault {
    /// `DEEPSEEK_BASE_URL` is not an HTTP(S) URL without credentials.
    Deployment(String),
    /// The connected route's settings could not be read.
    Connection(String),
}

/// Where the request goes.
#[derive(Clone, Debug)]
pub enum Destination {
    /// Path appended to the chosen deployment's origin.
    Path(String),
    /// Absolute URL. A kind serves it only when the origin matches and it embeds no credentials.
    Url(String),
}

/// One authenticated request. Borrowed so a caller can pass header lists without allocating.
pub struct AuthRequest<'a> {
    /// Plugin name, used when a connection names no owner.
    pub consumer: &'a str,
    /// Kinds the destination accepts.
    pub accepts: &'a [AuthKind],
    /// Which credential pays.
    pub billing: Billing,
    /// Model route. Only [`Billing::Auto`] reads it.
    pub route: Option<&'a str>,
    /// Request destination.
    pub destination: Destination,
    /// Caller-supplied API-key deployment, used instead of the connected one.
    pub api_key_connection: Option<AuthConnection>,
    /// Caller-supplied account deployment, used instead of the connected one.
    pub account_connection: Option<AuthConnection>,
    /// Headers an API key is written into. Empty means `authorization`.
    pub api_key_headers: &'a [ApiKeyHeader],
}

/// Headers released for one request.
pub struct Authorization {
    /// Kind that supplied the credential.
    pub kind: AuthKind,
    /// Absolute URL the request is sent to.
    pub endpoint: String,
    /// Credential headers. Values are secrets and must stay off logs and Remote replies.
    pub headers: Vec<(String, String)>,
    /// API-key reference, for a diagnostic that says where to fix the key.
    pub reference: Option<String>,
    credential: Option<super::account_signin::AccountRequestCredential>,
}

impl Authorization {
    /// Whether sign-out has withdrawn an account token. API keys are never withdrawn here.
    #[must_use]
    pub fn is_revoked(&self) -> bool {
        self.credential
            .as_ref()
            .is_some_and(super::account_signin::AccountRequestCredential::is_revoked)
    }

    /// Drops a rejected account token when it is still the stored grant.
    pub async fn reject(&self) {
        if let Some(credential) = &self.credential {
            credential.reject().await;
        }
    }
}

/// One kind in billing order, or a connection that could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Candidate {
    /// A kind bound to an endpoint. Nothing has been read from the store yet.
    Ready {
        /// Credential kind.
        kind: AuthKind,
        /// Absolute URL.
        endpoint: String,
        /// API-key reference, when this candidate is an API key.
        reference: Option<String>,
    },
    /// The billing reached a kind whose deployment does not resolve.
    Unresolved {
        /// Credential kind.
        kind: AuthKind,
        /// `connection` for a route plugin, `deployment` for `DEEPSEEK_BASE_URL`.
        unresolved: &'static str,
        /// Failure text. It does not contain a credential.
        error: String,
    },
}

/// Authentication failure. `code` is `INVALID_CREDENTIAL`, `DUPLICATE_CONNECTION`, or
/// `UNRESOLVED_CONNECTION`.
#[derive(Debug)]
pub struct DeepSeekAuthError {
    /// Stable failure class.
    pub code: &'static str,
    message: String,
}

impl DeepSeekAuthError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for DeepSeekAuthError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for DeepSeekAuthError {}

struct Connected {
    route: String,
    connection: Arc<dyn Fn() -> Result<AuthConnection, ConnectionFault> + Send + Sync>,
}

/// Orders API-key and account credentials for one DeepSeek request.
pub struct DeepSeekAuth {
    store: Arc<dyn CredentialSource>,
    account: Option<Arc<Hub>>,
    connections: Mutex<Vec<(AuthKind, Connected)>>,
    /// Test override for `DEEPSEEK_BASE_URL`. `None` reads the process environment.
    launch_base_url: Mutex<Option<Option<String>>>,
}

impl DeepSeekAuth {
    /// `account` releases account tokens. Without it, only API keys authenticate.
    #[must_use]
    pub fn new(store: Arc<dyn CredentialSource>, account: Option<Arc<Hub>>) -> Self {
        Self {
            store,
            account,
            connections: Mutex::new(Vec::new()),
            launch_base_url: Mutex::new(None),
        }
    }

    /// Fixes `DEEPSEEK_BASE_URL` for one process. `Some(None)` means the variable is unset.
    pub fn set_launch_base_url(&self, value: Option<Option<String>>) {
        *self
            .launch_base_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = value;
    }

    /// Connects the deployment a model route owns for `kind`.
    ///
    /// # Errors
    ///
    /// [`DeepSeekAuthError`] code `DUPLICATE_CONNECTION` when `kind` is already connected.
    pub fn connect<F>(
        &self,
        kind: AuthKind,
        route: impl Into<String>,
        connection: F,
    ) -> Result<(), DeepSeekAuthError>
    where
        F: Fn() -> Result<AuthConnection, ConnectionFault> + Send + Sync + 'static,
    {
        let mut connections = self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if connections.iter().any(|(existing, _)| *existing == kind) {
            return Err(DeepSeekAuthError::new(
                "DUPLICATE_CONNECTION",
                format!("deepseek-auth: the {kind} deployment is already connected"),
            ));
        }
        connections.push((
            kind,
            Connected {
                route: route.into(),
                connection: Arc::new(connection),
            },
        ));
        Ok(())
    }

    /// Removes the connection for `kind`.
    pub fn disconnect(&self, kind: AuthKind) {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(existing, _)| *existing != kind);
    }

    /// The kind connected under `route`.
    #[must_use]
    pub fn route_kind(&self, route: Option<&str>) -> Option<AuthKind> {
        let route = route?;
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(_, connected)| connected.route == route)
            .map(|(kind, _)| *kind)
    }

    /// Kinds in billing order, each bound to an endpoint. No credential is read.
    #[must_use]
    pub fn candidates(&self, request: &AuthRequest<'_>) -> Vec<Candidate> {
        self.order(request.billing, request.route)
            .into_iter()
            .filter(|kind| request.accepts.contains(kind))
            .flat_map(|kind| self.candidate(kind, request))
            .collect()
    }

    /// Releases the first credential in billing order.
    ///
    /// # Errors
    ///
    /// `UNRESOLVED_CONNECTION` when a chosen kind's deployment cannot be read, and
    /// `INVALID_CREDENTIAL` when an API key cannot travel in a header. The message does not
    /// contain the key.
    pub async fn authorize(
        &self,
        request: &AuthRequest<'_>,
    ) -> Result<Option<Authorization>, DeepSeekAuthError> {
        for candidate in self.candidates(request) {
            match candidate {
                Candidate::Unresolved {
                    kind,
                    unresolved,
                    error,
                } => {
                    return Err(DeepSeekAuthError::new(
                        "UNRESOLVED_CONNECTION",
                        format!("deepseek-auth: the {kind} {unresolved} does not resolve: {error}"),
                    ));
                }
                Candidate::Ready {
                    kind,
                    endpoint,
                    reference,
                } => {
                    if let Some(authorization) = self
                        .resolve(kind, &endpoint, reference.as_deref(), request)
                        .await?
                    {
                        return Ok(Some(authorization));
                    }
                }
            }
        }
        Ok(None)
    }

    fn order(&self, billing: Billing, route: Option<&str>) -> Vec<AuthKind> {
        match billing {
            Billing::Kind(kind) => vec![kind],
            Billing::Auto => match self.route_kind(route) {
                Some(AuthKind::Account) => vec![AuthKind::Account, AuthKind::ApiKey],
                Some(AuthKind::ApiKey) => vec![AuthKind::ApiKey],
                None => vec![AuthKind::ApiKey, AuthKind::Account],
            },
        }
    }

    fn candidate(&self, kind: AuthKind, request: &AuthRequest<'_>) -> Vec<Candidate> {
        let connection = match self.connection_for(kind, request) {
            Ok(connection) => connection,
            Err(fault) => {
                return vec![Candidate::Unresolved {
                    kind,
                    unresolved: fault.unresolved,
                    error: fault.error,
                }];
            }
        };
        let deployment = match reqwest::Url::parse(&connection.base_url) {
            Ok(url) => url,
            Err(error) => {
                return vec![Candidate::Unresolved {
                    kind,
                    unresolved: "connection",
                    error: error.to_string(),
                }];
            }
        };
        let endpoint = match &request.destination {
            Destination::Path(path) => {
                let suffix = if path.starts_with('/') {
                    path.clone()
                } else {
                    format!("/{path}")
                };
                format!("{}{suffix}", deployment.origin().ascii_serialization())
            }
            Destination::Url(url) => {
                let Ok(destination) = reqwest::Url::parse(url) else {
                    return vec![Candidate::Unresolved {
                        kind,
                        unresolved: "connection",
                        error: "destination URL is invalid".to_owned(),
                    }];
                };
                let destination_origin = destination.origin().ascii_serialization();
                let deployment_origin = deployment.origin().ascii_serialization();
                let inference_origin = self
                    .account
                    .as_ref()
                    .map(|account| account.inference_origin().to_owned());
                let serves = destination_origin == deployment_origin
                    || (kind == AuthKind::Account
                        && inference_origin.as_deref() == Some(destination_origin.as_str()));
                if !serves || !destination.username().is_empty() || destination.password().is_some()
                {
                    return Vec::new();
                }
                url.clone()
            }
        };
        let reference = if kind == AuthKind::ApiKey {
            Some(
                connection
                    .reference
                    .unwrap_or_else(|| DEEPSEEK_API_KEY.to_owned()),
            )
        } else {
            None
        };
        vec![Candidate::Ready {
            kind,
            endpoint,
            reference,
        }]
    }

    fn connection_for(
        &self,
        kind: AuthKind,
        request: &AuthRequest<'_>,
    ) -> Result<AuthConnection, Fault> {
        let supplied = match kind {
            AuthKind::ApiKey => request.api_key_connection.clone(),
            AuthKind::Account => request.account_connection.clone(),
        };
        if let Some(connection) = supplied {
            return Ok(connection);
        }
        let connected = self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(existing, _)| *existing == kind)
            .map(|(_, connected)| Arc::clone(&connected.connection));
        if let Some(connection) = connected {
            return connection().map_err(|fault| match fault {
                ConnectionFault::Deployment(error) => Fault {
                    unresolved: "deployment",
                    error,
                },
                ConnectionFault::Connection(error) => Fault {
                    unresolved: "connection",
                    error,
                },
            });
        }
        self.unconnected(kind)
    }

    /// Account token for `url` when that URL is this auth service's inference origin.
    ///
    /// Synchronous so a file-scope digest can include the token the next upload would send.
    /// An API key, when the store has one, is preferred by [`Billing::Auto`] and is not returned here.
    #[must_use]
    pub fn account_token_for_url(&self, url: &str) -> Option<String> {
        if self.store.reveal(DEEPSEEK_API_KEY).is_some() {
            return None;
        }
        let account = self.account.as_ref()?;
        let destination = reqwest::Url::parse(url).ok()?;
        if !destination.username().is_empty() || destination.password().is_some() {
            return None;
        }
        if destination.origin().ascii_serialization() != account.inference_origin() {
            return None;
        }
        account.current_grant_token()
    }

    fn unconnected(&self, kind: AuthKind) -> Result<AuthConnection, Fault> {
        if kind == AuthKind::ApiKey {
            return Ok(AuthConnection {
                base_url: OFFICIAL_BASE_URL.to_owned(),
                reference: None,
                owner: None,
            });
        }
        let configured = self.launch_base();
        let Some(configured) = configured.filter(|value| !value.is_empty()) else {
            // Upstream falls back to the official API when DEEPSEEK_BASE_URL is unset — not to
            // whatever inferenceOrigin the account hub was configured with.
            return Ok(AuthConnection {
                base_url: OFFICIAL_BASE_URL.to_owned(),
                reference: None,
                owner: None,
            });
        };
        match reqwest::Url::parse(&configured) {
            Ok(url)
                if (url.scheme() == "https" || url.scheme() == "http")
                    && url.username().is_empty()
                    && url.password().is_none() =>
            {
                Ok(AuthConnection {
                    base_url: configured,
                    reference: None,
                    owner: None,
                })
            }
            Ok(_) => Err(Fault {
                unresolved: "deployment",
                error: format!("{BASE_URL_ENV} must be an HTTP(S) URL without credentials"),
            }),
            Err(error) => Err(Fault {
                unresolved: "deployment",
                error: error.to_string(),
            }),
        }
    }

    fn launch_base(&self) -> Option<String> {
        let override_value = self
            .launch_base_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match override_value {
            Some(value) => value,
            None => std::env::var(BASE_URL_ENV).ok(),
        }
    }

    async fn resolve(
        &self,
        kind: AuthKind,
        endpoint: &str,
        reference: Option<&str>,
        request: &AuthRequest<'_>,
    ) -> Result<Option<Authorization>, DeepSeekAuthError> {
        match kind {
            AuthKind::ApiKey => self.resolve_api_key(endpoint, reference, request),
            AuthKind::Account => self.resolve_account(endpoint).await,
        }
    }

    fn resolve_api_key(
        &self,
        endpoint: &str,
        reference: Option<&str>,
        request: &AuthRequest<'_>,
    ) -> Result<Option<Authorization>, DeepSeekAuthError> {
        let reference = reference.unwrap_or(DEEPSEEK_API_KEY);
        let Some(raw) = self.store.reveal(reference) else {
            return Ok(None);
        };
        let value = normalize_api_key(&raw).map_err(|reason| {
            let owner = request
                .api_key_connection
                .as_ref()
                .and_then(|connection| connection.owner.clone())
                .unwrap_or_else(|| request.consumer.to_owned());
            DeepSeekAuthError::new(
                "INVALID_CREDENTIAL",
                unusable_key(reason, &owner, reference),
            )
        })?;
        let headers_spec = if request.api_key_headers.is_empty() {
            &[ApiKeyHeader::Authorization][..]
        } else {
            request.api_key_headers
        };
        let headers = headers_spec
            .iter()
            .map(|header| match header {
                ApiKeyHeader::Authorization => {
                    ("authorization".to_owned(), format!("Bearer {value}"))
                }
                ApiKeyHeader::XApiKey => ("x-api-key".to_owned(), value.clone()),
            })
            .collect();
        Ok(Some(Authorization {
            kind: AuthKind::ApiKey,
            endpoint: endpoint.to_owned(),
            headers,
            reference: Some(reference.to_owned()),
            credential: None,
        }))
    }

    fn launch_deployment_origin(&self) -> Option<String> {
        let configured = self.launch_base().filter(|value| !value.is_empty())?;
        let url = reqwest::Url::parse(&configured).ok()?;
        if (url.scheme() != "https" && url.scheme() != "http")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        Some(url.origin().ascii_serialization())
    }

    async fn resolve_account(
        &self,
        endpoint: &str,
    ) -> Result<Option<Authorization>, DeepSeekAuthError> {
        let Some(account) = &self.account else {
            return Ok(None);
        };
        let Some(credential) = account
            .release_for(endpoint, self.launch_deployment_origin().as_deref())
            .await
        else {
            return Ok(None);
        };
        let headers = credential.headers.clone();
        Ok(Some(Authorization {
            kind: AuthKind::Account,
            endpoint: endpoint.to_owned(),
            headers,
            reference: None,
            credential: Some(credential),
        }))
    }
}

struct Fault {
    unresolved: &'static str,
    error: String,
}

fn normalize_api_key(raw: &str) -> Result<String, &'static str> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("empty");
    }
    if !value.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err("illegalCharacters");
    }
    Ok(value.to_owned())
}

fn unusable_key(reason: &str, owner: &str, reference: &str) -> String {
    let defect = if reason == "empty" {
        format!(
            "is blank; set {reference} to the raw key (the web Models page writes it) or export it in the launching environment"
        )
    } else {
        format!(
            "contains characters no HTTP header can carry; set {reference} to the raw key alone (the web Models page writes it)"
        )
    };
    format!("{owner}: the API key resolved from {reference} {defect}")
}

static INSTALLED: Mutex<Option<Arc<DeepSeekAuth>>> = Mutex::new(None);

tokio::task_local! {
    static SCOPED_AUTH: Arc<DeepSeekAuth>;
}

/// Installs the process auth service the DeepSeek provider consults.
pub fn install(auth: Arc<DeepSeekAuth>) {
    *INSTALLED.lock().unwrap_or_else(PoisonError::into_inner) = Some(auth);
}

/// Installs `auth` and restores the previous service when dropped.
pub struct InstallGuard {
    previous: Option<Arc<DeepSeekAuth>>,
}

impl Drop for InstallGuard {
    fn drop(&mut self) {
        *INSTALLED.lock().unwrap_or_else(PoisonError::into_inner) = self.previous.take();
    }
}

/// Installs `auth` for this guard's lifetime, then puts the previous service back.
#[must_use]
pub fn install_guard(auth: Arc<DeepSeekAuth>) -> InstallGuard {
    let previous = INSTALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(auth);
    InstallGuard { previous }
}

/// Runs `future` with `auth` visible to [`installed`] on this task only.
///
/// A parallel test that installs a process service does not see this value, and this value does
/// not replace that service.
pub async fn scope<T>(auth: Arc<DeepSeekAuth>, future: impl std::future::Future<Output = T>) -> T {
    SCOPED_AUTH.scope(auth, future).await
}

/// The auth service for this task, or the process service when the task has no [`scope`].
#[must_use]
pub fn installed() -> Option<Arc<DeepSeekAuth>> {
    if let Ok(auth) = SCOPED_AUTH.try_with(Arc::clone) {
        return Some(auth);
    }
    INSTALLED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Connects `kind` on the process auth service.
///
/// # Errors
///
/// `UNRESOLVED_CONNECTION` when nothing is installed, and `DUPLICATE_CONNECTION` when `kind` is
/// already connected. The message does not contain a credential.
pub fn connect_installed<F>(
    kind: AuthKind,
    route: impl Into<String>,
    connection: F,
) -> Result<(), DeepSeekAuthError>
where
    F: Fn() -> Result<AuthConnection, ConnectionFault> + Send + Sync + 'static,
{
    let Some(auth) = installed() else {
        return Err(DeepSeekAuthError::new(
            "UNRESOLVED_CONNECTION",
            "deepseek-auth: no auth service is installed",
        ));
    };
    auth.connect(kind, route, connection)
}

/// Credential released for one inference or model-list URL.
///
/// Billing is [`Billing::Auto`]. A connected account route named by `route` tries the account
/// token, then the API key. A connected API-key route tries only the key. An unconnected route
/// tries the key, then the account. The API key is written as `x-api-key`. No credential falls
/// back to `fallback_key` in that same header.
pub struct InferenceAuth {
    /// Headers to send. Values are secrets.
    pub headers: Vec<(String, String)>,
    account: Option<super::account_signin::AccountRequestCredential>,
}

impl InferenceAuth {
    /// Drops the account grant when this request carried that token and the server rejected it.
    pub async fn reject(&self) {
        if let Some(account) = &self.account {
            account.reject().await;
        }
    }

    /// Resolves when sign-out withdraws an account token. A key-only credential waits forever.
    pub async fn until_revoked(&self) {
        if let Some(account) = &self.account {
            account.until_revoked().await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    /// Whether any header carries a non-empty secret.
    #[must_use]
    pub fn has_secret(&self) -> bool {
        self.headers.iter().any(|(_, value)| !value.is_empty())
    }
}

/// Releases headers for `url`.
///
/// # Errors
///
/// The installed service's [`DeepSeekAuth::authorize`] errors, unchanged. The message does not
/// contain a credential.
pub async fn authorize_inference(
    url: &str,
    fallback_key: &str,
    route: Option<&str>,
) -> Result<InferenceAuth, DeepSeekAuthError> {
    if let Some(auth) = installed() {
        ensure_official_api_key_route(&auth);
        let request = AuthRequest {
            consumer: "llm-deepseek",
            accepts: &[AuthKind::ApiKey, AuthKind::Account],
            billing: Billing::Auto,
            route,
            destination: Destination::Url(url.to_owned()),
            api_key_connection: None,
            account_connection: None,
            api_key_headers: &[ApiKeyHeader::XApiKey],
        };
        if let Some(authorization) = auth.authorize(&request).await? {
            return Ok(InferenceAuth {
                headers: authorization.headers,
                account: authorization.credential,
            });
        }
        if auth.route_kind(route) == Some(AuthKind::Account) {
            if let Some(bus) = crate::session::event_bus() {
                bus.emit::<super::account::ModelSignInRequired>(serde_json::json!({}));
            }
            return Err(DeepSeekAuthError::new(
                "ACCOUNT_SIGN_IN_REQUIRED",
                "Sign in to DeepSeek to use the account provider. The request destination must allow account authentication.".to_owned(),
            ));
        }
    }
    let live = crate::credentials::lookup::live_or_fallback(DEEPSEEK_API_KEY, fallback_key);
    match live {
        Some(key) if !key.is_empty() => Ok(InferenceAuth {
            headers: vec![("x-api-key".to_owned(), key)],
            account: None,
        }),
        _ => Err(DeepSeekAuthError::new(
            "MISSING_CREDENTIAL",
            "DEEPSEEK_API_KEY is not set; set it to use the live provider".to_owned(),
        )),
    }
}

/// Account token the installed service would send to `url`, when no API key is stored.
#[must_use]
pub fn account_token_for_url(url: &str) -> Option<String> {
    installed()?.account_token_for_url(url)
}

/// Connects [`OFFICIAL_API_KEY_ROUTE`] when this service has no API-key route yet.
///
/// A service that already connected `api-key` under another name is left alone: connecting twice
/// is `DUPLICATE_CONNECTION`.
fn ensure_official_api_key_route(auth: &DeepSeekAuth) {
    if auth.route_kind(Some(OFFICIAL_API_KEY_ROUTE)).is_some() {
        return;
    }
    let _ = auth.connect(AuthKind::ApiKey, OFFICIAL_API_KEY_ROUTE, || {
        Ok(AuthConnection {
            base_url: OFFICIAL_BASE_URL.to_owned(),
            reference: None,
            owner: Some("llm-deepseek".to_owned()),
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::{
        ACCOUNT_GRANT_KEY, CredentialRecord, MemoryCredentialSource,
    };

    fn request<'a>(
        accepts: &'a [AuthKind],
        billing: Billing,
        destination: Destination,
        headers: &'a [ApiKeyHeader],
    ) -> AuthRequest<'a> {
        AuthRequest {
            consumer: "llm-deepseek",
            accepts,
            billing,
            route: None,
            destination,
            api_key_connection: None,
            account_connection: None,
            api_key_headers: headers,
        }
    }

    #[test]
    fn auto_billing_orders_the_key_before_the_account_until_a_route_is_connected() {
        let store = Arc::new(MemoryCredentialSource::new());
        let auth = DeepSeekAuth::new(store, None);
        let both = [AuthKind::ApiKey, AuthKind::Account];
        let open = request(
            &both,
            Billing::Auto,
            Destination::Path("/v1/chat".to_owned()),
            &[],
        );
        let kinds: Vec<_> = auth
            .candidates(&open)
            .into_iter()
            .map(|candidate| match candidate {
                Candidate::Ready { kind, .. } => kind,
                Candidate::Unresolved { kind, .. } => kind,
            })
            .collect();
        assert_eq!(kinds, vec![AuthKind::ApiKey, AuthKind::Account]);

        auth.connect(AuthKind::Account, "deepseek-account", || {
            Ok(AuthConnection {
                base_url: "https://account.example".to_owned(),
                reference: None,
                owner: None,
            })
        })
        .expect("connect");
        let routed = AuthRequest {
            route: Some("deepseek-account"),
            ..request(
                &both,
                Billing::Auto,
                Destination::Path("/v1/chat".to_owned()),
                &[],
            )
        };
        let kinds: Vec<_> = auth
            .candidates(&routed)
            .into_iter()
            .map(|candidate| match candidate {
                Candidate::Ready { kind, .. } => kind,
                Candidate::Unresolved { .. } => AuthKind::ApiKey,
            })
            .collect();
        assert_eq!(kinds, vec![AuthKind::Account, AuthKind::ApiKey]);
        assert_eq!(
            auth.route_kind(Some("deepseek-account")),
            Some(AuthKind::Account)
        );

        let error = auth
            .connect(AuthKind::Account, "other", || {
                Ok(AuthConnection {
                    base_url: OFFICIAL_BASE_URL.to_owned(),
                    reference: None,
                    owner: None,
                })
            })
            .expect_err("duplicate");
        assert_eq!(error.code, "DUPLICATE_CONNECTION");
        assert!(!error.to_string().contains("sk-"));
    }

    #[tokio::test]
    async fn authorize_sends_bearer_by_default_and_x_api_key_when_asked() {
        let store = Arc::new(MemoryCredentialSource::new());
        store.set(DEEPSEEK_API_KEY, "  sk-test  ").expect("key");
        let auth = DeepSeekAuth::new(store, None);
        let both = [AuthKind::ApiKey];
        let bearer = auth
            .authorize(&request(
                &both,
                Billing::Kind(AuthKind::ApiKey),
                Destination::Url("https://api.deepseek.com/v1/chat".to_owned()),
                &[],
            ))
            .await
            .expect("auth");
        let bearer = bearer.expect("credential");
        assert_eq!(bearer.headers[0].0, "authorization");
        assert_eq!(bearer.headers[0].1, "Bearer sk-test");

        let explicit = auth
            .authorize(&request(
                &both,
                Billing::Kind(AuthKind::ApiKey),
                Destination::Url("https://api.deepseek.com/v1/chat".to_owned()),
                &[ApiKeyHeader::XApiKey],
            ))
            .await
            .expect("auth")
            .expect("credential");
        assert_eq!(
            explicit.headers,
            vec![("x-api-key".to_owned(), "sk-test".to_owned())]
        );
    }

    #[tokio::test]
    async fn an_illegal_key_is_invalid_credential_and_omits_the_secret() {
        let store = Arc::new(MemoryCredentialSource::new());
        store.set(DEEPSEEK_API_KEY, "sk bad").expect("key");
        let auth = DeepSeekAuth::new(store, None);
        let Err(error) = auth
            .authorize(&request(
                &[AuthKind::ApiKey],
                Billing::Kind(AuthKind::ApiKey),
                Destination::Path("/v1/chat".to_owned()),
                &[ApiKeyHeader::Authorization],
            ))
            .await
        else {
            panic!("an illegal key must be INVALID_CREDENTIAL");
        };
        assert_eq!(error.code, "INVALID_CREDENTIAL");
        let text = error.to_string();
        assert!(text.contains("DEEPSEEK_API_KEY"));
        assert!(!text.contains("sk bad"));
    }

    #[tokio::test]
    async fn account_is_used_when_the_key_is_absent_and_the_origin_matches() {
        let store = Arc::new(MemoryCredentialSource::new());
        let origin = "http://127.0.0.1:9";
        store
            .write_record(
                ACCOUNT_GRANT_KEY,
                &CredentialRecord::grant(serde_json::json!({
                    "version": 1,
                    "token": "tok_visible",
                    "issuer": origin,
                })),
            )
            .expect("grant");
        let hub = Arc::new(Hub::with_transport(
            Some(origin.to_owned()),
            store.clone(),
            crate::credentials::account_rpc::AccountTransport {
                inference_origin: Some("http://127.0.0.1:9".to_owned()),
                ..crate::credentials::account_rpc::AccountTransport::default()
            },
        ));
        let auth = DeepSeekAuth::new(store, Some(hub));
        let connection = AuthConnection {
            base_url: origin.to_owned(),
            reference: None,
            owner: None,
        };
        let mut account_request = request(
            &[AuthKind::Account, AuthKind::ApiKey],
            Billing::Kind(AuthKind::Account),
            Destination::Url("http://127.0.0.1:9/v1/chat".to_owned()),
            &[],
        );
        account_request.account_connection = Some(connection);
        let authorization = auth
            .authorize(&account_request)
            .await
            .expect("auth")
            .expect("account");
        assert_eq!(authorization.kind, AuthKind::Account);
        assert_eq!(
            authorization.headers,
            vec![("x-dsh-auth-token".to_owned(), "tok_visible".to_owned())]
        );
        let missed = auth
            .authorize(&request(
                &[AuthKind::Account],
                Billing::Kind(AuthKind::Account),
                Destination::Url("https://api.deepseek.com/v1/chat".to_owned()),
                &[],
            ))
            .await
            .expect("other origin");
        assert!(missed.is_none());

        let chat = format!("{origin}/v1/chat");
        let inferred = scope(Arc::new(auth), authorize_inference(&chat, "", None))
            .await
            .expect("infer");
        assert_eq!(
            inferred.headers,
            vec![("x-dsh-auth-token".to_owned(), "tok_visible".to_owned())]
        );
        assert!(installed().is_none());
    }

    #[tokio::test]
    async fn a_connected_account_route_precedes_the_key_and_an_api_key_route_does_not() {
        let store = Arc::new(MemoryCredentialSource::new());
        store.set(DEEPSEEK_API_KEY, "sk-test").expect("key");
        let origin = "https://api.deepseek.com";
        store
            .write_record(
                ACCOUNT_GRANT_KEY,
                &CredentialRecord::grant(serde_json::json!({
                    "version": 1,
                    "token": "tok_visible",
                    "issuer": origin,
                })),
            )
            .expect("grant");
        let hub = Arc::new(Hub::with_transport(
            Some(origin.to_owned()),
            store.clone(),
            crate::credentials::account_rpc::AccountTransport::default(),
        ));
        let deployment = |base: &str| {
            let base = base.to_owned();
            move || {
                Ok(AuthConnection {
                    base_url: base.clone(),
                    reference: None,
                    owner: None,
                })
            }
        };
        let account_route = DeepSeekAuth::new(store.clone(), Some(Arc::clone(&hub)));
        account_route
            .connect(AuthKind::Account, "deepseek-account", deployment(origin))
            .expect("account route");
        let headers = scope(
            Arc::new(account_route),
            authorize_inference(
                "https://api.deepseek.com/v1/chat",
                "fallback",
                Some("deepseek-account"),
            ),
        )
        .await
        .expect("account first");
        assert_eq!(
            headers.headers,
            vec![("x-dsh-auth-token".to_owned(), "tok_visible".to_owned())]
        );

        let key_route = DeepSeekAuth::new(store, Some(hub));
        key_route
            .connect(AuthKind::ApiKey, "deepseek-official", deployment(origin))
            .expect("key route");
        let headers = scope(
            Arc::new(key_route),
            authorize_inference(
                "https://api.deepseek.com/v1/chat",
                "fallback",
                Some("deepseek-official"),
            ),
        )
        .await
        .expect("key only");
        assert_eq!(
            headers.headers,
            vec![("x-api-key".to_owned(), "sk-test".to_owned())]
        );
        assert!(installed().is_none());
    }

    #[tokio::test]
    async fn a_launch_base_origin_receives_the_account_token() {
        let store = Arc::new(MemoryCredentialSource::new());
        let platform = "https://platform.deepseek.com";
        let deployment = "http://127.0.0.1:9";
        store
            .write_record(
                ACCOUNT_GRANT_KEY,
                &CredentialRecord::grant(serde_json::json!({
                    "version": 1,
                    "token": "tok_visible",
                    "issuer": platform,
                })),
            )
            .expect("grant");
        let hub = Arc::new(Hub::with_transport(
            Some(platform.to_owned()),
            store.clone(),
            crate::credentials::account_rpc::AccountTransport::default(),
        ));
        let auth = DeepSeekAuth::new(store, Some(hub));
        auth.set_launch_base_url(Some(Some(deployment.to_owned())));
        let headers = scope(
            Arc::new(auth),
            authorize_inference(&format!("{deployment}/v1/chat"), "", None),
        )
        .await
        .expect("auth");
        assert_eq!(
            headers.headers,
            vec![("x-dsh-auth-token".to_owned(), "tok_visible".to_owned())]
        );
        assert!(installed().is_none());
    }
}
