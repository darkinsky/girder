//! Tests for `session.state`, the one-read render snapshot.
//!
//! The properties a client depends on, in the order they matter:
//!
//! - **the counts match the log** — `events` and `lastSeq` are what a follow subscription continues
//!   from, so an off-by-one would duplicate or drop exactly one event on every reconnect, which is the
//!   hardest kind of bug to see in a UI
//! - **the projections are in the answer** — the point of the method is that a client renders from one
//!   response; a snapshot without the folded views would send it straight back for a second call
//! - **an unknown session is an error** — "zero events, no title, nothing folded" is exactly what a
//!   new session looks like, so an empty success would let a typo become a fresh conversation
//! - **an empty session succeeds with zeroes** — created and never used is a normal state, and the
//!   projection map must still be present rather than omitted
//! - **a read-only policy can call it** — the method is declared a read, and a mirror that can render
//!   a session but not prompt into it is a supported deployment
//! - **a cut-off log is reported as interrupted and not repaired** — the flag has to be true and the
//!   log has to be byte-identical afterwards
//! - **`running` comes from the live-turn source, not the log** — the log cannot answer it, and a
//!   hardcoded `false` would report an executing session as idle
//!
//! Isolation: every test builds its own registry, catalog, and projection registry over a scratch
//! directory named from the process id and a counter, so tests cannot collide.
//!
//! The module is included by path, which is how the rest of this crate's RPC tests reach a file under
//! `src/`: it lets these tests name [`LiveTurns`] and [`SessionStateValue`], which the crate root does
//! not re-export. One test additionally builds its registry through the crate's public re-export, so a
//! method that was implemented but never wired is caught here rather than in a client. The include
//! spells its paths through `girder_core::`, the alias the library declares for itself, so the same
//! source builds both here and inside the crate. The wire names and the response shape are declared
//! locally rather than imported: they are the contract a client codes against, and a test that read
//! them from the implementation would keep passing after a field was renamed.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting"
)]

#[path = "../src/session/state_rpc.rs"]
pub mod session_state_rpc;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use girder_core::{
    BoxFut, ModelSelectionProjection, ProjectionRegistry, ReadOnly, RemoteCall, RemoteError,
    RemoteRegistry, SessionCatalog, SessionEvent, SessionRecord, SessionStore, TitleProjection,
    TurnBoundary,
};
use serde::Deserialize;
use serde_json::{Value, json};

use session_state_rpc::{
    LiveTurns, METHOD, NAMESPACE, PendingInputs, SessionStateValue, register_session_state_method,
    register_session_state_method_observing, register_session_state_method_with,
};

/// What a client reads out of the response.
///
/// Declared here rather than imported from the implementation so this file is an independent statement
/// of the wire contract: renaming a field in the implementation has to break this.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    session_id: String,
    events: u64,
    last_seq: u64,
    #[serde(default)]
    title: Option<String>,
    projections: serde_json::Map<String, Value>,
    running: bool,
    interrupted: bool,
}

// ---- fixtures ---------------------------------------------------------------------------------

/// An isolated scratch directory: `temp_dir()` plus pid plus a counter.
fn scratch(name: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("girder-state-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory is created");
    dir
}

fn call(args: Value) -> RemoteCall {
    RemoteCall {
        args,
        peer: "test".to_owned(),
    }
}

fn store(dir: &Path, id: &str) -> SessionStore {
    SessionStore::new(dir.join(format!("{id}.jsonl.zst")))
}

/// Writes `count` user messages into one session, creating the log.
fn seed(dir: &Path, id: &str, count: usize) {
    let store = store(dir, id);
    store.touch().expect("created");
    for index in 0..count {
        store
            .append(&SessionEvent::user_text(
                &format!("msg-{index}"),
                format!("body {index}"),
            ))
            .expect("appended");
    }
}

/// A projection registry holding the three reference folds.
fn projections() -> Arc<ProjectionRegistry> {
    let mut registry = ProjectionRegistry::new();
    registry
        .register(Arc::new(TurnBoundary))
        .expect("turnBoundary is registered once");
    registry
        .register(Arc::new(ModelSelectionProjection))
        .expect("modelSelection is registered once");
    registry
        .register(Arc::new(TitleProjection))
        .expect("title is registered once");
    Arc::new(registry)
}

/// A catalog over `dir` that also answers `title` from a sidecar, the way a directory-backed host does.
///
/// Written here rather than reaching for `DirectoryCatalog` so a test can rename without the log
/// existing, and so the title is provably read through the trait rather than through a concrete type.
struct TitledCatalog {
    root: PathBuf,
}

impl SessionCatalog for TitledCatalog {
    fn list(&self) -> BoxFut<Vec<SessionRecord>> {
        // Names only. `events` stays empty, which is the catalog contract `session.control` has to
        // survive: a baseline that folded this slice would report every session as blank.
        let root = self.root.clone();
        Box::pin(async move {
            let mut records = Vec::new();
            let Ok(entries) = std::fs::read_dir(&root) else {
                return records;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Some(id) = name.strip_suffix(".jsonl.zst") else {
                    continue;
                };
                records.push(SessionRecord {
                    id: id.to_owned(),
                    updated_at: 0,
                    blank: false,
                    integrity: girder_core::LogIntegrity::default(),
                    events: Vec::new(),
                });
            }
            records.sort_by(|left, right| left.id.cmp(&right.id));
            records
        })
    }

