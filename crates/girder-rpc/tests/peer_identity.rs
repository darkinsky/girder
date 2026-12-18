//! Strict peer admission tests over the upstream HTTP RPC envelope (`POST /api/<ns>/<method>`)
//! and signed `BrowserAuth` cookies.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::{HeaderMap, Method};
use girder_core::api::gateway::{Interactions, PeerDirectory, Principal};
use girder_core::{EventBus, RemoteCall, RemoteRegistry};
use girder_rpc::{BrowserAuth, ConnectAuth, RpcServer};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

const WHOAMI_PATH: &str = "/api/probe/whoami";

struct Server {
    address: SocketAddr,
    cancel: CancellationToken,
    calls: Arc<AtomicUsize>,
    auth: Arc<BrowserAuth>,
}

impl Server {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn api_cookie(&self, peer_id: &str) -> String {
        let mut headers = HeaderMap::new();
        headers.insert("host", self.address.to_string().parse().unwrap());
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        match self.auth.authorize_connect(
            &Method::GET,
            "/connect?token=launch-token",
            &headers,
            false,
            now_ms,
            |_| peer_id.to_owned(),
        ) {
            ConnectAuth::Redirect { set_cookie, .. } => set_cookie
                .split(';')
                .next()
                .expect("cookie pair")
                .to_owned(),
            other => panic!("unexpected connect outcome: {other:?}"),
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn registry(calls: Arc<AtomicUsize>) -> Arc<RemoteRegistry> {
    let mut remote = RemoteRegistry::new();
    remote.register("probe", "whoami", move |call: RemoteCall| {
        calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { Ok(json!({ "peer": call.peer })) })
    });
    Arc::new(remote)
}

async fn start_on(bus: Arc<EventBus>, build: impl FnOnce(RpcServer) -> RpcServer) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let auth = Arc::new(BrowserAuth::new(
        "launch-token",
        [9u8; 32],
        Duration::from_secs(3600),
    ));
    let server = build(
        RpcServer::new(bus)
            .with_remote(registry(Arc::clone(&calls)))
            .with_browser_auth(Arc::clone(&auth)),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, server.router())
            .with_graceful_shutdown(async move { token.cancelled().await })
            .await;
    });
    Server {
        address,
        cancel,
        calls,
        auth,
    }
}

async fn start(build: impl FnOnce(RpcServer) -> RpcServer) -> Server {
    start_on(Arc::new(EventBus::new()), build).await
}

fn directory_with_operator() -> (Arc<PeerDirectory>, String) {
    let directory = PeerDirectory::new();
    let peer = directory.publish(Principal::named("operator", "ci"), Interactions::Answer);
    let id = peer.id().as_str().to_owned();
    (Arc::new(directory), id)
}

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("body must be JSON ({error}): {}", self.body))
    }
}

fn rpc_body() -> Value {
    json!({
        "type": "client-request",
        "rpcId": "rpc-1",
        "method": "probe/whoami",
        "payload": { "args": {} },
    })
}

async fn post_raw(server: &Server, headers: &[(&str, &str)], payload: &[u8]) -> Response {
    request(server, "POST", WHOAMI_PATH, headers, payload).await
}

async fn get(server: &Server, path: &str) -> Response {
    request(server, "GET", path, &[], b"").await
}

async fn post(server: &Server, headers: &[(&str, &str)], body: &Value) -> Response {
    request(
        server,
        "POST",
        WHOAMI_PATH,
        headers,
        body.to_string().as_bytes(),
    )
    .await
}

async fn request(
    server: &Server,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    payload: &[u8],
) -> Response {
    let authority = server.address.to_string();
    let mut stream = tokio::net::TcpStream::connect(authority.as_str())
        .await
        .unwrap();
    let mut raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: {authority}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        payload.len()
    );
    for (name, value) in headers {
        raw.push_str(name);
        raw.push_str(": ");
        raw.push_str(value);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    if !payload.is_empty() {
        stream.write_all(payload).await.unwrap();
    }
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&buf[..split]);
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = String::from_utf8_lossy(&buf[split + 4..]).into_owned();
    Response { status, body }
}

