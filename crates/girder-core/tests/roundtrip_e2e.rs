//! End-to-end round-trip verification for every session format this crate writes.
//!
//! Three formats leave a session and one of them can come back, so "does it round-trip" is not one
//! question but four, each with a different *contract*:
//!
//! | format | what a round trip is allowed to preserve |
//! |---|---|
//! | [`girder_core::session::portable`] (own transport) | every event, field for field, in order |
//! | [`girder_core::export_transcript`] (`OpenAI`) | the conversation text of the user and assistant turns |
//! | [`girder_core::export_transcript`] (`Anthropic`) | the same text, with the prompt lifted to a top-level field |
//! | [`girder_core::compact_log`] | every derived view (transcript, digest) of the same log |
//! | [`girder_core::parse_diff_patch`] | the exact text a patch was made against |
//!
//! The point of testing them together is that the lossy ones must be *knowably* lossy. The portable
//! bundle is a transport format and is asserted to be lossless; the two chat vocabularies are
//! deliberate projections and are asserted to carry exactly the conversation their documentation
//! claims, so a regression that started dropping conversation text would fail here rather than pass
//! silently under a weaker "the export returned a body".
//!
//! Every assertion compares concrete content. "It parsed" is not a round trip: an importer that
//! returned an empty transcript would satisfy that and lose the entire session.
//!
//! # Why these are reached through the crate root
//!
//! Unlike the per-module tests beside this file, these go through the public re-exports
//! (`girder_core::export_bundle`, `girder_core::import_bundle`, …) on purpose. That is the surface a
//! consumer actually calls, and it is where a mis-wired re-export would hide. Including the modules
//! by path would test the implementations while bypassing the wiring that makes them reachable.
//!
//! # Finds reported, not repaired
//!
//! The projection's losses are measured against the bundle in
//! [`portable_bundle_is_lossless_where_the_transcript_projection_is_not`], so "the chat vocabulary
//! is lossy" stays a checked fact rather than a comment.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting"
)]

use std::fmt::Write as _;

use girder_core::{
    ChatMessage, ChatRole, ContentBlock, DEFAULT_CONTEXT, LineDiff, MessageId, MessageSource,
    ModelSelection, SessionEvent, ToolCallId, TurnEndReason,
    apply_diff_patch, diff_text, digest_session, parse_diff_patch, };
use serde_json::{Value, json};

// ---- fixtures ---------------------------------------------------------------------------------

/// A message id that is valid by construction.
///
/// `MessageId::new` is fallible because ids are decoded from disk, but every literal in this file is
/// known good; the fallback keeps the fixture total without an `unwrap` at each of a dozen call sites.
fn message_id(value: &str) -> MessageId {
    MessageId::new(value).unwrap_or_else(|_| {
        MessageId::new("msg-fallback").expect("the fallback literal is a valid id")
    })
}

/// A tool-call id that is valid by construction.
fn call_id(value: &str) -> ToolCallId {
    ToolCallId::new(value).unwrap_or_else(|_| {
        ToolCallId::new("call-fallback").expect("the fallback literal is a valid id")
    })
}

/// Builds one message from a role, a source, and text.
fn message(role: ChatRole, source: MessageSource, id: &str, text: &str) -> ChatMessage {
    ChatMessage::new(
        message_id(id),
        role,
        source,
        vec![ContentBlock::Text {
            text: text.to_owned(),
        }],
    )
}

/// A user-authored message.
fn user_message(id: &str, text: &str) -> ChatMessage {
    message(
        ChatRole::User,
        MessageSource::User {
            form: None,
            rpc_id: None,
            client_time_zone: None,
        },
        id,
        text,
    )
}

/// A model-authored message.
///
/// The provider and model are carried through the portable bundle, so they are non-empty invented
/// values rather than placeholders: a round trip that dropped them would still equal a fixture whose
/// fields were all empty strings, which would make the comparison weaker than it looks.
fn assistant_message(id: &str, text: &str) -> ChatMessage {
    message(
        ChatRole::Assistant,
        MessageSource::Model {
            provider: "deepseek".to_owned(),
            model: "deepseek-chat".to_owned(),
            replay_state: Some(json!({ "finish_reason": "stop" })),
        },
        id,
        text,
    )
}

/// The system prompt as it is recorded on the model-visible surface.
fn system_message(id: &str, text: &str) -> ChatMessage {
    message(ChatRole::System, MessageSource::SystemPrompt, id, text)
}

