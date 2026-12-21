//! Agent-loop wiring for Host request context.
//!
//! Upstream mounts `agent-instructions` and `session-reference` as `agent/pre-step` listeners.
//! These tests drive the real loop and assert the durable, model-visible messages those packages
//! produce.

use std::sync::{Arc, Mutex};

use futures::StreamExt as _;
use girder_core::session::message::{Message as SessionMessage, MessageSource};
use girder_core::{
    AgentId, ContentBlock, EventBus, FinishReason, InstructionLimits, LlmError, LlmProvider,
    LlmRequest, LoopContext, MemorySession, Session, SessionCatalog, SessionEvent,
    SessionHeaderMeta, SqliteSessionCatalog, StreamChunk, TokenUsage, ToolRegistry, format_mention,
    run,
};
use tokio_util::sync::CancellationToken;

struct Capture {
    seen: Mutex<Vec<LlmRequest>>,
}

impl Capture {
    fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }

    fn texts(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .flat_map(|request| {
                request.messages.iter().flat_map(|message| {
                    message.content.iter().filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                })
            })
            .collect()
    }

    fn system_prompts(&self) -> Vec<String> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter_map(|request| {
                if let Some(prompt) = request.system_prompt.clone() {
                    return Some(prompt);
                }
                let text = request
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
                (!text.is_empty()).then_some(text)
            })
            .collect()
    }
}

impl LlmProvider for Capture {
    fn stream(
        &self,
        request: LlmRequest,
        _cancel: CancellationToken,
    ) -> girder_core::BoxFut<Result<girder_core::ChunkStream, LlmError>> {
        self.seen.lock().expect("seen").push(request);
        Box::pin(async move {
            Ok(Box::pin(futures::stream::iter(vec![
                StreamChunk::Usage(TokenUsage {
                    input: 1,
                    output: 1,
                    cached: 0,
                }),
                StreamChunk::BlockStart {
                    index: 0,
                    block_type: "text".to_owned(),
                },
                StreamChunk::TextDelta {
                    index: 0,
                    text: "ok".to_owned(),
                },
                StreamChunk::BlockEnd {
                    index: 0,
                    block: ContentBlock::Text {
                        text: "ok".to_owned(),
                    },
                },
                StreamChunk::Finish {
                    reason: FinishReason::Stop,
                },
            ])) as girder_core::ChunkStream)
        })
    }
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("girder-ctx-loop-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

fn loop_context(
    provider: Arc<dyn LlmProvider>,
    session: Arc<MemorySession>,
    agent: &str,
) -> LoopContext {
    LoopContext::new(
        provider,
        Arc::new(ToolRegistry::new()) as Arc<dyn girder_core::ToolRegistryView>,
        session as Arc<dyn Session>,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new(agent).expect("id"),
    )
}

async fn drive(
    context: Arc<LoopContext>,
    prompt: String,
) -> Vec<Result<girder_core::LoopStep, girder_core::LoopError>> {
    run(context, prompt, CancellationToken::new())
        .collect()
        .await
}

#[tokio::test]
async fn the_first_request_carries_a_durable_instruction_baseline() {
    let dir = scratch("instr");
    std::fs::create_dir_all(dir.join(".git")).expect("git");
    std::fs::write(dir.join("AGENTS.md"), "prefer small diffs").expect("agents");
    let capture = Arc::new(Capture::new());
    let session = Arc::new(MemorySession::new());
    let mut context = loop_context(
        Arc::clone(&capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "agent-instr",
    );
    context.working_directory = Some(Arc::new(tokio::sync::Mutex::new(
        girder_core::shell::working_dir::WorkingDirectory::new(dir.display().to_string())
            .expect("cwd"),
    )));
    context.instruction_limits = InstructionLimits {
        include_global: false,
        ..InstructionLimits::default()
    };
    let steps = drive(Arc::new(context), "hello".to_owned()).await;
    assert!(steps.iter().all(Result::is_ok), "{steps:?}");
    let texts = capture.texts();
    assert!(
        texts.iter().any(|text| text.contains("<system-reminder>")
            && text.contains("Instructions from:")
            && text.contains("prefer small diffs")),
        "{texts:?}"
    );
    let events = session.replay().await.expect("replay");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::UserMessage { message }
            if matches!(
                message.source,
                MessageSource::AgentInstructions { baseline: true, .. }
            )
    )));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_session_mention_is_rewritten_and_snapshotted() {
    let root = scratch("sref");
    let catalog = SqliteSessionCatalog::open(root.join("catalog.db")).expect("catalog");
    catalog
        .create_with_header(
            "cited",
            SessionHeaderMeta {
                created_at: 10,
                cwd: Some("/work".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("create cited");
    catalog
        .open("cited")
        .expect("open")
        .append(SessionEvent::UserMessage {
            message: SessionMessage::user(
                girder_core::MessageId::new("u1").expect("id"),
                "the cited fact is quartz",
            ),
        })
        .await
        .expect("append");
    catalog
        .open("cited")
        .expect("open")
        .append(SessionEvent::SessionTitle {
            title: "Cited".to_owned(),
            message_seqs: Vec::new(),
            source: "user".to_owned(),
        })
        .await
        .expect("title");
    catalog
        .create_with_header(
            "self",
            SessionHeaderMeta {
                created_at: 11,
                cwd: Some("/work".to_owned()),
                ..SessionHeaderMeta::default()
            },
        )
        .await
        .expect("create self");

    let capture = Arc::new(Capture::new());
    let session = Arc::new(MemorySession::new());
    let mut context = loop_context(
        Arc::clone(&capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "self",
    );
    context.inject_instructions = false;
    context.session_catalog = Some(Arc::new(catalog) as Arc<dyn SessionCatalog>);
    let mention = format_mention("cited", Some("Cited"));
    let steps = drive(Arc::new(context), format!("please read {mention}")).await;
    assert!(steps.iter().all(Result::is_ok), "{steps:?}");
    let texts = capture.texts();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("@Cited") && !text.contains("dsh-session:")),
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.starts_with("## Referenced sessions") && text.contains("quartz")),
        "{texts:?}"
    );
    let events = session.replay().await.expect("replay");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::UserMessage { message }
            if matches!(message.source, MessageSource::SessionReference { .. })
    )));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_mention_without_a_catalog_fails_closed() {
    let capture = Arc::new(Capture::new());
    let session = Arc::new(MemorySession::new());
    let mut context = loop_context(
        Arc::clone(&capture) as Arc<dyn LlmProvider>,
        session,
        "self",
    );
    context.inject_instructions = false;
    let mention = format_mention("cited", Some("Cited"));
    let steps = drive(Arc::new(context), format!("see {mention}")).await;
    assert!(
        steps.iter().any(|step| step.is_err()),
        "missing catalog must refuse prepare: {steps:?}"
    );
    assert!(capture.texts().is_empty(), "the model must not be called");
}

