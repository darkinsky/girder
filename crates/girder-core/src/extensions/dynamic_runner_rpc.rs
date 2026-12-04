//! The stable `dynamicCordisRunner.*` protocol surface.
//!
//! Girder does not host a Cordis VM. When a plugin registry is attached, `inventory`, `invoke`,
//! `runHostHalf`, `getClientCode`, `stopFromPanel`, and `undefineFromPanel` use the plugins that
//! registry has loaded. `invoke` runs the function `apply` passed to `registerTool` by loading the
//! entry in Node again. Without that registry the same methods stay `runner-unavailable`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};
use crate::boot::plugin_entries::Registry;

const NAMESPACE: &str = "dynamicCordisRunner";

const METHODS: &[&str] = &[
    "getClientCode",
    "inventory",
    "invoke",
    "reportClientGuardFailure",
    "reportRenderFailure",
    "resolveInspectQuery",
    "resolveRequestRun",
    "runHostHalf",
    "settleUserRun",
    "stopFromPanel",
    "syncInspectManifest",
    "undefineFromPanel",
];

fn unavailable(method: &str) -> Value {
    json!({
        "ok": false,
        "reason": "runner-unavailable",
        "code": "runner-unavailable",
        "message": format!("`{NAMESPACE}.{method}` needs the dynamic Cordis host runner"),
    })
}

/// Registers every stable method owned by the dynamic Cordis host runner.
pub fn register_dynamic_runner_methods(registry: &mut RemoteRegistry) {
    register_dynamic_runner_methods_for(registry, None);
}

/// Registers the runner methods against the plugins this process has loaded.
pub fn register_dynamic_runner_methods_for(
    registry: &mut RemoteRegistry,
    plugins: Option<Arc<Registry>>,
) {
    for method in METHODS {
        let method = (*method).to_owned();
        let wire = method.clone();
        let declaration_method = method.clone();
        let plugins = plugins.clone();
        registry.register(NAMESPACE, &wire, move |call: RemoteCall| {
            let method = method.clone();
            let plugins = plugins.clone();
            Box::pin(async move {
                match method.as_str() {
                    "inventory" => Ok(inventory(plugins.as_deref())),
                    "syncInspectManifest" | "reportClientGuardFailure" | "reportRenderFailure" => {
                        Ok(Value::Null)
                    }
                    "resolveInspectQuery" => Ok(json!({ "accepted": false })),
                    "resolveRequestRun" => Ok(resolve_request(plugins.as_deref(), &call.args)),
                    "getClientCode" => client_code(plugins.as_deref(), &call.args),
                    "settleUserRun" => Ok(unavailable(&method)),
                    "invoke" | "runHostHalf" => {
                        let plugins = plugins.clone();
                        let args = call.args.clone();
                        let method = method.clone();
                        tokio::task::spawn_blocking(move || {
                            invoke(plugins.as_deref(), &method, &args)
                        })
                        .await
                        .map_err(|error| RemoteError::Failed(error.to_string()))
                    }
                    "stopFromPanel" => {
                        let plugins = plugins.clone();
                        let args = call.args.clone();
                        tokio::task::spawn_blocking(move || stop_plugin(plugins.as_deref(), &args))
                            .await
                            .map_err(|error| RemoteError::Failed(error.to_string()))
                    }
                    "undefineFromPanel" => {
                        let plugins = plugins.clone();
                        let args = call.args.clone();
                        tokio::task::spawn_blocking(move || {
                            undefine_plugin(plugins.as_deref(), &args)
                        })
                        .await
                        .map_err(|error| RemoteError::Failed(error.to_string()))
                    }
                    _ => Err(RemoteError::Failed(format!(
                        "unhandled `{NAMESPACE}.{method}`"
                    ))),
                }
            })
        });
        registry.declare(
            NAMESPACE,
            &wire,
            if matches!(
                declaration_method.as_str(),
                "inventory" | "getClientCode" | "resolveInspectQuery"
            ) {
                crate::guard::access::Declaration::read("dynamicCordisRunner")
            } else {
                crate::guard::access::Declaration::write("dynamicCordisRunner")
            },
        );
    }
}

fn inventory(plugins: Option<&Registry>) -> Value {
    plugins
        .and_then(|plugins| plugins.live_snapshot().get("plugins").cloned())
        .unwrap_or_else(|| json!([]))
}

