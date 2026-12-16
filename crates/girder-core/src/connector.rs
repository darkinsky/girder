//! Connector accounts the Plugins page follows.
//!
//! Upstream registers Feishu, `DingTalk`, `WeCom`, and Tencent Meeting through a local CLI, and Linear,
//! Notion, and Tencent Docs through a hosted MCP server. This build serves the same
//! `connectorAccounts` methods. A connector whose CLI path or MCP URL was not supplied answers
//! `connector/not-configured`. A configured CLI is spawned for the page operation. A configured MCP
//! URL is probed for local operations such as `check` / `connect` / `retry`; vendor authorization
//! pages (`sign-in` and similar) still answer `connector/not-authorized`.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "connectorAccounts";

/// How a connector is configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// An absolute path to the vendor executable, named by `env`.
    Cli,
    /// An absolute `http` or `https` MCP URL, named by `env`.
    Mcp,
}

/// One connector the page can show.
struct Entry {
    key: &'static str,
    name: &'static str,
    product: &'static str,
    program: &'static str,
    env: &'static str,
    kind: Kind,
    operations: &'static [&'static str],
}

/// The seven connectors upstream ships. The key is the package name the page passes back.
const CATALOG: &[Entry] = &[
    Entry {
        key: "@deepseek-ai/dsh-feishu",
        name: "feishu",
        product: "Feishu",
        program: "lark-cli",
        env: "GIRDER_FEISHU_BIN",
        kind: Kind::Cli,
        operations: &["check", "link-app", "sign-in", "sign-out"],
    },
    Entry {
        key: "@deepseek-ai/dsh-dingtalk",
        name: "dingtalk",
        product: "DingTalk",
        program: "dws",
        env: "GIRDER_DINGTALK_BIN",
        kind: Kind::Cli,
        operations: &["check", "sign-in", "sign-out"],
    },
    Entry {
        key: "@deepseek-ai/dsh-wecom",
        name: "wecom",
        product: "WeCom",
        program: "wecom-cli",
        env: "GIRDER_WECOM_BIN",
        kind: Kind::Cli,
        operations: &["check", "connect"],
    },
    Entry {
        key: "@deepseek-ai/dsh-tencent-meeting",
        name: "tencent-meeting",
        product: "Tencent Meeting",
        program: "tmeet",
        env: "GIRDER_TENCENT_MEETING_BIN",
        kind: Kind::Cli,
        operations: &["check", "sign-in", "sign-out"],
    },
    Entry {
        key: "@deepseek-ai/dsh-linear",
        name: "linear",
        product: "Linear",
        program: "mcp",
        env: "GIRDER_LINEAR_MCP",
        kind: Kind::Mcp,
        operations: &["connect", "sign-out", "retry"],
    },
    Entry {
        key: "@deepseek-ai/dsh-notion",
        name: "notion",
        product: "Notion",
        program: "mcp",
        env: "GIRDER_NOTION_MCP",
        kind: Kind::Mcp,
        operations: &["connect", "sign-out", "retry"],
    },
    Entry {
        key: "@deepseek-ai/dsh-tencent-docs",
        name: "tencent-docs",
        product: "Tencent Docs",
        program: "mcp",
        env: "GIRDER_TENCENT_DOCS_MCP",
        kind: Kind::Mcp,
        operations: &["connect", "sign-out", "retry"],
    },
];

/// Locations that passed the probe. The key is the account package name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConnectorConfig {
    bindings: BTreeMap<String, String>,
}

impl ConnectorConfig {
    /// Reads each connector's environment variable and keeps values the probe accepts.
    #[must_use]
    pub fn from_env() -> Self {
        let mut bindings = BTreeMap::new();
        for entry in CATALOG {
            let raw = std::env::var(entry.env).ok();
            if let Some(value) = consider(entry, raw.as_deref()) {
                bindings.insert(entry.key.to_owned(), value);
            }
        }
        Self { bindings }
    }

    /// Records one already-probed location. Tests use this instead of the process environment.
    #[must_use]
    pub fn bind(mut self, key: &str, value: impl Into<String>) -> Self {
        self.bindings.insert(key.to_owned(), value.into());
        self
    }
}

/// Registers `connectorAccounts.watch`, `start`, and `cancel` from the process environment.
pub fn register_connector_account_methods(registry: &mut RemoteRegistry) {
    register_connector_account_methods_with(registry, &ConnectorConfig::from_env());
}