#[tokio::test]
async fn strict_mode_refuses_api_before_reading_the_body() {
    let (directory, _credential) = directory_with_operator();
    let server = start(|server| server.with_peer_directory(directory)).await;

    let response = post_raw(&server, &[], b"not-json").await;
    assert_eq!(response.status, 401, "{}", response.body);
    assert_eq!(server.calls(), 0);
}

#[tokio::test]
async fn oauth_callback_stays_anonymous_when_a_directory_is_mounted() {
    let (directory, _credential) = directory_with_operator();
    let server = start(|server| server.with_peer_directory(directory)).await;

    let response = get(&server, "/oauth/callback").await;
    assert_eq!(response.status, 400, "{}", response.body);
}

#[tokio::test]
async fn the_production_deny_route_answers_forbidden_without_a_handler() {
    let (directory, _credential) = directory_with_operator();
    let server = start(|server| server.with_peer_directory(directory)).await;

    let response = get(&server, "/denied").await;
    assert_eq!(response.status, 403, "{}", response.body);
}

#[tokio::test]
async fn webserver_authorize_refuses_rpc_before_the_handler() {
    let bus = Arc::new(EventBus::new());
    bus.on_bail::<girder_core::host::authorize::WebserverAuthorize, _>(
        "test",
        girder_core::Order::Append,
        |request| {
            (request.path == WHOAMI_PATH)
                .then_some(girder_core::host::webserver::WebAdmission::Deny { status: 403 })
        },
    );
    let (directory, credential) = directory_with_operator();
    let server = start_on(bus, |server| server.with_peer_directory(directory)).await;
    let cookie = server.api_cookie(&credential);

    let response = post(&server, &[("Cookie", cookie.as_str())], &rpc_body()).await;
    assert_eq!(response.status, 403, "{}", response.body);
    assert_eq!(server.calls(), 0);

    let callback = get(&server, "/oauth/callback").await;
    assert_eq!(callback.status, 400, "{}", callback.body);
}

#[tokio::test]
async fn webserver_request_can_short_circuit_before_the_handler() {
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall::<girder_core::host::authorize::WebserverRequest, _>(
        "test",
        girder_core::Order::Append,
        |request, _next| {
            Box::pin(async move {
                if request.path == WHOAMI_PATH {
                    girder_core::host::authorize::WebserverDecision::Respond {
                        status: 418,
                        body: "request middleware".to_owned(),
                    }
                } else {
                    girder_core::host::authorize::WebserverDecision::Continue
                }
            })
        },
    );
    let (directory, credential) = directory_with_operator();
    let server = start_on(bus, |server| server.with_peer_directory(directory)).await;
    let cookie = server.api_cookie(&credential);

    let response = post(&server, &[("Cookie", cookie.as_str())], &rpc_body()).await;
    assert_eq!(response.status, 418, "{}", response.body);
    assert_eq!(response.body, "request middleware");
    assert_eq!(server.calls(), 0);
}

#[tokio::test]
async fn strict_mode_admits_signed_cookie_and_injects_peer_id() {
    let (directory, credential) = directory_with_operator();
    let server = start(|server| server.with_peer_directory(directory)).await;
    let cookie = server.api_cookie(&credential);

    let response = post(&server, &[("Cookie", cookie.as_str())], &rpc_body()).await;
    assert_eq!(response.status, 200, "{}", response.body);
    assert_eq!(response.json()["result"]["value"]["peer"], credential);
    assert_eq!(server.calls(), 1);
}

#[tokio::test]
async fn strict_mode_rejects_unknown_and_revoked_peers() {
    let directory = Arc::new(PeerDirectory::new());
    let peer = directory.publish(Principal::named("operator", "ci"), Interactions::Answer);
    let id = peer.id().as_str().to_owned();
    let server = start(|server| server.with_peer_directory(Arc::clone(&directory))).await;

    let unknown_cookie = server.api_cookie("peer-404");
    let unknown = post(&server, &[("Cookie", unknown_cookie.as_str())], &rpc_body()).await;
    assert_eq!(unknown.status, 401, "{}", unknown.body);
    assert_eq!(server.calls(), 0);

    let valid_cookie = server.api_cookie(&id);
    let before = post(&server, &[("Cookie", valid_cookie.as_str())], &rpc_body()).await;
    assert_eq!(before.status, 200, "{}", before.body);

    let _ = peer.dispose();
    let after = post(&server, &[("Cookie", valid_cookie.as_str())], &rpc_body()).await;
    assert_eq!(after.json()["result"]["ok"], false, "{}", after.body);
    assert_eq!(
        after.json()["result"]["error"]["code"],
        "gateway/peer-disposed"
    );
    assert_eq!(server.calls(), 1);
}

