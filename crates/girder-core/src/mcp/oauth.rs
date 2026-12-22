//! Host MCP OAuth browser authorization through the credentials authorization seam.
//!
//! Upstream `mcp-client/oauth.ts` registers a flow, notifies a browser URL, waits
//! for `/mcp/oauth/callback/{sha256(key)}`, exchanges the code, and commits a
//! grant. This module is that Host conversation. Missing origin, credential key,
//! or discoverable client configuration fails closed.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use crate::credentials::account::{CredentialRecord, CredentialSource};
use crate::credentials::authorization::{
    AuthorizationError, Flow, Interaction, Method, Notice, Prompt, Service, Session, Status,
};
use crate::mcp::config::{McpOAuthConfig, ServerConfig};

const CALLBACK_WAIT: Duration = Duration::from_secs(600);

/// Attempt view matching upstream `McpOAuthAttemptView`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptView {
    /// Attempt id.
    pub id: String,
    /// `starting` / `waiting-browser` / `exchanging` / `committing` / `authorized` / `cancelled` / `failed`.
    pub phase: String,
    /// Browser URL while waiting.
    pub authorization_url: Option<String>,
    /// Safe failure text.
    pub last_error: Option<String>,
}

struct Pending {
    expected_state: String,
    sender: Option<oneshot::Sender<Result<Callback, String>>>,
}

/// Authorization code delivered by the browser callback.
#[derive(Clone, Debug)]
pub struct Callback {
    /// Authorization code.
    pub code: String,
    /// Optional issuer.
    pub iss: Option<String>,
}

struct LiveAttempt {
    view: AttemptView,
    key: String,
}

/// Process hub for MCP OAuth callbacks and origin.
#[derive(Default)]
pub struct Hub {
    origin: Mutex<Option<String>>,
    slots: Mutex<BTreeMap<String, Pending>>,
    attempts: Mutex<BTreeMap<String, LiveAttempt>>,
}

static HUB: Mutex<Option<Arc<Hub>>> = Mutex::new(None);

/// Installs the process hub.
pub fn install(hub: Arc<Hub>) {
    *HUB.lock().unwrap_or_else(PoisonError::into_inner) = Some(hub);
}

/// The installed hub, if any.
#[must_use]
pub fn installed() -> Option<Arc<Hub>> {
    HUB.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Publishes the HTTP origin used to build redirect URIs.
pub fn publish_origin(origin: impl Into<String>) {
    let hub = installed().unwrap_or_else(|| {
        let hub = Arc::new(Hub::new());
        install(Arc::clone(&hub));
        hub
    });
    *hub.origin.lock().unwrap_or_else(PoisonError::into_inner) = Some(origin.into());
}

impl Hub {
    /// Empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Current origin, if published.
    #[must_use]
    pub fn origin(&self) -> Option<String> {
        self.origin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Registers a pending callback under `sha256(credentialKey)`.
    pub fn register(
        &self,
        key_hash: &str,
        state: &str,
    ) -> oneshot::Receiver<Result<Callback, String>> {
        let (tx, rx) = oneshot::channel();
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                key_hash.to_owned(),
                Pending {
                    expected_state: state.to_owned(),
                    sender: Some(tx),
                },
            );
        rx
    }

    /// Drops a pending callback.
    pub fn unregister(&self, key_hash: &str) {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key_hash);
    }

    /// Completes a callback. The code is not copied into the error.
    ///
    /// # Errors
    ///
    /// Unknown hash, state mismatch, or empty code.
    pub fn complete(
        &self,
        key_hash: &str,
        state: &str,
        code: Option<&str>,
        iss: Option<String>,
        error: Option<&str>,
    ) -> Result<(), String> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = slots.get_mut(key_hash) else {
            return Err("mcp oauth: no pending callback".to_owned());
        };
        if slot.expected_state.len() != state.len()
            || slot.expected_state.as_bytes() != state.as_bytes()
        {
            return Err("mcp oauth: state mismatch".to_owned());
        }
        let sender = slot.sender.take();
        slots.remove(key_hash);
        drop(slots);
        if let Some(code) = code.filter(|code| !code.is_empty()) {
            if let Some(tx) = sender {
                let _ = tx.send(Ok(Callback {
                    code: code.to_owned(),
                    iss,
                }));
            }
            return Ok(());
        }
        if let Some(tx) = sender {
            let _ = tx.send(Err(error.unwrap_or("oauth_error").to_owned()));
        }
        Err("mcp oauth: authorization was rejected".to_owned())
    }

    fn set_attempt(&self, name: &str, key: &str, view: AttemptView) {
        self.attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                name.to_owned(),
                LiveAttempt {
                    view,
                    key: key.to_owned(),
                },
            );
    }

    /// Last attempt view for `name`.
    #[must_use]
    pub fn attempt(&self, name: &str) -> Option<AttemptView> {
        self.attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(|live| live.view.clone())
    }

    fn attempt_key(&self, name: &str) -> Option<(AttemptView, String)> {
        self.attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .map(|live| (live.view.clone(), live.key.clone()))
    }
}

