//! Tests for `present` aligned with upstream `tool-deliverables`.

use std::sync::{Arc, Mutex};

use girder_core::{
    DeliverableKind, DeliverableSet, ToolResult, ToolRunContext, ToolValue, present_tool,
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

async fn run(
    dir: &std::path::Path,
    set: &Arc<Mutex<DeliverableSet>>,
    args: serde_json::Value,
) -> ToolResult {
    let tool = present_tool(dir.to_path_buf(), Arc::clone(set));
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("a presentation is a result")
}

#[tokio::test]
async fn presents_existing_files_and_infers_kind() {
    let dir = scratch("ok");
    std::fs::write(dir.join("report.md"), "# report").expect("written");
    std::fs::write(dir.join("sheet.csv"), "a,b").expect("written");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));

    let result = run(
        &dir,
        &set,
        serde_json::json!({
            "files": [
                { "path": "report.md", "description": "Summary report" },
                { "path": "sheet.csv" }
            ]
        }),
    )
    .await;

    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(text_of(&result), "Presented report.md\nPresented sheet.csv");
    let val = json_of(&result);
    assert_eq!(val["turn"], 1);
    assert_eq!(val["files"].as_array().unwrap().len(), 2);

    let set = set.lock().expect("unpoisoned");
    assert_eq!(set.len(), 2);
    assert_eq!(
        set.entries()[0].description.as_deref(),
        Some("Summary report")
    );
    assert_eq!(set.entries()[1].kind, DeliverableKind::Spreadsheet);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn missing_file_or_directory_or_empty_files_is_refused() {
    let dir = scratch("missing");
    std::fs::create_dir_all(dir.join("sub")).expect("created");
    let set = Arc::new(Mutex::new(DeliverableSet::new()));

    assert!(
        run(&dir, &set, serde_json::json!({ "files": [] }))
            .await
            .is_error
    );
    assert!(
        run(
            &dir,
            &set,
            serde_json::json!({ "files": [{ "path": "absent.md" }] })
        )
        .await
        .is_error
    );
    assert!(
        run(
            &dir,
            &set,
            serde_json::json!({ "files": [{ "path": "sub" }] })
        )
        .await
        .is_error
    );
    assert_eq!(set.lock().expect("unpoisoned").len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}