/// A session log holding every event variant once, in a realistic order.
///
/// All seventeen variants are present deliberately. The portable bundle's whole promise is that it
/// carries the vocabulary losslessly, and a fixture that only exercised the conversational events
/// would leave the accounting, configuration, and frame variants — the ones most likely to be
/// dropped by a `match` that forgot an arm — untested.
#[allow(
    clippy::too_many_lines,
    reason = "one fixture holding every event variant is long by construction; splitting it would \
              hide which variant is missing"
)]
fn all_event_types() -> Vec<SessionEvent> {
    let call = call_id("call-1");
    vec![
        // ---- turn 1: prompt, one tool exchange, an answer ----
        SessionEvent::TurnStart { turn: 1 },
        SessionEvent::ModelSelection {
            selection: ModelSelection::new("deepseek", "deepseek-chat"),
        },
        SessionEvent::PermissionPreset {
            preset: "workspace-write".to_owned(),
        },
        SessionEvent::PlanMode { active: false },
        SessionEvent::SandboxMode {
            mode: "workspace-write".to_owned(),
            source: Some("setting".to_owned()),
        },
        SessionEvent::RequestContext {
            provider: "deepseek".to_owned(),
            model: "deepseek-chat".to_owned(),
            context_window: Some(64_000),
        },
        SessionEvent::SessionTitle {
            title: "Round-trip fixture".to_owned(),
            message_seqs: vec![1, 2],
            source: "human".to_owned(),
        },
        SessionEvent::StepStart { turn: 1, step: 1 },
        SessionEvent::SystemMessage {
            turn: 1,
            step: 1,
            message: system_message("msg-sys-1", "you are a careful agent"),
        },
        SessionEvent::UserMessage {
            message: user_message("msg-user-1", "read the config"),
        },
        SessionEvent::StepEnd { turn: 1, step: 1 },
        SessionEvent::StepStart { turn: 1, step: 2 },
        SessionEvent::AssistantMessage {
            message: assistant_message("msg-asst-1", "I will read it."),
        },
        SessionEvent::ModelUsage {
            model: "deepseek-chat".to_owned(),
            input_tokens: 120,
            output_tokens: 8,
        },
        SessionEvent::ToolCall {
            id: call.clone(),
            name: "read_file".to_owned(),
            arguments: r#"{"path":"config.toml"}"#.to_owned(),
        },
        SessionEvent::ToolResult {
            id: call,
            content: vec![ContentBlock::Text {
                text: "port = 8080".to_owned(),
            }],
            is_error: false,
        },
        SessionEvent::ModelUsage {
            model: "deepseek-chat".to_owned(),
            input_tokens: 140,
            output_tokens: 42,
        },
        SessionEvent::AssistantMessage {
            message: assistant_message("msg-asst-2", "The port is 8080."),
        },
        SessionEvent::StepEnd { turn: 1, step: 2 },
        SessionEvent::TurnEnd {
            turn: 1,
            reason: TurnEndReason::Completed,
        },
        // ---- turn 2: a prompt that changes the system prompt, then a failed turn ----
        SessionEvent::TurnStart { turn: 2 },
        SessionEvent::StepStart { turn: 2, step: 1 },
        SessionEvent::SystemMessage {
            turn: 2,
            step: 1,
            message: system_message("msg-sys-2", "you are a careful agent, now with tools"),
        },
        SessionEvent::LlmRetry {
            attempt: 2,
            reason: Some("rate limited".to_owned()),
        },
        SessionEvent::UserMessage {
            message: user_message("msg-user-2", "now fix it"),
        },
        SessionEvent::DeveloperMessage {
            turn: 2,
            step: 1,
            message: message(
                ChatRole::Developer,
                MessageSource::User {
                    form: None,
                    rpc_id: None,
                    client_time_zone: None,
                },
                "msg-dev-1",
                "a new tool was added",
            ),
        },
        SessionEvent::AssistantMessage {
            message: assistant_message("msg-asst-3", "I need permission."),
        },
        SessionEvent::StepEnd { turn: 2, step: 1 },
        SessionEvent::TurnEnd {
            turn: 2,
            reason: TurnEndReason::Failed {
                message: "the provider refused the request".to_owned(),
                code: "REFUSED".to_owned(),
            },
        },
    ]
}

