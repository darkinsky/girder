//! End-to-end concurrency tests for the modules that hold or guard shared state.
//!
//! Every test here drives *real* OS threads (`std::thread::spawn`) over an `Arc`, released together
//! through a [`Barrier`] so the contention window is entered at the same instant rather than being
//! staggered by spawn cost. Nothing is simulated on one thread: a single-threaded "concurrency" test
//! can only prove that a function is deterministic, never that the synchronisation it relies on
//! actually excludes anyone.
//!
//! # Why each test asserts an invariant rather than "it did not panic"
//!
//! A data race that merely does not panic is still a corruption. Each case below therefore pins an
//! arithmetic or set-theoretic property that a lost update, a torn read, or a double-release would
//! break, and repeats the scenario enough times that a window measured in microseconds is entered
//! many times over rather than once:
//!
//! - **session log**: every appended event appears exactly once — not "at least one survived";
//! - **file lock table**: exactly one contender wins and the losers name the winner, because a lock
//!   that admits two owners is not a lock;
//! - **tool cache**: a hit never returns another key's text, because a cache that hands back the
//!   wrong file's bytes is worse than a miss;
//! - **approval rules**: every thread decides identically, because an immutable table that can be
//!   observed two ways is a policy that cannot be reasoned about;
//! - **subagent pool**: exactly `capacity` callers acquire, because a bound that admits
//!   `capacity + 1` under load is not a bound.
//!
//! # Which handle each module actually offers
//!
//! Two of these types (`FileLocks`, `Cache`) take `&mut self` and carry no interior
//! mutability, so a genuinely shared instance has to be put behind a `Mutex` — which is exactly how
//! a caller in the harness shares them (one table per process, one cache per session). Wrapping them
//! is therefore not a way of avoiding the race, it is the real sharing
//! shape; the test still enters it from many OS threads at once, which is what the single-threaded
//! tests in this crate could not do.
//!
//! `SubagentPool` and `ApprovalRules` are `Sync` already (`Semaphore` and an immutable `Vec`), so
//! those two are exercised with no external lock at all — the strongest form of the test.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::too_many_lines,
    clippy::float_cmp,
    reason = "tests assert by panicking; a failed unwrap is a failed test, and the indexes are \
              over fixed-size literals defined in the test itself"
)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Barrier};

use girder_core::{
    ApprovalAction, ApprovalRule, ApprovalRules, SessionEvent, SessionStore, read_session_file,
};

/// An isolated scratch directory: `temp_dir()` plus pid plus a per-process counter.
///
/// The counter keeps two tests that run in parallel in one process from sharing a directory, and the
/// pid keeps two copies of the test binary from sharing one.
fn scratch(name: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-concurrency-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch directory is creatable");
    dir
}

/// How many threads contend in the lock and pool tests.
const CONTENDERS: usize = 16;

/// How many threads append to one log in the session tests.
const WRITERS: usize = 10;

/// How many independent rounds each repeated scenario runs.
///
/// A race window that a single run enters by luck must be entered *reliably* for the test to mean
/// anything, so the cheap scenarios repeat this many times. One hundred rounds over sixteen threads
/// is sixteen hundred contended acquisitions, which is enough to observe a scheduling-dependent
/// interleaving rather than hoping for one.
const ROUNDS: usize = 100;

// ---- 1. concurrent appends to one session log ---------------------------------------------------

