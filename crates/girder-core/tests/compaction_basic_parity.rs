//! Host behavior of `packages/compaction/*` that does not depend on Cordis.
//!
//! Token pressure, fail-closed summaries, the shrink check, event fields, `/compact` sentences,
//! prune-on-pressure, image-offload indexes, overflow retry, and model-switch preservation.

use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use girder_core::compaction::basic::{
    self, BUSY_TEXT, CANCELLED_TEXT, CHANGED_TEXT, CompactEnv, CompactKind, CompactMode,
    HEADROOM_TOKENS, ManualOutcome, NO_COMPACTABLE_HISTORY, PERSISTENCE_FAILED_TEXT,
    SUMMARY_FAILED_TEXT,
};
use girder_core::{
    Agent, AgentId, AgentOptions, AgentSpec, BoxFut, CancellationToken, ChunkStream,
    CompactionPolicy, ContentBlock, EventBus, FinishReason, ImageContentRef, LlmError, LlmProvider,
    LlmRequest, LoopContext, LoopError, MemorySession, Message, Order, Role, Session, SessionError,
    SessionEvent, SessionId, StreamChunk, ToolCallId, ToolRegistry, ToolRegistryView, Waterfall,
};

const WINDOW: u64 = 100_000;

fn long(prefix: &str, chars: usize) -> String {
    let mut text = prefix.to_owned();
    text.push(' ');
    text.extend(std::iter::repeat('x').take(chars));
    text
}

fn ok_chunks(text: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::TextDelta {
            index: 0,
            text: text.to_owned(),
        },
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    ]
}

struct Script {
    replies: Mutex<Vec<Result<Vec<StreamChunk>, LlmError>>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl Script {
    fn new(replies: Vec<Result<Vec<StreamChunk>, LlmError>>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies),
            requests: Mutex::new(Vec::new()),
        })
    }
}

impl LlmProvider for Script {
    fn stream(
        &self,
        request: LlmRequest,
        _cancel: CancellationToken,
    ) -> BoxFut<Result<ChunkStream, LlmError>> {
        self.requests.lock().expect("requests").push(request);
        let reply = self
            .replies
            .lock()
            .expect("replies")
            .pop()
            .unwrap_or_else(|| Ok(ok_chunks("ok")));
        Box::pin(async move {
            reply.map(|chunks| Box::pin(futures::stream::iter(chunks)) as ChunkStream)
        })
    }
}

fn provider(script: &Arc<Script>) -> Arc<dyn LlmProvider> {
    Arc::clone(script) as Arc<dyn LlmProvider>
}

fn env<'a>(
    session: &'a dyn Session,
    script: &Arc<Script>,
    mode: CompactMode,
    require_below: bool,
    window: Option<u64>,
) -> CompactEnv<'a> {
    CompactEnv {
        session,
        provider: provider(script),
        provider_name: "deepseek".to_owned(),
        model: "summary-model".to_owned(),
        tools: Vec::new(),
        system_prompt: Some("system contract".to_owned()),
        tool_update: None,
        cancel: CancellationToken::new(),
        turn: Some(3),
        window,
        reserved_completion: 0,
        mode,
        require_below,
        session_handle: None,
        bus: None,
        scope: None,
    }
}

async fn seed(session: &MemorySession, rows: &[(&str, String)]) {
    for (id, text) in rows {
        session
            .append(SessionEvent::user_text(id, text.clone()))
            .await
            .expect("seed");
    }
}

async fn messages_of(session: &MemorySession) -> Vec<Message> {
    girder_core::session::model_messages(&session.replay().await.expect("replay"))
}

#[test]
fn resolve_spec_matches_the_upstream_ratios() {
    let spec = basic::resolve_spec(200_000, 0).expect("window");
    assert_eq!(spec.threshold_tokens, 134_464);
    assert_eq!(spec.retain_tokens, 32_000);
    assert_eq!(u64::from(spec.max_tokens), HEADROOM_TOKENS);
    assert!(basic::resolve_spec(0, 0).is_err());
}