    fn read(&self, id: &str) -> BoxFut<Option<SessionRecord>> {
        let path = self.root.join(format!("{id}.jsonl.zst"));
        let id = id.to_owned();
        Box::pin(async move {
            if !path.is_file() {
                return None;
            }
            let events = SessionStore::new(&path).read_all().ok()?;
            let blank = !events
                .iter()
                .any(|event| matches!(event, SessionEvent::UserMessage { .. }));
            Some(SessionRecord {
                id,
                updated_at: 0,
                blank,
                integrity: girder_core::LogIntegrity::default(),
                events,
            })
        })
    }

    fn create(&self, id: &str) -> BoxFut<Result<SessionRecord, RemoteError>> {
        let id = id.to_owned();
        Box::pin(async move {
            Err(RemoteError::Failed(format!(
                "the test catalog does not create `{id}`"
            )))
        })
    }

    fn working_directory(&self, id: &str) -> Option<String> {
        let raw = std::fs::read_to_string(self.root.join(format!("{id}.header"))).ok()?;
        let value: Value = serde_json::from_str(&raw).ok()?;
        value
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())
            .map(str::to_owned)
    }

    fn title(&self, id: &str) -> BoxFut<Option<String>> {
        let path = self.root.join(format!("{id}.title"));
        let id = id.to_owned();
        Box::pin(async move {
            let Ok(raw) = std::fs::read_to_string(&path) else {
                let _ = id;
                return None;
            };
            let title = raw.trim().to_owned();
            (!title.is_empty()).then_some(title)
        })
    }
}

/// A source that reports exactly one session as running.
///
/// Declared at module scope rather than inside the test: an `impl` after a statement is confusing to
/// read, and clippy says so.
struct Only(Arc<str>);

impl LiveTurns for Only {
    fn is_running(&self, session_id: &str) -> bool {
        session_id == &*self.0
    }
}

