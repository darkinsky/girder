//! The step scheduler: which calls overlap, under what bound, and in what order results land.
//!
//! Reference: `packages/core/tools/src/batch.ts` (285 lines) and the classifier at
//! `packages/core/tools/src/pipeline.ts:106-114`, whose upstream suite is
//! `packages/core/agent-loop/tests/tool-calls.spec.ts` (29 cases) and
//! `packages/core/tools/tests/execution-mode.spec.ts` (10 cases).
//!
//! # Why every assertion here is about an observable, not a shape
//!
//! `core::ask` already has eighty-three unit tests for the *decisions* -- `execution_mode` fails
//! closed, `plan_groups` covers every index once, `resolve_max_parallel` refuses zero. Those passed
//! for as long as nothing called them, which is exactly the problem this file exists to catch: a
//! test that `plan_groups` returns `[(0,2)]` says nothing about whether two calls ever ran at the
//! same time.
//!
//! So each test below measures a **witness**:
//!
//! - **overlap** -- a tool that increments a counter on entry, decrements on exit, and records the
//!   high-water mark. A peak above one is proof two bodies were in flight together; no arrangement
//!   of a serial loop can produce it.
//! - **order** -- a tool whose bodies finish in deliberately reversed order. The results still
//!   arriving in model order is proof of ordered commit, because the natural answer would be
//!   completion order.
//! - **the bound** -- the same peak, compared against a cap the context was given.
//!
//! # The one thing a reader should not conclude
//!
//! A peak of one in the tools that declare nothing is **not** evidence the scheduler is absent. It
//! is the fail-closed default working: a tool that declares no classifier is exclusive, so it is
//! its own group and its own barrier. [`tools_that_declare_nothing_never_overlap`] pins that, and it
//! is the regression guard for every tool in this build that has not opted in.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use futures::StreamExt as _;
use girder_core::{
    AgentId, ChunkStream, ContentBlock, EventBus, LlmError, LlmProvider, LlmRequest, LoopContext,
    LoopStep, MemorySession, Session, StreamChunk, TokenUsage, ToolCallId, ToolDefinition,
    ToolRegistry, ToolRegistryView, ToolResult, ToolRunContext,
};
use tokio_util::sync::CancellationToken;

// ---- the witness -------------------------------------------------------------------------------

/// Counts concurrent entries into tool bodies and remembers the highest it ever saw.
#[derive(Debug, Default)]
struct Overlap {
    /// How many bodies are inside right now.
    live: AtomicUsize,
    /// The most that were ever inside at once.
    peak: AtomicUsize,
    /// Which calls finished, in completion order.
    finished: std::sync::Mutex<Vec<String>>,
}

impl Overlap {
    fn enter(&self) {
        let live = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        // `fetch_max` rather than load-compare-store: two bodies entering together would otherwise
        // both read the old peak and the larger write could be lost, which is the exact race this
        // type exists to measure.
        self.peak.fetch_max(live, Ordering::SeqCst);
    }

