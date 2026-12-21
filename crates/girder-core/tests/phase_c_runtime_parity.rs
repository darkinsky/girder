//! Parity tests for Phase C runtime capabilities:
//! - Cordis runtime container (`CordisHost`)
//! - System Prompt scope chain & `system/message` admission
//! - Layered Settings schemas & file hot-reload
//! - MCP Streamable HTTP + OAuth config parsing
//! - Session v4 durable events (`compaction/checkpoint`, `user/recall`, `deliverables/presented`, etc.)

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use girder_core::settings::config_schema::{Kind, Schema};
use girder_core::{
    CordisHost, EventBusKey, FileSettingsStore, McpTransportConfig, PromptCommittedSections,
    PromptRegistry, PromptSectionSpec, ScopedPromptRegistry, SessionEvent, SettingsSchemaRegistry,
    SettingsStore, ToolsKey, parse_mcp_config,
};
use serde_json::json;

#[tokio::test]
async fn cordis_host_wires_services_timers_and_reverse_disposal() {
    let host = CordisHost::new();
    assert!(host.get::<EventBusKey>().is_ok());

    let tools: Arc<dyn girder_core::ToolRegistryView> = Arc::new(girder_core::ToolRegistry::new());
    host.provide::<ToolsKey>("core-tools", Arc::clone(&tools))
        .unwrap();
    assert!(Arc::ptr_eq(&host.get::<ToolsKey>().unwrap(), &tools));

    let log = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let l1 = Arc::clone(&log);
    host.effect("a", move || {
        Box::pin(async move {
            l1.lock().unwrap().push("a");
        })
    });
    let l2 = Arc::clone(&log);
    host.effect("b", move || {
        Box::pin(async move {
            l2.lock().unwrap().push("b");
        })
    });

    host.dispose().await;
    assert_eq!(*log.lock().unwrap(), vec!["b", "a"]);
}

#[test]
fn system_prompt_scope_chain_and_admission_supersession() {
    let mut root_reg = PromptRegistry::new();
    root_reg.section(PromptSectionSpec {
        name: "identity".to_owned(),
        order: -1000,
        text: "Root identity.".to_owned(),
        interpolate: false,
        complete: false,
        replacement: None,
        retirement: None,
    });
    root_reg.section(PromptSectionSpec {
        name: "policy".to_owned(),
        order: 500,
        text: "Root policy.".to_owned(),
        interpolate: false,
        complete: false,
        replacement: None,
        retirement: None,
    });
    let root = Arc::new(ScopedPromptRegistry::root(root_reg));

    let mut child = ScopedPromptRegistry::child(Arc::clone(&root));
    child.local_mut().section(PromptSectionSpec {
        name: "policy".to_owned(),
        order: 500,
        text: "Child policy override.".to_owned(),
        interpolate: false,
        complete: false,
        replacement: None,
        retirement: None,
    });

    let rendered = child.render().unwrap();
    assert!(rendered.contains("Root identity."), "{rendered}");
    assert!(rendered.contains("Child policy override."), "{rendered}");
    assert!(!rendered.contains("Root policy."), "{rendered}");

    // Admission emits once, skips identical render, and emits replacement notice on complete section
    let mut committed = PromptCommittedSections::default();
    let first = child.system_updates(1, 1, &mut committed).unwrap();
    assert_eq!(first.len(), 1);
    let second = child.system_updates(1, 2, &mut committed).unwrap();
    assert!(second.is_empty());

    child.local_mut().section(PromptSectionSpec {
        name: "override-all".to_owned(),
        order: 0,
        text: "Complete mode active.".to_owned(),
        interpolate: false,
        complete: true,
        replacement: Some("Switching to complete mode.".to_owned()),
        retirement: Some("Leaving complete mode.".to_owned()),
    });
    let third = child.system_updates(2, 1, &mut committed).unwrap();
    assert_eq!(third.len(), 1);
    let encoded = serde_json::to_value(&third[0]).unwrap();
    assert_eq!(encoded["type"], "system/message");
    let text = encoded["message"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        text.contains(
            "From this point onward, the following complete system prompt replaces all earlier system-prompt sections."
        ),
        "{text}"
    );
    assert!(text.contains("Complete mode active."), "{text}");
}