/// Hex SHA-256 of the credential key, matching upstream callback path.
#[must_use]
pub fn callback_key_hash(credential_key: &str) -> String {
    hex::encode(Sha256::digest(credential_key.as_bytes()))
}

/// Answers a core-owned callback. `None` means this hash is not a core attempt.
#[must_use]
pub fn complete_http(
    key_hash: &str,
    state: &str,
    code: Option<&str>,
    iss: Option<String>,
    error: Option<&str>,
) -> Option<bool> {
    let hub = installed()?;
    let known = hub
        .slots
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains_key(key_hash);
    if !known {
        return None;
    }
    Some(hub.complete(key_hash, state, code, iss, error).is_ok())
}

/// Starts explicit MCP OAuth through `authorization.registerFlow` + `begin`.
///
/// # Errors
///
/// Missing authorization seam, origin, credential key, or discovery/client.
pub fn start_authorization(
    server: &ServerConfig,
    store: Arc<dyn CredentialSource>,
) -> Result<AttemptView, String> {
    let Some(oauth) = server.oauth.clone() else {
        return Err("MCP OAuth is not configured for this server".to_owned());
    };
    let Some(key) = oauth.credential_key.clone().filter(|key| !key.is_empty()) else {
        return Err("MCP OAuth requires oauth.credentialKey".to_owned());
    };
    let Some(url) = server.url.clone() else {
        return Err("MCP OAuth requires a Streamable HTTP url".to_owned());
    };
    let Some(service) = crate::credentials::authorization::installed() else {
        return Err("Starting MCP OAuth requires the authorization service".to_owned());
    };
    let hub = installed().unwrap_or_else(|| {
        let hub = Arc::new(Hub::new());
        install(Arc::clone(&hub));
        hub
    });
    let Some(origin) = hub.origin() else {
        return Err("Starting MCP OAuth requires a published callback origin".to_owned());
    };
    if let Some(view) = hub.attempt(&server.name)
        && matches!(
            view.phase.as_str(),
            "starting" | "waiting-browser" | "exchanging" | "committing"
        )
    {
        return Ok(view);
    }
    let id = format!("mcp-oauth-{}", crate::now_millis());
    hub.set_attempt(
        &server.name,
        &key,
        AttemptView {
            id: id.clone(),
            phase: "starting".to_owned(),
            authorization_url: None,
            last_error: None,
        },
    );
    service.unregister(&key);
    let flow = Arc::new(McpOAuthFlow {
        key: key.clone(),
        label: server.name.clone(),
        server_url: url,
        oauth,
        origin,
        store: Arc::clone(&store),
        hub: Arc::clone(&hub),
        server_name: server.name.clone(),
        attempt_id: id.clone(),
    });
    service.register_flow(flow).map_err(|error| error.message)?;
    let begin_service = Arc::clone(&service);
    let begin_key = key.clone();
    let worker = std::thread::spawn(move || {
        begin_service.begin(&begin_key, Some("oauth"), Arc::new(SilentDecline), None)
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(view) = hub.attempt(&server.name)
            && (view.authorization_url.is_some()
                || matches!(view.phase.as_str(), "failed" | "cancelled" | "authorized"))
        {
            if view.phase == "failed" {
                service.unregister(&key);
                let _ = worker.join();
                return Err(view
                    .last_error
                    .unwrap_or_else(|| "MCP OAuth authorization failed".to_owned()));
            }
            let waiter_hub = Arc::clone(&hub);
            let waiter_name = server.name.clone();
            let waiter_key = key.clone();
            std::thread::spawn(move || {
                let outcome = worker.join();
                let phase = match outcome {
                    Ok(Ok(Status::Authorized)) => "authorized",
                    Ok(Ok(Status::Cancelled)) => "cancelled",
                    _ => "failed",
                };
                waiter_hub.set_attempt(
                    &waiter_name,
                    &waiter_key,
                    AttemptView {
                        id,
                        phase: phase.to_owned(),
                        authorization_url: None,
                        last_error: None,
                    },
                );
                if let Some(service) = crate::credentials::authorization::installed() {
                    service.unregister(&waiter_key);
                }
            });
            return Ok(view);
        }
        if Instant::now() >= deadline {
            service.cancel(&key);
            let _ = worker.join();
            service.unregister(&key);
            return Err("MCP OAuth authorization did not publish a browser URL".to_owned());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct SilentDecline;

impl Interaction for SilentDecline {
    fn notify(&self, _notice: &Notice) {}
    fn prompt(
        &self,
        _prompt: &Prompt,
    ) -> Result<String, crate::credentials::authorization::Declined> {
        Err(crate::credentials::authorization::Declined)
    }
}

struct McpOAuthFlow {
    key: String,
    label: String,
    server_url: String,
    oauth: McpOAuthConfig,
    origin: String,
    store: Arc<dyn CredentialSource>,
    hub: Arc<Hub>,
    server_name: String,
    attempt_id: String,
}

impl Flow for McpOAuthFlow {
    fn key(&self) -> &str {
        &self.key
    }
    fn label(&self) -> &str {
        &self.label
    }
    fn methods(&self) -> &[Method] {
        static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
        METHODS.get_or_init(|| {
            vec![Method {
                id: "oauth".to_owned(),
                label: "OAuth".to_owned(),
            }]
        })
    }
    fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
        match self.run_inner(session) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.hub.set_attempt(
                    &self.server_name,
                    &self.key,
                    AttemptView {
                        id: self.attempt_id.clone(),
                        phase: "failed".to_owned(),
                        authorization_url: None,
                        last_error: Some(error.message.clone()),
                    },
                );
                Err(error)
            }
        }
    }
}

impl McpOAuthFlow {
    fn run_inner(&self, session: &Session) -> Result<(), AuthorizationError> {
        if !oauth_url_allowed(&self.server_url) {
            return Err(fail("MCP OAuth requires HTTPS except for loopback HTTP"));
        }
        let discovered = discover(&self.server_url, self.oauth.request_timeout_ms)
            .map_err(|error| fail(&error))?;
        let redirect = format!(
            "{}{}{}",
            self.origin.trim_end_matches('/'),
            "/mcp/oauth/callback/",
            callback_key_hash(&self.key)
        );
        let client_id = if let Some(configured) = self.oauth.client_id.clone() {
            configured
        } else if let Some(registered) = discovered.registration_endpoint.as_deref() {
            register_client(registered, &redirect, self.oauth.request_timeout_ms)
                .map_err(|error| fail(&error))?
        } else {
            return Err(fail(
                "MCP OAuth client configuration is missing; login is refused",
            ));
        };
        let verifier = base64url(&random_bytes(32).map_err(|error| fail(&error))?);
        let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
        let state = base64url(&random_bytes(32).map_err(|error| fail(&error))?);
        let hash = callback_key_hash(&self.key);
        let receiver = self.hub.register(&hash, &state);
        let mut authorize = format!(
            "{}{}response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256",
            discovered.authorization_endpoint,
            if discovered.authorization_endpoint.contains('?') {
                "&"
            } else {
                "?"
            },
            urlencoding_lite(&client_id),
            urlencoding_lite(&redirect),
            urlencoding_lite(&state),
            urlencoding_lite(&challenge),
        );
        if let Some(scope) = self.oauth.scope.as_deref().or(discovered.scope.as_deref()) {
            authorize.push_str("&scope=");
            authorize.push_str(&urlencoding_lite(scope));
        }
        if !oauth_url_allowed(&authorize) {
            self.hub.unregister(&hash);
            return Err(fail("MCP OAuth authorization URL is not allowed"));
        }
        session.notify(Notice {
            message: "Open this page to continue signing in.".to_owned(),
            url: Some(authorize.clone()),
            code: None,
        });
        self.hub.set_attempt(
            &self.server_name,
            &self.key,
            AttemptView {
                id: self.attempt_id.clone(),
                phase: "waiting-browser".to_owned(),
                authorization_url: Some(authorize),
                last_error: None,
            },
        );
        let callback = wait_for_callback(
            session,
            receiver,
            Duration::from_millis(self.oauth.authorization_timeout_ms.max(1)),
        )
        .inspect_err(|_| {
            self.hub.unregister(&hash);
        })?;
        self.hub.set_attempt(
            &self.server_name,
            &self.key,
            AttemptView {
                id: self.attempt_id.clone(),
                phase: "exchanging".to_owned(),
                authorization_url: None,
                last_error: None,
            },
        );
        let tokens = exchange(
            &discovered.token_endpoint,
            &client_id,
            &callback.code,
            &verifier,
            &redirect,
            self.oauth.request_timeout_ms,
        )
        .map_err(|error| fail(&error))?;
        let access = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        if access.is_empty() {
            return Err(fail("MCP OAuth token response had no access token"));
        }
        self.hub.set_attempt(
            &self.server_name,
            &self.key,
            AttemptView {
                id: self.attempt_id.clone(),
                phase: "committing".to_owned(),
                authorization_url: None,
                last_error: None,
            },
        );
        let grant = json!({
            "version": 1,
            "type": "mcp-oauth-grant",
            "id": self.attempt_id,
            "serverUrl": self.server_url,
            "issuer": discovered.issuer,
            "clientId": client_id,
            "configuredClientId": self.oauth.client_id,
            "configuredScope": self.oauth.scope,
            "tokens": tokens,
        });
        session.commit(CredentialRecord::grant(grant))?;
        let _ = &self.store;
        Ok(())
    }
}

struct Discovery {
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    issuer: String,
    scope: Option<String>,
}

fn discover(server_url: &str, timeout_ms: u64) -> Result<Discovery, String> {
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let server = server_url.to_owned();
    block_on(async move {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "MCP OAuth discovery client failed".to_owned())?;
        let response = http
            .get(&server)
            .header("accept", "application/json, text/event-stream")
            .send()
            .await
            .map_err(|_| "MCP OAuth discovery request failed".to_owned())?;
        let challenge = response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let resource_metadata = www_param(&challenge, "resource_metadata");
        let scope = www_param(&challenge, "scope");
        let metadata_url = if let Some(url) = resource_metadata {
            url
        } else {
            let parsed = url::Url::parse(&server)
                .map_err(|_| "MCP OAuth server URL is invalid".to_owned())?;
            let host = parsed.host_str().unwrap_or("localhost");
            let port = parsed
                .port()
                .map(|port| format!(":{port}"))
                .unwrap_or_default();
            format!(
                "{}://{host}{port}/.well-known/oauth-protected-resource",
                parsed.scheme()
            )
        };
        if !oauth_url_allowed(&metadata_url) {
            return Err("MCP OAuth metadata URL is not allowed".to_owned());
        }
        let metadata: Value = http
            .get(&metadata_url)
            .send()
            .await
            .map_err(|_| "MCP OAuth resource metadata request failed".to_owned())?
            .json()
            .await
            .map_err(|_| "MCP OAuth resource metadata was not JSON".to_owned())?;
        let issuer = metadata
            .get("authorization_servers")
            .and_then(Value::as_array)
            .and_then(|servers| servers.first())
            .and_then(Value::as_str)
            .or_else(|| metadata.get("issuer").and_then(Value::as_str))
            .ok_or_else(|| "MCP OAuth issuer is unavailable".to_owned())?
            .to_owned();
        if !oauth_url_allowed(&issuer) {
            return Err("MCP OAuth issuer URL is not allowed".to_owned());
        }
        let as_metadata_url = format!(
            "{}/.well-known/oauth-authorization-server",
            issuer.trim_end_matches('/')
        );
        let as_metadata: Value = http
            .get(&as_metadata_url)
            .send()
            .await
            .map_err(|_| "MCP OAuth authorization server metadata request failed".to_owned())?
            .json()
            .await
            .map_err(|_| "MCP OAuth authorization server metadata was not JSON".to_owned())?;
        let authorization_endpoint = as_metadata
            .get("authorization_endpoint")
            .and_then(Value::as_str)
            .ok_or_else(|| "MCP OAuth authorization endpoint is unavailable".to_owned())?
            .to_owned();
        let token_endpoint = as_metadata
            .get("token_endpoint")
            .and_then(Value::as_str)
            .ok_or_else(|| "MCP OAuth token endpoint is unavailable".to_owned())?
            .to_owned();
        let registration_endpoint = as_metadata
            .get("registration_endpoint")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if !oauth_url_allowed(&authorization_endpoint) || !oauth_url_allowed(&token_endpoint) {
            return Err("MCP OAuth endpoints must be HTTPS or loopback HTTP".to_owned());
        }
        Ok(Discovery {
            authorization_endpoint,
            token_endpoint,
            registration_endpoint,
            issuer,
            scope,
        })
    })
}

