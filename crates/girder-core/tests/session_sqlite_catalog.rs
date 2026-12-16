use std::time::{SystemTime, UNIX_EPOCH};

use girder_core::{SessionCatalog, SessionEvent, SessionStore, SqliteSessionCatalog};

#[tokio::test]
async fn sqlite_catalog_persists_sessions_and_events() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-sessions-{stamp}.db"));
    let catalog = SqliteSessionCatalog::open(&path).expect("catalog");
    catalog.create("session-1").await.expect("create");
    let session = catalog.open("session-1").expect("open session");
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("append");

    let record = catalog.read("session-1").await.expect("record");
    assert_eq!(record.events, vec![SessionEvent::TurnStart { turn: 1 }]);
    assert_eq!(catalog.list().await.len(), 1);

    let upload = session.prepare_session_log("agent").unwrap();
    assert_eq!(upload.value.session.id, "session-1");
    assert_eq!(upload.through_seq(), 0);
    session
        .append(SessionEvent::DeliveryAccepted(upload.acceptance()))
        .await
        .unwrap();
    drop(session);
    drop(catalog);
    let catalog = SqliteSessionCatalog::open(&path).unwrap();
    let next = catalog
        .open("session-1")
        .unwrap()
        .prepare_session_log("agent")
        .unwrap();
    assert_eq!(next.value.after_seq, 0);
    assert_eq!(
        next.value.events[0]["type"],
        "session-log-deepseek/delivery-accepted"
    );
    drop(catalog);
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn sqlite_catalog_keeps_header_title_fork_and_delete() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-sessions-meta-{stamp}.db"));
    let catalog = SqliteSessionCatalog::open(&path).expect("catalog");
    catalog
        .create_with_header(
            "session-1",
            girder_core::SessionHeaderMeta {
                created_at: 10,
                cwd: Some("/work".to_owned()),
                ..girder_core::SessionHeaderMeta::default()
            },
        )
        .await
        .expect("create");
    catalog.rename("session-1", "named").await.expect("rename");
    let session = catalog.open("session-1").expect("open");
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("start");
    session
        .append(SessionEvent::TurnEnd {
            turn: 1,
            reason: girder_core::TurnEndReason::Completed,
        })
        .await
        .expect("end");
    session
        .append(SessionEvent::TurnStart { turn: 2 })
        .await
        .expect("later");
    drop(session);

    let listed = catalog.list().await;
    assert_eq!(listed.len(), 1);
    assert!(listed[0].events.is_empty());
    assert!(!listed[0].blank);

    drop(catalog);
    let catalog = SqliteSessionCatalog::open(&path).expect("reopen");
    assert_eq!(catalog.title("session-1").await.as_deref(), Some("named"));
    assert_eq!(
        catalog.working_directory("session-1").as_deref(),
        Some("/work")
    );
    let forked = catalog.fork("session-1", None).await.expect("fork");
    let copy = catalog.read(&forked).await.expect("forked record");
    assert_eq!(
        copy.events,
        vec![
            SessionEvent::TurnStart { turn: 1 },
            SessionEvent::TurnEnd {
                turn: 1,
                reason: girder_core::TurnEndReason::Completed,
            },
        ]
    );
    assert!(catalog.delete("session-1").await.expect("delete"));
    assert!(catalog.read("session-1").await.is_none());
    assert!(!catalog.delete("session-1").await.expect("second delete"));
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn sqlite_imports_current_and_migrated_logs_and_refuses_newer_ones() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let root = std::env::temp_dir().join(format!("girder-import-{stamp}"));
    std::fs::create_dir_all(&root).expect("root");
    let current_path = root.join("current.jsonl.zst");
    let current = SessionStore::new(&current_path);
    current
        .touch_with_header(&serde_json::json!({
            "type": "session",
            "version": 4,
            "id": "current",
            "createdAt": 10,
            "isSeeded": false,
            "delegationDepth": 0,
            "cwd": "/work"
        }))
        .expect("header");
    current
        .append(&SessionEvent::TurnStart { turn: 1 })
        .expect("event");

    let old_path = root.join("old.jsonl.zst");
    let old = SessionStore::new(&old_path);
    old.touch_with_header(&serde_json::json!({
        "type": "session",
        "version": 2,
        "id": "old",
        "createdAt": 10,
        "isSeeded": false,
        "delegationDepth": 0
    }))
    .expect("old header");

    let future_path = root.join("future.jsonl.zst");
    let future = SessionStore::new(&future_path);
    future
        .touch_with_header(&serde_json::json!({
            "type": "session",
            "version": 5,
            "id": "future",
            "createdAt": 10,
            "isSeeded": false,
            "delegationDepth": 0
        }))
        .expect("future header");

    let db = root.join("sessions.db");
    let catalog = SqliteSessionCatalog::open(&db).expect("catalog");
    let report = catalog.import_directory(&root).expect("import");
    assert_eq!(report.imported, 2);
    assert_eq!(report.skipped_existing, 0);
    assert_eq!(report.refused.len(), 1);
    assert_eq!(report.refused[0].id, "future");
    assert!(report.refused[0].reason.contains("format v5"));
    assert_eq!(
        catalog.read("current").await.expect("current").events,
        vec![SessionEvent::TurnStart { turn: 1 }]
    );
    assert!(
        catalog
            .read("old")
            .await
            .expect("migrated")
            .events
            .is_empty()
    );
    assert_eq!(
        catalog
            .import_directory(&root)
            .expect("repeat")
            .skipped_existing,
        2
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn sqlite_fts_indexes_searchable_message_text() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-sessions-fts-{stamp}.db"));
    let catalog = SqliteSessionCatalog::open(&path).expect("catalog");
    catalog.create("s-fts").await.expect("create");
    let session = catalog.open("s-fts").expect("open");
    session
        .append(SessionEvent::user_text(
            "msg-fts-1",
            "unique-fts-needle-42 in the haystack",
        ))
        .await
        .expect("append");
    drop(session);
    let hits = catalog
        .search_fts("unique-fts-needle-42", Some("s-fts"), 10)
        .expect("fts");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].session_id, "s-fts");
    assert!(hits[0].snippet.contains("unique-fts-needle-42") || !hits[0].snippet.is_empty());
    let _ = std::fs::remove_file(path);
}
