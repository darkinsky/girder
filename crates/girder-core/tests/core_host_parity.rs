//! Host-observable parity for DeepSeek Harness `packages/core`.
//!
//! These tests pin the Host behaviours that do not need Cordis: durable inbox splices, PTC exclusive
//! schemas, nested PTC approval, TypeScript runtime, `system/message` derivation, cancel
//! `keepInbox`, pre-step rewrite, and turn-stopping steer.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use girder_core::core::agent_loop::AgentTurnStopping;
use girder_core::{
    Agent, AgentId, AgentOptions, AgentPreStep, AgentRuntime, AgentSpec, ApprovalAction,
    ApprovalRule, ApprovalRules, ChatMessage, ContentBlock, EventBus, FinishReason, LlmError,
    LlmProvider, LlmRequest, LoopContext, MemorySession, MessageId, Order, PreStepDecision,
    RuntimeConfig, Session, SessionEvent, SessionId, StreamChunk, ToolDefinition, ToolExecutorKind,
    ToolRegistry, ToolRegistryView, ToolResult, agent_scope, register_run_code_tool,
    PromptRegistry, PromptSectionSpec, ScopedPromptRegistry,
};
use tokio_util::sync::CancellationToken;

struct ScriptedProvider {
    script: Mutex<Vec<Vec<StreamChunk>>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl ScriptedProvider {
    fn new(script: Vec<Vec<StreamChunk>>) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl LlmProvider for ScriptedProvider {
    fn stream(
        &self,
        request: LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, LlmError>> {
        self.requests.lock().unwrap().push(request);
        let next = self.script.lock().unwrap().remove(0);
        Box::pin(async move {
            let stream = futures::stream::iter(next);
            Ok(Box::pin(stream) as girder_core::ChunkStream)
        })
    }
}

fn text_chunks(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "text".to_owned(),
        },
        StreamChunk::TextDelta {
            index: 0,
            text: text.to_owned(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: ContentBlock::Text {
                text: text.to_owned(),
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    ]
}

fn tool_call_chunks(id: &str, name: &str, arguments: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::BlockStart {
            index: 0,
            block_type: "tool-call".to_owned(),
        },
        StreamChunk::ToolCallDelta {
            index: 0,
            id: girder_core::ToolCallId::new(id).expect("valid test id"),
            name: Some(name.to_owned()),
            arguments_delta: arguments.to_owned(),
        },
        StreamChunk::BlockEnd {
            index: 0,
            block: ContentBlock::ToolCall {
                id: girder_core::ToolCallId::new(id).expect("valid test id"),
                name: name.to_owned(),
                arguments: arguments.to_owned(),
            },
        },
        StreamChunk::Finish {
            reason: FinishReason::ToolCalls,
        },
    ]
}

fn ping_tool(calls: Arc<AtomicUsize>) -> ToolDefinition {
    ToolDefinition::new(
        "ping",
        "returns ok",
        serde_json::json!({"type": "object"}),
        Arc::new(move |_args, _ctx| {
            calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(ToolResult::text("ok")) })
        }),
    )
}

async fn drain(ctx: Arc<LoopContext>, prompt: &str) {
    let prompt = prompt.to_owned();
    let mut stream = Box::pin(girder_core::run(ctx, prompt, CancellationToken::new()));
    while let Some(step) = stream.next().await {
        step.expect("loop step");
    }
}

#[tokio::test]
async fn inbox_splices_survive_restore_from_the_log() {
    let session = Arc::new(MemorySession::new());
    let agent = Agent::new(AgentSpec::root(
        SessionId::new("inbox-persist").expect("session"),
        AgentOptions::new("test", "model"),
    ));
    agent.bind_session(Arc::clone(&session) as Arc<dyn Session>);
    agent.followup(ChatMessage::user(
        MessageId::new("q-1").expect("id"),
        "queued after restart",
    ));
    agent.flush_inbox().await.expect("flush");
    let events = session.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::InboxSpliced { .. })),
        "{events:?}"
    );

    let restored = Agent::new(AgentSpec::root(
        SessionId::new("inbox-persist").expect("session"),
        AgentOptions::new("test", "model"),
    ));
    restored.restore_inbox(&session.events());
    let pending = restored.inbox_state();
    assert_eq!(pending.next_turn().len(), 1);
    assert_eq!(pending.next_turn()[0].text(), "queued after restart");
}

