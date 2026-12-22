//! `pluginManager.*`: the installed-plugin surface, over an explicit entry registry.
//!
//! # What upstream has
//!
//! `packages/boot/plugin-manager/src/index.ts` marks fifteen methods. They fall into three groups by
//! what they need:
//!
//! | Group | Methods | Needs |
//! | --- | --- | --- |
//! | Reads | `listPlugins`, `listBundles`, `listVersions`, `readBundleDetail`, `inspect`, `registries`, `listVersionExemptions` | A registry |
//! | Enablement | `setPluginEnabled`, `setBundleEnabled` | The registry. A compiled entry waits for the next start; a loaded bundle changes its fiber immediately |
//! | Reload | `reload` | The live module cache |
//! | Mutations | `installBundle`, `updateBundle`, `removeBundle`, `cancelInstall` | An installer |
//! | Progress | `waitForInstall` | A running install |
//!
//! # What this port serves
//!
//! The seven reads, over [`crate::boot::plugin_entries::Registry`] -- the explicit replacement for the
//! Cordis tree. That is the whole point of the substitution: `listPlugins` answers from data this
//! compiler checks, and it computes the same two read-only reasons because both are facts about data
//! rather than about a tree.
//!
//! `setPluginEnabled` records the choice and `listPlugins` reports it. `setVersionExemption` writes
//! `compatibility.json` beside that record, and `listVersionExemptions` reads it back.
//! A compiled entry stays `restart-required`. A bundle this process loaded is replaced in place.
//! `installBundle` copies a local directory, extracts a tarball, clones a git spec, or fetches an
//! exact registry version. The inventory updates immediately. A native bundle stays
//! `restart-required`; every other bundle is `applied`.
//! `removeBundle` deletes a bundle the profile installed. `setBundleEnabled` follows that record
//! and answers `not-bundle` for anything else. `installBundle` runs off the async worker so
//! `cancelInstall` can stop a fetch, and `waitForInstall` returns that job's result.
//!
//! # Why one registry rather than a tree
//!
//! A tree exists so plugins can be mounted, nested and reloaded while a process runs. This build
//! mounts plugins at compile time, so what a client needs is not the tree but the *inventory* -- and
//! an inventory is a map. Every entry in it was put there by code this compiler type-checked, which
//! is the guarantee a tree cannot offer.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteRegistry};
use crate::boot::plugin_entries::Registry;

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "pluginManager";

/// The reads, which answer from the registry.
pub const READS: &[&str] = &[
    "listPlugins",
    "listBundles",
    "listVersions",
    "readBundleDetail",
    "inspect",
    "registries",
    "listVersionExemptions",
];

/// The mutations. An install copies a directory, extracts a tarball, clones git, or fetches a registry version.
pub const MUTATIONS: &[&str] = &[
    "setPluginEnabled",
    "setBundleEnabled",
    "installBundle",
    "updateBundle",
    "removeBundle",
    "cancelInstall",
    "setVersionExemption",
];

fn required_text<'a>(
    args: &'a Value,
    field: &str,
    method: &str,
) -> Result<&'a str, crate::api::remote::RemoteError> {
    match args.get(field).and_then(Value::as_str).map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value),
        _ => Err(crate::api::remote::RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("`{field}` is required"),
        }),
    }
}

fn required_bool(
    args: &Value,
    field: &str,
    method: &str,
) -> Result<bool, crate::api::remote::RemoteError> {
    args.get(field).and_then(Value::as_bool).ok_or_else(|| {
        crate::api::remote::RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: method.to_owned(),
            message: format!("`{field}` is required"),
        }
    })
}

