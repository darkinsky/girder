//! Host behavior of `connectorAccounts` against the upstream connector contracts.
//!
//! Downloads stay off. Scripts stand in for the vendor CLIs and print the argv those CLIs use.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use girder_core::api::extra::UplinkInbox;
use girder_core::api::remote::{RemoteCall, RemoteError, RemoteRegistry, StreamOpen};
use girder_core::connector::{
    ConnectorConfig, LINEAR_URL, NAMESPACE, admit_location, contribute_from, mcp_guidance,
    mcp_server_description, register_skills,
};
use girder_core::connector_oauth::{OAuthClientConfig, OAuthRegistry};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const FEISHU: &str = "@deepseek-ai/dsh-feishu";
const LINEAR: &str = "@deepseek-ai/dsh-linear";
const WECOM: &str = "@deepseek-ai/dsh-wecom";

fn call(args: Value) -> RemoteCall {
    RemoteCall {
        args,
        peer: "browser".to_owned(),
    }
}

fn executable(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, body).expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
    }
    path.to_str().expect("utf8").to_owned()
}

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "girder-connector-{label}-{}-{}",
        std::process::id(),
        girder_core::now_millis()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

struct Watch {
    frames: mpsc::Receiver<Result<Value, RemoteError>>,
    cancel: tokio_util::sync::CancellationToken,
    running: tokio::task::JoinHandle<()>,
}

impl Watch {
    fn open(registry: &RemoteRegistry) -> Self {
        let opened = registry
            .stream_method(NAMESPACE, "watch", &call(json!({})))
            .expect("watch");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (open, frames) = StreamOpen::pair(
            call(json!({})),
            Arc::new(UplinkInbox::new(1024, "connectorAccounts/watch")),
            cancel.clone(),
        );
        let running = tokio::spawn(async move {
            opened(open).await;
        });
        Self {
            frames,
            cancel,
            running,
        }
    }

    async fn until(&mut self, mut pred: impl FnMut(&Value) -> bool) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        loop {
            let frame = tokio::time::timeout_at(deadline, self.frames.recv())
                .await
                .expect("a watch frame arrived")
                .expect("stream open")
                .expect("frame");
            if pred(&frame) {
                return frame;
            }
        }
    }

    async fn close(self) {
        self.cancel.cancel();
        let _ = self.running.await;
    }
}

fn account<'a>(view: &'a Value, key: &str) -> &'a Value {
    view["accounts"]
        .as_array()
        .expect("accounts")
        .iter()
        .find(|item| item["key"] == key)
        .expect(key)
}

