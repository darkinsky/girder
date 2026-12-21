//! `sessionReferenceResolver.candidates` wire contract.
//!
//! Official UI reads `result.value` as `SessionReferenceMentionCandidate[]`.

use std::sync::Arc;

use girder_core::session::message::Message as SessionMessage;
use girder_core::{
    RemoteCall, RemoteRegistry, SessionCatalog, SessionEvent, SessionHeaderMeta,
    SqliteSessionCatalog,
};
use serde_json::json;

async fn catalog_with_sessions() -> (std::path::PathBuf, Arc<dyn SessionCatalog>) {
    let root = std::env::temp_dir().join(format!(
        "girder-sref-rpc-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("dir");
    let catalog = SqliteSessionCatalog::open(root.join("catalog.db")).expect("open");
    catalog
        .create_with_header(
            "self",
            SessionHeaderMeta {
                created_at: 100,
                cwd: Some("/work".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("self");
    catalog
        .create_with_header(
            "cited",
            SessionHeaderMeta {
                created_at: 200,
                cwd: Some("/work".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("cited");
    catalog
        .open("cited")
        .expect("open")
        .append(SessionEvent::UserMessage {
            message: SessionMessage::user(girder_core::MessageId::new("u1").expect("id"), "hello"),
        })
        .await
        .expect("append");
    catalog
        .open("cited")
        .expect("open")
        .append(SessionEvent::SessionTitle {
            title: "Cited Title".to_owned(),
            message_seqs: Vec::new(),
            source: "user".to_owned(),
        })
        .await
        .expect("title");
    catalog
        .create_with_header(
            "elsewhere",
            SessionHeaderMeta {
                created_at: 300,
                cwd: Some("/other".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("elsewhere");
    (root, Arc::new(catalog) as Arc<dyn SessionCatalog>)
}

#[tokio::test]
async fn candidates_returns_an_array() {
    let mut registry = RemoteRegistry::new();
    let catalog = Arc::new(girder_core::DirectoryCatalog::new(
        std::env::temp_dir().join(format!("girder-sref-{}", std::process::id())),
    )) as Arc<dyn SessionCatalog>;
    girder_core::session::reference::register_session_reference_methods(&mut registry, &catalog);
    let answer = registry
        .dispatch(
            "sessionReferenceResolver",
            "candidates",
            RemoteCall {
                args: json!({"agentId": "self", "query": ""}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("answered");
    assert!(answer.is_array(), "{answer}");
}

#[tokio::test]
async fn candidates_honor_agent_id_titles_and_mentions() {
    let (root, catalog) = catalog_with_sessions().await;
    let mut registry = RemoteRegistry::new();
    girder_core::session::reference::register_session_reference_methods(&mut registry, &catalog);
    let answer = registry
        .dispatch(
            "sessionReferenceResolver",
            "candidates",
            RemoteCall {
                args: json!({"agentId": "self", "query": ""}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("answered");
    let rows = answer.as_array().expect("array");
    let ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.get("sessionId").and_then(|value| value.as_str()))
        .collect();
    assert!(!ids.contains(&"self"), "{ids:?}");
    assert!(ids.contains(&"cited"), "{ids:?}");
    let cited = rows
        .iter()
        .find(|row| row.get("sessionId").and_then(|value| value.as_str()) == Some("cited"))
        .expect("cited");
    assert_eq!(cited["label"], "Cited Title");
    assert_eq!(cited["displayTitle"], "Cited Title");
    assert_eq!(cited["cwd"], "/work");
    assert_eq!(cited["createdAt"], 200);
    assert_eq!(cited["sameWorkspace"], true);
    let mention = cited["mention"].as_str().expect("mention");
    assert!(
        mention.starts_with("@[Cited Title](dsh-session:"),
        "{mention}"
    );
    assert_eq!(ids[0], "cited", "same workspace ranks first: {ids:?}");

    let fuzzy = registry
        .dispatch(
            "sessionReferenceResolver",
            "candidates",
            RemoteCall {
                args: json!({"agentId": "self", "query": "cttl"}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("fuzzy");
    let fuzzy_ids: Vec<&str> = fuzzy
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|row| row.get("sessionId").and_then(|value| value.as_str()))
        .collect();
    assert_eq!(fuzzy_ids, vec!["cited"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn the_default_candidate_limit_is_fifty() {
    let root = std::env::temp_dir().join(format!(
        "girder-sref-limit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).expect("dir");
    let catalog = SqliteSessionCatalog::open(root.join("catalog.db")).expect("open");
    catalog
        .create_with_header(
            "self",
            SessionHeaderMeta {
                created_at: 1,
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("self");
    for index in 0..60 {
        catalog
            .create_with_header(
                &format!("s{index}"),
                SessionHeaderMeta {
                    created_at: 10 + index,
                    ..SessionHeaderMeta::default()
                },
            )
            .await
            .expect("create");
    }
    let catalog = Arc::new(catalog) as Arc<dyn SessionCatalog>;
    let mut registry = RemoteRegistry::new();
    girder_core::session::reference::register_session_reference_methods(&mut registry, &catalog);
    let answer = registry
        .dispatch(
            "sessionReferenceResolver",
            "candidates",
            RemoteCall {
                args: json!({"agentId": "self", "query": ""}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("answered");
    assert_eq!(answer.as_array().expect("array").len(), 50);
    let _ = std::fs::remove_dir_all(&root);
}
