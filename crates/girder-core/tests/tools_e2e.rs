//! End-to-end tests of tool dispatch approval rules.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "tests assert by panicking; a failed unwrap is a failed test"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use girder_core::{
    AgentId, ApprovalAction, ApprovalRule, ApprovalRules, BoxFut, ChunkStream, ContentBlock,
    EventBus, LlmError, LlmProvider, LlmRequest, LoopContext, MemorySession, Session, ToolCallId,
    ToolExecution, ToolRegistry, ToolRegistryView, ToolResult,
};
use tokio_util::sync::CancellationToken;

fn scratch(name: &str) -> PathBuf {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-tools-e2e-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn execution(name: &str, arguments: &str) -> ToolExecution {
    ToolExecution {
        call_id: ToolCallId::new("call-1").expect("literal tool call id"),
        agent_id: AgentId::new("agent-1").expect("literal agent id"),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

async fn dispatch_call(context: &LoopContext, name: &str, arguments: &str) -> ToolResult {
    girder_core::dispatch(
        context,
        execution(name, arguments),
        CancellationToken::new(),
    )
    .await
    .expect("tool dispatch returns a model-facing ToolResult")
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

struct UnusedProvider;

impl LlmProvider for UnusedProvider {
    fn stream(
        &self,
        _request: LlmRequest,
        _cancel: CancellationToken,
    ) -> BoxFut<Result<ChunkStream, LlmError>> {
        Box::pin(async { unimplemented!("unused in dispatch test") })
    }
}

fn context(tools: &Arc<ToolRegistry>) -> LoopContext {
    let session: Arc<dyn Session> = Arc::new(MemorySession::new());
    LoopContext::new(
        Arc::new(UnusedProvider),
        Arc::clone(tools) as Arc<dyn ToolRegistryView>,
        session,
        Arc::new(EventBus::new()),
        "test-model",
        AgentId::new("agent-1").expect("literal agent id"),
    )
}

#[tokio::test]
async fn an_ask_rule_without_an_approver_refuses_and_leaves_no_side_effect() {
    let workspace = scratch("approval");
    let tools = Arc::new(ToolRegistry::new());
    tools.register(girder_core::write_tool(workspace.clone()));

    let mut rules = ApprovalRules::new();
    rules.add(ApprovalRule {
        tool: "write".to_owned(),
        contains: Vec::new(),
        action: ApprovalAction::Ask,
        reason: "writes to the workspace need a person".to_owned(),
    });

    let context = context(&tools).with_approval_rules(rules);
    let target = workspace.join("must-not-exist.txt");
    let arguments = serde_json::json!({
        "file_path": target.display().to_string(),
        "content": "this must never be written",
    })
    .to_string();
    let result = dispatch_call(&context, "write", &arguments).await;

    assert!(
        result.is_error,
        "an unresolved `Ask` is a refusal: {result:?}"
    );
    let text = text_of(&result);
    assert!(
        text.contains("needs approval but no approver is configured"),
        "the refusal must say why nobody could answer: {text}"
    );
    assert!(
        text.contains("writes to the workspace need a person") && text.contains("rule 0"),
        "the refusal must name the rule that asked, otherwise a user cannot find it: {text}"
    );
    assert!(
        !target.exists(),
        "a refused write must leave no file behind: {}",
        target.display()
    );
}
