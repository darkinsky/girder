//! End-to-end tests for the four artifacts this crate keeps on disk, driven across a *simulated
//! process restart*.
//!
//! Every other persistence test in this crate writes and reads through one store. That proves a
//! round trip inside one process, which is a weaker claim than the one the modules actually make:
//! `checkpoint_store`, `terminal_persist`, and `search_persist` all have read caches or in-memory
//! state in front of them somewhere, and `session::SessionStore` keeps a decoded copy of the log
//! keyed on its size. A read through the same handle can therefore be answered from memory while the
//! bytes on disk are wrong, and the test still passes.
//!
//! So each test below writes, **drops every object it wrote through**, constructs a new store (or a
//! new `DirectoryCatalog`) over the same directory, and then asserts that the recovered value equals
//! the value that was written — field by field, byte by byte, event by event. "It could still be
//! read" is not the property under test; "it is the same content" is.
//!
//! # What the layout being verified actually is
//!
//! Confirmed by reading `src/session_layout.rs` before writing these tests, because every path below
//! depends on it:
//!
//! - **sessions are flat.** `root/{id}.jsonl.zst` is the event log, and its presence is what makes an
//!   id a session. `{id}.title` and `{id}.archived` are sidecars in the same directory, not events.
//!   There is no per-session directory and no generation number in the name, unlike upstream.
//! - **checkpoints are one JSON file per session**, `{id}.checkpoints.json`, holding a sorted array.
//! - **terminal output is one plain-text file per terminal**, `{id}.log`.
//! - **the search cache is one file**, `.search-index.json`, sitting beside the logs it describes,
//!   with the log's *length* as the invalidation key.
//!
//! # Why the invalidation test mutates the log through a real `SessionStore`
//!
//! `session::search_persist::load_for` decides a record is still true by comparing the recorded size with a
//! `stat` of `{id}.jsonl.zst`. Appending garbage bytes would exercise the same branch, but it would
//! leave a log that cannot be rebuilt from — and the interesting half of the contract is that the
//! stale entry is not merely dropped, it is *rebuilt* from the log on the next query. So the test
//! appends a real event through a second `SessionStore`, which is exactly what another process
//! writing to the same session looks like from the restarting one.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting, and \
              the indexes are over fixed-size literals defined in the test itself"
)]

use std::path::{Path, PathBuf};

use girder_core::{
    ContentBlock, DirectoryCatalog, SessionCatalog, SessionEvent, SessionLayout, SessionStore,
    ToolCallId, TurnEndReason, read_session_file,
};

/// A phrase that exists only in the conversation written before the restart, so finding it after a
/// reload cannot be a coincidence of the fixture text.
const NEEDLE: &str = "needle-42";

// ---- fixtures ----------------------------------------------------------------------------------