fn resolve_request(plugins: Option<&Registry>, args: &Value) -> Value {
    let name = field(args, "plugin");
    let accepted = plugins
        .and_then(|plugins| plugins.live_snapshot().get("plugins").cloned())
        .and_then(|plugins| plugins.as_array().cloned())
        .is_some_and(|plugins| {
            plugins.iter().any(|plugin| {
                plugin.get("name").and_then(Value::as_str) == Some(name)
                    && plugin.get("active") == Some(&Value::Bool(true))
            })
        });
    json!({ "accepted": accepted })
}

fn client_code(plugins: Option<&Registry>, args: &Value) -> Result<Value, RemoteError> {
    let Some(plugins) = plugins else {
        return Err(RemoteError::Failed(
            unavailable("getClientCode").to_string(),
        ));
    };
    let name = field(args, "plugin");
    plugins.plugin_source(name).map_or_else(
        || Err(RemoteError::Failed(format!("`{name}` has no loaded entry"))),
        |source| Ok(json!({ "code": source })),
    )
}

fn invoke(plugins: Option<&Registry>, method: &str, args: &Value) -> Value {
    let Some(plugins) = plugins else {
        return unavailable(method);
    };
    let plugin = field(args, "plugin");
    let tool = field(args, "tool");
    if plugin.is_empty() || tool.is_empty() {
        return unavailable(method);
    }
    let arguments = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
    match plugins.call_plugin_tool(plugin, tool, &arguments) {
        Ok(result) => json!({ "ok": true, "result": result }),
        Err(message) => json!({ "ok": false, "code": "plugin-call", "message": message }),
    }
}

fn stop_plugin(plugins: Option<&Registry>, args: &Value) -> Value {
    let Some(plugins) = plugins else {
        return unavailable("stopFromPanel");
    };
    plugins.set_bundle_enabled(field(args, "plugin"), false)
}

fn undefine_plugin(plugins: Option<&Registry>, args: &Value) -> Value {
    let Some(plugins) = plugins else {
        return unavailable("undefineFromPanel");
    };
    plugins.remove_bundle(field(args, "plugin"))
}

fn field<'a>(args: &'a Value, name: &str) -> &'a str {
    args.get(name).and_then(Value::as_str).unwrap_or("")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::{Registry, register_dynamic_runner_methods_for};
    use crate::api::remote::{RemoteCall, RemoteRegistry};
    use crate::core::tools::ToolRegistry;

    #[tokio::test]
    async fn invoke_runs_the_function_apply_registered() {
        let dir = std::env::temp_dir().join(format!(
            "girder-runner-call-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("source");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"callable","version":"1.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(
            package.join("index.mjs"),
            "export function apply(ctx) { ctx.registerTool('echo', 'echoes text', (args) => ({ echoed: args.text })); }\n",
        )
        .expect("entry");
        let mut entries = Registry::new();
        entries.load_enablement(dir.join("plugin-enablement.json"));
        let tools = Arc::new(ToolRegistry::new());
        entries.attach_tools(Arc::clone(&tools));
        let installed = entries.install_bundle(&package.display().to_string());
        assert_eq!(installed["application"], "applied", "{installed}");
        let node = std::process::Command::new("node")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !node.as_ref().is_ok_and(|status| status.success()) {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert_eq!(installed["execution"], "ran", "{installed}");
        assert_eq!(installed["modelTools"][0], "plugin__callable__echo");
        assert!(tools.get("plugin__callable__echo").is_some());
        let entries = Arc::new(entries);
        let mut registry = RemoteRegistry::new();
        register_dynamic_runner_methods_for(&mut registry, Some(Arc::clone(&entries)));
        let invoked = registry
            .dispatch(
                "dynamicCordisRunner",
                "invoke",
                RemoteCall {
                    args: json!({
                        "plugin": "callable",
                        "tool": "echo",
                        "arguments": { "text": "hi" }
                    }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("invoke");
        assert_eq!(invoked["ok"], true, "{invoked}");
        assert_eq!(invoked["result"]["echoed"], "hi");
        let code = registry
            .dispatch(
                "dynamicCordisRunner",
                "getClientCode",
                RemoteCall {
                    args: json!({ "plugin": "callable" }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("code");
        assert!(code["code"].as_str().unwrap_or("").contains("registerTool"));
        let _ = entries.set_bundle_enabled("callable", false);
        assert!(tools.get("plugin__callable__echo").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