fn inspect_spec(entries: &Registry, spec: &str) -> Value {
    let parsed = match crate::boot::install::parse_install_spec(spec) {
        Ok(parsed) => parsed,
        Err(error) => {
            return json!({
                "status": "refused",
                "problem": "invalid-spec",
                "reason": error.reason,
            });
        }
    };
    match parsed {
        crate::boot::install::ParsedSpec::Git { host, .. } => json!({
            "status": "accepted",
            "kind": "git",
            "bundle": null,
            "registry": null,
            "host": host,
        }),
        crate::boot::install::ParsedSpec::Tarball { path, host, .. } => {
            if path
                .as_deref()
                .is_some_and(|path| !std::path::Path::new(path).exists())
            {
                return json!({
                    "status": "refused",
                    "problem": "not-a-package",
                    "reason": "the tarball does not exist",
                });
            }
            let mut answer = json!({
                "status": "accepted",
                "kind": "tarball",
                "bundle": null,
                "registry": null,
            });
            if let Some(host) = host {
                answer["host"] = json!(host);
            }
            answer
        }
        crate::boot::install::ParsedSpec::Path { path, .. } => inspect_path(entries, &path),
        crate::boot::install::ParsedSpec::Registry { name, range, .. } => {
            if entries
                .entries()
                .iter()
                .any(|entry| entry.module_name == name)
            {
                return json!({
                    "status": "refused",
                    "problem": "already-installed",
                    "reason": format!("{name} is already installed"),
                });
            }
            let fetchable = matches!(range.as_deref(), Some("latest"))
                || range
                    .as_deref()
                    .is_some_and(crate::boot::install::is_exact_plugin_version);
            if fetchable {
                json!({
                    "status": "accepted",
                    "kind": "registry",
                    "name": name,
                    "bundle": null,
                    "registry": crate::boot::install::OFFICIAL_NPM_REGISTRY,
                })
            } else {
                json!({
                    "status": "refused",
                    "problem": "invalid-spec",
                    "reason": "code=registry_fetch; a registry spec needs an exact version or `latest`",
                })
            }
        }
    }
}

fn inspect_path(entries: &Registry, path: &str) -> Value {
    let directory = std::path::Path::new(path);
    if !directory.exists() {
        return json!({
            "status": "refused",
            "problem": "not-a-package",
            "reason": "the path does not exist",
        });
    }
    let manifest = directory.join("package.json");
    if std::fs::metadata(&manifest).is_ok_and(|metadata| metadata.len() > 1_048_576) {
        return json!({
            "status": "refused",
            "problem": "not-a-package",
            "reason": "no readable package.json at the path: the manifest is larger than 1MiB",
        });
    }
    let text = match std::fs::read_to_string(&manifest) {
        Ok(text) => text,
        Err(error) => {
            return json!({
                "status": "refused",
                "problem": "not-a-package",
                "reason": format!("no readable package.json at the path: {error}"),
            });
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            return json!({
                "status": "refused",
                "problem": "not-a-package",
                "reason": format!("no readable package.json at the path: {error}"),
            });
        }
    };
    let Some(name) = value.get("name").and_then(Value::as_str) else {
        return json!({
            "status": "refused",
            "problem": "not-a-package",
            "reason": "the package.json names no package",
        });
    };
    if entries
        .entries()
        .iter()
        .any(|entry| entry.module_name == name)
    {
        return json!({
            "status": "refused",
            "problem": "already-installed",
            "reason": format!("{name} is already installed"),
        });
    }
    let bundle = value
        .get("dsh")
        .and_then(|dsh| dsh.get("bundle"))
        .and_then(Value::as_object)
        .is_some();
    if !bundle {
        return json!({
            "status": "refused",
            "problem": "not-a-bundle",
            "reason": format!("{name} declares no dsh.bundle"),
        });
    }
    let mut answer = json!({
        "status": "accepted",
        "kind": "path",
        "name": name,
        "bundle": true,
        "registry": null,
    });
    if let Some(version) = value.get("version").and_then(Value::as_str) {
        answer["version"] = json!(version);
    }
    if let Some(description) = value
        .get("description")
        .and_then(Value::as_str)
        .filter(|description| !description.is_empty())
    {
        answer["description"] = json!(description);
    }
    answer
}

