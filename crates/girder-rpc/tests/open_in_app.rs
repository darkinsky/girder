//! Tests for `/open-in-app/*` host HTTP routes, catalog resolution, icon lookup, and launch.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use girder_core::api::gateway::{Interactions, PeerDirectory, Principal};
use girder_core::{EventBus, OpenInAppHostFacts, OpenInAppService};
use girder_rpc::{BrowserAuth, ConnectAuth, RpcServer, serve_server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("girder-open-in-app-{}-{name}", std::process::id()));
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

fn write_executable(path: &Path, script: &str) {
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

async fn spawn_server(server: RpcServer) -> (String, CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        let _ = serve_server(listener, server, stop).await;
    });
    (addr.to_string(), cancel)
}

async fn send_http(
    addr: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let mut stream = tokio::net::TcpStream::connect(addr).await.expect("connect");
    let mut raw_req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        raw_req.push_str(&format!("{k}: {v}\r\n"));
    }
    raw_req.push_str("\r\n");
    stream
        .write_all(raw_req.as_bytes())
        .await
        .expect("write head");
    if !body.is_empty() {
        stream.write_all(body).await.expect("write body");
    }
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.expect("read resp");
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header separator");
    let head = String::from_utf8_lossy(&resp[..split]).into_owned();
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .expect("status line");
    let body_bytes = resp[split + 4..].to_vec();
    (status, head, body_bytes)
}

#[tokio::test]
async fn ssh_session_hides_open_in_app_catalog() {
    let scratch = Scratch::new("ssh");
    let bin = scratch.dir.join("bin");
    write_executable(&bin.join("code"), "#!/bin/sh\nsleep 1\n");
    let mut env = BTreeMap::new();
    env.insert(
        "PATH".to_owned(),
        format!("{}:/usr/bin:/bin", bin.display()),
    );
    env.insert(
        "SSH_CONNECTION".to_owned(),
        "1.2.3.4 22 5.6.7.8 22".to_owned(),
    );

    let service = OpenInAppService::with_facts(OpenInAppHostFacts {
        platform: "linux".to_owned(),
        ssh: true,
        env,
        home: scratch.dir.clone(),
        application_roots: Vec::new(),
        launch_watch: Duration::from_millis(50),
    });
    let server = RpcServer::new(Arc::new(EventBus::new())).with_open_in_app(service);
    let (addr, cancel) = spawn_server(server).await;

    let (status, _, body) = send_http(&addr, "GET", "/open-in-app/apps", &[], b"").await;
    assert_eq!(status, 200);
    let parsed: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(parsed, json!({ "apps": [] }));
    cancel.cancel();
}