    fn leave(&self, call: &str) {
        self.live.fetch_sub(1, Ordering::SeqCst);
        self.finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(call.to_owned());
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    fn completion_order(&self) -> Vec<String> {
        self.finished
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// A tool that sleeps for `hold_ms` from its arguments, recording overlap while it does.
///
/// The sleep is what makes overlap observable at all: two bodies that return immediately may well
/// run one after the other even when the scheduler allowed them to overlap, and the test would
/// measure the executor's luck rather than the scheduler's decision.
fn probe(name: &'static str, overlap: &Arc<Overlap>, safe: bool) -> ToolDefinition {
    let overlap = Arc::clone(overlap);
    let definition = ToolDefinition::new(
        name,
        "sleeps, recording how many siblings were inside with it",
        serde_json::json!({
            "type": "object",
            "properties": {
                "hold_ms": { "type": "number" },
                "call": { "type": "string" }
            }
        }),
        Arc::new(move |args: serde_json::Value, _ctx: ToolRunContext| {
            let overlap = Arc::clone(&overlap);
            Box::pin(async move {
                let hold = args
                    .get("hold_ms")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(20);
                let call = args
                    .get("call")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("?")
                    .to_owned();
                overlap.enter();
                tokio::time::sleep(Duration::from_millis(hold)).await;
                overlap.leave(&call);
                Ok(ToolResult::text(format!("done {call}")))
            })
        }),
    );
    if safe {
        definition.concurrency_safe()
    } else {
        definition
    }
}

// ---- the provider ------------------------------------------------------------------------------

/// One request that asks for every call in `calls`, then a plain answer.
///
/// `(tool, arguments)` per call, in the order the model is to be taken as having requested them.
struct CallsThenAnswers {
    calls: Vec<(&'static str, String)>,
    emitted: AtomicBool,
}

impl CallsThenAnswers {
    fn new(calls: Vec<(&'static str, String)>) -> Arc<Self> {
        Arc::new(Self {
            calls,
            emitted: AtomicBool::new(false),
        })
    }
}

impl LlmProvider for CallsThenAnswers {
    fn stream(
        &self,
        _request: LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<ChunkStream, LlmError>> {
        let first = !self.emitted.swap(true, Ordering::SeqCst);
        let calls = self.calls.clone();
        Box::pin(async move {
            let mut chunks = vec![StreamChunk::Usage(TokenUsage {
                input: 1,
                output: 1,
                cached: 0,
            })];
            if first {
                for (index, (name, arguments)) in calls.iter().enumerate() {
                    let id = ToolCallId::new(format!("call-{index}")).expect("valid call id");
                    chunks.push(StreamChunk::BlockStart {
                        index,
                        block_type: "tool-call".to_owned(),
                    });
                    chunks.push(StreamChunk::ToolCallDelta {
                        index,
                        id: id.clone(),
                        name: Some((*name).to_owned()),
                        arguments_delta: arguments.clone(),
                    });
                    chunks.push(StreamChunk::BlockEnd {
                        index,
                        block: ContentBlock::ToolCall {
                            id,
                            name: (*name).to_owned(),
                            arguments: arguments.clone(),
                        },
                    });
                }
            } else {
                chunks.push(StreamChunk::BlockStart {
                    index: 0,
                    block_type: "text".to_owned(),
                });
                chunks.push(StreamChunk::TextDelta {
                    index: 0,
                    text: "done".to_owned(),
                });
                chunks.push(StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::Text {
                        text: "done".to_owned(),
                    },
                });
            }
            chunks.push(StreamChunk::Finish {
                reason: girder_core::FinishReason::Stop,
            });
            Ok(Box::pin(futures::stream::iter(chunks)) as girder_core::ChunkStream)
        })
    }
}

// ---- the harness -------------------------------------------------------------------------------

/// Arguments for one probe call.
fn args(call: &str, hold_ms: u64) -> String {
    serde_json::json!({ "call": call, "hold_ms": hold_ms }).to_string()
}

/// Runs one step and returns the text of each `ToolFinished`, in the order the loop produced them.
async fn run_step(
    provider: Arc<dyn LlmProvider>,
    tools: Arc<ToolRegistry>,
    cap: Option<usize>,
) -> Result<Vec<String>, girder_core::LoopError> {
    let mut context = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::new(MemorySession::new()) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-1").expect("valid agent id"),
    );
    if let Some(cap) = cap {
        context = context.with_max_parallel_tool_calls(cap);
    }
    let mut stream = Box::pin(girder_core::run(
        Arc::new(context),
        "go".to_owned(),
        CancellationToken::new(),
    ));
    let mut finished = Vec::new();
    while let Some(step) = stream.next().await {
        match step {
            Ok(LoopStep::ToolFinished { content, .. }) => {
                finished.push(
                    content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                );
            }
            Ok(_) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(finished)
}

// ---- 1. overlap actually happens ---------------------------------------------------------------

#[tokio::test]
async fn calls_that_declare_themselves_safe_run_at_the_same_time() {
    // The peak is the whole test. Three bodies that each sleep 40ms would take ~120ms serially and
    // ~40ms overlapped, but wall-clock is a flaky assertion on a loaded machine; the high-water
    // mark of concurrent entries is not.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("safe", args("a", 40)),
            ("safe", args("b", 40)),
            ("safe", args("c", 40)),
        ]),
        tools,
        None,
    )
    .await
    .expect("the step succeeds");

    assert_eq!(finished.len(), 3, "every call is answered: {finished:?}");
    assert_eq!(
        overlap.peak(),
        3,
        "all three opted in and the default cap is ten, so all three should have been in flight \
         together; a peak of 1 means the group never formed"
    );
}

// ---- 2. results land in model order even when bodies finish backwards --------------------------

#[tokio::test]
async fn results_arrive_in_model_order_when_the_last_call_finishes_first() {
    // Holds descend, so completion order is the reverse of model order. Committing on settle would
    // produce `c, b, a`; the provider reads `tool_result` blocks positionally, so that transcript
    // answers the wrong calls.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("safe", args("a", 90)),
            ("safe", args("b", 50)),
            ("safe", args("c", 10)),
        ]),
        tools,
        None,
    )
    .await
    .expect("the step succeeds");