#[tokio::test]
async fn token_pressure_does_not_compact_below_the_threshold() {
    let session = MemorySession::new();
    seed(&session, &[("a", "short note".to_owned())]).await;
    let script = Script::new(vec![]);
    let mut messages = messages_of(&session).await;
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Pressure,
            false,
            Some(WINDOW),
        ),
        &mut messages,
    )
    .await;
    assert_eq!(status.kind, CompactKind::Idle);
    assert!(!status.pruned);
    assert!(script.requests.lock().expect("requests").is_empty());
    assert!(session.events().iter().all(|event| !matches!(
        event,
        SessionEvent::CompactionStart { .. } | SessionEvent::CompactionPrune { .. }
    )));
}

#[tokio::test]
async fn token_pressure_writes_the_upstream_event_shape_and_keeps_the_tail() {
    let session = MemorySession::new();
    seed(
        &session,
        &[
            ("drop-me", long("drop-body", 90_000)),
            ("keep-tail", long("tail-body", 80_000)),
        ],
    )
    .await;
    let script = Script::new(vec![Ok(ok_chunks("checkpoint body"))]);
    let mut messages = messages_of(&session).await;
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Pressure,
            false,
            Some(WINDOW),
        ),
        &mut messages,
    )
    .await;
    assert_eq!(status.kind, CompactKind::Compacted, "{status:?}");
    let texts: Vec<String> = messages
        .iter()
        .map(|message| match &message.content[0] {
            ContentBlock::Text { text } => text.clone(),
            other => format!("{other:?}"),
        })
        .collect();
    assert!(texts[0].contains("checkpoint body"), "{texts:?}");
    assert!(texts[0].contains("<compacted-summary>"), "{texts:?}");
    assert!(texts.last().unwrap().contains("tail-body"), "{texts:?}");
    assert!(!texts.iter().any(|text| text.contains("drop-body")));

    let request = script
        .requests
        .lock()
        .expect("requests")
        .pop()
        .expect("call");
    assert_eq!(request.purpose.as_deref(), Some("compaction"));
    assert_eq!(
        request.max_tokens,
        Some(u32::try_from(HEADROOM_TOKENS).unwrap())
    );
    assert!(
        request.system_prompt.is_none(),
        "summary calls derive system from history: {:?}",
        request.system_prompt
    );
    assert_eq!(
        request.messages.first().map(|message| message.role),
        Some(girder_core::Role::System)
    );
    assert!(
        request.messages.first().is_some_and(|message| {
            message.content.iter().any(
                |block| matches!(block, ContentBlock::Text { text } if text == "system contract"),
            )
        }),
        "{:?}",
        request.messages
    );
    assert!(
        request
            .messages
            .last()
            .unwrap()
            .content
            .iter()
            .any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("compaction engine"))
            })
    );

    let events = session.events();
    let start = events.iter().find_map(|event| match event {
        SessionEvent::CompactionStart {
            turn,
            compaction_id,
            ..
        } => Some((compaction_id.clone(), *turn)),
        _ => None,
    });
    let (id, turn) = start.expect("start");
    assert_eq!(turn, Some(3));
    let summary = events.iter().find_map(|event| match event {
        SessionEvent::CompactionSummary {
            provider,
            model,
            shadowed_seqs,
            shadowed_token_count,
            text,
            ..
        } => Some((
            provider.clone(),
            model.clone(),
            shadowed_seqs.clone(),
            *shadowed_token_count,
            text.clone(),
        )),
        _ => None,
    });
    let (provider, model, seqs, tokens, text) = summary.expect("summary");
    assert_eq!(provider.as_deref(), Some("deepseek"));
    assert_eq!(model.as_deref(), Some("summary-model"));
    assert_eq!(seqs, vec!["drop-me".to_owned()]);
    assert!(tokens.unwrap_or(0) > 0);
    let encoded = serde_json::to_value(
        events
            .iter()
            .find(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
            .expect("summary event"),
    )
    .expect("json");
    assert_eq!(encoded["type"], "compaction/summary");
    assert_eq!(encoded["compactionId"], id);
    assert_eq!(encoded["provider"], "deepseek");
    assert_eq!(encoded["model"], "summary-model");
    assert_eq!(encoded["shadowedSeqs"], serde_json::json!(["drop-me"]));
    assert!(encoded["shadowedTokenCount"].as_u64().unwrap_or(0) > 0);
    assert!(
        encoded["summary"]
            .as_str()
            .unwrap()
            .contains("checkpoint body")
    );
    assert!(text.contains("<compacted-summary>"));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::CompactionEnd {
            error: None,
            turn: Some(3),
            ..
        }
    )));
}