#[test]
fn native_schemas_hide_run_code_and_ptc_is_exclusive() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::new(AtomicUsize::new(0))));
    tools.register(ToolDefinition::new(
        "run_code",
        "must be refused",
        serde_json::json!({"type": "object"}),
        Arc::new(|_args, _ctx| Box::pin(async move { Ok(ToolResult::text("no")) })),
    ));
    assert!(tools.get("run_code").is_none());
    register_run_code_tool(&tools);

    let native: Vec<String> = tools.schemas().into_iter().map(|s| s.name).collect();
    assert!(native.contains(&"ping".to_owned()), "{native:?}");
    assert!(!native.contains(&"run_code".to_owned()), "{native:?}");

    tools.set_executor(ToolExecutorKind::Ptc);
    let ptc: Vec<String> = tools.schemas().into_iter().map(|s| s.name).collect();
    assert_eq!(ptc, vec!["run_code".to_owned()]);
}

#[tokio::test]
async fn nested_ptc_calls_honour_approval() {
    let calls = Arc::new(AtomicUsize::new(0));
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::clone(&calls)));
    tools.set_executor(ToolExecutorKind::Ptc);
    register_run_code_tool(&tools);

    let mut rules = ApprovalRules::new();
    rules.add(ApprovalRule {
        tool: "run_code".to_owned(),
        contains: Vec::new(),
        action: ApprovalAction::Allow,
        reason: "the program transport itself is allowed".to_owned(),
    });
    rules.add(ApprovalRule {
        tool: "ping".to_owned(),
        contains: Vec::new(),
        action: ApprovalAction::Ask,
        reason: "nested ping needs a person".to_owned(),
    });

    let provider = ScriptedProvider::new(vec![
        tool_call_chunks(
            "call-1",
            "run_code",
            r#"{"description":"call ping","code":"await tools.ping({}); return 1;"}"#,
        ),
        text_chunks("done"),
    ]);
    let session = Arc::new(MemorySession::new());
    let mut ctx = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-ptc").expect("id"),
    );
    ctx.approval_rules = Some(Arc::new(rules));
    drain(Arc::new(ctx), "run ping").await;
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "nested ping must wait for approval and must not run without a person"
    );
    let events = session.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::PtcDispatchStart { name, .. } if name == "ping")),
        "nested ping must enter the shared pipeline and be logged: {events:?}"
    );
}

#[tokio::test]
async fn system_message_enters_derived_history() {
    let provider = ScriptedProvider::new(vec![text_chunks("hi")]);
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-sys").expect("id"),
    );
    drain(Arc::new(ctx), "hello").await;
    let events = session.events();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, SessionEvent::SystemMessage { .. })),
        "{events:?}"
    );
    let request = provider.requests().into_iter().next().expect("request");
    assert!(
        request.system_prompt.is_none(),
        "request must not rely on a top-level system field: {:?}",
        request.system_prompt
    );
    assert!(
        request
            .messages
            .iter()
            .any(|message| message.role == girder_core::Role::System),
        "{:?}",
        request.messages
    );
    assert_eq!(
        request.messages.first().map(|message| message.role),
        Some(girder_core::Role::System),
        "derived history must lead with the system prompt: {:?}",
        request.messages
    );
    let types: Vec<&str> = events.iter().map(SessionEvent::type_name).collect();
    let system_at = types.iter().position(|kind| *kind == "system/message");
    let user_at = types.iter().position(|kind| *kind == "user/message");
    assert!(
        system_at
            .zip(user_at)
            .is_some_and(|(system, user)| system < user),
        "system/message must land before the claimed user: {types:?}"
    );
}

#[tokio::test]
async fn scoped_prompt_override_enters_the_admitted_system_message() {
    let provider = ScriptedProvider::new(vec![text_chunks("hi")]);
    let session = Arc::new(MemorySession::new());
    let mut overlay = PromptRegistry::new();
    overlay.section(PromptSectionSpec::new(
        "deployment:persona-prefix",
        0,
        "Scoped persona override.",
    ));
    let mut ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-scope-prompt").expect("id"),
    );
    ctx.prompt_scope = Some(Arc::new(Mutex::new(ScopedPromptRegistry::root(overlay))));
    drain(Arc::new(ctx), "hello").await;
    let request = provider.requests().into_iter().next().expect("request");
    let system = request
        .messages
        .iter()
        .find(|message| message.role == girder_core::Role::System)
        .expect("system");
    let text = system
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("Scoped persona override."),
        "scoped override must replace the persona section: {text}"
    );
}