#[tokio::test]
async fn settings_layered_schemas_and_hot_reload() {
    let mut schemas = SettingsSchemaRegistry::new();
    schemas.register_namespace(
        "ui-theme",
        Schema {
            kind: Kind::Dict {
                entries: vec![(
                    "theme".to_owned(),
                    Schema {
                        kind: Kind::String,
                        required: false,
                        default: Some(json!("system")),
                        loose: false,
                        min: None,
                        max: None,
                    },
                )],
                closed: false,
            },
            required: false,
            default: Some(json!({})),
            loose: false,
            min: None,
            max: None,
        },
    );

    let resolved = schemas.resolve_namespace("ui-theme", &json!({})).unwrap();
    assert_eq!(resolved["theme"], "system");

    let dir = std::env::temp_dir().join(format!("girder-phase-c-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("settings.json");
    std::fs::write(&path, r#"{"k":"v1"}"#).unwrap();

    let store = Arc::new(FileSettingsStore::open(&path).with_namespace("ui-theme"));
    assert_eq!(store.get("k"), Some(json!("v1")));
    // First observation records stamp
    let _ = store.reload_if_changed().unwrap();

    let cancel = tokio_util::sync::CancellationToken::new();
    store.spawn_hot_reload(Duration::from_millis(20), cancel.clone());
    tokio::time::sleep(Duration::from_millis(30)).await;
    std::fs::write(&path, r#"{"k":"v2-external"}"#).unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(store.get("k"), Some(json!("v2-external")));
    cancel.cancel();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mcp_config_parses_stdio_and_streamable_http_with_oauth() {
    let doc = json!({
        "mcp": {
            "servers": [
                {
                    "name": "local-tool",
                    "command": "node",
                    "args": ["server.js"],
                    "env": { "NODE_ENV": "production" }
                },
                {
                    "name": "remote-mcp",
                    "url": "https://mcp.example.com/sse",
                    "headers": { "X-Tenant": "acme" },
                    "oauth": {
                        "clientId": "client-123",
                        "scope": "mcp:read mcp:write",
                        "requestTimeoutMs": 5000
                    }
                }
            ]
        }
    });

    let configs = parse_mcp_config(&doc).unwrap();
    assert_eq!(configs.len(), 2);
    match configs[0].transport() {
        McpTransportConfig::Stdio { command, args, env } => {
            assert_eq!(command, "node");
            assert_eq!(args, vec!["server.js"]);
            assert_eq!(env.get("NODE_ENV").map(String::as_str), Some("production"));
        }
        other => panic!("expected stdio, got {other:?}"),
    }
    match configs[1].transport() {
        McpTransportConfig::StreamableHttp {
            url,
            headers,
            oauth,
        } => {
            assert_eq!(url, "https://mcp.example.com/sse");
            assert_eq!(headers.get("X-Tenant").map(String::as_str), Some("acme"));
            let oauth = oauth.expect("oauth config");
            assert_eq!(oauth.client_id.as_deref(), Some("client-123"));
            assert_eq!(oauth.scope.as_deref(), Some("mcp:read mcp:write"));
            assert_eq!(oauth.request_timeout_ms, 5000);
        }
        other => panic!("expected streamable http, got {other:?}"),
    }
}

#[test]
fn session_v4_events_round_trip_and_replay_respects_checkpoints_and_recalls() {
    let msg1 = girder_core::session::message::Message::user(
        girder_core::MessageId::new("u1").unwrap(),
        "first prompt",
    );
    let msg2 = girder_core::session::message::Message::user(
        girder_core::MessageId::new("u2").unwrap(),
        "recalled prompt",
    );
    let msg3 = girder_core::session::message::Message::user(
        girder_core::MessageId::new("u3").unwrap(),
        "live prompt",
    );
    let events = vec![
        SessionEvent::UserMessage { message: msg1 },
        SessionEvent::UserMessage { message: msg2 },
        SessionEvent::UserRecall {
            message_id: "u2".to_owned(),
        },
        SessionEvent::CompactionStart {
            compaction_id: "c1".to_owned(),
            trigger: "auto".to_owned(),
            source_command_id: None,
            turn: None,
        },
        SessionEvent::CompactionCheckpoint {
            id: "c1".to_owned(),
            summary: "<compacted-summary>summary of u1</compacted-summary>".to_owned(),
            shadowed: vec!["u1".to_owned()],
            trigger: "auto".to_owned(),
        },
        SessionEvent::CompactionEnd {
            compaction_id: "c1".to_owned(),
            outcome: "compacted".to_owned(),
            source_command_id: None,
            turn: None,
            error: None,
        },
        SessionEvent::DeliverablesPresented {
            turn: 1,
            call_id: "call-1".to_owned(),
            files: vec![json!({ "path": "report.md" })],
        },
        SessionEvent::WorkspaceChanges { turn: 1 },
        SessionEvent::SystemNotice {
            text: "Checkpoint recorded.".to_owned(),
            level: Some("info".to_owned()),
        },
        SessionEvent::UserMessage { message: msg3 },
    ];

    // All variants round-trip through JSON with exact upstream v4 `type` tags.
    for event in &events {
        let encoded = serde_json::to_string(event).unwrap();
        let decoded: SessionEvent = serde_json::from_str(&encoded).unwrap();
        assert_eq!(&decoded, event);
    }

    // Visible turns hide shadowed `u1` and recalled `u2`, keeping checkpoint `c1` and live `u3`.
    let visible = girder_core::session::visible_turns(&events);
    let keys: Vec<&str> = visible.iter().map(|t| t.key.as_str()).collect();
    assert_eq!(keys, vec!["c1", "u3"]);
}
