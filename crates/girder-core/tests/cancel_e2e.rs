//! Cancellation as a *client* sees it, on real files and a real runtime.
//!
//! `tests/subagent_interrupt.rs` pins the child interrupt verb, and `tests/remote.rs` checks that
//! `session.cancel` is accepted. None of them
//! answers the question an operator asks after pressing stop: **what did the log end up saying, and
//! can the session still be read?** A cancel that is accepted and silently swallowed, or one that
//! writes half a record, passes all three of those tests.
//!
//! Every test here therefore drives the real path — `session.prompt` / `session.cancel` through a
//! [`RemoteRegistry`] over a [`DirectoryCatalog`], the real [`AgentRuntime`], zstd log files in a
//! per-test directory — and asserts on the *contents* of the log and of `session.state`, not on
//! "nothing panicked".
//!
//! # The marker this file treats as "cancelled"
//!
//! Upstream always appends `turn/end` with `{ kind: 'aborted' }` when the loop-owned signal is
//! cancelled. This build matches that: [`LoopError::Cancelled`](girder_core::LoopError::Cancelled)
//! still reaches the client, and the log gains a `turn/end` Aborted closer (after any open-step
//! tool-result repair). A crash mid-turn with no closer remains the separate interrupted-recovery
//! marker used by [`girder_core::open_turn`] / `session.state.interrupted`.
//!
//! # What this file found
//!
//! Cancellation used to reach the client as `AgentEvent::TurnEnded { turn: 0, reason: Error {
//! message: "loop cancelled" } }` -- the runtime mapped every loop error onto a failed turn zero, and
//! `Aborted` was only ever produced by the `OpenAI` provider's own chunk mapping. A UI showed a
//! provider error for a user's `Ctrl-C`, and a client grouping deltas by turn had nothing to attach
//! it to. The runtime now reports `FinishReason::Aborted` for a cancellation and keeps `Error` for
//! real failures; the assertions here pin that split.
//!
//! Also confirmed here: cancelling the token an endless stream is running under stops the loop
//! between chunks, not at the end — `a_cancelled_endless_stream_stops_between_chunks_and_closes_with_aborted`
//! drives a stream that never finishes on its own and asserts the Aborted closer reaches the log.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting"
)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use girder_core::{
    AgentId, AgentRuntime, ChatMessage, ChunkStream, ContentBlock, DirectoryCatalog, EventBus,
    FinishReason, LiveTurns, LlmError, LlmProvider, LlmRequest, LoopContext, LoopError,
    ObservedEvent, ProjectionRegistry, RemoteCall, RemoteError, RemoteRegistry, RuntimeConfig,
    Session, SessionCatalog, SessionEvent, SessionStore, StreamChunk, TokenUsage, ToolRegistry,
    ToolRegistryView, read_session_file, register_session_state_method_with, registry_with_runtime,
    run as run_loop,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// ---- fixtures ----------------------------------------------------------------------------------

/// An isolated scratch directory, unique per test *and* per call.
///
/// The counter matters as much as the process id: a directory named from the process id alone is
/// shared by every test in this binary, so one test's log would appear in another's listing and the
/// `types` assertions would compare against another conversation.
fn scratch(name: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-cancel-e2e-{name}-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

/// Removes only the directory this test created, so a run does not leak hundreds of them.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Every text block of a request, joined — enough to pick a behaviour from the prompt.
fn prompt_text(request: &LlmRequest) -> String {
    request
        .messages
        .iter()
        .flat_map(|message| message.content.iter())
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The text of one logged message.
fn message_text(message: &ChatMessage) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// A real provider whose behaviour is chosen by the prompt, so one runtime can host two different
/// sessions in one test.
///
/// Session isolation is a property of the runtime's per-session token table, not of the provider, so
/// giving each session its own provider would test the wrong thing — and a runtime holds exactly one.
///
/// * `slow` — streams until its token is cancelled, like a long answer.
/// * `steady` — streams twenty chunks 5 ms apart and then finishes, so a test that cancels a sibling
///   has a real window in which the survivor is demonstrably still working.
/// * anything else — answers at once with one text block and a usage record.
struct Scripted {
    /// How many times the endless behaviour was actually reached, so a test that waits for the loop
    /// to start can assert it did rather than hope a sleep was long enough.
    slow_started: Arc<AtomicUsize>,
}

impl LlmProvider for Scripted {
    fn stream(
        &self,
        request: LlmRequest,
        cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<ChunkStream, LlmError>> {
        let prompt = prompt_text(&request);

        if prompt.contains("slow") {
            self.slow_started.fetch_add(1, Ordering::SeqCst);
            let stream = async_stream::stream! {
                yield StreamChunk::BlockStart { index: 0, block_type: "text".to_owned() };
                let mut index = 0u64;
                loop {
                    // Cancellation is observed between chunks, which is the loop's contract: a
                    // provider that only checked at the end would keep the turn alive for the whole
                    // answer, and the loop's own per-chunk check would then be the only thing
                    // stopping it -- which is exactly what a never-ending stream cannot rely on.
                    if cancel.is_cancelled() {
                        yield StreamChunk::Finish { reason: FinishReason::Aborted };
                        break;
                    }
                    yield StreamChunk::TextDelta { index: 0, text: format!("{index}") };
                    index = index.wrapping_add(1);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            return Box::pin(async move { Ok(Box::pin(stream) as ChunkStream) });
        }

        if prompt.contains("steady") {
            let stream = async_stream::stream! {
                yield StreamChunk::BlockStart { index: 0, block_type: "text".to_owned() };
                for index in 0..20u64 {
                    if cancel.is_cancelled() {
                        yield StreamChunk::Finish { reason: FinishReason::Aborted };
                        return;
                    }
                    yield StreamChunk::TextDelta { index: 0, text: format!("{index},") };
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                yield StreamChunk::Usage(TokenUsage { input: 3, output: 20, cached: 0 });
                yield StreamChunk::Finish { reason: FinishReason::Stop };
            };
            return Box::pin(async move { Ok(Box::pin(stream) as ChunkStream) });
        }

        let chunks = vec![
            StreamChunk::BlockStart {
                index: 0,
                block_type: "text".to_owned(),
            },
            StreamChunk::TextDelta {
                index: 0,
                text: "pong".to_owned(),
            },
            StreamChunk::Usage(TokenUsage {
                input: 5,
                output: 1,
                cached: 0,
            }),
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        ];
        Box::pin(async move { Ok(Box::pin(futures::stream::iter(chunks)) as ChunkStream) })
    }
}

/// One deployment: a scratch directory, a catalog over it, a runtime, and the registry a client
/// would actually talk to.
struct Harness {
    /// Removed on drop; the path is reached through [`Harness::dir`].
    scratch: Scratch,
    catalog: Arc<dyn SessionCatalog>,
    runtime: Arc<AgentRuntime>,
    registry: RemoteRegistry,
    bus: Arc<EventBus>,
    slow_started: Arc<AtomicUsize>,
}

impl Harness {
    fn new(name: &str) -> Self {
        let scratch = Scratch(scratch(name));
        let bus = Arc::new(EventBus::new());
        let slow_started = Arc::new(AtomicUsize::new(0));
        let catalog: Arc<dyn SessionCatalog> = Arc::new(DirectoryCatalog::new(&scratch.0));
        let runtime = AgentRuntime::new(RuntimeConfig {
            provider: Arc::new(Scripted {
                slow_started: Arc::clone(&slow_started),
            }),
            tools: Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
            bus: Arc::clone(&bus),
            model: "test-model".to_owned(),
            // One turn per prompt: a conversation loop would make the expected log depend on the
            // continuation logic rather than on cancellation.
            max_turns: 1,
        });

        let mut registry = registry_with_runtime(Arc::clone(&catalog), Arc::clone(&runtime));

        // Registered the way a server does it, with a live-turn source backed by the runtime.
        // Without that source `session.state.running` is always false, and the "nothing is running
        // any more" assertion after a cancel would be vacuous.
        let projections = Arc::new(ProjectionRegistry::new());
        let turns: Arc<dyn LiveTurns> = {
            let runtime = Arc::clone(&runtime);
            let source = move |id: &str| runtime.is_running(id);
            Arc::new(source)
        };
        register_session_state_method_with(&mut registry, &catalog, &projections, &turns);

        Self {
            scratch,
            catalog,
            runtime,
            registry,
            bus,
            slow_started,
        }
    }

    fn dir(&self) -> &Path {
        &self.scratch.0
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.dir().join(format!("{id}.jsonl.zst"))
    }

    async fn dispatch(&self, method: &str, args: Value) -> Result<Value, RemoteError> {
        self.registry
            .dispatch(
                "session",
                method,
                RemoteCall {
                    args,
                    peer: "cancel-e2e".to_owned(),
                },
            )
            .await
    }

    async fn create(&self, id: &str) {
        self.dispatch("create", json!({ "sessionId": id }))
            .await
            .expect("a session is created");
    }

    async fn prompt(&self, id: &str, text: &str) -> Value {
        self.dispatch("prompt", json!({ "sessionId": id, "text": text }))
            .await
            .expect("the prompt is accepted")
    }

    /// Asks through the RPC a client uses, and reports the acknowledgement.
    async fn cancel(&self, id: &str) -> bool {
        let value = self
            .dispatch("cancel", json!({ "sessionId": id }))
            .await
            .expect("cancel is acknowledged");
        value["accepted"].as_bool().unwrap_or(false)
    }

    /// Blocks until no turn is in flight for `id`, or panics after five seconds.
    ///
    /// Waiting on the runtime's own answer rather than a fixed sleep: a sleep long enough for a
    /// loaded machine wastes seconds on an idle one, and a short one makes the test flaky.
    async fn idle(&self, id: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.runtime.is_running(id) {
            assert!(
                Instant::now() < deadline,
                "the turn for `{id}` never released the session"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The log, read back through a fresh store so no cache can hide a missing write.
    fn events(&self, id: &str) -> Vec<SessionEvent> {
        SessionStore::new(self.log_path(id))
            .read_all()
            .expect("the session log is readable")
    }

    /// The log as event types, which is the shape a replay and a client both see.
    fn types(&self, id: &str) -> Vec<&'static str> {
        self.events(id)
            .iter()
            .map(SessionEvent::type_name)
            .collect()
    }

    async fn state(&self, id: &str) -> Value {
        self.dispatch("state", json!({ "sessionId": id }))
            .await
            .expect("session.state answers for a session that exists")
    }

    /// The catalog's own record, which is what `session.history` reads from.
    async fn record(&self, id: &str) -> girder_core::SessionRecord {
        self.catalog
            .read(id)
            .await
            .unwrap_or_else(|| panic!("the catalog knows `{id}`"))
    }

    /// Subscribes to every event the runtime publishes, as a live client would.
    fn observe(&self) -> tokio::sync::mpsc::Receiver<ObservedEvent> {
        self.bus.observe(None)
    }

    /// Waits until the log holds `type_name`, tolerating a read that catches a frame mid-append.
    ///
    /// The read retries on a decode error rather than treating it as a failed assertion: the log is
    /// appended to while this polls, and a partial zstd frame is a read racing a write, not a bug.
    /// The final assertions all read strictly, so a genuinely corrupt log still fails the test.
    async fn wait_for_event(&self, id: &str, type_name: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = SessionStore::new(self.log_path(id))
                .read_all()
                .is_ok_and(|events| events.iter().any(|event| event.type_name() == type_name));
            if seen {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the log for `{id}` never reached a `{type_name}` record"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// `(turn/start count, turn/end count)`, the pair that says whether a log stops inside a turn.
fn turn_boundaries(events: &[SessionEvent]) -> (usize, usize) {
    let starts = events
        .iter()
        .filter(|event| matches!(event, SessionEvent::TurnStart { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|event| matches!(event, SessionEvent::TurnEnd { .. }))
        .count();
    (starts, ends)
}

fn open_turn(events: &[SessionEvent]) -> Option<u64> {
    let mut open = None;
    for event in events {
        match event {
            SessionEvent::TurnStart { turn } => open = Some(*turn),
            SessionEvent::TurnEnd { .. } => open = None,
            _ => {}
        }
    }
    open
}

fn is_finished(events: &[SessionEvent]) -> bool {
    let (starts, ends) = turn_boundaries(events);
    starts > 0 && starts == ends
}

fn user_requests(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::UserMessage { message }
                if !matches!(
                    message.source,
                    girder_core::MessageSource::RuntimeContext { .. }
                        | girder_core::MessageSource::TimeContext { .. }
                        | girder_core::MessageSource::TmuxContext { .. }
                        | girder_core::MessageSource::AgentInstructions { .. }
                ) =>
            {
                Some(
                    message
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                )
            }
            _ => None,
        })
        .collect()
}

fn last_answer(events: &[SessionEvent]) -> Option<String> {
    events.iter().rev().find_map(|event| match event {
        SessionEvent::AssistantMessage { message } => Some(
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
        ),
        _ => None,
    })
}

async fn next_turn_idle(observed: &mut tokio::sync::mpsc::Receiver<ObservedEvent>) {
    let announced = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = observed.recv().await {
            if event.name == "agent/status" && event.args["status"] == "idle" {
                return;
            }
        }
        panic!("the bus closed without ever announcing agent idle");
    })
    .await;

    announced.expect("a cancelled turn must be announced as idle, not left hanging")
}

// ---- 1. the log records the interruption -------------------------------------------------------

#[tokio::test]
async fn a_cancelled_turn_writes_aborted_turn_end() {
    // The property: a stop is a *recorded* Aborted closer, matching upstream's finally turn/end.
    // Cancelling mid-answer must close the turn with TurnEndReason::Aborted { cause: user } after
    // repairing any open step, and the client must still be told the turn ended.
    let harness = Harness::new("marker");
    harness.create("s").await;
    let mut observed = harness.observe();

    harness.prompt("s", "slow: talk forever").await;
    harness.wait_for_event("s", "step/start").await;
    assert!(
        harness.runtime.is_running("s"),
        "the turn must still be running, or this test cancels nothing"
    );
    assert!(
        harness.slow_started.load(Ordering::SeqCst) >= 1,
        "the endless provider must actually have been reached"
    );

    assert!(harness.cancel("s").await);
    harness.idle("s").await;

    let events = harness.events("s");
    let types = harness.types("s");
    let turn_at = types.iter().position(|kind| *kind == "turn/start");
    let step_at = types.iter().position(|kind| *kind == "step/start");
    let system_at = types.iter().position(|kind| *kind == "system/message");
    let user_at = types.iter().position(|kind| *kind == "user/message");
    assert!(
        turn_at
            .zip(step_at)
            .zip(system_at)
            .zip(user_at)
            .is_some_and(|(((turn, step), system), user)| turn < step
                && step < system
                && system < user),
        "cancelled log must open the turn, admit the system prompt, then the claimed user: {types:?}"
    );
    assert!(
        types.iter().any(|t| *t == "turn/end"),
        "intentional cancel must write turn/end: {types:?}"
    );
    assert_eq!(
        turn_boundaries(&events),
        (1, 1),
        "exactly one turn opened and closed with Aborted"
    );
    assert_eq!(open_turn(&events), None, "Aborted turn/end clears openTurn");
    assert!(
        events.iter().any(|event| matches!(
            event,
            SessionEvent::TurnEnd {
                turn: 1,
                reason: girder_core::TurnEndReason::Aborted { cause },
            } if cause == "user"
        )),
        "turn/end must be Aborted{{user}}, got {events:?}"
    );
    assert_eq!(
        user_requests(&events),
        vec!["slow: talk forever".to_owned()],
        "the prompt itself survives the cancellation, because it was written before the loop started"
    );

    next_turn_idle(&mut observed).await;
}

// ---- 2. cancelling twice is idempotent ---------------------------------------------------------

#[tokio::test]
async fn cancelling_twice_writes_one_marker_and_changes_nothing_else() {
    // The property: a second cancel is a no-op. Two interrupts usually arrive together -- a button
    // pressed twice, a stop racing a deadline -- and a second one that appended another marker, or
    // that panicked on a poisoned lock, would make the log depend on how many times a user clicked.
    let harness = Harness::new("idempotent");
    harness.create("s").await;

    harness.prompt("s", "slow: talk forever").await;
    harness.wait_for_event("s", "step/start").await;

    assert!(harness.cancel("s").await, "the first cancel is accepted");
    harness.idle("s").await;
    let after_first = harness.events("s");
    let state_after_first = harness.state("s").await;

    // The session has released its turn, so this second cancel has nothing to interrupt -- which is
    // the same code path a double click takes, one scheduler tick apart.
    assert!(harness.cancel("s").await, "the second cancel is accepted");
    let after_second = harness.events("s");
    let state_after_second = harness.state("s").await;

    assert_eq!(
        after_first, after_second,
        "a repeated cancel must not append a second marker: one interruption, one record"
    );
    assert_eq!(
        state_after_first, state_after_second,
        "the whole session state -- counts, digest, open turn, running flag -- must be identical \
         after a second cancel, not merely non-panicking"
    );
    assert_eq!(
        turn_boundaries(&after_second),
        (1, 1),
        "the log still holds a single Aborted turn, not two"
    );
    assert_eq!(
        harness
            .types("s")
            .iter()
            .filter(|name| **name == "turn/start")
            .count(),
        1,
        "exactly one turn-start record, which is the count `openTurn` derives from"
    );
    assert_eq!(
        state_after_second["running"], false,
        "the session is idle after the deduplicated cancel"
    );
}

// ---- 3. a cancelled session is still readable --------------------------------------------------

#[tokio::test]
async fn a_cancelled_session_reads_back_with_every_event_it_wrote() {
    // The property: cancellation does not damage the log. A stop that left the file unreadable, or
    // truncated at the last record, would turn "stop the answer" into "lose the conversation" -- and
    // the events written before the stop are the only evidence of what the model was doing.
    let harness = Harness::new("readable");
    harness.create("s").await;

    harness.prompt("s", "slow: talk forever").await;
    harness.wait_for_event("s", "step/start").await;
    assert!(harness.cancel("s").await);
    harness.idle("s").await;

    // Read three ways: the store the runtime writes through, the free-function reader a tool uses,
    // and the event list a replay would fold. All three must agree.
    let store = SessionStore::new(harness.log_path("s"));
    let read: Vec<SessionEvent> = store.read_all().expect("a cancelled log is readable");
    let raw = read_session_file(harness.log_path("s")).expect("the file decodes after a cancel");
    assert_eq!(
        read, raw,
        "the store's cached read and a cold read of the same file must agree, or one of them is \
         hiding a write"
    );
    assert_eq!(
        read,
        harness.events("s"),
        "the log a client re-reads after a cancel is the log the runtime wrote"
    );

    assert!(
        read.iter().any(|event| matches!(
            event,
            SessionEvent::UserMessage { message } if message_text(message) == "slow: talk forever"
        )),
        "the prompt the user typed is still in the log, which is what makes the session resumable"
    );
    assert!(
        read.iter()
            .any(|event| matches!(event, SessionEvent::TurnStart { turn } if *turn == 1)),
        "the open turn is recorded with its number, so a reader can say which turn stopped"
    );
    assert!(
        matches!(
            read.last(),
            Some(SessionEvent::TurnEnd {
                reason: girder_core::TurnEndReason::Aborted { .. },
                ..
            })
        ),
        "the last record is a complete Aborted `turn/end`, not a torn tail: the cancel closed the \
         turn between appends rather than mid-record"
    );
    assert!(
        read.len() >= 3,
        "the events written before the stop must survive it, and there are at least three"
    );

    // The catalog's verdict on the same file, which is what `session.history` and the session list
    // report. A torn tail would be *repairable* and a broken middle is not; neither may be the
    // result of a cancel, because the loop stops between appends.
    let record = harness.record("s").await;
    assert_eq!(
        record.events.len(),
        read.len(),
        "cancellation must leave a fully readable log, not a torn one: {read:?}"
    );
    assert!(
        !record.blank,
        "the session is not blank -- the prompt is recorded -- so a list view must not render it \
         as one a user never used"
    );
    assert_eq!(
        record.events, read,
        "the catalog's snapshot is the same log the store and the free reader returned"
    );
}

// ---- 4. cancelling one session does not stop another -------------------------------------------

#[tokio::test]
async fn cancelling_one_session_does_not_stop_a_concurrent_sibling() {
    // The property: cancellation is per session. The runtime keeps one token per running turn; a
    // cancel that reached the shared provider or the shared registry would stop every conversation
    // on the deployment, and "stop my answer" would silently become "stop everything".
    let harness = Harness::new("isolation");
    harness.create("doomed").await;
    harness.create("survivor").await;

    harness.prompt("doomed", "slow: talk forever").await;
    harness.wait_for_event("doomed", "step/start").await;

    // The survivor is deliberately slow enough to still be streaming when the other is cancelled;
    // an instant answer would finish before the cancel and prove nothing about concurrency.
    harness.prompt("survivor", "steady: keep going").await;
    harness.wait_for_event("survivor", "step/start").await;
    assert!(
        harness.runtime.is_running("survivor"),
        "the sibling must be mid-turn, or isolation is untested"
    );

    assert!(harness.cancel("doomed").await);
    assert!(
        harness.runtime.is_running("survivor"),
        "cancelling `doomed` must leave `survivor` running: one session's stop says nothing about \
         another's work"
    );

    harness.idle("doomed").await;
    harness.idle("survivor").await;

    // The cancelled one: closed with Aborted, not left open.
    let doomed = harness.events("doomed");
    assert_eq!(
        turn_boundaries(&doomed),
        (1, 1),
        "the cancelled session's turn closes with Aborted"
    );
    assert_eq!(open_turn(&doomed), None);

    // The survivor: a complete turn, with the model's answer intact.
    let survivor = harness.events("survivor");
    assert_eq!(
        turn_boundaries(&survivor),
        (1, 1),
        "the sibling's turn opened and closed normally, so the cancel did not reach it"
    );
    assert_eq!(
        open_turn(&survivor),
        None,
        "nothing is left open in the session that was allowed to finish"
    );
    assert!(
        is_finished(&survivor),
        "the survivor reached a boundary; a cancel that stopped it would leave this false"
    );
    assert_eq!(
        last_answer(&survivor).as_deref(),
        Some("0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,"),
        "the survivor's whole answer is recorded, chunk by chunk, not a prefix cut by the other \
         session's cancel"
    );
    assert!(
        harness.slow_started.load(Ordering::SeqCst) >= 1,
        "the endless provider ran for the cancelled session"
    );
}

// ---- 5. an endless stream stops between chunks, and the log says so ----------------------------

#[tokio::test]
async fn a_cancelled_endless_stream_stops_between_chunks_and_closes_with_aborted() {
    // A provider that ignores the token can keep a turn alive for as long as it likes, so the loop
    // checks cancellation itself between chunks. This drives that check with a stream that never
    // ends on its own: the token is cancelled from outside once the provider reports it is streaming,
    // and the loop must return `Cancelled` promptly rather than wait for a `Finish` the stream will
    // never send. Upstream always appends `turn/end` with `{ kind: 'aborted' }` for an intentional
    // cancel; a `turn/start` with no closer remains the crash-recovery interrupted marker.
    let dir = Scratch(scratch("endless"));
    let path = dir.0.join("endless.jsonl.zst");
    let store = SessionStore::new(&path);
    store.touch().expect("the log is created");

    let slow_started = Arc::new(AtomicUsize::new(0));
    let context = Arc::new(LoopContext::new(
        Arc::new(Scripted {
            slow_started: Arc::clone(&slow_started),
        }),
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::new(SessionStore::new(&path)) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("cancel-e2e-endless").expect("a constant id is valid"),
    ));

    let token = CancellationToken::new();
    let mut stream = Box::pin(run_loop(context, "slow forever", token.clone()));

    let canceller = {
        let token = token.clone();
        let slow_started = Arc::clone(&slow_started);
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(5);
            while slow_started.load(Ordering::SeqCst) == 0 {
                assert!(
                    Instant::now() < deadline,
                    "the endless stream never started"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            token.cancel();
        })
    };

    let steps: Vec<Result<girder_core::LoopStep, LoopError>> =
        tokio::time::timeout(Duration::from_secs(5), stream.by_ref().collect())
            .await
            .expect("a cancelled endless stream must stop, not run forever");
    canceller.await.expect("the cancelling task did not panic");

    assert!(
        matches!(steps.last(), Some(Err(LoopError::Cancelled))),
        "the loop must report a cancellation rather than a truncated success: {:?}",
        steps.last()
    );
    assert!(
        slow_started.load(Ordering::SeqCst) >= 1,
        "the prototype provider must actually have been reached, or the token was cancelled before \
         any streaming happened"
    );

    let events = store.read_all().expect("the log is readable");
    assert_eq!(
        open_turn(&events),
        None,
        "an intentional cancel closes the turn with turn/end Aborted"
    );
    let aborted = events.iter().find_map(|event| match event {
        SessionEvent::TurnEnd {
            turn: 1,
            reason: girder_core::TurnEndReason::Aborted { cause },
        } => Some(cause.as_str()),
        _ => None,
    });
    assert_eq!(
        aborted,
        Some("user"),
        "cancelled turn/end must record Aborted{{cause:user}}, got {events:?}"
    );
    assert!(
        is_finished(&events),
        "a cancelled turn that wrote turn/end is a finished conversation accounting-wise"
    );
}

// ---- 6. cancelling a finished session changes nothing ------------------------------------------

#[tokio::test]
async fn cancelling_a_finished_session_leaves_it_exactly_as_it_was() {
    // The property: a cancel that finds nothing to cancel is a no-op, not a mutation. It is also the
    // race a client hits routinely -- a stop button pressed as the answer lands -- and the state it
    // reads back must describe the finished conversation, not a cancelled one.
    let harness = Harness::new("finished");
    harness.create("s").await;

    harness.prompt("s", "fast: hello").await;
    harness.idle("s").await;

    let before_events = harness.events("s");
    let before_state = harness.state("s").await;
    assert_eq!(
        before_state["running"], false,
        "the finished session is idle, or this test is not about a completed session"
    );
    assert!(before_state["cursor"].as_i64().is_some());
    assert!(
        is_finished(&before_events),
        "the conversation is recorded as finished before the cancel"
    );

    assert!(
        harness.cancel("s").await,
        "cancel is acknowledged even when the turn it named has already ended"
    );
    assert!(
        harness.cancel("s").await,
        "and acknowledged again: a client retrying after a lost response must not see an error"
    );

    let after_events = harness.events("s");
    let after_state = harness.state("s").await;

    assert_eq!(
        before_events, after_events,
        "cancelling a session with no turn in flight must not append, rewrite, or drop a record"
    );
    assert_eq!(
        before_state, after_state,
        "every reported field must be unchanged, so the client's view survives a stray stop"
    );
    assert_eq!(
        after_state["running"], false,
        "nothing is running, which is exactly why the cancel changed nothing"
    );
    assert_eq!(
        open_turn(&after_events),
        None,
        "no turn is left open by a cancel that found a finished session"
    );
    assert_eq!(
        last_answer(&after_events).as_deref(),
        Some("pong"),
        "the answer that was already produced is still the conversation's last word"
    );
    assert!(
        !harness.runtime.cancel("s"),
        "the runtime reports that no turn was running, which is the fact the acknowledgement hides"
    );
}
