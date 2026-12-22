//! End-to-end parity tests for upstream stable HTTP routes and DNS-rebinding fences.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use girder_core::{
    DesktopEnvironment, EventBus, HostPlatform, MemorySession, PairingDecision,
    RemoteConnectionConfig, RemoteConnectionService, Session, SessionCatalog, SessionEvent,
    SessionRecord,
};
use girder_rpc::{
    BrowserAuth, McpOAuthCallbacks, PluginDetailFilesStore, RpcServer, StoredChangesSummary,
    WorkspaceChangesStore, serve_server,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "girder-http-routes-parity-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch");
        Self { dir }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn spawn(server: RpcServer) -> (String, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let cancel = CancellationToken::new();
    let runner_cancel = cancel.clone();
    tokio::spawn(async move {
        let _ = serve_server(listener, server, runner_cancel).await;
    });
    (addr, cancel)
}

async fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !has_host {
        req.push_str(&format!("Host: {addr}\r\n"));
    }
    req.push_str("Connection: close\r\n");
    if !body.is_empty() {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header boundary");
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().expect("status line");
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut header_map = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            header_map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    (status, header_map, raw[split + 4..].to_vec())
}

#[tokio::test]
async fn api_file_redirects_to_version_and_serves_immutable_bytes() {
    let scratch = Scratch::new("api-file");
    let file_path = scratch.dir.join("hello.png");
    std::fs::write(&file_path, b"\x89PNG\r\n\x1a\nhello").unwrap();

    let server = RpcServer::new(Arc::new(EventBus::new()));
    let (addr, cancel) = spawn(server).await;

    // Missing path -> 400
    let (status, _, _) = send_http(&addr, "GET", "/api/file", &[], b"").await;
    assert_eq!(status, 400);

    // Relative path -> 400
    let (status, _, _) = send_http(&addr, "GET", "/api/file?path=relative/a.png", &[], b"").await;
    assert_eq!(status, 400);

    // Without version -> 302 redirect to ?path=...&v=...
    let mut qs = url::form_urlencoded::Serializer::new(String::new());
    qs.append_pair("path", file_path.to_str().unwrap());
    let unversioned = format!("/api/file?{}", qs.finish());
    let (status, headers, _) = send_http(&addr, "GET", &unversioned, &[], b"").await;
    assert_eq!(status, 302);
    let location = headers.get("location").expect("Location header").clone();
    assert!(location.starts_with("?path="), "location={location}");
    assert!(location.contains("&v="), "location={location}");

    // With version -> 200 immutable with CSP + nosniff
    let (status, headers, body) =
        send_http(&addr, "GET", &format!("/api/file{location}"), &[], b"").await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "image/png");
    assert_eq!(
        headers["cache-control"],
        "private, max-age=31536000, immutable"
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(
        headers["content-security-policy"],
        "sandbox; default-src 'none'"
    );
    assert_eq!(body.as_slice(), b"\x89PNG\r\n\x1a\nhello");

    cancel.cancel();
}

#[tokio::test]
async fn deliverables_present_host_and_changes_routes_work() {
    let changes = Arc::new(WorkspaceChangesStore::new());
    let mut diffs = BTreeMap::new();
    diffs.insert(
        0,
        json!({
            "kind": "text",
            "path": "src/lib.rs",
            "display": "src/lib.rs",
            "before": true,
            "after": true,
            "coarse": false,
            "hunks": [{ "oldStart": 1, "oldLines": 1, "newStart": 1, "newLines": 1, "lines": ["-a", "+b"] }]
        }),
    );
    changes.insert(
        "sess-1",
        5,
        StoredChangesSummary {
            turn: 2,
            cwd: "/tmp".to_owned(),
            files: vec![json!({
                "path": "src/lib.rs",
                "display": "src/lib.rs",
                "added": 1,
                "deleted": 1
            })],
            total: 1,
            added: 1,
            deleted: 1,
            diffs,
        },
    );

    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_workspace_changes(changes);
    let (addr, cancel) = spawn(server).await;

    // GET /api/present.host
    let (status, _, body) = send_http(&addr, "GET", "/api/present.host", &[], b"").await;
    assert_eq!(status, 200);
    let host: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(host["name"], "devbox");
    assert_eq!(host["available"], true);
    assert_eq!(host["fileManager"], "directory");

    // GET /api/changes.summary
    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/changes.summary?sessionId=sess-1&seq=5",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let summary: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(summary["turn"], 2);
    assert_eq!(summary["total"], 1);

    // GET /api/changes.diff
    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/changes.diff?sessionId=sess-1&seq=5&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let diff: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(diff["kind"], "text");
    assert_eq!(diff["path"], "src/lib.rs");

    cancel.cancel();
}

