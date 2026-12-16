//! Tools that must report a missing backend instead of inventing one.

use std::sync::Arc;

use girder_core::{ToolRegistry, ToolResult, ToolRunContext};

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

#[tokio::test]
async fn missing_backends_are_named() {
    let tools = ToolRegistry::new();
    girder_core::boot::stable_tools::register_load_workspace_dependencies_tool(&tools);
    girder_core::boot::stable_tools::register_cordis_inspect_tool(&tools);
    let entries = Arc::new(girder_core::boot::plugin_entries::Registry::new());
    girder_core::boot::stable_tools::register_plugin_manager_tool(&tools, Arc::clone(&entries));
    let market = Arc::new(girder_core::boot::plugin_market_rpc::MarketCatalog::new());
    girder_core::boot::stable_tools::register_plugin_market_tool(
        &tools,
        market,
        Arc::clone(&entries),
    );
    girder_core::register_pwsh_tool(&tools);

    let runtime = tools
        .get("load_workspace_dependencies")
        .expect("tool")
        .execute
        .clone();
    let refused = runtime(serde_json::json!({}), ToolRunContext::default())
        .await
        .expect("call");
    assert!(text_of(&refused).contains("code=no_workspace_runtime"));

    let cordis = tools.get("cordis_inspect").expect("tool").execute.clone();
    let refused = cordis(serde_json::json!({}), ToolRunContext::default())
        .await
        .expect("call");
    assert!(text_of(&refused).contains("code=no_cordis_host"));

    let manager = tools.get("plugin_manager").expect("tool").execute.clone();
    let listed = manager(
        serde_json::json!({"action": "list_bundles"}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(!listed.is_error);
    let install = manager(
        serde_json::json!({"action": "install_bundle", "target": "pkg"}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(text_of(&install).contains("code=registry_fetch"));

    let indexes = tools.get("plugin_market").expect("tool").execute.clone();
    let listed = indexes(
        serde_json::json!({"action": "list_indexes"}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(!listed.is_error, "{}", text_of(&listed));

    if !girder_core::has_program("pwsh") {
        let pwsh = tools.get("pwsh").expect("tool").execute.clone();
        let refused = pwsh(
            serde_json::json!({"command": "Get-Location", "description": "Show location"}),
            ToolRunContext::default(),
        )
        .await
        .expect("call");
        assert!(text_of(&refused).contains("code=no_pwsh"));
    }
}