#[tokio::test]
async fn a_summary_error_leaves_the_surface_and_records_end_error() {
    let session = MemorySession::new();
    seed(
        &session,
        &[
            ("drop-me", long("drop-body", 90_000)),
            ("keep-tail", long("tail-body", 80_000)),
        ],
    )
    .await;
    let script = Script::new(vec![Err(LlmError::Provider("summarizer down".to_owned()))]);
    let mut messages = messages_of(&session).await;
    let original = messages.clone();
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Pressure,
            false,
            Some(WINDOW),
        ),
        &mut messages,
    )
    .await;
    assert!(
        matches!(status.kind, CompactKind::Stopped { .. }),
        "{status:?}"
    );
    assert_eq!(messages, original);
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
    let error = session.events().iter().find_map(|event| match event {
        SessionEvent::CompactionEnd { error, .. } => error.clone(),
        _ => None,
    });
    let error = error.unwrap_or_default();
    assert!(error.contains("summarizer down"), "{error}");
}

#[test]
fn a_framed_summary_that_is_not_smaller_is_refused() {
    let region = vec![Message::new(
        Role::User,
        vec![ContentBlock::Text {
            text: "tiny".to_owned(),
        }],
    )];
    let error = basic::must_shrink("still tiny", &region).expect_err("shrink");
    assert!(error.contains("not smaller"), "{error}");
}

#[tokio::test]
async fn must_shrink_failure_does_not_replace_the_surface() {
    let session = MemorySession::new();
    seed(
        &session,
        &[
            ("a", "tiny-left".to_owned()),
            ("b", "tiny-right".to_owned()),
        ],
    )
    .await;
    let script = Script::new(vec![Ok(ok_chunks("not smaller"))]);
    let mut messages = messages_of(&session).await;
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Messages(CompactionPolicy::new(1, 1)),
            false,
            None,
        ),
        &mut messages,
    )
    .await;
    assert!(
        matches!(status.kind, CompactKind::Stopped { .. }),
        "{status:?}"
    );
    assert_eq!(messages.len(), 2);
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
}

#[tokio::test]
async fn manual_compact_uses_the_fixed_sentences() {
    let session = MemorySession::new();
    let empty = basic::run_manual(
        &session,
        None,
        "deepseek",
        "m",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        empty,
        ManualOutcome::Success {
            text: NO_COMPACTABLE_HISTORY.to_owned()
        }
    );

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let outcome = basic::run_manual(
        &session,
        None,
        "deepseek",
        "m",
        Vec::new(),
        cancelled,
        false,
    )
    .await;
    assert_eq!(
        outcome,
        ManualOutcome::Failure {
            code: "cancelled",
            text: CANCELLED_TEXT.to_owned()
        }
    );

    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("turn");
    let busy = basic::run_manual(
        &session,
        None,
        "deepseek",
        "m",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        busy,
        ManualOutcome::Failure {
            code: "busy",
            text: BUSY_TEXT.to_owned()
        }
    );
}

