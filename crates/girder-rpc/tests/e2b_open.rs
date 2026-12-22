//! E2B desktop-open routes refuse unmapped sandbox paths. Mock only.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use girder_core::e2b::Config;
use girder_core::e2b::mock::MockE2B;
use girder_core::{
    DesktopEnvironment, EventBus, HostPlatform, SessionCatalog, SessionEvent, SessionRecord,
};
use girder_rpc::{RpcServer, StoredChangesSummary, WorkspaceChangesStore, serve_server};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

fn world_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn config_for(mock: &MockE2B) -> Config {
    Config {
        api_key: Some("test-key".to_owned()),
        api_url: Some(mock.url.clone()),
        cwd: "/home/user/workspace".to_owned(),
        timeout_ms: 60_000.0,
        ..Config::default()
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

async fn send_http_body(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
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
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, raw[split + 4..].to_vec())
}

async fn send_http(addr: &str, method: &str, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header boundary");
    let head = String::from_utf8_lossy(&raw[..split]);
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, raw[split + 4..].to_vec())
}

async fn send_http_headers(addr: &str, method: &str, path: &str) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header boundary");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    (status, head, raw[split + 4..].to_vec())
}

fn header_value(head: &str, name: &str) -> Option<String> {
    let prefix = format!("{}:", name.to_ascii_lowercase());
    head.lines().skip(1).find_map(|line| {
        let lower = line.to_ascii_lowercase();
        lower
            .starts_with(&prefix)
            .then(|| {
                line.split_once(':')
                    .map(|(_, value)| value.trim().to_owned())
            })
            .flatten()
    })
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

fn write_host_decoy(path: &str, bytes: &[u8]) -> Option<std::path::PathBuf> {
    let host = std::path::PathBuf::from(path);
    if host.exists() {
        return None;
    }
    if let Some(parent) = host.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&host, bytes).ok().map(|_| host)
}