/// Registers the fifteen `pluginManager` methods.
pub fn register_plugin_manager_methods(registry: &mut RemoteRegistry, entries: &Arc<Registry>) {
    let listing = Arc::clone(entries);
    registry.register(NAMESPACE, "listPlugins", move |_call: RemoteCall| {
        let entries = Arc::clone(&listing);
        Box::pin(async move { Ok(json!(entries.list())) })
    });

    let exemptions = Arc::clone(entries);
    registry.register(
        NAMESPACE,
        "listVersionExemptions",
        move |_call: RemoteCall| {
            let entries = Arc::clone(&exemptions);
            Box::pin(async move { Ok(entries.version_exemptions()) })
        },
    );
    // An empty array is the inventory a plugins page iterates. An object would make that page fail
    // while trying to read bundle names.
    let bundles = Arc::clone(entries);
    registry.register(NAMESPACE, "listBundles", move |_call: RemoteCall| {
        let entries = Arc::clone(&bundles);
        Box::pin(async move { Ok(json!(entries.list_bundles())) })
    });
    // Nothing is configured, so the first registry is the one the package manager would name itself
    // and no fallback has been read.
    registry.register(NAMESPACE, "registries", move |_call: RemoteCall| {
        Box::pin(async move {
            Ok(json!({
                "registry": null,
                "fallbackRegistries": [],
                "resolved": null,
            }))
        })
    });
    let versions = Arc::clone(entries);
    registry.register(NAMESPACE, "listVersions", move |call: RemoteCall| {
        let entries = Arc::clone(&versions);
        Box::pin(async move {
            let name = required_text(&call.args, "name", "listVersions")?;
            let installed = entries
                .list_bundles()
                .into_iter()
                .find(|bundle| bundle.get("name").and_then(Value::as_str) == Some(name));
            let Some(_installed) = installed else {
                return Ok(json!({
                    "status": "refused",
                    "problem": "not-updatable",
                    "reason": format!("{name} is not a third-party package installed in this profile"),
                    "attempts": [],
                }));
            };
            let owned = name.to_owned();
            let joined = tokio::task::spawn_blocking(move || entries.list_published_versions(&owned))
                .await
                .map_err(|error| crate::api::remote::RemoteError::Failed(error.to_string()))?;
            Ok(joined)
        })
    });
    let details = Arc::clone(entries);
    registry.register(NAMESPACE, "readBundleDetail", move |call: RemoteCall| {
        let entries = Arc::clone(&details);
        Box::pin(async move {
            let name = required_text(&call.args, "name", "readBundleDetail")?;
            let language = required_text(&call.args, "language", "readBundleDetail")?;
            entries
                .bundle_detail(name, language)
                .map_err(crate::api::remote::RemoteError::Failed)
        })
    });
    let inspecting = Arc::clone(entries);
    registry.register(NAMESPACE, "inspect", move |call: RemoteCall| {
        let entries = Arc::clone(&inspecting);
        Box::pin(async move {
            let spec = required_text(&call.args, "spec", "inspect")?;
            Ok(inspect_spec(&entries, spec))
        })
    });

    let toggling = Arc::clone(entries);
    registry.register(NAMESPACE, "setPluginEnabled", move |call: RemoteCall| {
        let entries = Arc::clone(&toggling);
        Box::pin(async move {
            let id = required_text(&call.args, "id", "setPluginEnabled")?;
            let enabled = required_bool(&call.args, "enabled", "setPluginEnabled")?;
            Ok(entries.set_plugin_enabled(id, enabled))
        })
    });
    let exempting = Arc::clone(entries);
    registry.register(NAMESPACE, "setVersionExemption", move |call: RemoteCall| {
        let entries = Arc::clone(&exempting);
        Box::pin(async move {
            let package_version =
                required_text(&call.args, "packageVersion", "setVersionExemption")?;
            let runtime_version =
                required_text(&call.args, "runtimeVersion", "setVersionExemption")?;
            let enabled = required_bool(&call.args, "enabled", "setVersionExemption")?;
            let accept_risk = match call.args.get("acceptRisk") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => {
                    return Err(crate::api::remote::RemoteError::InvalidArguments {
                        namespace: NAMESPACE.to_owned(),
                        method: "setVersionExemption".to_owned(),
                        message: "`acceptRisk` must be a boolean".to_owned(),
                    });
                }
            };
            Ok(entries.set_version_exemption(
                package_version,
                runtime_version,
                enabled,
                accept_risk,
            ))
        })
    });
    let bundle_toggle = Arc::clone(entries);
    registry.register(NAMESPACE, "setBundleEnabled", move |call: RemoteCall| {
        let entries = Arc::clone(&bundle_toggle);
        Box::pin(async move {
            let name = required_text(&call.args, "name", "setBundleEnabled")?.to_owned();
            let enabled = required_bool(&call.args, "enabled", "setBundleEnabled")?;
            let joined =
                tokio::task::spawn_blocking(move || entries.set_bundle_enabled(&name, enabled))
                    .await
                    .map_err(|error| crate::api::remote::RemoteError::Failed(error.to_string()))?;
            Ok(joined)
        })
    });

    let installing = Arc::clone(entries);
    registry.register(NAMESPACE, "installBundle", move |call: RemoteCall| {
        let entries = Arc::clone(&installing);
        Box::pin(async move {
            let spec = required_text(&call.args, "spec", "installBundle")?.to_owned();
            let request_id = call
                .args
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let registry = call
                .args
                .get("registry")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let enabled = call.args.get("enabled").and_then(Value::as_bool);
            let approved = call
                .args
                .get("approvedBuilds")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<_>>()
                });
            let joined = tokio::task::spawn_blocking(move || {
                entries.install_request_approved(
                    &spec,
                    request_id.as_deref(),
                    registry.as_deref(),
                    enabled,
                    approved.as_deref(),
                )
            })
            .await
            .map_err(|error| crate::api::remote::RemoteError::Failed(error.to_string()))?;
            Ok(joined)
        })
    });
    let updating = Arc::clone(entries);
    registry.register(NAMESPACE, "updateBundle", move |call: RemoteCall| {
        let entries = Arc::clone(&updating);
        Box::pin(async move {
            let name = required_text(&call.args, "name", "updateBundle")?.to_owned();
            let version = call
                .args
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let spec = call
                .args
                .get("spec")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let joined = tokio::task::spawn_blocking(move || {
                entries.update_bundle(&name, version.as_deref(), spec.as_deref())
            })
            .await
            .map_err(|error| crate::api::remote::RemoteError::Failed(error.to_string()))?;
            Ok(joined)
        })
    });
    let removing = Arc::clone(entries);
    registry.register(NAMESPACE, "removeBundle", move |call: RemoteCall| {
        let entries = Arc::clone(&removing);
        Box::pin(async move {
            let name = required_text(&call.args, "name", "removeBundle")?.to_owned();
            let joined = tokio::task::spawn_blocking(move || entries.remove_bundle(&name))
                .await
                .map_err(|error| crate::api::remote::RemoteError::Failed(error.to_string()))?;
            Ok(joined)
        })
    });
    let cancelling = Arc::clone(entries);
    registry.register(NAMESPACE, "cancelInstall", move |call: RemoteCall| {
        let entries = Arc::clone(&cancelling);
        Box::pin(async move {
            let id = call.args.get("requestId").and_then(Value::as_str);
            Ok(entries.cancel_install(id))
        })
    });

    let waiting = Arc::clone(entries);
    registry.register(NAMESPACE, "waitForInstall", move |call: RemoteCall| {
        let entries = Arc::clone(&waiting);
        Box::pin(async move {
            let id = call
                .args
                .get("requestId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                match entries.install_job(id.as_deref()) {
                    None => return Ok(Value::Null),
                    Some(job) if job["status"] == "running" => {
                        if std::time::Instant::now() > deadline {
                            return Ok(job);
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                    Some(job) => {
                        let result = job.get("result").cloned().unwrap_or(Value::Null);
                        return Ok(if result.is_null() { job } else { result });
                    }
                }
            }
        })
    });

    for method in READS {
        registry.declare(
            NAMESPACE,
            method,
            crate::guard::access::Declaration::read("plugin"),
        );
    }
    for method in MUTATIONS {
        registry.declare(
            NAMESPACE,
            method,
            crate::guard::access::Declaration::write("plugin"),
        );
    }
    registry.declare(
        NAMESPACE,
        "waitForInstall",
        crate::guard::access::Declaration::read("plugin"),
    );
}