struct PresentCatalog {
    record: SessionRecord,
    cwd: String,
}

impl SessionCatalog for PresentCatalog {
    fn list(&self) -> girder_core::BoxFut<Vec<SessionRecord>> {
        let record = self.record.clone();
        Box::pin(async move { vec![record] })
    }

    fn read(&self, id: &str) -> girder_core::BoxFut<Option<SessionRecord>> {
        let found = (self.record.id == id).then(|| self.record.clone());
        Box::pin(async move { found })
    }

    fn create(
        &self,
        _id: &str,
    ) -> girder_core::BoxFut<Result<SessionRecord, girder_core::RemoteError>> {
        Box::pin(async { Err(girder_core::RemoteError::Failed("read-only".to_owned())) })
    }

    fn working_directory(&self, id: &str) -> Option<String> {
        (self.record.id == id).then(|| self.cwd.clone())
    }
}

#[tokio::test]
async fn present_open_uses_exact_seq_and_session_workspace() {
    let scratch = Scratch::new("present-open");
    let file = scratch.dir.join("report.md");
    std::fs::write(&file, "report").unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: scratch.dir.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![
                SessionEvent::TurnStart { turn: 1 },
                SessionEvent::DeliverablesPresented {
                    turn: 1,
                    call_id: "call-1".to_owned(),
                    files: vec![json!({ "path": file.to_string_lossy() })],
                },
            ],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=1",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, _) = send_http(&addr, "GET", "/api/present.open", &[], b"").await;
    assert_eq!(status, 400);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0&action=delete",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 400);

    cancel.cancel();
}

#[tokio::test]
async fn present_open_refuses_symlinks_and_resolves_relative_session_paths() {
    let scratch = Scratch::new("present-open-symlink");
    let source = scratch.dir.join("source.txt");
    std::fs::write(&source, "source").unwrap();
    std::os::unix::fs::symlink(&source, scratch.dir.join("link.txt")).unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: scratch.dir.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![
                SessionEvent::TurnStart { turn: 1 },
                SessionEvent::DeliverablesPresented {
                    turn: 1,
                    call_id: "call-1".to_owned(),
                    files: vec![
                        json!({ "path": "link.txt" }),
                        json!({ "path": "source.txt" }),
                    ],
                },
            ],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=1",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());

    cancel.cancel();
}

#[tokio::test]
async fn present_open_uses_the_deployment_root_when_the_session_has_no_cwd() {
    let scratch = Scratch::new("present-open-root");
    std::fs::write(scratch.dir.join("report.md"), "report").unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: String::new(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![
                SessionEvent::TurnStart { turn: 1 },
                SessionEvent::DeliverablesPresented {
                    turn: 1,
                    call_id: "call-1".to_owned(),
                    files: vec![json!({ "path": "report.md" })],
                },
            ],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog)
        .with_workspace_root(scratch.dir.clone());
    let (addr, cancel) = spawn(server).await;

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());

    cancel.cancel();
}