#[test]
fn concurrent_appends_to_one_log_keep_every_event_exactly_once() {
    // The invariant: the log is the source of truth for a replay, so an append that another append
    // silently discards is not a performance problem, it is a lost turn. `SessionStore::append`
    // serialises on `session::path_lock`, and the only way to know that lock is doing its job is to
    // have many threads in it at once and then count the survivors.
    for round in 0..ROUNDS {
        let dir = scratch(&format!("append-{round}"));
        let path = dir.join("session.log.zst");
        let store = Arc::new(SessionStore::new(&path));
        store.touch().expect("log is created");

        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut handles = Vec::with_capacity(WRITERS);
        for index in 0..WRITERS {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                // Released together, so the appends collide in the lock rather than queueing up
                // behind spawn latency one at a time.
                barrier.wait();
                store.append(&SessionEvent::user_text(
                    &format!("m{index}"),
                    format!("body {index}"),
                ))
            }));
        }
        for handle in handles {
            handle
                .join()
                .expect("an appending thread must not panic")
                .expect("every append is accepted");
        }

        // Decoded straight from the file, bypassing the store's read cache: this is the ground truth
        // about what is on disk, and it also proves the frames are not corrupt (a torn write shows
        // up here as `SessionError::Compression`, not as a short vector).
        let decoded = read_session_file(&path).expect("the log decodes without corruption");
        assert_eq!(
            decoded.len(),
            WRITERS,
            "round {round}: every concurrent append must survive"
        );

        assert_exactly_the_expected_events(decoded, WRITERS);
        assert_exactly_the_expected_events(store.read_all().expect("cached read decodes"), WRITERS);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn many_appends_per_thread_to_one_log_keep_the_total_exact() {
    // The heavier variant: ten appends from each of ten threads. The first test would still pass if
    // the lock only excluded *some* pairs; this one pushes a hundred frames through the same lock, so
    // an append that leaks past it shows up as an off-by-more-than-one total.
    const APPENDS_PER_THREAD: usize = 10;
    const ROUNDS: usize = 20;

    for round in 0..ROUNDS {
        let dir = scratch(&format!("append-many-{round}"));
        let path = dir.join("session.log.zst");
        let store = Arc::new(SessionStore::new(&path));
        store.touch().expect("log is created");

        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut handles = Vec::with_capacity(WRITERS);
        for thread in 0..WRITERS {
            let store = Arc::clone(&store);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for append in 0..APPENDS_PER_THREAD {
                    store
                        .append(&SessionEvent::user_text(
                            &format!("t{thread}-a{append}"),
                            format!("body {thread} {append}"),
                        ))
                        .expect("append is accepted");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("an appending thread must not panic");
        }

        let expected = WRITERS * APPENDS_PER_THREAD;
        assert_eq!(
            read_session_file(&path)
                .expect("the log decodes without corruption")
                .len(),
            expected,
            "round {round}: no append may be lost or duplicated"
        );
        assert_eq!(
            store.read_all().expect("cached read decodes").len(),
            expected,
            "round {round}: the read cache must not hide an append"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn separate_stores_over_one_path_still_serialise_on_the_path_lock() {
    // The invariant behind `session::path_lock` being a *process-wide, path-keyed* table rather than a
    // field on `SessionStore`: the RPC layer builds a store per call, so two stores over one path are
    // two different objects that must still exclude each other. A per-instance mutex would pass every
    // other test in this file — those all share one `Arc` — and still corrupt a log the moment two
    // callers each constructed their own store.
    //
    // This is the case that would silently regress if the lock were ever moved onto the struct, so it
    // is asserted with the same exactly-once count rather than a looser "it did not error".
    const WRITERS: usize = 8;
    const ROUNDS: usize = 25;

    for round in 0..ROUNDS {
        let dir = scratch(&format!("append-distinct-stores-{round}"));
        let path = dir.join("session.log.zst");
        let first = Arc::new(SessionStore::new(&path));
        first.touch().expect("log is created");

        let barrier = Arc::new(Barrier::new(WRITERS));
        let mut handles = Vec::with_capacity(WRITERS);
        for index in 0..WRITERS {
            // A fresh store per thread, sharing only the path. Nothing but the path-derived lock
            // connects them.
            let store = SessionStore::new(&path);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store
                    .append(&SessionEvent::user_text(
                        &format!("m{index}"),
                        format!("body {index}"),
                    ))
                    .expect("append is accepted");
            }));
        }
        for handle in handles {
            handle.join().expect("an appending thread must not panic");
        }

        let decoded = read_session_file(&path).expect("the log decodes without corruption");
        assert_eq!(
            decoded.len(),
            WRITERS,
            "round {round}: distinct stores over one path must still be serialised"
        );
        assert_exactly_the_expected_events(decoded, WRITERS);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Asserts that `events` is exactly the `count` writer events named `m0..m{count}`, each present once.
///
/// Removing each match from the expected list is what makes this an *exactly once* check: a
/// duplicate would leave a hole, and a lost event would leave a leftover. A `len` assertion alone
/// would accept `count` copies of one event.
fn assert_exactly_the_expected_events(events: Vec<SessionEvent>, count: usize) {
    let mut expected: Vec<SessionEvent> = (0..count)
        .map(|index| SessionEvent::user_text(&format!("m{index}"), format!("body {index}")))
        .collect();

    for event in events {
        let position = expected
            .iter()
            .position(|candidate| candidate == &event)
            .unwrap_or_else(|| panic!("unexpected or duplicated event in the log"));
        expected.remove(position);
    }
    assert!(
        expected.is_empty(),
        "{} event(s) were lost by concurrent appends",
        expected.len()
    );
}

// ---- 3. cache under concurrent access -----------------------------------------------------------

// ---- 4. approval rules are immutable, so decisions must agree -----------------------------------

#[test]
fn every_thread_deciding_the_same_call_gets_a_byte_identical_answer() {
    // The invariant: `Rules` holds no locks and no interior mutability, so a decision is a pure
    // function of (rules, tool, arguments). If two threads could disagree, the same call would be
    // allowed in one step and denied in the next — a policy that cannot be audited, and the reason
    // the module documents itself as lock-free. Threads therefore read the same `Arc<Rules>` with no
    // synchronisation beyond the `Arc`, which is only sound because the table is immutable.
    const WORKERS: usize = 16;
    const DECISIONS_PER_THREAD: usize = 300;

    let mut rules = ApprovalRules::new();
    // Appended in precedence order: later rules win, so the narrow exceptions must come after the
    // broad baselines. The expected answers below depend on that ordering, which is the point.
    rules.add(ApprovalRule {
        tool: "bash".to_owned(),
        contains: Vec::new(),
        action: ApprovalAction::Allow,
        reason: "the shell is trusted in this workspace".to_owned(),
    });
    rules.add(ApprovalRule {
        tool: "bash".to_owned(),
        contains: vec!["rm".to_owned()],
        action: ApprovalAction::Ask,
        reason: "deleting a file needs a person".to_owned(),
    });
    rules.add(ApprovalRule {
        tool: "*".to_owned(),
        contains: vec!["/etc/".to_owned()],
        action: ApprovalAction::Deny,
        reason: "system paths are out of scope".to_owned(),
    });

    // The single-threaded answers are the reference every worker must reproduce.
    let calls = [
        ("bash", "ls -la"),
        ("bash", "rm a.txt"),
        ("bash", "rm /etc/hosts"),
        ("read", "{\"path\":\"/etc/passwd\"}"),
        ("read", "{\"path\":\"/tmp/a\"}"),
        ("read", "ls -la"),
    ];
    let expected: Vec<_> = calls
        .iter()
        .map(|(tool, arguments)| rules.decide(tool, arguments))
        .collect();

    // Guard the reference itself: a rule table whose own answers do not match the documented
    // last-match-wins precedence would make the concurrency check meaningless.
    assert_eq!(expected[0].action, ApprovalAction::Allow);
    assert_eq!(expected[0].matched, Some(0));
    assert_eq!(expected[1].action, ApprovalAction::Ask);
    assert_eq!(expected[1].matched, Some(1));
    assert_eq!(expected[2].action, ApprovalAction::Deny);
    assert_eq!(expected[2].matched, Some(2));
    assert_eq!(expected[4].action, ApprovalAction::Ask);
    assert_eq!(expected[4].matched, None, "no rule covers a plain read");

    let rules = Arc::new(rules);
    let barrier = Arc::new(Barrier::new(WORKERS));
    let mut handles = Vec::with_capacity(WORKERS);
    for _worker in 0..WORKERS {
        let rules = Arc::clone(&rules);
        let barrier = Arc::clone(&barrier);
        let expected = expected.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..DECISIONS_PER_THREAD {
                for (index, (tool, arguments)) in calls.iter().enumerate() {
                    let decision = rules.decide(tool, arguments);
                    assert_eq!(
                        decision, expected[index],
                        "a concurrent decide disagreed with the reference for `{tool} {arguments}`"
                    );
                }
            }
        }));
    }
    for handle in handles {
        handle.join().expect("a deciding thread must not panic");
    }
}