#[tokio::test]
async fn manual_compact_reports_summary_changed_and_success() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::user_text("drop-me", long("drop-body", 8_000)))
        .await
        .expect("row");
    session
        .append(SessionEvent::user_text("keep-me", "tail".to_owned()))
        .await
        .expect("row");
    let missing = basic::run_manual(
        session.as_ref(),
        None,
        "deepseek",
        "m",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        missing,
        ManualOutcome::Failure {
            code: "summary",
            text: SUMMARY_FAILED_TEXT.to_owned()
        }
    );
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );

    let moved = Arc::clone(&session);
    let changer = Arc::new(Script {
        replies: Mutex::new(vec![Ok(ok_chunks("checkpoint body"))]),
        requests: Mutex::new(Vec::new()),
    });
    let changer_session = Arc::clone(&moved);
    // The summarizer appends a row before returning, so the selected span moves.
    struct Mover {
        inner: Arc<Script>,
        session: Arc<MemorySession>,
    }
    impl LlmProvider for Mover {
        fn stream(
            &self,
            request: LlmRequest,
            cancel: CancellationToken,
        ) -> BoxFut<Result<ChunkStream, LlmError>> {
            let session = Arc::clone(&self.session);
            let inner = self.inner.stream(request, cancel);
            Box::pin(async move {
                session
                    .append(SessionEvent::UserRecall {
                        message_id: "drop-me".to_owned(),
                    })
                    .await
                    .expect("move");
                inner.await
            })
        }
    }
    let outcome = basic::run_manual(
        session.as_ref(),
        Some(Arc::new(Mover {
            inner: changer,
            session: changer_session,
        })),
        "deepseek",
        "summary-model",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        outcome,
        ManualOutcome::Failure {
            code: "changed",
            text: CHANGED_TEXT.to_owned()
        }
    );

    let fresh = MemorySession::new();
    fresh
        .append(SessionEvent::user_text("drop-me", long("drop-body", 8_000)))
        .await
        .expect("row");
    fresh
        .append(SessionEvent::user_text("keep-me", "tail".to_owned()))
        .await
        .expect("row");
    let script = Script::new(vec![Ok(ok_chunks("checkpoint body"))]);
    let outcome = basic::run_manual(
        &fresh,
        Some(provider(&script)),
        "deepseek",
        "summary-model",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    let ManualOutcome::Success { text } = outcome else {
        panic!("expected success, got {outcome:?}");
    };
    assert!(text.starts_with("Compacted 1 history items (~"), "{text}");
    assert!(text.ends_with("tokens)."), "{text}");
}

struct FlushFail {
    inner: MemorySession,
}

impl Session for FlushFail {
    fn append(&self, event: SessionEvent) -> BoxFut<Result<(), SessionError>> {
        self.inner.append(event)
    }
    fn replay(&self) -> BoxFut<Result<Vec<SessionEvent>, SessionError>> {
        self.inner.replay()
    }
    fn flush(&self) -> BoxFut<Result<(), SessionError>> {
        Box::pin(async { Err(SessionError::Io(std::io::Error::other("disk"))) })
    }
}

#[tokio::test]
async fn manual_compact_reports_persistence_when_the_checkpoint_will_not_sync() {
    let session = FlushFail {
        inner: MemorySession::new(),
    };
    session
        .append(SessionEvent::user_text("drop-me", long("drop-body", 8_000)))
        .await
        .expect("row");
    session
        .append(SessionEvent::user_text("keep-me", "tail".to_owned()))
        .await
        .expect("row");
    let script = Script::new(vec![Ok(ok_chunks("checkpoint body"))]);
    let outcome = basic::run_manual(
        &session,
        Some(provider(&script)),
        "deepseek",
        "summary-model",
        Vec::new(),
        CancellationToken::new(),
        false,
    )
    .await;
    assert_eq!(
        outcome,
        ManualOutcome::Failure {
            code: "persistence",
            text: PERSISTENCE_FAILED_TEXT.to_owned()
        }
    );
    assert!(
        session
            .inner
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
}

#[tokio::test]
async fn prune_is_durable_only_under_pressure_and_records_the_shadow_price() {
    let session = MemorySession::new();
    let id = ToolCallId::new("call-1").expect("id");
    session
        .append(SessionEvent::ToolResult {
            id: id.clone(),
            content: vec![ContentBlock::Text {
                text: "y".repeat(9_000),
            }],
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .expect("tool");
    let script = Script::new(vec![Err(LlmError::Provider("summarizer down".to_owned()))]);
    let mut quiet = messages_of(&session).await;
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Pressure,
            false,
            Some(WINDOW),
        ),
        &mut quiet,
    )
    .await;
    assert_eq!(status.kind, CompactKind::Idle);
    assert!(!status.pruned);
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionPrune { .. }))
    );

    session
        .append(SessionEvent::user_text("bulk", long("bulk", 140_000)))
        .await
        .expect("bulk");
    let mut messages = messages_of(&session).await;
    let status = basic::compact_messages(
        env(
            &session,
            &script,
            CompactMode::Pressure,
            false,
            Some(WINDOW),
        ),
        &mut messages,
    )
    .await;
    assert!(status.pruned, "{status:?}");
    assert!(
        matches!(status.kind, CompactKind::Stopped { .. }),
        "{status:?}"
    );
    let prune = session.events().iter().find_map(|event| match event {
        SessionEvent::CompactionPrune {
            shadowed_seqs,
            shadowed_token_count,
            ..
        } => Some((shadowed_seqs.clone(), *shadowed_token_count)),
        _ => None,
    });
    let (seqs, tokens) = prune.expect("prune");
    assert_eq!(seqs, vec!["call-1".to_owned()]);
    assert!(tokens > 0);
    let visible = girder_core::session::visible_turns(&session.events());
    let tool = visible
        .iter()
        .find(|turn| turn.key == "call-1")
        .expect("tool");
    let shown = match &tool.message.content[0] {
        ContentBlock::Text { text } => text.clone(),
        other => panic!("text block, got {other:?}"),
    };
    assert!(shown.contains("tool result middle pruned"), "{shown}");
    assert!(shown.chars().count() < 9_000);
}

