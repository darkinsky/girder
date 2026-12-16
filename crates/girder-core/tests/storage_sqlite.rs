use std::time::{SystemTime, UNIX_EPOCH};

use girder_core::{KvBackend, Layout, SqliteBackend, UnitDescriptor};
use serde_json::json;
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn sqlite_backend_round_trips_units_records_and_global() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-storage-{stamp}.db"));
    let backend = SqliteBackend::open(&path).expect("open sqlite");
    let descriptor = UnitDescriptor::new("sessions", 2, vec!["events".to_owned()])
        .per_record()
        .with_global();
    let cancel = CancellationToken::new();
    let unit = backend
        .open(descriptor, cancel.clone())
        .await
        .expect("open unit");
    unit.put_record("events", "first", json!({"text": "hello"}), cancel.clone())
        .await
        .expect("put");
    unit.set_global(json!({"revision": 1}), cancel.clone())
        .await
        .expect("global");

    let snapshot = unit.load_all(cancel).await.expect("load");
    assert_eq!(snapshot.tables["events"]["first"], json!({"text": "hello"}));
    assert_eq!(snapshot.global, Some(json!({"revision": 1})));

    drop(unit);
    drop(backend);
    let _ = std::fs::remove_file(path);
}

#[test]
fn sqlite_descriptor_keeps_per_record_shape() {
    let descriptor = UnitDescriptor::new("sessions", 1, vec![]).per_record();
    assert_eq!(descriptor.layout, Layout::PerRecord);
}

#[tokio::test]
async fn sqlite_writes_promote_a_compatible_version() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-storage-version-{stamp}.db"));
    let backend = SqliteBackend::open(&path).expect("open sqlite");
    let cancel = CancellationToken::new();
    let v1 = UnitDescriptor::new("settings", 1, vec!["values".to_owned()]);
    let unit = backend.open(v1, cancel.clone()).await.expect("v1");
    unit.put_record("values", "one", json!(1), cancel.clone())
        .await
        .expect("v1 write");
    drop(unit);

    let v2 = UnitDescriptor::new("settings", 2, vec!["values".to_owned()]).compatible_with(1);
    let unit = backend
        .open(v2, cancel.clone())
        .await
        .expect("compatible v2");
    unit.put_record("values", "two", json!(2), cancel.clone())
        .await
        .expect("v2 write");
    drop(unit);
    let exact_v2 = UnitDescriptor::new("settings", 2, vec!["values".to_owned()]);
    backend.open(exact_v2, cancel).await.expect("promoted v2");

    drop(backend);
    let _ = std::fs::remove_file(path);
}