fn register_client(endpoint: &str, redirect: &str, timeout_ms: u64) -> Result<String, String> {
    if !oauth_url_allowed(endpoint) {
        return Err("MCP OAuth registration endpoint is not allowed".to_owned());
    }
    let endpoint = endpoint.to_owned();
    let redirect = redirect.to_owned();
    let timeout = Duration::from_millis(timeout_ms.max(1));
    block_on(async move {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "MCP OAuth registration client failed".to_owned())?;
        let response = http
            .post(&endpoint)
            .json(&json!({
                "client_name": "DeepSeek Harness",
                "redirect_uris": [redirect],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
            }))
            .send()
            .await
            .map_err(|_| "MCP OAuth client registration failed".to_owned())?;
        if !response.status().is_success() {
            return Err("MCP OAuth client registration failed".to_owned());
        }
        let body: Value = response
            .json()
            .await
            .map_err(|_| "MCP OAuth client registration was not JSON".to_owned())?;
        body.get("client_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| "MCP OAuth client registration returned no client_id".to_owned())
    })
}

fn exchange(
    token_url: &str,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect: &str,
    timeout_ms: u64,
) -> Result<Value, String> {
    let token_url = token_url.to_owned();
    let body = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        urlencoding_lite(code),
        urlencoding_lite(redirect),
        urlencoding_lite(client_id),
        urlencoding_lite(verifier),
    );
    let timeout = Duration::from_millis(timeout_ms.max(1));
    block_on(async move {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "MCP OAuth token client failed".to_owned())?;
        let response = http
            .post(&token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| "MCP OAuth token request failed".to_owned())?;
        if !response.status().is_success() {
            return Err("MCP OAuth token request failed".to_owned());
        }
        response
            .json()
            .await
            .map_err(|_| "MCP OAuth token response was not JSON".to_owned())
    })
}