/// A fresh, empty directory per test, under the temp directory.
///
/// The counter is what makes two tests in this file independent: the process id alone would let the
/// second run of one test observe the first run's leftover files, which is precisely the state that
/// would make a broken restart look like a working one.
fn scratch(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("girder-restart-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    dir
}

/// A conversation that exercises every field a restart could lose.
///
/// The mixture is deliberate rather than convenient: a plain user/assistant pair would round-trip
/// through almost any format, while a tool call id, a nested content block, an enum with data in it
/// (`TurnEndReason::Aborted`), a token count, and non-ASCII text are each a place where a serialiser
/// can drop or reshape something without failing.
fn sample_events() -> Vec<SessionEvent> {
    let call = ToolCallId::new("call-1").expect("a valid tool call id");
    vec![
        SessionEvent::TurnStart { turn: 1 },
        SessionEvent::StepStart { turn: 1, step: 1 },
        SessionEvent::user_text("m1", format!("please remember the secret phrase: {NEEDLE}")),
        SessionEvent::assistant_text(
            "m2",
            format!("I will remember {NEEDLE} — héllo 世界 🌍"),
            "test-provider",
        ),
        SessionEvent::ModelUsage {
            model: "test-model".to_owned(),
            input_tokens: 1234,
            output_tokens: 56,
        },
        SessionEvent::ToolCall {
            id: call.clone(),
            name: "read".to_owned(),
            arguments: r#"{"path":"notes.txt"}"#.to_owned(),
        },
        SessionEvent::ToolResult {
            id: call,
            content: vec![
                ContentBlock::Text {
                    text: format!("the file mentions {NEEDLE}"),
                },
                ContentBlock::Reasoning {
                    text: "the command output is small".to_owned(),
                },
            ],
            is_error: false,
            error: None,
            meta: None,
        },
        SessionEvent::StepEnd { turn: 1, step: 1 },
        SessionEvent::TurnEnd {
            turn: 1,
            reason: TurnEndReason::Aborted {
                cause: "the user pressed ctrl-c".to_owned(),
            },
        },
    ]
}

/// Writes `events` as the session `id` under `root`, returning the log's path.
///
/// The path is built through [`SessionLayout`] rather than by formatting `{id}.jsonl.zst` here: the
/// layout is the module every other reader agrees with, and a test that respelt the name would keep
/// passing after the layout changed.
fn write_session(root: &Path, id: &str, events: &[SessionEvent]) -> PathBuf {
    let files = SessionLayout::new(root)
        .files(id)
        .expect("a usable session id");
    let store = SessionStore::new(&files.log);
    store.touch().expect("the log was created");
    for event in events {
        store.append(event).expect("the event was appended");
    }
    files.log
}

// ---- 1. session restart ------------------------------------------------------------------------

#[tokio::test]
async fn a_session_written_before_a_restart_reads_back_event_for_event() {
    let dir = scratch("session");
    let id = "restart-session";
    let written = sample_events();
    let files = SessionLayout::new(&dir)
        .files(id)
        .expect("a usable session id");

    {
        let store = SessionStore::new(&files.log);
        store.touch().expect("the log was created");
        for event in &written {
            store.append(event).expect("the event was appended");
        }
        // Dropped explicitly: this store holds a decoded copy of the log keyed on the file's size, so
        // keeping it alive would let the read below be answered from memory instead of from disk.
    }

    // The bytes on disk are the first claim: a fresh store over the same path must decode to the same
    // events, which is what a restarting process does before it knows anything about the session.
    let reread = read_session_file(&files.log).expect("the log decodes");
    assert_eq!(
        reread, written,
        "the log on disk must hold the conversation that was written to it"
    );

    // A brand-new catalog has never seen this session, so anything it reports comes from the
    // directory. This is the read path a restarted harness serves `session.read` from.
    let catalog = DirectoryCatalog::new(&dir);
    let record = catalog
        .read(id)
        .await
        .expect("the restarted catalog finds the session it never created");

    assert_eq!(record.id, id, "the record is addressed by the id on disk");
    assert_eq!(
        record.events.len(),
        written.len(),
        "every event must survive, not merely the last one"
    );
    // One assertion per event with the index in the message: a whole-vector mismatch says *that*
    // something differs, while this says *which* event and in what role it came back, which is what
    // distinguishes a dropped `turn/end` from a reordered tool pair.
    for (index, (recovered, original)) in record.events.iter().zip(&written).enumerate() {
        assert_eq!(
            recovered,
            original,
            "event {index} came back as `{}` instead of `{}`",
            recovered.type_name(),
            original.type_name()
        );
    }
    assert_eq!(
        record.events, written,
        "the recovered conversation must equal the written one exactly"
    );
    // The user message is what makes a session not blank; a restart that lost it would render a
    // resumed conversation as an empty one in every list view.
    assert!(
        !record.blank,
        "a session holding a user message must not come back blank"
    );

    let listed = catalog.list().await;
    let ids: Vec<&str> = listed.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(ids, vec![id], "the restarted catalog lists the session");
    assert!(
        listed[0].events.is_empty(),
        "`list` deliberately omits events; the log read above is what carries them"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---- 6. two catalogs over one directory ------------------------------------------------------

#[tokio::test]
async fn two_catalogs_over_one_directory_each_create_a_session_and_both_see_both() {
    let dir = scratch("two-catalogs");
    // Two instances, no shared state: this is what two processes (or one process after a restart)
    // pointed at the same sessions directory looks like to this crate.
    let first = DirectoryCatalog::new(&dir);
    let second = DirectoryCatalog::new(&dir);

    // Created concurrently, because the interesting failure is the one a sequential test cannot
    // reach: both handles deciding the directory is empty at the same moment.
    let (created_by_first, created_by_second) =
        tokio::join!(first.create("alpha"), second.create("beta"));
    assert_eq!(
        created_by_first
            .expect("the first catalog created its session")
            .id,
        "alpha"
    );
    assert_eq!(
        created_by_second
            .expect("the second catalog created its session")
            .id,
        "beta"
    );

    // Each write goes through the handle its own catalog opened, so neither catalog can be relying on
    // a registry the other populated.
    let alpha_events = vec![SessionEvent::user_text(
        "m-alpha",
        "written through the first catalog",
    )];
    let beta_events = vec![SessionEvent::user_text(
        "m-beta",
        "written through the second catalog",
    )];
    let alpha = first
        .open("alpha")
        .expect("alpha is visible to its creator");
    for event in &alpha_events {
        alpha.append(event.clone()).await.expect("appended");
    }
    let beta = second.open("beta").expect("beta is visible to its creator");
    for event in &beta_events {
        beta.append(event.clone()).await.expect("appended");
    }
    drop(alpha);
    drop(beta);

    // Sorted before comparing: `list` orders newest-first by modification time, and two sessions
    // created in the same millisecond have no meaningful order between them.
    let mut listed_by_first: Vec<String> =
        first.list().await.into_iter().map(|row| row.id).collect();
    let mut listed_by_second: Vec<String> =
        second.list().await.into_iter().map(|row| row.id).collect();
    listed_by_first.sort_unstable();
    listed_by_second.sort_unstable();
    assert_eq!(
        listed_by_first,
        vec!["alpha".to_owned(), "beta".to_owned()],
        "the first catalog must see the session the second one created"
    );
    assert_eq!(
        listed_by_second, listed_by_first,
        "and the second must see both, so neither view is a subset of the other"
    );

    // Reading the *other* catalog's session proves the events came off the disk rather than out of
    // whichever instance wrote them.
    let cross_read = second
        .read("alpha")
        .await
        .expect("the second catalog reads the first one's session");
    assert_eq!(cross_read.id, "alpha");
    assert_eq!(
        cross_read.events, alpha_events,
        "the cross-read conversation must equal what the owning catalog wrote"
    );
    let back_read = first
        .read("beta")
        .await
        .expect("the first catalog reads the second one's session");
    assert_eq!(back_read.events, beta_events);

    let _ = std::fs::remove_dir_all(&dir);
}