#[tokio::test]
async fn origin_fence_blocks_untrusted_and_allows_trusted_origins() {
    let (directory, credential) = directory_with_operator();
    let server = start(|server| {
        server
            .with_peer_directory(directory)
            .trusting_origins(vec!["https://console.example".to_owned()])
    })
    .await;
    let cookie = server.api_cookie(&credential);

    for bad_origin in ["https://evil.example", "null"] {
        let denied = post(
            &server,
            &[("Cookie", cookie.as_str()), ("Origin", bad_origin)],
            &rpc_body(),
        )
        .await;
        assert_eq!(denied.status, 403, "origin {bad_origin}: {}", denied.body);
    }

    for good_origin in ["http://localhost:3000", "https://console.example"] {
        let allowed = post(
            &server,
            &[("Cookie", cookie.as_str()), ("Origin", good_origin)],
            &rpc_body(),
        )
        .await;
        assert_eq!(
            allowed.status, 200,
            "origin {good_origin}: {}",
            allowed.body
        );
    }
}

#[tokio::test]
async fn trusted_host_fence_rejects_foreign_hosts_and_admits_the_configured_set() {
    let trust = girder_core::host::request_trust::compile_browser_trust(
        &["lab.internal".to_owned()],
        Some("https://app.example/ui"),
        Some("10.1.2.3".to_owned()),
        false,
    )
    .expect("trust");
    let (directory, credential) = directory_with_operator();
    let server = start(|server| {
        server
            .with_peer_directory(directory)
            .with_browser_trust(trust)
    })
    .await;
    let cookie = server.api_cookie(&credential);
    let loopback = server.address.to_string();

    let foreign = request_host(&server, Some("evil.example"), &[]).await;
    assert_eq!(foreign.status, 403, "{}", foreign.body);
    let missing = request_host(&server, None, &[]).await;
    assert!(
        missing.status == 400 || missing.status == 403,
        "missing Host must not be admitted: {}",
        missing.status
    );
    let cross = request_host(
        &server,
        Some(&loopback),
        &[
            ("Cookie", cookie.as_str()),
            ("Sec-Fetch-Site", "cross-site"),
        ],
    )
    .await;
    assert_eq!(cross.status, 403, "{}", cross.body);
    let mismatched = request_host(
        &server,
        Some("lab.internal"),
        &[("Origin", "https://elsewhere.example")],
    )
    .await;
    assert_eq!(mismatched.status, 403, "{}", mismatched.body);

    let named = request_host(&server, Some("lab.internal:9"), &[]).await;
    assert_ne!(named.status, 403, "{}", named.body);
    let public_host = request_host(&server, Some("app.example"), &[]).await;
    assert_ne!(public_host.status, 403, "{}", public_host.body);
    let bind = request_host(&server, Some("10.1.2.3:9"), &[]).await;
    assert_ne!(bind.status, 403, "{}", bind.body);
    let local = request_host(&server, Some(&loopback), &[("Cookie", cookie.as_str())]).await;
    assert_eq!(local.status, 200, "{}", local.body);
    assert_eq!(server.calls(), 1);
}

async fn request_host(server: &Server, host: Option<&str>, headers: &[(&str, &str)]) -> Response {
    let authority = server.address.to_string();
    let mut stream = tokio::net::TcpStream::connect(authority.as_str())
        .await
        .unwrap();
    let payload = rpc_body().to_string();
    let mut raw = format!(
        "POST {WHOAMI_PATH} HTTP/1.1\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        payload.len()
    );
    if let Some(host) = host {
        raw.push_str("Host: ");
        raw.push_str(host);
        raw.push_str("\r\n");
    }
    for (name, value) in headers {
        raw.push_str(name);
        raw.push_str(": ");
        raw.push_str(value);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    stream.write_all(payload.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("headers");
    let head = String::from_utf8_lossy(&buf[..split]);
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = String::from_utf8_lossy(&buf[split + 4..]).into_owned();
    Response { status, body }
}
