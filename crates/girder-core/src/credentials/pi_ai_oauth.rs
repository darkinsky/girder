//! Host OAuth login for pi-ai providers that ship `models.login`.
//!
//! The conversation matches upstream `llm-pi-ai/login.ts`: `authorization.begin`
//! runs the flow, the flow notifies a browser URL, the callback returns a code,
//! and the grant record is committed. Client configuration comes from the
//! environment; a missing client fails closed. Secrets are never hardcoded.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::oneshot;

use super::account::{CredentialRecord, CredentialSource};
use super::authorization::{AuthorizationError, Flow, Method, Notice, Prompt, Session};

/// Providers whose catalog login includes OAuth, excluding `openai` (needs an
/// installation id the Host does not keep). Matches installed pi-ai `auth.oauth`.
const OAUTH_PROVIDERS: &[&str] = &[
    "anthropic",
    "github-copilot",
    "kimi-coding",
    "meta",
    "openai-codex",
    "openrouter",
    "radius",
    "xai",
];

/// OAuth-only catalog providers: no api-key method is offered.
const OAUTH_ONLY: &[&str] = &["openai-codex"];

/// How long a browser callback may take.
const CALLBACK_WAIT: Duration = Duration::from_secs(600);

/// Client configuration for one pi-ai OAuth login. Secrets stay in this struct.
#[derive(Clone)]
pub struct ClientConfig {
    /// Public client id.
    pub client_id: String,
    /// Optional client secret. Empty for a public client.
    pub client_secret: String,
    /// Authorization endpoint.
    pub authorize_url: String,
    /// Token endpoint.
    pub token_url: String,
    /// Redirect URI registered with the provider.
    pub redirect_uri: String,
    /// Space-separated scopes.
    pub scopes: String,
}

impl std::fmt::Debug for ClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientConfig")
            .field("client_id", &self.client_id)
            .field("authorize_url", &self.authorize_url)
            .field("token_url", &self.token_url)
            .field("redirect_uri", &self.redirect_uri)
            .finish_non_exhaustive()
    }
}

struct Pending {
    provider: String,
    sender: Option<oneshot::Sender<Result<String, String>>>,
}

/// Process hub for pi-ai OAuth browser callbacks.
#[derive(Default)]
pub struct Hub {
    pending: Mutex<BTreeMap<String, Pending>>,
    clients: Mutex<BTreeMap<String, ClientConfig>>,
}

static HUB: Mutex<Option<Arc<Hub>>> = Mutex::new(None);

/// Installs the process hub, loading client configuration from the environment.
pub fn install_hub(hub: Arc<Hub>) {
    *HUB.lock().unwrap_or_else(PoisonError::into_inner) = Some(hub);
}

/// The installed hub, if any.
#[must_use]
pub fn hub() -> Option<Arc<Hub>> {
    HUB.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Whether `provider` offers an OAuth login method.
#[must_use]
pub fn offers_oauth(provider: &str) -> bool {
    OAUTH_PROVIDERS.contains(&provider)
}

/// Whether `provider` offers only OAuth.
#[must_use]
pub fn oauth_only(provider: &str) -> bool {
    OAUTH_ONLY.contains(&provider)
}

impl Hub {
    /// Empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Loads `GIRDER_PI_AI_<PROVIDER>_OAUTH_*`. Incomplete entries stay absent.
    pub fn load_from_env(&self) {
        for provider in OAUTH_PROVIDERS {
            if let Some(config) = client_from_env(provider) {
                self.register_client(provider, config);
            }
        }
    }

    /// Registers or replaces one provider's client.
    pub fn register_client(&self, provider: &str, config: ClientConfig) {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(provider.to_owned(), config);
    }

    /// Client configuration, if the deployment supplied one.
    #[must_use]
    pub fn client(&self, provider: &str) -> Option<ClientConfig> {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(provider)
            .cloned()
    }

    fn begin_pending(
        &self,
        provider: &str,
        state: &str,
    ) -> oneshot::Receiver<Result<String, String>> {
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                state.to_owned(),
                Pending {
                    provider: provider.to_owned(),
                    sender: Some(tx),
                },
            );
        rx
    }

    /// Completes a callback. The code is not copied into the error.
    ///
    /// # Errors
    ///
    /// Unknown state, empty code, or provider mismatch.
    pub fn complete(&self, state: &str, code: &str) -> Result<String, String> {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(mut entry) = pending.remove(state) else {
            return Err("pi-ai oauth: unknown or expired state".to_owned());
        };
        let acceptable =
            !code.is_empty() && code.len() <= 2048 && !code.chars().any(char::is_control);
        if let Some(tx) = entry.sender.take() {
            let sent = if acceptable {
                Ok(code.to_owned())
            } else {
                Err("pi-ai oauth: authorization code was rejected".to_owned())
            };
            let _ = tx.send(sent);
        }
        if acceptable {
            Ok(entry.provider)
        } else {
            Err("pi-ai oauth: authorization code was rejected".to_owned())
        }
    }
}