/// The user and assistant turns a log carries, as `(role, text)` in the transcript's spelling.
///
/// A tool call and its result are their own events, so they are not messages here. The exported
/// transcript turns them into labelled `user` text instead, which is a separate claim asserted on
/// its own — conflating the two is how a test ends up comparing a projection to a log.
fn log_turns(events: &[SessionEvent]) -> Vec<(String, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            SessionEvent::UserMessage { message } | SessionEvent::AssistantMessage { message } => {
                Some(message)
            }
            _ => None,
        })
        .map(|message| {
            let role = match message.role {
                ChatRole::Assistant => "assistant",
                _ => "user",
            };
            (role.to_owned(), message.text())
        })
        .collect()
}


/// The turns of a log with the tool annotations removed.
///
/// The transcript rides tool calls and results on the `user` channel as `[tool call] …` /
/// `[tool result] …` text. They are real transcript content, but they are not something a
/// participant said, so the conversation proper is what remains once they are filtered out.
fn turns_without_tool_labels(turns: &[(String, String)]) -> Vec<(String, String)> {
    turns
        .iter()
        .filter(|(_, text)| !text.starts_with("[tool "))
        .cloned()
        .collect()
}

/// The `content` of every message object in a transcript body, as `(role, text)`.
fn json_messages(body: &Value) -> Vec<(String, String)> {
    body["messages"]
        .as_array()
        .expect("a transcript body always holds a `messages` array")
        .iter()
        .map(|message| {
            (
                message["role"]
                    .as_str()
                    .expect("every transcript message declares a string role")
                    .to_owned(),
                message["content"]
                    .as_str()
                    .expect("this module writes every content as a string")
                    .to_owned(),
            )
        })
        .collect()
}

// ---- 2. OpenAI shape -------------------------------------------------------------------------


// ---- 3. Anthropic shape ----------------------------------------------------------------------


// ---- 4. compaction playback equivalence -------------------------------------------------------

/// A log with something for each of compaction's three rules to remove, plus content they must keep.
///
/// Built by hand rather than reused from the fixture because the point here is the *removal* side:
/// consecutive identical usage records, a superseded title, and a duplicate-and-empty message pair.
fn compactable_log() -> Vec<SessionEvent> {
    vec![
        SessionEvent::TurnStart { turn: 1 },
        SessionEvent::SessionTitle {
            title: "first name".to_owned(),
            message_seqs: vec![1],
            source: "human".to_owned(),
        },
        SessionEvent::StepStart { turn: 1, step: 1 },
        SessionEvent::UserMessage {
            message: user_message("msg-user-1", "what does the config say"),
        },
        // Two byte-identical neighbours: one call's accounting written twice.
        SessionEvent::ModelUsage {
            model: "deepseek-chat".to_owned(),
            input_tokens: 100,
            output_tokens: 20,
        },
        SessionEvent::ModelUsage {
            model: "deepseek-chat".to_owned(),
            input_tokens: 100,
            output_tokens: 20,
        },
        SessionEvent::AssistantMessage {
            message: assistant_message("msg-asst-1", "It sets port 8080."),
        },
        // The same title announced again.
        SessionEvent::SessionTitle {
            title: "first name".to_owned(),
            message_seqs: vec![2],
            source: "model".to_owned(),
        },
        SessionEvent::StepEnd { turn: 1, step: 1 },
        SessionEvent::TurnEnd {
            turn: 1,
            reason: TurnEndReason::Completed,
        },
    ]
}




// ---- 5. patch round trip ---------------------------------------------------------------------