/// Registers the connector account methods against an explicit configuration.
pub fn register_connector_account_methods_with(
    registry: &mut RemoteRegistry,
    config: &ConnectorConfig,
) {
    let watched = config.clone();
    registry.register_stream(NAMESPACE, "watch", move |open| {
        let config = watched.clone();
        Box::pin(async move {
            if open.push(view(&config)).await {
                open.cancel.cancelled().await;
            }
        })
    });

    let started = config.clone();
    registry.register(NAMESPACE, "start", move |call: RemoteCall| {
        let config = started.clone();
        Box::pin(async move { start(&config, &call.args).await })
    });

    registry.register(NAMESPACE, "cancel", move |call: RemoteCall| {
        Box::pin(async move { cancel(&call.args) })
    });
}

async fn start(config: &ConnectorConfig, args: &Value) -> Result<Value, RemoteError> {
    let key = required(args, "start", "key")?;
    let operation = required(args, "start", "operation")?;
    let Some(entry) = find(&key) else {
        return Err(failed(format!(
            "connector/not-registered: connectorAccounts: {key} is not registered"
        )));
    };
    if !entry.operations.contains(&operation.as_str()) {
        return Err(failed(format!(
            "connector/unknown-operation: connectorAccounts: {key} has no page operation {operation}"
        )));
    }
    let Some(location) = config.bindings.get(entry.key) else {
        let expected = match entry.kind {
            Kind::Cli => format!("the absolute path of the `{}` executable", entry.program),
            Kind::Mcp => "an absolute http(s) MCP URL".to_owned(),
        };
        return Err(failed(format!(
            "connector/not-configured: {} is not configured; set {} to {expected}",
            entry.product, entry.env
        )));
    };
    match entry.kind {
        Kind::Cli => run_cli(entry, location, &operation),
        Kind::Mcp => run_mcp(entry, location, &operation).await,
    }
}

fn run_cli(entry: &Entry, binary: &str, operation: &str) -> Result<Value, RemoteError> {
    let output = Command::new(binary)
        .arg(operation)
        .output()
        .map_err(|error| {
            failed(format!(
                "connector/failed: {} could not spawn `{}` for `{operation}`: {error}",
                entry.product, entry.program
            ))
        })?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = output.status.code();
    if !output.status.success() {
        return Err(failed(format!(
            "connector/failed: {} `{operation}` exited with {:?}; stderr={}",
            entry.product,
            code,
            truncate(&stderr)
        )));
    }
    Ok(json!({
        "key": entry.key,
        "operation": operation,
        "kind": "cli",
        "exitCode": code.unwrap_or(0),
        "stdout": stdout,
        "stderr": stderr,
    }))
}

async fn run_mcp(entry: &Entry, url: &str, operation: &str) -> Result<Value, RemoteError> {
    match operation {
        "check" | "connect" | "retry" => probe_mcp(entry, url, operation).await,
        _ => Err(failed(format!(
            "connector/not-authorized: {} is configured, but this deployment does not open its vendor authorization page for `{operation}`",
            entry.product
        ))),
    }
}

async fn probe_mcp(entry: &Entry, url: &str, operation: &str) -> Result<Value, RemoteError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| {
            failed(format!(
                "connector/failed: {} could not build an HTTP client: {error}",
                entry.product
            ))
        })?;
    let response = client.get(url).send().await.map_err(|error| {
        failed(format!(
            "connector/failed: {} MCP probe for `{operation}` could not reach `{url}`: {error}",
            entry.product
        ))
    })?;
    let status = response.status().as_u16();
    Ok(json!({
        "key": entry.key,
        "operation": operation,
        "kind": "mcp",
        "url": url,
        "statusCode": status,
        "ok": response.status().is_success() || response.status().is_client_error(),
    }))
}

fn truncate(text: &str) -> String {
    const MAX: usize = 400;
    if text.chars().count() <= MAX {
        return text.to_owned();
    }
    let clipped: String = text.chars().take(MAX).collect();
    format!("{clipped}…")
}

fn cancel(args: &Value) -> Result<Value, RemoteError> {
    let key = required(args, "cancel", "key")?;
    let _id = required(args, "cancel", "id")?;
    if find(&key).is_none() {
        return Err(failed(format!(
            "connector/not-registered: connectorAccounts: {key} is not registered"
        )));
    }
    Ok(Value::Null)
}

fn view(config: &ConnectorConfig) -> Value {
    json!({
        "accounts": CATALOG.iter().map(|entry| account(entry, config)).collect::<Vec<_>>(),
    })
}

