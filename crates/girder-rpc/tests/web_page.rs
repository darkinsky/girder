//! Tests for frontend routing.
//!
//! The page is a single embedded string, so the tests check the properties a browser depends on: it
//! is served, it is HTML, and the buttons it renders name methods the server actually has.

/// Sends one HTTP GET and returns the whole raw response.
///
/// A hand-written request rather than an HTTP client crate: the assertion is the same either way,
/// and this crate should not gain a dependency to read forty bytes.
async fn get(base: &str, path: &str) -> String {
    get_with_cookie(base, path, None).await
}

/// Sends one HTTP GET with an optional browser cookie.
async fn get_with_cookie(base: &str, path: &str, cookie: Option<&str>) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    let address = base.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    let cookie = cookie.map_or_else(String::new, |cookie| format!("Cookie: {cookie}\r\n"));
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n{cookie}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.expect("write");
    let mut response = String::new();
    stream.read_to_string(&mut response).await.expect("read");
    response
}

/// Starts the server on an ephemeral port and returns its base URL.
///
/// A real listener rather than an in-process test harness: the root response is fetched over TCP,
/// and a harness that skipped the socket would not catch a routing mistake.
async fn serve() -> (String, tokio_util::sync::CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();

    tokio::spawn(async move {
        let _ = girder_rpc::serve_on(
            listener,
            std::sync::Arc::new(girder_core::EventBus::new()),
            Vec::new(),
            stop,
        )
        .await;
    });

    (format!("http://{address}"), cancel)
}

/// Starts the same server with a real dist fallback.
async fn serve_dist(
    index: std::path::PathBuf,
    auth: Option<std::sync::Arc<girder_rpc::BrowserAuth>>,
) -> (String, tokio_util::sync::CancellationToken) {
    serve_dist_with_bus(
        index,
        auth,
        std::sync::Arc::new(girder_core::EventBus::new()),
    )
    .await
}

/// Starts a dist server over a caller-owned event bus so host webserver waterfalls are observable.
async fn serve_dist_with_bus(
    index: std::path::PathBuf,
    auth: Option<std::sync::Arc<girder_rpc::BrowserAuth>>,
    bus: std::sync::Arc<girder_core::EventBus>,
) -> (String, tokio_util::sync::CancellationToken) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let cancel = tokio_util::sync::CancellationToken::new();
    let stop = cancel.clone();
    let config =
        girder_core::host::webserver::StaticConfig::from_index(index).expect("absolute dist index");

    tokio::spawn(async move {
        let _ = girder_rpc::serve_with_options(
            listener,
            bus,
            Vec::new(),
            None,
            None,
            Some(config),
            auth,
            None,
            None,
            stop,
        )
        .await;
    });

    (format!("http://{address}"), cancel)
}

#[tokio::test]
async fn the_root_is_empty_without_a_configured_frontend() {
    let (base, cancel) = serve().await;

    let response = get(&base, "/").await;
    cancel.cancel();

    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
}

#[test]
fn the_page_calls_only_methods_the_build_exposes() {
    // A button naming a method the server lacks is a 404 the user sees and nobody can explain. The
    // page and the registry are checked against one list, which lives in `girder_core` because it is
    // the crate that registers them.
    let registered = girder_core::registered_method_names();

    for method in [
        "session.projections",
        "job.list",
        "session.list",
        "job.kill",
    ] {
        assert!(
            registered.contains(&method.to_owned()),
            "the page offers `{method}` but no build registers it; registered: {registered:?}"
        );
    }
}

#[tokio::test]
async fn the_page_and_the_api_share_one_origin() {
    // Without a configured dist, the API process serves no frontend.
    let (base, cancel) = serve().await;

    let page = get(&base, "/").await;
    let api = get(&base, "/api/session/list").await;
    cancel.cancel();

    assert!(page.starts_with("HTTP/1.1 404"), "{page}");
    assert!(
        !api.starts_with("HTTP/1.1 200"),
        "GET on a POST endpoint must not succeed:\n{api}"
    );
}

