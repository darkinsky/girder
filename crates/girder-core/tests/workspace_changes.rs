//! Tests for workspace-changes aligned with upstream `workspace-changes`.

use girder_core::deliverables::workspace_changes::compare::compare_text;

use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use girder_core::deliverables::workspace_changes::ChangesConfig;
use girder_core::deliverables::workspace_changes::git::{GitLimits, GitRunner};
use girder_core::deliverables::workspace_changes::recorder::{RecorderEnvironment, TurnRecorder};
use girder_core::{MemorySession, Session, SessionEvent};

fn scratch(name: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-workspace-changes-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    dir
}

fn git(cwd: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_COUNT", "0")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn env(git_available: bool) -> RecorderEnvironment {
    let config = ChangesConfig::default();
    RecorderEnvironment {
        git: git_available.then(|| {
            GitRunner::new(
                "git",
                GitLimits {
                    timeout_ms: config.timeout_ms,
                    output_max_bytes: config.output_max_bytes,
                },
            )
        }),
        temp_root: std::env::temp_dir(),
        config,
    }
}

async fn session() -> Arc<MemorySession> {
    Arc::new(MemorySession::new())
}

#[tokio::test]
async fn git_snapshot_records_turn_changes_and_dispose_drops_summaries() {
    let cwd = scratch("repo");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "l1\nl2\nl3\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    std::fs::write(cwd.join("a.txt"), "l1\nl2 model\nl3\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { turn: 1 }).then_some(index as u64)
        })
        .expect("workspace/changes");
    let summary = recorder.summary(seq).await.expect("summary");
    assert_eq!(summary.turn, 1);
    assert!(summary.files.iter().any(|file| file.path == "a.txt"));
    assert!(summary.snapshot.is_some());
    recorder.dispose().await;
    assert!(recorder.summary(seq).await.is_none());
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn without_git_lists_only_file_tool_edits() {
    let cwd = scratch("plain");
    std::fs::write(cwd.join("existing.txt"), "before\n").unwrap();
    std::fs::write(cwd.join("shell.txt"), "shell\n").unwrap();
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(false),
    );
    recorder.start(1).await;
    recorder.capture(&cwd.join("existing.txt")).await;
    std::fs::write(cwd.join("existing.txt"), "after\nmore\n").unwrap();
    std::fs::write(cwd.join("shell.txt"), "shell\nedited\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { .. }).then_some(index as u64)
        })
        .expect("workspace/changes");
    let summary = recorder.summary(seq).await.expect("summary");
    assert_eq!(summary.files.len(), 1);
    assert_eq!(summary.files[0].path, "existing.txt");
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn git_snapshot_serves_text_binary_and_created_file_comparisons() {
    let cwd = scratch("compare");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "l1\nl2\nl3\n").unwrap();
    std::fs::write(cwd.join("b.txt"), "x\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    std::fs::write(cwd.join("a.txt"), "l1\nl2 model\nl3\n").unwrap();
    std::fs::write(cwd.join("new.txt"), "n1\n").unwrap();
    std::fs::write(cwd.join("bin.dat"), [0_u8, 1, 2, 255]).unwrap();
    std::fs::remove_file(cwd.join("b.txt")).unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { turn: 1 }).then_some(index as u64)
        })
        .expect("workspace/changes");
    let summary = recorder.summary(seq).await.expect("summary");
    let paths: Vec<_> = summary
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert!(paths.contains(&"a.txt"), "{paths:?}");
    assert!(paths.contains(&"new.txt"), "{paths:?}");
    assert!(paths.contains(&"bin.dat"), "{paths:?}");
    assert!(paths.contains(&"b.txt"), "{paths:?}");
    let index_of = |name: &str| {
        summary
            .files
            .iter()
            .position(|file| file.path == name)
            .unwrap()
    };
    match recorder.diff(seq, index_of("a.txt")).await.unwrap() {
        Some(girder_core::deliverables::workspace_changes::WorkspaceFileDiff::Text {
            hunks,
            before,
            after,
            coarse,
            ..
        }) => {
            assert!(before && after && !coarse);
            assert_eq!(hunks[0].lines, [" l1", "-l2", "+l2 model", " l3"]);
        }
        other => panic!("expected text diff, got {other:?}"),
    }
    match recorder.diff(seq, index_of("bin.dat")).await.unwrap() {
        Some(girder_core::deliverables::workspace_changes::WorkspaceFileDiff::Binary {
            path,
            ..
        }) => {
            assert_eq!(path, "bin.dat");
        }
        other => panic!("expected binary diff, got {other:?}"),
    }
    match recorder.diff(seq, index_of("new.txt")).await.unwrap() {
        Some(girder_core::deliverables::workspace_changes::WorkspaceFileDiff::Text {
            before,
            after,
            hunks,
            ..
        }) => {
            assert!(!before && after);
            assert_eq!(hunks[0].lines, ["+n1"]);
        }
        other => panic!("expected created text diff, got {other:?}"),
    }
    recorder.dispose().await;
    assert!(recorder.summary(seq).await.is_none());
    assert!(recorder.diff(seq, 0).await.unwrap().is_none());
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn without_git_compares_captured_file_tool_edits_and_ignores_shell_only_changes() {
    let cwd = scratch("plain-diff");
    std::fs::write(cwd.join("existing.txt"), "before\n").unwrap();
    std::fs::write(cwd.join("shell.txt"), "shell\n").unwrap();
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(false),
    );
    recorder.start(1).await;
    recorder.capture(&cwd.join("existing.txt")).await;
    std::fs::write(cwd.join("existing.txt"), "after\nmore\n").unwrap();
    std::fs::write(cwd.join("shell.txt"), "shell\nedited\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { .. }).then_some(index as u64)
        })
        .expect("workspace/changes");
    match recorder.diff(seq, 0).await.unwrap() {
        Some(girder_core::deliverables::workspace_changes::WorkspaceFileDiff::Text {
            hunks,
            ..
        }) => {
            assert_eq!(hunks[0].lines, ["-before", "+after", "+more"]);
        }
        other => panic!("expected captured diff, got {other:?}"),
    }
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn records_inside_the_turn_when_stopping_and_skips_turns_without_tool_results() {
    let cwd = scratch("stopping");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    recorder.stopping(1).await;
    assert!(
        !session
            .replay()
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(event, SessionEvent::WorkspaceChanges { .. }))
    );
    std::fs::write(cwd.join("one.txt"), "1\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(7).await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { turn: 1 }).then_some(index as u64)
        })
        .expect("in-turn announcement");
    assert_eq!(recorder.summary(seq).await.unwrap().total, 1);
    session
        .append(SessionEvent::TurnEnd {
            turn: 1,
            reason: girder_core::TurnEndReason::Completed,
        })
        .await
        .unwrap();
    recorder.end(1).await;
    let announcements = session
        .replay()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event, SessionEvent::WorkspaceChanges { .. }))
        .count();
    assert_eq!(announcements, 1);
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn oversized_capture_is_listed_without_line_counts() {
    let cwd = scratch("oversized");
    std::fs::write(cwd.join("grows.txt"), "small\n").unwrap();
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let mut environment = env(false);
    environment.config.max_file_bytes = 16;
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        environment,
    );
    recorder.start(1).await;
    recorder.capture(&cwd.join("grows.txt")).await;
    std::fs::write(cwd.join("grows.txt"), "x".repeat(17)).unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.unwrap();
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { .. }).then_some(index as u64)
        })
        .expect("workspace/changes");
    let summary = recorder.summary(seq).await.expect("summary");
    assert_eq!(summary.files[0].path, "grows.txt");
    assert_eq!(summary.files[0].oversized, Some(true));
    match recorder.diff(seq, 0).await.unwrap() {
        Some(girder_core::deliverables::workspace_changes::WorkspaceFileDiff::Oversized {
            path,
            ..
        }) => assert_eq!(path, "grows.txt"),
        other => panic!("expected oversized, got {other:?}"),
    }
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[test]
fn compare_text_matches_upstream_unified_hunks_and_timeout_degradation() {
    let before = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"].join("\n");
    let after = ["a", "b", "c", "D", "e", "f", "g", "h", "i", "j", "k"].join("\n");
    let result = compare_text(Some(&before), Some(&after), 100);
    assert!(!result.coarse);
    assert_eq!((result.added, result.deleted), (2, 1));
    assert_eq!(
        result.hunks[0].lines,
        [
            " a", " b", " c", "-d", "+D", " e", " f", " g", " h", " i", " j", "+k"
        ]
    );
    let far_before = format!("{before}\n{}end", "z\n".repeat(10));
    let far_after = format!("{after}\n{}END", "z\n".repeat(10));
    let far = compare_text(Some(&far_before), Some(&far_after), 100);
    let spans: Vec<_> = far
        .hunks
        .iter()
        .map(|hunk| {
            (
                hunk.old_start,
                hunk.old_lines,
                hunk.new_start,
                hunk.new_lines,
            )
        })
        .collect();
    assert_eq!(spans, [(1, 13, 1, 14), (18, 4, 19, 4)]);
    assert_eq!(compare_text(None, Some("x\ny\n"), 100).added, 2);
    assert_eq!(
        compare_text(Some("last"), Some("last\nadded"), 100).added,
        1
    );
    let coarse_before = (0..4000)
        .map(|i| format!("old {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let coarse_after = (0..4000)
        .map(|i| format!("new {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let coarse = compare_text(Some(&coarse_before), Some(&coarse_after), 1);
    assert!(coarse.coarse);
    assert_eq!((coarse.added, coarse.deleted), (4000, 4000));
}

async fn announced_seq(session: &MemorySession) -> u64 {
    session
        .replay()
        .await
        .unwrap()
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, event)| {
            matches!(event, SessionEvent::WorkspaceChanges { .. }).then_some(index as u64)
        })
        .expect("workspace/changes")
}

#[tokio::test]
async fn git_snapshot_excludes_the_users_prior_uncommitted_work() {
    let cwd = scratch("prior");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    std::fs::write(cwd.join("b.txt"), "b\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    std::fs::write(cwd.join("b.txt"), "user\n").unwrap();
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    std::fs::write(cwd.join("a.txt"), "model\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let seq = announced_seq(&session).await;
    let summary = recorder.summary(seq).await.expect("summary");
    let paths: Vec<_> = summary
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert!(paths.contains(&"a.txt"), "{paths:?}");
    assert!(!paths.contains(&"b.txt"), "{paths:?}");
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn ignored_file_tool_edits_are_listed_from_captures() {
    let cwd = scratch("ignored");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join(".gitignore"), ".env*\n").unwrap();
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    recorder.capture(&cwd.join(".env")).await;
    std::fs::write(cwd.join(".env"), "A=1\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let seq = announced_seq(&session).await;
    let summary = recorder.summary(seq).await.expect("summary");
    assert!(
        summary.files.iter().any(|file| file.path == ".env"),
        "{:?}",
        summary.files
    );
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn nested_gitlink_edits_stay_out_of_the_parent_summary() {
    let cwd = scratch("gitlink");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("top.txt"), "top\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let sub = cwd.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    git(&sub, &["init", "-q", "-b", "main"]);
    std::fs::write(sub.join("inner.txt"), "inner\n").unwrap();
    git(&sub, &["add", "-A"]);
    git(
        &sub,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "inner",
        ],
    );
    git(&cwd, &["add", "sub"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "gitlink",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        env(true),
    );
    recorder.start(1).await;
    recorder.capture(&sub.join("inner.txt")).await;
    std::fs::write(sub.join("inner.txt"), "inner\nedited\n").unwrap();
    recorder.capture(&cwd.join("top.txt")).await;
    std::fs::write(cwd.join("top.txt"), "top\nedited\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let seq = announced_seq(&session).await;
    let summary = recorder.summary(seq).await.expect("summary");
    let paths: Vec<_> = summary
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(paths, ["top.txt"]);
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn git_snapshot_failure_skips_the_turn_instead_of_falling_back_to_captures() {
    let cwd = scratch("git-fail");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let mut environment = env(true);
    environment.git = Some(GitRunner::new(
        "/no/such/girder-git",
        GitLimits {
            timeout_ms: 1_000,
            output_max_bytes: 1024,
        },
    ));
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        environment,
    );
    recorder.start(1).await;
    recorder.capture(&cwd.join("a.txt")).await;
    std::fs::write(cwd.join("a.txt"), "model\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    assert!(
        !session
            .replay()
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(event, SessionEvent::WorkspaceChanges { .. }))
    );
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&cwd);
}

#[tokio::test]
async fn nested_working_directory_displays_parent_paths_and_caps_the_file_list() {
    let root = scratch("display");
    git(&root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("a.txt"), "l1\nl2\nl3\n").unwrap();
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let cwd = root.join("pkg");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    let mut environment = env(true);
    environment.config.max_files = 2;
    let recorder = TurnRecorder::new(
        Arc::clone(&session) as Arc<dyn Session>,
        cwd.to_string_lossy().into_owned(),
        environment,
    );
    recorder.start(1).await;
    std::fs::write(root.join("a.txt"), "changed\n").unwrap();
    std::fs::write(cwd.join("inner.txt"), "inner\n").unwrap();
    std::fs::write(cwd.join("other.txt"), "other\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let seq = announced_seq(&session).await;
    let summary = recorder.summary(seq).await.expect("summary");
    assert_eq!(summary.total, 3);
    assert_eq!(summary.files.len(), 2);
    assert_eq!(summary.files[0].display, "../a.txt");
    assert_eq!(summary.files[1].display, "inner.txt");
    assert!(recorder.diff(seq, 2).await.unwrap().is_none());
    recorder.dispose().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn subagent_sessions_are_not_summarized() {
    let cwd = scratch("subagent");
    git(&cwd, &["init", "-q", "-b", "main"]);
    std::fs::write(cwd.join("a.txt"), "a\n").unwrap();
    git(&cwd, &["add", "-A"]);
    git(
        &cwd,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let session = session().await;
    session
        .append(SessionEvent::TurnStart { turn: 1 })
        .await
        .unwrap();
    girder_core::deliverables::register_live_session(
        "child-session",
        girder_core::deliverables::LiveSession {
            session: Arc::clone(&session) as Arc<dyn Session>,
            cwd: Some(cwd.to_string_lossy().into_owned()),
            origin: Some("subagent".to_owned()),
            delegation_depth: 1,
        },
    );
    let bus = girder_core::EventBus::new();
    girder_core::deliverables::on_turn_start(
        &bus,
        "child-session",
        Arc::clone(&session) as Arc<dyn Session>,
        1,
    )
    .await;
    std::fs::write(cwd.join("a.txt"), "model\n").unwrap();
    session
        .append(SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").unwrap(),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .unwrap();
    girder_core::deliverables::on_tool_result("child-session").await;
    girder_core::deliverables::on_turn_end("child-session", 1).await;
    assert!(
        !session
            .replay()
            .await
            .unwrap()
            .iter()
            .any(|event| matches!(event, SessionEvent::WorkspaceChanges { .. }))
    );
    girder_core::deliverables::forget_live_session("child-session");
    let _ = std::fs::remove_dir_all(&cwd);
}