#[tokio::test]
async fn cancel_honours_keep_inbox() {
    let provider = ScriptedProvider::new(vec![text_chunks("ok"), text_chunks("later")]);
    let session = Arc::new(MemorySession::new());
    let runtime = AgentRuntime::new(RuntimeConfig {
        provider,
        tools: Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        bus: Arc::new(EventBus::new()),
        model: "test-model".to_owned(),
        max_turns: 1,
    });
    AgentRuntime::prompt(
        &runtime,
        "cancel-keep",
        "hello",
        Arc::clone(&session) as Arc<dyn Session>,
    )
    .await
    .expect("prompt");
    while runtime.is_running("cancel-keep") {
        tokio::task::yield_now().await;
    }
    let agent = runtime.live_agent("cancel-keep").expect("durable handle");
    agent.followup(ChatMessage::user(
        MessageId::new("keep-1").expect("id"),
        "still queued",
    ));
    agent.flush_inbox().await.expect("flush");
    runtime.cancel_with("cancel-keep", true);
    assert_eq!(agent.inbox_state().next_turn().len(), 1);

    runtime.cancel_with("cancel-keep", false);
    assert!(agent.inbox_state().is_empty());
}

#[tokio::test]
async fn pre_step_can_rewrite_the_claimed_batch() {
    let provider = ScriptedProvider::new(vec![text_chunks("rewritten")]);
    let session = Arc::new(MemorySession::new());
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall_scoped::<AgentPreStep, _>(
        "test",
        Order::Append,
        agent_scope("agent-pre"),
        |_args, _next| {
            Box::pin(async move {
                PreStepDecision::EnterRewritten(vec![ChatMessage::user(
                    MessageId::new("rewritten-1").expect("id"),
                    "from pre-step",
                )])
            })
        },
    );
    let agent = Arc::new(Agent::new(AgentSpec::root(
        SessionId::new("agent-pre").expect("session"),
        AgentOptions::new("test", "model"),
    )));
    agent.steer(ChatMessage::user(
        MessageId::new("original-1").expect("id"),
        "original steer",
    ));
    let mut ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        bus,
        "test-model",
        AgentId::new("agent-pre").expect("id"),
    );
    ctx.agent = Some(agent);
    drain(Arc::new(ctx), "hello").await;
    let request = provider.requests().into_iter().next().expect("request");
    let texts: Vec<String> = request
        .messages
        .iter()
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.clone()),
                _ => None,
            })
        })
        .collect();
    assert!(
        texts.iter().any(|text| text.contains("from pre-step")),
        "{texts:?}"
    );
    assert!(
        texts.iter().all(|text| !text.contains("original steer")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn turn_stopping_can_steer_to_continue() {
    let provider = ScriptedProvider::new(vec![text_chunks("first"), text_chunks("second")]);
    let session = Arc::new(MemorySession::new());
    let bus = Arc::new(EventBus::new());
    let agent = Arc::new(Agent::new(AgentSpec::root(
        SessionId::new("agent-stop").expect("session"),
        AgentOptions::new("test", "model"),
    )));
    let once = Arc::new(AtomicBool::new(false));
    let agent_for_listener = Arc::clone(&agent);
    let once_for_listener = Arc::clone(&once);
    bus.on_serial_scoped::<AgentTurnStopping, _>(
        "test",
        Order::Append,
        agent_scope("agent-stop"),
        move |_args| {
            let agent = Arc::clone(&agent_for_listener);
            let once = Arc::clone(&once_for_listener);
            Box::pin(async move {
                if once.swap(true, Ordering::SeqCst) {
                    return None;
                }
                agent.inject(ChatMessage::user(
                    MessageId::new("steer-1").expect("id"),
                    "continue the turn",
                ));
                None
            })
        },
    );
    let mut ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        bus,
        "test-model",
        AgentId::new("agent-stop").expect("id"),
    );
    ctx.agent = Some(agent);
    drain(Arc::new(ctx), "hello").await;
    assert_eq!(provider.requests().len(), 2);
    let starts = session
        .events()
        .iter()
        .filter(|event| matches!(event, SessionEvent::TurnStart { .. }))
        .count();
    assert_eq!(starts, 1, "turn-stopping steer continues the same turn");
}

#[test]
fn default_model_selection_round_trips() {
    let store = girder_core::AgentDefaultModel::new(girder_core::ModelSelection::new(
        "deepseek",
        "chat",
    ));
    assert_eq!(store.current_selection().model, "chat");
    store
        .save_selection(girder_core::ModelSelection::new("deepseek", "reasoner"))
        .expect("save");
    assert_eq!(store.current_selection().model, "reasoner");
}

#[tokio::test]
async fn nested_ptc_without_the_pipeline_fails_closed() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::new(AtomicUsize::new(0))));
    register_run_code_tool(&tools);
    let tool = tools.get("run_code").expect("run_code");
    let result = (tool.execute)(
        serde_json::json!({
            "description": "call ping without a pipeline",
            "code": "await tools.ping({}); return 1;"
        }),
        girder_core::ToolRunContext::default(),
    )
    .await
    .expect("tool body");
    assert!(result.is_error, "{result:?}");
}

