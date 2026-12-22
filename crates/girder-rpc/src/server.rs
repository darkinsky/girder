//! The WebSocket transport: `/api/remote.mux`, one connection generation at a time.
//!
//! The server accepts the mux socket, sends `ready`, forwards host events as `emit` frames, and
//! accepts `RemoteEventResult` uplinks. It also forwards waterfalls the *host* initiates to a client
//! and waits for the answer — the mechanism upstream uses for approvals and user questions.
//!
//! # Why the connection is a generation, not a socket
//!
//! Upstream calls each established connection a "generation" and stamps every frame with its
//! `clientId`. That exists because a reconnect is not a resumption: the old socket is gone, any
//! waterfall it was answering is unanswerable, and the client must be told which generation its
//! results belong to. So a connection object here is created per socket, its pending waterfalls are
//! drained on close, and its id is echoed in every frame.
//!
//! # Reconnection
//!
//! The acceptance criterion is "state is consistent after reconnect". State here is: the client gets
//! a new generation id, the old pending waterfalls are abandoned, and the event stream resumes from
//! the new connection. Nothing accumulates across generations — which is what makes it consistent
//! rather than merely reconnected.

use std::sync::Arc;

use axum::Router;
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use girder_core::EventBus;
use girder_core::api::gateway::{
    Connection, ConnectionOutcome, Credential, EventStreams, Peer, PeerDirectory, Rejection,
};
use girder_core::host::authorize::{
    WebAuthorizeRequest, WebIndexInjectArgs, WebRequestArgs, WebUpgradeArgs, WebserverAuthorize,
    WebserverDecision, WebserverIndexInject, WebserverRequest, WebserverUpgrade,
};
use girder_core::host::webserver::{
    Responder, RouteKind, WebAdmission, WebAuthPolicy, WebAuthRule, WebAuthView, WebRouter,
};
use tokio_util::sync::CancellationToken;

use crate::REMOTE_STREAM_MUX_PATH;

#[derive(Clone)]
pub struct RpcServer {
    bus: Arc<EventBus>,
    /// Events forwarded to every client. Empty means none: defaulting to everything would leak host
    /// internals to any connected socket.
    watch: Arc<Vec<&'static str>>,
    /// Remote methods, when the caller supplied them.
    remote: Option<Arc<girder_core::RemoteRegistry>>,
    /// The admitted Peers, when this server verifies identity. `None` keeps the legacy path, where
    /// the request's own `peer` string is carried unverified — see [`RpcServer::with_peer_directory`]
    /// for why that switch is a builder and not a default.
    directory: Option<Arc<PeerDirectory>>,
    /// Origins outside loopback that may reach a strict server, spelled as a browser sends them.
    trusted_origins: Arc<Vec<String>>,
    /// Host/Origin fence for `--trusted-host`, the public URL host, loopback, and the bind address.
    ///
    /// `None` keeps the older origin list so existing listeners do not change admission.
    browser_trust: Option<girder_core::host::request_trust::BrowserTrust>,
    /// Whether a trusted request with no credential speaks for the local owner.
    local_owner: bool,
    /// Optional browser frontend served from the router's fallback seat.
    static_frontend: Option<girder_core::host::webserver::StaticConfig>,
    /// Client plugin graph injected into the frontend index, when the dist lives in a harness checkout.
    client_boot: Option<Arc<crate::client_boot::ClientBoot>>,
    /// Optional browser-session authenticator for the frontend index.
    browser_auth: Option<Arc<crate::BrowserAuth>>,
    /// Waterfall results shared by the WebSocket event stream and `/api` RPC.
    event_pending: crate::mux::PendingEvents,
    /// `$events` generations that can receive a `cancel` frame for a settled waterfall.
    event_cancels: crate::mux::EventCancels,
    /// Active `$events` generations, bound to their admitted Peer.
    event_streams: Arc<EventStreams>,
    /// Cancels active WebSocket connections during server shutdown.
    shutdown: CancellationToken,
    /// gzip level and minimum body size, when this listener compresses responses.
    gzip: Option<(u8, usize)>,
    /// PEM certificate chain and private key, when this listener speaks HTTPS.
    tls: Option<(String, String)>,
    /// Optional binary upload route (`/api/session/uploadFileBinary`).
    file_uploads: Option<FileUploadsContext>,
    /// Host open-in-app catalog, icon, and launch service.
    open_in_app: Arc<girder_core::OpenInAppService>,
    /// Maximum readable byte size for `GET/HEAD /api/file`.
    max_file_bytes: u64,
    /// Desktop environment reported by `GET /api/present.host` and native-open routes.
    desktop: Arc<girder_core::DesktopEnvironment>,
    /// Optional session catalog used by `/api/present.open` (falls back to `file_uploads.catalog`).
    session_catalog: Option<Arc<dyn girder_core::SessionCatalog>>,
    /// Deployment workspace root used when a viewed Session recorded no working directory.
    workspace_root: Option<std::path::PathBuf>,
    /// Workspace turn change summaries & diffs served by `/api/changes.*`.
    workspace_changes: Arc<crate::routes::WorkspaceChangesStore>,
    /// Plugin detail image roots served by `/api/plugin-{market,manager}/detail-file`.
    plugin_detail_files: Arc<crate::routes::PluginDetailFilesStore>,
    /// Remote connection & device pairing state machine shared with `remoteConnection.*` RPCs.
    remote_connection: Arc<girder_core::RemoteConnectionService>,
    /// Pending MCP OAuth browser callbacks served by `GET /mcp/oauth/callback/{key}`.
    mcp_oauth_callbacks: Arc<crate::routes::McpOAuthCallbacks>,
}

/// Dependencies for `POST /api/session/uploadFileBinary`.
#[derive(Clone)]
pub struct FileUploadsContext {
    /// Session catalog used to verify ordinary, non-subagent sessions.
    pub catalog: Arc<dyn girder_core::SessionCatalog>,
    /// Durable attachment storage shared with `session.attachment` and `session.prompt`.
    pub attachments: Arc<girder_core::AttachmentFileStore>,
    /// Staged upload receipt registry shared with `session.prompt` and `session.updateQueue`.
    pub staged: Arc<girder_core::StagedUploadRegistry>,
}

impl RpcServer {
    /// Creates a server over the given event bus, forwarding nothing.
    #[must_use]
    pub fn new(bus: Arc<EventBus>) -> Self {
        Self {
            bus,
            watch: Arc::new(Vec::new()),
            remote: None,
            directory: None,
            trusted_origins: Arc::new(Vec::new()),
            browser_trust: None,
            local_owner: false,
            static_frontend: None,
            client_boot: None,
            browser_auth: None,
            event_pending: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
            event_cancels: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
            event_streams: Arc::new(EventStreams::new()),
            shutdown: CancellationToken::new(),
            gzip: None,
            tls: None,
            file_uploads: None,
            open_in_app: girder_core::OpenInAppService::from_process(),
            max_file_bytes: crate::routes::DEFAULT_MAX_FILE_BYTES,
            desktop: Arc::new(girder_core::DesktopEnvironment::detect()),
            session_catalog: None,
            workspace_root: None,
            workspace_changes: Arc::new(crate::routes::WorkspaceChangesStore::new()),
            plugin_detail_files: Arc::new(crate::routes::PluginDetailFilesStore::new()),
            remote_connection: Arc::new(girder_core::RemoteConnectionService::default()),
            mcp_oauth_callbacks: Arc::new(crate::routes::McpOAuthCallbacks::new()),
        }
    }

    /// Sets the events forwarded to each connected client.
    #[must_use]
    pub fn watching(mut self, events: Vec<&'static str>) -> Self {
        self.watch = Arc::new(events);
        self
    }

    /// Installs the Remote method registry that the invoke endpoint dispatches to.
    #[must_use]
    pub fn with_remote(mut self, remote: Arc<girder_core::RemoteRegistry>) -> Self {
        self.remote = Some(remote);
        self
    }

    /// Installs a [`PeerDirectory`], which turns on verified identity.
    ///
    /// Without this, the server behaves exactly as it did before: `request.peer` is copied into the
    /// call and nothing checks it. With it, every request must be admitted by the directory first,
    /// the admitted [`Peer`] supplies the call's identity, and the wire's `peer` field can only
    /// agree or be refused — it cannot promote anyone. The switch is a builder rather than a default
    /// because the unverified mode is what every existing client and test speaks; flipping the
    /// default would have been a protocol change disguised as a security fix.
    ///
    /// See [`RpcServer::trusting_origins`] and [`RpcServer::allowing_local_owner`] for the two
    /// decisions a deployment still has to make.
    #[must_use]
    pub fn with_peer_directory(mut self, directory: Arc<PeerDirectory>) -> Self {
        self.directory = Some(directory);
        self
    }

