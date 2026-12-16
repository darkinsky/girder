//! Tests for the file tools (`read`, `write`, `edit`, `apply_patch`) aligned with upstream
//! `deepseek-harness/packages/fs/tool-fs`.

use std::sync::Arc;

use girder_core::{
    ObservationSession, PathPolicy, ToolRunContext, ToolValue, bash_tool, edit_tool, patch_tool,
    read_tool, write_tool,
};

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("girder-ft-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    dir
}

fn context(observations: Option<Arc<ObservationSession>>) -> ToolRunContext {
    ToolRunContext {
        observations,
        ..Default::default()
    }
}

fn text_of(result: &girder_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            girder_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn json_of(result: &girder_core::ToolResult) -> serde_json::Value {
    match &result.value {
        Some(ToolValue::Json(v)) => v.clone(),
        other => panic!("expected Json ToolValue, got {other:?}"),
    }
}

// ---- read -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_read_numbers_its_lines_from_one_with_upstream_envelope() {
    let dir = scratch("read");
    std::fs::write(dir.join("a.txt"), "first\nsecond\n").expect("written");
    let tool = read_tool(dir.clone());

    let result = (tool.execute)(serde_json::json!({"file_path": "a.txt"}), context(None))
        .await
        .expect("read");

    assert!(!result.is_error);
    let text = text_of(&result);
    assert!(text.contains("<type>file</type>"), "{text}");
    assert!(text.contains("1: first"), "{text}");
    assert!(text.contains("2: second"), "{text}");
    let val = json_of(&result);
    assert_eq!(val["offset"], 1);
    assert_eq!(val["totalLines"], 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_range_returns_only_those_lines() {
    let dir = scratch("read-range");
    std::fs::write(dir.join("a.txt"), "a\nb\nc\nd\n").expect("written");
    let tool = read_tool(dir.clone());

    let result = (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "offset": 2, "limit": 2}),
        context(None),
    )
    .await
    .expect("read");

    let text = text_of(&result);
    assert!(text.contains("2: b"), "{text}");
    assert!(text.contains("3: c"), "{text}");
    assert!(!text.contains("4: d"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_resolves_a_relative_path_from_the_session_directory() {
    let dir = scratch("cwd");
    std::fs::create_dir(dir.join("sub")).expect("created");
    std::fs::write(dir.join("a.txt"), "root\n").expect("written");
    std::fs::write(dir.join("sub").join("a.txt"), "nested\n").expect("written");
    let tool = read_tool(dir.clone());
    let mut ctx = context(None);
    ctx.cwd = Some(dir.join("sub"));

    let result = (tool.execute)(serde_json::json!({"file_path": "a.txt"}), ctx)
        .await
        .expect("read");

    let text = text_of(&result);
    assert!(text.contains("nested"), "{text}");
    assert!(!text.contains("root"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_of_a_missing_file_is_a_result_not_an_error() {
    let dir = scratch("read-missing");
    let tool = read_tool(dir.clone());

    let result = (tool.execute)(serde_json::json!({"file_path": "nope.txt"}), context(None))
        .await
        .expect("a missing file is a result");

    assert!(result.is_error);
    let text = text_of(&result);
    assert!(
        text.contains("FS_NOT_FOUND")
            || text.contains("cannot read")
            || text.contains("No such file"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_records_an_observation() {
    let dir = scratch("read-observe");
    std::fs::write(dir.join("a.txt"), "content\n").expect("written");
    let observations = Arc::new(ObservationSession::new());
    let tool = read_tool(dir.clone());

    (tool.execute)(
        serde_json::json!({"file_path": "a.txt"}),
        context(Some(Arc::clone(&observations))),
    )
    .await
    .expect("read");

    assert!(observations.observed(&dir.join("a.txt")).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- write ------------------------------------------------------------------------------------

#[tokio::test]
async fn a_write_creates_the_file_including_empty_content() {
    let dir = scratch("write");
    let tool = write_tool(dir.clone());

    let result = (tool.execute)(
        serde_json::json!({"file_path": "new.txt", "content": "hello\n"}),
        context(None),
    )
    .await
    .expect("wrote");

    assert!(!result.is_error);
    assert_eq!(json_of(&result)["operation"], "create");
    assert_eq!(
        std::fs::read_to_string(dir.join("new.txt")).expect("read"),
        "hello\n"
    );

    let empty = (tool.execute)(
        serde_json::json!({"file_path": "empty.txt", "content": ""}),
        context(None),
    )
    .await
    .expect("wrote empty");
    assert!(!empty.is_error);
    assert_eq!(
        std::fs::read_to_string(dir.join("empty.txt")).expect("read"),
        ""
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_write_creates_missing_directories() {
    let dir = scratch("write-dirs");
    let tool = write_tool(dir.clone());

    (tool.execute)(
        serde_json::json!({"file_path": "a/b/c.txt", "content": "x"}),
        context(None),
    )
    .await
    .expect("wrote");

    assert!(dir.join("a/b/c.txt").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_write_is_recorded_as_the_new_expectation() {
    let dir = scratch("write-observe");
    let observations = Arc::new(ObservationSession::new());
    let tool = write_tool(dir.clone());
    let ctx = context(Some(Arc::clone(&observations)));

    (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "one"}),
        ctx.clone(),
    )
    .await
    .expect("first write");
    let second = (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "two"}),
        ctx,
    )
    .await
    .expect("second write");

    assert!(!second.is_error, "{}", text_of(&second));
    assert_eq!(json_of(&second)["operation"], "update");
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).expect("read"),
        "two"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_write_refuses_to_clobber_a_change_the_session_did_not_see() {
    let dir = scratch("write-conflict");
    std::fs::write(dir.join("a.txt"), "original").expect("written");
    let observations = Arc::new(ObservationSession::new());
    let tool = read_tool(dir.clone());
    let ctx = context(Some(Arc::clone(&observations)));

    (tool.execute)(serde_json::json!({"file_path": "a.txt"}), ctx.clone())
        .await
        .expect("read");

    std::fs::write(dir.join("a.txt"), "changed by someone else").expect("written");

    let write = write_tool(dir.clone());
    let result = (write.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "mine"}),
        ctx,
    )
    .await
    .expect("refused");

    assert!(result.is_error);
    assert!(
        text_of(&result).contains("refusing to write"),
        "{}",
        text_of(&result)
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).expect("read"),
        "changed by someone else",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- edit -------------------------------------------------------------------------------------

#[tokio::test]
async fn an_edit_replaces_one_occurrence_and_supports_replace_all() {
    let dir = scratch("edit");
    std::fs::write(dir.join("a.txt"), "one two three\n").expect("written");
    let tool = edit_tool(dir.clone());

    let result = (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "old_string": "two", "new_string": "TWO"}),
        context(None),
    )
    .await
    .expect("edited");

    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).expect("read"),
        "one TWO three\n"
    );

    std::fs::write(dir.join("b.txt"), "x y x\n").expect("written");
    let all = (tool.execute)(
        serde_json::json!({"file_path": "b.txt", "old_string": "x", "new_string": "Z", "replace_all": true}),
        context(None),
    )
    .await
    .expect("edited all");
    assert!(!all.is_error, "{}", text_of(&all));
    assert_eq!(
        std::fs::read_to_string(dir.join("b.txt")).expect("read"),
        "Z y Z\n"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_ambiguous_edit_is_refused_and_names_lines() {
    let dir = scratch("edit-ambiguous");
    std::fs::write(dir.join("a.txt"), "same\nother\nsame\nmore\nsame\n").expect("written");
    let tool = edit_tool(dir.clone());

    let result = (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "old_string": "same", "new_string": "different"}),
        context(None),
    )
    .await
    .expect("edit");

    assert!(result.is_error);
    let text = text_of(&result);
    assert!(text.contains('3'), "{text}");
    for line in ["1", "3", "5"] {
        assert!(text.contains(line), "line {line}: {text}");
    }
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).expect("read"),
        "same\nother\nsame\nmore\nsame\n",
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- apply_patch ------------------------------------------------------------------------------

#[tokio::test]
async fn a_patch_updates_adds_moves_and_deletes_files() {
    let dir = scratch("patch");
    std::fs::write(dir.join("a.txt"), "one\ntwo\n").expect("written");
    std::fs::write(dir.join("gone.txt"), "x\n").expect("written");
    std::fs::write(dir.join("old.txt"), "move me\n").expect("written");
    let tool = patch_tool(dir.clone());
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: a.txt\n@@\n one\n-two\n+TWO\n",
        "*** Add File: new.txt\n+hello\n",
        "*** Update File: old.txt\n*** Move to: moved.txt\n@@\n-move me\n+moved!\n",
        "*** Delete File: gone.txt\n",
        "*** End Patch\n"
    );

    let result = (tool.execute)(serde_json::json!({"input": patch}), context(None))
        .await
        .expect("applied");

    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "one\nTWO\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("new.txt")).unwrap(),
        "hello\n"
    );
    assert!(!dir.join("old.txt").exists(), "move source removed");
    assert_eq!(
        std::fs::read_to_string(dir.join("moved.txt")).unwrap(),
        "moved!\n"
    );
    assert!(!dir.join("gone.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_patch_that_does_not_apply_leaves_every_file_untouched() {
    let dir = scratch("patch-fail");
    std::fs::write(dir.join("a.txt"), "one\n").expect("written");
    std::fs::write(dir.join("b.txt"), "different\n").expect("written");
    let tool = patch_tool(dir.clone());
    let patch = concat!(
        "*** Begin Patch\n",
        "*** Update File: a.txt\n@@\n-one\n+ONE\n",
        "*** Update File: b.txt\n@@\n-absent\n+x\n",
        "*** End Patch\n"
    );

    let result = (tool.execute)(serde_json::json!({"input": patch}), context(None))
        .await
        .expect("refused");

    assert!(result.is_error);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "one\n");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_unparseable_patch_is_reported() {
    let dir = scratch("patch-bad");
    let tool = patch_tool(dir.clone());

    let result = (tool.execute)(serde_json::json!({"input": "not a patch"}), context(None))
        .await
        .expect("refused");

    assert!(result.is_error);
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- bash closes the observation bypass -------------------------------------------------------

fn bash_context(
    observations: Arc<ObservationSession>,
    workspace: &std::path::Path,
) -> ToolRunContext {
    ToolRunContext {
        observations: Some(observations),
        workspace: Some(workspace.to_path_buf()),
        ..Default::default()
    }
}

#[tokio::test]
async fn a_write_after_a_shell_command_is_not_checked_against_a_stale_read() {
    let dir = scratch("bash-bypass");
    std::fs::write(dir.join("a.txt"), "original").expect("written");
    let observations = Arc::new(ObservationSession::new());

    let read = read_tool(dir.clone());
    (read.execute)(
        serde_json::json!({"file_path": "a.txt"}),
        context(Some(Arc::clone(&observations))),
    )
    .await
    .expect("read");
    assert!(observations.observed(&dir.join("a.txt")).is_some());

    let bash = bash_tool(PathPolicy::new(&dir));
    let result = (bash.execute)(
        serde_json::json!({"description": "rewrite a.txt", "command": "echo rewritten-by-shell > a.txt"}),
        bash_context(Arc::clone(&observations), &dir),
    )
    .await
    .expect("ran");

    assert!(!result.is_error, "{:?}", result.content);
    assert!(observations.observed(&dir.join("a.txt")).is_none());

    let write = write_tool(dir.clone());
    let result = (write.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "mine"}),
        context(Some(Arc::clone(&observations))),
    )
    .await
    .expect("wrote");

    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "mine");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_after_a_shell_command_is_observed_again() {
    let dir = scratch("bash-reread");
    std::fs::write(dir.join("a.txt"), "one").expect("written");
    let observations = Arc::new(ObservationSession::new());

    let bash = bash_tool(PathPolicy::new(&dir));
    (bash.execute)(
        serde_json::json!({"description": "write two", "command": "echo two > a.txt"}),
        bash_context(Arc::clone(&observations), &dir),
    )
    .await
    .expect("ran");

    let read = read_tool(dir.clone());
    (read.execute)(
        serde_json::json!({"file_path": "a.txt"}),
        context(Some(Arc::clone(&observations))),
    )
    .await
    .expect("re-read");

    assert!(observations.observed(&dir.join("a.txt")).is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

// ---- atomicity & permissions ------------------------------------------------------------------

#[tokio::test]
async fn a_write_replaces_the_file_without_leaving_a_staging_file() {
    let dir = scratch("atomic");
    std::fs::write(dir.join("a.txt"), "old").expect("written");
    let tool = write_tool(dir.clone());

    (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "new content"}),
        context(None),
    )
    .await
    .expect("write");

    assert_eq!(
        std::fs::read_to_string(dir.join("a.txt")).unwrap(),
        "new content"
    );
    let leftovers: Vec<String> = std::fs::read_dir(&dir)
        .expect("listed")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.to_lowercase().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_read_only_session_refuses_a_write_inside_the_workspace() {
    let dir = scratch("readonly");
    let mut ctx = context(None);
    let mut state = girder_core::PermissionState::default();
    state.set_knobs(girder_core::Knobs::read_only());
    ctx.permissions = Some(Arc::new(state));
    let tool = write_tool(dir.clone());

    let result = (tool.execute)(
        serde_json::json!({"file_path": "a.txt", "content": "no"}),
        ctx,
    )
    .await
    .expect("write");

    assert!(result.is_error);
    assert!(
        text_of(&result).contains("read-only"),
        "{}",
        text_of(&result)
    );
    assert!(!dir.join("a.txt").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn an_approved_write_may_leave_the_workspace() {
    let dir = scratch("grant-home");
    let outside = scratch("grant-out");
    let mut ctx = context(None);
    ctx.outside_granted = true;
    let tool = write_tool(dir.clone());
    let path = outside.join("a.txt");

    let result = (tool.execute)(
        serde_json::json!({"file_path": path, "content": "out"}),
        ctx,
    )
    .await
    .expect("write");

    assert!(!result.is_error, "{}", text_of(&result));
    assert_eq!(std::fs::read_to_string(&path).expect("written"), "out");
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&outside);
}