#[test]
fn locations_are_admitted_only_when_they_can_be_executed_or_fetched() {
    assert!(admit_location(FEISHU, "lark-cli").is_none());
    assert!(admit_location(LINEAR, "mcp.linear.app").is_none());
    assert!(admit_location(LINEAR, "https://mcp.linear.app/mcp extra").is_none());
    assert_eq!(
        admit_location(LINEAR, "https://mcp.linear.app/mcp").as_deref(),
        Some("https://mcp.linear.app/mcp")
    );
    let dir = scratch("admit");
    assert!(admit_location(FEISHU, dir.to_str().expect("utf8")).is_none());
    let file = executable(&dir, "lark-cli", "#!/bin/sh\nexit 0\n");
    #[cfg(unix)]
    {
        let bare = dir.join("plain");
        std::fs::write(&bare, b"#!/bin/sh\n").expect("file");
        assert!(admit_location(FEISHU, bare.to_str().expect("utf8")).is_none());
    }
    assert_eq!(
        admit_location(FEISHU, &file).as_deref(),
        Some(file.as_str())
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unconfigured_connector_refuses_its_page_operation() {
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(
        &mut registry,
        &ConnectorConfig::default(),
    );
    let error = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": FEISHU, "operation": "sign-in" })),
        )
        .await
        .expect_err("refused");
    assert_eq!(error.wire_code(), "connector/not-configured");
    let message = error.to_string();
    assert!(message.contains("Feishu is not configured"));
    assert!(message.contains("GIRDER_FEISHU_BIN"));
}

#[tokio::test]
async fn a_configured_mcp_connector_refuses_authorization_without_probing() {
    let mut registry = RemoteRegistry::new();
    let config = ConnectorConfig::default().bind(LINEAR, "https://mcp.linear.app/mcp");
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let error = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "sign-out" })),
        )
        .await
        .expect_err("refused");
    assert_eq!(error.wire_code(), "connector/not-authorized");
    assert!(error.to_string().contains("Linear is configured"));

    let retry = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "retry" })),
        )
        .await
        .expect("retry without a grant does not probe");
    assert!(retry.as_str().is_some());

    let mut watch = Watch::open(&registry);
    let frame = watch
        .until(|view| {
            account(view, LINEAR)["connection"]["status"]["state"] == "waiting-authorization"
        })
        .await;
    let accounts = frame["accounts"].as_array().expect("accounts");
    assert_eq!(accounts.len(), 7);
    assert_eq!(account(&frame, LINEAR)["configured"], true);
    assert_eq!(account(&frame, LINEAR)["display"]["phase"], "disconnected");
    assert_eq!(
        account(&frame, LINEAR)["connection"]["transport"],
        "streamable-http"
    );
    assert_eq!(
        account(&frame, LINEAR)["connection"]["toolLoading"],
        "on-demand"
    );
    assert_eq!(
        account(&frame, LINEAR)["connection"]["status"]["reason"],
        "missing"
    );
    assert_eq!(account(&frame, FEISHU)["configured"], false);
    assert_eq!(account(&frame, FEISHU)["display"]["phase"], "unavailable");
    watch.close().await;
}

#[tokio::test]
async fn unknown_accounts_and_operations_are_named_in_the_refusal() {
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(
        &mut registry,
        &ConnectorConfig::default(),
    );
    let missing = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": "@acme/other", "operation": "connect" })),
        )
        .await
        .expect_err("missing");
    assert_eq!(missing.wire_code(), "connector/not-registered");
    let operation = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": WECOM, "operation": "sign-out" })),
        )
        .await
        .expect_err("operation");
    assert_eq!(operation.wire_code(), "connector/unknown-operation");
    let arguments = registry
        .dispatch(NAMESPACE, "start", call(json!({ "key": "" })))
        .await
        .expect_err("arguments");
    assert_eq!(arguments.code(), "INVALID_ARGUMENTS");
    let cancelled = registry
        .dispatch(
            NAMESPACE,
            "cancel",
            call(json!({ "key": "@deepseek-ai/dsh-notion", "id": "op-1" })),
        )
        .await
        .expect("idle cancel");
    assert!(cancelled.is_null());
}