#[test]
fn image_offload_records_seq_and_indexes_and_ignores_a_bare_code() {
    assert_eq!(basic::image_offload_request("IMAGE_OFFLOAD_REQUIRED"), None);
    assert_eq!(
        basic::image_offload_request("IMAGE_OFFLOAD_REQUIRED offload_images=2"),
        Some(2)
    );
    let mut messages = vec![
        Message::new(
            Role::User,
            vec![
                ContentBlock::Image {
                    attachment: ImageContentRef::id_only("sha256:one"),
                },
                ContentBlock::Image {
                    attachment: ImageContentRef::id_only("sha256:two"),
                },
            ],
        ),
        Message::new(
            Role::Assistant,
            vec![ContentBlock::Image {
                attachment: ImageContentRef::id_only("sha256:answer"),
            }],
        ),
    ];
    let targets =
        girder_core::session::content_projection::offload_oldest_image_targets(&mut messages, 1);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].seq, 0);
    assert_eq!(targets[0].image_indexes, vec![0]);
    assert_eq!(targets[0].attachments, vec!["sha256:one".to_owned()]);
    assert!(matches!(messages[1].content[0], ContentBlock::Image { .. }));
}

async fn seeded_image_pressure() -> Arc<MemorySession> {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::UserMessage {
            message: girder_core::session::message::Message::new(
                girder_core::MessageId::new("drop-me").expect("id"),
                girder_core::session::message::Role::User,
                girder_core::session::message::MessageSource::User {
                    form: None,
                    rpc_id: None,
                    client_time_zone: None,
                },
                vec![
                    ContentBlock::Image {
                        attachment: ImageContentRef::id_only("sha256:one"),
                    },
                    ContentBlock::Text {
                        text: long("drop-body", 90_000),
                    },
                ],
            ),
        })
        .await
        .expect("image");
    session
        .append(SessionEvent::user_text(
            "keep-tail",
            long("tail-body", 80_000),
        ))
        .await
        .expect("tail");
    session
}

fn offload_then_checkpoint() -> Arc<Script> {
    Script::new(vec![
        Ok(ok_chunks("checkpoint body")),
        Err(LlmError::Provider(
            "IMAGE_OFFLOAD_REQUIRED offload_images=1".to_owned(),
        )),
    ])
}

fn image_env<'a>(
    session: &'a Arc<MemorySession>,
    script: &Arc<Script>,
    bus: Option<Arc<EventBus>>,
    scope: Option<girder_core::ScopeKey>,
) -> CompactEnv<'a> {
    let mut environment = env(
        session.as_ref(),
        script,
        CompactMode::Pressure,
        false,
        Some(WINDOW),
    );
    environment.session_handle = Some(Arc::clone(session) as Arc<dyn Session>);
    environment.bus = bus;
    environment.scope = scope;
    environment
}