#[tokio::test]
async fn a_configured_dist_replaces_the_probe_and_keeps_api_paths_reserved() {
    let root = std::env::temp_dir().join(format!("girder-rpc-static-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&root).await;
    tokio::fs::create_dir_all(&root).await.expect("create dist");
    let index = root.join("index.html");
    tokio::fs::write(
        &index,
        "<!doctype html><html><head></head><body>web-ui</body></html>",
    )
    .await
    .expect("write index");
    tokio::fs::write(root.join("app.js"), "console.log('ui')")
        .await
        .expect("write asset");

    let (base, cancel) = serve_dist(index, None).await;
    let page = get(&base, "/").await;
    let asset = get(&base, "/app.js").await;
    cancel.cancel();
    let _ = tokio::fs::remove_dir_all(&root).await;

    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("web-ui"), "{page}");
    assert!(page.contains("<base href=\"./\">"), "{page}");
    assert!(page.contains("DSH_BOOT_READY"), "{page}");
    assert!(asset.starts_with("HTTP/1.1 200"), "{asset}");
    assert!(asset.contains("content-type: text/javascript"), "{asset}");
    assert!(asset.contains("cache-control: no-cache"), "{asset}");
}

#[tokio::test]
async fn index_inject_waterfall_can_add_a_real_row_to_the_served_page() {
    let root = std::env::temp_dir().join(format!("girder-rpc-inject-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&root).await;
    tokio::fs::create_dir_all(&root).await.expect("create dist");
    let index = root.join("index.html");
    tokio::fs::write(&index, "<html><head></head><body>web-ui</body></html>")
        .await
        .expect("write index");

    let bus = std::sync::Arc::new(girder_core::EventBus::new());
    bus.on_waterfall::<girder_core::host::authorize::WebserverIndexInject, _>(
        "test",
        girder_core::Order::Append,
        |_request, next| {
            Box::pin(async move {
                let mut rows = next().await;
                rows.push(girder_core::host::webserver::IndexInjection::Script {
                    placement: girder_core::host::webserver::Placement::Head,
                    text: "globalThis.__FROM_WEB_EVENT__ = true".to_owned(),
                });
                rows
            })
        },
    );
    let (base, cancel) = serve_dist_with_bus(index, None, bus).await;
    let page = get(&base, "/").await;
    cancel.cancel();
    let _ = tokio::fs::remove_dir_all(&root).await;

    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("__FROM_WEB_EVENT__"), "{page}");
}

#[tokio::test]
async fn browser_auth_exchanges_the_launch_url_before_serving_index() {
    let root = std::env::temp_dir().join(format!("girder-rpc-auth-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&root).await;
    tokio::fs::create_dir_all(&root).await.expect("create dist");
    let index = root.join("index.html");
    tokio::fs::write(&index, "<html><head></head><body>private-ui</body></html>")
        .await
        .expect("write index");
    let auth = std::sync::Arc::new(girder_rpc::BrowserAuth::new(
        "launch-token",
        [9; 32],
        std::time::Duration::from_secs(60),
    ));

    let (base, cancel) = serve_dist(index, Some(auth)).await;
    let unauthorized = get(&base, "/").await;
    let exchange = get(&base, "/?token=launch-token").await;
    let cookie = exchange
        .lines()
        .find_map(|line| line.strip_prefix("set-cookie: "))
        .and_then(|line| line.split(';').next())
        .expect("exchange sets a cookie")
        .to_owned();
    let authorized = get_with_cookie(&base, "/", Some(&cookie)).await;
    cancel.cancel();
    let _ = tokio::fs::remove_dir_all(&root).await;

    assert!(unauthorized.starts_with("HTTP/1.1 401"), "{unauthorized}");
    assert!(exchange.starts_with("HTTP/1.1 303"), "{exchange}");
    assert!(authorized.starts_with("HTTP/1.1 200"), "{authorized}");
    assert!(authorized.contains("private-ui"), "{authorized}");
}
