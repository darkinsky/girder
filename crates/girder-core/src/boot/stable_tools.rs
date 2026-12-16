//! Model tools (`plugin_manager`, `plugin_market`, `load_workspace_dependencies`, `cordis_inspect`)
//! aligned with upstream `deepseek-harness`.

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
    tools.register(
        ToolDefinition::new(
            "plugin_manager",
            "Manage plugins, bundles, and version exemptions in the current profile.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "list_plugins",
                            "list_bundles",
                            "set_plugin",
                            "set_bundle",
                            "install_bundle",
                            "remove_bundle",
                            "list_version_exemptions",
                            "set_version_exemption"
                        ]
                    },
                    "target": { "type": "string" },
                    "enabled": { "type": "boolean" },
                    "runtimeVersion": { "type": "string" },
                    "acceptRisk": { "type": "boolean" },
                    "approvedBuilds": { "type": "array", "items": { "type": "string" } },
                    "registry": { "type": "string" },
                    "offset": { "type": "integer" },
                    "limit": { "type": "integer" }
                }
            }),
            execute,
        )
        .with_call_kind(crate::core::presentation::CallKind::Other),
    );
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
        "List configured plugin market indexes, search plugins in an index, or inspect available versions of one plugin.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["list_indexes", "list_plugins", "list_versions"] },
                "target": { "type": "string" },
                "name": { "type": "string" },
                "query": { "type": "string" },
                "offset": { "type": "integer" },
                "limit": { "type": "integer" }
            }
        }),
        execute,
    )
    .with_call_kind(crate::core::presentation::CallKind::Other));
}

/// Registers `load_workspace_dependencies`.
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
    )
    .with_call_kind(crate::core::presentation::CallKind::Other));
}

/// Registers `cordis_inspect`.
pub fn register_cordis_inspect_tool(tools: &ToolRegistry) {
    let execute: ToolBody = Arc::new(|_args: Value, _ctx| {
        Box::pin(async {
            Ok(ToolResult::error(
                "code=no_cordis_host; cordis_inspect needs a Cordis host and this build does not run one",
            ))
        })
    });
    tools.register(
        ToolDefinition::new(
            "cordis_inspect",
            "Inspect Cordis host and client providers. This build has no Cordis host.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "query": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["platform", "provider", "method"],
                        "properties": {
                            "platform": { "type": "string", "enum": ["host", "client"] },
                            "provider": { "type": "string" },
                            "method": { "type": "string" },
                            "input": {}
                        }
                    }
                }
            }),
            execute,
        )
        .concurrency_safe()
        .with_call_kind(crate::core::presentation::CallKind::Other),
    );
}

fn page_slice<T: serde::Serialize>(items: &[T], args: &Value) -> Value {
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(0);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| (v as usize).clamp(1, 200))
        .unwrap_or(50);
    let total = items.len();
    let end = offset.saturating_add(limit).min(total);
    let slice = if offset < total {
        &items[offset..end]
    } else {
        &[]
    };
    let next_offset = if end < total { json!(end) } else { Value::Null };
    json!({
        "entries": slice,
        "total": total,
        "nextOffset": next_offset,
    })
}

fn plugin_manager(entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_plugins" => {
            let list = entries.list();
            let page = page_slice(&list, args);
            let mut val = page;
            val["plugins"] = json!(list);
            ToolResult::with_value(val.to_string(), val)
        }
        "list_bundles" => {
            let list = entries.list_bundles();
            let page = page_slice(&list, args);
            let mut val = page;
            val["bundles"] = json!(list);
            ToolResult::with_value(val.to_string(), val)
        }
        "list_version_exemptions" => {
            let val = entries.version_exemptions();
            ToolResult::with_value(val.to_string(), val)
        }
        "set_plugin" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let Some(enabled) = args.get("enabled").and_then(Value::as_bool) else {
                return ToolResult::error("enabled is required");
            };
            let val = entries.set_plugin_enabled(target, enabled);
            ToolResult::with_value(val.to_string(), val)
        }
        "set_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let Some(enabled) = args.get("enabled").and_then(Value::as_bool) else {
                return ToolResult::error("enabled is required");
            };
            let val = entries.set_plugin_enabled(target, enabled);
            ToolResult::with_value(val.to_string(), val)
        }
        "set_version_exemption" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let enabled = args.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let val = json!({
                "target": target,
                "enabled": enabled,
                "runtimeVersion": args.get("runtimeVersion").cloned().unwrap_or(Value::Null),
            });
            ToolResult::with_value(val.to_string(), val)
        }
        "install_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let val = entries.install_bundle(target);
            ToolResult::with_value(val.to_string(), val)
        }
        "remove_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let val = entries.remove_bundle(target);
            ToolResult::with_value(val.to_string(), val)
        }
        _ => ToolResult::error(format!("unsupported plugin_manager action `{action}`")),
    }
}

fn plugin_market(market: &MarketCatalog, entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_indexes" => {
            let val = json!({ "indexes": market.summaries() });
            ToolResult::with_value(val.to_string(), val)
        }
        "list_plugins" => {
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
                .get("query")
                .or_else(|| args.get("name"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            query.offset = args
                .get("offset")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(0);
            query.limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| (v as usize).clamp(1, 100))
                .unwrap_or(20);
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
            let next_offset = if query.offset + plugins.len() < page.total {
                json!(query.offset + plugins.len())
            } else {
                Value::Null
            };
            let val = json!({
                "total": page.total,
                "nextOffset": next_offset,
                "plugins": plugins,
            });
            ToolResult::with_value(val.to_string(), val)
        }
        "list_versions" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target is required");
            };
            let Some(name) = args
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return ToolResult::error("name is required for list_versions");
            };
            let Some(document) = market.document(target) else {
                return ToolResult::error(format!(
                    "code=no_market_index; no loaded plugin market index `{target}`"
                ));
            };
            let Some(plugin) = document.plugins.iter().find(|p| p.name == name) else {
                return ToolResult::error(format!("plugin `{name}` not found in index `{target}`"));
            };
            let versions: Vec<Value> = plugin
                .versions
                .iter()
                .map(|v| {
                    json!({
                        "version": v.version,
                        "publishTimestamp": v.publish_timestamp,
                        "engines": { "dsh": v.engines.dsh },
                    })
                })
                .collect();
            let val = json!({
                "name": plugin.name,
                "versions": versions,
                "total": versions.len(),
            });
            ToolResult::with_value(val.to_string(), val)
        }
        _ => ToolResult::error(format!("unsupported plugin_market action `{action}`")),
    }
}
