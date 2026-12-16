//! Tests for the `skill` and `lsp` tools aligned with upstream DSH contracts.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use girder_core::{
    LspAnswer, LspLocation, LspOperation, LspPosition, LspRange, LspRegistry, SkillDefinition,
    SkillRegistry, SkillSummary, StaticLsp, StaticSkills, ToolResult, ToolRunContext, lsp_tool,
    skill_tool,
};

fn scratch(name: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-skill-lsp-{name}-{}-{n}",
        std::process::id()
    ));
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

fn summary(name: &str, provider: &str, layer: u32) -> SkillSummary {
    SkillSummary::new(name, format!("{name} from {provider}"), provider, layer)
}

fn skill(name: &str, provider: &str, layer: u32) -> SkillDefinition {
    SkillDefinition::new(summary(name, provider, layer), format!("body of {name}")).expect("valid")
}

fn skills_registry(provider: StaticSkills) -> Arc<SkillRegistry> {
    let registry = SkillRegistry::new();
    registry.register(Arc::new(provider)).expect("registered");
    Arc::new(registry)
}

async fn run_skill(registry: &Arc<SkillRegistry>, args: serde_json::Value) -> ToolResult {
    let tool = skill_tool(Arc::clone(registry));
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("a lookup is a result")
}

fn rust_registry(line: u32, character: u32, answer: LspAnswer) -> Arc<LspRegistry> {
    let mut server = StaticLsp::new("rust", vec!["rs".to_owned()]);
    server.answer(line, character, answer);
    let registry = LspRegistry::new();
    registry.register(Arc::new(server)).expect("registered");
    Arc::new(registry)
}

async fn hover_at(dir: &Path, source: &str, character: u32) -> ToolResult {
    let file = dir.join("a.rs");
    std::fs::write(&file, format!("{source}\n")).expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);
    let tool = lsp_tool(registry);
    (tool.execute)(
        serde_json::json!({
            "operation": "hover",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": character
        }),
        ToolRunContext::default().in_workspace(dir),
    )
    .await
    .expect("a lookup is a result")
}

// ---- the skill tool ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_or_blank_name_is_rejected() {
    let mut provider = StaticSkills::new("builtin", 0);
    provider.add(skill("review", "builtin", 0));
    let registry = skills_registry(provider);

    for args in [serde_json::json!({}), serde_json::json!({"name": "  "})] {
        let result = run_skill(&registry, args).await;
        assert!(result.is_error, "{}", text_of(&result));
        assert!(text_of(&result).contains("name"), "{}", text_of(&result));
    }
}

#[tokio::test]
async fn higher_layer_provider_shadows_lower_layer_on_load() {
    let mut builtin = StaticSkills::new("builtin", 0);
    builtin.add(skill("review", "builtin", 0));
    let mut project = StaticSkills::new("project", 10);
    project.add(skill("review", "project", 10));

    let registry = SkillRegistry::new();
    registry.register(Arc::new(builtin)).expect("registered");
    registry.register(Arc::new(project)).expect("registered");
    let registry = Arc::new(registry);

    let result = run_skill(&registry, serde_json::json!({"name": "review"})).await;
    let out = text_of(&result);
    assert!(!result.is_error, "{out}");
    assert!(out.contains("review from project"), "{out}");
    assert!(!out.contains("review from builtin"), "{out}");
}

#[tokio::test]
async fn a_name_loads_the_body() {
    let mut provider = StaticSkills::new("builtin", 0);
    provider.add(skill("review", "builtin", 0));
    let registry = skills_registry(provider);

    let result = run_skill(&registry, serde_json::json!({"name": "review"})).await;
    let out = text_of(&result);

    assert!(!result.is_error, "{out}");
    assert!(out.contains("body of review"), "{out}");
}

#[tokio::test]
async fn a_loaded_skill_names_its_files_without_inlining_them() {
    let mut provider = StaticSkills::new("builtin", 0);
    provider.add(
        skill("review", "builtin", 0)
            .with_file("template.md", "# heading\nbody\n")
            .with_file("checklist.txt", "one\n"),
    );
    let registry = skills_registry(provider);

    let out = text_of(&run_skill(&registry, serde_json::json!({"name": "review"})).await);

    assert!(out.contains("template.md"), "{out}");
    assert!(out.contains("checklist.txt"), "{out}");
    assert!(
        !out.contains("# heading"),
        "the file's contents must not be inlined: {out}"
    );
}