    assert_eq!(
        overlap.completion_order(),
        vec!["c".to_owned(), "b".to_owned(), "a".to_owned()],
        "the fixture is only meaningful if the bodies really did finish backwards"
    );
    assert_eq!(
        finished,
        vec![
            "done a".to_owned(),
            "done b".to_owned(),
            "done c".to_owned()
        ],
        "results are committed across contiguous model-order slots, so a call that settled early \
         waits for the ones before it"
    );
}

// ---- 3. the bound is a bound -------------------------------------------------------------------

#[tokio::test]
async fn the_configured_cap_bounds_how_many_overlap() {
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("safe", args("a", 30)),
            ("safe", args("b", 30)),
            ("safe", args("c", 30)),
            ("safe", args("d", 30)),
            ("safe", args("e", 30)),
        ]),
        tools,
        Some(2),
    )
    .await
    .expect("the step succeeds");

    assert_eq!(finished.len(), 5, "every call is answered: {finished:?}");
    assert_eq!(
        overlap.peak(),
        2,
        "a cap of two must never have three inside, and must reach two or the pool is not rolling"
    );
}

#[tokio::test]
async fn a_cap_of_one_is_serial_without_being_a_special_case() {
    // `1` is how a deployment turns overlap off. It must take the same path, not a bypass: a
    // separate serial branch is where the two behaviours drift.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));

    let finished = run_step(
        CallsThenAnswers::new(vec![("safe", args("a", 10)), ("safe", args("b", 10))]),
        tools,
        Some(1),
    )
    .await
    .expect("the step succeeds");

    assert_eq!(finished.len(), 2);
    assert_eq!(overlap.peak(), 1, "a cap of one admits one body at a time");
}

#[tokio::test]
async fn a_cap_of_zero_is_refused_rather_than_silently_treated_as_one() {
    // A cap of zero would start nothing, and a batch that drained empty would answer none of the
    // calls the model made -- the failure a positive lower bound exists to prevent.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));

    let error = run_step(
        CallsThenAnswers::new(vec![("safe", args("a", 1))]),
        tools,
        Some(0),
    )
    .await
    .expect_err("a cap of zero cannot schedule anything");

    assert!(
        matches!(error, girder_core::LoopError::Scheduling { .. }),
        "a misconfigured bound is a scheduling failure, not a tool failure: {error:?}"
    );
    assert_eq!(
        overlap.peak(),
        0,
        "nothing may run when the step could not be scheduled"
    );
}

// ---- 4. the fail-closed default ----------------------------------------------------------------

#[tokio::test]
async fn tools_that_declare_nothing_never_overlap() {
    // The regression guard for every tool in this build that has not opted in. A classifier is an
    // act; omitting one means exclusive, which means each call is its own group and its own barrier.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("plain", &overlap, false));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("plain", args("a", 15)),
            ("plain", args("b", 15)),
            ("plain", args("c", 15)),
        ]),
        tools,
        None,
    )
    .await
    .expect("the step succeeds");

    assert_eq!(finished.len(), 3, "every call is answered: {finished:?}");
    assert_eq!(
        overlap.peak(),
        1,
        "an undeclared tool is exclusive; a peak above one would mean the default opted a write in"
    );
    assert_eq!(
        overlap.completion_order(),
        vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        "exclusive calls run in model order, one after another"
    );
}

