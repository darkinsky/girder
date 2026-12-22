//! Tests for `present` aligned with upstream `tool-present`.

use std::sync::{Arc, Mutex};

use girder_core::util::brand::{AgentId, ToolCallId};
use girder_core::{
    DeliverableSet, MemorySession, Session, SessionEvent, ToolExecution, ToolResult,
    ToolRunContext, ToolValue, commit_present_delivery, present_tool, present_tool_with_max_files,
};

fn scratch(name: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("girder-present-{name}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    dir
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            girder_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn json_of(result: &ToolResult) -> serde_json::Value {
    match &result.value {
        Some(ToolValue::Json(v)) => v.clone(),
        other => panic!("expected Json ToolValue, got {other:?}"),
    }
}

async fn session_with_turn() -> Arc<MemorySession> {
    let session = Arc::new(MemorySession::new());
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("turn");
    session
}

fn context(session: Arc<MemorySession>, cwd: &std::path::Path, call: &str) -> ToolRunContext {
    let mut ctx = ToolRunContext::new(
        ToolExecution {
            call_id: ToolCallId::new(call).expect("id"),
            name: "present".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: AgentId::new("present-owner").expect("id"),
        },
        tokio_util::sync::CancellationToken::new(),
    );
    ctx.session = Some(session);
    ctx.cwd = Some(cwd.to_path_buf());
    ctx.workspace = Some(cwd.to_path_buf());
    ctx
}

async fn run(
    dir: &std::path::Path,
    set: &Arc<Mutex<DeliverableSet>>,
    session: Arc<MemorySession>,
    call: &str,
    args: serde_json::Value,
) -> ToolResult {
    let tool = present_tool(dir.to_path_buf(), Arc::clone(set));
    let result = (tool.execute)(args, context(Arc::clone(&session), dir, call))
        .await
        .expect("a presentation is a result");
    commit_present_delivery("present-owner", call, result.is_error).await;
    result
}

#[tokio::test]
async fn presents_existing_files_and_writes_the_session_event() {
    let dir = scratch("ok");
    std::fs::write(dir.join("report.md"), "# report").expect("written");
    std::fs::write(dir.join("sheet.csv"), "a,b").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;

    let result = run(
        &dir,
        &set,
        Arc::clone(&session),
        "call-1",
        serde_json::json!({
            "files": [
                { "path": "report.md", "description": "Summary report" },
                { "path": "sheet.csv" }
            ]
        }),
    )
    .await;

    assert!(!result.is_error, "{}", text_of(&result));
    let report = std::fs::canonicalize(dir.join("report.md")).unwrap();
    let sheet = std::fs::canonicalize(dir.join("sheet.csv")).unwrap();
    assert_eq!(
        text_of(&result),
        format!(
            "Presented {}\nPresented {}",
            report.display(),
            sheet.display()
        )
    );
    let val = json_of(&result);
    assert_eq!(val["turn"], 1);
    assert_eq!(val["files"].as_array().unwrap().len(), 2);
    assert_eq!(val["files"][0]["path"], report.to_string_lossy().as_ref());

    let events = session.replay().await.unwrap();
    let presented = events.iter().find_map(|event| match event {
        SessionEvent::DeliverablesPresented {
            turn,
            call_id,
            files,
        } => Some((*turn, call_id.clone(), files.clone())),
        _ => None,
    });
    let (turn, call_id, files) = presented.expect("deliverables/presented");
    assert_eq!(turn, 1);
    assert_eq!(call_id, "call-1");
    assert_eq!(files[0]["path"], report.to_string_lossy().as_ref());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_file_or_directory_or_empty_files_is_refused() {
    let dir = scratch("missing");
    std::fs::create_dir_all(dir.join("sub")).expect("created");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;

    let empty = run(
        &dir,
        &set,
        Arc::clone(&session),
        "c1",
        serde_json::json!({ "files": [] }),
    )
    .await;
    assert!(empty.is_error);
    assert_eq!(empty.error_code(), Some("INVALID_ARGS"));
    let missing = run(
        &dir,
        &set,
        Arc::clone(&session),
        "c2",
        serde_json::json!({ "files": [{ "path": "absent.md" }] }),
    )
    .await;
    assert!(missing.is_error);
    assert_eq!(missing.error_code(), Some("FS_NOT_FOUND"));
    assert_eq!(
        missing
            .error
            .as_ref()
            .and_then(|error| error.info.as_ref())
            .map(|info| info.name.as_str()),
        Some("FsError")
    );
    let directory = run(
        &dir,
        &set,
        Arc::clone(&session),
        "c3",
        serde_json::json!({ "files": [{ "path": "sub" }] }),
    )
    .await;
    assert!(directory.is_error);
    assert_eq!(directory.error_code(), Some("FS_NOT_REGULAR_FILE"));
    let events = session.replay().await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::DeliverablesPresented { .. }))
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn refuses_a_final_symlink_and_requires_an_open_turn() {
    let dir = scratch("symlink");
    std::fs::write(dir.join("source"), "source").expect("written");
    std::os::unix::fs::symlink(dir.join("source"), dir.join("link")).expect("symlink");
    std::os::unix::fs::symlink(std::env::temp_dir(), dir.join("outside")).expect("symlink");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;
    let linked = run(
        &dir,
        &set,
        Arc::clone(&session),
        "c-link",
        serde_json::json!({ "files": [{ "path": "link" }] }),
    )
    .await;
    assert!(linked.is_error);
    assert_eq!(linked.error_code(), Some("FS_NOT_REGULAR_FILE"));
    let outside = run(
        &dir,
        &set,
        Arc::clone(&session),
        "c-outside",
        serde_json::json!({ "files": [{ "path": "outside" }] }),
    )
    .await;
    assert!(outside.is_error);
    assert_eq!(outside.error_code(), Some("FS_NOT_REGULAR_FILE"));

    let closed = Arc::new(MemorySession::new());
    closed
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    closed
        .append(SessionEvent::TurnEnd {
            turn: 1,
            reason: girder_core::TurnEndReason::Completed,
        })
        .await
        .unwrap();
    let tool = present_tool(dir.clone(), Arc::clone(&set));
    let no_turn = (tool.execute)(
        serde_json::json!({ "files": [{ "path": "source" }] }),
        context(closed, &dir, "closed"),
    )
    .await
    .unwrap();
    assert!(no_turn.is_error);
    assert_eq!(no_turn.error_code(), Some("TOOL_CONTEXT_UNAVAILABLE"));

    let detached = (tool.execute)(
        serde_json::json!({ "files": [{ "path": "source" }] }),
        ToolRunContext::default(),
    )
    .await
    .unwrap();
    assert!(detached.is_error);
    assert_eq!(detached.error_code(), Some("TOOL_CONTEXT_UNAVAILABLE"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn intercept_does_not_publish_and_max_files_is_validated() {
    let dir = scratch("intercept");
    std::fs::write(dir.join("a"), "a").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;
    let tool = present_tool(dir.clone(), set);
    let result = (tool.execute)(
        serde_json::json!({ "files": [{ "path": "a" }] }),
        context(Arc::clone(&session), &dir, "blocked"),
    )
    .await
    .unwrap();
    assert!(!result.is_error);
    commit_present_delivery("present-owner", "blocked", true).await;
    let events = session.replay().await.unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SessionEvent::DeliverablesPresented { .. }))
    );

    let panicked = std::panic::catch_unwind(|| {
        present_tool_with_max_files(dir.clone(), Arc::new(Mutex::new(DeliverableSet::new())), 0)
    });
    assert!(panicked.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn declares_binary_and_external_files_without_reading_contents() {
    let dir = scratch("binary");
    let data = [80_u8, 75, 0, 255];
    std::fs::write(dir.join("报告.docx"), data).expect("written");
    let outside = scratch("external");
    let report = outside.join("report.txt");
    std::fs::write(&report, "external report").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;
    let relative = pathdiff_relative(&dir, &report);
    let result = run(
        &dir,
        &set,
        Arc::clone(&session),
        "bin-1",
        serde_json::json!({
            "files": [
                { "path": "报告.docx", "description": "Report" },
                { "path": report.to_string_lossy() },
                { "path": relative }
            ]
        }),
    )
    .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let events = session.replay().await.unwrap();
    let files = events.iter().find_map(|event| match event {
        SessionEvent::DeliverablesPresented { files, .. } => Some(files.clone()),
        _ => None,
    });
    let files = files.expect("presented");
    assert_eq!(
        files[0]["path"],
        std::fs::canonicalize(dir.join("报告.docx"))
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    let external = std::fs::canonicalize(&report).unwrap();
    assert_eq!(files[1]["path"], external.to_string_lossy().as_ref());
    assert_eq!(files[2]["path"], external.to_string_lossy().as_ref());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}

fn pathdiff_relative(from: &std::path::Path, to: &std::path::Path) -> String {
    let from = std::fs::canonicalize(from).unwrap();
    let to = std::fs::canonicalize(to).unwrap();
    let mut prefix = 0;
    let from_parts: Vec<_> = from.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    while prefix < from_parts.len()
        && prefix < to_parts.len()
        && from_parts[prefix] == to_parts[prefix]
    {
        prefix += 1;
    }
    let mut out = std::path::PathBuf::new();
    for _ in prefix..from_parts.len() {
        out.push("..");
    }
    for part in &to_parts[prefix..] {
        out.push(part.as_os_str());
    }
    out.to_string_lossy().into_owned()
}

#[tokio::test]
async fn relative_paths_use_the_session_directory_rather_than_process_cwd() {
    let session_dir = scratch("session-cwd");
    let process_dir = scratch("process-cwd");
    std::fs::write(session_dir.join("owned.txt"), "session").expect("written");
    std::fs::write(process_dir.join("owned.txt"), "process").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;
    let result = run(
        &session_dir,
        &set,
        Arc::clone(&session),
        "cwd-1",
        serde_json::json!({ "files": [{ "path": "owned.txt" }] }),
    )
    .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let expected = std::fs::canonicalize(session_dir.join("owned.txt")).unwrap();
    assert_eq!(
        json_of(&result)["files"][0]["path"],
        expected.to_string_lossy().as_ref()
    );
    let _ = std::fs::remove_dir_all(&session_dir);
    let _ = std::fs::remove_dir_all(&process_dir);
}

#[tokio::test]
async fn rejects_empty_paths_and_excessive_files_with_invalid_args() {
    let dir = scratch("limits");
    std::fs::write(dir.join("large"), "four").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));
    let session = session_with_turn().await;
    let tool = present_tool_with_max_files(dir.clone(), Arc::clone(&set), 2);
    let empty_path = (tool.execute)(
        serde_json::json!({ "files": [{ "path": "" }] }),
        context(Arc::clone(&session), &dir, "empty-path"),
    )
    .await
    .unwrap();
    assert_eq!(empty_path.error_code(), Some("INVALID_ARGS"));
    let too_many = (tool.execute)(
        serde_json::json!({ "files": [{ "path": "large" }, { "path": "large" }, { "path": "large" }] }),
        context(session, &dir, "too-many"),
    )
    .await
    .unwrap();
    assert_eq!(too_many.error_code(), Some("INVALID_ARGS"));
    let encoded = serde_json::to_value(&too_many).expect("json");
    assert_eq!(encoded["error"]["info"]["name"], "ToolArgsError");
    assert_eq!(encoded["error"]["info"]["code"], "INVALID_ARGS");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn sdk_and_acp_register_present() {
    let sdk = include_str!("../src/bridge/sdk.rs");
    let acp = include_str!("../src/bridge/acp.rs");
    assert!(sdk.contains("present_tool"));
    assert!(acp.contains("present_tool"));
}