/// Answers `GET /llm-pi-ai/oauth/callback`.
#[must_use]
pub fn http_callback(query: &str) -> (u16, &'static str) {
    let params = parse_query(query);
    let states = params.get("state").map(Vec::as_slice).unwrap_or(&[]);
    let codes = params.get("code").map(Vec::as_slice).unwrap_or(&[]);
    if states.len() != 1 || codes.len() != 1 || codes[0].is_empty() {
        return (400, CALLBACK_INCOMPLETE);
    }
    let Some(hub) = hub() else {
        return (404, CALLBACK_INCOMPLETE);
    };
    match hub.complete(&states[0], &codes[0]) {
        Ok(_) => (200, CALLBACK_RECEIVED),
        Err(_) => (410, CALLBACK_INCOMPLETE),
    }
}

const CALLBACK_RECEIVED: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>DSH</title></head><body><p>Authorization received. You can close this page.</p></body></html>";
const CALLBACK_INCOMPLETE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>DSH</title></head><body><p>Authorization was not completed. Return to DSH to try again.</p></body></html>";

/// One pi-ai provider login flow registered with the authorization seam.
pub struct LoginFlow {
    /// Provider id, for example `openai-codex`.
    pub provider: String,
    /// Credential record key `llm-pi-ai/<provider>`.
    pub key: String,
    /// Store used to re-commit an existing api-key record.
    pub store: Arc<dyn CredentialSource>,
    methods: Vec<Method>,
}

impl LoginFlow {
    /// Builds the flow for one addressable provider.
    #[must_use]
    pub fn new(provider: &str, key: String, store: Arc<dyn CredentialSource>) -> Self {
        let mut methods = Vec::new();
        if offers_oauth(provider) {
            methods.push(Method {
                id: "oauth".to_owned(),
                label: oauth_label(provider).to_owned(),
            });
        }
        if !oauth_only(provider) {
            methods.push(Method {
                id: "api-key".to_owned(),
                label: "Paste a key".to_owned(),
            });
        }
        Self {
            provider: provider.to_owned(),
            key,
            store,
            methods,
        }
    }
}

impl Flow for LoginFlow {
    fn key(&self) -> &str {
        &self.key
    }
    fn label(&self) -> &str {
        &self.provider
    }
    fn methods(&self) -> &[Method] {
        &self.methods
    }
    fn run(&self, session: &Session) -> Result<(), AuthorizationError> {
        if session.method == "oauth" {
            return run_oauth(&self.provider, session);
        }
        run_api_key(&self.key, &self.provider, self.store.as_ref(), session)
    }
}

fn oauth_label(provider: &str) -> &'static str {
    match provider {
        "openai-codex" => "Sign in with ChatGPT",
        "anthropic" => "Sign in with Anthropic",
        "github-copilot" => "Sign in with GitHub",
        "openrouter" => "Sign in with OpenRouter",
        "kimi-coding" => "Sign in with Kimi Code",
        "meta" => "Sign in with Meta",
        "xai" => "Sign in with SuperGrok or X Premium",
        "radius" => "Sign in with Radius",
        _ => "Sign in",
    }
}

fn run_api_key(
    key: &str,
    label: &str,
    store: &dyn CredentialSource,
    session: &Session,
) -> Result<(), AuthorizationError> {
    if let Ok(Some(record)) = store.read_record(key)
        && record.kind == "api-key"
    {
        return session.commit(record);
    }
    let typed = session
        .prompt(Prompt::Secret {
            message: format!("Paste the API key for {label}"),
        })
        .map_err(|_| AuthorizationError {
            code: "DECLINED",
            message: "the authorization prompt was declined".to_owned(),
        })?;
    if typed.is_empty() {
        return Err(AuthorizationError {
            code: "NOT_COMMITTED",
            message: "an empty API key cannot be stored".to_owned(),
        });
    }
    session.commit(CredentialRecord::api_key(Some(typed), BTreeMap::new()))
}

