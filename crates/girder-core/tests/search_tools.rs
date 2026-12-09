//! Tests for `glob` and `grep` aligned with upstream `tool-fs-search`.

use girder_core::{ToolResult, ToolRunContext, ToolValue, glob_tool, grep_tool};

fn scratch(name: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("girder-search-{name}-{}-{n}", std::process::id()));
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

async fn run_glob(dir: &std::path::Path, args: serde_json::Value) -> ToolResult {
    let tool = glob_tool(dir.to_path_buf());
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("a lookup is a result")
}

async fn run_grep(dir: &std::path::Path, args: serde_json::Value) -> ToolResult {
    let tool = grep_tool(dir.to_path_buf());
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("a lookup is a result")
}

fn tree(name: &str) -> std::path::PathBuf {
    let dir = scratch(name);
    std::fs::create_dir_all(dir.join("src")).expect("created");
    std::fs::create_dir_all(dir.join(".git")).expect("created");
    std::fs::write(dir.join("main.rs"), "fn main() {}\n").expect("written");
    std::fs::write(dir.join("src/lib.rs"), "pub fn helper() {}\n").expect("written");
    std::fs::write(dir.join("src/app.ts"), "export const a = 1;\n").expect("written");
    std::fs::write(dir.join(".git/config.rs"), "fn vcs() {}\n").expect("written");
    dir
}

// ---- glob -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_suffix_pattern_finds_files_at_any_depth() {
    let dir = tree("glob-suffix");
    let res = run_glob(&dir, serde_json::json!({"pattern": "*.rs"})).await;
    let out = text_of(&res);
    assert!(out.contains("main.rs"), "{out}");
    assert!(out.contains("lib.rs"), "{out}");
    assert!(!out.contains("app.ts"), "{out}");
    assert!(json_of(&res)["paths"].is_array());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn vcs_directories_are_not_walked() {
    let dir = tree("glob-vcs");
    let res = run_glob(&dir, serde_json::json!({"pattern": "*.rs"})).await;
    let out = text_of(&res);
    assert!(!out.contains("config.rs"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_prefix_pattern_is_honoured() {
    let dir = tree("glob-prefix");
    let out = text_of(&run_glob(&dir, serde_json::json!({"pattern": "lib*"})).await);
    assert!(out.contains("lib.rs"), "{out}");
    assert!(!out.contains("main.rs"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_directory_prefix_narrows_the_walk() {
    let dir = tree("glob-dir");
    let out = text_of(&run_glob(&dir, serde_json::json!({"pattern": "src/*.rs"})).await);
    assert!(out.contains("lib.rs"), "{out}");
    assert!(!out.contains("main.rs"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn no_match_says_so() {
    let dir = tree("glob-none");
    let res = run_glob(&dir, serde_json::json!({"pattern": "*.xyz"})).await;
    assert_eq!(text_of(&res), "No files found");
    assert_eq!(json_of(&res)["paths"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn glob_caps_at_upstream_default_limit() {
    let dir = scratch("glob-limit");
    for index in 0..105 {
        std::fs::write(dir.join(format!("f{index:03}.rs")), "").expect("written");
    }
    let res = run_glob(&dir, serde_json::json!({"pattern": "*.rs"})).await;
    let val = json_of(&res);
    assert_eq!(val["paths"].as_array().expect("paths").len(), 100);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_missing_pattern_is_refused() {
    let dir = scratch("glob-missing");
    let res = run_glob(&dir, serde_json::json!({})).await;
    assert!(res.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_star_matches_every_name() {
    let dir = scratch("glob-star");
    std::fs::write(dir.join("a.anything"), "x").expect("written");
    let tool = glob_tool(dir.clone());
    let result = futures::executor::block_on((tool.execute)(
        serde_json::json!({"pattern": "*"}),
        ToolRunContext::default(),
    ))
    .expect("a result");
    assert!(text_of(&result).contains("a.anything"));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- grep -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_pattern_is_found_with_its_file_and_line() {
    let dir = scratch("grep-find");
    std::fs::write(dir.join("a.txt"), "first\nneedle here\n").expect("written");

    let res = run_grep(&dir, serde_json::json!({"pattern": "needle"})).await;
    let out = text_of(&res);
    assert!(out.contains("a.txt"), "{out}");
    assert!(out.contains("2"), "the line number is one-based: {out}");
    assert!(out.contains("needle here"), "{out}");
    let val = json_of(&res);
    let matches = val["matches"].as_array().expect("matches");
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["lineNumber"], 2);
    assert_eq!(matches[0]["line"], "needle here");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_is_case_sensitive_regex_by_default() {
    let dir = scratch("grep-case");
    std::fs::write(dir.join("a.txt"), "Needle\nlowercase needle\n").expect("written");

    let out = text_of(&run_grep(&dir, serde_json::json!({"pattern": "Needle"})).await);
    assert!(out.contains("Needle"), "{out}");
    assert!(!out.contains("lowercase"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_include_filters_files_and_rejects_negation() {
    let dir = tree("grep-include");
    let res = run_grep(
        &dir,
        serde_json::json!({"pattern": "const|fn", "include": "*.ts"}),
    )
    .await;
    let out = text_of(&res);
    assert!(out.contains("app.ts"), "{out}");
    assert!(!out.contains("main.rs"), "{out}");

    let bad = run_grep(
        &dir,
        serde_json::json!({"pattern": "fn", "include": "!*.rs"}),
    )
    .await;
    assert!(bad.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_of_no_match_says_so() {
    let dir = scratch("grep-none");
    std::fs::write(dir.join("a.txt"), "nothing\n").expect("written");
    let res = run_grep(&dir, serde_json::json!({"pattern": "absent"})).await;
    assert!(text_of(&res).contains("No matches found"));
    assert_eq!(json_of(&res)["matches"], serde_json::json!([]));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_path_argument_narrows_the_search() {
    let dir = tree("grep-path");
    std::fs::write(dir.join("main.rs"), "fn needle() {}\n").expect("written");
    std::fs::write(dir.join("src/lib.rs"), "fn needle() {}\n").expect("written");

    let out = text_of(
        &run_grep(
            &dir,
            serde_json::json!({"pattern": "needle", "path": "src"}),
        )
        .await,
    );
    assert!(out.contains("lib.rs"), "{out}");
    assert!(!out.contains("main.rs"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_binary_file_is_skipped_rather_than_reported() {
    let dir = scratch("grep-binary");
    std::fs::write(dir.join("a.bin"), [0xff, 0xfe, 0x00, 0x01]).expect("written");
    std::fs::write(dir.join("b.txt"), "needle\n").expect("written");

    let out = text_of(&run_grep(&dir, serde_json::json!({"pattern": "needle"})).await);
    assert!(out.contains("b.txt"), "{out}");
    assert!(!out.contains("a.bin"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn grep_without_a_pattern_is_refused() {
    let dir = scratch("grep-missing");
    let res = run_grep(&dir, serde_json::json!({})).await;
    assert!(res.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}