#[tokio::test]
async fn present_open_refuses_malformed_delivery_and_unavailable_desktop() {
    let scratch = Scratch::new("present-open-malformed");
    std::fs::write(scratch.dir.join("report.md"), "report").unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: scratch.dir.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![SessionEvent::DeliverablesPresented {
                turn: 1,
                call_id: "call-1".to_owned(),
                files: vec![json!({ "path": "report.md", "description": 1 })],
            }],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(Arc::clone(&catalog) as Arc<dyn girder_core::SessionCatalog>);
    let (addr, cancel) = spawn(server).await;
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);
    cancel.cancel();

    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(false));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 409);
    cancel.cancel();
}

#[tokio::test]
async fn changes_routes_serve_a_live_turn_summary_and_diff() {
    let scratch = Scratch::new("changes-live");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&scratch.dir)
            .env("GIT_CONFIG_COUNT", "0")
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(scratch.dir.join("a.txt"), "before\n").unwrap();
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.email=girder@example.com",
        "-c",
        "user.name=girder",
        "commit",
        "-q",
        "-m",
        "init",
    ]);

    let bus = Arc::new(EventBus::new());
    girder_core::deliverables::ensure_host(bus.as_ref()).await;
    let host = girder_core::deliverables::workspace_changes_host().expect("host");
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = host
        .service
        .recorder_for(
            "changes-live",
            Arc::clone(&session) as Arc<dyn Session>,
            scratch.dir.to_string_lossy().into_owned(),
            host.env.clone(),
        )
        .await;
    recorder.start(1).await;
    std::fs::write(scratch.dir.join("a.txt"), "after\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { turn: 1 }).then_some(index)
        })
        .expect("workspace/changes");

    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(bus).with_desktop_environment(desktop);
    let (addr, cancel) = spawn(server).await;

    let (status, _, body) = send_http(
        &addr,
        "GET",
        &format!("/api/changes.summary?sessionId=changes-live&seq={seq}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let summary: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(summary["turn"], 1);
    assert!(
        summary["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| file["path"] == "a.txt")
    );

    let (status, _, body) = send_http(
        &addr,
        "GET",
        &format!("/api/changes.diff?sessionId=changes-live&seq={seq}&index=0"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let diff: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(diff["kind"], "text");
    assert_eq!(diff["path"], "a.txt");
    assert_eq!(diff["hunks"][0]["lines"], json!(["-before", "+after"]));

    let (status, _, _) = send_http(
        &addr,
        "GET",
        &format!("/api/changes.open?sessionId=changes-live&seq={seq}&index=0"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.summary?sessionId=changes-live&seq=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    host.service.dispose_session("changes-live").await;
    let (status, _, _) = send_http(
        &addr,
        "GET",
        &format!("/api/changes.summary?sessionId=changes-live&seq={seq}"),
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    cancel.cancel();
}

#[tokio::test]
async fn present_open_rejects_unsafe_coordinates_missing_files_and_directories() {
    let scratch = Scratch::new("present-open-bounds");
    std::fs::write(scratch.dir.join("report.md"), "report").unwrap();
    std::fs::create_dir_all(scratch.dir.join("folder")).unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: scratch.dir.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![SessionEvent::DeliverablesPresented {
                turn: 1,
                call_id: "call-1".to_owned(),
                files: vec![
                    json!({ "path": "missing.md" }),
                    json!({ "path": "folder" }),
                    json!({ "path": "report.md" }),
                ],
            }],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;

    for query in [
        "/api/present.open?sessionId=owner&seq=9007199254740992&index=0",
        "/api/present.open?sessionId=owner&seq=0&index=9007199254740992",
        "/api/present.open?sessionId=owner&seq=-1&index=0",
        "/api/present.open?sessionId=owner&seq=0.1&index=0",
    ] {
        let (status, _, _) = send_http(&addr, "GET", query, &[], b"").await;
        assert_eq!(status, 400, "{query}");
    }

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=1",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=2",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());

    cancel.cancel();
}

#[tokio::test]
async fn present_open_resolves_live_session_and_external_paths() {
    let scratch = Scratch::new("present-open-live");
    let workspace = scratch.dir.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let outside = scratch.dir.join("outside.txt");
    std::fs::write(&outside, "outside").unwrap();
    std::fs::write(workspace.join("inside.txt"), "inside").unwrap();
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::DeliverablesPresented {
            turn: 1,
            call_id: "call-1".to_owned(),
            files: vec![
                json!({ "path": outside.to_string_lossy() }),
                json!({ "path": "../outside.txt" }),
                json!({ "path": "inside.txt" }),
            ],
        })
        .await
        .unwrap();
    girder_core::deliverables::register_live_session(
        "live-owner",
        girder_core::deliverables::LiveSession {
            session: Arc::clone(&session) as Arc<dyn Session>,
            cwd: Some(workspace.to_string_lossy().into_owned()),
            origin: None,
            delegation_depth: 0,
        },
    );
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new())).with_desktop_environment(desktop);
    let (addr, cancel) = spawn(server).await;

    for index in 0..3 {
        let (status, _, body) = send_http(
            &addr,
            "GET",
            &format!("/api/present.open?sessionId=live-owner&seq=0&index={index}"),
            &[],
            b"",
        )
        .await;
        assert_eq!(status, 200, "index={index}");
        let apps: Value = serde_json::from_slice(&body).unwrap();
        assert!(apps.is_array());
    }

    girder_core::deliverables::forget_live_session("live-owner");
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=live-owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    cancel.cancel();
}

#[tokio::test]
async fn changes_open_refuses_missing_files_invalid_coordinates_and_unavailable_desktop() {
    let scratch = Scratch::new("changes-open-bounds");
    std::fs::write(scratch.dir.join("kept.txt"), "kept").unwrap();
    let outside = scratch.dir.join("outside.txt");
    std::fs::write(&outside, "outside").unwrap();
    let changes = Arc::new(WorkspaceChangesStore::new());
    changes.insert(
        "sess-open",
        3,
        StoredChangesSummary {
            turn: 1,
            cwd: scratch.dir.to_string_lossy().into_owned(),
            files: vec![
                json!({ "path": "kept.txt", "display": "kept.txt", "added": 1, "deleted": 0 }),
                json!({ "path": "gone.txt", "display": "gone.txt", "added": 1, "deleted": 0 }),
                json!({
                    "path": outside.to_string_lossy(),
                    "display": outside.to_string_lossy(),
                    "added": 1,
                    "deleted": 0
                }),
            ],
            total: 3,
            added: 3,
            deleted: 0,
            diffs: BTreeMap::new(),
        },
    );
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_workspace_changes(changes);
    let (addr, cancel) = spawn(server).await;

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=1",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=2",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=9&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=other&seq=3&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0&action=remove",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 400);

    cancel.cancel();

    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(false));
    let changes = Arc::new(WorkspaceChangesStore::new());
    changes.insert(
        "sess-open",
        3,
        StoredChangesSummary {
            turn: 1,
            cwd: scratch.dir.to_string_lossy().into_owned(),
            files: vec![
                json!({ "path": "kept.txt", "display": "kept.txt", "added": 1, "deleted": 0 }),
            ],
            total: 1,
            added: 1,
            deleted: 0,
            diffs: BTreeMap::new(),
        },
    );
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_workspace_changes(changes);
    let (addr, cancel) = spawn(server).await;
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 409);
    cancel.cancel();
}

#[tokio::test]
async fn present_open_resolves_inherited_relative_paths_in_the_viewed_fork_workspace() {
    let scratch = Scratch::new("present-open-fork");
    let parent = scratch.dir.join("parent");
    let fork = scratch.dir.join("fork");
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::create_dir_all(&fork).unwrap();
    std::fs::write(parent.join("日记模板.docx"), "parent").unwrap();
    std::fs::write(fork.join("日记模板.docx"), "child").unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: fork.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "fork".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![SessionEvent::DeliverablesPresented {
                turn: 1,
                call_id: "inherited".to_owned(),
                files: vec![json!({ "path": "日记模板.docx" })],
            }],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;
    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=fork&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());
    cancel.cancel();
}