#[tokio::test]
async fn observe_event_stream_reports_ready_then_new_events() {
    let dir = scratch("observe-event-stream");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let projections = projections();
    let mut registry = RemoteRegistry::new();
    register_session_state_method(&mut registry, &catalog, &projections);

    let request = call(json!({
        "address": {"kind": "session", "sessionId": "s"},
    }));
    let handler = registry
        .stream_method("session", "observeEvent", &request)
        .expect("observeEvent is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeEvent",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let ready = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("ready")
        .expect("stream")
        .expect("frame");
    assert_eq!(ready["type"], "ready");

    store(&dir, "s")
        .append(&SessionEvent::user_text("new", "new body"))
        .expect("appended");
    let event = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("event")
        .expect("stream")
        .expect("frame");
    assert_eq!(event["type"], "event");
    assert_eq!(event["event"]["seq"], 2);
    assert_eq!(event["event"]["type"], "user/message");
    assert_eq!(event["event"]["surfaceOp"], "append");
    girder_core::session::client::assert_session_wire_event(&event["event"])
        .expect("wire envelope");

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn observe_event_ready_does_not_require_the_session() {
    let dir = scratch("observe-event-missing");
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let mut registry = RemoteRegistry::new();
    register_session_state_method(&mut registry, &catalog, &projections());

    let request = call(json!({
        "address": {"kind": "session", "sessionId": "later"},
    }));
    let handler = registry
        .stream_method("session", "observeEvent", &request)
        .expect("observeEvent is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeEvent",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let ready = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("ready")
        .expect("stream")
        .expect("frame");
    assert_eq!(ready["type"], "ready");

    seed(&dir, "later", 1);
    let event = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("event after create")
        .expect("stream")
        .expect("frame");
    assert_eq!(event["type"], "event");
    assert_eq!(event["event"]["seq"], 1);
    assert_eq!(event["event"]["type"], "user/message");

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(dir);
}

fn catalog(root: &Path) -> Arc<dyn SessionCatalog> {
    Arc::new(TitledCatalog {
        root: root.to_path_buf(),
    })
}

fn registry(
    catalog: &Arc<dyn SessionCatalog>,
    projections: &Arc<ProjectionRegistry>,
) -> RemoteRegistry {
    let mut registry = RemoteRegistry::new();
    register_session_state_method(&mut registry, catalog, projections);
    registry
}

async fn state(registry: &RemoteRegistry, args: Value) -> Result<Reply, RemoteError> {
    let value = registry.dispatch(NAMESPACE, METHOD, call(args)).await?;
    Ok(serde_json::from_value(value).expect("the response matches the documented shape"))
}

// ---- the counts ---------------------------------------------------------------------------------

#[tokio::test]
async fn a_session_with_events_reports_its_count_and_last_seq() {
    let dir = scratch("count");
    seed(&dir, "s1", 4);

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("a known session is described");

    assert_eq!(value.session_id, "s1");
    assert_eq!(value.events, 4);
    assert_eq!(value.last_seq, 4, "sequence numbers are one-based");
    assert!(!value.running, "the default source reports no live turn");
    assert!(!value.interrupted, "a plain log of messages ends no turn");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_reported_last_seq_is_the_exact_continuation_point() {
    // `lastSeq` is what a client hands to `session.follow`, so skipping it must exhaust the log:
    // anything else repeats or drops an event on every reconnect.
    let dir = scratch("cursor");
    seed(&dir, "s1", 3);

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    let events = store(&dir, "s1").read_all().expect("reads the log");
    assert_eq!(events.len(), 3);
    assert_eq!(
        events
            .iter()
            .skip(usize::try_from(value.last_seq).expect("a test log is small"))
            .count(),
        0,
        "lastSeq is the last event, so skipping it exhausts the log"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the projections ----------------------------------------------------------------------------

#[tokio::test]
async fn the_folded_projections_are_part_of_the_answer() {
    // The point of the method: one response is enough to render. A snapshot without the views would
    // send the client straight back for a second call.
    let dir = scratch("projections");
    seed(&dir, "s1", 2);

    let projections = projections();
    // Folded by the host, as a live session would fold them: replay from scratch, numbered one-based.
    let events = store(&dir, "s1").read_all().expect("reads the log");
    let numbered: Vec<(u64, SessionEvent)> = events
        .into_iter()
        .enumerate()
        .map(|(index, event)| (u64::try_from(index).unwrap_or(0) + 1, event))
        .collect();
    projections.replay(&numbered);

    let value = state(
        &registry(&catalog(&dir), &projections),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(
        value.projections.len(),
        3,
        "every registered projection appears, got {:?}",
        value.projections.keys().collect::<Vec<_>>()
    );
    for key in ["title", "turnBoundary", "modelSelection"] {
        assert!(
            value.projections.contains_key(key),
            "the `{key}` projection is in the snapshot"
        );
    }
    // The views are the registry's own values, not re-derived ones: replaying two user messages
    // leaves no turn open and no title.
    assert!(
        value.projections["turnBoundary"]["openTurnStartSeq"].is_null(),
        "no turn was started"
    );
    assert_eq!(value.projections["turnBoundary"]["lastTurn"], 0);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_working_directory_starts_at_the_session_header() {
    let dir = scratch("working-directory");
    seed(&dir, "s1", 1);
    std::fs::write(
        dir.join("s1.header"),
        serde_json::json!({"createdAt": 1, "cwd": "/work/app"}).to_string(),
    )
    .expect("header");
    let mut registry = ProjectionRegistry::new();
    registry
        .register(Arc::new(
            girder_core::shell::working_dir::WorkingDirectoryProjection,
        ))
        .expect("workingDirectory");
    let projections = Arc::new(registry);

    let value = state(
        &self::registry(&catalog(&dir), &projections),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(value.projections["workingDirectory"], "/work/app");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_workspace_root_change_replaces_the_header_directory() {
    let dir = scratch("working-directory-moved");
    seed(&dir, "s1", 1);
    std::fs::write(
        dir.join("s1.header"),
        serde_json::json!({"createdAt": 1, "cwd": "/work/app"}).to_string(),
    )
    .expect("header");
    store(&dir, "s1")
        .append(&SessionEvent::WorkspaceRootChange {
            cwd: "/work/moved".to_owned(),
        })
        .expect("moved");
    let mut registry = ProjectionRegistry::new();
    registry
        .register(Arc::new(
            girder_core::shell::working_dir::WorkingDirectoryProjection,
        ))
        .expect("workingDirectory");
    let projections = Arc::new(registry);

    let value = state(
        &self::registry(&catalog(&dir), &projections),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(value.projections["workingDirectory"], "/work/moved");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unfolded_projection_registry_still_answers_with_its_keys() {
    // A projection's `init` state is a real state: an empty log has one. Reading it must not be
    // confused with "the host folded nothing", and the keys must be present so a client can tell a
    // zero value from a missing field.
    let dir = scratch("unfolded");
    seed(&dir, "s1", 1);

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(value.projections.len(), 3);
    assert!(
        value.projections["turnBoundary"].is_object(),
        "an initialised projection has its init object, not null"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the title ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_renamed_session_reports_its_stored_title() {
    let dir = scratch("title");
    seed(&dir, "s1", 1);
    std::fs::write(dir.join("s1.title"), "Refactor the parser").expect("writes the sidecar");

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(value.title.as_deref(), Some("Refactor the parser"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_untitled_session_reports_no_title_rather_than_a_guess() {
    // `None` is the honest answer: a derived label would make a session nobody renamed look renamed.
    let dir = scratch("untitled");
    seed(&dir, "s1", 2);

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert_eq!(value.title, None);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the empty session --------------------------------------------------------------------------

#[tokio::test]
async fn an_empty_session_succeeds_with_zero_events() {
    // Created and never used is a normal state. Refusing it would make a client treat a blank
    // conversation as a broken one.
    let dir = scratch("empty");
    store(&dir, "s1").touch().expect("created");

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("an empty session is still described");

    assert_eq!(value.events, 0);
    assert_eq!(value.last_seq, 0, "an empty log has no last sequence");
    assert!(!value.interrupted);
    assert_eq!(value.title, None);
    assert_eq!(
        value.projections.len(),
        3,
        "the projection map is present, not omitted"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the errors ---------------------------------------------------------------------------------

#[tokio::test]
async fn an_unknown_session_is_an_error() {
    // Not an empty success: "zero events" is indistinguishable from a fresh session, so a typo would
    // silently become a new conversation.
    let dir = scratch("unknown");

    let error = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "nope"}),
    )
    .await
    .expect_err("an unknown session must fail");

    match error {
        RemoteError::Failed(message) => {
            assert!(
                message.contains("nope"),
                "the message names the missing id, got `{message}`"
            );
        }
        other => panic!("expected FAILED, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_missing_session_id_is_invalid_arguments() {
    let dir = scratch("noid");
    let registry = registry(&catalog(&dir), &projections());

    for args in [
        json!({}),
        json!({"sessionId": ""}),
        json!({"sessionId": "   "}),
    ] {
        let error = state(&registry, args)
            .await
            .expect_err("a blank id is not a session");
        assert!(
            matches!(error, RemoteError::InvalidArguments { .. }),
            "expected INVALID_ARGUMENTS, got {error:?}"
        );
        assert_eq!(error.code(), "INVALID_ARGUMENTS");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the access policy --------------------------------------------------------------------------

#[tokio::test]
async fn a_read_only_policy_can_read_a_snapshot() {
    // The method writes nothing, so a mirror that may render but not prompt must still reach it.
    let dir = scratch("readonly");
    seed(&dir, "s1", 2);

    let mut registry = RemoteRegistry::new();
    register_session_state_method(&mut registry, &catalog(&dir), &projections());
    let registry = registry.with_policy(Arc::new(ReadOnly));

    let value = state(&registry, json!({"sessionId": "s1"}))
        .await
        .expect("a read-only peer can render a session");

    assert_eq!(value.events, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the interrupted log ------------------------------------------------------------------------

#[tokio::test]
async fn a_log_that_ends_mid_turn_is_reported_and_left_untouched() {
    let dir = scratch("interrupted");
    let log = store(&dir, "s1");
    log.touch().expect("created");
    log.append(&SessionEvent::user_text("msg-1", "start"))
        .expect("appended");
    log.append(&SessionEvent::TurnStart { turn: 1 })
        .expect("appended");
    log.append(&SessionEvent::assistant_text("msg-2", "partial", "test"))
        .expect("appended");
    let before = std::fs::read(dir.join("s1.jsonl.zst")).expect("reads the log");

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the cut-off session");

    assert!(value.interrupted, "a start with no end is a cut-off turn");
    assert_eq!(value.events, 3);

    let after = std::fs::read(dir.join("s1.jsonl.zst")).expect("reads the log");
    assert_eq!(
        before, after,
        "reporting a cut-off turn must not rewrite the log"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_completed_turn_is_not_reported_as_interrupted() {
    let dir = scratch("closed");
    let log = store(&dir, "s1");
    log.touch().expect("created");
    log.append(&SessionEvent::TurnStart { turn: 1 })
        .expect("appended");
    log.append(&SessionEvent::TurnEnd {
        turn: 1,
        reason: girder_core::TurnEndReason::Completed,
    })
    .expect("appended");

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert!(!value.interrupted, "the turn boundary is closed");

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- live turns ---------------------------------------------------------------------------------

#[tokio::test]
async fn running_comes_from_the_live_turn_source() {
    // The log cannot answer this, so the source must be consulted rather than assumed: a hardcoded
    // `false` would report an executing session as idle while its output streamed.
    let dir = scratch("running");
    seed(&dir, "busy", 1);
    seed(&dir, "idle", 1);

    let turns: Arc<dyn LiveTurns> = Arc::new(Only(Arc::from("busy")));
    let mut registry = RemoteRegistry::new();
    register_session_state_method_with(&mut registry, &catalog(&dir), &projections(), &turns);

    let busy = state(&registry, json!({"sessionId": "busy"}))
        .await
        .expect("describes the session");
    let idle = state(&registry, json!({"sessionId": "idle"}))
        .await
        .expect("describes the session");

    assert!(busy.running, "the source reports `busy` as running");
    assert!(!idle.running, "the source reports `idle` as not running");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_default_source_reports_nothing_running() {
    // Documented behaviour of the three-argument constructor: a build with no live-agent table cannot
    // claim a turn is executing, and answering `false` is the honest limit rather than a guess.
    let dir = scratch("nolt");
    seed(&dir, "s1", 1);

    let value = state(
        &registry(&catalog(&dir), &projections()),
        json!({"sessionId": "s1"}),
    )
    .await
    .expect("describes the session");

    assert!(!value.running);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the wiring ---------------------------------------------------------------------------------

#[tokio::test]
async fn the_crate_re_exports_the_registration_function() {
    // The method is only reachable by a host if the crate root re-exports it. A module that compiles
    // here but was never exported would leave `session.state` unimplemented in every deployment while
    // these tests still passed, which is exactly the gap this test closes.
    let dir = scratch("export");
    seed(&dir, "s1", 2);

    let mut registry = RemoteRegistry::new();
    girder_core::register_session_state_method(&mut registry, &catalog(&dir), &projections());

    let value = state(&registry, json!({"sessionId": "s1"}))
        .await
        .expect("the re-exported registration answers");

    assert_eq!(value.events, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the wire shape -----------------------------------------------------------------------------

#[tokio::test]
async fn the_value_serialises_with_the_documented_field_names() {
    // Spelled out rather than round-tripped through `SessionStateValue`, so a rename of a struct field
    // breaks here — which is where a client's contract is checked.
    let dir = scratch("wire");
    seed(&dir, "s1", 1);

    let raw = registry(&catalog(&dir), &projections())
        .dispatch(NAMESPACE, METHOD, call(json!({"sessionId": "s1"})))
        .await
        .expect("describes the session");

    for field in [
        "sessionId",
        "events",
        "lastSeq",
        "title",
        "projections",
        "running",
        "interrupted",
    ] {
        assert!(
            raw.get(field).is_some(),
            "the response carries `{field}`, got {:?}",
            raw.as_object()
                .map(|object| object.keys().collect::<Vec<_>>())
        );
    }
    assert!(
        raw.get("session_id").is_none(),
        "no snake_case field leaked onto the wire"
    );

    // The exported value type must agree with the wire shape, since a host may build one directly.
    let value: SessionStateValue =
        serde_json::from_value(raw.clone()).expect("the exported type reads its own wire form");
    assert_eq!(value.events, 1);
    assert_eq!(value.session_id, "s1");
    assert_eq!(
        serde_json::to_value(&value).expect("re-serialises"),
        raw,
        "the exported type round-trips the documented shape"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_baselines_each_session_from_its_own_log() {
    let dir = scratch("control");
    seed(&dir, "s1", 1);
    let second = store(&dir, "s2");
    second.touch().expect("created");
    second
        .append(&SessionEvent::TurnStart { turn: 7 })
        .expect("appended");

    let registry = registry(&catalog(&dir), &projections());
    let request = call(json!({}));
    let handler = registry
        .stream_method(NAMESPACE, "control", &request)
        .expect("control is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/control",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let raw = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("baseline")
        .expect("stream")
        .expect("frame");

    assert_eq!(raw["type"], "baseline");
    let blocks = &raw["value"]["projections"];
    assert_eq!(blocks["s1"]["asOfSeq"], 1);
    assert_eq!(blocks["s1"]["values"]["turnBoundary"]["lastTurn"], 0);
    assert_eq!(blocks["s2"]["asOfSeq"], 1);
    assert_eq!(blocks["s2"]["values"]["turnBoundary"]["lastTurn"], 7);

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn observe_projections_reports_ready_then_the_changed_key() {
    let dir = scratch("observe-projections");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let projections = projections();
    let mut registry = RemoteRegistry::new();
    register_session_state_method(&mut registry, &catalog, &projections);

    let request = call(json!({
        "address": {"kind": "session", "sessionId": "s"},
    }));
    let handler = registry
        .stream_method("session", "observeProjections", &request)
        .expect("observeProjections is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeProjections",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let ready = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("ready")
        .expect("stream")
        .expect("frame");
    assert_eq!(ready["type"], "ready");

    store(&dir, "s")
        .append(&SessionEvent::TurnStart { turn: 7 })
        .expect("appended");
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("projection")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame["type"], "projection");
    assert_eq!(frame["seq"], 2);
    let changes = frame["changes"].as_array().expect("changes");
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0]["key"], "turnBoundary");
    assert_eq!(changes[0]["val"]["lastTurn"], 7);

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn observe_state_reports_the_passive_fields() {
    let dir = scratch("observe-state");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let projections = projections();
    let turns: Arc<dyn LiveTurns> = Arc::new(Only(Arc::from("s")));
    let mut registry = RemoteRegistry::new();
    register_session_state_method_with(&mut registry, &catalog, &projections, &turns);

    let request = call(json!({"sessionId": "s"}));
    let handler = registry
        .stream_method("session", "observeState", &request)
        .expect("observeState is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeState",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let state = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("state")
        .expect("stream")
        .expect("frame");
    assert_eq!(state["cursor"], 0);
    assert_eq!(state["active"], true);
    assert_eq!(state["running"], true);
    assert_eq!(state["queue"], json!([]));
    assert_eq!(state["pendingInput"], json!([]));

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn observe_state_reports_the_live_inbox() {
    let dir = scratch("observe-queue");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let turns: Arc<dyn LiveTurns> = Arc::new(Only(Arc::from("s")));
    let pending: Arc<dyn PendingInputs> = Arc::new(|_: &str| Vec::new());
    let agent = Arc::new(girder_core::Agent::new(girder_core::AgentSpec::root(
        girder_core::SessionId::new("s").expect("session id"),
        girder_core::AgentOptions::new("test-provider", "test-model"),
    )));
    agent
        .splice_inbox(&girder_core::Splice::append(
            girder_core::InboxTarget::NextTurn,
            vec![girder_core::ChatMessage::user(
                girder_core::MessageId::new("q1").expect("message id"),
                "later",
            )],
        ))
        .expect("queued");
    agent
        .splice_inbox(&girder_core::Splice::append(
            girder_core::InboxTarget::NextStep,
            vec![girder_core::ChatMessage::user(
                girder_core::MessageId::new("s1").expect("message id"),
                "now",
            )],
        ))
        .expect("steering");
    let held = Arc::clone(&agent);
    let queues: Arc<dyn girder_core::QueueAgentSource> =
        Arc::new(move |session_id: &str| (session_id == "s").then(|| Arc::clone(&held)));
    let mut registry = RemoteRegistry::new();
    register_session_state_method_observing(
        &mut registry,
        &catalog,
        &projections(),
        &turns,
        &pending,
        &queues,
    );

    let request = call(json!({"sessionId": "s"}));
    let handler = registry
        .stream_method("session", "observeState", &request)
        .expect("observeState is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeState",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let state = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("state")
        .expect("stream")
        .expect("frame");
    assert_eq!(state["queue"][0]["id"], "q1");
    assert_eq!(state["queue"][0]["placement"], "queued");
    assert_eq!(state["queue"][0]["content"][0]["text"], "later");
    assert_eq!(state["queue"][1]["id"], "s1");
    assert_eq!(state["queue"][1]["placement"], "steering");
    assert_eq!(state["queue"][1]["content"][0]["text"], "now");

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_follows_the_baseline_with_a_projection_diff() {
    let dir = scratch("control-diff");
    seed(&dir, "s1", 1);
    let registry = registry(&catalog(&dir), &projections());
    let request = call(json!({}));
    let handler = registry
        .stream_method(NAMESPACE, "control", &request)
        .expect("control is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/control",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let baseline = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("baseline")
        .expect("stream")
        .expect("frame");
    assert_eq!(baseline["type"], "baseline");

    let session = store(&dir, "s1");
    session
        .append(&SessionEvent::TurnStart { turn: 4 })
        .expect("appended");
    session
        .append(&SessionEvent::TurnStart { turn: 9 })
        .expect("appended");
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("projection")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame["type"], "projection");
    assert_eq!(frame["sessionId"], "s1");
    assert_eq!(frame["seq"], 2);
    let changes = frame["changes"].as_array().expect("changes");
    assert!(
        changes
            .iter()
            .any(|change| change["key"] == "turnBoundary" && change["val"]["lastTurn"] == 4),
        "{frame}"
    );
    let next = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("second projection")
        .expect("stream")
        .expect("frame");
    assert_eq!(next["seq"], 3);
    assert!(
        next["changes"].as_array().is_some_and(|changes| {
            changes
                .iter()
                .any(|change| change["key"] == "turnBoundary" && change["val"]["lastTurn"] == 9)
        }),
        "{next}"
    );

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_publishes_a_live_goal_above_the_log_sequence() {
    let dir = scratch("control-goal");
    let session_id = "goal-control-session";
    seed(&dir, session_id, 1);
    girder_core::goal::projection::forget(session_id);
    let registry = registry(&catalog(&dir), &projections());
    let request = call(json!({}));
    let handler = registry
        .stream_method(NAMESPACE, "control", &request)
        .expect("control is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/control",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let baseline = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("baseline")
        .expect("stream")
        .expect("frame");
    assert_eq!(baseline["type"], "baseline");
    let as_of = baseline["value"]["projections"][session_id]["asOfSeq"]
        .as_u64()
        .expect("asOfSeq");
    assert!(
        baseline["value"]["projections"][session_id]["values"]
            .get("goal")
            .is_none()
    );

    girder_core::goal::projection::remember(
        session_id,
        girder_core::Goal {
            id: girder_core::GoalId::new("goal-1").expect("id"),
            revision: 1,
            objective: "ship the dock".to_owned(),
            phase: girder_core::Phase::Active,
            blocked_reason: None,
            max_rounds: 25,
            rounds_started: 0,
            created_at: 10,
        },
        girder_core::Activation::Armed,
        11,
    );
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("goal")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame["type"], "projection");
    assert_eq!(frame["sessionId"], session_id);
    assert_eq!(frame["seq"], as_of + 1);
    assert_eq!(frame["changes"][0]["key"], "goal");
    assert_eq!(
        frame["changes"][0]["val"]["goal"]["objective"],
        "ship the dock"
    );
    assert_eq!(frame["changes"][0]["val"]["goal"]["phase"], "active");
    assert_eq!(frame["changes"][0]["val"]["goal"]["maxGoalRounds"], 25);
    assert_eq!(frame["changes"][0]["val"]["updatedAt"], 11);

    girder_core::goal::projection::forget(session_id);
    let cleared = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("cleared")
        .expect("stream")
        .expect("frame");
    assert_eq!(cleared["seq"], as_of + 2);
    assert!(cleared["changes"][0]["val"].is_null());

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_publishes_a_steered_reply_on_the_inbox_key() {
    let dir = scratch("control-inbox");
    let session_id = "inbox-control-session";
    seed(&dir, session_id, 1);
    let agent = Arc::new(girder_core::Agent::new(girder_core::AgentSpec::root(
        girder_core::SessionId::new(session_id).expect("session"),
        girder_core::AgentOptions::new("test", "test"),
    )));
    let held = Arc::clone(&agent);
    let queues: Arc<dyn girder_core::QueueAgentSource> =
        Arc::new(move |id: &str| (id == "inbox-control-session").then(|| Arc::clone(&held)));
    let turns: Arc<dyn LiveTurns> = Arc::new(|_: &str| false);
    let pending: Arc<dyn PendingInputs> = Arc::new(|_: &str| Vec::new());
    let mut registry = RemoteRegistry::new();
    let sessions = catalog(&dir);
    let folded = projections();
    register_session_state_method_observing(
        &mut registry,
        &sessions,
        &folded,
        &turns,
        &pending,
        &queues,
    );
    let request = call(json!({}));
    let handler = registry
        .stream_method(NAMESPACE, "control", &request)
        .expect("control is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/control",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let baseline = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("baseline")
        .expect("stream")
        .expect("frame");
    assert_eq!(baseline["type"], "baseline");
    let as_of = baseline["value"]["projections"][session_id]["asOfSeq"]
        .as_u64()
        .expect("asOfSeq");
    assert_eq!(
        baseline["value"]["projections"][session_id]["values"]["inbox"]["next-step"]
            .as_array()
            .expect("next-step")
            .len(),
        0
    );

    let id = girder_core::MessageId::new("reply-late").expect("id");
    agent.steer(girder_core::ChatMessage::new(
        id,
        girder_core::ChatRole::User,
        girder_core::MessageSource::UserQuestionReply {
            call_id: "late-call".to_owned(),
            outcome: "answered".to_owned(),
        },
        vec![girder_core::ContentBlock::Text {
            text: "answered".to_owned(),
        }],
    ));
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("inbox")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame["type"], "projection");
    assert_eq!(frame["sessionId"], session_id);
    assert_eq!(frame["seq"], as_of + 1);
    assert_eq!(frame["changes"][0]["key"], "inbox");
    assert_eq!(
        frame["changes"][0]["val"]["next-step"][0]["source"]["kind"],
        "user-question-reply"
    );
    assert_eq!(
        frame["changes"][0]["val"]["next-step"][0]["source"]["callId"],
        "late-call"
    );

    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn control_publishes_a_selected_preset_above_the_log_sequence() {
    let dir = scratch("control-preset");
    let session_id = "preset-control-session";
    seed(&dir, session_id, 1);
    girder_core::preset::agent_presets::forget(session_id);
    let registry = registry(&catalog(&dir), &projections());
    let request = call(json!({}));
    let handler = registry
        .stream_method(NAMESPACE, "control", &request)
        .expect("control is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/control",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let baseline = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("baseline")
        .expect("stream")
        .expect("frame");
    assert_eq!(baseline["type"], "baseline");
    let as_of = baseline["value"]["projections"][session_id]["asOfSeq"]
        .as_u64()
        .expect("asOfSeq");

    girder_core::preset::agent_presets::remember(session_id, "reviewer");
    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("preset")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame["type"], "projection");
    assert_eq!(frame["sessionId"], session_id);
    assert_eq!(frame["seq"], as_of + 1);
    assert_eq!(frame["changes"][0]["key"], "agentPreset");
    assert_eq!(frame["changes"][0]["val"], "reviewer");

    girder_core::preset::agent_presets::forget(session_id);
    cancel.cancel();
    let _ = running.await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wait_returns_idle_with_the_newest_assistant_message() {
    let dir = scratch("wait-idle");
    let session = store(&dir, "s");
    session.touch().expect("created");
    session
        .append(&SessionEvent::user_text("u1", "hello"))
        .expect("user");
    session
        .append(&SessionEvent::assistant_text("a1", "first", "deepseek"))
        .expect("first");
    session
        .append(&SessionEvent::assistant_text("a2", "second", "deepseek"))
        .expect("second");
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let turns: Arc<dyn LiveTurns> = Arc::new(NoTurns);
    let mut registry = RemoteRegistry::new();
    register_session_state_method_with(&mut registry, &catalog, &projections(), &turns);

    let value = registry
        .dispatch(
            NAMESPACE,
            "wait",
            call(json!({
                "sessionId": "s",
                "timeoutMs": 1_000,
                "maxMessages": 1,
            })),
        )
        .await
        .expect("idle");
    assert_eq!(value["reason"], "idle");
    assert_eq!(value["state"]["cursor"], 2);
    assert_eq!(value["state"]["running"], false);
    assert_eq!(value["state"]["queue"], Value::Null);
    assert_eq!(value["output"]["truncated"], true);
    let records = value["output"]["records"].as_array().expect("records");
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["event"]["seq"], 2);
    assert_eq!(records[0]["event"]["type"], "assistant/message");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wait_times_out_while_a_turn_is_running() {
    let dir = scratch("wait-running");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let turns: Arc<dyn LiveTurns> = Arc::new(Only(Arc::from("s")));
    let mut registry = RemoteRegistry::new();
    register_session_state_method_with(&mut registry, &catalog, &projections(), &turns);

    let started = std::time::Instant::now();
    let value = registry
        .dispatch(
            NAMESPACE,
            "wait",
            call(json!({ "sessionId": "s", "timeoutMs": 120 })),
        )
        .await
        .expect("timeout");
    assert!(
        started.elapsed() >= Duration::from_millis(100),
        "wait returned early"
    );
    assert_eq!(value["reason"], "timeout");
    assert_eq!(value["state"]["running"], true);
    assert_eq!(value["output"]["records"], json!([]));

    let refused = registry
        .dispatch(
            NAMESPACE,
            "wait",
            call(json!({ "sessionId": "s", "afterSeq": -2, "timeoutMs": 50 })),
        )
        .await
        .expect_err("afterSeq");
    assert!(refused.to_string().contains("afterSeq"), "{refused}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wait_stops_when_a_question_is_still_open() {
    let dir = scratch("wait-question");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(TitledCatalog { root: dir.clone() });
    let turns: Arc<dyn LiveTurns> = Arc::new(Only(Arc::from("s")));
    let pending: Arc<dyn PendingInputs> = Arc::new(|session_id: &str| {
        if session_id == "s" {
            vec!["question".to_owned()]
        } else {
            Vec::new()
        }
    });
    let mut registry = RemoteRegistry::new();
    let queues: Arc<dyn girder_core::QueueAgentSource> = Arc::new(|_: &str| None);
    register_session_state_method_observing(
        &mut registry,
        &catalog,
        &projections(),
        &turns,
        &pending,
        &queues,
    );

    let value = registry
        .dispatch(
            NAMESPACE,
            "wait",
            call(json!({ "sessionId": "s", "timeoutMs": 5_000 })),
        )
        .await
        .expect("input required");
    assert_eq!(value["reason"], "input-required");
    assert_eq!(value["state"]["running"], true);
    assert_eq!(value["state"]["pendingInput"], json!(["question"]));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn observe_state_waits_for_a_live_turn_signal() {
    let dir = scratch("observe-wake");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(girder_core::DirectoryCatalog::new(&dir));
    if catalog.changes().is_none() {
        drop(catalog);
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let running_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wake = Arc::new(tokio::sync::Notify::new());
    let turns: Arc<dyn LiveTurns> = Arc::new(SignaledTurns {
        running: Arc::clone(&running_flag),
        wake: Arc::clone(&wake),
    });
    let pending: Arc<dyn PendingInputs> = Arc::new(SignaledPending {
        wake: Arc::clone(&wake),
    });
    let queues: Arc<dyn girder_core::QueueAgentSource> = Arc::new(SignaledQueues {
        wake: Arc::clone(&wake),
    });
    let mut registry = RemoteRegistry::new();
    register_session_state_method_observing(
        &mut registry,
        &catalog,
        &projections(),
        &turns,
        &pending,
        &queues,
    );
    let request = call(json!({"sessionId": "s"}));
    let handler = registry
        .stream_method("session", "observeState", &request)
        .expect("observeState is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        request,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "session/observeState",
        )),
        cancel.clone(),
    );
    let task = tokio::spawn(async move {
        handler(open).await;
    });
    let first = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("first state")
        .expect("stream")
        .expect("frame");
    assert_eq!(first["running"], false);

    tokio::time::sleep(Duration::from_millis(80)).await;
    running_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    let quiet = tokio::time::timeout(Duration::from_millis(120), frames.recv()).await;
    assert!(quiet.is_err(), "a live change arrived without a signal");

    wake.notify_waiters();
    let next = tokio::time::timeout(Duration::from_millis(500), frames.recv())
        .await
        .expect("signaled state")
        .expect("stream")
        .expect("frame");
    assert_eq!(next["running"], true);

    cancel.cancel();
    let _ = task.await;
    drop(catalog);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn wait_returns_when_the_live_turn_signal_fires() {
    let dir = scratch("wait-wake");
    seed(&dir, "s", 1);
    let catalog: Arc<dyn SessionCatalog> = Arc::new(girder_core::DirectoryCatalog::new(&dir));
    if catalog.changes().is_none() {
        drop(catalog);
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let running_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let wake = Arc::new(tokio::sync::Notify::new());
    let turns: Arc<dyn LiveTurns> = Arc::new(SignaledTurns {
        running: Arc::clone(&running_flag),
        wake: Arc::clone(&wake),
    });
    let pending: Arc<dyn PendingInputs> = Arc::new(SignaledPending {
        wake: Arc::clone(&wake),
    });
    let queues: Arc<dyn girder_core::QueueAgentSource> = Arc::new(SignaledQueues {
        wake: Arc::clone(&wake),
    });
    let mut registry = RemoteRegistry::new();
    register_session_state_method_observing(
        &mut registry,
        &catalog,
        &projections(),
        &turns,
        &pending,
        &queues,
    );
    let call = call(json!({ "sessionId": "s", "timeoutMs": 5_000 }));
    let waiting = tokio::spawn(async move { registry.dispatch(NAMESPACE, "wait", call).await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !waiting.is_finished(),
        "wait returned while the turn was still running"
    );
    running_flag.store(false, std::sync::atomic::Ordering::SeqCst);
    wake.notify_waiters();
    let value = tokio::time::timeout(Duration::from_millis(500), waiting)
        .await
        .expect("wait woke")
        .expect("task")
        .expect("idle");
    assert_eq!(value["reason"], "idle");
    assert_eq!(value["state"]["running"], false);
    drop(catalog);
    let _ = std::fs::remove_dir_all(&dir);
}

struct SignaledTurns {
    running: Arc<std::sync::atomic::AtomicBool>,
    wake: Arc<tokio::sync::Notify>,
}

impl LiveTurns for SignaledTurns {
    fn is_running(&self, _session_id: &str) -> bool {
        self.running.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn changes(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.wake))
    }
}

struct SignaledPending {
    wake: Arc<tokio::sync::Notify>,
}

impl PendingInputs for SignaledPending {
    fn kinds(&self, _session_id: &str) -> Vec<String> {
        Vec::new()
    }

    fn changes(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.wake))
    }
}

struct SignaledQueues {
    wake: Arc<tokio::sync::Notify>,
}

impl girder_core::QueueAgentSource for SignaledQueues {
    fn agent(&self, _session_id: &str) -> Option<Arc<girder_core::Agent>> {
        None
    }

    fn changes(&self) -> Option<Arc<tokio::sync::Notify>> {
        Some(Arc::clone(&self.wake))
    }
}

struct NoTurns;

impl LiveTurns for NoTurns {
    fn is_running(&self, _session_id: &str) -> bool {
        false
    }
}

// Path aliases so a file compiled with #[path] still resolves crate::<domain>::<module>.
mod session {
    pub use super::session_state_rpc as state_rpc;
}