#[tokio::test]
async fn time_context_appends_a_durable_reading_when_enabled() {
    let capture = Arc::new(Capture::new());
    let session = Arc::new(MemorySession::new());
    let mut context = loop_context(
        Arc::clone(&capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "agent-time",
    );
    context.inject_instructions = false;
    context.inject_time_context = true;
    let steps = drive(Arc::new(context), "hello".to_owned()).await;
    assert!(steps.iter().all(Result::is_ok), "{steps:?}");
    let texts = capture.texts();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("Time sampled while preparing turn")),
        "{texts:?}"
    );
    let events = session.replay().await.expect("replay");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::UserMessage { message }
            if matches!(message.source, MessageSource::TimeContext { .. })
    )));
}

const LEGACY_SOURCE: &str = "The DeepSeek Harness implementation checkout is at /old/checkout/. The checkout location and current working directory are separate values and may differ; never infer the working directory from this path. Use pwd to determine the current working directory. Use this checkout only to inspect or extend DSH itself.";
const LEGACY_WEB: &str = "You are interacting with the user through the DeepSeek Harness Web GUI at http://127.0.0.1:3100. When the user refers to \"this page\", \"this GUI\", or \"this app\" without naming another target, they mean this GUI. The browser provides no implicit DOM, route, or screenshot context. The client-plugin HMR receiver is active, but client-plugin changes reload without a refresh only while `pnpm run dev:web` is also running from this same checkout to rebuild their bundles; verify that watcher before promising automatic updates. Every other change — the apps/web shell and plain packages — requires rebuilding the affected Web artifacts and verifying this existing URL after a page refresh. Starting another server does not update this GUI. The apps/web Vite entry builds the shell but is not a standalone application because only dsh web injects window.__DSH_BOOT__. Do not start a replacement server unless the user asks; if one is needed, use a managed background job and verify its exact URL.";

