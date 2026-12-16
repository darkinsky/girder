//! `remoteConnection.{status, create, loginUrl, cancel, pairingRequests, decidePairing}` Remote
//! methods and backing state machine for QR login invitations and anonymous browser pairing.
//!
//! Aligns with upstream `packages/client/remote-connection/src/{index,login-tickets,pairing-requests,types,pairing-types}.ts`.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::guard::access::Declaration;

pub const NAMESPACE: &str = "remoteConnection";
pub const STATUS_METHOD: &str = "status";
pub const CREATE_METHOD: &str = "create";
pub const LOGIN_URL_METHOD: &str = "loginUrl";
pub const CANCEL_METHOD: &str = "cancel";
pub const PAIRING_REQUESTS_METHOD: &str = "pairingRequests";
pub const DECIDE_PAIRING_METHOD: &str = "decidePairing";

pub const DEFAULT_TICKET_LIFETIME_MS: u64 = 120_000;
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_PAIRING_TTL_MS: u64 = 300_000;
pub const DEFAULT_PAIRING_MAX_REQUESTS: usize = 32;
pub const DEFAULT_PAIRING_INTERVAL_MS: u64 = 1_000;
pub const DEFAULT_PAIRING_POLL_MS: u64 = 2_000;

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

static ENTROPY_COUNTER: AtomicU64 = AtomicU64::new(1);

fn random_bytes(len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(&mut out).is_ok()
        {
            return out;
        }
    }
    let mut filled = 0;
    while filled < len {
        let mut hasher = Sha256::new();
        hasher.update(now_millis().to_le_bytes());
        hasher.update(std::process::id().to_le_bytes());
        hasher.update(
            ENTROPY_COUNTER
                .fetch_add(1, Ordering::Relaxed)
                .to_le_bytes(),
        );
        let digest = hasher.finalize();
        let take = (len - filled).min(digest.len());
        out[filled..filled + take].copy_from_slice(&digest[..take]);
        filled += take;
    }
    out
}

fn random_base64url_43() -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let now = now_millis();
    let mut out = String::with_capacity(43);
    for i in 0..43usize {
        let h = std::collections::hash_map::RandomState::new();
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = h.build_hasher();
        hasher.write_u64(now);
        hasher.write_usize(i);
        let idx = (hasher.finish() & 0x3f) as usize;
        out.push(ALPHABET[idx] as char);
    }
    out
}

fn random_hex(bytes: usize) -> String {
    let raw = random_bytes(bytes);
    let mut out = String::with_capacity(bytes * 2);
    for byte in raw {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn random_pairing_code() -> String {
    let raw = random_bytes(4);
    let n = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) % 1_000_000;
    format!("{:03}-{:03}", n / 1000, n % 1000)
}

/// Deployment availability for QR remote login.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteAvailability {
    Available,
    UnreachableHost,
    UntrustedHost,
}

impl RemoteAvailability {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::UnreachableHost => "unreachable-host",
            Self::UntrustedHost => "untrusted-host",
        }
    }
}

/// Lifecycle state of one QR login invitation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteLoginState {
    None,
    Pending,
    Used,
    Expired,
    Cancelled,
    Replaced,
}

impl RemoteLoginState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Pending => "pending",
            Self::Used => "used",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Replaced => "replaced",
        }
    }
}

/// Public pairing decision from an authenticated owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PairingDecision {
    Allow,
    Deny,
}

/// Outcome of `remoteConnection.decidePairing`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PairingDecisionResult {
    Approved,
    Denied,
    Unavailable,
}

