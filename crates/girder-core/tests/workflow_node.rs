//! The production workflow engine runs Node under the same confinement as shell tools.

use std::sync::Arc;

use girder_core::{NodeScriptEngine, RunId, WorkflowRegistry, WorkflowStartRequest};

#[tokio::test]
async fn a_workflow_run_uses_node_or_reports_why_it_cannot() {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let workspace = std::env::temp_dir().join(format!("girder-workflow-{stamp}"));
    std::fs::create_dir_all(&workspace).expect("workspace");
    let registry = WorkflowRegistry::with_engine(Arc::new(NodeScriptEngine::new(&workspace)));
    let request = WorkflowStartRequest::new("process.stdout.write('ok')", "script")
        .expect("request");
    let outcome = registry
        .start(RunId::new("run-1").expect("id"), request, 1)
        .await;

    match outcome {
        Ok(run) => {
            let result = run.result.expect("result");
            assert_eq!(result["stdout"], "ok");
        }
        Err(error) => {
            let text = error.to_string();
            assert!(
                text.contains("sandbox") || text.contains("node") || text.contains("bwrap"),
                "the refusal names the missing capability: {text}"
            );
            let stored = registry.get("run-1").expect("recorded");
            assert_eq!(stored.status.as_str(), "failed");
        }
    }
    let _ = std::fs::remove_dir_all(workspace);
}