#[tokio::test]
async fn a_skill_with_no_files_says_so() {
    let mut provider = StaticSkills::new("builtin", 0);
    provider.add(skill("review", "builtin", 0));
    let registry = skills_registry(provider);

    let out = text_of(&run_skill(&registry, serde_json::json!({"name": "review"})).await);

    assert!(out.contains("no files"), "{out}");
}

#[tokio::test]
async fn an_unknown_name_lists_what_does_exist() {
    let mut provider = StaticSkills::new("builtin", 0);
    provider.add(skill("review", "builtin", 0));
    provider.add(skill("deploy", "builtin", 0));
    let registry = skills_registry(provider);

    let result = run_skill(&registry, serde_json::json!({"name": "reviw"})).await;
    let out = text_of(&result);

    assert!(result.is_error, "{out}");
    assert!(out.contains("reviw"), "the mistake is named: {out}");
    assert!(out.contains("review"), "the alternatives are named: {out}");
    assert!(out.contains("deploy"), "{out}");
}

#[tokio::test]
async fn an_unknown_name_in_an_empty_registry_says_no_skills_exist() {
    let registry = skills_registry(StaticSkills::new("builtin", 0));

    let result = run_skill(&registry, serde_json::json!({"name": "review"})).await;

    assert!(result.is_error);
    assert!(
        text_of(&result).contains("no skills"),
        "{}",
        text_of(&result)
    );
}

#[test]
fn the_skill_schema_declares_name_as_required() {
    let registry = skills_registry(StaticSkills::new("builtin", 0));

    let tool = skill_tool(registry);
    let required = tool.parameters["required"]
        .as_array()
        .expect("required array");
    assert!(
        required.iter().any(|field| field == "name"),
        "{:?}",
        tool.parameters
    );
    assert!(tool.parameters["properties"]["name"].is_object());
    assert!(tool.is_concurrency_safe.is_some());
}

// ---- 1-based UTF-16 character -> 0-based UTF-16 column ---------------------------------------