fn run_oauth(provider: &str, session: &Session) -> Result<(), AuthorizationError> {
    let Some(hub) = hub() else {
        return Err(fail_closed("pi-ai OAuth hub is not installed"));
    };
    let Some(client) = hub.client(provider) else {
        return Err(fail_closed(
            "pi-ai OAuth client configuration is missing; login is refused",
        ));
    };
    if !oauth_url_allowed(&client.authorize_url) || !oauth_url_allowed(&client.token_url) {
        return Err(fail_closed(
            "pi-ai OAuth endpoints must be HTTPS or loopback HTTP",
        ));
    }
    let verifier = base64url(&random_bytes(32).map_err(|error| fail_closed(&error))?);
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    let state = base64url(&random_bytes(32).map_err(|error| fail_closed(&error))?);
    let receiver = hub.begin_pending(provider, &state);
    let url = authorize_url(&client, &challenge, &state);
    session.notify(Notice {
        message: "Open this page to continue signing in.".to_owned(),
        url: Some(url),
        code: None,
    });
    let code = wait_for_code(session, receiver)?;
    if session.cancel.is_cancelled() {
        return Err(AuthorizationError {
            code: "CANCELLED",
            message: "authorization attempt is no longer active".to_owned(),
        });
    }
    session.notify(Notice {
        message: "Exchanging the code".to_owned(),
        url: None,
        code: None,
    });
    let tokens = exchange_code(&client, &code, &verifier).map_err(|error| fail_closed(&error))?;
    let access = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("");
    if access.is_empty() {
        return Err(fail_closed(
            "pi-ai OAuth token response had no access token",
        ));
    }
    let expires = tokens
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|secs| crate::now_millis().saturating_add(secs.saturating_mul(1000)));
    let mut payload = json!({
        "type": "oauth",
        "access": access,
    });
    if let Some(refresh) = tokens.get("refresh_token").and_then(Value::as_str) {
        payload["refresh"] = json!(refresh);
    }
    if let Some(expires) = expires {
        payload["expires"] = json!(expires);
    }
    session.commit(CredentialRecord::grant(payload))
}

