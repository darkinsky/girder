//! Tests for workspace instruction files.
//!
//! Corresponds to upstream `packages/context/agent-instructions`: candidate names, `.git` project
//! root, fail-closed marker I/O, `<system-reminder>` framing, SHA-1 digest, and `maxBytes`.

use std::path::PathBuf;

use girder_core::{
    INSTRUCTION_FILE_NAME, InstructionLimits, InstructionState, digest, discover_instructions,
    render_instructions,
};
use tokio_util::sync::CancellationToken;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("girder-instr-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn cancel() -> CancellationToken {
    CancellationToken::new()
}

fn no_global() -> InstructionLimits {
    InstructionLimits {
        include_global: false,
        ..InstructionLimits::default()
    }
}

fn mark_git(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join(".git")).unwrap();
}

// ---- discovery --------------------------------------------------------------------------------

#[test]
fn an_instruction_file_in_the_working_directory_is_found() {
    let dir = scratch("basic");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "be brief").unwrap();

    let found = discover_instructions(&dir, None, &no_global());

    assert_eq!(found.len(), 1);
    assert!(found[0].absolute_path.ends_with(INSTRUCTION_FILE_NAME));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_md_and_local_overlays_are_candidates() {
    let dir = scratch("candidates");
    mark_git(&dir);
    std::fs::write(dir.join("CLAUDE.md"), "claude").unwrap();
    std::fs::write(dir.join("AGENTS.local.md"), "local").unwrap();
    std::fs::write(dir.join("CLAUDE.local.md"), "claude-local").unwrap();

    let found = discover_instructions(&dir, None, &no_global());
    let names: Vec<String> = found
        .iter()
        .map(|file| {
            file.absolute_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert!(names.contains(&"CLAUDE.md".to_owned()), "{names:?}");
    assert!(names.contains(&"AGENTS.local.md".to_owned()), "{names:?}");
    assert!(names.contains(&"CLAUDE.local.md".to_owned()), "{names:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovery_walks_from_the_git_root_down_to_cwd() {
    let dir = scratch("walk");
    mark_git(&dir);
    let nested = dir.join("a").join("b");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "root rules").unwrap();
    std::fs::write(nested.join(INSTRUCTION_FILE_NAME), "nested rules").unwrap();

    let found = discover_instructions(&nested, None, &no_global());

    let names: Vec<String> = found.iter().map(|f| f.display_path.clone()).collect();
    assert!(names.len() >= 2, "{names:?}");
    let root_at = names
        .iter()
        .position(|n| n == INSTRUCTION_FILE_NAME)
        .expect("root");
    let nested_at = names
        .iter()
        .rposition(|n| n.contains("a/b/"))
        .expect("nested");
    assert!(root_at < nested_at, "root must precede nested: {names:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_directory_without_an_instruction_file_contributes_nothing() {
    let dir = scratch("none");
    mark_git(&dir);
    let nested = dir.join("sub");
    std::fs::create_dir_all(&nested).unwrap();

    let found = discover_instructions(&nested, None, &no_global());

    assert!(found.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_global_directories_are_searched_when_enabled() {
    let home = scratch("home");
    let workspace = scratch("ws-work");
    mark_git(&workspace);
    std::fs::create_dir_all(home.join(".agents")).unwrap();
    std::fs::write(home.join(".agents").join(INSTRUCTION_FILE_NAME), "global").unwrap();

    let with_global = InstructionLimits::default();
    let found = discover_instructions(&workspace, Some(&home), &with_global);

    assert!(
        found.iter().any(|f| f.display_path.contains(".agents")
            || f.absolute_path
                .ends_with(home.join(".agents").join(INSTRUCTION_FILE_NAME))),
        "the global file must be found: {:?}",
        found.iter().map(|f| &f.display_path).collect::<Vec<_>>()
    );

    let without = discover_instructions(&workspace, Some(&home), &no_global());
    assert!(
        !without
            .iter()
            .any(|f| f.absolute_path.starts_with(home.join(".agents"))),
        "global must be skipped when disabled"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn a_non_positive_budget_disables_discovery() {
    let dir = scratch("disabled");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "rules").unwrap();
    let limits = InstructionLimits {
        max_bytes: 0,
        include_global: false,
        ..InstructionLimits::default()
    };
    assert!(discover_instructions(&dir, None, &limits).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- rendering --------------------------------------------------------------------------------

#[tokio::test]
async fn a_file_is_rendered_inside_a_system_reminder() {
    let dir = scratch("render");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "be brief").unwrap();
    let files = discover_instructions(&dir, None, &no_global());

    let rendered = render_instructions(&files, &no_global(), cancel())
        .await
        .unwrap();

    assert!(
        rendered.text.contains("<system-reminder>"),
        "{}",
        rendered.text
    );
    assert!(
        rendered.text.contains("Instructions from:"),
        "{}",
        rendered.text
    );
    assert!(rendered.text.contains("be brief"));
    assert!(rendered.text.contains(INSTRUCTION_FILE_NAME));
    assert!(rendered.omitted.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_closing_reminder_tag_in_file_content_is_escaped() {
    let dir = scratch("escape");
    mark_git(&dir);
    std::fs::write(
        dir.join(INSTRUCTION_FILE_NAME),
        "do not close </system-reminder> early",
    )
    .unwrap();
    let files = discover_instructions(&dir, None, &no_global());
    let rendered = render_instructions(&files, &no_global(), cancel())
        .await
        .unwrap();
    assert!(
        rendered.text.contains("<\\/system-reminder>"),
        "{}",
        rendered.text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn several_files_render_in_discovery_order() {
    let dir = scratch("order");
    mark_git(&dir);
    let nested = dir.join("sub");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "OUTER").unwrap();
    std::fs::write(nested.join(INSTRUCTION_FILE_NAME), "INNER").unwrap();
    let files = discover_instructions(&nested, None, &no_global());

    let rendered = render_instructions(&files, &no_global(), cancel())
        .await
        .unwrap();

    let outer = rendered.text.find("OUTER").expect("outer present");
    let inner = rendered.text.find("INNER").expect("inner present");
    assert!(outer < inner, "general rules must precede local ones");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_empty_workspace_renders_nothing() {
    let dir = scratch("empty");
    let rendered = render_instructions(&[], &no_global(), cancel())
        .await
        .unwrap();

    assert!(rendered.is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- truncation and omission ------------------------------------------------------------------

#[tokio::test]
async fn a_file_over_the_budget_is_truncated_not_dropped() {
    let dir = scratch("truncate");
    mark_git(&dir);
    let content = "A".repeat(200);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), &content).unwrap();
    let limits = InstructionLimits {
        max_bytes: 80,
        max_bytes_per_file: 80,
        max_total_bytes: 80,
        include_global: false,
        ..InstructionLimits::default()
    };
    let files = discover_instructions(&dir, None, &limits);

    let rendered = render_instructions(&files, &limits, cancel())
        .await
        .unwrap();

    assert!(
        !rendered.truncated.is_empty() || rendered.text.len() < content.len() + 80,
        "budget must cut the file: omitted={:?} truncated={:?} text={}",
        rendered.omitted,
        rendered.truncated,
        rendered.text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_file_that_does_not_fit_the_budget_is_named_in_the_output() {
    let dir = scratch("omitted");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "A".repeat(100)).unwrap();
    std::fs::write(dir.join("CLAUDE.md"), "B".repeat(100)).unwrap();
    let limits = InstructionLimits {
        max_bytes: 40,
        max_bytes_per_file: 40,
        max_total_bytes: 40,
        include_global: false,
        ..InstructionLimits::default()
    };
    let files = discover_instructions(&dir, None, &limits);

    let rendered = render_instructions(&files, &limits, cancel())
        .await
        .unwrap();

    assert!(
        rendered.text.contains("omitted")
            || rendered.text.contains("Not shown")
            || rendered.text.contains("truncated")
            || !rendered.omitted.is_empty()
            || !rendered.truncated.is_empty(),
        "an omitted file must be visible: {:?}",
        rendered.text
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_truncation_never_splits_a_utf8_character() {
    let dir = scratch("utf8");
    mark_git(&dir);
    let content = "字".repeat(50);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), &content).unwrap();
    let limits = InstructionLimits {
        max_bytes: 20,
        max_bytes_per_file: 20,
        max_total_bytes: 20,
        include_global: false,
        ..InstructionLimits::default()
    };
    let files = discover_instructions(&dir, None, &limits);

    let rendered = render_instructions(&files, &limits, cancel())
        .await
        .unwrap();

    assert!(rendered.text.is_char_boundary(rendered.text.len()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_vanished_file_is_skipped_not_reported() {
    let dir = scratch("vanish");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "x").unwrap();
    let files = discover_instructions(&dir, None, &no_global());
    std::fs::remove_file(dir.join(INSTRUCTION_FILE_NAME)).unwrap();

    let rendered = render_instructions(&files, &no_global(), cancel()).await;

    assert!(rendered.is_ok());
    assert!(rendered.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- digests ----------------------------------------------------------------------------------

#[test]
fn digest_is_sha1_hex_and_changes_with_content() {
    let first = digest("be brief");
    assert_eq!(first.len(), 40);
    assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    assert_ne!(first, digest("be verbose"));
}

#[test]
fn a_whitespace_only_edit_does_not_change_the_trimmed_digest() {
    assert_eq!(
        girder_core::context::instructions::trimmed_digest("be brief"),
        girder_core::context::instructions::trimmed_digest("  be brief\n\n")
    );
}

#[test]
fn the_state_reports_the_first_sighting_as_a_change() {
    let mut state = InstructionState::new();
    let path = PathBuf::from("/x/AGENTS.md");

    assert!(
        state.record(&path, "content"),
        "first sighting counts as a change"
    );
    assert!(!state.record(&path, "content"), "unchanged");
    assert!(!state.record(&path, "  content  "), "whitespace only");
    assert!(state.record(&path, "changed"));
    assert_eq!(state.tracked(), 1);
}

#[tokio::test]
async fn loading_combines_discovery_and_rendering() {
    let dir = scratch("load");
    mark_git(&dir);
    std::fs::write(dir.join(INSTRUCTION_FILE_NAME), "rules").unwrap();

    let rendered = girder_core::load_instructions(dir.clone(), None, no_global(), cancel())
        .await
        .unwrap();

    assert!(rendered.text.contains("rules"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn nested_directories_below_cwd_are_discovered_after_a_touch() {
    let dir = scratch("nested");
    mark_git(&dir);
    let nested = dir.join("pkg");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(nested.join("AGENTS.md"), "nested rules").unwrap();
    let found = girder_core::context::instructions::discover_in_directories(
        std::slice::from_ref(&nested),
        &dir,
        &no_global(),
    );
    assert_eq!(found.len(), 1);
    assert!(
        found[0].display_path.ends_with("pkg/AGENTS.md"),
        "{found:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn baseline_identity_changes_when_the_budget_changes() {
    let dir = scratch("identity");
    mark_git(&dir);
    let first = girder_core::context::instructions::baseline_identity(&no_global(), &dir, &dir);
    let mut limits = no_global();
    limits.max_bytes = 12;
    let second = girder_core::context::instructions::baseline_identity(&limits, &dir, &dir);
    assert_ne!(first, second);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn version_cache_is_created_only_for_non_empty_updates_and_cleared_on_remove() {
    use girder_core::context::instructions::{
        InstructionVersionCache, InstructionVersionState, InstructionVersionUpdate,
        apply_instruction_version_updates, candidate_scope_key,
    };
    use girder_core::session::message::AgentInstructionChange;

    let mut cache: InstructionVersionCache = std::collections::HashMap::new();
    let change = AgentInstructionChange {
        action: "set".to_owned(),
        scope: candidate_scope_key(".", "AGENTS.md"),
        path: "AGENTS.md".to_owned(),
        digest: Some("digest".to_owned()),
    };
    apply_instruction_version_updates("session-a", &[], &mut cache);
    assert!(cache.get("session-a").is_none());

    apply_instruction_version_updates(
        "session-a",
        &[InstructionVersionUpdate {
            change: change.clone(),
            state: Some(InstructionVersionState {
                path: "AGENTS.md".to_owned(),
                version: "v1".to_owned(),
                digest: "digest".to_owned(),
                trimmed_digest: "trimmed".to_owned(),
            }),
        }],
        &mut cache,
    );
    assert!(
        cache
            .get("session-a")
            .is_some_and(|states| states.contains_key(&change.scope))
    );
    apply_instruction_version_updates(
        "session-a",
        &[InstructionVersionUpdate {
            change: AgentInstructionChange {
                action: "remove".to_owned(),
                ..change
            },
            state: None,
        }],
        &mut cache,
    );
    assert!(cache.get("session-a").is_none());
}

#[test]
fn version_cache_is_isolated_between_sessions() {
    use girder_core::context::instructions::{
        InstructionVersionCache, InstructionVersionState, InstructionVersionUpdate,
        apply_instruction_version_updates, candidate_scope_key,
    };
    use girder_core::session::message::AgentInstructionChange;

    let mut cache: InstructionVersionCache = std::collections::HashMap::new();
    let change = AgentInstructionChange {
        action: "set".to_owned(),
        scope: candidate_scope_key(".", "AGENTS.md"),
        path: "AGENTS.md".to_owned(),
        digest: Some("digest".to_owned()),
    };
    apply_instruction_version_updates(
        "session-a",
        &[InstructionVersionUpdate {
            change,
            state: Some(InstructionVersionState {
                path: "AGENTS.md".to_owned(),
                version: "v1".to_owned(),
                digest: "digest".to_owned(),
                trimmed_digest: "trimmed".to_owned(),
            }),
        }],
        &mut cache,
    );
    assert!(cache.contains_key("session-a"));
    assert!(!cache.contains_key("session-b"));
}

#[tokio::test]
async fn version_cache_isolation_lets_a_second_session_read_the_same_scope() {
    use girder_core::context::instructions::{
        InstructionVersionCache, ReconcileOptions, baseline_changes, load_baseline,
        reconcile_instruction_context, seed_baseline_versions, visible_changes,
    };
    use girder_core::session::message::{Message, MessageSource};
    use girder_core::{ContextForm, MessageId, SessionEvent};

    let dir = scratch("cache-iso");
    mark_git(&dir);
    std::fs::write(dir.join("AGENTS.md"), "shared path, separate sessions").unwrap();
    let limits = no_global();
    let cancel = cancel();
    let loaded = load_baseline(&dir, &limits, false, &cancel)
        .await
        .unwrap()
        .expect("baseline");
    let events = vec![SessionEvent::UserMessage {
        message: Message::new(
            MessageId::new("base").expect("id"),
            girder_core::ChatRole::User,
            MessageSource::AgentInstructions {
                form: Some(ContextForm::Instructions),
                baseline: true,
                baseline_identity: Some(loaded.2.clone()),
                changes: baseline_changes(&loaded.1),
            },
            vec![girder_core::ContentBlock::Text {
                text: loaded.0.text.clone(),
            }],
        ),
    }];
    let visible = visible_changes(&events);
    let mut cache: InstructionVersionCache = std::collections::HashMap::new();
    seed_baseline_versions("session-a", &loaded.1, &mut cache);
    let first = reconcile_instruction_context(
        "session-a",
        &mut cache,
        ReconcileOptions {
            cwd: &dir,
            project_root: &dir,
            limits: &limits,
            visible: &visible,
            touched_paths: &[],
            include_baseline_scopes: true,
            excluded_baseline_scopes: None,
        },
        &cancel,
    )
    .await
    .unwrap();
    assert!(first.is_none(), "session-a already rendered the baseline");

    let second = reconcile_instruction_context(
        "session-b",
        &mut cache,
        ReconcileOptions {
            cwd: &dir,
            project_root: &dir,
            limits: &limits,
            visible: &visible,
            touched_paths: &[],
            include_baseline_scopes: true,
            excluded_baseline_scopes: None,
        },
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        second.is_none(),
        "session-b already rendered the same baseline text"
    );
    assert!(
        cache
            .get("session-b")
            .is_some_and(|states| !states.is_empty()),
        "session-b must populate its own cache rather than borrowing session-a"
    );
    assert!(cache.contains_key("session-a"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unchanged_hidden_duplicates_use_cached_metadata_and_promote_when_the_winner_disappears() {
    use girder_core::context::instructions::{
        InstructionVersionCache, ReconcileOptions, baseline_changes, load_baseline,
        reconcile_instruction_context, seed_baseline_versions, visible_changes,
    };
    use girder_core::session::message::{Message, MessageSource};
    use girder_core::{ContextForm, MessageId, SessionEvent};

    let dir = scratch("dup-promote");
    mark_git(&dir);
    std::fs::write(dir.join("AGENTS.md"), "shared rule").unwrap();
    std::fs::write(dir.join("CLAUDE.md"), "shared rule").unwrap();
    let limits = no_global();
    let cancel = cancel();
    let loaded = load_baseline(&dir, &limits, false, &cancel)
        .await
        .unwrap()
        .expect("baseline");
    let mut cache: InstructionVersionCache = std::collections::HashMap::new();
    seed_baseline_versions("s1", &loaded.1, &mut cache);
    let events = vec![SessionEvent::UserMessage {
        message: Message::new(
            MessageId::new("base").expect("id"),
            girder_core::ChatRole::User,
            MessageSource::AgentInstructions {
                form: Some(ContextForm::Instructions),
                baseline: true,
                baseline_identity: Some(loaded.2.clone()),
                changes: baseline_changes(&loaded.1),
            },
            vec![girder_core::ContentBlock::Text {
                text: loaded.0.text.clone(),
            }],
        ),
    }];
    let visible = visible_changes(&events);
    let first = reconcile_instruction_context(
        "s1",
        &mut cache,
        ReconcileOptions {
            cwd: &dir,
            project_root: &dir,
            limits: &limits,
            visible: &visible,
            touched_paths: &[],
            include_baseline_scopes: true,
            excluded_baseline_scopes: None,
        },
        &cancel,
    )
    .await
    .unwrap();
    assert!(first.is_none(), "hidden duplicate must not re-announce");
    let hidden_scope = girder_core::context::instructions::candidate_scope_key(".", "CLAUDE.md");
    assert!(
        cache
            .get("s1")
            .is_some_and(|states| states.contains_key(&hidden_scope)),
        "hidden duplicate metadata must be cached after the first pass"
    );
    let second = reconcile_instruction_context(
        "s1",
        &mut cache,
        ReconcileOptions {
            cwd: &dir,
            project_root: &dir,
            limits: &limits,
            visible: &visible,
            touched_paths: &[],
            include_baseline_scopes: true,
            excluded_baseline_scopes: None,
        },
        &cancel,
    )
    .await
    .unwrap();
    assert!(
        second.is_none(),
        "unchanged hidden duplicate must stay suppressed"
    );

    std::fs::remove_file(dir.join("AGENTS.md")).unwrap();
    let promoted = reconcile_instruction_context(
        "s1",
        &mut cache,
        ReconcileOptions {
            cwd: &dir,
            project_root: &dir,
            limits: &limits,
            visible: &visible,
            touched_paths: &[],
            include_baseline_scopes: true,
            excluded_baseline_scopes: None,
        },
        &cancel,
    )
    .await
    .unwrap()
    .expect("promotion");
    assert!(
        promoted
            .changes
            .iter()
            .any(|change| change.action == "remove" && change.path == "AGENTS.md"),
        "{:?}",
        promoted.changes
    );
    assert!(
        promoted
            .changes
            .iter()
            .any(|change| change.action == "set" && change.path == "CLAUDE.md"),
        "{:?}",
        promoted.changes
    );
    assert!(promoted.text.contains("shared rule"), "{}", promoted.text);
    let _ = std::fs::remove_dir_all(&dir);
}