    /// Allows these origins through the Host/Origin fence, in addition to loopback.
    ///
    /// A browser sends `Origin` on every cross-origin request, and the fence is what turns a page
    /// that rebounded onto this port into a 403. Loopback origins are trusted without configuration
    /// because a page served from `127.0.0.1` *is* this host; anything else — a GUI served from a
    /// LAN address, a reverse proxy — has to be named here. Entries are compared against the
    /// `Origin` header exactly (case-insensitively, trailing `/` ignored), because guessing at
    /// normalisation is how an allowlist stops being one.
    #[must_use]
    pub fn trusting_origins(mut self, origins: Vec<String>) -> Self {
        self.trusted_origins = Arc::new(origins);
        self
    }

    /// Installs the Host-header fence used by `girder serve` and `--profile web`.
    ///
    /// Requests are admitted when `Host` is loopback, the bind address, a `--trusted-host` entry,
    /// or the host of `--public-url`. An attached `Origin` must name that same authority.
    #[must_use]
    pub fn with_browser_trust(
        mut self,
        trust: girder_core::host::request_trust::BrowserTrust,
    ) -> Self {
        self.browser_trust = Some(trust);
        self
    }

    /// Lets a trusted credential-less request speak as the local owner.
    ///
    /// This is the browser case: a page served from this host has no API credential, and upstream
    /// answers it with the shared owner Peer after checking its cookie. This crate does not
    /// implement cookies, so it cannot tell that page from any other local client — hence off by
    /// default. A deployment whose only clients are local (a desktop app, a loopback-bound GUI) can
    /// turn it on deliberately; one behind a proxy should set a credential header instead.
    #[must_use]
    pub fn allowing_local_owner(mut self, allow: bool) -> Self {
        self.local_owner = allow;
        self
    }

    /// Serves a built frontend from the router's fallback seat.
    ///
    /// Named API routes still win over the fallback. The configured dist root is validated by
    /// [`girder_core::host::webserver::serve_static`] for every request, so a browser cannot turn
    /// the SPA entry point into a directory traversal primitive.
    #[must_use]
    pub fn with_static_frontend(
        mut self,
        config: girder_core::host::webserver::StaticConfig,
    ) -> Self {
        self.static_frontend = Some(config);
        self
    }

    /// Injects a discovered DSH client boot graph into the frontend index and `/plugins` routes.
    #[must_use]
    pub fn with_client_boot(mut self, boot: Arc<crate::client_boot::ClientBoot>) -> Self {
        self.client_boot = Some(boot);
        self
    }

    /// Protects the frontend index with the browser launch-token exchange.
    #[must_use]
    pub fn with_browser_auth(mut self, auth: Arc<crate::BrowserAuth>) -> Self {
        self.browser_auth = Some(auth);
        self
    }

    /// Compresses eligible HTTP responses when the client accepts gzip.
    ///
    /// `level` is the DEFLATE level, 0 through 9. `threshold` is the smallest body that is worth
    /// compressing. WebSocket upgrades stay uncompressed.
    #[must_use]
    pub fn with_gzip(mut self, level: u8, threshold: usize) -> Self {
        self.gzip = Some((level, threshold));
        self
    }

    /// Serves this listener over HTTPS with a PEM certificate chain and its private key.
    #[must_use]
    pub fn with_tls(mut self, cert_pem: impl Into<String>, key_pem: impl Into<String>) -> Self {
        self.tls = Some((cert_pem.into(), key_pem.into()));
        self
    }

