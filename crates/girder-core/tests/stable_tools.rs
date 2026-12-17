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
    entries.set_pnpm_command("/girder-no-such-pnpm");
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
    assert!(text_of(&install).contains("code=pnpm-missing"));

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

fn json_of(result: &ToolResult) -> serde_json::Value {
    serde_json::from_str(&text_of(result)).expect("json")
}

#[tokio::test]
async fn plugin_manager_pages_and_refuses_a_build_approval() {
    let tools = ToolRegistry::new();
    let entries = Arc::new(girder_core::boot::plugin_entries::Registry::new());
    entries.set_pnpm_command("/girder-no-such-pnpm");
    girder_core::boot::stable_tools::register_plugin_manager_tool(&tools, entries);
    let manager = tools.get("plugin_manager").expect("tool").execute.clone();
    let listed = manager(
        serde_json::json!({"action": "list_plugins", "limit": 25}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    let page = json_of(&listed);
    assert!(page.get("entries").is_some(), "{page}");
    assert!(page.get("total").is_some(), "{page}");
    assert!(page.get("nextOffset").is_some(), "{page}");
    assert!(page.get("plugins").is_none(), "{page}");

    let refused = manager(
        serde_json::json!({"action": "list_bundles", "limit": 0}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(
        text_of(&refused).contains("limit must be an integer from 1 to 100"),
        "{}",
        text_of(&refused)
    );

    let bundle = manager(
        serde_json::json!({"action": "set_bundle", "target": "missing", "enabled": false}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    let body = json_of(&bundle);
    assert_eq!(body["error"]["code"], "not-bundle");
    assert!(body["nextStep"].is_string(), "{body}");

    let builds = manager(
        serde_json::json!({
            "action": "install_bundle",
            "target": "pkg",
            "approvedBuilds": ["pkg"],
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    let body = json_of(&builds);
    assert_eq!(body["error"]["code"], "stale-approval", "{body}");
    assert!(
        body["nextStep"]
            .as_str()
            .unwrap_or("")
            .contains("approvedBuilds"),
        "{body}"
    );

    let exemption = manager(
        serde_json::json!({
            "action": "set_version_exemption",
            "target": "pkg@1.0.0",
            "runtimeVersion": "9.9.9",
            "enabled": true,
            "acceptRisk": true,
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    let body = json_of(&exemption);
    assert_eq!(body["changed"], false);
    assert_eq!(body["application"], "failed");
}

#[tokio::test]
async fn plugin_market_lists_a_default_version_and_names_a_missing_index() {
    let tools = ToolRegistry::new();
    let entries = Arc::new(girder_core::boot::plugin_entries::Registry::new());
    let market = Arc::new(girder_core::boot::plugin_market_rpc::MarketCatalog::new());
    market.set_indices(&[(
        "https://market.example/i.json".to_owned(),
        serde_json::json!({
            "format": 1,
            "title": { "en": "Example Market" },
            "metadata": { "categories": {}, "labels": {}, "sortKeys": {} },
            "plugins": [{
                "name": "demo-plugin",
                "title": "Demo",
                "metadata": { "keywords": [], "labels": [], "sortKeys": {} },
                "versions": [{
                    "version": "1.2.3",
                    "publishTimestamp": 0,
                    "source": { "type": "npm" },
                }],
            }],
        }),
    )]);
    girder_core::boot::stable_tools::register_plugin_market_tool(&tools, market, entries);
    let market = tools.get("plugin_market").expect("tool").execute.clone();
    let missing = market(
        serde_json::json!({"action": "list_plugins", "target": "https://missing.example/i.json"}),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(
        text_of(&missing).contains("PLUGIN_MARKET_INDEX_NOT_FOUND"),
        "{}",
        text_of(&missing)
    );
    let listed = market(
        serde_json::json!({
            "action": "list_plugins",
            "target": "https://market.example/i.json",
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    let page = json_of(&listed);
    assert_eq!(page["index"], "Example Market");
    assert_eq!(page["entries"][0]["name"], "demo-plugin");
    assert_eq!(page["entries"][0]["defaultVersion"]["version"], "1.2.3");
    assert_eq!(
        page["entries"][0]["defaultVersion"]["published"],
        "1970-01-01T00:00:00.000Z"
    );
    assert_eq!(
        page["entries"][0]["defaultVersion"]["install"]["target"],
        "demo-plugin@1.2.3"
    );
    let versions = market(
        serde_json::json!({
            "action": "list_versions",
            "target": "https://market.example/i.json",
            "name": "other",
        }),
        ToolRunContext::default(),
    )
    .await
    .expect("call");
    assert!(
        text_of(&versions).contains("PLUGIN_MARKET_PLUGIN_NOT_FOUND"),
        "{}",
        text_of(&versions)
    );
}
