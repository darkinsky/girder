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

fn page_of(args: &Value) -> Result<(usize, usize), &'static str> {
    let offset = match args.get("offset") {
        None => 0,
        Some(Value::Number(number)) if number.as_u64().is_some() => {
            number.as_u64().unwrap_or(0) as usize
        }
        Some(_) => {
            return Err(
                "offset must be a non-negative integer and limit must be an integer from 1 to 100",
            );
        }
    };
    let limit = match args.get("limit") {
        None => 25,
        Some(Value::Number(number)) => {
            let Some(limit) = number.as_u64() else {
                return Err(
                    "offset must be a non-negative integer and limit must be an integer from 1 to 100",
                );
            };
            if !(1..=100).contains(&limit) {
                return Err(
                    "offset must be a non-negative integer and limit must be an integer from 1 to 100",
                );
            }
            limit as usize
        }
        Some(_) => {
            return Err(
                "offset must be a non-negative integer and limit must be an integer from 1 to 100",
            );
        }
    };
    Ok((offset, limit))
}

fn next_offset(total: usize, offset: usize, shown: usize) -> Value {
    let next = offset.saturating_add(shown);
    if next < total {
        json!(next)
    } else {
        Value::Null
    }
}

fn plugin_manager(entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_plugins" | "list_bundles" => {
            let (offset, limit) = match page_of(args) {
                Ok(page) => page,
                Err(message) => return ToolResult::error(message),
            };
            let rows = if action == "list_plugins" {
                entries.list()
            } else {
                entries.list_bundles()
            };
            let end = offset.saturating_add(limit).min(rows.len());
            let slice = if offset < rows.len() {
                &rows[offset..end]
            } else {
                &[]
            };
            let val = json!({
                "entries": slice,
                "total": rows.len(),
                "nextOffset": next_offset(rows.len(), offset, slice.len()),
            });
            ToolResult::with_value(val.to_string(), val)
        }
        "list_version_exemptions" => {
            let mut val = entries.version_exemptions();
            val["runtimeVersion"] = json!(env!("CARGO_PKG_VERSION"));
            ToolResult::with_value(val.to_string(), val)
        }
        "set_plugin" | "set_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target and enabled are required");
            };
            let Some(enabled) = args.get("enabled").and_then(Value::as_bool) else {
                return ToolResult::error("target and enabled are required");
            };
            let val = if action == "set_plugin" {
                entries.set_plugin_enabled(target, enabled)
            } else {
                entries.set_bundle_enabled(target, enabled)
            };
            answered(with_next_step(val))
        }
        "set_version_exemption" => {
            let (Some(target), Some(runtime), Some(enabled)) = (
                args.get("target").and_then(Value::as_str),
                args.get("runtimeVersion").and_then(Value::as_str),
                args.get("enabled").and_then(Value::as_bool),
            ) else {
                return ToolResult::error(
                    "target package-name@version, runtimeVersion, and enabled are required",
                );
            };
            let accept = args
                .get("acceptRisk")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            answered(with_next_step(
                entries.set_version_exemption(target, runtime, enabled, accept),
            ))
        }
        "install_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target package spec is required");
            };
            let registry = args.get("registry").and_then(Value::as_str);
            let enabled = args.get("enabled").and_then(Value::as_bool);
            let approved = args
                .get("approvedBuilds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                });
            answered(with_next_step(entries.install_request_approved(
                target,
                None,
                registry,
                enabled,
                approved.as_deref(),
            )))
        }
        "remove_bundle" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target bundle name is required");
            };
            answered(with_next_step(entries.remove_bundle(target)))
        }
        _ => ToolResult::error(format!("unsupported plugin_manager action `{action}`")),
    }
}

fn answered(value: Value) -> ToolResult {
    ToolResult::with_value(value.to_string(), value)
}

fn with_next_step(mut result: Value) -> Value {
    if let Some(step) = next_step(&result) {
        result["nextStep"] = json!(step);
    }
    result
}