#[test]
fn harness_dev_legacy_prompt_folds_resume_and_retirement() {
    use girder_core::SystemPromptSection;
    use girder_core::core::system_prompt::{
        LegacyPrompt, contribute_dev_context, fold_legacy_prompt, legacy_prompt_from_events,
    };
    use girder_core::session::message::Message as ChatMessage;

    let whole = SessionEvent::SystemMessage {
        turn: 1,
        step: 1,
        message: ChatMessage::new(
            girder_core::MessageId::new("sys-1").expect("id"),
            girder_core::ChatRole::System,
            MessageSource::system_prompt(),
            vec![ContentBlock::Text {
                text: format!("{LEGACY_SOURCE}\n\n{LEGACY_WEB}"),
            }],
        ),
    };
    let folded = legacy_prompt_from_events(std::slice::from_ref(&whole));
    assert_eq!(folded.source.as_deref(), Some(LEGACY_SOURCE));
    assert_eq!(folded.web.as_deref(), Some(LEGACY_WEB));

    let empty = SessionEvent::SystemMessage {
        turn: 1,
        step: 1,
        message: ChatMessage::new(
            girder_core::MessageId::new("sys-empty").expect("id"),
            girder_core::ChatRole::System,
            MessageSource::system_prompt(),
            Vec::new(),
        ),
    };
    assert_eq!(fold_legacy_prompt(folded.clone(), &empty), folded);

    let retired = SessionEvent::SystemMessage {
        turn: 1,
        step: 1,
        message: ChatMessage::new(
            girder_core::MessageId::new("sys-retire").expect("id"),
            girder_core::ChatRole::System,
            MessageSource::SystemPrompt {
                reset: false,
                complete: false,
                sections: Some(vec![SystemPromptSection {
                    name: "harness:source".to_owned(),
                    state: Some("retired".to_owned()),
                    content_index: None,
                    order: None,
                    notice_index: vec![0],
                }]),
            },
            vec![ContentBlock::Text {
                text: "The harness-development instructions no longer apply.".to_owned(),
            }],
        ),
    };
    let after_retire = fold_legacy_prompt(folded, &retired);
    assert!(after_retire.source.is_none());
    assert_eq!(after_retire.web.as_deref(), Some(LEGACY_WEB));

    let mut with_agent = girder_core::PromptRegistry::new();
    contribute_dev_context(
        &mut with_agent,
        Some("/new/checkout"),
        Some("http://127.0.0.1:4567"),
        Some(&after_retire),
    );
    let rendered = with_agent.render().expect("render");
    assert!(!rendered.contains(LEGACY_SOURCE), "{rendered}");
    assert!(rendered.contains(LEGACY_WEB), "{rendered}");

    let mut without_agent = girder_core::PromptRegistry::new();
    contribute_dev_context(
        &mut without_agent,
        Some("/new/checkout"),
        Some("http://127.0.0.1:4567"),
        None,
    );
    let current = without_agent.render().expect("render");
    assert!(
        current.contains("The runtime context names the DeepSeek Harness implementation checkout."),
        "{current}"
    );
    assert!(!current.contains("/old/checkout/"), "{current}");

    let resembling = SessionEvent::SystemMessage {
        turn: 1,
        step: 1,
        message: ChatMessage::new(
            girder_core::MessageId::new("sys-resembling").expect("id"),
            girder_core::ChatRole::System,
            MessageSource::system_prompt(),
            vec![ContentBlock::Text {
                text: "The DeepSeek Harness implementation checkout is at /old/checkout/."
                    .to_owned(),
            }],
        ),
    };
    let unmatched = fold_legacy_prompt(LegacyPrompt::default(), &resembling);
    assert!(unmatched.source.is_none());

    let reset = SessionEvent::SystemMessage {
        turn: 1,
        step: 1,
        message: ChatMessage::new(
            girder_core::MessageId::new("sys-reset").expect("id"),
            girder_core::ChatRole::System,
            MessageSource::SystemPrompt {
                reset: true,
                complete: false,
                sections: Some(Vec::new()),
            },
            vec![ContentBlock::Text {
                text: "No earlier sections apply.".to_owned(),
            }],
        ),
    };
    let cleared = fold_legacy_prompt(after_retire, &reset);
    assert!(cleared.source.is_none());
    assert!(cleared.web.is_none());
}