#[tokio::test]
async fn present_open_queries_applications_only_after_file_authorization() {
    let scratch = Scratch::new("present-open-apps");
    std::fs::write(scratch.dir.join("report.md"), "report").unwrap();
    let catalog = Arc::new(PresentCatalog {
        cwd: scratch.dir.to_string_lossy().into_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![SessionEvent::DeliverablesPresented {
                turn: 1,
                call_id: "call-1".to_owned(),
                files: vec![json!({ "path": "report.md" })],
            }],
        },
    });
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_session_catalog(catalog);
    let (addr, cancel) = spawn(server).await;
    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=9",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=0&index=0&action=reveal",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    cancel.cancel();
}

#[tokio::test]
async fn changes_open_refuses_symlinks_and_summary_hides_snapshot_ids() {
    let scratch = Scratch::new("changes-open-symlink");
    let source = scratch.dir.join("source.txt");
    std::fs::write(&source, "source").unwrap();
    std::os::unix::fs::symlink(&source, scratch.dir.join("link.txt")).unwrap();
    let changes = Arc::new(WorkspaceChangesStore::new());
    changes.insert(
        "sess-open",
        3,
        StoredChangesSummary {
            turn: 1,
            cwd: scratch.dir.to_string_lossy().into_owned(),
            files: vec![
                json!({ "path": "link.txt", "display": "link.txt", "added": 1, "deleted": 0 }),
                json!({ "path": "source.txt", "display": "source.txt", "added": 1, "deleted": 0 }),
            ],
            total: 2,
            added: 2,
            deleted: 0,
            diffs: BTreeMap::new(),
        },
    );
    let desktop =
        Arc::new(DesktopEnvironment::for_host(HostPlatform::Linux, "devbox").with_display(true));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_desktop_environment(desktop)
        .with_workspace_changes(changes);
    let (addr, cancel) = spawn(server).await;

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/changes.summary?sessionId=sess-open&seq=3",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let summary: Value = serde_json::from_slice(&body).unwrap();
    assert!(summary.get("snapshot").is_none());
    assert_eq!(summary["cwd"], scratch.dir.to_string_lossy().as_ref());

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    let (status, _, body) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=1",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).unwrap();
    assert!(apps.is_array());

    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=9",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);
    cancel.cancel();
}