fn next_step(result: &Value) -> Option<String> {
    match result.get("application").and_then(Value::as_str) {
        Some("applied") | None => None,
        Some("cancelled") => Some(
            "The installation was cancelled and its files restored; nothing changed.".to_owned(),
        ),
        Some("overridden") => Some(
            "Saved, but a higher-priority layer such as the agent preset overrides it; tell the user it is not in effect."
                .to_owned(),
        ),
        Some("restart-required") => {
            let detail = match result.get("restartReason").and_then(Value::as_str) {
                Some("no-hmr") => ": this profile applies changes only at startup",
                Some("package-moved") => {
                    ": an installed package now resolves to another directory, or the change replaces a package the DSH installation provides; remove a package before installing it from another location"
                }
                Some("host-module") => ": the change reaches modules DSH itself loaded",
                Some("unmanaged-plugin") => {
                    ": the change reaches a plugin running outside the plugin list"
                }
                Some("module-comparison") => {
                    ": DSH could not compare loaded plugins with their files"
                }
                Some("native-bundle") => {
                    ": the bundle has a native build and starts on the next process"
                }
                Some(other) => return Some(format!("Tell the user to restart DSH to apply this change: {other}.")),
                None => "",
            };
            Some(format!(
                "Tell the user to restart DSH to apply this change{detail}."
            ))
        }
        Some("failed") => Some(failure_step(result).to_owned()),
        Some(_) => None,
    }
}

fn failure_step(result: &Value) -> &'static str {
    let code = result
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("operation-error");
    if code == "operation-error" {
        let diagnostic = result
            .pointer("/error/diagnostic")
            .and_then(Value::as_str)
            .unwrap_or("");
        if diagnostic.contains("timed out") || diagnostic.contains("timeout") {
            return "Retry, or retry with another registry.";
        }
        if diagnostic.contains("not found") || diagnostic.contains("no_matching") {
            return "Check the package name and version with the user, then retry.";
        }
        if diagnostic.contains("network") || diagnostic.contains("registry_fetch") {
            return "Retry later or pass another registry.";
        }
        if diagnostic.contains("disk") {
            return "Tell the user to free disk space, then retry.";
        }
        if diagnostic.contains("permission") {
            return "Tell the user DSH cannot write the profile directory; retry after they fix its permissions.";
        }
    }
    match code {
        "management-required" => {
            "This entry belongs to plugin management itself and cannot be changed."
        }
        "unaddressable" => {
            "This entry has no unique profile patch target; tell the user to edit the profile patch file directly."
        }
        "unknown-plugin" => "Call list_plugins and retry with an exact entryId.",
        "invalid-spec" => {
            "Retry with an npm package name, a git URL, a tarball URL, or an absolute local directory."
        }
        "already-installed" => {
            "The package is already installed. To reload its files after an in-place change, call set_plugin with enabled true on its entry from list_plugins; to install another version, call remove_bundle first, then install_bundle again."
        }
        "ambiguous-install" => {
            "The dependency change named no single package; call list_bundles to see what was installed."
        }
        "not-bundle" => {
            "The package declares no dsh.bundle and cannot be managed as a plugin; install a DSH plugin bundle instead."
        }
        "not-removable" => "Call list_bundles; only bundles marked removable can be removed.",
        "stop-profile" => {
            "This profile runs without HMR; tell the user to stop DSH and run `dsh plugin --profile <profile> remove <bundle>`."
        }
        "bundle-in-use" => {
            "Call list_plugins, disable the entries from other layers that still use this bundle, then retry."
        }
        "stale-approval" => {
            "Call install_bundle again without approvedBuilds to read the current pendingBuilds."
        }
        "incompatible-version" => {
            "Install a version compatible with the running DSH. A version exemption needs the user's explicit acceptance of crash and data-loss risk."
        }
        "unsupported-platform" => {
            "This bundle cannot run on the current Host platform; ask the user to use a supported Host."
        }
        "unexpected-package" => {
            "The source installed another package or version than requested and was rolled back; report this to the user."
        }
        _ => "Report the diagnostic to the user; retry only after its cause is addressed.",
    }
}

