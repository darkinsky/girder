//! Tests for `todo_write` aligned with upstream `tool-todo`.

use std::path::{Path, PathBuf};

use girder_core::{
    ToolResult, ToolRunContext, ToolValue, read_todos, todo_tool, todo_tool_with_options,
};

fn scratch(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("girder-todo-{name}-{}-{n}", std::process::id()));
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

async fn write(list: &Path, args: serde_json::Value) -> ToolResult {
    let tool = todo_tool(list.to_path_buf());
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("a list write is a result")
}

fn five_steps() -> serde_json::Value {
    serde_json::json!({
        "todos": [
            { "content": "read the failing test", "status": "completed" },
            { "content": "find the off-by-one", "status": "completed" },
            { "content": "fix the bounds check", "status": "in_progress" },
            { "content": "add a regression test", "status": "pending" },
            { "content": "run the suite", "status": "pending" }
        ]
    })
}

#[tokio::test]
async fn a_written_list_reads_back_with_upstream_summary_and_counts() {
    let dir = scratch("round-trip");
    let path = dir.join("todos.json");

    let result = write(&path, five_steps()).await;
    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        text_of(&result),
        "Updated todo list: 2 pending, 1 in progress, 2 completed."
    );
    let val = json_of(&result);
    assert_eq!(val["counts"]["pending"], 2);
    assert_eq!(val["counts"]["inProgress"], 1);
    assert_eq!(val["counts"]["completed"], 2);

    let todos = read_todos(&path);
    assert_eq!(todos.len(), 5);
    assert_eq!(todos[0].content, "read the failing test");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn content_is_trimmed_and_duplicates_are_refused() {
    let dir = scratch("trim-dup");
    let path = dir.join("todos.json");

    let ok = write(
        &path,
        serde_json::json!({
            "todos": [{ "content": "  trim me  ", "status": "pending" }]
        }),
    )
    .await;
    assert!(!ok.is_error);
    assert_eq!(read_todos(&path)[0].content, "trim me");

    let dup = write(
        &path,
        serde_json::json!({
            "todos": [
                { "content": "same", "status": "pending" },
                { "content": " same ", "status": "completed" }
            ]
        }),
    )
    .await;
    assert!(dup.is_error);
    assert_eq!(read_todos(&path).len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn two_active_steps_are_refused_unless_parallel_is_enabled() {
    let dir = scratch("two-active");
    let path = dir.join("todos.json");
    let args = serde_json::json!({
        "todos": [
            { "content": "a", "status": "in_progress" },
            { "content": "b", "status": "in_progress" }
        ]
    });

    assert!(write(&path, args.clone()).await.is_error);

    let parallel = todo_tool_with_options(path.clone(), true);
    let ok = (parallel.execute)(args, ToolRunContext::default())
        .await
        .expect("parallel");
    assert!(!ok.is_error);
    assert_eq!(json_of(&ok)["counts"]["inProgress"], 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn empty_content_and_unknown_status_are_refused() {
    let dir = scratch("invalid");
    let path = dir.join("todos.json");

    assert!(
        write(
            &path,
            serde_json::json!({ "todos": [{ "content": "   ", "status": "pending" }] })
        )
        .await
        .is_error
    );
    assert!(
        write(
            &path,
            serde_json::json!({ "todos": [{ "content": "a", "status": "done" }] })
        )
        .await
        .is_error
    );
    assert!(read_todos(&path).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_empty_list_is_accepted() {
    let dir = scratch("zero");
    let path = dir.join("todos.json");
    let result = write(&path, serde_json::json!({ "todos": [] })).await;
    assert!(!result.is_error);
    assert_eq!(
        text_of(&result),
        "Updated todo list: 0 pending, 0 in progress, 0 completed."
    );
    let _ = std::fs::remove_dir_all(&dir);
}