async fn assert_column(name: &str, source: &str, character: u32, expected: u32) {
    let dir = scratch(name);
    let file = dir.join("a.rs");
    std::fs::write(&file, format!("{source}\n")).expect("written");
    let registry = rust_registry(0, expected, LspAnswer::Text("reached".to_owned()));
    let tool = lsp_tool(registry);

    let result = (tool.execute)(
        serde_json::json!({
            "operation": "hover",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": character
        }),
        ToolRunContext::default().in_workspace(dir.as_path()),
    )
    .await
    .expect("a lookup is a result");

    assert_eq!(
        text_of(&result),
        "reached",
        "{source:?} character {character} should be UTF-16 column {expected}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_ascii_character_reaches_its_index() {
    assert_column("utf16-ascii", "hello", 1, 0).await;
    assert_column("utf16-ascii", "hello", 2, 1).await;
    assert_column("utf16-ascii", "hello", 5, 4).await;
}

#[tokio::test]
async fn the_second_character_of_a_chinese_line_reaches_column_one() {
    assert_column("utf16-chinese", "中文", 1, 0).await;
    assert_column("utf16-chinese", "中文", 2, 1).await;
    assert_column("utf16-chinese", "中文", 3, 2).await;
}

#[tokio::test]
async fn an_emoji_takes_two_utf16_units() {
    // Upstream `tool-lsp` accepts 1-based UTF-16 character offsets directly (`column = character - 1`).
    assert_column("utf16-emoji", "😀x", 1, 0).await;
    assert_column("utf16-emoji", "😀x", 3, 2).await;
    assert_column("utf16-emoji", "😀x", 4, 3).await;
}

#[tokio::test]
async fn one_past_the_last_utf16_unit_is_the_end_of_the_line() {
    assert_column("utf16-end", "abc", 4, 3).await;
    assert_column("utf16-end", "😀", 3, 2).await;
    assert_column("utf16-end", "a中b😀c", 7, 6).await;
}

#[tokio::test]
async fn an_empty_line_addresses_only_its_first_position() {
    assert_column("utf16-empty", "", 1, 0).await;
}

#[tokio::test]
async fn a_character_past_the_end_is_refused() {
    let dir = scratch("utf16-past-end");

    let past_end = hover_at(&dir, "abc", 5).await;
    assert!(past_end.is_error, "{}", text_of(&past_end));
    assert!(text_of(&past_end).contains('5'), "{}", text_of(&past_end));

    let past_empty = hover_at(&dir, "", 2).await;
    assert!(past_empty.is_error, "{}", text_of(&past_empty));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_zero_position_is_refused_because_the_input_is_one_based() {
    let dir = scratch("utf16-zero");
    let registry = rust_registry(0, 0, LspAnswer::Text("reached".to_owned()));
    let file = dir.join("a.rs");
    std::fs::write(&file, "abc\n").expect("written");

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "hover",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": 0
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error, "{}", text_of(&result));
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- the lsp tool ---------------------------------------------------------------------------

#[tokio::test]
async fn a_definition_query_reaches_the_server_with_a_converted_position() {
    let dir = scratch("lsp-definition");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn main() {}\n").expect("written");
    let registry = rust_registry(
        0,
        3,
        LspAnswer::Locations(vec![LspLocation {
            path: file.clone(),
            range: LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 7)),
        }]),
    );

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "goToDefinition",
                "file_path": file.to_str().expect("utf-8"),
                "line": 1,
                "character": 4
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert!(out.contains("a.rs:1:4"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reference_answer_reports_every_location_one_based() {
    let dir = scratch("lsp-references");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\nfn b() {}\n").expect("written");
    let registry = rust_registry(
        0,
        0,
        LspAnswer::Locations(vec![
            LspLocation {
                path: file.clone(),
                range: LspRange::new(LspPosition::new(0, 0), LspPosition::new(0, 2)),
            },
            LspLocation {
                path: file.clone(),
                range: LspRange::new(LspPosition::new(1, 0), LspPosition::new(1, 2)),
            },
        ]),
    );

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "findReferences",
                "file_path": file.to_str().expect("utf-8"),
                "line": 1,
                "character": 1
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert!(out.contains("2 location(s)"), "{out}");
    assert!(out.contains("a.rs:1:1"), "{out}");
    assert!(out.contains("a.rs:2:1"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_answered_location_on_a_chinese_line_is_reported_one_based_utf16() {
    let dir = scratch("lsp-location-chinese");
    let file = dir.join("a.rs");
    std::fs::write(&file, "中文 a\n").expect("written");
    let registry = rust_registry(
        0,
        0,
        LspAnswer::Locations(vec![LspLocation {
            path: file.clone(),
            range: LspRange::new(LspPosition::new(0, 3), LspPosition::new(0, 4)),
        }]),
    );

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "goToDefinition",
                "file_path": file.to_str().expect("utf-8"),
                "line": 1,
                "character": 1
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert!(out.contains("a.rs:1:4"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn nothing_is_an_answer_rather_than_a_failure() {
    let dir = scratch("lsp-nothing");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "goToDefinition",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": 1
        }),
        ToolRunContext::default().in_workspace(dir.as_path()),
    )
    .await
    .expect("a lookup is a result");

    assert!(!result.is_error, "{}", text_of(&result));
    assert!(text_of(&result).contains("nothing"), "{}", text_of(&result));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_empty_location_list_is_distinct_from_nothing() {
    let dir = scratch("lsp-empty-list");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Locations(Vec::new()));

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "goToImplementation",
                "file_path": file.to_str().expect("utf-8"),
                "line": 1,
                "character": 1
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert!(out.contains("no locations"), "{out}");
    assert!(!out.contains("could not determine"), "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unserved_extension_names_the_ones_that_are_served() {
    let dir = scratch("lsp-unserved");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "goToDefinition",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": 1
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error);
    assert!(text_of(&result).contains(".rs"), "{}", text_of(&result));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_line_past_the_end_is_an_error_that_names_the_line() {
    let dir = scratch("lsp-bad-line");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "goToDefinition",
            "file_path": file.to_str().expect("utf-8"),
            "line": 99,
            "character": 1
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error);
    assert!(text_of(&result).contains("99"), "{}", text_of(&result));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unknown_operation_is_refused_by_name() {
    let dir = scratch("lsp-bad-operation");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "symbols",
            "file_path": file.to_str().expect("utf-8"),
            "line": 1,
            "character": 1
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error);
    assert!(text_of(&result).contains("symbols"), "{}", text_of(&result));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_missing_path_is_refused() {
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({"operation": "goToDefinition", "line": 1, "character": 1}),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error);
    assert!(
        text_of(&result).contains("file_path"),
        "{}",
        text_of(&result)
    );
}

#[tokio::test]
async fn an_unreadable_file_is_refused_with_its_path() {
    let dir = scratch("lsp-missing-file");
    let registry = rust_registry(0, 0, LspAnswer::Nothing);

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "goToDefinition",
            "file_path": dir.join("absent.rs").to_str().expect("utf-8"),
            "line": 1,
            "character": 1
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("a lookup is a result");

    assert!(result.is_error);
    assert!(
        text_of(&result).contains("absent.rs"),
        "{}",
        text_of(&result)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_session_workspace_is_the_default_root() {
    let dir = scratch("lsp-context-root");
    std::fs::write(dir.join("a.rs"), "fn main() {}\n").expect("written");
    let registry = rust_registry(0, 0, LspAnswer::Text("hovered".to_owned()));

    let result = (lsp_tool(registry).execute)(
        serde_json::json!({
            "operation": "hover",
            "file_path": "a.rs",
            "line": 1,
            "character": 1
        }),
        ToolRunContext::default().in_workspace(dir.as_path()),
    )
    .await
    .expect("a lookup is a result");

    assert_eq!(text_of(&result), "hovered");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn each_operation_name_reaches_its_own_protocol_method() {
    for (name, operation) in [
        ("goToDefinition", LspOperation::Definition),
        ("findReferences", LspOperation::References),
        ("goToImplementation", LspOperation::Implementation),
        ("hover", LspOperation::Hover),
    ] {
        let dir = scratch("lsp-operations");
        let file = dir.join("a.rs");
        std::fs::write(&file, "fn a() {}\n").expect("written");
        let registry = rust_registry(0, 0, LspAnswer::Text(operation.method().to_owned()));

        let out = text_of(
            &(lsp_tool(registry).execute)(
                serde_json::json!({
                    "operation": name,
                    "file_path": file.to_str().expect("utf-8"),
                    "line": 1,
                    "character": 1
                }),
                ToolRunContext::default().in_workspace(dir.as_path()),
            )
            .await
            .expect("a lookup is a result"),
        );

        assert_eq!(out, operation.method(), "`{name}` sent the wrong method");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn a_crlf_line_does_not_shift_the_column() {
    let dir = scratch("lsp-crlf");
    let file = dir.join("a.rs");
    std::fs::write(&file, "ab\r\ncd\r\n").expect("written");
    let registry = rust_registry(0, 2, LspAnswer::Text("end of line".to_owned()));

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "hover",
                "file_path": file.to_str().expect("utf-8"),
                "line": 1,
                "character": 3
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert_eq!(out, "end of line", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_last_line_of_a_file_that_ends_in_a_newline_is_addressable() {
    let dir = scratch("lsp-final-line");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn a() {}\n").expect("written");
    let registry = rust_registry(1, 0, LspAnswer::Text("blank last line".to_owned()));

    let out = text_of(
        &(lsp_tool(registry).execute)(
            serde_json::json!({
                "operation": "hover",
                "file_path": file.to_str().expect("utf-8"),
                "line": 2,
                "character": 1
            }),
            ToolRunContext::default().in_workspace(dir.as_path()),
        )
        .await
        .expect("a lookup is a result"),
    );

    assert_eq!(out, "blank last line", "{out}");
    let _ = std::fs::remove_dir_all(&dir);
}