async fn compact_image(
    session: &Arc<MemorySession>,
    script: &Arc<Script>,
    bus: Option<Arc<EventBus>>,
    scope: Option<girder_core::ScopeKey>,
) -> basic::CompactStatus {
    let mut messages = messages_of(session.as_ref()).await;
    basic::compact_messages(image_env(session, script, bus, scope), &mut messages).await
}

fn offload_targets(
    session: &MemorySession,
) -> Option<Vec<girder_core::session::ImageOffloadTarget>> {
    session.events().into_iter().find_map(|event| match event {
        SessionEvent::ImageOffload { targets, .. } => Some(targets),
        _ => None,
    })
}

#[tokio::test]
async fn summary_failure_offloads_images_and_retries_once() {
    assert_eq!(
        basic::CompactionSummaryError::NAME,
        "compaction/summary-error"
    );
    let scope = Some(girder_core::agent_scope("summary-agent"));

    let closed_session = seeded_image_pressure().await;
    let closed_script = offload_then_checkpoint();
    let closed = compact_image(
        &closed_session,
        &closed_script,
        Some(Arc::new(EventBus::new())),
        scope,
    )
    .await;
    assert!(
        matches!(closed.kind, CompactKind::Stopped { .. }),
        "no listener is the terminal false: {closed:?}"
    );
    assert_eq!(closed_script.requests.lock().expect("requests").len(), 1);
    assert!(offload_targets(closed_session.as_ref()).is_none());

    let session = seeded_image_pressure().await;
    let script = offload_then_checkpoint();
    let bus = Arc::new(EventBus::new());
    let observed = Arc::new(Mutex::new(Vec::new()));
    let slot = Arc::clone(&observed);
    bus.on_waterfall::<basic::CompactionSummaryError, _>(
        "observe",
        Order::Prepend,
        move |args, next| {
            slot.lock()
                .expect("observed")
                .push((args.source_keys.clone(), args.error.offload_images));
            next()
        },
    );
    basic::register_summary_image_offload(bus.as_ref());
    let status = compact_image(&session, &script, Some(Arc::clone(&bus)), scope).await;
    assert_eq!(status.kind, CompactKind::Compacted, "{status:?}");
    assert_eq!(script.requests.lock().expect("requests").len(), 2);
    let targets = offload_targets(session.as_ref()).expect("offload");
    assert_eq!(targets[0].seq, 0);
    assert_eq!(targets[0].image_indexes, vec![0]);
    let seen = observed.lock().expect("observed").clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].0.first().map(String::as_str), Some("drop-me"));
    assert_eq!(seen[0].1, Some(1));
}

#[tokio::test]
async fn summary_error_waterfall_lets_a_listener_recover_or_refuse() {
    let session = seeded_image_pressure().await;
    let script = offload_then_checkpoint();
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall::<basic::CompactionSummaryError, _>(
        "refuse",
        Order::Prepend,
        |_args, _next| Box::pin(async { false }),
    );
    basic::register_summary_image_offload(bus.as_ref());
    let refused = compact_image(&session, &script, Some(bus), None).await;
    assert!(
        matches!(refused.kind, CompactKind::Stopped { .. }),
        "a listener that returns false vetoes image offload: {refused:?}"
    );
    assert_eq!(script.requests.lock().expect("requests").len(), 1);
    assert!(offload_targets(session.as_ref()).is_none());

    let session = seeded_image_pressure().await;
    let script = offload_then_checkpoint();
    let bus = Arc::new(EventBus::new());
    bus.on_waterfall::<basic::CompactionSummaryError, _>(
        "recover",
        Order::Append,
        |_args, _next| Box::pin(async { true }),
    );
    let recovered = compact_image(&session, &script, Some(bus), None).await;
    assert_eq!(recovered.kind, CompactKind::Compacted, "{recovered:?}");
    assert_eq!(script.requests.lock().expect("requests").len(), 2);
    assert!(offload_targets(session.as_ref()).is_none());
}