#[tokio::test]
async fn when_activation_hides_a_tool_from_the_step() {
    let calls = Arc::new(AtomicUsize::new(0));
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::clone(&calls)));
    tools.set_activation(
        "ping",
        Arc::new(|_probe| false),
    );
    let provider = ScriptedProvider::new(vec![
        tool_call_chunks("call-1", "ping", "{}"),
        text_chunks("done"),
    ]);
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        provider,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        session,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-when").expect("id"),
    );
    drain(Arc::new(ctx), "call ping").await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unloaded_executor_does_not_fall_back() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::new(AtomicUsize::new(0))));
    tools.unload_executor();
    let provider = ScriptedProvider::new(vec![text_chunks("should not run")]);
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        session,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-unload").expect("id"),
    );
    let mut stream = Box::pin(girder_core::run(
        Arc::new(ctx),
        "hello",
        CancellationToken::new(),
    ));
    let mut failed = false;
    while let Some(step) = stream.next().await {
        if step.is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "an unloaded executor must refuse the turn");
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn inbox_splice_persists_without_an_explicit_flush() {
    let session = Arc::new(MemorySession::new());
    let agent = Arc::new(Agent::new(AgentSpec::root(
        SessionId::new("inbox-auto").expect("session"),
        AgentOptions::new("test", "model"),
    )));
    agent.bind_handle();
    agent.bind_session(Arc::clone(&session) as Arc<dyn Session>);
    agent.followup(ChatMessage::user(
        MessageId::new("auto-1").expect("id"),
        "persist me",
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        if session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::InboxSpliced { .. }))
        {
            break;
        }
        if std::time::Instant::now() >= deadline {
            panic!("inbox splice was not persisted: {:?}", session.events());
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn preset_ptc_selects_the_exclusive_executor() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::new(AtomicUsize::new(0))));
    register_run_code_tool(&tools);
    girder_core::preset::agent_presets::remember("agent-preset-ptc", "ptc");
    let provider = ScriptedProvider::new(vec![text_chunks("ok")]);
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        session,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-preset-ptc").expect("id"),
    );
    drain(Arc::new(ctx), "hello").await;
    girder_core::preset::agent_presets::forget("agent-preset-ptc");
    let request = provider.requests().into_iter().next().expect("request");
    let names: Vec<_> = request.tools.iter().map(|tool| tool.name.clone()).collect();
    assert_eq!(names, vec!["run_code".to_owned()], "{names:?}");
}

#[tokio::test]
async fn later_section_admission_keeps_earlier_instructions_in_history() {
    let provider = ScriptedProvider::new(vec![text_chunks("one"), text_chunks("two")]);
    let session = Arc::new(MemorySession::new());
    let mut ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-sections").expect("id"),
    );
    ctx.max_turns = 2;
    drain(Arc::new(ctx), "hello").await;
    let first = provider.requests()[0]
        .messages
        .iter()
        .find(|message| message.role == girder_core::Role::System)
        .map(|message| {
            message
                .content
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<String>()
        })
        .unwrap_or_default();
    assert!(
        first.contains("You are"),
        "derived history must carry the assembled prompt: {first}"
    );
    let system_events = session
        .events()
        .iter()
        .filter(|event| matches!(event, SessionEvent::SystemMessage { .. }))
        .count();
    assert!(system_events >= 1, "system/message must be admitted");
}