fn wait_for_code(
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
            Ok(Err(message)) => return Err(fail_closed(&message)),
            Err(oneshot::error::TryRecvError::Closed) => {
                return Err(fail_closed(
                    "pi-ai OAuth callback closed before a code arrived",
                ));
            }
            Err(oneshot::error::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            return Err(fail_closed("pi-ai OAuth authorization timed out"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn authorize_url(client: &ClientConfig, challenge: &str, state: &str) -> String {
    format!(
        "{}{}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&code_challenge={}&code_challenge_method=S256",
        client.authorize_url,
        if client.authorize_url.contains('?') {
            "&"
        } else {
            "?"
        },
        urlencoding_lite(&client.client_id),
        urlencoding_lite(&client.redirect_uri),
        urlencoding_lite(&client.scopes),
        urlencoding_lite(state),
        urlencoding_lite(challenge),
    )
}

fn exchange_code(client: &ClientConfig, code: &str, verifier: &str) -> Result<Value, String> {
    let mut body = format!(
        "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
        urlencoding_lite(code),
        urlencoding_lite(&client.redirect_uri),
        urlencoding_lite(&client.client_id),
        urlencoding_lite(verifier),
    );
    if !client.client_secret.is_empty() {
        body.push_str("&client_secret=");
        body.push_str(&urlencoding_lite(&client.client_secret));
    }
    let token_url = client.token_url.clone();
    block_on(async move {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "pi-ai oauth: token client failed".to_owned())?;
        let response = http
            .post(&token_url)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .map_err(|_| "pi-ai oauth: token request failed".to_owned())?;
        if !response.status().is_success() {
            return Err("pi-ai oauth: token request failed".to_owned());
        }
        response
            .json::<Value>()
            .await
            .map_err(|_| "pi-ai oauth: token response was not JSON".to_owned())
    })
}

fn client_from_env(provider: &str) -> Option<ClientConfig> {
    let name = provider.replace('-', "_").to_ascii_uppercase();
    let client_id = env_nonempty(&format!("GIRDER_PI_AI_{name}_OAUTH_CLIENT_ID"))?;
    let authorize_url = env_oauth_url(&format!("GIRDER_PI_AI_{name}_OAUTH_AUTHORIZE_URL"))?;
    let token_url = env_oauth_url(&format!("GIRDER_PI_AI_{name}_OAUTH_TOKEN_URL"))?;
    let redirect_uri = env_oauth_url(&format!("GIRDER_PI_AI_{name}_OAUTH_REDIRECT_URI"))?;
    let client_secret =
        env_nonempty(&format!("GIRDER_PI_AI_{name}_OAUTH_CLIENT_SECRET")).unwrap_or_default();
    let scopes = std::env::var(format!("GIRDER_PI_AI_{name}_OAUTH_SCOPES")).unwrap_or_default();
    Some(ClientConfig {
        client_id,
        client_secret,
        authorize_url,
        token_url,
        redirect_uri,
        scopes,
    })
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_oauth_url(name: &str) -> Option<String> {
    let value = env_nonempty(name)?;
    oauth_url_allowed(&value).then_some(value)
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

fn fail_closed(message: &str) -> AuthorizationError {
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
        .map_err(|_| "pi-ai oauth: entropy source is unavailable".to_owned())?;
    std::io::Read::read_exact(&mut file, &mut bytes)
        .map_err(|_| "pi-ai oauth: entropy source is unavailable".to_owned())?;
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

fn parse_query(query: &str) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        out.entry(percent_decode(key))
            .or_default()
            .push(percent_decode(value));
    }
    out
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &value[index + 1..index + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(if bytes[index] == b'+' {
            b' '
        } else {
            bytes[index]
        });
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Access token stored in a pi-ai OAuth grant. Never logs the value.
#[must_use]
pub fn grant_access_token(record: &CredentialRecord) -> Option<String> {
    if record.kind != "grant" {
        return None;
    }
    record
        .payload
        .get("access")
        .or_else(|| record.payload.pointer("/tokens/access_token"))
        .or_else(|| record.payload.get("access_token"))
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::account::MemoryCredentialSource;
    use crate::credentials::authorization::{FixedInteraction, Service, Status};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    struct Capture {
        url: Mutex<Option<String>>,
    }

    impl crate::credentials::authorization::Interaction for Capture {
        fn notify(&self, notice: &Notice) {
            if let Some(url) = &notice.url {
                *self.url.lock().unwrap() = Some(url.clone());
            }
        }
        fn prompt(
            &self,
            _prompt: &Prompt,
        ) -> Result<String, crate::credentials::authorization::Declined> {
            Err(crate::credentials::authorization::Declined)
        }
    }

    fn spawn_token_server() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0_u8; 2048];
                let _ = stream.read(&mut buf);
                let body = r#"{"access_token":"fake-pi-access","refresh_token":"fake-pi-refresh","expires_in":3600}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (port, handle)
    }

    #[test]
    fn oauth_without_client_config_fails_closed() {
        install_hub(Arc::new(Hub::new()));
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(Arc::clone(&store));
        let key = "llm-pi-ai/openai-codex".to_owned();
        service
            .register_flow(Arc::new(LoginFlow::new("openai-codex", key.clone(), store)))
            .expect("register");
        let err = service
            .begin(
                &key,
                Some("oauth"),
                Arc::new(FixedInteraction {
                    answer: "unused".to_owned(),
                }),
                None,
            )
            .expect_err("fail closed");
        assert_eq!(err.code, "NOT_COMMITTED");
        assert!(!err.message.contains("secret"));
    }

    #[test]
    fn oauth_login_commits_a_grant_after_callback() {
        let (port, server) = spawn_token_server();
        let hub = Arc::new(Hub::new());
        hub.register_client(
            "openai-codex",
            ClientConfig {
                client_id: "cid-public".to_owned(),
                client_secret: String::new(),
                authorize_url: "https://auth.example.test/authorize".to_owned(),
                token_url: format!("http://127.0.0.1:{port}/token"),
                redirect_uri: "http://127.0.0.1/llm-pi-ai/oauth/callback".to_owned(),
                scopes: "openid".to_owned(),
            },
        );
        install_hub(Arc::clone(&hub));
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let service = Service::new(Arc::clone(&store));
        let key = "llm-pi-ai/openai-codex".to_owned();
        service
            .register_flow(Arc::new(LoginFlow::new(
                "openai-codex",
                key.clone(),
                Arc::clone(&store),
            )))
            .expect("register");
        let capture = Arc::new(Capture {
            url: Mutex::new(None),
        });
        let begin_capture = Arc::clone(&capture);
        let key_for_thread = key.clone();
        let worker = std::thread::spawn(move || {
            service.begin(&key_for_thread, Some("oauth"), begin_capture, None)
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut url = None;
        while Instant::now() < deadline {
            url = capture.url.lock().unwrap().clone();
            if url.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let url = url.expect("waiting-browser url");
        assert!(url.contains("client_id=cid-public"));
        assert!(!url.contains("fake-pi-access"));
        let state = url
            .split("state=")
            .nth(1)
            .expect("state")
            .split('&')
            .next()
            .expect("state value");
        hub.complete(state, "auth-code-fake").expect("callback");
        let status = worker.join().expect("join").expect("begin");
        assert_eq!(status, Status::Authorized);
        let record = store.read_record(&key).expect("read").expect("grant");
        assert_eq!(record.kind, "grant");
        assert_eq!(
            grant_access_token(&record).as_deref(),
            Some("fake-pi-access")
        );
        let _ = server.join();
    }

    #[test]
    fn openai_codex_offers_oauth_only() {
        let store: Arc<dyn CredentialSource> = Arc::new(MemoryCredentialSource::new());
        let flow = LoginFlow::new("openai-codex", "llm-pi-ai/openai-codex".to_owned(), store);
        assert_eq!(
            flow.methods()
                .iter()
                .map(|method| method.id.as_str())
                .collect::<Vec<_>>(),
            ["oauth"]
        );
    }
}