impl PairingDecisionResult {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Anonymous polling outcome for `/pairing/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PairingStatus {
    Pending,
    Denied,
    Cancelled,
    Expired,
    SlowDown,
    Completed,
    Unavailable,
}

impl PairingStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Denied => "denied",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
            Self::SlowDown => "slow-down",
            Self::Completed => "completed",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug)]
struct TicketRecord {
    token: String,
    expires_at: u64,
    state: RemoteLoginState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PairingRecordState {
    Pending,
    Approved,
    Denied,
    Cancelled,
    Completed,
}

#[derive(Clone, Debug)]
struct PairingRecord {
    id: String,
    secret: String,
    code: String,
    authority: String,
    source_ip: Option<String>,
    expires_at: u64,
    last_polled_at: u64,
    state: PairingRecordState,
}

/// Returned to an anonymous browser creating a pairing request (`POST /pairing/request`).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingTicket {
    pub id: String,
    pub secret: String,
    pub code: String,
    pub authority: String,
    pub source_ip: Option<String>,
    pub expires_in_ms: u64,
    pub poll_interval_ms: u64,
}

/// Public row returned by `remoteConnection.pairingRequests`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPairingRequest {
    pub id: String,
    pub code: String,
    pub authority: String,
    pub source_ip: Option<String>,
    pub expires_in_ms: u64,
}

#[derive(Debug, Default)]
struct InnerState {
    current_ticket_id: Option<String>,
    tickets: HashMap<String, TicketRecord>,
    pairings: BTreeMap<String, PairingRecord>,
    last_pairing_created_at: u64,
}

/// Deployment configuration for [`RemoteConnectionService`].
#[derive(Clone, Debug)]
pub struct RemoteConnectionConfig {
    pub advertised_url: String,
    pub login_url: Option<String>,
    pub ticket_lifetime_ms: u64,
    pub poll_interval_ms: u64,
    pub pairing_ttl_ms: u64,
    pub pairing_max_requests: usize,
    pub pairing_interval_ms: u64,
    pub pairing_poll_interval_ms: u64,
    pub trusted_host: bool,
}

impl Default for RemoteConnectionConfig {
    fn default() -> Self {
        Self {
            advertised_url: "http://127.0.0.1:0/".to_owned(),
            login_url: None,
            ticket_lifetime_ms: DEFAULT_TICKET_LIFETIME_MS,
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            pairing_ttl_ms: DEFAULT_PAIRING_TTL_MS,
            pairing_max_requests: DEFAULT_PAIRING_MAX_REQUESTS,
            pairing_interval_ms: DEFAULT_PAIRING_INTERVAL_MS,
            pairing_poll_interval_ms: DEFAULT_PAIRING_POLL_MS,
            trusted_host: true,
        }
    }
}

/// Process-local QR invitation & browser pairing state machine shared between RPC and HTTP routes.
pub struct RemoteConnectionService {
    config: Mutex<RemoteConnectionConfig>,
    state: Mutex<InnerState>,
}

impl std::fmt::Debug for RemoteConnectionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteConnectionService").finish()
    }
}

impl Default for RemoteConnectionService {
    fn default() -> Self {
        Self::new(RemoteConnectionConfig::default())
    }
}

impl RemoteConnectionService {
    #[must_use]
    pub fn new(config: RemoteConnectionConfig) -> Self {
        Self {
            config: Mutex::new(config),
            state: Mutex::new(InnerState::default()),
        }
    }

    pub fn update_advertised_url(&self, advertised_url: String, login_url: Option<String>) {
        let mut cfg = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        cfg.advertised_url = advertised_url;
        cfg.login_url = login_url;
    }

    #[must_use]
    pub fn deployment(&self) -> (String, RemoteAvailability, bool) {
        let cfg = self.config.lock().unwrap_or_else(PoisonError::into_inner);
        let url = cfg.advertised_url.clone();
        let parsed = Url::parse(&url).ok();
        let host = parsed
            .as_ref()
            .and_then(Url::host_str)
            .unwrap_or("localhost");

        if host.ends_with(".localhost") || host == "[::]" || host == "::" || host == "0.0.0.0" {
            return (url, RemoteAvailability::UnreachableHost, false);
        }
        let login_url_allowed = cfg.trusted_host;
        let is_loopback = host.eq_ignore_ascii_case("localhost")
            || host == "[::1]"
            || host == "::1"
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        if is_loopback {
            return (url, RemoteAvailability::UnreachableHost, login_url_allowed);
        }
        let availability = if login_url_allowed {
            RemoteAvailability::Available
        } else {
            RemoteAvailability::UntrustedHost
        };
        (url, availability, login_url_allowed)
    }

    #[must_use]
    pub fn status(&self, id: Option<&str>) -> Value {
        let (url, availability, login_url_allowed) = self.deployment();
        let poll_interval_ms = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .poll_interval_ms;
        let ticket = self.ticket_state(id);
        json!({
            "url": url,
            "availability": availability.as_str(),
            "loginUrlAllowed": login_url_allowed,
            "ticket": ticket.as_str(),
            "pollIntervalMs": poll_interval_ms,
        })
    }

    #[must_use]
    pub fn ticket_state(&self, id: Option<&str>) -> RemoteLoginState {
        let Some(id) = id.filter(|s| !s.is_empty()) else {
            return RemoteLoginState::None;
        };
        let now = now_millis();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = state.tickets.get_mut(id) else {
            return RemoteLoginState::None;
        };
        if record.state == RemoteLoginState::Pending && now >= record.expires_at {
            record.state = RemoteLoginState::Expired;
        }
        record.state
    }

    pub fn create_ticket(&self) -> Result<Value, RemoteError> {
        let (base_url, availability, _) = self.deployment();
        if availability != RemoteAvailability::Available {
            return Err(RemoteError::Failed(format!(
                "remote-connection/unavailable: Configure a reachable, trusted URL before signing in remotely ({})",
                availability.as_str()
            )));
        }
        let lifetime_ms = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ticket_lifetime_ms;
        let now = now_millis();
        let id = format!("qr-{}", random_hex(12));
        let token = random_base64url_43();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev_id) = state.current_ticket_id.take()
            && let Some(prev) = state.tickets.get_mut(&prev_id)
            && prev.state == RemoteLoginState::Pending
        {
            prev.state = RemoteLoginState::Replaced;
        }
        state.tickets.insert(
            id.clone(),
            TicketRecord {
                token: token.clone(),
                expires_at: now.saturating_add(lifetime_ms),
                state: RemoteLoginState::Pending,
            },
        );
        state.current_ticket_id = Some(id.clone());

        let mut login_url = Url::parse(&base_url).map_err(|e| {
            RemoteError::Failed(format!("remote-connection/unavailable: invalid url: {e}"))
        })?;
        login_url.set_query(Some("login=qr"));
        login_url.set_fragment(Some(&format!("token={token}")));
        Ok(json!({
            "id": id,
            "url": login_url.as_str(),
            "lifetimeMs": lifetime_ms,
        }))
    }

    pub fn login_url(&self) -> Result<String, RemoteError> {
        let (_url, availability, login_url_allowed) = self.deployment();
        if availability != RemoteAvailability::Available && !login_url_allowed {
            return Err(RemoteError::Failed(format!(
                "remote-connection/unavailable: Configure a reachable, trusted URL before signing in remotely ({})",
                availability.as_str()
            )));
        }
        let login_url = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .login_url
            .clone();
        login_url.ok_or_else(|| {
            RemoteError::Failed(
                "remote-connection/token-unavailable: Token login is not enabled for this Host."
                    .to_owned(),
            )
        })
    }

    pub fn cancel_ticket(&self, id: &str) -> RemoteLoginState {
        let now = now_millis();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let is_current = state.current_ticket_id.as_deref() == Some(id);
        let Some(record) = state.tickets.get_mut(id) else {
            return RemoteLoginState::None;
        };
        if record.state == RemoteLoginState::Pending {
            if now >= record.expires_at {
                record.state = RemoteLoginState::Expired;
            } else if is_current {
                record.state = RemoteLoginState::Cancelled;
            }
        }
        record.state
    }

    /// Consumes a one-use QR login token (used by `POST /?login=qr` in `girder-rpc`).
    pub fn consume_ticket(&self, token: &str) -> bool {
        let now = now_millis();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(current_id) = state.current_ticket_id.clone() else {
            return false;
        };
        let Some(record) = state.tickets.get_mut(&current_id) else {
            return false;
        };
        if record.state != RemoteLoginState::Pending {
            return false;
        }
        if now >= record.expires_at {
            record.state = RemoteLoginState::Expired;
            return false;
        }
        if record.token != token {
            return false;
        }
        record.state = RemoteLoginState::Used;
        true
    }

    /// Lists pending pairing requests for the authenticated owner.
    #[must_use]
    pub fn pairing_requests(&self) -> Value {
        let now = now_millis();
        let poll_interval_ms = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pairing_poll_interval_ms;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.pairings.retain(|_, record| now < record.expires_at);
        let requests: Vec<PendingPairingRequest> = state
            .pairings
            .values()
            .filter(|record| record.state == PairingRecordState::Pending)
            .map(|record| PendingPairingRequest {
                id: record.id.clone(),
                code: record.code.clone(),
                authority: record.authority.clone(),
                source_ip: record.source_ip.clone(),
                expires_in_ms: record.expires_at.saturating_sub(now),
            })
            .collect();
        json!({
            "requests": requests,
            "pollIntervalMs": poll_interval_ms,
        })
    }

    /// Owner approves or denies a pending pairing request.
    #[must_use]
    pub fn decide_pairing(&self, id: &str, decision: PairingDecision) -> PairingDecisionResult {
        let now = now_millis();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = state.pairings.get_mut(id) else {
            return PairingDecisionResult::Unavailable;
        };
        if now >= record.expires_at {
            return PairingDecisionResult::Unavailable;
        }
        match record.state {
            PairingRecordState::Pending => match decision {
                PairingDecision::Allow => {
                    record.state = PairingRecordState::Approved;
                    PairingDecisionResult::Approved
                }
                PairingDecision::Deny => {
                    record.state = PairingRecordState::Denied;
                    PairingDecisionResult::Denied
                }
            },
            PairingRecordState::Approved => PairingDecisionResult::Approved,
            PairingRecordState::Denied => PairingDecisionResult::Denied,
            PairingRecordState::Cancelled | PairingRecordState::Completed => {
                PairingDecisionResult::Unavailable
            }
        }
    }

    /// Anonymous creation endpoint helper (`POST /pairing/request`).
    pub fn create_pairing_request(
        &self,
        authority: String,
        source_ip: Option<String>,
    ) -> Result<PairingTicket, &'static str> {
        self.create_pairing_request_with_credentials(
            authority,
            source_ip,
            format!("pair-{}", random_hex(12)),
            random_hex(24),
        )
    }

    /// Anonymous creation endpoint helper accepting applicant-supplied `(id, secret)`.
    pub fn create_pairing_request_with_credentials(
        &self,
        authority: String,
        source_ip: Option<String>,
        id: String,
        secret: String,
    ) -> Result<PairingTicket, &'static str> {
        let now = now_millis();
        let cfg = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.pairings.retain(|_, record| now < record.expires_at);
        if state.last_pairing_created_at > 0
            && now.saturating_sub(state.last_pairing_created_at) < cfg.pairing_interval_ms
        {
            return Err("rate-limited");
        }
        if state.pairings.len() >= cfg.pairing_max_requests {
            return Err("capacity-exceeded");
        }
        if state.pairings.contains_key(&id) {
            return Err("duplicate-id");
        }
        let code = random_pairing_code();
        let expires_at = now.saturating_add(cfg.pairing_ttl_ms);
        state.last_pairing_created_at = now;
        state.pairings.insert(
            id.clone(),
            PairingRecord {
                id: id.clone(),
                secret: secret.clone(),
                code: code.clone(),
                authority: authority.clone(),
                source_ip: source_ip.clone(),
                expires_at,
                last_polled_at: 0,
                state: PairingRecordState::Pending,
            },
        );
        Ok(PairingTicket {
            id,
            secret,
            code,
            authority,
            source_ip,
            expires_in_ms: cfg.pairing_ttl_ms,
            poll_interval_ms: cfg.pairing_poll_interval_ms,
        })
    }

    /// Anonymous status poll helper (`POST /pairing/status`). Returns `(status, should_issue_cookie)`.
    #[must_use]
    pub fn poll_pairing_status(
        &self,
        id: &str,
        secret: &str,
        authority: &str,
    ) -> (PairingStatus, bool) {
        let now = now_millis();
        let poll_interval_ms = self
            .config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pairing_poll_interval_ms;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = state.pairings.get_mut(id) else {
            return (PairingStatus::Unavailable, false);
        };
        if record.secret != secret || record.authority != authority {
            return (PairingStatus::Unavailable, false);
        }
        if now >= record.expires_at {
            return (PairingStatus::Expired, false);
        }
        if record.last_polled_at > 0
            && now.saturating_sub(record.last_polled_at) < poll_interval_ms
            && record.state == PairingRecordState::Pending
        {
            return (PairingStatus::SlowDown, false);
        }
        record.last_polled_at = now;
        match record.state {
            PairingRecordState::Pending => (PairingStatus::Pending, false),
            PairingRecordState::Denied => (PairingStatus::Denied, false),
            PairingRecordState::Cancelled => (PairingStatus::Cancelled, false),
            PairingRecordState::Completed => (PairingStatus::Completed, false),
            PairingRecordState::Approved => {
                record.state = PairingRecordState::Completed;
                (PairingStatus::Completed, true)
            }
        }
    }

    /// Anonymous cancel helper (`POST /pairing/cancel`).
    #[must_use]
    pub fn cancel_pairing_request(&self, id: &str, secret: &str) -> PairingStatus {
        let now = now_millis();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(record) = state.pairings.get_mut(id) else {
            return PairingStatus::Unavailable;
        };
        if record.secret != secret {
            return PairingStatus::Unavailable;
        }
        if now >= record.expires_at {
            return PairingStatus::Expired;
        }
        match record.state {
            PairingRecordState::Pending => {
                record.state = PairingRecordState::Cancelled;
                PairingStatus::Cancelled
            }
            PairingRecordState::Cancelled => PairingStatus::Cancelled,
            PairingRecordState::Denied => PairingStatus::Denied,
            PairingRecordState::Approved | PairingRecordState::Completed => {
                PairingStatus::Completed
            }
        }
    }
}

/// Registers all 6 `remoteConnection.*` Remote methods on `registry`.
pub fn register_remote_connection_methods(
    registry: &mut RemoteRegistry,
    service: &Arc<RemoteConnectionService>,
) {
    registry.declare(
        NAMESPACE,
        STATUS_METHOD,
        Declaration::read("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, STATUS_METHOD, move |call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move {
            let id = call.args.get("id").and_then(Value::as_str);
            Ok(svc.status(id))
        })
    });

    registry.declare(
        NAMESPACE,
        CREATE_METHOD,
        Declaration::write("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, CREATE_METHOD, move |_call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move { svc.create_ticket() })
    });

    registry.declare(
        NAMESPACE,
        LOGIN_URL_METHOD,
        Declaration::read("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, LOGIN_URL_METHOD, move |_call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move { svc.login_url().map(Value::String) })
    });

    registry.declare(
        NAMESPACE,
        CANCEL_METHOD,
        Declaration::write("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, CANCEL_METHOD, move |call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move {
            let id = call
                .args
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: CANCEL_METHOD.to_owned(),
                    message: "`id` is required".to_owned(),
                })?;
            Ok(Value::String(svc.cancel_ticket(id).as_str().to_owned()))
        })
    });

    registry.declare(
        NAMESPACE,
        PAIRING_REQUESTS_METHOD,
        Declaration::read("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(
        NAMESPACE,
        PAIRING_REQUESTS_METHOD,
        move |_call: RemoteCall| {
            let svc = Arc::clone(&svc);
            Box::pin(async move { Ok(svc.pairing_requests()) })
        },
    );

    registry.declare(
        NAMESPACE,
        DECIDE_PAIRING_METHOD,
        Declaration::write("remoteConnection"),
    );
    let svc = Arc::clone(service);
    registry.register(NAMESPACE, DECIDE_PAIRING_METHOD, move |call: RemoteCall| {
        let svc = Arc::clone(&svc);
        Box::pin(async move {
            let id = call
                .args
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: DECIDE_PAIRING_METHOD.to_owned(),
                    message: "`id` is required".to_owned(),
                })?;
            let decision_val = call.args.get("decision").cloned().ok_or_else(|| {
                RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: DECIDE_PAIRING_METHOD.to_owned(),
                    message: "`decision` must be `allow` or `deny`".to_owned(),
                }
            })?;
            let decision: PairingDecision = serde_json::from_value(decision_val).map_err(|_| {
                RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: DECIDE_PAIRING_METHOD.to_owned(),
                    message: "`decision` must be `allow` or `deny`".to_owned(),
                }
            })?;
            Ok(Value::String(
                svc.decide_pairing(id, decision).as_str().to_owned(),
            ))
        })
    });
}