#[tokio::test]
async fn apps_icons_validation_and_scrubbed_launch_work_end_to_end() {
    let scratch = Scratch::new("e2e");
    let bin = scratch.dir.join("bin");
    let xdg_data = scratch.dir.join("share");
    let env_dump = scratch.dir.join("env.txt");
    let args_dump = scratch.dir.join("args.txt");
    let fail_bin = bin.join("subl");
    let vscode_bin = bin.join("code");
    let target_dir = scratch.dir.join("workspace");
    std::fs::create_dir_all(&target_dir).expect("workspace");

    write_executable(
        &vscode_bin,
        &format!(
            "#!/bin/sh\nenv > '{}'\nprintf '%s\\n' \"$@\" > '{}'\nsleep 0.2\n",
            env_dump.display(),
            args_dump.display()
        ),
    );
    write_executable(&fail_bin, "#!/bin/sh\nexit 1\n");

    let apps_dir = xdg_data.join("applications");
    let icons_dir = xdg_data.join("icons/hicolor/128x128/apps");
    std::fs::create_dir_all(&apps_dir).expect("apps");
    std::fs::create_dir_all(&icons_dir).expect("icons");
    std::fs::write(
        apps_dir.join("code.desktop"),
        "[Desktop Entry]\nName=Code\nExec=code %F\nIcon=vscode-test\n",
    )
    .expect("desktop");
    let png_bytes = b"\x89PNG\r\n\x1a\nfake-png-bytes";
    std::fs::write(icons_dir.join("vscode-test.png"), png_bytes).expect("icon");

    let mut env = BTreeMap::new();
    env.insert(
        "PATH".to_owned(),
        format!("{}:/usr/bin:/bin", bin.display()),
    );
    env.insert(
        "XDG_DATA_HOME".to_owned(),
        xdg_data.to_string_lossy().into_owned(),
    );
    env.insert("DEEPSEEK_API_KEY".to_owned(), "secret-key-value".to_owned());
    env.insert("MY_APP_SECRET".to_owned(), "secret-value".to_owned());
    env.insert("AUTH_TOKEN".to_owned(), "secret-token".to_owned());
    env.insert("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned());
    env.insert("SAFE_VAR".to_owned(), "preserved".to_owned());

    let service = OpenInAppService::with_facts(OpenInAppHostFacts {
        platform: "linux".to_owned(),
        ssh: false,
        env,
        home: scratch.dir.clone(),
        application_roots: Vec::new(),
        launch_watch: Duration::from_millis(80),
    });
    let server = RpcServer::new(Arc::new(EventBus::new())).with_open_in_app(service);
    let (addr, cancel) = spawn_server(server).await;

    // 1. GET /open-in-app/apps returns menu order (`vscode` before `sublimetext`)
    let (status, _, body) = send_http(&addr, "GET", "/open-in-app/apps", &[], b"").await;
    assert_eq!(status, 200);
    let apps: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(apps, json!({ "apps": ["vscode", "sublimetext"] }));

    // 2. Method not allowed on /open-in-app/apps and /open-in-app/open
    let (status, head, _) = send_http(&addr, "POST", "/open-in-app/apps", &[], b"").await;
    assert_eq!(status, 405);
    assert!(head.to_ascii_lowercase().contains("allow: get"), "{head}");
    let (status, head, _) = send_http(&addr, "GET", "/open-in-app/open", &[], b"").await;
    assert_eq!(status, 405);
    assert!(head.to_ascii_lowercase().contains("allow: post"), "{head}");

    // 3. GET /open-in-app/icon/<id>
    let (status, head, icon_body) =
        send_http(&addr, "GET", "/open-in-app/icon/vscode", &[], b"").await;
    assert_eq!(status, 200);
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: image/png"),
        "{head}"
    );
    assert!(
        head.to_ascii_lowercase()
            .contains("cache-control: public, max-age=3600"),
        "{head}"
    );
    assert_eq!(icon_body, png_bytes);

    let (status, _, missing_icon) =
        send_http(&addr, "GET", "/open-in-app/icon/unknown", &[], b"").await;
    assert_eq!(status, 404);
    assert_eq!(
        serde_json::from_slice::<Value>(&missing_icon).unwrap(),
        json!({ "code": "not-found", "message": "no icon for unknown" })
    );

    // 4. POST /open-in-app/open wire validation: 415, 413, 400, 404
    let (status, _, _) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "text/plain")],
        b"{}",
    )
    .await;
    assert_eq!(status, 415);

    let huge = vec![b'a'; 64 * 1024 + 1];
    let (status, _, _) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        &huge,
    )
    .await;
    assert_eq!(status, 413);

    let (status, _, _) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        br#"{"app":"vscode","path":"relative/dir"}"#,
    )
    .await;
    assert_eq!(status, 400);

    let missing_dir = scratch.dir.join("does-not-exist");
    let (status, _, _) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "app": "vscode", "path": missing_dir }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(status, 404);

    // 5. Successful detached launch scrubs credentials and passes target directory
    let (status, _, ok_body) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "app": "vscode", "path": target_dir }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&ok_body).unwrap(),
        json!({ "ok": true })
    );

    tokio::time::sleep(Duration::from_millis(60)).await;
    let recorded_env = std::fs::read_to_string(&env_dump).expect("env dump");
    assert!(
        recorded_env.contains("SAFE_VAR=preserved"),
        "{recorded_env}"
    );
    assert!(
        !recorded_env.contains("DEEPSEEK_API_KEY="),
        "{recorded_env}"
    );
    assert!(!recorded_env.contains("MY_APP_SECRET="), "{recorded_env}");
    assert!(!recorded_env.contains("AUTH_TOKEN="), "{recorded_env}");
    assert!(
        !recorded_env.contains("ELECTRON_RUN_AS_NODE="),
        "{recorded_env}"
    );
    let recorded_args = std::fs::read_to_string(&args_dump).expect("args dump");
    assert_eq!(recorded_args.trim(), target_dir.to_string_lossy().as_ref());

    // 6. Early non-zero exit returns 502 launch-failed
    let (status, _, fail_body) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "app": "sublimetext", "path": target_dir }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(status, 502);
    assert_eq!(
        serde_json::from_slice::<Value>(&fail_body).unwrap(),
        json!({ "code": "launch-failed", "message": "failed to launch sublimetext" })
    );

    // 7. Missing executable refreshes stale resolution once and drops vanished app
    std::fs::remove_file(&vscode_bin).expect("uninstall code");
    let (status, _, gone_body) = send_http(
        &addr,
        "POST",
        "/open-in-app/open",
        &[("Content-Type", "application/json")],
        serde_json::to_vec(&json!({ "app": "vscode", "path": target_dir }))
            .unwrap()
            .as_slice(),
    )
    .await;
    assert_eq!(status, 502, "{}", String::from_utf8_lossy(&gone_body));
    let (status, _, refreshed_apps) = send_http(&addr, "GET", "/open-in-app/apps", &[], b"").await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&refreshed_apps).unwrap(),
        json!({ "apps": ["sublimetext"] })
    );

    cancel.cancel();
}