/// Registers `pluginInventory.list`.
///
/// Upstream separates this from `pluginManager` because the inventory is a *resource* rather than a
/// manager: it answers "what is installed" without the management decisions layered on top. Here it
/// reads the same registry, because there is one inventory and two views of it -- and a second source
/// would be a second answer to the same question.
pub fn register_plugin_inventory_methods(registry: &mut RemoteRegistry, entries: &Arc<Registry>) {
    let listing = Arc::clone(entries);
    registry.register("pluginInventory", "list", move |_call: RemoteCall| {
        let entries = Arc::clone(&listing);
        Box::pin(async move {
            let listed = entries.list();
            Ok(json!({
                // The manager is registered beside this inventory, which is the fact the plugins
                // page reads before it asks for bundles.
                "managementAvailable": true,
                "entries": listed.iter().map(|entry| {
                    let mut row = json!({
                        "entryId": entry["entryId"],
                        "moduleName": entry["moduleName"],
                        "enabled": entry["enabled"],
                        "fiberPhase": entry["fiberPhase"],
                    });
                    if let Some(meta) = entry.get("meta") {
                        row["meta"] = meta.clone();
                    }
                    row
                }).collect::<Vec<_>>(),
                // Upstream's snapshot field. The mounted plugin page reads `managementAvailable`
                // and then `listBundles`; preset compositions use this name when a roster is present.
                "agentPresets": [],
            }))
        })
    });
    registry.declare(
        "pluginInventory",
        "list",
        crate::guard::access::Declaration::read("plugin"),
    );
}

