//! Durable `turn/end` reasons, and the agent events the loop actually dispatches.
//!
//! A finished answer stays `completed`. The other reasons are written only for the stop that
//! produced them: the output ceiling, a provider abort, a refused step, and a spent token budget.
//! Caller cancellation is not one of those stops; `cancel_e2e` still owns "no `turn/end`".

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use girder_core::{
    AgentErrorNotice, AgentPreStep, AgentRequest, AgentRequestConfig, AgentRunStatus,
    AgentStatusNotice, Ceiling, ContentBlock, EventBus, FinishReason, LlmError, LlmProvider,
    LlmRequest, LoopContext, MemorySession, Order, PreStepDecision, Session, SessionEvent,
    StreamChunk, TokenUsage, ToolCallId, TurnEndReason,
};
use tokio_util::sync::CancellationToken;

struct Scripted {
    calls: AtomicU32,
    seen_max: Mutex<Option<Option<u32>>>,
    /// First response hits the output ceiling and asks for a tool. Later responses stop.
    sticky_length: bool,
    finish: FinishReason,
    fail: bool,
}

impl Scripted {
    fn answer(finish: FinishReason) -> Self {
        Self {
            calls: AtomicU32::new(0),
            seen_max: Mutex::new(None),
            sticky_length: false,
            finish,
            fail: false,
        }
    }
}

impl LlmProvider for Scripted {
    fn stream(
        &self,
        request: LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, LlmError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        *self.seen_max.lock().expect("max") = Some(request.max_tokens);
        if self.fail {
            return Box::pin(async { Err(LlmError::Provider("boom".to_owned())) });
        }
        let finish = self.finish.clone();
        let sticky = self.sticky_length;
        Box::pin(async move {
            let mut chunks = vec![StreamChunk::Usage(TokenUsage {
                input: 1,
                output: 1,
                cached: 0,
            })];
            if sticky && call == 0 {
                chunks.push(StreamChunk::BlockStart {
                    index: 0,
                    block_type: "tool-call".to_owned(),
                });
                chunks.push(StreamChunk::ToolCallDelta {
                    index: 0,
                    id: ToolCallId::new("call-1").expect("id"),
                    name: Some("missing".to_owned()),
                    arguments_delta: "{}".to_owned(),
                });
                chunks.push(StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::ToolCall {
                        id: ToolCallId::new("call-1").expect("id"),
                        name: "missing".to_owned(),
                        arguments: "{}".to_owned(),
                    },
                });
                chunks.push(StreamChunk::Finish {
                    reason: FinishReason::Length,
                });
            } else {
                chunks.push(StreamChunk::BlockStart {
                    index: 0,
                    block_type: "text".to_owned(),
                });
                chunks.push(StreamChunk::TextDelta {
                    index: 0,
                    text: "answer".to_owned(),
                });
                chunks.push(StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::Text {
                        text: "answer".to_owned(),
                    },
                });
                chunks.push(StreamChunk::Finish {
                    reason: if sticky { FinishReason::Stop } else { finish },
                });
            }
            Ok(Box::pin(futures::stream::iter(chunks)) as girder_core::ChunkStream)
        })
    }
}

fn context(
    provider: Arc<dyn LlmProvider>,
    bus: Arc<EventBus>,
) -> (Arc<LoopContext>, Arc<MemorySession>) {
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        provider,
        Arc::new(girder_core::ToolRegistry::new()) as Arc<dyn girder_core::ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        bus,
        "test-model",
        girder_core::AgentId::new("agent-1").expect("id"),
    );
    (Arc::new(ctx), session)
}

async fn drive(context: Arc<LoopContext>) {
    let steps: Vec<_> = girder_core::run(context, "hello", CancellationToken::new())
        .collect()
        .await;
    assert!(
        steps.iter().all(Result::is_ok),
        "the loop reported {steps:?}"
    );
}

