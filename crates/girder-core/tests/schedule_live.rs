//! A live schedule store arms only tasks that name a session, and delivers each due firing once.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use girder_core::schedule::rpc::tool_create;
use girder_core::{
    Deliverer, Delivery, LiveScheduleStore, MemoryScheduleStore, Rule, ScheduleId, ScheduleStore,
    create_schedule,
};
use serde_json::json;

fn deliver_to(seen: &Arc<Mutex<Vec<String>>>) -> Deliverer {
    let seen = Arc::clone(seen);
    Arc::new(move |firing| {
        seen.lock().expect("unpoisoned").push(firing.prompt);
        Delivery::Delivered
    })
}

#[test]
fn a_session_bound_task_is_delivered_when_it_comes_due() {
    let store = LiveScheduleStore::new();
    let now = girder_core::now_millis();
    let schedule = create_schedule(
        ScheduleId::new("tick").expect("id"),
        "tick",
        "do the thing",
        Rule::every(Duration::from_secs(60), now).expect("rule"),
    )
    .expect("schedule")
    .targeting("session-1");
    ScheduleStore::insert(&store, schedule).expect("insert");
    let due = store
        .clock()
        .lock()
        .expect("clock")
        .next_due("tick")
        .expect("armed");

    let seen = Arc::new(Mutex::new(Vec::new()));
    let pass = store.tick_at(due, &deliver_to(&seen));
    assert_eq!(pass.delivered, 1, "{pass:?}");
    assert_eq!(seen.lock().expect("seen").as_slice(), ["do the thing"]);

    let again = store.tick_at(due, &deliver_to(&seen));
    assert_eq!(again.delivered, 0, "the same instant does not fire twice");
}

#[test]
fn a_task_without_a_session_is_stored_and_not_armed() {
    let store = LiveScheduleStore::new();
    let now = girder_core::now_millis();
    let schedule = create_schedule(
        ScheduleId::new("stored").expect("id"),
        "stored",
        "do nothing yet",
        Rule::every(Duration::from_secs(60), now).expect("rule"),
    )
    .expect("schedule");
    ScheduleStore::insert(&store, schedule).expect("insert");
    assert!(
        store
            .clock()
            .lock()
            .expect("clock")
            .next_due("stored")
            .is_none()
    );

    let seen = Arc::new(Mutex::new(Vec::new()));
    let pass = store.tick_at(now.saturating_add(120_000), &deliver_to(&seen));
    assert_eq!(pass.delivered, 0);
    assert!(seen.lock().expect("seen").is_empty());
    assert!(ScheduleStore::get(&store, "stored").is_some());
}

#[test]
fn the_create_response_says_armed_only_for_a_live_store_with_a_session() {
    let live: Arc<dyn ScheduleStore> = Arc::new(LiveScheduleStore::new());
    let armed = tool_create(
        &json!({
            "title": "tick",
            "prompt": "do the thing",
            "session": "session-1",
            "timing": {"kind": "every", "every_seconds": 60}
        }),
        &live,
    )
    .expect("create");
    assert_eq!(armed["armed"], true);
    assert_eq!(armed["session"], json!("session-1"));

    let memory: Arc<dyn ScheduleStore> = Arc::new(MemoryScheduleStore::new());
    let stored = tool_create(
        &json!({
            "title": "tick",
            "prompt": "do the thing",
            "session": "session-1",
            "timing": {"kind": "every", "every_seconds": 60}
        }),
        &memory,
    )
    .expect("create");
    assert_eq!(stored["armed"], false);
}