#[tokio::test]
async fn a_configured_cli_runs_upstream_argv_and_hides_command_output() {
    let dir = scratch("feishu");
    let binary = executable(
        &dir,
        "lark-cli",
        r#"#!/bin/sh
if [ "$1" = auth ] && [ "$2" = status ]; then
  printf '%s\n' '{"appId":"cli_app","identities":{"user":{"status":"missing","available":false,"verified":false}}}'
  exit 0
fi
if [ "$1" = auth ] && [ "$2" = login ]; then
  printf '%s\n' 'SECRET-TOKEN-DO-NOT-LEAK'
  printf '%s\n' '{"event":"device_authorization","verification_uri_complete":"http://evil.example/nope"}'
  printf '%s\n' '{"event":"device_authorization","verification_uri_complete":"https://user:pass@open.feishu.cn/secret"}'
  printf '%s\n' '{"event":"device_authorization","verification_uri_complete":"https://open.feishu.cn/open-apis/authen/v1/index?x=1"}'
  sleep 0.4
  exit 1
fi
exit 2
"#,
    );
    let mut registry = RemoteRegistry::new();
    let config = ConnectorConfig::default().bind(FEISHU, &binary);
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let mut watch = Watch::open(&registry);
    let checked = watch
        .until(|view| {
            account(view, FEISHU)["operation"].is_null()
                && account(view, FEISHU)["display"]["phase"] == "disconnected"
        })
        .await;
    assert!(!checked.to_string().contains("SECRET-TOKEN-DO-NOT-LEAK"));

    let id = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": FEISHU, "operation": "check" })),
        )
        .await
        .expect("id");
    let id = id.as_str().expect("operation id").to_owned();
    assert_eq!(id.len(), 32);
    let again = watch
        .until(|view| account(view, FEISHU)["result"]["id"] == id)
        .await;
    assert_eq!(account(&again, FEISHU)["display"]["phase"], "disconnected");

    let sign_in = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": FEISHU, "operation": "sign-in" })),
        )
        .await
        .expect("sign-in id");
    let sign_in = sign_in.as_str().expect("id").to_owned();
    let linked = watch
        .until(|view| {
            account(view, FEISHU)["operation"]["id"] == sign_in
                && account(view, FEISHU)["operation"]["authorizationUrl"]
                    .as_str()
                    .is_some_and(|url| url.contains("open.feishu.cn"))
        })
        .await;
    let href = account(&linked, FEISHU)["operation"]["authorizationUrl"]
        .as_str()
        .expect("url");
    assert!(!href.contains("evil.example"));
    assert!(!href.contains("user:pass"));
    let failed = watch
        .until(|view| {
            account(view, FEISHU)["operation"].is_null()
                && account(view, FEISHU)["result"]["id"] == sign_in
        })
        .await;
    let details = &account(&failed, FEISHU)["display"]["failure"]["details"];
    assert_eq!(details[0], "auth-login");
    assert_eq!(details[1], "exit 1");
    let rendered = failed.to_string();
    assert!(!rendered.contains("SECRET-TOKEN-DO-NOT-LEAK"));
    assert!(!rendered.contains("user:pass"));
    watch.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_second_operation_is_busy_until_cancel() {
    let dir = scratch("busy");
    let binary = executable(&dir, "lark-cli", "#!/bin/sh\nsleep 20\nexit 0\n");
    let mut registry = RemoteRegistry::new();
    let config = ConnectorConfig::default().bind(FEISHU, &binary);
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let id = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": FEISHU, "operation": "sign-in" })),
        )
        .await
        .expect("started");
    let id = id.as_str().expect("id").to_owned();
    let busy = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": FEISHU, "operation": "check" })),
        )
        .await
        .expect_err("busy");
    assert_eq!(busy.wire_code(), "connector/busy");
    let mut watch = Watch::open(&registry);
    watch
        .until(|view| {
            account(view, FEISHU)["display"]["buttons"]
                .as_array()
                .is_some_and(|buttons| {
                    buttons
                        .iter()
                        .any(|button| button["command"]["kind"] == "cancel")
                })
        })
        .await;
    registry
        .dispatch(
            NAMESPACE,
            "cancel",
            call(json!({ "key": FEISHU, "id": id })),
        )
        .await
        .expect("cancelled");
    watch
        .until(|view| account(view, FEISHU)["operation"].is_null())
        .await;
    watch.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn mcp_connect_puts_the_client_id_in_the_url_and_stores_the_grant() {
    let port = token_port().await;
    let oauth = Arc::new(OAuthRegistry::new());
    oauth.register(
        "linear",
        OAuthClientConfig {
            client_id: "cid-public".into(),
            client_secret: "super-secret-value".into(),
            authorize_url: "https://example.test/auth".into(),
            token_url: format!("http://127.0.0.1:{port}/token"),
            redirect_uri: "http://127.0.0.1/cb".into(),
            scopes: "read".into(),
        },
    );
    let config = ConnectorConfig::default()
        .bind(LINEAR, LINEAR_URL)
        .with_oauth(Arc::clone(&oauth));
    let store = config.credentials();
    let service = Arc::new(girder_core::AuthorizationService::new(Arc::clone(&store)));
    girder_core::credentials::authorization::install(service);
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let mut watch = Watch::open(&registry);
    let id = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "connect" })),
        )
        .await
        .expect("connect")
        .as_str()
        .expect("id")
        .to_owned();
    let waiting = watch
        .until(|view| account(view, LINEAR)["operation"]["id"] == id)
        .await;
    let href = account(&waiting, LINEAR)["operation"]["authorizationUrl"]
        .as_str()
        .expect("authorize")
        .to_owned();
    assert!(href.contains("client_id=cid-public"));
    assert!(!href.contains("super-secret-value"));
    let state = href
        .split("state=")
        .nth(1)
        .expect("state")
        .split('&')
        .next()
        .expect("state value");
    assert_eq!(
        oauth.complete_with_code(state, "auth-code-1").unwrap(),
        "linear"
    );
    let connected = watch
        .until(|view| {
            account(view, LINEAR)["operation"].is_null()
                && account(view, LINEAR)["connection"]["status"]["state"] == "closed"
        })
        .await;
    assert_eq!(
        account(&connected, LINEAR)["display"]["phase"],
        "unavailable"
    );
    assert!(!connected.to_string().contains("super-secret-value"));
    assert!(!connected.to_string().contains("auth-code-1"));
    let record = girder_core::credentials::account::CredentialSource::read_record(
        config.credentials().as_ref(),
        "mcp-client/linear",
    )
    .expect("store")
    .expect("grant");
    assert_eq!(record.kind, "grant");
    assert_eq!(record.payload["token"]["access_token"], "tok-1");
    let spec = mcp_server_description(girder_core::connector::Kind::Linear, LINEAR_URL)
        .expect("linear spec");
    assert_eq!(spec["oauth"]["credentialKey"], "mcp-client/linear");
    assert_eq!(spec["url"], LINEAR_URL);
    assert_eq!(spec["transport"], "streamable-http");
    assert_eq!(spec["toolLoading"], "on-demand");
    watch.close().await;
}