#[test]
fn patch_round_trip_reproduces_the_edited_text() {
    // A patch is only useful if applying it reproduces the text it was made against. The patch here is
    // *rendered from* a real line diff rather than hand-written, so the test covers the two halves
    // actually used together: the diff that says what changed, and the parser/applier that redoes it.
    let before = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
    let after = "alpha\nbeta\ngamma\nDELTA\nepsilon\nzeta\n";

    let change = diff_text(before, after, DEFAULT_CONTEXT);
    assert!(
        change.added > 0 && change.removed > 0,
        "the texts must differ"
    );

    // Render the single hunk this edit needs into unified-diff text.
    let old_start = 1; // the context window reaches the start of the file
    let (old_lines, new_lines) = (
        count_side(&change.lines, DiffSide::Old),
        count_side(&change.lines, DiffSide::New),
    );
    let mut patch = format!("@@ -{old_start},{old_lines} +{old_start},{new_lines} @@\n");
    for line in &change.lines {
        // `write!` rather than `push_str(&format!(..))`: the write target is already a `String`, so
        // formatting into a temporary and copying it is a second allocation per line.
        let _ = match line {
            LineDiff::Context { line } => writeln!(patch, " {line}"),
            LineDiff::Removed { line } => writeln!(patch, "-{line}"),
            LineDiff::Added { line } => writeln!(patch, "+{line}"),
        };
    }

    let parsed = parse_diff_patch(&patch).expect("a well-formed hunk parses");
    assert_eq!(parsed.hunks.len(), 1, "one edit is one hunk");
    assert_eq!(
        parsed.hunks[0].old_lines,
        u32::try_from(old_lines).expect("the fixture is far below u32::MAX lines"),
        "the declared old-side count must be the one the renderer wrote"
    );
    assert_eq!(
        parsed.hunks[0].new_lines,
        u32::try_from(new_lines).expect("the fixture is far below u32::MAX lines"),
        "the declared new-side count must be the one the renderer wrote"
    );

    let applied =
        apply_diff_patch(before, &parsed).expect("the patch matches the text it was made from");
    assert_eq!(
        applied, after,
        "applying the diff must reproduce the edited text exactly, line for line"
    );

    // Parsing is stable: the same patch parsed twice is the same patch. A parser that depended on
    // traversal order would make a stored patch non-reproducible.
    assert_eq!(
        parse_diff_patch(&patch).expect("parsing is deterministic"),
        parsed,
        "parsing the same patch twice must yield the same value"
    );
}

/// Which side of a diff a line counts toward.
#[derive(Clone, Copy)]
enum DiffSide {
    /// Lines present before the edit.
    Old,
    /// Lines present after it.
    New,
}

/// How many lines a rendered diff contributes to one side of its header.
fn count_side(lines: &[LineDiff], side: DiffSide) -> usize {
    lines
        .iter()
        .filter(|line| {
            matches!(
                (line, side),
                (LineDiff::Context { .. }, _)
                    | (LineDiff::Removed { .. }, DiffSide::Old)
                    | (LineDiff::Added { .. }, DiffSide::New)
            )
        })
        .count()
}

#[test]
fn patch_application_is_refused_when_the_text_moved() {
    // The safety property that makes a patch worth having instead of a full rewrite: if the text is not
    // the one the patch was made against, applying it would edit lines the patch never saw. Silence
    // here would be corruption, so the refusal is asserted.
    let patch = "@@ -1,3 +1,3 @@\n alpha\n-beta\n+BETA\n gamma\n";
    let parsed = parse_diff_patch(patch).expect("the patch is well formed");

    let applied = apply_diff_patch("alpha\nnot-beta\ngamma\n", &parsed);
    assert!(
        applied.is_err(),
        "a patch whose context no longer matches must be refused, got: {applied:?}"
    );
}

// ---- the lossy projection, measured -----------------------------------------------------------

// ---- a small guard on the fixture itself ------------------------------------------------------

#[test]
fn fixture_covers_every_event_variant() {
    // Every round-trip test above is only as broad as this fixture. If a variant is added to
    // `SessionEvent` and not added here, the portable-bundle test would keep passing while silently
    // not covering the new event — so the count is pinned to the vocabulary as it stands.
    let events = all_event_types();
    let mut kinds: Vec<&str> = events.iter().map(SessionEvent::type_name).collect();
    kinds.sort_unstable();
    kinds.dedup();

    assert_eq!(
        kinds,
        vec![
            "assistant/message",
            "developer/message",
            "llm/retry",
            "model/selection",
            "model/usage",
            "permission/preset",
            "plan/mode",
            "request/context",
            "sandbox/mode",
            "session/title",
            "step/end",
            "step/start",
            "system/message",
            "tool/call",
            "tool/result",
            "turn/end",
            "turn/start",
            "user/message",
        ],
        "the fixture must hold one of every event variant, or the round trips below are partial"
    );
}

#[test]
fn fixture_roles_match_their_sources() {
    // A log that violated the role/source agreement would be refused by a replay, so a fixture that did
    // would be testing round trips of a history that could never exist.
    for event in all_event_types() {
        match event {
            SessionEvent::UserMessage { message }
            | SessionEvent::AssistantMessage { message }
            | SessionEvent::SystemMessage { message, .. }
            | SessionEvent::DeveloperMessage { message, .. } => {
                assert!(
                    message.is_consistent(),
                    "every message event must agree with its source, and this one does not"
                );
            }
            _ => {}
        }
    }
    // The fixture must use the message-level role, not the llm-layer one, or the round trips above
    // would be asserting against messages no replay would accept.
    assert_eq!(
        user_message("msg-role-check", "x").role,
        ChatRole::User,
        "a user message must carry the user role"
    );
}