    /// Cancels active connections when the listener begins graceful shutdown.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: CancellationToken) -> Self {
        self.shutdown = shutdown;
        self
    }

    /// Enables `POST /api/session/uploadFileBinary` using the shared attachment store and staged receipts.
    #[must_use]
    pub fn with_file_uploads(
        mut self,
        catalog: Arc<dyn girder_core::SessionCatalog>,
        attachments: Arc<girder_core::AttachmentFileStore>,
        staged: Arc<girder_core::StagedUploadRegistry>,
    ) -> Self {
        self.file_uploads = Some(FileUploadsContext {
            catalog,
            attachments,
            staged,
        });
        self
    }

    /// Replaces the host open-in-app service (primarily for deterministic testing).
    #[must_use]
    pub fn with_open_in_app(mut self, service: Arc<girder_core::OpenInAppService>) -> Self {
        self.open_in_app = service;
        self
    }

    /// Sets the maximum file byte limit served by `GET/HEAD /api/file`.
    #[must_use]
    pub fn with_max_file_bytes(mut self, max_bytes: u64) -> Self {
        self.max_file_bytes = max_bytes;
        self
    }

    /// Replaces the desktop environment metadata served by `GET /api/present.host`.
    #[must_use]
    pub fn with_desktop_environment(
        mut self,
        desktop: Arc<girder_core::DesktopEnvironment>,
    ) -> Self {
        self.desktop = desktop;
        self
    }

    /// Sets the session catalog used by deliverables routes (`/api/present.open`).
    #[must_use]
    pub fn with_session_catalog(mut self, catalog: Arc<dyn girder_core::SessionCatalog>) -> Self {
        self.session_catalog = Some(catalog);
        self
    }

    /// Sets the deployment workspace root used when a Session recorded no directory.
    #[must_use]
    pub fn with_workspace_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    /// Installs the workspace change summary store served by `/api/changes.*`.
    #[must_use]
    pub fn with_workspace_changes(
        mut self,
        store: Arc<crate::routes::WorkspaceChangesStore>,
    ) -> Self {
        self.workspace_changes = store;
        self
    }

    /// Installs the plugin detail file store served by `/api/plugin-{market,manager}/detail-file`.
    #[must_use]
    pub fn with_plugin_detail_files(
        mut self,
        store: Arc<crate::routes::PluginDetailFilesStore>,
    ) -> Self {
        self.plugin_detail_files = store;
        self
    }

    /// Installs the shared `RemoteConnectionService` serving `POST /?login=qr` and `/pairing/*`.
    #[must_use]
    pub fn with_remote_connection(
        mut self,
        service: Arc<girder_core::RemoteConnectionService>,
    ) -> Self {
        self.remote_connection = service;
        self
    }

    /// Installs the shared MCP OAuth callback registry serving `GET /mcp/oauth/callback/{key}`.
    #[must_use]
    pub fn with_mcp_oauth_callbacks(
        mut self,
        callbacks: Arc<crate::routes::McpOAuthCallbacks>,
    ) -> Self {
        self.mcp_oauth_callbacks = callbacks;
        self
    }

    pub(crate) fn max_file_bytes(&self) -> u64 {
        self.max_file_bytes
    }

    pub(crate) fn desktop_environment(&self) -> &girder_core::DesktopEnvironment {
        &self.desktop
    }

    pub(crate) fn session_catalog(&self) -> Option<&Arc<dyn girder_core::SessionCatalog>> {
        self.session_catalog
            .as_ref()
            .or_else(|| self.file_uploads.as_ref().map(|u| &u.catalog))
    }

    pub(crate) fn workspace_root(&self) -> Option<&std::path::Path> {
        self.workspace_root.as_deref()
    }

    pub(crate) fn file_uploads(&self) -> Option<&FileUploadsContext> {
        self.file_uploads.as_ref()
    }

    pub(crate) fn workspace_changes(&self) -> &crate::routes::WorkspaceChangesStore {
        &self.workspace_changes
    }

    pub(crate) fn plugin_detail_files(&self) -> &crate::routes::PluginDetailFilesStore {
        &self.plugin_detail_files
    }

    pub(crate) fn remote_connection(&self) -> &girder_core::RemoteConnectionService {
        &self.remote_connection
    }

    pub(crate) fn mcp_oauth_callbacks(&self) -> &crate::routes::McpOAuthCallbacks {
        &self.mcp_oauth_callbacks
    }

    pub(crate) fn browser_auth_ref(&self) -> Option<&crate::BrowserAuth> {
        self.browser_auth.as_deref()
    }

    pub(crate) fn is_tls(&self) -> bool {
        self.tls.is_some()
    }

    /// The route table that admits production HTTP and upgrade paths.
    ///
    /// Axum still owns the handlers. This table owns the policy: `/oauth/callback` is anonymous,
    /// `/denied` is always refuse,
    /// and every other mounted API path is required. A required route stays open when no peer
    /// directory is mounted, which is the legacy mode existing clients speak. When a directory is
    /// mounted, invoke and open-in-app are refused before their handlers read a body. The mux
    /// upgrade stays required here, and its handler performs the one admission that claims the
    /// peer. The `/api` prefix stays required too, but its handler still writes the gateway
    /// envelope after it has parsed the RPC body.
    fn http_routes(&self) -> WebRouter<&'static str> {
        let mut routes = WebRouter::new();
        let required = WebAuthRule::Fixed(WebAuthPolicy::Required);
        let anonymous = WebAuthRule::Fixed(WebAuthPolicy::Anonymous);
        routes
            .register_with_auth(
                RouteKind::Exact,
                "/oauth/callback",
                Responder::Handler,
                anonymous.clone(),
            )
            .expect("oauth callback is registered once");
        routes
            .register_with_auth(
                RouteKind::Exact,
                "/llm-pi-ai/oauth/callback",
                Responder::Handler,
                anonymous.clone(),
            )
            .expect("pi-ai oauth callback is registered once");
        routes
            .register_with_auth(
                RouteKind::Prefix,
                "/mcp/oauth/callback",
                Responder::Handler,
                anonymous.clone(),
            )
            .expect("mcp oauth callback is registered once");
        // Production deny sample: always 403 before any handler body runs.
        routes
            .register_with_auth(
                RouteKind::Exact,
                "/denied",
                Responder::Handler,
                WebAuthRule::Fixed(WebAuthPolicy::Deny),
            )
            .expect("deny route is registered once");
        for pairing_path in [
            "/pairing/client.js",
            "/pairing/request",
            "/pairing/status",
            "/pairing/cancel",
        ] {
            routes
                .register_with_auth(
                    RouteKind::Exact,
                    pairing_path,
                    Responder::Handler,
                    anonymous.clone(),
                )
                .expect("pairing route is registered once");
        }
        routes
            .register_with_auth(
                RouteKind::Exact,
                REMOTE_STREAM_MUX_PATH,
                Responder::Handler,
                required.clone(),
            )
            .expect("mux route is registered once");
        routes
            .register_upgrade_with_auth(REMOTE_STREAM_MUX_PATH, "mux", required.clone())
            .expect("mux upgrade is registered once");
        routes
            .register_with_auth(
                RouteKind::Prefix,
                "/api",
                Responder::Handler,
                required.clone(),
            )
            .expect("api prefix is registered once");
        routes
            .register_with_auth(
                RouteKind::Prefix,
                "/open-in-app",
                Responder::Handler,
                required.clone(),
            )
            .expect("open-in-app prefix is registered once");
        if self.file_uploads.is_some() {
            routes
                .register_with_auth(
                    RouteKind::Exact,
                    "/api/session/uploadFileBinary",
                    Responder::Handler,
                    required.clone(),
                )
                .expect("upload route is registered once");
        }
        if self.browser_auth.is_some() {
            routes
                .register_with_auth(RouteKind::Exact, "/connect", Responder::Handler, required)
                .expect("connect route is registered once");
        }
        if self.static_frontend.is_some() {
            routes
                .claim_fallback_with_auth(Responder::Handler, anonymous)
                .expect("static fallback is claimed once");
        }
        routes
    }

    /// Builds the axum router.
    ///
    /// The mux route is upstream's exact path; a second WebSocket path would let a client connect to
    /// something that is not the mux and then fail confusingly. The invoke endpoint is HTTP because
    /// upstream's unary calls are, and because a method result is not a stream. [`Self::http_routes`]
    /// admits the request before a handler reads it.
    pub fn router(self) -> Router {
        let mut router = Router::new()
            .route(REMOTE_STREAM_MUX_PATH, get(upgrade))
            .route("/oauth/callback", get(oauth_callback))
            .route("/llm-pi-ai/oauth/callback", get(pi_ai_oauth_callback))
            // Policy table marks `/denied` as Deny; admit_http returns 403 before this body runs.
            .route(
                "/denied",
                axum::routing::any(|| async { StatusCode::NOT_FOUND }),
            )
            .route(
                "/mcp/oauth/callback/{key}",
                axum::routing::any(crate::routes::mcp_oauth_callback),
            )
            .route(
                "/pairing/client.js",
                axum::routing::any(crate::routes::pairing_client_js),
            )
            .route(
                "/pairing/request",
                axum::routing::any(crate::routes::pairing_request),
            )
            .route(
                "/pairing/status",
                axum::routing::any(crate::routes::pairing_status),
            )
            .route(
                "/pairing/cancel",
                axum::routing::any(crate::routes::pairing_cancel),
            )
            .route("/", axum::routing::any(root_dispatch))
            .route("/api/file", axum::routing::any(crate::routes::api_file))
            .route(
                "/api/present.host",
                axum::routing::any(crate::routes::api_present_host),
            )
            .route(
                "/api/present.open",
                axum::routing::any(crate::routes::api_present_open),
            )
            .route(
                "/api/changes.summary",
                axum::routing::any(crate::routes::api_changes_summary),
            )
            .route(
                "/api/changes.diff",
                axum::routing::any(crate::routes::api_changes_diff),
            )
            .route(
                "/api/changes.open",
                axum::routing::any(crate::routes::api_changes_open),
            )
            .route(
                "/api/plugin-market/detail-file",
                axum::routing::any(crate::routes::api_plugin_market_detail_file),
            )
            .route(
                "/api/plugin-manager/detail-file",
                axum::routing::any(crate::routes::api_plugin_manager_detail_file),
            )
            .route(
                "/api/session/export",
                axum::routing::any(crate::routes::api_session_export),
            );
        if self.file_uploads.is_some() {
            router = router.route(
                "/api/session/uploadFileBinary",
                axum::routing::any(upload_file_binary_http)
                    .layer(axum::extract::DefaultBodyLimit::disable()),
            );
        }
        // The browser Connection transport uses one envelope for every `/api/<endpoint>` call.
        router = router.route(
            "/api/{*endpoint}",
            axum::routing::post(rpc_call)
                .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BYTES)),
        );
        router = router
            .route("/open-in-app/apps", axum::routing::any(open_in_app_apps))
            .route(
                "/open-in-app/icon",
                axum::routing::any(open_in_app_icon_empty),
            )
            .route(
                "/open-in-app/icon/",
                axum::routing::any(open_in_app_icon_empty),
            )
            .route(
                "/open-in-app/icon/{*id}",
                axum::routing::any(open_in_app_icon),
            )
            .route(
                "/open-in-app/open",
                axum::routing::any(open_in_app_open)
                    .layer(axum::extract::DefaultBodyLimit::disable()),
            );
        if self.browser_auth.is_some() {
            router = router.route("/connect", get(connect_operator));
        }
        if self.static_frontend.is_some() {
            router = router.fallback(static_frontend);
        }
        router = router.route_layer(axum::middleware::from_fn_with_state(
            self.clone(),
            admit_http,
        ));
        if let Some((level, threshold)) = self.gzip {
            router = router.layer(axum::middleware::from_fn(move |request, next| {
                gzip_http_response(level, threshold, request, next)
            }));
        }
        router.with_state(self)
    }
}

/// Buffers one finished HTTP response and gzips it when the client and the body both allow it.
async fn gzip_http_response(
    level: u8,
    threshold: usize,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let accept = request
        .headers()
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let response = next.run(request).await;
    if response.status() == StatusCode::SWITCHING_PROTOCOLS
        || response
            .headers()
            .contains_key(axum::http::header::CONTENT_ENCODING)
    {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let content_type = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let content_range = parts
        .headers
        .get(axum::http::header::CONTENT_RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024 * 1024).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "response exceeded the gzip buffer",
        )
            .into_response();
    };
    let decision = girder_core::host::webserver::apply_gzip(
        &accept,
        content_type.as_deref(),
        content_range.as_deref(),
        bytes.to_vec(),
        level,
        threshold,
    );
    if decision.content_encoding.is_some() {
        parts.headers.insert(
            axum::http::header::CONTENT_ENCODING,
            axum::http::HeaderValue::from_static("gzip"),
        );
        parts.headers.insert(
            axum::http::header::VARY,
            axum::http::HeaderValue::from_static("Accept-Encoding"),
        );
        parts.headers.remove(axum::http::header::CONTENT_LENGTH);
    }
    Response::from_parts(parts, axum::body::Body::from(decision.body))
}

/// The largest request body the invoke endpoint accepts, and the largest WebSocket message.
///
/// A tool call carries its arguments inline. Four mebibytes covers a source-file `write` and still
/// refuses a hostile body before it is parsed. The same number is the WebSocket frame ceiling and
/// the per-connection [`girder_core::Quota::max_request_bytes`].
const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;