#[test]
fn derived_history_keeps_incremental_system_updates() {
    let first = ChatMessage::new(
        MessageId::new("sys-1").expect("id"),
        girder_core::ChatRole::System,
        girder_core::MessageSource::SystemPrompt {
            reset: true,
            complete: false,
            sections: Some(vec![girder_core::SystemPromptSection {
                name: "identity".to_owned(),
                state: Some("active".to_owned()),
                content_index: Some(0),
                order: Some(-1000),
                notice_index: Vec::new(),
            }]),
        },
        vec![ContentBlock::Text {
            text: "You are Girder.".to_owned(),
        }],
    );
    let second = ChatMessage::new(
        MessageId::new("sys-2").expect("id"),
        girder_core::ChatRole::System,
        girder_core::MessageSource::SystemPrompt {
            reset: false,
            complete: false,
            sections: Some(vec![girder_core::SystemPromptSection {
                name: "policy".to_owned(),
                state: Some("active".to_owned()),
                content_index: Some(0),
                order: Some(500),
                notice_index: Vec::new(),
            }]),
        },
        vec![ContentBlock::Text {
            text: "Follow policy.".to_owned(),
        }],
    );
    let events = vec![
        SessionEvent::SystemMessage {
            turn: 1,
            step: 1,
            message: first,
        },
        SessionEvent::UserMessage {
            message: ChatMessage::user(MessageId::new("u-1").expect("id"), "hello"),
        },
        SessionEvent::SystemMessage {
            turn: 1,
            step: 2,
            message: second,
        },
    ];
    let derived = girder_core::session::model_messages(&events);
    let systems: Vec<_> = derived
        .iter()
        .filter(|message| message.role == girder_core::Role::System)
        .collect();
    assert_eq!(systems.len(), 2, "{derived:?}");
    assert_eq!(derived[0].role, girder_core::Role::System);
    assert_eq!(derived[2].role, girder_core::Role::System);
}

#[test]
fn complete_admission_folds_the_complete_flag() {
    let mut registry = girder_core::core::system_prompt::Registry::new();
    registry.section(
        girder_core::core::system_prompt::SectionSpec::new("only", 0, "Complete instructions.")
            .complete(),
    );
    let mut committed = girder_core::PromptCommittedSections::default();
    let events = registry.system_updates(1, 1, &mut committed).unwrap();
    assert!(!events.is_empty());
    let folded = girder_core::core::system_prompt::fold_admissions(&events);
    assert!(folded.complete, "{folded:?}");
}

#[tokio::test]
async fn tool_name_changes_write_developer_messages() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ping_tool(Arc::new(AtomicUsize::new(0))));
    let provider = ScriptedProvider::new(vec![text_chunks("one"), text_chunks("two")]);
    let session = Arc::new(MemorySession::new());
    let ctx = Arc::new(LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-tools").expect("id"),
    ));
    drain(Arc::clone(&ctx), "hello").await;
    tools.register(ToolDefinition::new(
        "pong",
        "returns pong",
        serde_json::json!({"type": "object"}),
        Arc::new(|_args, _ctx| Box::pin(async move { Ok(ToolResult::text("pong")) })),
    ));
    drain(ctx, "again").await;
    let developer = session.events().into_iter().find_map(|event| match event {
        SessionEvent::DeveloperMessage { message, .. } => Some(message),
        _ => None,
    });
    let message = developer.expect("tool addition must write developer/message");
    assert!(
        message.content.iter().any(|block| matches!(
            block,
            ContentBlock::ToolAddition { tool_name } if tool_name == "pong"
        )),
        "{message:?}"
    );
}

#[test]
fn bare_agent_persists_inbox_when_a_session_is_bound() {
    let session = Arc::new(MemorySession::new());
    let agent = Agent::new(AgentSpec::root(
        SessionId::new("bare-inbox").expect("session"),
        AgentOptions::new("test", "model"),
    ));
    agent.bind_session(Arc::clone(&session) as Arc<dyn Session>);
    agent.followup(ChatMessage::user(
        MessageId::new("q-bare").expect("id"),
        "persist without a bound handle",
    ));
    assert!(
        session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::InboxSpliced { .. })),
        "{:?}",
        session.events()
    );
}