#[tokio::test]
async fn a_resumed_legacy_session_keeps_its_logged_harness_paragraphs() {
    let capture = Arc::new(Capture::new());
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::SystemMessage {
            turn: 1,
            step: 1,
            message: SessionMessage::new(
                girder_core::MessageId::new("sys-legacy").expect("id"),
                girder_core::ChatRole::System,
                MessageSource::system_prompt(),
                vec![ContentBlock::Text {
                    text: format!("{LEGACY_SOURCE}\n\n{LEGACY_WEB}"),
                }],
            ),
        })
        .await
        .expect("seed");
    let mut context = loop_context(
        Arc::clone(&capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "agent-legacy",
    );
    context.inject_instructions = false;
    context.harness_checkout = Some("/new/checkout".to_owned());
    context.web_gui_url = Some("http://127.0.0.1:4568".to_owned());
    let steps = drive(Arc::new(context), "hello".to_owned()).await;
    assert!(steps.iter().all(Result::is_ok), "{steps:?}");
    let prompts = capture.system_prompts();
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains(LEGACY_SOURCE) && prompt.contains(LEGACY_WEB)),
        "{prompts:?}"
    );
    assert!(
        prompts
            .iter()
            .all(|prompt| !prompt.contains("/new/checkout") && !prompt.contains("127.0.0.1:4568")),
        "{prompts:?}"
    );
}

#[tokio::test]
async fn a_resumed_session_keeps_budget_omitted_instruction_scopes_excluded() {
    let dir = scratch("resume-budget");
    std::fs::create_dir_all(dir.join(".git")).expect("git");
    std::fs::write(dir.join("AGENTS.md"), "winner-secret-aaa ".repeat(40)).expect("agents");
    std::fs::write(dir.join("CLAUDE.md"), "kept-sibling-bbb").expect("claude");
    let session = Arc::new(MemorySession::new());
    let first_capture = Arc::new(Capture::new());
    let mut first = loop_context(
        Arc::clone(&first_capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "agent-budget",
    );
    first.working_directory = Some(Arc::new(tokio::sync::Mutex::new(
        girder_core::shell::working_dir::WorkingDirectory::new(dir.display().to_string())
            .expect("cwd"),
    )));
    first.instruction_limits = InstructionLimits {
        include_global: false,
        max_bytes: 320,
        ..InstructionLimits::default()
    };
    let first_steps = drive(Arc::new(first), "hello".to_owned()).await;
    assert!(first_steps.iter().all(Result::is_ok), "{first_steps:?}");
    let first_texts = first_capture.texts();
    assert!(
        first_texts
            .iter()
            .any(|text| text.contains("kept-sibling-bbb")),
        "{first_texts:?}"
    );
    assert!(
        first_texts
            .iter()
            .all(|text| !text.contains("winner-secret-aaa")),
        "{first_texts:?}"
    );

    let second_capture = Arc::new(Capture::new());
    let mut resumed = loop_context(
        Arc::clone(&second_capture) as Arc<dyn LlmProvider>,
        Arc::clone(&session),
        "agent-budget",
    );
    resumed.working_directory = Some(Arc::new(tokio::sync::Mutex::new(
        girder_core::shell::working_dir::WorkingDirectory::new(dir.display().to_string())
            .expect("cwd"),
    )));
    resumed.instruction_limits = InstructionLimits {
        include_global: false,
        max_bytes: 320,
        ..InstructionLimits::default()
    };
    let second_steps = drive(Arc::new(resumed), "again".to_owned()).await;
    assert!(second_steps.iter().all(Result::is_ok), "{second_steps:?}");
    let second_texts = second_capture.texts();
    assert!(
        second_texts
            .iter()
            .all(|text| !text.contains("winner-secret-aaa")),
        "{second_texts:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