fn wait_for_callback(
    session: &Session,
    mut receiver: oneshot::Receiver<Result<Callback, String>>,
    wait: Duration,
) -> Result<Callback, AuthorizationError> {
    let deadline = Instant::now() + wait;
    loop {
        if session.cancel.is_cancelled() {
            return Err(AuthorizationError {
                code: "CANCELLED",
                message: "authorization attempt is no longer active".to_owned(),
            });
        }
        match receiver.try_recv() {
            Ok(Ok(callback)) => return Ok(callback),
            Ok(Err(message)) => return Err(fail(&message)),
            Err(oneshot::error::TryRecvError::Closed) => {
                return Err(fail("MCP OAuth callback closed before a code arrived"));
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(fail("MCP OAuth authorization timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn www_param(header: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=");
    let start = header.find(&needle)? + needle.len();
    let rest = &header[start..];
    let value = if let Some(stripped) = rest.strip_prefix('"') {
        stripped.split('"').next().unwrap_or("")
    } else {
        rest.split([',', ' ']).next().unwrap_or("")
    };
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn oauth_url_allowed(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    if url.scheme() == "https" {
        return url.host_str().is_some();
    }
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

fn fail(message: &str) -> AuthorizationError {
    AuthorizationError {
        code: "NOT_COMMITTED",
        message: message.to_owned(),
    }
}

fn block_on<T: Send>(future: impl std::future::Future<Output = T> + Send) -> T {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("oauth runtime")
                    .block_on(future)
            })
            .join()
            .unwrap_or_else(|_| panic!("oauth worker panicked"))
    })
}

fn random_bytes(len: usize) -> Result<Vec<u8>, String> {
    let mut bytes = vec![0_u8; len];
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|_| "MCP OAuth entropy source is unavailable".to_owned())?;
    std::io::Read::read_exact(&mut file, &mut bytes)
        .map_err(|_| "MCP OAuth entropy source is unavailable".to_owned())?;
    Ok(bytes)
}

fn base64url(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let chunk = u32::from(bytes[index]) << 16
            | u32::from(bytes[index + 1]) << 8
            | u32::from(bytes[index + 2]);
        for shift in [18, 12, 6, 0] {
            out.push(TABLE[((chunk >> shift) & 0x3f) as usize] as char);
        }
        index += 3;
    }
    if index < bytes.len() {
        let remain = bytes.len() - index;
        let chunk = if remain == 1 {
            u32::from(bytes[index]) << 16
        } else {
            u32::from(bytes[index]) << 16 | u32::from(bytes[index + 1]) << 8
        };
        out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        if remain == 2 {
            out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        }
    }
    out
}

