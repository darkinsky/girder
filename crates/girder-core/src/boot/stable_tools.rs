//! Model tools whose production behavior is the capability this build actually has.
//!
//! Listing reads the same registries the Remote methods use. Installing a bundle, loading a bundled
//! language runtime, or inspecting a Cordis host returns the same refusal a client already sees,
//! because those backends are not mounted.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::boot::plugin_entries::Registry;
use crate::boot::plugin_market_rpc::MarketCatalog;
use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};

/// Registers `plugin_manager` against the profile registry `pluginManager.*` uses.
pub fn register_plugin_manager_tool(tools: &ToolRegistry, entries: Arc<Registry>) {
    let execute: ToolBody = Arc::new(move |args: Value, _ctx| {
        let entries = Arc::clone(&entries);
        Box::pin(async move { Ok(plugin_manager(&entries, &args)) })
    });
    tools.register(ToolDefinition::new(
        "plugin_manager",
        "List plugins in the current profile, enable or disable one, or install and remove a local bundle. A registry or git spec is refused because this installer copies a package directory and does not download.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_plugins", "list_bundles", "set_plugin", "install_bundle", "remove_bundle", "list_version_exemptions"]
                },
                "target": { "type": "string" },
                "enabled": { "type": "boolean" }
            }
        }),
        execute,
    ));
}

/// Registers `plugin_market` against the in-process index catalogue.
pub fn register_plugin_market_tool(
    tools: &ToolRegistry,
    market: Arc<MarketCatalog>,
    entries: Arc<Registry>,
) {
    let execute: ToolBody = Arc::new(move |args: Value, _ctx| {
        let market = Arc::clone(&market);
        let entries = Arc::clone(&entries);
        Box::pin(async move { Ok(plugin_market(&market, &entries, &args)) })
    });
    tools.register(ToolDefinition::new(
        "plugin_market",
        "List configured plugin market indexes and page the plugins in a loaded index. Installation state comes from the profile.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["list_indexes", "list_plugins", "list_versions"] },
                "target": { "type": "string" },
                "name": { "type": "string" }
            }
        }),
        execute,
    ));
}

/// Registers `load_workspace_dependencies`.
///
/// This build does not ship the bundled Python, Node, and pnpm payload, so the tool names that
/// absence instead of returning paths that do not exist.
pub fn register_load_workspace_dependencies_tool(tools: &ToolRegistry) {
    let execute: ToolBody = Arc::new(|_args: Value, _ctx| {
        Box::pin(async {
            Ok(ToolResult::error(
                "code=no_workspace_runtime; load_workspace_dependencies has no bundled Python, Node.js, or pnpm payload in this build",
            ))
        })
    });
    tools.register(ToolDefinition::new(
        "load_workspace_dependencies",
        "Return absolute paths to the bundled Python, Node.js, and pnpm runtimes. This build reports that the payload is not installed.",
        json!({ "type": "object", "additionalProperties": false, "properties": {} }),
        execute,
    ));
}

/// Registers `cordis_inspect`.
///
/// There is no Cordis host in this process, so discovery cannot return an empty provider list and
/// look like a runtime with nothing registered.
pub fn register_cordis_inspect_tool(tools: &ToolRegistry) {
    let execute: ToolBody = Arc::new(|_args: Value, _ctx| {
        Box::pin(async {
            Ok(ToolResult::error(
                "code=no_cordis_host; cordis_inspect needs a Cordis host and this build does not run one",
            ))
        })
    });
    tools.register(ToolDefinition::new(
        "cordis_inspect",
        "Inspect Cordis host and client providers. This build has no Cordis host.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "query": { "type": "object" }
            }
        }),
        execute,
    ));
}

fn plugin_manager(entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_plugins" => ToolResult::json(json!({ "plugins": entries.list() })),
        "list_bundles" => ToolResult::json(json!({ "bundles": entries.list_bundles() })),
        "list_version_exemptions" => ToolResult::json(entries.version_exemptions()),
        "set_plugin" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let Some(enabled) = args.get("enabled").and_then(Value::as_bool) else {
                return ToolResult::error("enabled is required");
            };
            ToolResult::json(entries.set_plugin_enabled(target, enabled))
        }
        "install_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            ToolResult::json(entries.install_bundle(target))
        }
        "remove_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            ToolResult::json(entries.remove_bundle(target))
        }
        _ => ToolResult::error(format!("unsupported plugin_manager action `{action}`")),
    }
}

fn plugin_market(market: &MarketCatalog, entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_indexes" => ToolResult::json(json!({ "indexes": market.summaries() })),
        "list_plugins" | "list_versions" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let Some(document) = market.document(target) else {
                return ToolResult::error(format!(
                    "code=no_market_index; no loaded plugin market index `{target}`"
                ));
            };
            let mut query = crate::boot::plugin_market::MarketQuery::default();
            query.text = args
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            query.limit = 20;
            let page = match crate::boot::plugin_market::SearchIndex::new(&document).select(&query)
            {
                Ok(page) => page,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            let bundles = entries.bundle_facts();
            let exemptions = entries.version_exemption_table();
            let plugins: Vec<Value> = page
                .positions
                .iter()
                .filter_map(|position| document.plugins.get(*position))
                .map(|plugin| {
                    let listing = crate::boot::market_compat::listing_of(
                        plugin,
                        &bundles,
                        &exemptions,
                        crate::boot::plugin_market_rpc::RUNTIME_VERSION,
                    );
                    json!({
                        "name": plugin.name,
                        "installation": listing.installation.status.as_str(),
                        "installedVersion": listing.installation.installed_version,
                    })
                })
                .collect();
            ToolResult::json(json!({ "total": page.total, "plugins": plugins }))
        }
        _ => ToolResult::error(format!("unsupported plugin_market action `{action}`")),
    }
}