/// Handles the envelope used by the upstream Connection RPC transport.
async fn rpc_call(
    State(server): State<RpcServer>,
    headers: HeaderMap,
    axum::extract::Path(endpoint): axum::extract::Path<String>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> Response {
    let Some(object) = body.as_object() else {
        return rpc_error_response(
            "",
            "gateway/bad-request",
            "client-request must be an object",
        );
    };
    let rpc_id = object
        .get("rpcId")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let method = object
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if object.get("type").and_then(serde_json::Value::as_str) != Some("client-request")
        || rpc_id.is_empty()
        || method != endpoint
        || !object.contains_key("payload")
    {
        return rpc_error_response(
            rpc_id,
            "gateway/bad-request",
            "invalid client-request envelope",
        );
    }
    let payload = object
        .get("payload")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    if endpoint == girder_core::api::gateway::EVENTS_RESULT_ENDPOINT {
        if let Some(directory) = &server.directory {
            let peer = match admit(directory, &server, &headers) {
                Ok(peer) => peer,
                Err(rejection) => {
                    return rpc_error_response(
                        rpc_id,
                        "remote-access/denied",
                        &format!("{rejection:?}"),
                    );
                }
            };
            if !peer.principal().is_owner() {
                return rpc_error_response(
                    rpc_id,
                    "gateway/invocation-unavailable",
                    "only the owner Peer may answer forwarded Remote events",
                );
            }
            if let Err(error) = peer.require_interactions("$events/result") {
                return rpc_error_response(rpc_id, error.code(), &error.to_string());
            }
            if let Err(error) = peer.assert_live("$events/result") {
                return rpc_error_response(rpc_id, error.code(), &error.to_string());
            }
            let client_id = payload
                .get("args")
                .and_then(|args| args.get("clientId"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if let Err(error) =
                server
                    .event_streams
                    .assert_answers(&peer, client_id, "$events/result")
            {
                return rpc_error_response(rpc_id, error.code(), &error.to_string());
            }
        }
        return match crate::mux::settle_result(&server.event_pending, &payload) {
            Ok(cancel) => {
                if let Some((client_id, event_id)) = cancel {
                    crate::mux::publish_event_cancel(&server.event_cancels, &client_id, &event_id);
                }
                rpc_success_response(rpc_id, serde_json::Value::Null)
            }
            Err(error) => rpc_error_response(rpc_id, "gateway/protocol", &error),
        };
    }

    let Some(remote) = &server.remote else {
        return rpc_error_response(
            rpc_id,
            "gateway/service-unavailable",
            "this server exposes no Remote methods",
        );
    };
    let (namespace, method_name) = match endpoint.split_once('/') {
        Some((namespace, method)) if !namespace.is_empty() && !method.is_empty() => {
            (namespace, method)
        }
        _ => {
            return rpc_error_response(
                rpc_id,
                "gateway/ambiguous-endpoint",
                "Remote endpoint must be namespace/method",
            );
        }
    };
    let args = crate::mux::business_args(payload);
    let call = match &server.directory {
        None => girder_core::RemoteCall {
            args,
            peer: String::new(),
        },
        Some(directory) => {
            let peer = match admit(directory, &server, &headers) {
                Ok(peer) => peer,
                Err(rejection) => {
                    return rpc_error_response(
                        rpc_id,
                        "remote-access/denied",
                        &format!("{rejection:?}"),
                    );
                }
            };
            match girder_core::api::gateway::admitted_call(&peer, args) {
                Ok(call) => call,
                Err(error) => {
                    return rpc_error_response(rpc_id, error.code(), &error.to_string());
                }
            }
        }
    };
    match remote.dispatch_rpc(namespace, method_name, call).await {
        Ok(None) => axum::Json(serde_json::json!({
            "type": "server-response",
            "rpcId": rpc_id,
            "result": {"ok": true},
        }))
        .into_response(),
        Ok(Some(result)) if result.attachments.is_empty() => {
            rpc_success_response(rpc_id, result.value)
        }
        Ok(Some(result)) => rpc_binary_response(rpc_id, result),
        Err(error) => rpc_remote_error(rpc_id, &error),
    }
}

fn rpc_success_response(rpc_id: &str, value: serde_json::Value) -> Response {
    axum::Json(serde_json::json!({
        "type": "server-response",
        "rpcId": rpc_id,
        "result": {"ok": true, "value": value},
    }))
    .into_response()
}

fn rpc_binary_response(rpc_id: &str, result: girder_core::BinaryRemoteResult) -> Response {
    let boundary = format!("girder-rpc-{rpc_id}");
    let mut metadata = serde_json::json!({
        "type": "server-response",
        "rpcId": rpc_id,
        "result": {"ok": true, "value": result.value},
        "attachments": [],
    });
    let attachments = metadata
        .get_mut("attachments")
        .and_then(serde_json::Value::as_array_mut)
        .expect("binary response creates an attachment array");
    for (index, attachment) in result.attachments.iter().enumerate() {
        let path = attachment
            .path
            .iter()
            .map(|segment| match segment {
                girder_core::RemoteAttachmentSegment::Key(key) => {
                    serde_json::Value::String(key.clone())
                }
                girder_core::RemoteAttachmentSegment::Index(index) => serde_json::json!(index),
            })
            .collect::<Vec<_>>();
        attachments.push(serde_json::json!({
            "path": path,
            "codec": "bytes",
            "part": format!("bytes-{index}"),
        }));
    }
    let mut body = Vec::new();
    append_multipart_part(
        &mut body,
        &boundary,
        "metadata",
        "application/json",
        serde_json::to_vec(&metadata).expect("binary response metadata is serializable"),
    );
    for (index, attachment) in result.attachments.into_iter().enumerate() {
        append_multipart_part(
            &mut body,
            &boundary,
            &format!("bytes-{index}"),
            "application/octet-stream",
            attachment.bytes,
        );
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Response::builder()
        .header(
            axum::http::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(axum::body::Body::from(body))
        .expect("binary response headers are valid")
        .into_response()
}

fn append_multipart_part(
    body: &mut Vec<u8>,
    boundary: &str,
    name: &str,
    content_type: &str,
    content: Vec<u8>,
) {
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    let filename = if content_type == "application/octet-stream" {
        format!("; filename=\"{name}\"")
    } else {
        String::new()
    };
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{name}\"{filename}\r\nContent-Type: {content_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(&content);
    body.extend_from_slice(b"\r\n");
}

fn rpc_error_response(rpc_id: &str, code: &str, message: &str) -> Response {
    rpc_error_response_with_details(rpc_id, code, message, serde_json::json!({}))
}

fn rpc_remote_error(rpc_id: &str, error: &girder_core::RemoteError) -> Response {
    rpc_error_response_with_details(
        rpc_id,
        &error.wire_code(),
        &error.to_string(),
        error
            .wire_details()
            .unwrap_or_else(|| serde_json::json!({})),
    )
}

fn rpc_error_response_with_details(
    rpc_id: &str,
    code: &str,
    message: &str,
    details: serde_json::Value,
) -> Response {
    axum::Json(serde_json::json!({
        "type": "server-response",
        "rpcId": rpc_id,
        "result": {
            "ok": false,
            "error": {"code": code, "message": message, "details": details},
        },
    }))
    .into_response()
}

const MAX_FILE_UPLOAD_BYTES: usize = 128 * 1024 * 1024;

fn upload_json_response(payload: serde_json::Value) -> Response {
    let body = serde_json::to_string(&payload).unwrap_or_else(|_| {
        r#"{"ok":false,"error":{"code":"gateway/internal","message":"serialization error","details":{}}}"#.to_owned()
    });
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn upload_error_json(code: &str, message: &str) -> Response {
    upload_json_response(serde_json::json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message,
            "details": {},
        },
    }))
}

async fn upload_file_binary_http(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    use futures::StreamExt as _;

    if request.method() != axum::http::Method::POST {
        let mut response = Response::new(axum::body::Body::empty());
        *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
        response.headers_mut().insert(
            axum::http::header::ALLOW,
            axum::http::HeaderValue::from_static("POST"),
        );
        return response;
    }

    let (parts, body) = request.into_parts();
    let media_type_header = parts
        .headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    if media_type_header.as_deref() != Some("application/octet-stream") {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content type must be application/octet-stream",
        )
            .into_response();
    }

    let query = parts.uri.query().unwrap_or("");
    let mut session_id: Option<String> = None;
    let mut name: Option<String> = None;
    let mut image_media_type: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(query.as_bytes()) {
        match k.as_ref() {
            "sessionId" => session_id = Some(v.into_owned()),
            "name" => name = Some(v.into_owned()),
            "mediaType" => image_media_type = Some(v.into_owned()),
            _ => {}
        }
    }
    let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "sessionId is required").into_response();
    };

    if let Some(directory) = &server.directory {
        let peer = match admit(directory, &server, &parts.headers) {
            Ok(peer) => peer,
            Err(rejection) => {
                return (status_of(rejection), format!("{rejection:?}")).into_response();
            }
        };
        if let Err(error) = peer.assert_live("session/uploadFileBinary") {
            return (StatusCode::FORBIDDEN, error.to_string()).into_response();
        }
        if !peer.principal().is_owner() {
            let grants = directory.grants(peer.id());
            let allowed = grants.iter().any(|grant| {
                grant.kind == "session"
                    && grant.actions.iter().any(|action| {
                        action == "fileUploads/upload" || action == "session/uploadAttachment"
                    })
                    && grant
                        .id
                        .as_deref()
                        .is_none_or(|granted| granted == session_id)
            });
            if !allowed {
                return (
                    StatusCode::FORBIDDEN,
                    "peer lacks upload permission for this session",
                )
                    .into_response();
            }
        }
    }

    let Some(uploads) = server.file_uploads.as_ref() else {
        return upload_error_json(
            "gateway/service-unavailable",
            "file uploads are not configured",
        );
    };

    let limits = girder_core::AttachmentLimits::default();
    let max_bytes = if image_media_type.is_some() {
        usize::try_from(limits.max_image_bytes.min(limits.max_batch_bytes)).unwrap_or(usize::MAX)
    } else {
        MAX_FILE_UPLOAD_BYTES
    };

    let mut bytes = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                return upload_error_json("gateway/bad-request", &error.to_string());
            }
        };
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            let message = if image_media_type.is_some() {
                "Image exceeds the configured byte limit."
            } else {
                "File upload exceeds the configured byte limit."
            };
            return upload_error_json("session/attachment-invalid", message);
        }
        bytes.extend_from_slice(&chunk);
    }

    let result = match image_media_type.as_deref() {
        Some(media_type) => {
            girder_core::attachment::rpc::upload_image_binary(
                uploads.catalog.as_ref(),
                uploads.attachments.as_ref(),
                uploads.staged.as_ref(),
                &session_id,
                &bytes,
                media_type,
                name.as_deref(),
            )
            .await
        }
        None => {
            girder_core::attachment::rpc::upload_file_binary(
                uploads.catalog.as_ref(),
                uploads.attachments.as_ref(),
                uploads.staged.as_ref(),
                &session_id,
                &bytes,
                name.as_deref(),
            )
            .await
        }
    };

    match result {
        Ok(value) => upload_json_response(serde_json::json!({
            "ok": true,
            "value": value,
        })),
        Err(error) => upload_error_json(&error.wire_code(), &error.to_string()),
    }
}