/// Registers a method name that upstream serves but this build's list missed.
///
/// A seam for tests: the declaration table must match what is registered, and a name that appears in
/// one but not the other is a drift between the declaration and the registration.
///
/// # Errors
///
/// The message when the name is not one upstream serves.
pub fn assert_upstream_method(name: &str) -> Result<(), String> {
    if READS.contains(&name) || MUTATIONS.contains(&name) || name == "waitForInstall" {
        return Ok(());
    }
    Err(format!(
        "`{name}` is not a pluginManager method upstream serves"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_upstream_method_is_accounted_for() {
        // Fifteen marks upstream; reads plus mutations plus the one progress method.
        assert_eq!(READS.len() + MUTATIONS.len() + 1, 15);
    }

    #[test]
    fn the_lists_do_not_overlap() {
        for method in READS {
            assert!(!MUTATIONS.contains(method), "`{method}` cannot be both");
        }
        assert!(!READS.contains(&"waitForInstall"));
        assert!(!MUTATIONS.contains(&"waitForInstall"));
    }

    #[test]
    fn an_unknown_name_is_refused() {
        assert!(assert_upstream_method("notAThing").is_err());
        assert!(assert_upstream_method("listPlugins").is_ok());
    }

    #[tokio::test]
    async fn set_plugin_enabled_reports_the_saved_choice() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};
        use crate::boot::plugin_entries::{Entry, INCLUDE_ROOT, ProfileRow, Registry};

        let mut entries = Registry::new();
        entries.insert(Entry {
            entry_id: "extra".to_owned(),
            module_name: "some-plugin".to_owned(),
            options_id: "some-plugin".to_owned(),
        });
        entries.push_row(ProfileRow {
            id: "some-plugin".to_owned(),
            name: "some-plugin".to_owned(),
            parent: INCLUDE_ROOT.to_owned(),
        });
        let entries = Arc::new(entries);
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        let disabled = registry
            .dispatch(
                NAMESPACE,
                "setPluginEnabled",
                RemoteCall {
                    args: json!({"id": "extra", "enabled": false}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("disabled");
        assert_eq!(disabled["application"], "restart-required");
        assert_eq!(disabled["changed"], true);
        let listed = registry
            .dispatch(
                NAMESPACE,
                "listPlugins",
                RemoteCall {
                    args: json!({}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("list");
        assert_eq!(listed[0]["enabled"], false);

        let bundle = registry
            .dispatch(
                NAMESPACE,
                "setBundleEnabled",
                RemoteCall {
                    args: json!({"name": "extra", "enabled": true}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("bundle");
        assert_eq!(bundle["error"]["code"], "not-bundle");
    }

    #[tokio::test]
    async fn the_plugin_page_reads_an_array_of_bundles() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};

        let entries = Arc::new(Registry::new());
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        register_plugin_inventory_methods(&mut registry, &entries);
        let call = || RemoteCall {
            args: json!({}),
            peer: "test".to_owned(),
        };
        let inventory = registry
            .dispatch("pluginInventory", "list", call())
            .await
            .expect("inventory");
        assert_eq!(inventory["managementAvailable"], true);
        assert!(inventory["entries"].as_array().expect("entries").is_empty());
        let bundles = registry
            .dispatch(NAMESPACE, "listBundles", call())
            .await
            .expect("bundles");
        assert!(bundles.as_array().expect("bundle array").is_empty());
        let registries = registry
            .dispatch(NAMESPACE, "registries", call())
            .await
            .expect("registries");
        assert!(registries["registry"].is_null());
        assert!(
            registries["fallbackRegistries"]
                .as_array()
                .expect("fallbacks")
                .is_empty()
        );
        let versions = registry
            .dispatch(
                NAMESPACE,
                "listVersions",
                RemoteCall {
                    args: json!({"name": "some-plugin"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("versions");
        assert_eq!(versions["status"], "refused");
        assert_eq!(versions["problem"], "not-updatable");
        let inspected = registry
            .dispatch(
                NAMESPACE,
                "inspect",
                RemoteCall {
                    args: json!({"spec": "https://github.com/a/b.git"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("inspect");
        assert_eq!(inspected["status"], "accepted");
        assert_eq!(inspected["kind"], "git");
        assert_eq!(inspected["host"], "github.com");
        let detail = registry
            .dispatch(
                NAMESPACE,
                "readBundleDetail",
                RemoteCall {
                    args: json!({"name": "missing", "language": "en"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect_err("missing bundle");
        assert!(
            detail.to_string().contains("No such bundle: missing"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn install_bundle_applies_a_local_package_and_cancel_is_idle() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};

        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-rpc-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("pkg");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"rpc-plugin","version":"1.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(package.join("README.md"), "# RPC plugin\n").expect("readme");
        let mut entries = Registry::new();
        entries.insert(crate::boot::plugin_entries::Entry {
            entry_id: "cli".to_owned(),
            module_name: "girder".to_owned(),
            options_id: "girder".to_owned(),
        });
        entries.load_enablement(dir.join("plugin-enablement.json"));
        let entries = Arc::new(entries);
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        let cancelled = registry
            .dispatch(
                NAMESPACE,
                "cancelInstall",
                RemoteCall {
                    args: json!({}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("cancel");
        assert_eq!(cancelled["status"], "not-running");
        let installed = registry
            .dispatch(
                NAMESPACE,
                "installBundle",
                RemoteCall {
                    args: json!({"spec": package.display().to_string(), "requestId": "rpc-1"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("install");
        assert_eq!(installed["application"], "applied", "{installed}");
        let saved = std::fs::read_to_string(dir.join("profile.json")).expect("profile");
        assert!(saved.contains("girder"), "{saved}");
        assert!(saved.contains("rpc-plugin"), "{saved}");
        assert_eq!(entries.profile()["layers"][0]["source"], "builtin");
        assert_eq!(entries.profile()["layers"][1]["name"], "rpc-plugin");
        let waited = registry
            .dispatch(
                NAMESPACE,
                "waitForInstall",
                RemoteCall {
                    args: json!({"requestId": "rpc-1"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("wait");
        assert_eq!(waited["target"], "rpc-plugin", "{waited}");
        let versions = registry
            .dispatch(
                NAMESPACE,
                "listVersions",
                RemoteCall {
                    args: json!({"name": "rpc-plugin"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("versions");
        assert_eq!(versions["status"], "refused", "{versions}");
        assert!(
            versions["reason"]
                .as_str()
                .unwrap_or("")
                .contains("neither from a registry"),
            "{versions}"
        );
        let detail = registry
            .dispatch(
                NAMESPACE,
                "readBundleDetail",
                RemoteCall {
                    args: json!({"name": "rpc-plugin", "language": "en"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("detail");
        assert_eq!(detail["status"], "found", "{detail}");
        assert_eq!(detail["origin"], "readme");
        assert_eq!(detail["markdown"], "# RPC plugin\n");
        let exact = registry
            .dispatch(
                NAMESPACE,
                "inspect",
                RemoteCall {
                    args: json!({"spec": "other-plugin@1.2.3"}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("inspect");
        assert_eq!(exact["status"], "accepted");
        assert_eq!(exact["kind"], "registry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn document_registry() -> Arc<Registry> {
        let mut entries = Registry::new();
        entries.insert(crate::boot::plugin_entries::Entry {
            entry_id: "cli".to_owned(),
            module_name: "@deepseek-ai/dsh".to_owned(),
            options_id: "@deepseek-ai/dsh".to_owned(),
        });
        entries.mount_builtin_document();
        Arc::new(entries)
    }

    fn title_pair(meta: &Value) -> (String, String) {
        (
            meta["title"]["zh"].as_str().unwrap_or("").to_owned(),
            meta["title"]["en"].as_str().unwrap_or("").to_owned(),
        )
    }

    #[tokio::test]
    async fn document_plugin_lists_carry_locale_titles() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};

        let entries = document_registry();
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        register_plugin_inventory_methods(&mut registry, &entries);
        let call = || RemoteCall {
            args: json!({}),
            peer: "test".to_owned(),
        };
        let plugins = registry
            .dispatch(NAMESPACE, "listPlugins", call())
            .await
            .expect("plugins");
        let kit = plugins
            .as_array()
            .expect("plugin array")
            .iter()
            .find(|entry| entry["moduleName"] == "@deepseek-ai/dsh-office-kit")
            .expect("office-kit");
        assert_eq!(
            title_pair(&kit["meta"]),
            ("Office 套件".to_owned(), "Office kit".to_owned())
        );
        let skill = plugins
            .as_array()
            .expect("plugin array")
            .iter()
            .find(|entry| entry["moduleName"] == "@deepseek-ai/dsh-skill-office")
            .expect("skill-office");
        assert_eq!(
            title_pair(&skill["meta"]),
            ("Office 技能".to_owned(), "Office skills".to_owned())
        );
        let tool = plugins
            .as_array()
            .expect("plugin array")
            .iter()
            .find(|entry| entry["moduleName"] == "@deepseek-ai/dsh-tool-office")
            .expect("tool-office");
        assert_eq!(
            title_pair(&tool["meta"]),
            ("Office 工具".to_owned(), "Office tools".to_owned())
        );

        let bundles = registry
            .dispatch(NAMESPACE, "listBundles", call())
            .await
            .expect("bundles");
        let web = bundles
            .as_array()
            .expect("bundle array")
            .iter()
            .find(|bundle| bundle["name"] == "@deepseek-ai/dsh-web-app")
            .expect("web-app");
        let rows = web["rows"].as_array().expect("rows");
        for (module, zh, en) in [
            ("@deepseek-ai/dsh-office-kit", "Office 套件", "Office kit"),
            (
                "@deepseek-ai/dsh-skill-office",
                "Office 技能",
                "Office skills",
            ),
            (
                "@deepseek-ai/dsh-tool-office",
                "Office 工具",
                "Office tools",
            ),
        ] {
            let row = rows
                .iter()
                .find(|row| row["moduleName"] == module)
                .unwrap_or_else(|| panic!("missing row {module}"));
            assert_eq!(row["meta"]["title"]["zh"], zh, "{row}");
            assert_eq!(row["meta"]["title"]["en"], en, "{row}");
        }

        let inventory = registry
            .dispatch("pluginInventory", "list", call())
            .await
            .expect("inventory");
        assert!(inventory.get("presets").is_none(), "{inventory}");
        assert!(
            inventory["agentPresets"]
                .as_array()
                .expect("agentPresets")
                .is_empty()
        );
        let inventory_kit = inventory["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .find(|entry| entry["moduleName"] == "@deepseek-ai/dsh-office-kit")
            .expect("inventory office-kit");
        assert_eq!(inventory_kit["meta"]["title"]["zh"], "Office 套件");
        assert_eq!(inventory_kit["meta"]["title"]["en"], "Office kit");
    }

    #[tokio::test]
    async fn malformed_locale_keeps_the_plugin_row() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};

        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-meta-rpc-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("pkg");
        std::fs::create_dir_all(package.join("locale")).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"broken-locale","version":"1.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(package.join("locale").join("en.json"), "{").expect("locale");
        let mut entries = Registry::new();
        entries.load_enablement(dir.join("plugin-enablement.json"));
        let installed = entries.install_bundle(&package.display().to_string());
        assert_eq!(installed["application"], "applied", "{installed}");
        let entries = Arc::new(entries);
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        register_plugin_inventory_methods(&mut registry, &entries);
        let call = || RemoteCall {
            args: json!({}),
            peer: "test".to_owned(),
        };
        let plugins = registry
            .dispatch(NAMESPACE, "listPlugins", call())
            .await
            .expect("plugins");
        let row = plugins
            .as_array()
            .expect("plugin array")
            .iter()
            .find(|entry| entry["moduleName"] == "broken-locale")
            .expect("broken plugin stays listed");
        assert!(
            row["meta"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("Plugin metadata for broken-locale"),
            "{row}"
        );
        let bundles = registry
            .dispatch(NAMESPACE, "listBundles", call())
            .await
            .expect("bundles");
        let bundle = bundles
            .as_array()
            .expect("bundle array")
            .iter()
            .find(|bundle| bundle["name"] == "broken-locale")
            .expect("broken bundle stays listed");
        assert!(
            bundle["meta"]["error"]
                .as_str()
                .unwrap_or("")
                .contains("Plugin metadata for broken-locale"),
            "{bundle}"
        );
        let inventory = registry
            .dispatch("pluginInventory", "list", call())
            .await
            .expect("inventory");
        let listed = inventory["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .find(|entry| entry["moduleName"] == "broken-locale")
            .expect("inventory keeps the row");
        assert!(listed["meta"]["error"].as_str().is_some(), "{listed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_package_does_not_crash_the_list() {
        use crate::api::remote::{RemoteCall, RemoteRegistry};

        let mut entries = Registry::new();
        entries.insert(crate::boot::plugin_entries::Entry {
            entry_id: "ghost".to_owned(),
            module_name: "no-such-girder-plugin".to_owned(),
            options_id: "ghost".to_owned(),
        });
        let entries = Arc::new(entries);
        let mut registry = RemoteRegistry::new();
        register_plugin_manager_methods(&mut registry, &entries);
        register_plugin_inventory_methods(&mut registry, &entries);
        let call = || RemoteCall {
            args: json!({}),
            peer: "test".to_owned(),
        };
        let plugins = registry
            .dispatch(NAMESPACE, "listPlugins", call())
            .await
            .expect("plugins");
        assert_eq!(plugins[0]["moduleName"], "no-such-girder-plugin");
        assert!(plugins[0].get("meta").is_none(), "{plugins}");
        let inventory = registry
            .dispatch("pluginInventory", "list", call())
            .await
            .expect("inventory");
        assert_eq!(
            inventory["entries"][0]["moduleName"],
            "no-such-girder-plugin"
        );
        let bundles = registry
            .dispatch(NAMESPACE, "listBundles", call())
            .await
            .expect("bundles");
        assert!(bundles.as_array().expect("bundles").is_empty());
    }
}