#[tokio::test]
async fn a_classifier_that_says_no_for_these_arguments_is_exclusive_for_them() {
    // Per-call, not per-tool: the same tool overlaps for one argument set and not for another. This
    // is why the field is a classifier rather than a flag.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    let witness = Arc::clone(&overlap);
    tools.register(
        ToolDefinition::new(
            "conditional",
            "overlaps only when asked to",
            serde_json::json!({"type": "object"}),
            Arc::new(move |args: serde_json::Value, _ctx: ToolRunContext| {
                let overlap = Arc::clone(&witness);
                Box::pin(async move {
                    let call = args
                        .get("call")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("?")
                        .to_owned();
                    overlap.enter();
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    overlap.leave(&call);
                    Ok(ToolResult::text(format!("done {call}")))
                })
            }),
        )
        .concurrency_safe_when(|args| {
            args.get("overlap")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        }),
    );

    let finished = run_step(
        CallsThenAnswers::new(vec![
            (
                "conditional",
                serde_json::json!({"call": "a", "overlap": false}).to_string(),
            ),
            (
                "conditional",
                serde_json::json!({"call": "b", "overlap": false}).to_string(),
            ),
        ]),
        tools,
        None,
    )
    .await
    .expect("the step succeeds");

    assert_eq!(finished.len(), 2);
    assert_eq!(
        overlap.peak(),
        1,
        "the classifier said no for these arguments, so neither call may join a group"
    );
}

// ---- 5. an exclusive call is a barrier ---------------------------------------------------------

#[tokio::test]
async fn an_exclusive_call_between_two_safe_ones_splits_them_into_three_groups() {
    // The shape upstream's own test uses: safe, safe, exclusive, safe, safe. The first pair may
    // overlap and the last pair may overlap, but the exclusive call in the middle may overlap with
    // nothing -- so the peak is two, not four, and the completion order has the barrier in it.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));
    tools.register(probe("plain", &overlap, false));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("safe", args("a", 40)),
            ("safe", args("b", 40)),
            ("plain", args("barrier", 10)),
            ("safe", args("d", 40)),
            ("safe", args("e", 40)),
        ]),
        tools,
        None,
    )
    .await
    .expect("the step succeeds");

    assert_eq!(
        finished,
        vec![
            "done a".to_owned(),
            "done b".to_owned(),
            "done barrier".to_owned(),
            "done d".to_owned(),
            "done e".to_owned(),
        ],
        "model order is preserved across the barrier: {finished:?}"
    );
    assert_eq!(
        overlap.peak(),
        2,
        "the two pairs may each overlap, but the barrier must not join either: a peak of 4 would \
         mean the exclusive call ran beside the parallel ones"
    );
    let order = overlap.completion_order();
    let barrier = order
        .iter()
        .position(|call| call == "barrier")
        .expect("the barrier ran");
    assert!(
        order[..barrier].contains(&"a".to_owned()) && order[..barrier].contains(&"b".to_owned()),
        "both members of the first group finish before the barrier starts: {order:?}"
    );
    assert!(
        order[barrier..].contains(&"d".to_owned()) && order[barrier..].contains(&"e".to_owned()),
        "neither member of the last group starts before the barrier finishes: {order:?}"
    );
}

// ---- 6. one result per call, whatever the scheduling -------------------------------------------

#[tokio::test]
async fn every_call_is_answered_exactly_once_in_a_mixed_batch() {
    // The provider requires one `tool_result` per `tool_use`. A group that answered a call twice or
    // not at all leaves a transcript the *next* request is rejected for, which is a failure that
    // surfaces one turn later and looks like a provider bug.
    let overlap = Arc::new(Overlap::default());
    let tools = Arc::new(ToolRegistry::new());
    tools.register(probe("safe", &overlap, true));
    tools.register(probe("plain", &overlap, false));

    let finished = run_step(
        CallsThenAnswers::new(vec![
            ("plain", args("p1", 5)),
            ("safe", args("s1", 20)),
            ("safe", args("s2", 5)),
            ("plain", args("p2", 5)),
            ("safe", args("s3", 15)),
            ("unknown_tool", args("u1", 0)),
        ]),
        tools,
        Some(2),
    )
    .await
    .expect("the step succeeds");

    assert_eq!(
        finished.len(),
        6,
        "six calls, six results, including the unknown name: {finished:?}"
    );
    for (index, expected) in ["p1", "s1", "s2", "p2", "s3"].iter().enumerate() {
        assert_eq!(
            finished[index],
            format!("done {expected}"),
            "position {index} answers the call the model made there: {finished:?}"
        );
    }
    assert!(
        finished[5].contains("unknown_tool"),
        "an unresolvable name is answered rather than skipped, and is never parallel: {finished:?}"
    );
    assert_eq!(
        overlap.peak(),
        2,
        "the cap holds across a batch whose groups are interleaved with barriers"
    );
}