fn account(entry: &Entry, config: &ConnectorConfig) -> Value {
    let configured = config.bindings.contains_key(entry.key);
    let (phase, status) = if configured {
        let status = match entry.kind {
            Kind::Cli => format!(
                "{} is configured; page operations spawn `{}`",
                entry.product, entry.program
            ),
            Kind::Mcp => format!(
                "{} is configured; check/connect probe the MCP URL (authorization pages stay closed)",
                entry.product
            ),
        };
        ("disconnected", status)
    } else {
        (
            "unavailable",
            format!("{} is not configured", entry.product),
        )
    };
    let buttons = entry
        .operations
        .iter()
        .map(|operation| {
            json!({
                "label": text(operation, operation),
                "command": { "kind": "start", "operation": operation },
            })
        })
        .collect::<Vec<_>>();
    json!({
        "key": entry.key,
        "name": entry.name,
        "packageName": entry.key,
        "configured": configured,
        "copy": {
            "title": text(&format!("{} account", entry.product), &format!("{} 账号", entry.product)),
            "hint": text(&status, &status),
            "activation": {
                "title": text(&format!("Connect {}", entry.product), &format!("连接 {}", entry.product)),
                "body": text(&status, &status),
                "connect": text("Connect", "连接"),
            },
        },
        "display": {
            "phase": phase,
            "status": text(&status, &status),
            "buttons": buttons,
            "notes": [],
        },
    })
}

fn consider(entry: &Entry, raw: Option<&str>) -> Option<String> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    match entry.kind {
        Kind::Cli => admit_cli(value),
        Kind::Mcp => admit_mcp(value),
    }
}

fn admit_cli(value: &str) -> Option<String> {
    let path = Path::new(value);
    if !path.is_absolute() {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(value.to_owned())
}

fn admit_mcp(value: &str) -> Option<String> {
    let absolute = value.starts_with("https://") || value.starts_with("http://");
    if absolute && !value.chars().any(char::is_whitespace) {
        Some(value.to_owned())
    } else {
        None
    }
}

fn find(key: &str) -> Option<&'static Entry> {
    CATALOG.iter().find(|entry| entry.key == key)
}

fn required(args: &Value, method: &str, field: &str) -> Result<String, RemoteError> {
    let Some(value) = args.get(field).and_then(Value::as_str) else {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty {field} string"),
        });
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("{method} requires a non-empty {field} string"),
        });
    }
    Ok(value.to_owned())
}

fn failed(message: String) -> RemoteError {
    RemoteError::Failed(message)
}