#[tokio::test]
async fn plugin_detail_files_serve_images_and_reject_traversal() {
    let scratch = Scratch::new("detail-files");
    let img_dir = scratch.dir.join("img");
    std::fs::create_dir_all(&img_dir).unwrap();
    std::fs::write(img_dir.join("diagram.svg"), b"<svg/>").unwrap();
    std::fs::write(scratch.dir.join("package.json"), b"{}").unwrap();

    let store = Arc::new(PluginDetailFilesStore::new());
    store.register_market_document("doc-1", &scratch.dir, "README.md");
    store.register_manager_bundle("my-bundle", &scratch.dir);

    let server = RpcServer::new(Arc::new(EventBus::new())).with_plugin_detail_files(store);
    let (addr, cancel) = spawn(server).await;

    // Market detail SVG succeeds with sandbox CSP
    let (status, headers, _) = send_http(
        &addr,
        "GET",
        "/api/plugin-market/detail-file?document=doc-1&path=img/diagram.svg",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "image/svg+xml");
    assert_eq!(headers["content-security-policy"], "sandbox");

    // Non-image or traversal -> 404
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/plugin-market/detail-file?document=doc-1&path=../../package.json",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 404);

    // Manager bundle detail SVG succeeds with no-store
    let (status, headers, _) = send_http(
        &addr,
        "GET",
        "/api/plugin-manager/detail-file?bundle=my-bundle&document=README.md&path=/img/diagram.svg",
        &[],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(headers["cache-control"], "no-store");

    cancel.cancel();
}

#[tokio::test]
async fn remote_qr_login_pairing_and_mcp_oauth_callbacks_work() {
    let mut cfg = RemoteConnectionConfig::default();
    cfg.advertised_url = "https://dsh.example.com/".to_owned();
    cfg.pairing_interval_ms = 0;
    cfg.pairing_poll_interval_ms = 0;
    let rc = Arc::new(RemoteConnectionService::new(cfg));
    let auth = Arc::new(BrowserAuth::random(Duration::from_secs(3600)));
    let callbacks = Arc::new(McpOAuthCallbacks::new());

    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_browser_auth(Arc::clone(&auth))
        .with_remote_connection(Arc::clone(&rc))
        .with_mcp_oauth_callbacks(Arc::clone(&callbacks));
    let (addr, cancel) = spawn(server).await;

    // 1. Pairing client.js
    let (status, headers, body) = send_http(&addr, "GET", "/pairing/client.js", &[], b"").await;
    assert_eq!(status, 200);
    assert!(headers["content-type"].contains("javascript"));
    assert!(String::from_utf8_lossy(&body).contains("dsh-device-pairing"));

    // 2. Pairing request -> owner approves -> status returns completed + Set-Cookie
    let id = "11111111-2222-3333-4444-555555555555";
    let secret = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef0123456789_";
    assert_eq!(secret.len(), 43);
    let payload = json!({ "id": id, "secret": secret }).to_string();
    let (status, _, body) = send_http(
        &addr,
        "POST",
        "/pairing/request",
        &[("content-type", "application/json")],
        payload.as_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    let ticket: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(ticket["id"], id);

    // Approve via service (same as `remoteConnection.decidePairing`)
    let decision = rc.decide_pairing(id, PairingDecision::Allow);
    assert_eq!(decision.as_str(), "approved");

    let (status, headers, body) = send_http(
        &addr,
        "POST",
        "/pairing/status",
        &[("content-type", "application/json")],
        payload.as_bytes(),
    )
    .await;
    assert_eq!(status, 200);
    assert!(headers.contains_key("set-cookie"));
    let status_body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status_body["status"], "completed");

    // 3. QR login POST /?login=qr
    let qr_ticket = rc.create_ticket().unwrap();
    let token = qr_ticket["url"]
        .as_str()
        .unwrap()
        .split("#token=")
        .nth(1)
        .unwrap()
        .to_owned();
    let (status, headers, _) = send_http(
        &addr,
        "POST",
        "/?login=qr",
        &[("content-type", "text/plain")],
        token.as_bytes(),
    )
    .await;
    assert_eq!(status, 204);
    assert!(headers.contains_key("set-cookie"));

    // Second use is one-shot -> 410 Gone
    let (status, _, _) = send_http(
        &addr,
        "POST",
        "/?login=qr",
        &[("content-type", "text/plain")],
        token.as_bytes(),
    )
    .await;
    assert_eq!(status, 410);

    // 4. MCP OAuth callback
    let rx = callbacks.register("deadbeef", "state-123");
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/mcp/oauth/callback/deadbeef?state=state-123&code=auth-code-9",
        &[("sec-fetch-site", "cross-site")],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    let outcome = rx.await.unwrap().unwrap();
    assert_eq!(outcome.code, "auth-code-9");

    // 5. DNS rebinding fence blocks untrusted Host header on non-/connect routes
    let (status, _, _) = send_http(
        &addr,
        "GET",
        "/api/present.host",
        &[("host", "attacker.evil:8080")],
        b"",
    )
    .await;
    assert_eq!(status, 403);

    cancel.cancel();
}