const OPEN_IN_APP_MAX_BODY_BYTES: usize = 64 * 1024;

fn open_in_app_json(status: StatusCode, payload: serde_json::Value) -> Response {
    let body = serde_json::to_string(&payload)
        .unwrap_or_else(|_| r#"{"code":"internal","message":"serialization error"}"#.to_owned());
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn open_in_app_method_not_allowed(allow: &'static str) -> Response {
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
    response.headers_mut().insert(
        axum::http::header::ALLOW,
        axum::http::HeaderValue::from_static(allow),
    );
    response
}

fn require_open_in_app_owner(server: &RpcServer, headers: &HeaderMap) -> Result<(), Response> {
    let Some(directory) = &server.directory else {
        return Ok(());
    };
    let peer = match admit(directory, server, headers) {
        Ok(peer) => peer,
        Err(rejection) => {
            return Err((status_of(rejection), format!("{rejection:?}")).into_response());
        }
    };
    if !peer.principal().is_owner() || peer.assert_live("open-in-app").is_err() {
        return Err(open_in_app_json(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "code": "forbidden",
                "message": "owner access required",
            }),
        ));
    }
    Ok(())
}

async fn open_in_app_apps(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    if let Err(response) = require_open_in_app_owner(&server, request.headers()) {
        return response;
    }
    if request.method() != axum::http::Method::GET {
        return open_in_app_method_not_allowed("GET");
    }
    let apps = server.open_in_app.available_apps().await;
    open_in_app_json(StatusCode::OK, serde_json::json!({ "apps": apps }))
}

async fn open_in_app_icon_empty(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    if let Err(response) = require_open_in_app_owner(&server, request.headers()) {
        return response;
    }
    if request.method() != axum::http::Method::GET {
        return open_in_app_method_not_allowed("GET");
    }
    open_in_app_json(
        StatusCode::NOT_FOUND,
        serde_json::json!({
            "code": "not-found",
            "message": "no icon for ",
        }),
    )
}

async fn open_in_app_icon(
    State(server): State<RpcServer>,
    axum::extract::Path(id): axum::extract::Path<String>,
    request: axum::extract::Request,
) -> Response {
    if let Err(response) = require_open_in_app_owner(&server, request.headers()) {
        return response;
    }
    if request.method() != axum::http::Method::GET {
        return open_in_app_method_not_allowed("GET");
    }
    let trimmed_id = id.trim_start_matches('/');
    let Some(icon) = server.open_in_app.icon(trimmed_id).await else {
        return open_in_app_json(
            StatusCode::NOT_FOUND,
            serde_json::json!({
                "code": "not-found",
                "message": format!("no icon for {trimmed_id}"),
            }),
        );
    };
    let mut response = Response::new(axum::body::Body::from(icon.bytes));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static(icon.content_type),
    );
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("public, max-age=3600"),
    );
    response
}

async fn open_in_app_open(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    use futures::StreamExt as _;

    if let Err(response) = require_open_in_app_owner(&server, request.headers()) {
        return response;
    }
    if request.method() != axum::http::Method::POST {
        return open_in_app_method_not_allowed("POST");
    }
    let essence = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|value| value.trim().to_ascii_lowercase());
    if essence.as_deref() != Some("application/json") {
        return open_in_app_json(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            serde_json::json!({
                "code": "unsupported-media-type",
                "message": "content-type must be application/json",
            }),
        );
    }
    let mut bytes = Vec::new();
    let mut stream = request.into_body().into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return open_in_app_json(
                StatusCode::BAD_REQUEST,
                serde_json::json!({
                    "code": "bad-request",
                    "message": "request body unreadable",
                }),
            );
        };
        if bytes.len().saturating_add(chunk.len()) > OPEN_IN_APP_MAX_BODY_BYTES {
            return open_in_app_json(
                StatusCode::PAYLOAD_TOO_LARGE,
                serde_json::json!({
                    "code": "payload-too-large",
                    "message": "request body is too large",
                }),
            );
        }
        bytes.extend_from_slice(&chunk);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return open_in_app_json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "bad-request",
                "message": "request body must be JSON with string \"app\" and \"path\"",
            }),
        );
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| {
            let obj = value.as_object()?;
            let app = obj.get("app")?.as_str()?.to_owned();
            let path = obj.get("path")?.as_str()?.to_owned();
            Some((app, path))
        });
    let Some((app_id, dir_path)) = parsed else {
        return open_in_app_json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "bad-request",
                "message": "request body must be JSON with string \"app\" and \"path\"",
            }),
        );
    };
    if !server.open_in_app.is_available(&app_id).await {
        return open_in_app_json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "bad-request",
                "message": format!("unknown or unavailable app: {app_id}"),
            }),
        );
    }
    let path_obj = std::path::Path::new(&dir_path);
    if dir_path.is_empty() || !path_obj.is_absolute() {
        return open_in_app_json(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "code": "bad-request",
                "message": "path must be an absolute directory path",
            }),
        );
    }
    if !girder_core::e2b::host::has_verified_host_mapping() {
        return open_in_app_json(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "code": "unprocessable",
                "message": "Path has no verified Host path.",
            }),
        );
    }
    let is_dir = tokio::fs::metadata(path_obj)
        .await
        .is_ok_and(|meta| meta.is_dir());
    if !is_dir {
        return open_in_app_json(
            StatusCode::NOT_FOUND,
            serde_json::json!({
                "code": "not-found",
                "message": format!("directory does not exist: {dir_path}"),
            }),
        );
    }
    match server.open_in_app.open(&app_id, path_obj).await {
        girder_core::OpenInAppLaunchOutcome::Launched => {
            open_in_app_json(StatusCode::OK, serde_json::json!({ "ok": true }))
        }
        girder_core::OpenInAppLaunchOutcome::Missing
        | girder_core::OpenInAppLaunchOutcome::Failed => open_in_app_json(
            StatusCode::BAD_GATEWAY,
            serde_json::json!({
                "code": "launch-failed",
                "message": format!("failed to launch {app_id}"),
            }),
        ),
    }
}

async fn root_dispatch(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    if request.method() == axum::http::Method::POST && crate::routes::is_qr_login_uri(request.uri())
    {
        return crate::routes::remote_qr_login(State(server), request).await;
    }
    static_frontend(State(server), request).await
}