#[test]
fn empty_assistant_messages_stay_out_of_derived_history() {
    let events = vec![
        SessionEvent::UserMessage {
            message: ChatMessage::user(MessageId::new("u-empty").expect("id"), "go"),
        },
        SessionEvent::AssistantMessage {
            message: ChatMessage::new(
                MessageId::new("a-empty").expect("id"),
                girder_core::session::message::Role::Assistant,
                girder_core::session::message::MessageSource::Model {
                    provider: "test".to_owned(),
                    model: "model".to_owned(),
                    replay_state: None,
                },
                Vec::new(),
            ),
        },
    ];
    let derived = girder_core::session::derive_messages(&events);
    assert_eq!(derived.len(), 1);
    assert_eq!(derived[0].role, girder_core::Role::User);
}

#[test]
fn derived_request_messages_are_a_detached_snapshot() {
    let events = vec![SessionEvent::UserMessage {
        message: ChatMessage::user(MessageId::new("u-freeze").expect("id"), "original"),
    }];
    let mut derived = girder_core::session::derive_messages(&events);
    let frozen = derived.clone();
    derived[0].content = vec![ContentBlock::Text {
        text: "mutated".to_owned(),
    }];
    assert_eq!(
        frozen[0].content,
        vec![ContentBlock::Text {
            text: "original".to_owned(),
        }]
    );
}

#[tokio::test]
async fn assemble_waterfall_rewrites_sections_before_admission() {
    let provider = ScriptedProvider::new(vec![text_chunks("ok")]);
    let session = Arc::new(MemorySession::new());
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall_scoped::<girder_core::core::agent_loop::SystemPromptAssemble, _>(
        "rewrite-section",
        Order::Append,
        agent_scope("agent-sections"),
        |args, next| {
            Box::pin(async move {
                let mut next_args = next().await;
                if let Some(section) = next_args
                    .sections
                    .iter_mut()
                    .find(|section| section.name == "deployment:persona-prefix")
                {
                    section.text = "Rewritten section.".to_owned();
                } else {
                    next_args.sections.push(
                        girder_core::core::system_prompt::AssembledSection {
                            name: "deployment:persona-prefix".to_owned(),
                            order: 0,
                            text: "Rewritten section.".to_owned(),
                            interpolate: true,
                            complete: false,
                            replacement: None,
                            retirement: None,
                            retire: false,
                        },
                    );
                }
                let _ = args;
                next_args
            })
        },
    );
    let ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::clone(&bus),
        "test-model",
        AgentId::new("agent-sections").expect("id"),
    );
    drain(Arc::new(ctx), "hello").await;
    let request = provider.requests().into_iter().next().expect("request");
    let system = request
        .messages
        .iter()
        .filter(|message| message.role == girder_core::Role::System)
        .flat_map(|message| {
            message.content.iter().filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        system.contains("Rewritten section."),
        "waterfall must rewrite a section before admission: {system}"
    );
}

#[tokio::test]
async fn deferred_tools_stay_off_an_unsupported_route() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(
        ToolDefinition::new(
            "search",
            "Search",
            serde_json::json!({"type": "object"}),
            Arc::new(|_args, _ctx| Box::pin(async move { Ok(ToolResult::text("hit")) })),
        )
        .deferred(),
    );
    let provider = ScriptedProvider::new(vec![text_chunks("ok")]);
    let session = Arc::new(MemorySession::new());
    let ctx = LoopContext::new(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&tools) as Arc<dyn ToolRegistryView>,
        Arc::clone(&session) as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-defer").expect("id"),
    );
    drain(Arc::new(ctx), "hello").await;
    let request = provider.requests().into_iter().next().expect("request");
    assert!(
        request
            .tools
            .iter()
            .any(|tool| tool.name == "search" && !tool.defer_loading),
        "a route with no tool-update mode must receive immediate tools: {:?}",
        request.tools
    );
    assert!(
        request
            .messages
            .iter()
            .all(|message| message.role != girder_core::Role::Developer),
        "{:?}",
        request.messages
    );
}