#[tokio::test]
async fn non_owner_peer_is_forbidden_from_open_in_app_routes() {
    let directory = Arc::new(PeerDirectory::new());
    let owner = directory.publish(Principal::owner(), Interactions::Answer);
    let guest = directory.publish(Principal::named("remote", "guest"), Interactions::Answer);
    let service = OpenInAppService::with_facts(OpenInAppHostFacts {
        platform: "linux".to_owned(),
        ssh: true,
        env: BTreeMap::new(),
        home: PathBuf::from("/tmp"),
        application_roots: Vec::new(),
        launch_watch: Duration::from_millis(20),
    });
    let auth = Arc::new(BrowserAuth::new(
        "open-in-app-token",
        [7u8; 32],
        Duration::from_secs(3600),
    ));
    let server = RpcServer::new(Arc::new(EventBus::new()))
        .with_peer_directory(directory)
        .with_browser_auth(Arc::clone(&auth))
        .with_open_in_app(service);
    let (addr, cancel) = spawn_server(server).await;

    let issue_cookie = |peer_id: &str| {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert("host", addr.parse().unwrap());
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        match auth.authorize_connect(
            &axum::http::Method::GET,
            "/connect?token=open-in-app-token",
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
    };

    let (status, _, _) = send_http(&addr, "GET", "/open-in-app/apps", &[], b"").await;
    assert_eq!(status, 401);

    let guest_cookie = issue_cookie(guest.id().as_str());
    let (status, _, guest_body) = send_http(
        &addr,
        "GET",
        "/open-in-app/apps",
        &[("Cookie", guest_cookie.as_str())],
        b"",
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&guest_body).unwrap(),
        json!({ "code": "forbidden", "message": "owner access required" })
    );

    let owner_cookie = issue_cookie(owner.id().as_str());
    let (status, _, owner_body) = send_http(
        &addr,
        "GET",
        "/open-in-app/apps",
        &[("Cookie", owner_cookie.as_str())],
        b"",
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&owner_body).unwrap(),
        json!({ "apps": [] })
    );

    cancel.cancel();
}