#[tokio::test]
async fn prompts_and_entry_skills_follow_the_configured_connectors() {
    let prompt = girder_core::core::system_prompt::Registry::new();
    let mut prompt = prompt;
    let config = ConnectorConfig::default()
        .bind(FEISHU, "/usr/bin/lark-cli")
        .bind(LINEAR, LINEAR_URL);
    contribute_from(&mut prompt, &config, true);
    let rendered = prompt.render().expect("prompt");
    let guidance = mcp_guidance(girder_core::connector::Kind::Linear).expect("guidance");
    assert!(rendered.contains(guidance));
    let snapshot = prompt.context_snapshot().expect("context");
    assert!(snapshot.contains("/usr/bin/lark-cli"));
    let mut quiet = girder_core::core::system_prompt::Registry::new();
    contribute_from(&mut quiet, &config, false);
    let quiet_text = quiet.render().expect("quiet");
    assert!(quiet_text.contains(guidance));
    assert!(
        !quiet
            .context_snapshot()
            .expect("quiet context")
            .contains("/usr/bin/lark-cli")
    );

    let registry = girder_core::SkillRegistry::new();
    register_skills(&registry, &config);
    let catalog = registry.catalog().await.expect("catalog");
    assert!(catalog.iter().any(|skill| skill.name == "feishu"));
    assert!(catalog.iter().all(|skill| skill.name != "wecom"));

    let dir = scratch("wecom-skills");
    std::fs::write(dir.join("SKILL.md"), "placeholder\n").expect("marker");
    let with_dir = ConnectorConfig::default()
        .bind(WECOM, "/usr/bin/wecom-cli")
        .with_skills_dir("wecom", &dir);
    let skills = girder_core::SkillRegistry::new();
    register_skills(&skills, &with_dir);
    let loaded = skills.load("wecom").await.expect("wecom");
    assert!(loaded.body.contains(&dir.display().to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn retry_lists_on_demand_tools_without_leaking_the_grant() {
    let token = "grant-token-secret-9";
    let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let address = listener.local_addr().expect("addr");
    let captured = Arc::clone(&seen);
    std::thread::spawn(move || {
        for _ in 0..6 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let body = read_http(&mut stream);
            captured.lock().expect("seen").push(body.clone());
            let response = if body.contains("notifications/initialized") {
                "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned()
            } else if body.contains("tools/list") {
                http_reply(
                    r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo a short note","inputSchema":{"type":"object"}}]}}"#,
                )
            } else if body.contains("initialize") {
                http_reply(
                    r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","capabilities":{}}}"#,
                )
            } else {
                http_reply(
                    r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"pong"}]}}"#,
                )
            };
            use std::io::Write as _;
            let _ = stream.write_all(response.as_bytes());
        }
    });

    let credentials = Arc::new(girder_core::credentials::account::MemoryCredentialSource::new());
    girder_core::credentials::account::CredentialSource::write_record(
        credentials.as_ref(),
        "mcp-client/linear",
        &girder_core::credentials::account::CredentialRecord::grant(
            json!({ "version": 1, "token": { "access_token": token } }),
        ),
    )
    .expect("grant");
    let mcp = Arc::new(girder_core::McpRegistry::new());
    let tools = Arc::new(girder_core::ToolRegistry::new());
    let config = ConnectorConfig::default()
        .bind(LINEAR, format!("http://{address}/mcp"))
        .with_credentials(credentials)
        .with_mcp(Arc::clone(&mcp), Some(Arc::clone(&tools)));
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let mut watch = Watch::open(&registry);
    registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "retry" })),
        )
        .await
        .expect("retry");
    let connected = watch
        .until(|view| account(view, LINEAR)["connection"]["status"]["state"] == "connected")
        .await;
    let frame = connected.to_string();
    assert!(!frame.contains(token));
    assert_eq!(
        account(&connected, LINEAR)["connection"]["tools"],
        json!(["echo"])
    );
    assert_eq!(account(&connected, LINEAR)["display"]["phase"], "connected");
    let catalog = account(&connected, LINEAR)["connection"]["catalog"]
        .as_str()
        .expect("catalog");
    assert!(catalog.contains("### On-demand tools from MCP server linear"));
    assert!(catalog.contains("mcp__linear__load_tools"));
    assert!(catalog.contains("echo"));
    assert!(!catalog.contains(token));
    let requests = seen.lock().expect("seen").join("\n");
    assert!(
        requests
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}")),
        "the restart did not send the stored access token: {requests}"
    );

    let loader = tools
        .get("mcp__linear__load_tools")
        .expect("on-demand loader");
    let loaded = (loader.execute)(
        json!({ "tools": ["echo"] }),
        girder_core::ToolRunContext::default(),
    )
    .await
    .expect("load");
    assert!(!loaded.is_error);
    assert!(tools.get("mcp__linear__echo").is_some());
    assert!(tools.get("mcp__linear__missing").is_none());
    let refused = (loader.execute)(
        json!({ "tools": ["missing"] }),
        girder_core::ToolRunContext::default(),
    )
    .await
    .expect("refuse");
    assert!(refused.is_error);
    let refusal = refused
        .content
        .iter()
        .filter_map(|block| match block {
            girder_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    assert!(refusal.contains("does not offer \"missing\""));

    let mut prompt = girder_core::core::system_prompt::Registry::new();
    contribute_from(&mut prompt, &config, false);
    let rendered = prompt.render().expect("prompt");
    assert!(rendered.contains("### On-demand tools from MCP server linear"));
    assert!(!rendered.contains(token));
    watch.close().await;
}

#[tokio::test]
async fn retry_after_incomplete_cleanup_names_the_host_restart() {
    let credentials = Arc::new(girder_core::credentials::account::MemoryCredentialSource::new());
    girder_core::credentials::account::CredentialSource::write_record(
        credentials.as_ref(),
        "mcp-client/linear",
        &girder_core::credentials::account::CredentialRecord::grant(
            json!({ "token": { "access_token": "cleanup-token-secret" } }),
        ),
    )
    .expect("grant");
    let mcp = Arc::new(girder_core::McpRegistry::new());
    mcp.add("linear", Arc::new(StopFails)).expect("register");
    let config = ConnectorConfig::default()
        .bind(LINEAR, "http://127.0.0.1:9/mcp")
        .with_credentials(credentials)
        .with_mcp(mcp, None);
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let mut watch = Watch::open(&registry);
    registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "retry" })),
        )
        .await
        .expect("first retry starts");
    let failed = watch
        .until(|view| {
            account(view, LINEAR)["connection"]["status"]["reason"] == "cleanup"
                && account(view, LINEAR)["connection"]["status"]["retryable"] == false
        })
        .await;
    assert!(!failed.to_string().contains("cleanup-token-secret"));
    assert_eq!(account(&failed, LINEAR)["display"]["phase"], "unavailable");
    let again = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": LINEAR, "operation": "retry" })),
        )
        .await
        .expect_err("cleanup blocks restart");
    assert_eq!(again.wire_code(), "connector/unavailable");
    assert!(
        again
            .to_string()
            .contains("cleanup for linear is incomplete")
    );
    watch.close().await;
}