fn loop_context(
    session: Arc<MemorySession>,
    provider: Arc<dyn LlmProvider>,
    agent: Option<Arc<Agent>>,
) -> Arc<LoopContext> {
    let mut context = LoopContext::new(
        provider,
        Arc::new(ToolRegistry::new()) as Arc<dyn ToolRegistryView>,
        session,
        Arc::new(EventBus::new()),
        "old-model",
        AgentId::new("agent-1").expect("id"),
    );
    context.compaction = Some(CompactionPolicy::token_pressure());
    context.context_window = Some(WINDOW);
    context.provider_name = Some("old".to_owned());
    if let Some(agent) = agent {
        context = context.with_agent(agent);
    }
    Arc::new(context)
}

async fn drive(context: Arc<LoopContext>) -> Vec<Result<girder_core::LoopStep, LoopError>> {
    let mut stream = std::pin::pin!(girder_core::run(
        context,
        "continue",
        CancellationToken::new()
    ));
    let mut steps = Vec::new();
    while let Some(step) = stream.next().await {
        steps.push(step);
    }
    steps
}

#[tokio::test]
async fn the_loop_compacts_on_token_pressure_and_not_on_a_short_history() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::user_text("a", "short"))
        .await
        .expect("row");
    let script = Script::new(vec![Ok(ok_chunks("answer"))]);
    let steps = drive(loop_context(session, provider(&script), None)).await;
    assert!(steps.iter().all(|step| step.is_ok()), "{steps:?}");
    let purposes: Vec<_> = script
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|request| request.purpose.clone())
        .collect();
    assert_eq!(purposes, vec![None]);

    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::user_text(
            "drop-me",
            long("drop-body", 90_000),
        ))
        .await
        .expect("row");
    session
        .append(SessionEvent::user_text(
            "keep-tail",
            long("tail-body", 80_000),
        ))
        .await
        .expect("row");
    let script = Script::new(vec![
        Ok(ok_chunks("answer")),
        Ok(ok_chunks("checkpoint body")),
    ]);
    let steps = drive(loop_context(Arc::clone(&session), provider(&script), None)).await;
    assert!(steps.iter().all(|step| step.is_ok()), "{steps:?}");
    let purposes: Vec<_> = script
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|request| request.purpose.clone())
        .collect();
    assert_eq!(purposes, vec![Some("compaction".to_owned()), None]);
    assert!(
        session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
}

#[tokio::test]
async fn a_failed_summary_does_not_fail_an_ordinary_turn() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::user_text(
            "drop-me",
            long("drop-body", 90_000),
        ))
        .await
        .expect("row");
    session
        .append(SessionEvent::user_text(
            "keep-tail",
            long("tail-body", 80_000),
        ))
        .await
        .expect("row");
    let script = Script::new(vec![
        Ok(ok_chunks("answer")),
        Err(LlmError::Provider("summarizer down".to_owned())),
    ]);
    let steps = drive(loop_context(Arc::clone(&session), provider(&script), None)).await;
    assert!(
        steps.iter().all(|step| step.is_ok()),
        "ordinary pressure is fail-closed but the turn continues: {steps:?}"
    );
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
    assert!(
        session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionEnd { error: Some(_), .. }))
    );
}