fn urlencoding_lite(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Connector-configured OAuth (Linear / Notion / Docs) as an authorization flow.
pub struct ConnectorFlow {
    /// Credential record key.
    pub key: String,
    /// Connector short name.
    pub connector: String,
    /// OAuth registry holding the client.
    pub oauth: Arc<crate::connector_oauth::OAuthRegistry>,
    /// Store used only to satisfy the flow; commit writes through the session.
    pub store: Arc<dyn CredentialSource>,
    url: Mutex<Option<String>>,
}

impl ConnectorFlow {
    /// Builds a flow for one connector credential.
    #[must_use]
    pub fn new(
        key: String,
        connector: String,
        oauth: Arc<crate::connector_oauth::OAuthRegistry>,
        store: Arc<dyn CredentialSource>,
    ) -> Self {
        Self {
            key,
            connector,
            oauth,
            store,
            url: Mutex::new(None),
        }
    }

    /// Browser URL published by the running attempt.
    #[must_use]
    pub fn authorization_url(&self) -> Option<String> {
        self.url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl Flow for ConnectorFlow {
    fn key(&self) -> &str {
        &self.key
    }
    fn label(&self) -> &str {
        &self.connector
    }
    fn methods(&self) -> &[Method] {
        static METHODS: std::sync::OnceLock<Vec<Method>> = std::sync::OnceLock::new();
        METHODS.get_or_init(|| {
            vec![Method {
                id: "oauth".to_owned(),
                label: "OAuth".to_owned(),
            }]
        })
    }
    fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
        if !self.oauth.is_configured(&self.connector) {
            return Err(fail(
                "MCP OAuth client configuration is missing; login is refused",
            ));
        }
        let state = base64url(&random_bytes(32).map_err(|error| fail(&error))?);
        let (url, receiver) = self
            .oauth
            .begin_session(&self.connector, &state)
            .map_err(|error| fail(&error))?;
        *self.url.lock().unwrap_or_else(PoisonError::into_inner) = Some(url.clone());
        session.notify(Notice {
            message: "Open this page to continue signing in.".to_owned(),
            url: Some(url),
            code: None,
        });
        let code = wait_connector_code(session, receiver)?;
        let oauth = Arc::clone(&self.oauth);
        let connector = self.connector.clone();
        let token = block_on(async move { oauth.exchange_code(&connector, &code).await })
            .map_err(|error| fail(&error))?;
        session.commit(CredentialRecord::grant(json!({
            "version": 1,
            "connector": self.connector,
            "token": token,
        })))?;
        let _ = &self.store;
        Ok(())
    }
}

fn wait_connector_code(
    session: &Session,
    mut receiver: oneshot::Receiver<Result<String, String>>,
) -> Result<String, AuthorizationError> {
    let deadline = Instant::now() + CALLBACK_WAIT;
    loop {
        if session.cancel.is_cancelled() {
            return Err(AuthorizationError {
                code: "CANCELLED",
                message: "authorization attempt is no longer active".to_owned(),
            });
        }
        match receiver.try_recv() {
            Ok(Ok(code)) => return Ok(code),
            Ok(Err(message)) => return Err(fail(&message)),
            Err(oneshot::error::TryRecvError::Closed) => {
                return Err(fail("MCP OAuth callback closed before a code arrived"));
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(fail("MCP OAuth authorization timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Cancels a matching attempt. A stale id is ignored.
///
/// # Errors
///
/// Missing authorization seam.
pub fn cancel_authorization(name: &str, id: &str) -> Result<(), String> {
    let Some(hub) = installed() else {
        return Ok(());
    };
    let Some((view, key)) = hub.attempt_key(name) else {
        return Ok(());
    };
    if view.id != id {
        return Ok(());
    }
    if let Some(service) = crate::credentials::authorization::installed() {
        service.cancel(&key);
    }
    hub.set_attempt(
        name,
        &key,
        AttemptView {
            id: view.id,
            phase: "cancelled".to_owned(),
            authorization_url: None,
            last_error: None,
        },
    );
    Ok(())
}

/// Deletes the stored grant after cancelling any in-flight attempt.
///
/// # Errors
///
/// Missing OAuth configuration, credential key, or credentials provider.
pub fn sign_out(server: &ServerConfig, store: &dyn CredentialSource) -> Result<(), String> {
    let Some(oauth) = server.oauth.as_ref() else {
        return Err("MCP OAuth is not configured for this server".to_owned());
    };
    let Some(key) = oauth
        .credential_key
        .as_deref()
        .filter(|key| !key.is_empty())
    else {
        return Err("MCP OAuth requires oauth.credentialKey".to_owned());
    };
    if let Some(hub) = installed()
        && let Some((view, _)) = hub.attempt_key(&server.name)
    {
        let _ = cancel_authorization(&server.name, &view.id);
        if let Some(service) = crate::credentials::authorization::installed() {
            service.unregister(key);
        }
    }
    store.delete_record(key).map(|_| ()).map_err(|error| error)
}

/// Starts connector MCP OAuth through the authorization seam.
///
/// # Errors
///
/// Missing seam, unconfigured client, or a flow that never published a URL.
pub fn start_connector_authorization(
    key: &str,
    connector: &str,
    oauth: Arc<crate::connector_oauth::OAuthRegistry>,
    store: Arc<dyn CredentialSource>,
) -> Result<
    (
        Arc<ConnectorFlow>,
        std::thread::JoinHandle<Result<Status, AuthorizationError>>,
    ),
    String,
> {
    let Some(service) = crate::credentials::authorization::installed() else {
        return Err("Starting MCP OAuth requires the authorization service".to_owned());
    };
    if !oauth.is_configured(connector) {
        return Err(format!(
            "connector/not-authorized: this deployment has no OAuth client for `{connector}`"
        ));
    }
    service.unregister(key);
    let flow = Arc::new(ConnectorFlow::new(
        key.to_owned(),
        connector.to_owned(),
        oauth,
        store,
    ));
    service
        .register_flow(Arc::clone(&flow) as Arc<dyn Flow>)
        .map_err(|error| error.message)?;
    let begin_service = Arc::clone(&service);
    let begin_key = key.to_owned();
    let worker = std::thread::spawn(move || {
        begin_service.begin(&begin_key, Some("oauth"), Arc::new(SilentDecline), None)
    });
    Ok((flow, worker))
}

#[allow(dead_code)]
fn _service_type_check(_: &Service) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::MemoryCredentialSource;
    use crate::credentials::authorization::Service;

    fn http_server(oauth: Option<McpOAuthConfig>) -> ServerConfig {
        ServerConfig {
            name: "linear".to_owned(),
            command: String::new(),
            args: Vec::new(),
            url: Some("https://mcp.example.test".to_owned()),
            headers: Default::default(),
            oauth,
            env: Default::default(),
            tool_loading: crate::mcp::ToolLoading::Eager,
            enabled: true,
        }
    }

    #[test]
    fn start_authorization_fails_closed_without_origin() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Arc::new(Service::new(Arc::clone(&store)));
        crate::credentials::authorization::install(Arc::clone(&service));
        install(Arc::new(Hub::new()));
        let err = start_authorization(
            &http_server(Some(McpOAuthConfig {
                credential_key: Some("mcp-client/linear".to_owned()),
                ..McpOAuthConfig::default()
            })),
            store,
        )
        .expect_err("origin required");
        assert!(err.contains("origin"), "{err}");
        assert!(!err.contains("secret"));
    }

    #[test]
    fn start_authorization_fails_closed_without_credential_key() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Arc::new(Service::new(Arc::clone(&store)));
        crate::credentials::authorization::install(service);
        install(Arc::new(Hub::new()));
        publish_origin("http://127.0.0.1:9");
        let err = start_authorization(&http_server(Some(McpOAuthConfig::default())), store)
            .expect_err("credential key required");
        assert!(err.contains("credentialKey"), "{err}");
    }

    #[test]
    fn sign_out_deletes_the_grant_without_logging_it() {
        let store = MemoryCredentialSource::new();
        store
            .write_record(
                "mcp-client/linear",
                &CredentialRecord::grant(json!({
                    "tokens": { "access_token": "fake-mcp-grant" }
                })),
            )
            .expect("grant");
        sign_out(
            &http_server(Some(McpOAuthConfig {
                credential_key: Some("mcp-client/linear".to_owned()),
                ..McpOAuthConfig::default()
            })),
            &store,
        )
        .expect("sign out");
        assert!(
            store
                .read_record("mcp-client/linear")
                .expect("read")
                .is_none()
        );
    }
}