async fn turn_ends(session: &MemorySession) -> Vec<TurnEndReason> {
    session
        .replay()
        .await
        .expect("replay")
        .into_iter()
        .filter_map(|event| match event {
            SessionEvent::TurnEnd { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_normal_stop_is_completed() {
    let (context, session) = context(
        Arc::new(Scripted::answer(FinishReason::Stop)),
        Arc::new(EventBus::new()),
    );
    drive(context).await;
    assert_eq!(turn_ends(&session).await, vec![TurnEndReason::Completed]);
}

#[tokio::test]
async fn an_output_ceiling_stays_the_turn_reason_after_a_later_step() {
    let provider = Arc::new(Scripted {
        sticky_length: true,
        ..Scripted::answer(FinishReason::Stop)
    });
    let (context, session) = context(provider.clone(), Arc::new(EventBus::new()));
    drive(context).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    let reason = turn_ends(&session).await.pop().expect("turn/end");
    match &reason {
        TurnEndReason::Failed { code, .. } if code == "MAX_TOKENS" => {}
        other => panic!("a later stop must not downgrade the ceiling: {other:?}"),
    }
}

#[tokio::test]
async fn a_provider_abort_is_not_a_completed_turn() {
    let (context, session) = context(
        Arc::new(Scripted::answer(FinishReason::Aborted)),
        Arc::new(EventBus::new()),
    );
    drive(context).await;
    assert_eq!(
        turn_ends(&session).await,
        vec![TurnEndReason::Aborted {
            cause: "provider".to_owned(),
        }]
    );
}

#[tokio::test]
async fn a_rejected_pre_step_closes_the_turn_as_blocked() {
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall::<AgentPreStep, _>("test", Order::Append, |_args, _next| {
        Box::pin(async { PreStepDecision::Reject })
    });
    let provider = Arc::new(Scripted::answer(FinishReason::Stop));
    let (context, session) = context(provider.clone(), bus);
    drive(context).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(turn_ends(&session).await, vec![TurnEndReason::Blocked]);
    let events = session.replay().await.expect("replay");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::StepStart { .. })),
        "a rejected step must not open"
    );
}

#[tokio::test]
async fn a_spent_token_budget_closes_a_turn_before_the_model_is_called() {
    // `AtMost(0)` refuses before the first call: `allows(0, 1)` is false.
    let provider = Arc::new(Scripted::answer(FinishReason::Stop));
    let session = Arc::new(MemorySession::new());
    let mut ctx = LoopContext::new(
        provider.clone(),
        Arc::new(girder_core::ToolRegistry::new()) as Arc<dyn girder_core::ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        girder_core::AgentId::new("agent-1").expect("id"),
    );
    ctx.budget = Ceiling::AtMost(0);
    drive(Arc::new(ctx)).await;
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    assert_eq!(turn_ends(&session).await, vec![TurnEndReason::Budget]);
}

#[tokio::test]
async fn the_loop_dispatches_pre_step_and_request_before_the_provider() {
    let bus = Arc::new(EventBus::new());
    let pre = Arc::new(AtomicU32::new(0));
    let requested = Arc::new(AtomicU32::new(0));
    let pre_seen = Arc::clone(&pre);
    bus.on_waterfall::<AgentPreStep, _>("test", Order::Append, move |_args, next| {
        pre_seen.fetch_add(1, Ordering::SeqCst);
        next()
    });
    let requested_seen = Arc::clone(&requested);
    bus.on_waterfall::<AgentRequest, _>("test", Order::Append, move |args, _next| {
        requested_seen.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            AgentRequestConfig {
                provider: args.provider,
                model: args.model,
                max_tokens: Some(7),
                reasoning_effort: args.reasoning_effort,
            }
        })
    });
    let provider = Arc::new(Scripted::answer(FinishReason::Stop));
    let (context, _) = context(provider.clone(), bus);
    drive(context).await;
    assert_eq!(pre.load(Ordering::SeqCst), 1);
    assert_eq!(requested.load(Ordering::SeqCst), 1);
    assert_eq!(
        *provider.seen_max.lock().expect("max"),
        Some(Some(7)),
        "the request waterfall's output cap must reach the provider"
    );
}

#[tokio::test]
async fn a_provider_failure_publishes_agent_error_and_a_failed_turn() {
    let bus = Arc::new(EventBus::new());
    let errors = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&errors);
    bus.on::<AgentErrorNotice, _>("test", Order::Append, move |payload| {
        seen.lock().expect("errors").push(payload.message.clone());
    });
    let mut provider = Scripted::answer(FinishReason::Stop);
    provider.fail = true;
    let (context, session) = context(Arc::new(provider), bus);
    let steps: Vec<_> = girder_core::run(context, "hello", CancellationToken::new())
        .collect()
        .await;
    assert!(steps.iter().any(Result::is_err));
    let messages = errors.lock().expect("errors").clone();
    assert!(
        messages.iter().any(|message| message.contains("boom")),
        "agent/error should carry the provider failure, got {messages:?}"
    );
    assert!(matches!(
        turn_ends(&session).await.pop(),
        Some(TurnEndReason::Failed { .. })
    ));
}

#[tokio::test]
async fn the_runtime_publishes_running_and_idle() {
    let bus = Arc::new(EventBus::new());
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&statuses);
    bus.on::<AgentStatusNotice, _>("test", Order::Append, move |payload| {
        seen.lock().expect("status").push(payload.status);
    });
    let runtime = Arc::new(girder_core::AgentRuntime::new(girder_core::RuntimeConfig {
        provider: Arc::new(Scripted::answer(FinishReason::Stop)),
        tools: Arc::new(girder_core::ToolRegistry::new()),
        bus,
        model: "test-model".to_owned(),
        max_turns: 1,
        token_budget: Ceiling::Unlimited,
    }));
    let session: Arc<dyn Session> = Arc::new(MemorySession::new());
    girder_core::AgentRuntime::prompt(&runtime, "session-1", "hello", session)
        .await
        .expect("prompt");
    for _ in 0..100 {
        if runtime.running_count() == 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        statuses.lock().expect("status").clone(),
        vec![AgentRunStatus::Running, AgentRunStatus::Idle]
    );
}