#[tokio::test]
async fn a_local_dws_archive_with_the_wrong_digest_is_not_installed() {
    const DINGTALK: &str = "@deepseek-ai/dsh-dingtalk";
    let dir = scratch("dws-refuse");
    let archive = dir.join("dws-bad.tar.gz");
    std::fs::write(&archive, b"not-the-pinned-archive").expect("archive");
    let executable = dir.join("dws");
    let config = ConnectorConfig::default()
        .bind(DINGTALK, executable.to_str().expect("utf8"))
        .with_dws_archive(&archive);
    let mut registry = RemoteRegistry::new();
    girder_core::connector::register_connector_account_methods_with(&mut registry, &config);
    let mut watch = Watch::open(&registry);
    let id = registry
        .dispatch(
            NAMESPACE,
            "start",
            call(json!({ "key": DINGTALK, "operation": "check" })),
        )
        .await
        .expect("check")
        .as_str()
        .expect("id")
        .to_owned();
    let settled = watch
        .until(|view| account(view, DINGTALK)["result"]["id"] == id)
        .await;
    assert_eq!(
        account(&settled, DINGTALK)["display"]["phase"],
        "unavailable"
    );
    assert!(!executable.exists());
    watch.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

struct StopFails;

impl girder_core::McpTransport for StopFails {
    fn start(
        &self,
    ) -> girder_core::BoxFut<Result<girder_core::McpCatalogue, girder_core::McpError>> {
        Box::pin(async { Ok(girder_core::McpCatalogue::default()) })
    }

    fn call(
        &self,
        tool: &str,
        _arguments: Value,
    ) -> girder_core::BoxFut<Result<girder_core::McpCallResult, girder_core::McpError>> {
        let name = tool.to_owned();
        Box::pin(async move { Err(girder_core::McpError::UnknownTool { name }) })
    }

    fn stop(&self) -> girder_core::BoxFut<Result<(), girder_core::McpError>> {
        Box::pin(async {
            Err(girder_core::McpError::Transport {
                name: "linear".to_owned(),
                reason: "stop failed".to_owned(),
            })
        })
    }
}

fn http_reply(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn read_http(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 2048];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                bytes.extend_from_slice(&buffer[..count]);
                if let Some(header_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                {
                    let header = String::from_utf8_lossy(&bytes[..header_end]);
                    let length = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(str::trim)
                                .and_then(|value| value.parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    let body_start = header_end + 4;
                    while bytes.len() < body_start + length {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                        }
                    }
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn token_port() -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut buf = [0_u8; 4096];
        let _ = socket.read(&mut buf).await;
        let body = r#"{"access_token":"tok-1","token_type":"bearer"}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(resp.as_bytes()).await;
    });
    port
}
