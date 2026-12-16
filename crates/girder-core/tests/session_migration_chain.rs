//! End-to-end checks for opening a released session log through the migration chain.

use std::io::Write;

use girder_core::{
    ContentBlock, SessionEvent, SessionStore, TurnEndReason, read_session_artifact,
    read_session_file,
};

fn write_log(path: &std::path::Path, lines: &[&str]) {
    let mut payload = lines.join("\n");
    payload.push('\n');
    let frame = zstd::encode_all(payload.as_bytes(), 3).expect("frame");
    let mut file = std::fs::File::create(path).expect("create");
    file.write_all(&frame).expect("write");
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "girder-migrate-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

#[test]
fn a_native_log_still_round_trips() {
    let dir = scratch("native");
    let path = dir.join("native.jsonl.zst");
    let store = SessionStore::new(&path);
    store
        .append(&SessionEvent::user_text("msg-1", "hello"))
        .expect("append");
    let restored = read_session_artifact(&path).expect("read");
    assert_eq!(restored.events.len(), 1);
    assert!(restored.events[0].1.is_some());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_v0_user_message_migrates() {
    let dir = scratch("v0");
    let path = dir.join("legacy.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":0,"id":"legacy","createdAt":10,"delegationDepth":0}"#,
            r#"{"type":"user/message","seq":0,"time":11,"surfaceOp":"append","data":{"content":[{"type":"text","text":"hello"}],"source":{"kind":"user"}}}"#,
        ],
    );
    let events = read_session_file(&path).expect("migrated");
    let Some(SessionEvent::UserMessage { message }) = events
        .iter()
        .find(|event| matches!(event, SessionEvent::UserMessage { .. }))
    else {
        panic!("expected a user message, got {events:?}");
    };
    assert_eq!(message.text(), "hello");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn packed_v1_chunks_fold_into_the_assistant_message() {
    let dir = scratch("v1");
    let path = dir.join("chunks.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":1,"id":"chunks","createdAt":10,"delegationDepth":0,"seedLength":0}"#,
            r#"{"type":"text-chunks","seq0":0,"time0":11,"data":{"turn":1,"step":1,"index":0,"dt":[],"texts":["hi"]}}"#,
            r#"{"type":"assistant/message","seq":1,"time":12,"surfaceOp":"append","sourceEventSeqs":[0],"data":{"turn":1,"step":1,"message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"hi"}],"source":{"kind":"model","provider":"deepseek","model":"chat"}},"usage":{"inputTokens":3,"outputTokens":1}}}"#,
        ],
    );
    let events = read_session_file(&path).expect("folded");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::AssistantMessage { message }
            if message.content == vec![ContentBlock::Text { text: "hi".to_owned() }]
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::ModelUsage {
            input_tokens: 3,
            output_tokens: 1,
            ..
        }
    )));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_v2_request_prompt_becomes_a_system_message() {
    let dir = scratch("v2");
    let path = dir.join("prompt.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":2,"id":"prompt","createdAt":10,"isSeeded":false,"delegationDepth":0}"#,
            r#"{"type":"turn/start","seq":0,"time":11,"data":{"turn":1}}"#,
            r#"{"type":"step/start","seq":1,"time":12,"data":{"turn":1,"step":1}}"#,
            r#"{"type":"request/header","seq":2,"time":13,"data":{"reason":"start","header":{"system":"be brief","config":{"provider":"deepseek"}}}}"#,
        ],
    );
    let events = read_session_file(&path).expect("prompt");
    assert!(events.iter().any(|event| matches!(
        event,
        SessionEvent::SystemMessage { message, .. } if message.text() == "be brief"
    )));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_enveloped_v4_log_projects_turn_reasons() {
    let dir = scratch("v4");
    let path = dir.join("envelope.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":4,"id":"envelope","createdAt":10,"isSeeded":false,"delegationDepth":0,"cwd":"/work"}"#,
            r#"{"type":"turn/start","seq":0,"time":11,"data":{"turn":1}}"#,
            r#"{"type":"turn/end","seq":1,"time":12,"data":{"turn":1,"reason":{"kind":"interrupted"}}}"#,
        ],
    );
    let restored = read_session_artifact(&path).expect("projected");
    assert_eq!(restored.header.cwd.as_deref(), Some("/work"));
    assert_eq!(
        restored.events[1].0,
        SessionEvent::TurnEnd {
            turn: 1,
            reason: TurnEndReason::Aborted {
                cause: "interrupted".to_owned(),
            },
        }
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_newer_log_is_not_reported_as_corrupt() {
    let dir = scratch("v5");
    let path = dir.join("future.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":5,"id":"future","createdAt":10,"isSeeded":false,"delegationDepth":0}"#,
        ],
    );
    let error = read_session_file(&path).expect_err("too new");
    assert!(error.to_string().contains("format v5"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unsupported_legacy_event_names_the_migration() {
    let dir = scratch("mode");
    let path = dir.join("mode.jsonl.zst");
    write_log(
        &path,
        &[
            r#"{"type":"session","version":0,"id":"mode","createdAt":10,"delegationDepth":0}"#,
            r#"{"type":"mode/set","seq":0,"time":11,"data":{}}"#,
        ],
    );
    let error = read_session_file(&path).expect_err("unsupported");
    assert!(error.to_string().contains("mode/set"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}
