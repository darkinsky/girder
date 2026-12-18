//! End-to-end protocol tests over a real loopback socket for the upstream Connection HTTP RPC
//! envelope (`POST /api/<namespace>/<method>`).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking; the failure message is the test output"
)]

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use girder_core::api::config::WorkspaceRegistry;
use girder_core::{EventBus, RemoteCall, RemoteError, RemoteRegistry};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

const BODY_LIMIT: usize = 4 * 1024 * 1024;
const CALLS: usize = 16;

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|e| panic!("expected JSON body ({e}), got: {:?}", self.body))
    }
}

async fn send(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResponse {
    let mut stream = TcpStream::connect(address)
        .await
        .expect("connect to test server");

    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");

    stream
        .write_all(head.as_bytes())
        .await
        .expect("write request head");
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("read complete response");

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "malformed HTTP response: {:?}",
                String::from_utf8_lossy(&raw)
            )
        });

    let head_str = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head_str.split("\r\n");
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");

    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            parsed_headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }

    let body_bytes = &raw[split + 4..];
    let body = if parsed_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    }) {
        decode_chunked(body_bytes)
    } else {
        String::from_utf8_lossy(body_bytes).into_owned()
    };

    HttpResponse {
        status,
        headers: parsed_headers,
        body,
    }
}

fn decode_chunked(mut bytes: &[u8]) -> String {
    let mut out = Vec::new();
    loop {
        let Some(pos) = bytes.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = std::str::from_utf8(&bytes[..pos]).unwrap_or("0").trim();
        let size = usize::from_str_radix(size_str, 16).unwrap_or(0);
        bytes = &bytes[pos + 2..];
        if size == 0 || bytes.len() < size {
            break;
        }
        out.extend_from_slice(&bytes[..size]);
        bytes = &bytes[size.min(bytes.len())..];
        if bytes.starts_with(b"\r\n") {
            bytes = &bytes[2..];
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct TestServer {
    address: SocketAddr,
    cancel: CancellationToken,
}

impl TestServer {
    async fn invoke(&self, namespace: &str, method: &str, args: Value) -> HttpResponse {
        let endpoint = format!("{namespace}/{method}");
        let body = json!({
            "type": "client-request",
            "rpcId": "rpc-1",
            "method": endpoint,
            "payload": { "args": args },
        })
        .to_string();
        send(
            self.address,
            "POST",
            &format!("/api/{endpoint}"),
            &[("Content-Type", "application/json")],
            body.as_bytes(),
        )
        .await
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn start(remote: Option<Arc<RemoteRegistry>>) -> TestServer {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral port");
    let address = listener.local_addr().expect("the listener has an address");
    let cancel = CancellationToken::new();
    let stop = cancel.clone();

    tokio::spawn(async move {
        let _ = girder_rpc::serve_with(
            listener,
            Arc::new(EventBus::new()),
            Vec::new(),
            remote,
            stop,
        )
        .await;
    });

    TestServer { address, cancel }
}

fn test_registry() -> RemoteRegistry {
    let mut registry = RemoteRegistry::new();

    registry.register("test", "echo", |call: RemoteCall| {
        Box::pin(async move { Ok(call.args.get("value").cloned().unwrap_or(Value::Null)) })
    });
    registry.register("test", "slowEcho", |call: RemoteCall| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(call.args.get("value").cloned().unwrap_or(Value::Null))
        })
    });
    registry.register("test", "fail", |_call: RemoteCall| {
        Box::pin(async move { Err(RemoteError::Failed("could not do the thing".to_owned())) })
    });
    registry.declare_unimplemented("test", &["ghost"]);

    let workspaces = Arc::new(WorkspaceRegistry::new());
    girder_core::register_workspace_methods(&mut registry, &workspaces);

    registry
}

fn error_parts(response: &HttpResponse) -> (String, String) {
    let body = response.json();
    assert_eq!(body["type"], "server-response", "body: {}", response.body);
    assert_eq!(body["result"]["ok"], false, "body: {}", response.body);
    let error = &body["result"]["error"];
    (
        error["code"]
            .as_str()
            .unwrap_or_else(|| panic!("`error.code` must be a string: {}", response.body))
            .to_owned(),
        error["message"]
            .as_str()
            .unwrap_or_else(|| panic!("`error.message` must be a string: {}", response.body))
            .to_owned(),
    )
}

#[tokio::test]
async fn a_successful_invoke_returns_the_server_response_envelope() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let response = server
        .invoke("test", "echo", json!({ "value": "hello" }))
        .await;

    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.header("content-type"), Some("application/json"));

    let body = response.json();
    assert_eq!(body["type"], "server-response");
    assert_eq!(body["rpcId"], "rpc-1");
    assert_eq!(body["result"]["ok"], true);
    assert_eq!(body["result"]["value"], json!("hello"));
}

#[tokio::test]
async fn a_method_failure_returns_the_error_envelope_over_http_200() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let response = server.invoke("test", "fail", json!({})).await;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let (code, message) = error_parts(&response);
    assert_eq!(code, "FAILED");
    assert!(
        message.contains("could not do the thing"),
        "got {message:?}"
    );
}

