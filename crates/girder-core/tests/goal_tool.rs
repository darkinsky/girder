//! Tests for `get_goal`, `create_goal`, and `update_goal` aligned with upstream `tool-goal`.

use std::sync::{Arc, Mutex};

use girder_core::{
    GoalState, ToolResult, ToolRunContext, ToolValue, create_goal_tool, get_goal_tool,
    update_goal_tool,
};

fn state() -> Arc<Mutex<GoalState>> {
    Arc::new(Mutex::new(GoalState::new()))
}

fn json_of(result: &ToolResult) -> serde_json::Value {
    match &result.value {
        Some(ToolValue::Json(v)) => v.clone(),
        other => panic!("expected Json ToolValue, got {other:?}"),
    }
}

async fn get(state: &Arc<Mutex<GoalState>>) -> ToolResult {
    let tool = get_goal_tool(Arc::clone(state));
    (tool.execute)(serde_json::json!({}), ToolRunContext::default())
        .await
        .expect("get_goal")
}

async fn create(state: &Arc<Mutex<GoalState>>, args: serde_json::Value) -> ToolResult {
    let tool = create_goal_tool(Arc::clone(state));
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("create_goal")
}

async fn update(state: &Arc<Mutex<GoalState>>, args: serde_json::Value) -> ToolResult {
    let tool = update_goal_tool(Arc::clone(state));
    (tool.execute)(args, ToolRunContext::default())
        .await
        .expect("update_goal")
}

#[tokio::test]
async fn get_goal_without_goal_returns_null() {
    let state = state();
    let res = get(&state).await;
    assert!(!res.is_error);
    assert_eq!(json_of(&res), serde_json::json!({ "goal": null }));
}

#[tokio::test]
async fn create_edit_block_resume_and_complete_goal_with_cas() {
    let state = state();

    let created = create(
        &state,
        serde_json::json!({ "objective": "ship the feature", "max_goal_rounds": 4 }),
    )
    .await;
    assert!(!created.is_error);
    let val = json_of(&created);
    let id = val["goal"]["id"].as_str().unwrap().to_owned();
    assert_eq!(val["goal"]["revision"], 1);
    assert_eq!(val["goal"]["objective"], "ship the feature");
    assert_eq!(val["goal"]["maxGoalRounds"], 4);
    assert_eq!(val["goal"]["phase"], "active");
    assert_eq!(val["activation"], "armed");

    // Stale revision fails CAS.
    let stale = update(
        &state,
        serde_json::json!({ "goal_id": id, "revision": 99, "action": "complete" }),
    )
    .await;
    assert!(stale.is_error);

    // Edit objective and cap.
    let edited = update(
        &state,
        serde_json::json!({
            "goal_id": id,
            "revision": 1,
            "action": "edit",
            "objective": "ship v2",
            "max_goal_rounds": 6
        }),
    )
    .await;
    assert!(!edited.is_error);
    let val = json_of(&edited);
    assert_eq!(val["goal"]["revision"], 2);
    assert_eq!(val["goal"]["objective"], "ship v2");
    assert_eq!(val["goal"]["maxGoalRounds"], 6);

    // Block with model-reported reason.
    let blocked = update(
        &state,
        serde_json::json!({
            "goal_id": id,
            "revision": 2,
            "action": "blocked",
            "blocked_reason": "waiting on review"
        }),
    )
    .await;
    assert!(!blocked.is_error);
    let val = json_of(&blocked);
    assert_eq!(val["goal"]["revision"], 3);
    assert_eq!(val["goal"]["phase"], "blocked");
    assert_eq!(val["goal"]["blockedReason"]["code"], "model-reported");
    assert_eq!(val["goal"]["blockedReason"]["message"], "waiting on review");

    // Model may resume a blocked goal.
    let resumed = update(
        &state,
        serde_json::json!({ "goal_id": id, "revision": 3, "action": "resume" }),
    )
    .await;
    assert!(!resumed.is_error);
    assert_eq!(json_of(&resumed)["goal"]["phase"], "active");
    assert_eq!(json_of(&resumed)["goal"]["revision"], 4);

    // Complete.
    let completed = update(
        &state,
        serde_json::json!({ "goal_id": id, "revision": 4, "action": "complete" }),
    )
    .await;
    assert!(!completed.is_error);
    assert_eq!(json_of(&completed)["goal"]["phase"], "complete");
    assert_eq!(json_of(&completed)["activation"], "disarmed");
}

#[tokio::test]
async fn model_cannot_resume_a_paused_goal() {
    let state = state();
    let created = create(&state, serde_json::json!({ "objective": "pause me" })).await;
    let id = json_of(&created)["goal"]["id"].as_str().unwrap().to_owned();

    let paused = update(
        &state,
        serde_json::json!({ "goal_id": id, "revision": 1, "action": "pause" }),
    )
    .await;
    assert!(!paused.is_error);
    assert_eq!(json_of(&paused)["goal"]["phase"], "paused");

    let refused = update(
        &state,
        serde_json::json!({ "goal_id": id, "revision": 2, "action": "resume" }),
    )
    .await;
    assert!(refused.is_error);
}

#[tokio::test]
async fn create_requires_non_empty_objective_and_refuses_duplicate_open_goal() {
    let state = state();
    assert!(create(&state, serde_json::json!({})).await.is_error);
    assert!(
        !create(&state, serde_json::json!({ "objective": "one" }))
            .await
            .is_error
    );
    assert!(
        create(&state, serde_json::json!({ "objective": "two" }))
            .await
            .is_error
    );
}