#[test]
fn a_new_once_task_is_armed_before_it_has_a_session() {
    let live: Arc<dyn ScheduleStore> = Arc::new(LiveScheduleStore::new());
    let created = tool_create(
        &json!({
            "title": "fresh",
            "prompt": "start something",
            "target": "new_once",
            "timing": {"kind": "every", "every_seconds": 60}
        }),
        &live,
    )
    .expect("create");
    assert_eq!(created["armed"], true);
    assert_eq!(created["target"], json!("new_once"));
    assert!(created.get("session").is_none());

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-schedules-new-{stamp}.json"));
    let store = LiveScheduleStore::open(&path).expect("open");
    let schedule = create_schedule(
        ScheduleId::new("fresh").expect("id"),
        "fresh",
        "start something",
        Rule::every(Duration::from_secs(60), girder_core::now_millis()).expect("rule"),
    )
    .expect("schedule")
    .new_once();
    ScheduleStore::insert(&store, schedule).expect("insert");
    drop(store);
    let restored = LiveScheduleStore::open(&path).expect("reopen");
    let schedule = ScheduleStore::get(&restored, "fresh").expect("restored");
    assert!(schedule.delivers());
    assert!(schedule.needs_new_session());
    let first = schedule.next_session_id(1).expect("id");
    let mut bound = schedule.clone();
    bound.remember_session(first.clone());
    assert!(!bound.needs_new_session());
    assert_eq!(bound.next_session_id(2).as_deref(), Some(first.as_str()));
    let slash = create_schedule(
        ScheduleId::new("a/b").expect("id"),
        "slash",
        "start something",
        Rule::every(Duration::from_secs(60), girder_core::now_millis()).expect("rule"),
    )
    .expect("schedule")
    .fresh_session();
    let created_id = slash.next_session_id(3).expect("id");
    assert_eq!(created_id, "a_b-3");
    assert_ne!(
        slash.next_session_id(4).as_deref(),
        Some(created_id.as_str())
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_persisted_session_bound_task_is_rearmed_after_restart() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-schedules-{stamp}.json"));
    let now = girder_core::now_millis();
    let store = LiveScheduleStore::open(&path).expect("open");
    let schedule = create_schedule(
        ScheduleId::new("tick").expect("id"),
        "tick",
        "do the thing",
        Rule::every(Duration::from_secs(60), now).expect("rule"),
    )
    .expect("schedule")
    .targeting("session-1");
    ScheduleStore::insert(&store, schedule).expect("insert");
    drop(store);

    let restored = LiveScheduleStore::open(&path).expect("restore");
    assert!(
        restored
            .clock()
            .lock()
            .expect("clock")
            .next_due("tick")
            .is_some()
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn sqlite_schedule_store_restores_delivery_history() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-schedule-db-{stamp}.db"));
    let store = LiveScheduleStore::open_sqlite(&path).expect("open");
    let schedule = create_schedule(
        ScheduleId::new("sqlite-task").expect("id"),
        "sqlite",
        "persist this",
        Rule::every(Duration::from_secs(60), girder_core::now_millis()).expect("rule"),
    )
    .expect("schedule")
    .targeting("session-1");
    ScheduleStore::insert(&store, schedule).expect("insert");
    ScheduleStore::record_delivery(
        &store,
        "sqlite-task",
        girder_core::DeliveryRecord {
            due: 1,
            recorded_at: 2,
            delivered: false,
            error: Some("busy".to_owned()),
        },
    )
    .expect("receipt");
    drop(store);

    let reopened = LiveScheduleStore::open_sqlite(&path).expect("reopen");
    let restored = ScheduleStore::get(&reopened, "sqlite-task").expect("restored");
    assert_eq!(restored.delivery_history.len(), 1);
    assert_eq!(restored.delivery_history[0].error.as_deref(), Some("busy"));
    assert_eq!(
        reopened
            .clock()
            .lock()
            .expect("clock")
            .next_due("sqlite-task")
            .is_some(),
        true
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_pending_delivery_survives_restart_and_clears_after_receipt() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let path = std::env::temp_dir().join(format!("girder-schedules-pending-{stamp}.json"));
    let now = girder_core::now_millis();
    let store = LiveScheduleStore::open(&path).expect("open");
    let schedule = create_schedule(
        ScheduleId::new("recover").expect("id"),
        "recover",
        "finish me",
        Rule::every(Duration::from_secs(60), now).expect("rule"),
    )
    .expect("schedule")
    .targeting("session-1");
    ScheduleStore::insert(&store, schedule).expect("insert");
    let due = store
        .clock()
        .lock()
        .expect("clock")
        .next_due("recover")
        .expect("armed");

    // Simulate crash after arming, before acknowledgement.
    let mut armed = ScheduleStore::get(&store, "recover").expect("task");
    armed.begin_pending(due);
    ScheduleStore::insert(&store, armed).expect("persist pending");
    drop(store);

    let restored = LiveScheduleStore::open(&path).expect("restore");
    let pending = restored.pending_firings();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id.as_str(), "recover");
    assert_eq!(pending[0].due, due);
    assert_eq!(pending[0].prompt, "finish me");

    ScheduleStore::record_delivery(
        &restored,
        "recover",
        girder_core::DeliveryRecord {
            due,
            recorded_at: girder_core::now_millis(),
            delivered: true,
            error: None,
        },
    )
    .expect("ack");
    assert!(
        ScheduleStore::get(&restored, "recover")
            .expect("task")
            .pending_delivery
            .is_none()
    );
    drop(restored);

    let settled = LiveScheduleStore::open(&path).expect("reopen");
    assert!(settled.pending_firings().is_empty());
    let _ = std::fs::remove_file(path);
}