fn text(en: &str, zh: &str) -> Value {
    json!({ "en": en, "zh": zh })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::extra::UplinkInbox;
    use crate::api::remote::StreamOpen;

    fn call(args: Value) -> RemoteCall {
        RemoteCall {
            args,
            peer: "browser".to_owned(),
        }
    }

    #[test]
    fn a_cli_path_must_be_an_absolute_executable_file() {
        let entry = find("@deepseek-ai/dsh-feishu").expect("feishu");
        assert!(consider(entry, None).is_none());
        assert!(consider(entry, Some("lark-cli")).is_none());
        let dir = std::env::temp_dir().join(format!(
            "girder-connector-dir-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        assert!(consider(entry, Some(dir.to_str().expect("utf8"))).is_none());

        let file = dir.join("lark-cli");
        std::fs::write(&file, b"#!/bin/sh\n").expect("file");
        assert!(consider(entry, Some(file.to_str().expect("utf8"))).is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).expect("mode");
        }
        assert_eq!(
            consider(entry, Some(file.to_str().expect("utf8"))).as_deref(),
            file.to_str()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_mcp_location_must_be_an_absolute_http_url() {
        let entry = find("@deepseek-ai/dsh-linear").expect("linear");
        assert!(consider(entry, Some("mcp.linear.app")).is_none());
        assert!(consider(entry, Some("https://mcp.linear.app/mcp extra")).is_none());
        assert_eq!(
            consider(entry, Some("https://mcp.linear.app/mcp")).as_deref(),
            Some("https://mcp.linear.app/mcp")
        );
    }

    #[tokio::test]
    async fn an_unconfigured_connector_refuses_its_page_operation() {
        let mut registry = RemoteRegistry::new();
        register_connector_account_methods_with(&mut registry, &ConnectorConfig::default());
        let error = registry
            .dispatch(
                NAMESPACE,
                "start",
                call(json!({
                    "key": "@deepseek-ai/dsh-feishu",
                    "operation": "sign-in",
                })),
            )
            .await
            .expect_err("refused");
        assert_eq!(error.wire_code(), "connector/not-configured");
        let message = error.to_string();
        assert!(message.contains("Feishu is not configured"));
        assert!(message.contains("GIRDER_FEISHU_BIN"));
    }

    #[tokio::test]
    async fn a_configured_mcp_connector_refuses_authorization_but_lists_as_configured() {
        let mut registry = RemoteRegistry::new();
        let config = ConnectorConfig::default()
            .bind("@deepseek-ai/dsh-linear", "https://mcp.linear.app/mcp");
        register_connector_account_methods_with(&mut registry, &config);
        let error = registry
            .dispatch(
                NAMESPACE,
                "start",
                call(json!({
                    "key": "@deepseek-ai/dsh-linear",
                    "operation": "sign-out",
                })),
            )
            .await
            .expect_err("refused");
        assert_eq!(error.wire_code(), "connector/not-authorized");
        assert!(error.to_string().contains("Linear is configured"));

        let opened = registry
            .stream_method(NAMESPACE, "watch", &call(json!({})))
            .expect("watch");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (open, mut frames) = StreamOpen::pair(
            call(json!({})),
            std::sync::Arc::new(UplinkInbox::new(1024, "connectorAccounts/watch")),
            cancel.clone(),
        );
        let running = tokio::spawn(async move {
            opened(open).await;
        });
        let frame = frames.recv().await.expect("view").expect("ok");
        let accounts = frame["accounts"].as_array().expect("accounts");
        assert_eq!(accounts.len(), CATALOG.len());
        let linear = accounts
            .iter()
            .find(|account| account["key"] == "@deepseek-ai/dsh-linear")
            .expect("linear");
        assert_eq!(linear["configured"], true);
        assert_eq!(linear["display"]["phase"], "disconnected");
        let feishu = accounts
            .iter()
            .find(|account| account["key"] == "@deepseek-ai/dsh-feishu")
            .expect("feishu");
        assert_eq!(feishu["configured"], false);
        assert_eq!(feishu["display"]["phase"], "unavailable");
        cancel.cancel();
        let _ = running.await;
    }

    #[tokio::test]
    async fn a_configured_cli_connector_spawns_the_binary() {
        let dir = std::env::temp_dir().join(format!(
            "girder-connector-spawn-{}-{}",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let binary = dir.join("lark-cli");
        std::fs::write(&binary, b"#!/bin/sh\necho \"op:$1\"\nexit 0\n").expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                .expect("mode");
        }
        let mut registry = RemoteRegistry::new();
        let config = ConnectorConfig::default()
            .bind("@deepseek-ai/dsh-feishu", binary.to_str().expect("utf8"));
        register_connector_account_methods_with(&mut registry, &config);
        let value = registry
            .dispatch(
                NAMESPACE,
                "start",
                call(json!({
                    "key": "@deepseek-ai/dsh-feishu",
                    "operation": "check",
                })),
            )
            .await
            .expect("spawned");
        assert_eq!(value["kind"], "cli");
        assert_eq!(value["operation"], "check");
        assert!(
            value["stdout"]
                .as_str()
                .unwrap_or_default()
                .contains("op:check")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unknown_accounts_and_operations_are_named_in_the_refusal() {
        let mut registry = RemoteRegistry::new();
        register_connector_account_methods_with(&mut registry, &ConnectorConfig::default());
        let missing = registry
            .dispatch(
                NAMESPACE,
                "start",
                call(json!({ "key": "@acme/other", "operation": "connect" })),
            )
            .await
            .expect_err("missing");
        assert_eq!(missing.wire_code(), "connector/not-registered");
        assert!(missing.to_string().contains("is not registered"));

        let operation = registry
            .dispatch(
                NAMESPACE,
                "start",
                call(json!({
                    "key": "@deepseek-ai/dsh-wecom",
                    "operation": "sign-out",
                })),
            )
            .await
            .expect_err("operation");
        assert_eq!(operation.wire_code(), "connector/unknown-operation");
        assert!(
            operation
                .to_string()
                .contains("has no page operation sign-out")
        );

        let arguments = registry
            .dispatch(NAMESPACE, "start", call(json!({ "key": "" })))
            .await
            .expect_err("arguments");
        assert_eq!(arguments.code(), "INVALID_ARGUMENTS");

        let cancelled = registry
            .dispatch(
                NAMESPACE,
                "cancel",
                call(json!({
                    "key": "@deepseek-ai/dsh-notion",
                    "id": "op-1",
                })),
            )
            .await
            .expect("idle cancel");
        assert!(cancelled.is_null());
    }
}