#[tokio::test]
async fn model_switch_failure_keeps_the_previous_route() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::RequestContext {
            provider: "old".to_owned(),
            model: "old-model".to_owned(),
            context_window: Some(WINDOW),
            system_prompt_update: None,
        })
        .await
        .expect("route");
    session
        .append(SessionEvent::user_text(
            "drop-me",
            long("drop-body", 90_000),
        ))
        .await
        .expect("row");
    session
        .append(SessionEvent::user_text(
            "keep-tail",
            long("tail-body", 80_000),
        ))
        .await
        .expect("row");
    let agent = Arc::new(Agent::new(AgentSpec::root(
        SessionId::new("session-1").expect("id"),
        AgentOptions::new("old", "old-model"),
    )));
    agent
        .select_model(girder_core::ModelSelection::new("new", "new-model"))
        .expect("switch");
    let script = Script::new(vec![
        Err(LlmError::Provider("summarizer down".to_owned())),
        Err(LlmError::Provider("summarizer down".to_owned())),
    ]);
    let steps = drive(loop_context(
        Arc::clone(&session),
        provider(&script),
        Some(Arc::clone(&agent)),
    ))
    .await;
    let error = steps
        .into_iter()
        .find_map(|step| step.err())
        .expect("model switch error");
    let LoopError::Llm(llm) = &error else {
        panic!("expected an llm error, got {error}");
    };
    assert_eq!(
        llm.code(),
        girder_core::llm::extra::MODEL_SWITCH_COMPACTION_FAILED
    );
    assert!(matches!(
        llm,
        LlmError::ModelSwitchCompactionFailed { provider, model, .. }
            if provider == "new" && model == "new-model"
    ));
    let message = error.to_string();
    assert!(
        message.contains("MODEL_SWITCH_COMPACTION_FAILED: Cannot switch to new/new-model"),
        "{message}"
    );
    assert!(
        message.contains("The previous request model is preserved"),
        "{message}"
    );
    let next = agent.next_model().expect("selection");
    assert_eq!(next.provider, "old");
    assert_eq!(next.model, "old-model");
    assert!(
        !session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionSummary { .. }))
    );
}

#[tokio::test]
async fn overflow_prunes_then_retries_when_the_generation_advances() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::ToolResult {
            id: ToolCallId::new("call-1").expect("id"),
            content: vec![ContentBlock::Text {
                text: "y".repeat(20_000),
            }],
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .expect("tool");
    let script = Script::new(vec![
        Ok(ok_chunks("answer")),
        Ok(ok_chunks("checkpoint body")),
        Err(LlmError::Provider("context_length_exceeded".to_owned())),
    ]);
    let steps = drive(loop_context(Arc::clone(&session), provider(&script), None)).await;
    assert!(steps.iter().all(|step| step.is_ok()), "{steps:?}");
    assert!(
        session
            .events()
            .iter()
            .any(|event| matches!(event, SessionEvent::CompactionPrune { .. }))
    );
    assert!(script.requests.lock().expect("requests").len() >= 2);
}

#[tokio::test]
async fn the_loop_offloads_an_image_and_retries_without_spending_a_summary() {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::UserMessage {
            message: girder_core::session::message::Message::new(
                girder_core::MessageId::new("pic").expect("id"),
                girder_core::session::message::Role::User,
                girder_core::session::message::MessageSource::User {
                    form: None,
                    rpc_id: None,
                    client_time_zone: None,
                },
                vec![ContentBlock::Image {
                    attachment: ImageContentRef::id_only("sha256:one"),
                }],
            ),
        })
        .await
        .expect("image");
    let script = Script::new(vec![
        Ok(ok_chunks("answer")),
        Err(LlmError::Provider(
            "IMAGE_OFFLOAD_REQUIRED offload_images=1".to_owned(),
        )),
    ]);
    let steps = drive(loop_context(Arc::clone(&session), provider(&script), None)).await;
    assert!(steps.iter().all(|step| step.is_ok()), "{steps:?}");
    let targets = session.events().iter().find_map(|event| match event {
        SessionEvent::ImageOffload { targets, .. } => Some(targets.clone()),
        _ => None,
    });
    let targets = targets.expect("offload");
    assert!(!targets.is_empty());
    assert_eq!(targets[0].image_indexes, vec![0]);
    let purposes: Vec<_> = script
        .requests
        .lock()
        .expect("requests")
        .iter()
        .map(|request| request.purpose.clone())
        .collect();
    assert_eq!(purposes, vec![None, None]);
}

#[test]
fn a_summary_is_inserted_at_the_shadowed_row_not_in_front_of_the_prefix() {
    let events = vec![
        SessionEvent::user_text("u0", "prefix"),
        SessionEvent::user_text("u1", "middle"),
        SessionEvent::user_text("u2", "tail"),
        SessionEvent::compaction_summary("c1", "summary of the middle", vec!["u1".to_owned()]),
    ];
    let keys: Vec<_> = girder_core::session::visible_turns(&events)
        .into_iter()
        .map(|turn| turn.key)
        .collect();
    assert_eq!(
        keys,
        vec!["u0".to_owned(), "c1".to_owned(), "u2".to_owned()]
    );
}