fn clear_host_decoy(path: Option<std::path::PathBuf>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

#[tokio::test]
async fn present_open_under_e2b_refuses_unmapped_host_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/report.md", "sandbox-present\n")
        .await
        .expect("sandbox file");
    let decoy = write_host_decoy("/home/user/workspace/report.md", b"host-present\n");

    let catalog = Arc::new(PresentCatalog {
        cwd: "/home/user/workspace".to_owned(),
        record: SessionRecord {
            id: "owner".to_owned(),
            updated_at: 0,
            blank: false,
            events: vec![
                SessionEvent::TurnStart { turn: 1 },
                SessionEvent::DeliverablesPresented {
                    turn: 1,
                    call_id: "call-1".to_owned(),
                    files: vec![json!({ "path": "/home/user/workspace/report.md" })],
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

    let (status, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0",
    )
    .await;
    assert_eq!(status, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Path has no verified Host path."
    );

    let (status, body) = send_http(
        &addr,
        "POST",
        "/api/present.open?sessionId=owner&seq=1&index=0",
    )
    .await;
    assert_eq!(status, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Path has no verified Host path."
    );

    world
        .mount
        .fs
        .remove_path("/home/user/workspace/report.md")
        .await
        .expect("remove sandbox");
    let host_still = write_host_decoy("/home/user/workspace/report.md", b"host-only\n");
    let (status, body) = send_http(
        &addr,
        "GET",
        "/api/present.open?sessionId=owner&seq=1&index=0",
    )
    .await;
    assert_eq!(
        status,
        404,
        "host same-name file must not open: {}",
        String::from_utf8_lossy(&body)
    );

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    clear_host_decoy(decoy);
    clear_host_decoy(host_still);
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn changes_open_under_e2b_refuses_unmapped_host_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/a.txt", "sandbox-change\n")
        .await
        .expect("sandbox file");
    let decoy = write_host_decoy("/home/user/workspace/a.txt", b"host-change\n");

    let changes = Arc::new(WorkspaceChangesStore::new());
    changes.insert(
        "sess-open",
        3,
        StoredChangesSummary {
            turn: 1,
            cwd: "/home/user/workspace".to_owned(),
            files: vec![json!({
                "path": "a.txt",
                "display": "a.txt",
                "added": 1,
                "deleted": 0
            })],
            total: 1,
            added: 1,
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

    let (status, body) = send_http(
        &addr,
        "GET",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0",
    )
    .await;
    assert_eq!(status, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Path has no verified Host path."
    );

    let (status, body) = send_http(
        &addr,
        "POST",
        "/api/changes.open?sessionId=sess-open&seq=3&index=0",
    )
    .await;
    assert_eq!(status, 422, "{}", String::from_utf8_lossy(&body));
    assert_eq!(
        String::from_utf8_lossy(&body),
        "Path has no verified Host path."
    );

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    clear_host_decoy(decoy);
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn api_file_under_e2b_serves_sandbox_bytes_not_host_decoy() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_bytes("/home/user/workspace/preview.png", b"SANDBOX-PNG")
        .await
        .expect("sandbox file");
    let decoy = write_host_decoy("/home/user/workspace/preview.png", b"HOST-PNG");
    let host_only = write_host_decoy("/home/user/workspace/host-only.png", b"HOST-ONLY");

    let server = RpcServer::new(Arc::new(EventBus::new()));
    let (addr, cancel) = spawn(server).await;

    let mut qs = url::form_urlencoded::Serializer::new(String::new());
    qs.append_pair("path", "/home/user/workspace/preview.png");
    let unversioned = format!("/api/file?{}", qs.finish());
    let (status, head, _) = send_http_headers(&addr, "GET", &unversioned).await;
    assert_eq!(status, 302, "{head}");
    let location = header_value(&head, "location").expect("Location");
    assert!(location.contains("v="), "{location}");

    let (status, _, body) = send_http_headers(&addr, "GET", &format!("/api/file{location}")).await;
    assert_eq!(status, 200);
    assert_eq!(body, b"SANDBOX-PNG");
    assert_ne!(body, b"HOST-PNG");

    let mut host_qs = url::form_urlencoded::Serializer::new(String::new());
    host_qs.append_pair("path", "/home/user/workspace/host-only.png");
    let (status, body) = send_http(&addr, "GET", &format!("/api/file?{}", host_qs.finish())).await;
    assert_eq!(
        status,
        404,
        "host-only file must not be served: {}",
        String::from_utf8_lossy(&body)
    );

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    clear_host_decoy(decoy);
    clear_host_decoy(host_only);
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

fn write_executable(path: &std::path::Path, script: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create bin parent");
    }
    std::fs::write(path, script).expect("write script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).expect("chmod");
    }
}

#[tokio::test]
async fn open_in_app_under_e2b_does_not_launch_host_same_path_directory() {
    let _guard = world_lock();
    let host_dir =
        std::env::temp_dir().join(format!("girder-e2b-open-in-app-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&host_dir);
    std::fs::create_dir_all(&host_dir).expect("host directory");
    let bin = host_dir.join("bin");
    let launch_marker = host_dir.join("launched.txt");
    write_executable(
        &bin.join("code"),
        &format!(
            "#!/bin/sh\nprintf 'launched\\n' > '{}'\n",
            launch_marker.display()
        ),
    );
    let mut env = BTreeMap::new();
    env.insert(
        "PATH".to_owned(),
        format!("{}:/usr/bin:/bin", bin.display()),
    );
    let service = girder_core::OpenInAppService::with_facts(girder_core::OpenInAppHostFacts {
        platform: "linux".to_owned(),
        ssh: false,
        env,
        home: host_dir.clone(),
        application_roots: Vec::new(),
        launch_watch: Duration::from_millis(80),
    });

    let mock = MockE2B::start();
    let mut config = config_for(&mock);
    config.cwd = host_dir.to_string_lossy().into_owned();
    let world = girder_core::e2b::install_config(config)
        .await
        .expect("install");
    world
        .mount
        .fs
        .make_dir(&host_dir.to_string_lossy())
        .await
        .expect("sandbox directory");

    let server = RpcServer::new(Arc::new(EventBus::new())).with_open_in_app(service);
    let (addr, cancel) = spawn(server).await;
    let body = serde_json::to_vec(&json!({
        "app": "vscode",
        "path": host_dir.to_string_lossy(),
    }))
    .unwrap();
    let (status, response) = send_http_body(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        &body,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(status, 422, "{}", String::from_utf8_lossy(&response));
    let parsed: serde_json::Value = serde_json::from_slice(&response).expect("json");
    assert_eq!(parsed["message"], "Path has no verified Host path.");
    assert!(
        !launch_marker.exists(),
        "open-in-app must not launch a Host app for an unmapped remote path"
    );

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(20)).await;
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
    let _ = std::fs::remove_dir_all(&host_dir);
}