fn plugin_market(market: &MarketCatalog, entries: &Registry, args: &Value) -> ToolResult {
    let Some(action) = args.get("action").and_then(Value::as_str) else {
        return ToolResult::error("action is required");
    };
    match action {
        "list_indexes" => {
            let indexes: Vec<Value> = market
                .summaries()
                .into_iter()
                .filter(|row| {
                    row.get("url")
                        .and_then(Value::as_str)
                        .is_some_and(can_list_index)
                })
                .map(|mut row| {
                    let url = row.get("url").and_then(Value::as_str).unwrap_or("");
                    let title = market
                        .document(url)
                        .map(|document| english_text(&document.title))
                        .unwrap_or(None);
                    row["title"] = match title {
                        Some(title) => json!(title),
                        None => Value::Null,
                    };
                    row
                })
                .collect();
            answered(json!({ "indexes": indexes }))
        }
        "list_plugins" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target index URL is required");
            };
            let (offset, limit) = match page_of(args) {
                Ok(page) => page,
                Err(message) => return ToolResult::error(message),
            };
            let Some(document) = market.document(target) else {
                return ToolResult::error(format!(
                    "code=PLUGIN_MARKET_INDEX_NOT_FOUND; no loaded plugin market index `{target}`"
                ));
            };
            let text = args.get("query").and_then(Value::as_str).unwrap_or("");
            let mut query = crate::boot::plugin_market::MarketQuery::default();
            query.text = Some(text.to_owned());
            query.sort = if text.trim().is_empty() {
                crate::boot::plugin_market::MarketSort::Index
            } else {
                crate::boot::plugin_market::MarketSort::Relevance
            };
            query.offset = offset;
            query.limit = limit;
            let page = match crate::boot::plugin_market::SearchIndex::new(&document).select(&query)
            {
                Ok(page) => page,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            let bundles = entries.bundle_facts();
            let exemptions = entries.version_exemption_table();
            let rows: Vec<Value> = page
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
                    tool_listing(&listing)
                })
                .collect();
            answered(json!({
                "index": english_text(&document.title),
                "entries": rows,
                "total": page.total,
                "nextOffset": page.next_offset,
            }))
        }
        "list_versions" => {
            let Some(target) = args.get("target").and_then(Value::as_str) else {
                return ToolResult::error("target index URL is required");
            };
            let Some(name) = args.get("name").and_then(Value::as_str) else {
                return ToolResult::error("name is required");
            };
            let (offset, limit) = match page_of(args) {
                Ok(page) => page,
                Err(message) => return ToolResult::error(message),
            };
            let Some(document) = market.document(target) else {
                return ToolResult::error(format!(
                    "code=PLUGIN_MARKET_INDEX_NOT_FOUND; no loaded plugin market index `{target}`"
                ));
            };
            let Some(plugin) = document.plugins.iter().find(|plugin| plugin.name == name) else {
                return ToolResult::error(format!(
                    "code=PLUGIN_MARKET_PLUGIN_NOT_FOUND; {name} is not listed in {target}"
                ));
            };
            let bundles = entries.bundle_facts();
            let exemptions = entries.version_exemption_table();
            let listing = crate::boot::market_compat::listing_of(
                plugin,
                &bundles,
                &exemptions,
                crate::boot::plugin_market_rpc::RUNTIME_VERSION,
            );
            let end = offset.saturating_add(limit).min(listing.versions.len());
            let slice = if offset < listing.versions.len() {
                &listing.versions[offset..end]
            } else {
                &[]
            };
            let versions: Vec<Value> = slice.iter().map(tool_version).collect();
            answered(json!({
                "name": listing.plugin.name,
                "defaultVersion": listing.default_version,
                "versions": versions,
                "total": listing.versions.len(),
                "nextOffset": next_offset(listing.versions.len(), offset, versions.len()),
            }))
        }
        _ => ToolResult::error(format!("unsupported plugin_market action `{action}`")),
    }
}

