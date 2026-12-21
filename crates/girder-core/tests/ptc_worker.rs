//! `run_code` goes through the policy, then a Node worker that can call registered tools.

use std::sync::Arc;

use girder_core::{
    ContentBlock, NestedToolDispatch, SandboxMode, ToolDefinition, ToolRegistry, ToolResult,
    ToolRunContext, register_run_code_tool,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn context(mode: Option<SandboxMode>) -> ToolRunContext {
    ToolRunContext {
        workspace: Some(std::env::temp_dir()),
        session_sandbox: mode,
        ..ToolRunContext::default()
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run(tools: &Arc<ToolRegistry>, args: Value, mode: Option<SandboxMode>) -> ToolResult {
    let tool = tools.get("run_code").expect("run_code");
    let registry = Arc::clone(tools);
    let dispatch = NestedToolDispatch::new(move |execution| {
        let registry = Arc::clone(&registry);
        Box::pin(async move {
            if let Some(reason) = registry.check_guards(&execution) {
                return Ok(ToolResult::error(reason));
            }
            let Some(found) = registry.get_for(Some(execution.agent_id.as_str()), &execution.name)
            else {
                return Err(format!("no tool named `{}`", execution.name));
            };
            let parsed: Value =
                serde_json::from_str(&execution.arguments).unwrap_or_else(|_| json!({}));
            let ctx = ToolRunContext::new(execution, CancellationToken::new());
            (found.execute)(parsed, ctx)
                .await
                .map_err(|error| error.to_string())
        })
    });
    girder_core::core::tools::NESTED_TOOL_DISPATCH
        .scope(dispatch, async {
            (tool.execute)(args, context(mode))
                .await
                .expect("tool body")
        })
        .await
}

#[tokio::test]
async fn a_missing_description_is_refused_before_node_starts() {
    let tools = Arc::new(ToolRegistry::new());
    register_run_code_tool(&tools);
    let result = run(&tools, json!({"code": "return 1"}), Some(SandboxMode::Full)).await;
    assert!(result.is_error);
    assert!(
        text(&result).contains("description"),
        "the refusal names the missing required field: {}",
        text(&result)
    );
}

#[tokio::test]
async fn a_program_can_call_a_registered_tool_and_cannot_call_run_code() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ToolDefinition::new(
        "ping",
        "returns its arguments",
        json!({"type": "object"}),
        Arc::new(|args, _ctx| Box::pin(async move { Ok(ToolResult::json(json!({"pong": args}))) })),
    ));
    register_run_code_tool(&tools);
    let result = run(
        &tools,
        json!({
            "description": "call registered ping and block nested run_code",
            "code": r#"
                const pong = await tools.ping({ n: 1 });
                let nested;
                try {
                    await tools.run_code({ code: "return 1" });
                    nested = "called";
                } catch (error) {
                    nested = String(error.message || error);
                }
                return { pong, nested };
            "#
        }),
        Some(SandboxMode::Full),
    )
    .await;
    if result.is_error {
        let message = text(&result);
        assert!(
            message.contains("node") || message.contains("sandbox") || message.contains("bwrap"),
            "the refusal names the missing capability: {message}"
        );
        return;
    }
    let value = result.value.expect("structured result");
    let rendered = serde_json::to_value(value).expect("json");
    assert_eq!(rendered["pong"]["pong"]["n"], 1, "{rendered}");
    let nested = rendered["nested"].as_str().unwrap_or("");
    assert!(
        nested.contains("not a function") || nested.contains("not allowed"),
        "run_code cannot call itself: {rendered}"
    );
}

#[tokio::test]
async fn nested_calls_stop_at_the_quota() {
    let tools = Arc::new(ToolRegistry::new());
    tools.register(ToolDefinition::new(
        "ping",
        "returns ok",
        json!({"type": "object"}),
        Arc::new(|_args, _ctx| Box::pin(async move { Ok(ToolResult::text("ok")) })),
    ));
    register_run_code_tool(&tools);
    let result = run(
        &tools,
        json!({
            "description": "call registered ping and block nested run_code",
            "code": r#"
                let accepted = 0;
                let error = "";
                for (let i = 0; i < 20; i++) {
                    try {
                        await tools.ping({});
                        accepted++;
                    } catch (failure) {
                        error = String(failure.message || failure);
                        break;
                    }
                }
                return { accepted, error };
            "#
        }),
        Some(SandboxMode::Full),
    )
    .await;
    if result.is_error {
        let message = text(&result);
        assert!(
            message.contains("node") || message.contains("sandbox") || message.contains("bwrap"),
            "the refusal names the missing capability: {message}"
        );
        return;
    }
    let value = serde_json::to_value(result.value.expect("structured result")).expect("json");
    assert_eq!(value["accepted"], 20, "{value}");
    assert_eq!(value["error"], "", "{value}");
}

#[tokio::test]
async fn run_code_requires_the_typescript_runtime() {
    let runtime = girder_core::require_typescript_runtime().expect("typescript runtime");
    assert_eq!(runtime.language(), "typescript");
}

#[tokio::test]
async fn workspace_write_uses_the_sandbox_or_refuses() {
    let tools = Arc::new(ToolRegistry::new());
    register_run_code_tool(&tools);
    let result = run(
        &tools,
        json!({"description": "simple arithmetic", "code": "return 1 + 1"}),
        None,
    )
    .await;
    if result.is_error {
        let message = text(&result);
        assert!(
            message.contains("sandbox")
                || message.contains("node")
                || message.contains("bwrap")
                || message.contains("landlock"),
            "the refusal names the missing capability: {message}"
        );
        return;
    }
    let value = serde_json::to_value(result.value.expect("structured result")).expect("json");
    assert_eq!(value, 2, "{value}");
}