/// Answers a frontend fallback request through the same static-serving contract used by the host
/// implementation. The index gets the readiness marker and a relative base so a dist bundle works
/// at both `/` and a mounted path.
async fn static_frontend(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    let Some(config) = server.static_frontend.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let target = request
        .uri()
        .path_and_query()
        .map_or("/", axum::http::uri::PathAndQuery::as_str);
    if let Some(boot) = server.client_boot.as_ref()
        && (target.starts_with("/plugins/") || target.starts_with("/plugins?"))
    {
        if let Some(response) = boot.respond(request.method().as_str(), target) {
            return response;
        }
    }
    if let Some(auth) = server.browser_auth.as_ref()
        && is_static_index_path(config, request.uri().path())
    {
        match auth.authorize_index(
            request.method(),
            target,
            request.headers(),
            server.tls.is_some(),
            now_millis(),
        ) {
            crate::IndexAuth::Serve => {}
            crate::IndexAuth::Redirect {
                location,
                set_cookie,
            } => {
                let mut response = Response::new(axum::body::Body::empty());
                *response.status_mut() = StatusCode::SEE_OTHER;
                let headers = response.headers_mut();
                headers.insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                headers.insert(
                    axum::http::header::LOCATION,
                    axum::http::HeaderValue::from_static(location),
                );
                if let Ok(value) = set_cookie.parse() {
                    headers.insert(axum::http::header::SET_COOKIE, value);
                }
                return response;
            }
            crate::IndexAuth::Unauthorized { body } => {
                let mut response = Response::new(axum::body::Body::from(body));
                *response.status_mut() = StatusCode::UNAUTHORIZED;
                let headers = response.headers_mut();
                headers.insert(
                    axum::http::header::CACHE_CONTROL,
                    axum::http::HeaderValue::from_static("no-store"),
                );
                headers.insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
                );
                return response;
            }
        }
    }
    let if_none_match = request
        .headers()
        .get("if-none-match")
        .and_then(|value| value.to_str().ok());
    let static_request = girder_core::host::webserver::StaticRequest {
        method: request.method().as_str(),
        path: request.uri().path(),
        if_none_match,
    };
    let boot = server.client_boot.clone();
    let rows = if is_static_index_path(config, request.uri().path()) && config.dist_index.is_file()
    {
        let initial_rows = boot
            .as_ref()
            .map(|boot| boot.injections().to_vec())
            .unwrap_or_default();
        server
            .bus
            .waterfall::<WebserverIndexInject, _>(
                WebIndexInjectArgs {
                    path: request.uri().path().to_owned(),
                    peer: None,
                },
                move |_| {
                    let rows = initial_rows.clone();
                    Box::pin(async move { rows })
                },
            )
            .await
    } else {
        boot.as_ref()
            .map(|boot| boot.injections().to_vec())
            .unwrap_or_default()
    };
    let render_index = move |html: &str| {
        let rendered = girder_core::host::webserver::render_index_injections(html, &rows);
        rendered.replacen("<head>", "<head><base href=\"./\">", 1)
    };
    match girder_core::host::webserver::serve_static(&static_request, config, &render_index) {
        Ok(static_response) => static_response_response(static_response),
        Err(error) => (
            StatusCode::BAD_REQUEST,
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            error.to_string(),
        )
            .into_response(),
    }
}

fn is_static_index_path(config: &girder_core::host::webserver::StaticConfig, path: &str) -> bool {
    if path == "/" {
        return true;
    }
    let Ok(relative) = config.dist_index.strip_prefix(&config.dist_root) else {
        return false;
    };
    let relative = relative.to_string_lossy().replace('\\', "/");
    format!("/{relative}") == path
}