fn can_list_index(url: &str) -> bool {
    if !url.starts_with("git+") {
        return true;
    }
    crate::boot::plugin_market::normalize_index_url(url).is_ok()
}

fn english_text(text: &crate::boot::plugin_market::LocalizedText) -> Option<String> {
    let value = match text {
        crate::boot::plugin_market::LocalizedText::Plain(value) => value.as_str(),
        crate::boot::plugin_market::LocalizedText::Languages(languages) => {
            languages.get("en")?.as_str()
        }
    };
    Some(clip_text(value, 300))
}

fn clip_text(text: &str, max_units: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= max_units {
        return text.to_owned();
    }
    format!("{}…", String::from_utf16_lossy(&units[..max_units]))
}

fn tool_listing(entry: &crate::boot::market_compat::MarketListingEntry) -> Value {
    let plugin = &entry.plugin;
    let chosen = entry
        .versions
        .iter()
        .find(|version| Some(&version.version.version) == entry.default_version.as_ref());
    let mut row = json!({
        "name": plugin.name,
        "title": plugin
            .title
            .as_ref()
            .and_then(english_text)
            .unwrap_or_else(|| plugin.name.clone()),
        "labels": plugin.metadata.labels,
        "sortKeys": plugin.metadata.sort_keys,
        "installation": installation_json(&entry.installation),
        "defaultVersion": chosen.map(tool_version),
        "versionCount": entry.versions.len(),
    });
    if let Some(description) = plugin.description.as_ref().and_then(english_text) {
        row["description"] = json!(description);
    }
    if let Some(author) = plugin
        .author
        .as_deref()
        .map(|author| clip_text(author, 300))
    {
        row["author"] = json!(author);
    }
    if let Some(homepage) = &plugin.homepage {
        row["homepage"] = json!(homepage);
    }
    if let Some(repository) = &plugin.repository {
        let mut object = serde_json::Map::new();
        object.insert("url".to_owned(), json!(repository.url));
        if let Some(directory) = &repository.directory {
            object.insert("directory".to_owned(), json!(directory));
        }
        row["repository"] = Value::Object(object);
    }
    if let Some(category) = &plugin.metadata.category {
        row["category"] = json!(category);
    }
    row
}

fn installation_json(installation: &crate::boot::market_compat::MarketInstallation) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("status".to_owned(), json!(installation.status.as_str()));
    if let Some(version) = &installation.installed_version {
        object.insert("installedVersion".to_owned(), json!(version));
    }
    Value::Object(object)
}

fn tool_version(version: &crate::boot::market_compat::MarketListingVersion) -> Value {
    let mut install = serde_json::Map::new();
    install.insert("target".to_owned(), json!(version.install.spec));
    if let Some(registry) = &version.install.registry {
        install.insert("registry".to_owned(), json!(registry));
    }
    let published = if version.version.publish_timestamp < 0 {
        "1970-01-01T00:00:00.000Z".to_owned()
    } else {
        crate::boot::plugin_entries::utc_millis(version.version.publish_timestamp as u64 * 1000)
    };
    json!({
        "version": version.version.version,
        "published": published,
        "compatibility": compatibility_json(&version.compatibility),
        "install": install,
    })
}

fn compatibility_json(compatibility: &crate::boot::market_compat::MarketCompatibility) -> Value {
    match compatibility {
        crate::boot::market_compat::MarketCompatibility::Compatible => {
            json!({ "compatible": true })
        }
        crate::boot::market_compat::MarketCompatibility::Incompatible(issue) => json!({
            "compatible": false,
            "runtimeVersion": issue.runtime_version,
            "requirements": issue.requirements,
            "exempted": issue.exempted,
        }),
    }
}