#[tokio::test]
async fn an_unknown_method_reports_the_unknown_method_code() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let response = server
        .invoke("no.such.namespace", "nothing", json!({}))
        .await;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let (code, message) = error_parts(&response);
    assert_eq!(code, "UNKNOWN_METHOD", "body: {}", response.body);
    assert!(
        message.contains("no.such.namespace.nothing"),
        "got {message:?}"
    );
}

#[tokio::test]
async fn a_declared_gap_is_not_reported_as_an_unknown_method() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let response = server.invoke("test", "ghost", json!({})).await;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let (code, message) = error_parts(&response);
    assert_eq!(code, "NOT_IMPLEMENTED", "body: {}", response.body);
    assert!(message.contains("test.ghost"), "got {message:?}");
}

#[tokio::test]
async fn invalid_arguments_report_the_invalid_arguments_code() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let response = server.invoke("workspace", "create", json!({})).await;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let (code, message) = error_parts(&response);
    assert_eq!(code, "INVALID_ARGUMENTS", "body: {}", response.body);
    assert!(message.contains("path"), "got {message:?}");
}

#[tokio::test]
async fn malformed_json_and_bad_envelopes_are_rejected_and_server_keeps_serving() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let truncated = send(
        server.address,
        "POST",
        "/api/test/echo",
        &[("Content-Type", "application/json")],
        br#"{"type": "client-request""#,
    )
    .await;
    assert!((400..500).contains(&truncated.status), "{}", truncated.body);

    let wrong_envelope = send(
        server.address,
        "POST",
        "/api/test/echo",
        &[("Content-Type", "application/json")],
        br#"{"type":"client-request","rpcId":"1","method":"other/echo","payload":{}}"#,
    )
    .await;
    assert_eq!(wrong_envelope.status, 200, "{}", wrong_envelope.body);
    let (code, _) = error_parts(&wrong_envelope);
    assert_eq!(code, "gateway/bad-request");

    let response = server
        .invoke("test", "echo", json!({ "value": "still alive" }))
        .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    assert_eq!(response.json()["result"]["value"], json!("still alive"));
}

#[tokio::test]
async fn a_request_larger_than_the_body_limit_is_rejected() {
    let server = start(Some(Arc::new(test_registry()))).await;

    let oversized = "x".repeat(BODY_LIMIT + 64 * 1024);
    let body = json!({
        "type": "client-request",
        "rpcId": "rpc-big",
        "method": "test/echo",
        "payload": { "args": { "value": oversized } },
    })
    .to_string();
    assert!(body.len() > BODY_LIMIT);

    let response = send(
        server.address,
        "POST",
        "/api/test/echo",
        &[("Content-Type", "application/json")],
        body.as_bytes(),
    )
    .await;
    assert_eq!(response.status, 413, "{}", response.body);

    let response = server
        .invoke("test", "echo", json!({ "value": "after" }))
        .await;
    assert_eq!(response.status, 200, "body: {}", response.body);
}

#[tokio::test]
async fn concurrent_invokes_keep_their_own_responses() {
    let server = start(Some(Arc::new(test_registry()))).await;
    let address = server.address;
    let mut handles = Vec::with_capacity(CALLS);

    for index in 0..CALLS {
        handles.push(tokio::spawn(async move {
            let value = format!("request-{index}");
            let method = if index % 2 == 0 { "slowEcho" } else { "echo" };
            let endpoint = format!("test/{method}");
            let body = json!({
                "type": "client-request",
                "rpcId": format!("rpc-{index}"),
                "method": endpoint,
                "payload": { "args": { "value": value } },
            })
            .to_string();
            let response = send(
                address,
                "POST",
                &format!("/api/{endpoint}"),
                &[("Content-Type", "application/json")],
                body.as_bytes(),
            )
            .await;
            (index, value, response)
        }));
    }

    for handle in handles {
        let (index, value, response) = handle.await.expect("task must not panic");
        assert_eq!(response.status, 200, "call {index}: {}", response.body);
        let body = response.json();
        assert_eq!(
            body["result"]["ok"], true,
            "call {index}: {}",
            response.body
        );
        assert_eq!(body["result"]["value"], value);
    }
}

#[tokio::test]
async fn the_root_path_is_empty_without_a_configured_frontend() {
    let server = start(Some(Arc::new(test_registry()))).await;
    let response = send(server.address, "GET", "/", &[], b"").await;
    assert_eq!(response.status, 404, "body: {}", response.body);
}

#[tokio::test]
async fn rpc_call_reports_service_unavailable_without_a_remote_registry() {
    let server = start(None).await;

    let response = server.invoke("test", "echo", json!({})).await;
    assert_eq!(response.status, 200, "body: {}", response.body);
    let (code, _) = error_parts(&response);
    assert_eq!(code, "gateway/service-unavailable");

    let page = send(server.address, "GET", "/", &[], b"").await;
    assert_eq!(page.status, 404, "body: {}", page.body);
}
