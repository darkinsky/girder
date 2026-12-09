//! Tests for the background job tools (`job_list`, `job_output`, `job_kill`) and their integration
//! with `bash` (`run_in_background: true`).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use girder_core::{
    JobRegistry, JobStatus, PathPolicy, PermissionCatalogue, PermissionState, ToolDefinition,
    ToolResult, ToolRunContext, ToolValue, bash_tool_with_jobs, job_kill_tool, job_list_tool,
    job_output_tool,
};
use tokio_util::sync::CancellationToken;

fn scratch(name: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("girder-jt-{name}-{}-{unique}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    dir
}

struct Tools {
    registry: Arc<JobRegistry>,
    bash: ToolDefinition,
    list: ToolDefinition,
    output: ToolDefinition,
    kill: ToolDefinition,
}

impl Tools {
    fn new() -> Self {
        Self::with_ring(64 * 1024)
    }

    fn with_ring(ring_bytes: u64) -> Self {
        let registry = Arc::new(JobRegistry::new(ring_bytes));
        Self {
            bash: bash_tool_with_jobs(PathPolicy::default(), Some(Arc::clone(&registry))),
            list: job_list_tool(Arc::clone(&registry)),
            output: job_output_tool(Arc::clone(&registry)),
            kill: job_kill_tool(Arc::clone(&registry)),
            registry,
        }
    }

    async fn start_bg(&self, command: &str, ctx: ToolRunContext) -> ToolResult {
        (self.bash.execute)(
            serde_json::json!({
                "description": format!("run {command}"),
                "command": command,
                "run_in_background": true,
            }),
            ctx,
        )
        .await
        .expect("bash executed")
    }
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
        Some(ToolValue::Json(value)) => value.clone(),
        other => panic!("expected Json ToolValue, got {other:?}"),
    }
}

fn started_id(tools: &Tools, result: &ToolResult) -> String {
    let val = json_of(result);
    assert_eq!(val["kind"], "background");
    let id = val["jobId"].as_str().expect("jobId string").to_owned();
    assert!(tools.registry.get(&id).is_ok(), "job registered: {id}");
    id
}

