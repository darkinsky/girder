//! Search reads the session catalog, including a SQLite catalog with no JSONL files.

use std::sync::Arc;

use girder_core::{
    CatalogCatalogue, SearchQuery, SessionCatalog, SessionEvent, SessionHeaderMeta, SqliteSessionCatalog,
    search_sessions,
};

#[tokio::test]
async fn sqlite_sessions_are_searchable_by_text_and_directory() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-search-{stamp}.db"));
    let catalog = SqliteSessionCatalog::open(&path).expect("catalog");
    catalog
        .create_with_header(
            "session-1",
            SessionHeaderMeta {
                created_at: 20,
                cwd: Some("/work".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("create");
    catalog
        .create_with_header(
            "session-2",
            SessionHeaderMeta {
                created_at: 20,
                cwd: Some("/other".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("create other");
    catalog
        .open("session-1")
        .expect("open")
        .append(SessionEvent::SessionTitle {
            title: "find the quartz marker".to_owned(),
            message_seqs: Vec::new(),
            source: "user".to_owned(),
        })
        .await
        .expect("append");
    catalog
        .open("session-2")
        .expect("open other")
        .append(SessionEvent::SessionTitle {
            title: "find the quartz marker".to_owned(),
            message_seqs: Vec::new(),
            source: "user".to_owned(),
        })
        .await
        .expect("append other");

    let catalogue: Arc<dyn girder_core::SearchCatalogue> = Arc::new(CatalogCatalogue::new(
        Arc::new(catalog) as Arc<dyn SessionCatalog>,
    ));
    let results = search_sessions(&catalogue, &SearchQuery::text("quartz")).await;
    assert_eq!(results.hits.len(), 2);

    let filtered = SearchQuery {
        session_filters: vec![girder_core::session::query_plan::SessionFilter::Cwd(vec![
            Some("/work".to_owned()),
        ])],
        ..SearchQuery::text("quartz")
    };
    let results = search_sessions(&catalogue, &filtered).await;
    assert_eq!(results.hits.len(), 1);
    assert_eq!(results.hits[0].session, "session-1");
    let _ = std::fs::remove_file(path);
}