async fn connect_operator(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
) -> Response {
    let Some(auth) = server.browser_auth.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !request_is_trusted(&server, request.headers(), false, true) {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    let Some(directory) = server.directory.as_ref() else {
        return plain(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    if directory.is_disposed() {
        return plain(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let target = request
        .uri()
        .path_and_query()
        .map_or("/connect", axum::http::uri::PathAndQuery::as_str);
    match auth.authorize_connect(
        request.method(),
        target,
        request.headers(),
        server.tls.is_some(),
        now_millis(),
        |interactions| {
            directory
                .publish(girder_core::api::gateway::Principal::owner(), interactions)
                .id()
                .as_str()
                .to_owned()
        },
    ) {
        crate::ConnectAuth::Redirect {
            location,
            set_cookie,
            ..
        } => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::FOUND;
            let headers = response.headers_mut();
            headers.insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-store"),
            );
            headers.insert(
                axum::http::header::LOCATION,
                axum::http::HeaderValue::from_static(location),
            );
            headers.insert(
                axum::http::header::REFERRER_POLICY,
                axum::http::HeaderValue::from_static("no-referrer"),
            );
            if let Ok(value) = set_cookie.parse() {
                headers.insert(axum::http::header::SET_COOKIE, value);
            }
            response
        }
        crate::ConnectAuth::BadRequest { body } => plain(StatusCode::BAD_REQUEST, body),
        crate::ConnectAuth::Unauthorized { body } => plain(StatusCode::UNAUTHORIZED, body),
    }
}

fn plain(status: StatusCode, body: impl Into<axum::body::Body>) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn request_is_trusted(
    server: &RpcServer,
    headers: &HeaderMap,
    allow_cross_site: bool,
    connect: bool,
) -> bool {
    if let Some(trust) = &server.browser_trust {
        return girder_core::host::request_trust::is_trusted_api_request(
            girder_core::host::request_trust::TrustHeaders {
                host: headers.get("host").and_then(|value| value.to_str().ok()),
                origin: headers.get("origin").and_then(|value| value.to_str().ok()),
                sec_fetch_site: headers
                    .get("sec-fetch-site")
                    .and_then(|value| value.to_str().ok()),
            },
            trust,
            allow_cross_site,
        );
    }
    if connect {
        connect_is_trusted(headers, &server.trusted_origins)
    } else {
        source_is_trusted(headers, &server.trusted_origins, allow_cross_site)
    }
}

fn connect_is_trusted(headers: &HeaderMap, trusted_origins: &[String]) -> bool {
    let Some(host) = headers.get("host").and_then(|value| value.to_str().ok()) else {
        return false;
    };
    if headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        == Some("cross-site")
    {
        return false;
    }
    let hostname = hostname_of(host);
    let named = trusted_origins.iter().any(|allowed| {
        let allowed = allowed.trim_end_matches('/');
        if allowed.contains("://") {
            url::Url::parse(allowed)
                .ok()
                .and_then(|url| {
                    let authority = match url.port() {
                        Some(port) => format!("{}:{port}", url.host_str()?),
                        None => url.host_str()?.to_owned(),
                    };
                    Some(authority)
                })
                .is_some_and(|authority| {
                    authority.eq_ignore_ascii_case(host)
                        || hostname_of(&authority).eq_ignore_ascii_case(hostname)
                })
        } else {
            allowed.eq_ignore_ascii_case(host) || allowed.eq_ignore_ascii_case(hostname)
        }
    });
    if !hostname.eq_ignore_ascii_case("localhost")
        && !girder_core::is_loopback_host(hostname)
        && !named
    {
        return false;
    }
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    let Ok(origin_url) = url::Url::parse(origin) else {
        return false;
    };
    if origin_url.scheme() != "http" && origin_url.scheme() != "https" {
        return false;
    }
    let Some(origin_host) = origin_url.host_str() else {
        return false;
    };
    let origin_authority = match origin_url.port() {
        Some(port) => format!("{origin_host}:{port}"),
        None => origin_host.to_owned(),
    };
    origin_authority.eq_ignore_ascii_case(host)
        || origin_host.eq_ignore_ascii_case(hostname_of(host))
}

fn hostname_of(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split_once(']').map_or(authority, |(host, _)| host);
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().try_into().unwrap_or(u64::MAX)
        })
}

/// Converts the pure static response into an axum response without dropping cache validators.
fn static_response_response(
    static_response: girder_core::host::webserver::StaticResponse,
) -> Response {
    let mut response = Response::new(axum::body::Body::from(static_response.body));
    *response.status_mut() =
        StatusCode::from_u16(static_response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers_mut();
    if let Some(content_type) = static_response.content_type {
        if let Ok(value) = content_type.parse() {
            headers.insert(axum::http::header::CONTENT_TYPE, value);
        }
    }
    if let Some(cache_control) = static_response.cache_control {
        if let Ok(value) = cache_control.parse() {
            headers.insert(axum::http::header::CACHE_CONTROL, value);
        }
    }
    if let Some(etag) = static_response.etag {
        if let Ok(value) = etag.parse() {
            headers.insert(axum::http::header::ETAG, value);
        }
    }
    if let Some(allow) = static_response.allow {
        if let Ok(value) = allow.parse() {
            headers.insert(axum::http::header::ALLOW, value);
        }
    }
    response
}

/// Refuses a matched route before its handler reads the body.
///
/// Anonymous routes, including `/oauth/callback`, pass through with no peer. A deny policy is `403`
/// and does not call the handler. Required routes with no peer directory stay on the legacy path.
/// Invoke and open-in-app already answer admission with an HTTP status, so they are refused here.
/// The mux handler keeps the single socket admission, and the remaining `/api` handlers keep their
/// own envelopes.
async fn admit_http(
    State(server): State<RpcServer>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let routes = server.http_routes();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or("").to_owned();
    let method = request.method().to_string();
    let authorization = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let view = WebAuthView {
        method: &method,
        path: &path,
        query: &query,
        authorization: authorization.as_deref(),
    };
    let policy = routes.auth_policy(&view);
    let matched = routes
        .match_route(&path)
        .map(|(matched, _, _)| matched.to_owned());
    // Upstream DNS-rebinding & cross-site source fence (packages/client/connection/src/api-request-trust.ts):
    // applies to matched anonymous and required routes outside `/connect`.
    // OAuth browser redirects carry `Sec-Fetch-Site: cross-site` from the IdP, so only the Host fence applies there.
    if path != "/connect" {
        let allow_cross_site = path == "/oauth/callback"
            || path == "/llm-pi-ai/oauth/callback"
            || path.starts_with("/mcp/oauth/callback/");
        if !request_is_trusted(&server, request.headers(), allow_cross_site, false) {
            return plain_webserver_response(403, "forbidden".to_owned());
        }
    }
    if let Some(policy) = policy.filter(|policy| *policy != WebAuthPolicy::Deny) {
        if let Some(response) = authorize_listener(
            &server,
            WebAuthorizeRequest {
                method: method.clone(),
                path: path.clone(),
                query: query.clone(),
                authorization: authorization.clone(),
                policy,
            },
        ) {
            return response;
        }
    }
    if let Some(response) =
        refusal_before_handler(&server, request.headers(), policy, matched.as_deref())
    {
        return response;
    }
    let decision = server
        .bus
        .waterfall::<WebserverRequest, _>(
            WebRequestArgs {
                method: method.clone(),
                path: path.clone(),
                query: query.clone(),
                authorization: authorization.clone(),
            },
            move |_| Box::pin(async move { WebserverDecision::Continue }),
        )
        .await;
    match decision {
        WebserverDecision::Continue => next.run(request).await,
        WebserverDecision::Respond { status, body } => plain_webserver_response(status, body),
    }
}

/// Asks `webserver/authorize` listeners for a decision before the handler runs.
///
/// A deny policy never reaches this function. The first listener that returns a decision wins. No
/// decision leaves directory admission and the legacy open path unchanged. An allow that names no
/// peer on a required route is unavailable, matching upstream; an allow that names a peer still
/// passes through the directory, so a listener cannot mint an identity.
fn authorize_listener(server: &RpcServer, request: WebAuthorizeRequest) -> Option<Response> {
    let policy = request.policy;
    let admission = server.bus.bail::<WebserverAuthorize>(request)?;
    match admission {
        WebAdmission::Deny { status } => Some(authorize_denial(status)),
        WebAdmission::Allow { peer } => {
            if policy == WebAuthPolicy::Required && peer.is_none() {
                Some(authorize_denial(503))
            } else if peer.is_some_and(|peer| peer.aborted) {
                Some(authorize_denial(401))
            } else {
                None
            }
        }
    }
}

/// The plain refusal upstream writes when `webserver/authorize` stops a request.
fn authorize_denial(status: u16) -> Response {
    let status = match status {
        401 | 503 => status,
        _ => 403,
    };
    let body = match status {
        401 => "unauthorized",
        503 => "authentication unavailable",
        _ => "forbidden",
    };
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

fn plain_webserver_response(status: u16, body: String) -> Response {
    let mut response = Response::new(axum::body::Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// The admission refusal to write before a handler runs, when this route has one.
fn refusal_before_handler(
    server: &RpcServer,
    headers: &HeaderMap,
    policy: Option<WebAuthPolicy>,
    matched: Option<&str>,
) -> Option<Response> {
    match policy? {
        WebAuthPolicy::Anonymous => None,
        WebAuthPolicy::Deny => Some(StatusCode::FORBIDDEN.into_response()),
        WebAuthPolicy::Required => {
            if server.directory.is_none() {
                return None;
            }
            match matched? {
                "/api" | "/open-in-app" => {
                    let directory = server.directory.as_ref()?;
                    admit(directory, server, headers).err().map(|rejection| {
                        (status_of(rejection), format!("{rejection:?}")).into_response()
                    })
                }
                _ => None,
            }
        }
    }
}

/// Admits one request, or reports that it was refused.
///
/// The two inputs [`PeerDirectory::admit`] takes are decided here in the order upstream decides
/// them: the Host/Origin fence, then the credential. The credential is a header, never the body: the
/// body's `peer` is a claim, and admitting on it would restore exactly what this path removes. The
/// caller compares the claim afterwards, once an identity exists to compare it against.
fn admit(
    directory: &PeerDirectory,
    server: &RpcServer,
    headers: &HeaderMap,
) -> Result<Peer, Rejection> {
    let trusted = request_is_trusted(server, headers, false, false);
    let presented = presented_credential(server, headers);
    let credential = match &presented {
        PresentedCredential::Browser => Credential::Browser,
        PresentedCredential::Api(id) => Credential::Api(id),
        PresentedCredential::None => Credential::None,
    };
    directory.admit(trusted, credential).into()
}

enum PresentedCredential {
    Browser,
    Api(String),
    None,
}

/// The credential this request actually carries.
///
/// A mounted browser authenticator reads the signed cookie and ignores `x-girder-peer`: that header
/// is a claim, and accepting it beside a cookie would let a caller pick an operator it does not
/// hold. Without the authenticator, the header remains the deployment credential the existing
/// clients send.
fn presented_credential(server: &RpcServer, headers: &HeaderMap) -> PresentedCredential {
    if let Some(auth) = &server.browser_auth {
        let now = now_millis();
        if auth.is_authenticated(headers, server.tls.is_some(), now) {
            return PresentedCredential::Browser;
        }
        if let Some(id) = auth.authenticate_api(headers, server.tls.is_some(), now) {
            return PresentedCredential::Api(id);
        }
        if server.local_owner {
            return PresentedCredential::Browser;
        }
        return PresentedCredential::None;
    }
    if server.local_owner {
        PresentedCredential::Browser
    } else {
        PresentedCredential::None
    }
}

/// Whether the request passed the Host DNS-rebinding, Fetch-Metadata, and Origin fences.
///
/// Mirrors upstream `packages/client/connection/src/api-request-trust.ts`:
/// 1. When a `Host` header is present, its hostname must be loopback (`localhost` / loopback IP)
///    or match one of `trusted_origins` (exact `host:port` or hostname).
/// 2. Unless `allow_cross_site` is true (external OAuth IdP redirects), `Sec-Fetch-Site: cross-site`
///    is rejected.
/// 3. When `Origin` is present, it must be loopback or explicitly listed in `trusted_origins`
///    (`Origin: null` is rejected).
fn source_is_trusted(
    headers: &HeaderMap,
    trusted_origins: &[String],
    allow_cross_site: bool,
) -> bool {
    if let Some(raw_host) = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
    {
        let host_trimmed = raw_host.trim();
        let parsed = url::Url::parse(&format!("http://{host_trimmed}")).ok();
        let Some(host_url) = parsed else {
            return false;
        };
        let Some(hostname) = host_url.host_str() else {
            return false;
        };
        let host_ok = hostname.eq_ignore_ascii_case("localhost")
            || girder_core::is_loopback_host(hostname)
            || trusted_origins.iter().any(|allowed| {
                let candidate = allowed.trim().trim_end_matches('/');
                let candidate_url = if candidate.contains("://") {
                    url::Url::parse(candidate).ok()
                } else {
                    url::Url::parse(&format!("http://{candidate}")).ok()
                };
                let Some(cu) = candidate_url else {
                    return false;
                };
                match (cu.port(), host_url.port()) {
                    (Some(cp), hp) => {
                        cu.host_str()
                            .is_some_and(|ch| ch.eq_ignore_ascii_case(hostname))
                            && hp == Some(cp)
                    }
                    (None, _) => cu
                        .host_str()
                        .is_some_and(|ch| ch.eq_ignore_ascii_case(hostname)),
                }
            });
        if !host_ok {
            return false;
        }
    }
    if !allow_cross_site
        && headers
            .get("sec-fetch-site")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("cross-site"))
    {
        return false;
    }
    let Some(origin) = headers
        .get(axum::http::header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    else {
        return true;
    };
    let trimmed = origin.trim_end_matches('/');
    if trusted_origins
        .iter()
        .any(|allowed| allowed.trim_end_matches('/').eq_ignore_ascii_case(trimmed))
    {
        return true;
    }
    let Some((_scheme, authority)) = trimmed.split_once("://") else {
        return false;
    };
    let host = url::Url::parse(trimmed)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| hostname_of(authority).to_owned());
    host.eq_ignore_ascii_case("localhost") || girder_core::is_loopback_host(&host)
}

/// Admits one socket, returning its [`Connection`] or the status to refuse the upgrade with.
///
/// The upgrade is refused *before* the socket is established: a client that was never admitted must
/// not observe a `ready` frame, because `ready` is the server saying "you are connected".
fn admit_socket(
    server: &RpcServer,
    headers: &HeaderMap,
) -> Result<Option<Connection>, axum::http::StatusCode> {
    let Some(directory) = &server.directory else {
        return Ok(None);
    };
    let trusted = request_is_trusted(server, headers, false, false);
    let presented = presented_credential(server, headers);
    let credential = match &presented {
        PresentedCredential::Browser => Credential::Browser,
        PresentedCredential::Api(id) => Credential::Api(id),
        PresentedCredential::None => Credential::None,
    };
    match ConnectionOutcome::into(directory.admit_connection(trusted, credential)) {
        Ok(connection) => Ok(Some(connection)),
        Err(rejection) => Err(status_of(rejection)),
    }
}

/// The HTTP status a refusal is written with.
fn status_of(rejection: Rejection) -> axum::http::StatusCode {
    axum::http::StatusCode::from_u16(rejection.status())
        .unwrap_or(axum::http::StatusCode::FORBIDDEN)
}

async fn pi_ai_oauth_callback(uri: Uri) -> Response {
    let (status, body) =
        girder_core::credentials::pi_ai_oauth::http_callback(uri.query().unwrap_or(""));
    oauth_html_status(status, body)
}

fn oauth_html_status(status: u16, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn oauth_callback(uri: Uri) -> Response {
    let answer =
        girder_core::credentials::account_rpc::http_callback(uri.query().unwrap_or("")).await;
    let mut builder = Response::builder().status(answer.status);
    for (name, value) in answer.headers {
        if let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::try_from(name),
            axum::http::HeaderValue::try_from(value),
        ) {
            builder = builder.header(name, value);
        }
    }
    builder
        .body(axum::body::Body::from(answer.body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn upgrade(
    ws: WebSocketUpgrade,
    State(server): State<RpcServer>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let connection = match admit_socket(&server, &headers) {
        Ok(connection) => connection,
        Err(status) => return status.into_response(),
    };
    let request = WebUpgradeArgs {
        method: "GET".to_owned(),
        path: uri.path().to_owned(),
        query: uri.query().unwrap_or("").to_owned(),
        authorization: headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        peer: connection
            .as_ref()
            .map(|connection| connection.peer().id().as_str().to_owned()),
    };
    let decision = server
        .bus
        .waterfall::<WebserverUpgrade, _>(request, |_| {
            Box::pin(async { WebserverDecision::Continue })
        })
        .await;
    if let WebserverDecision::Respond { status, body } = decision {
        return plain_webserver_response(status, body);
    }
    ws.max_message_size(MAX_REQUEST_BYTES)
        .max_frame_size(MAX_REQUEST_BYTES)
        .on_upgrade(move |socket| async move {
            crate::mux::serve(
                socket,
                Arc::clone(&server.bus),
                Arc::clone(&server.watch),
                server.remote.clone(),
                connection,
                Arc::clone(&server.event_pending),
                Arc::clone(&server.event_cancels),
                Arc::clone(&server.event_streams),
                server.shutdown.clone(),
            )
            .await;
        })
        .into_response()
}

pub async fn serve_on(
    listener: tokio::net::TcpListener,
    bus: Arc<EventBus>,
    watch: Vec<&'static str>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    serve_with(listener, bus, watch, None, cancel).await
}

/// Serves the mux endpoint and the invoke endpoint, exposing `remote` methods.
///
/// # Errors
///
/// Returns the underlying I/O error when the listener fails.
pub async fn serve_with(
    listener: tokio::net::TcpListener,
    bus: Arc<EventBus>,
    watch: Vec<&'static str>,
    remote: Option<Arc<girder_core::RemoteRegistry>>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    serve_with_options(
        listener, bus, watch, remote, None, None, None, None, None, cancel,
    )
    .await
}

/// Serves with peer identity enforced.
///
/// The separate entry point rather than a flag on [`serve_with`]: turning admission on changes what
/// a client must send, and a deployment that gets it half-right has connections that fail in ways
/// the caller cannot diagnose from a boolean. A caller that wants admission calls this one and knows
/// it did.
///
/// # Errors
///
/// The listener's error, as [`serve_with`] reports it.
pub async fn serve_with_peers(
    listener: tokio::net::TcpListener,
    bus: Arc<EventBus>,
    watch: Vec<&'static str>,
    remote: Option<Arc<girder_core::RemoteRegistry>>,
    directory: Arc<girder_core::api::gateway::PeerDirectory>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    serve_with_options(
        listener,
        bus,
        watch,
        remote,
        Some(directory),
        None,
        None,
        None,
        None,
        cancel,
    )
    .await
}

/// Serves the mux, Remote methods, an optional admitted-peer directory, and an optional built
/// frontend from one listener.
///
/// This is the composition entry point used by the web profile. The older [`serve_with`] and
/// [`serve_with_peers`] functions remain as convenience wrappers for deployments without a dist
/// directory.
pub async fn serve_with_options(
    listener: tokio::net::TcpListener,
    bus: Arc<EventBus>,
    watch: Vec<&'static str>,
    remote: Option<Arc<girder_core::RemoteRegistry>>,
    directory: Option<Arc<girder_core::api::gateway::PeerDirectory>>,
    static_frontend: Option<girder_core::host::webserver::StaticConfig>,
    browser_auth: Option<Arc<crate::BrowserAuth>>,
    gzip: Option<(u8, usize)>,
    tls: Option<(String, String)>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    serve_with_options_and_uploads(
        listener,
        bus,
        watch,
        remote,
        directory,
        static_frontend,
        browser_auth,
        gzip,
        tls,
        None,
        cancel,
    )
    .await
}

/// Like [`serve_with_options`], also enabling `POST /api/session/uploadFileBinary` when `file_uploads` is provided.
pub async fn serve_with_options_and_uploads(
    listener: tokio::net::TcpListener,
    bus: Arc<EventBus>,
    watch: Vec<&'static str>,
    remote: Option<Arc<girder_core::RemoteRegistry>>,
    directory: Option<Arc<girder_core::api::gateway::PeerDirectory>>,
    static_frontend: Option<girder_core::host::webserver::StaticConfig>,
    browser_auth: Option<Arc<crate::BrowserAuth>>,
    gzip: Option<(u8, usize)>,
    tls: Option<(String, String)>,
    file_uploads: Option<FileUploadsContext>,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let mut server = RpcServer::new(bus).watching(watch);
    if let Some(remote) = remote {
        server = server.with_remote(remote);
    }
    if let Some(directory) = directory {
        server = server.with_peer_directory(directory);
    }
    if let Some(static_frontend) = static_frontend {
        if let Some(boot) = crate::client_boot::discover_from_dist(&static_frontend.dist_index) {
            eprintln!("girder web client modules: {} package(s)", boot.len());
            server = server.with_client_boot(Arc::new(boot));
        }
        server = server.with_static_frontend(static_frontend);
    }
    if let Some(browser_auth) = browser_auth {
        server = server.with_browser_auth(browser_auth);
    }
    if let Some((level, threshold)) = gzip {
        server = server.with_gzip(level, threshold);
    }
    if let Some((cert_pem, key_pem)) = tls {
        server = server.with_tls(cert_pem, key_pem);
    }
    if let Some(uploads) = file_uploads {
        server = server.with_file_uploads(uploads.catalog, uploads.attachments, uploads.staged);
    }
    serve_server(listener, server, cancel).await
}

/// Runs one assembled server to graceful shutdown.
pub async fn serve_server(
    listener: tokio::net::TcpListener,
    server: RpcServer,
    cancel: CancellationToken,
) -> std::io::Result<()> {
    let server = server.with_shutdown(cancel.clone());
    let tls = server.tls.clone();
    let directory = server.directory.clone();
    let shutdown = async move {
        cancel.cancelled().await;
        if let Some(directory) = directory {
            directory.dispose();
        }
    };
    let router = server.router();
    if let Some((cert_pem, key_pem)) = tls {
        let listener = crate::tls::TlsListener::new(listener, &cert_pem, &key_pem)?;
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await
    }
}