async fn wait_settled(registry: &JobRegistry, id: &str) -> girder_core::Job {
    for _ in 0..200 {
        let job = registry.get(id).expect("registered");
        if job.is_settled() {
            return job;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job `{id}` did not settle");
}

#[tokio::test]
async fn bash_run_in_background_registers_a_job_and_runs_in_workspace() {
    let dir = scratch("cwd");
    std::fs::write(dir.join("marker.txt"), "in-the-workspace\n").expect("written");
    let tools = Tools::new();

    let result = tools
        .start_bg(
            "cat marker.txt",
            ToolRunContext::default().in_workspace(dir.clone()),
        )
        .await;
    assert!(!result.is_error, "{}", text_of(&result));
    let id = started_id(&tools, &result);
    assert!(text_of(&result).contains(&id));

    let job = wait_settled(&tools.registry, &id).await;
    assert_eq!(job.status, JobStatus::Completed);
    assert!(job.output.text().contains("in-the-workspace"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn read_only_session_cannot_start_background_bash_job() {
    let catalogue = PermissionCatalogue::builtin();
    let mut state = PermissionState::default();
    state.apply(&catalogue, "read-only").expect("applied");
    let ctx = ToolRunContext::default().with_permissions(Arc::new(state));

    let tools = Tools::new();
    let result = tools.start_bg("sleep 5", ctx).await;
    assert!(result.is_error);
    assert!(tools.registry.ids().is_empty());
}

#[tokio::test]
async fn job_list_returns_empty_marker_and_snapshots() {
    let tools = Tools::new();
    let empty = (tools.list.execute)(serde_json::json!({}), ToolRunContext::default())
        .await
        .expect("listed");
    assert!(!empty.is_error);
    assert_eq!(text_of(&empty), "(no background jobs)");
    assert_eq!(json_of(&empty), serde_json::json!([]));

    let started = tools
        .start_bg("echo listed", ToolRunContext::default())
        .await;
    let id = started_id(&tools, &started);
    let _ = wait_settled(&tools.registry, &id).await;

    let listed = (tools.list.execute)(serde_json::json!({}), ToolRunContext::default())
        .await
        .expect("listed");
    assert!(!listed.is_error);
    assert!(text_of(&listed).contains(&id));
    let snapshots = json_of(&listed);
    let arr = snapshots.as_array().expect("array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["id"], id);
    assert_eq!(arr[0]["status"], "completed");
}

#[tokio::test]
async fn job_output_waits_and_consumes_incrementally() {
    let dir = scratch("delta");
    let tools = Tools::new();
    let started = tools
        .start_bg(
            "echo first; while [ ! -f release ]; do sleep 0.05; done; echo second",
            ToolRunContext::default().in_workspace(dir.clone()),
        )
        .await;
    let id = started_id(&tools, &started);

    let mut first_text = String::new();
    for _ in 0..80 {
        let output = (tools.output.execute)(
            serde_json::json!({ "job_id": id }),
            ToolRunContext::default(),
        )
        .await
        .expect("read");
        assert!(!output.is_error);
        let val = json_of(&output);
        if let Some(chunk) = val["text"].as_str() {
            first_text.push_str(chunk);
        }
        if first_text.contains("first") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(first_text.contains("first"), "{first_text}");
    assert!(!first_text.contains("second"), "{first_text}");

    std::fs::write(dir.join("release"), "go\n").expect("released");

    let second = (tools.output.execute)(
        serde_json::json!({ "job_id": id, "wait": true, "timeout_ms": 5000 }),
        ToolRunContext::default(),
    )
    .await
    .expect("read");
    assert!(!second.is_error, "{}", text_of(&second));
    let val = json_of(&second);
    let delta = val["text"].as_str().unwrap_or_default();
    assert!(delta.contains("second"), "{delta}");
    assert!(
        !delta.contains("first"),
        "consuming cursor must not repeat output: {delta}"
    );
    assert_eq!(val["job"]["status"], "completed");

    // Subsequent read after settlement returns empty unread output.
    let third = (tools.output.execute)(
        serde_json::json!({ "job_id": id }),
        ToolRunContext::default(),
    )
    .await
    .expect("read");
    assert!(!third.is_error);
    assert_eq!(json_of(&third)["text"], "");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn job_output_cancelled_wait_returns_promptly() {
    let tools = Tools::new();
    let started = tools.start_bg("sleep 30", ToolRunContext::default()).await;
    let id = started_id(&tools, &started);

    let cancel = CancellationToken::new();
    let ctx = ToolRunContext {
        cancel: cancel.clone(),
        ..Default::default()
    };
    let call = (tools.output.execute)(
        serde_json::json!({ "job_id": id, "wait": true, "timeout_ms": 20_000 }),
        ctx,
    );
    tokio::pin!(call);

    tokio::select! {
        res = &mut call => panic!("wait returned early: {:?}", res),
        () = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    cancel.cancel();

    let result = tokio::time::timeout(Duration::from_secs(5), call)
        .await
        .expect("wait honoured cancel")
        .expect("read");
    assert!(!result.is_error);
    assert!(tools.registry.get(&id).expect("exists").status.is_live());

    tools.registry.request_stop(&id).expect("stopping");
    let _ = wait_settled(&tools.registry, &id).await;
}

#[tokio::test]
async fn job_output_and_kill_validate_job_id() {
    let tools = Tools::new();

    for tool in [&tools.output, &tools.kill] {
        let missing = (tool.execute)(serde_json::json!({}), ToolRunContext::default())
            .await
            .expect("answered");
        assert!(missing.is_error);
        assert!(text_of(&missing).contains("job_id"));

        let unknown = (tool.execute)(
            serde_json::json!({ "job_id": "no-such-job" }),
            ToolRunContext::default(),
        )
        .await
        .expect("answered");
        assert!(unknown.is_error);
        assert!(text_of(&unknown).contains("no-such-job"));
    }
}

#[tokio::test]
async fn job_kill_stops_running_job_and_is_idempotent_on_settled_job() {
    let tools = Tools::new();
    let started = tools.start_bg("sleep 30", ToolRunContext::default()).await;
    let id = started_id(&tools, &started);

    let killed = (tools.kill.execute)(
        serde_json::json!({ "job_id": id, "reason": "no longer needed" }),
        ToolRunContext::default(),
    )
    .await
    .expect("killed");
    assert!(!killed.is_error, "{}", text_of(&killed));
    assert_eq!(json_of(&killed)["outcome"], "cancellation-requested");

    let job = wait_settled(&tools.registry, &id).await;
    assert_eq!(job.status, JobStatus::Killed);

    let again = (tools.kill.execute)(
        serde_json::json!({ "job_id": id }),
        ToolRunContext::default(),
    )
    .await
    .expect("answered");
    assert!(!again.is_error, "{}", text_of(&again));
    assert_eq!(json_of(&again)["outcome"], "already-finished");
}

#[test]
fn job_tool_schemas_match_upstream_contract() {
    let tools = Tools::new();

    assert_eq!(tools.list.name, "job_list");
    assert_eq!(tools.list.parameters["properties"], serde_json::json!({}));

    assert_eq!(tools.output.name, "job_output");
    assert_eq!(
        tools.output.parameters["required"],
        serde_json::json!(["job_id"])
    );
    assert_eq!(
        tools.output.parameters["properties"]["wait"]["type"],
        "boolean"
    );
    assert_eq!(
        tools.output.parameters["properties"]["timeout_ms"]["type"],
        "number"
    );

    assert_eq!(tools.kill.name, "job_kill");
    assert_eq!(
        tools.kill.parameters["required"],
        serde_json::json!(["job_id"])
    );
    assert_eq!(
        tools.kill.parameters["properties"]["reason"]["type"],
        "string"
    );

    for tool in [&tools.list, &tools.output, &tools.kill] {
        assert_eq!(tool.parameters["type"], "object");
        assert!(!tool.description.is_empty());
    }
}
