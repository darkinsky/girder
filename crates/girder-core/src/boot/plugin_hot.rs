//! Girder-native dynamic plugin host (Cordis replacement).
//!
//! Watches a plugins directory for `plugin.json` / `.yml` entries, loads and unloads them without
//! the Cordis JS runtime. RPC surfaces in `plugin_manager_rpc` can call into this registry.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

/// One loaded plugin entry.
#[derive(Clone, Debug)]
pub struct HotPlugin {
    /// Stable id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Absolute path to the plugin root.
    pub path: PathBuf,
    /// Whether the plugin is enabled.
    pub enabled: bool,
    /// Raw manifest.
    pub manifest: Value,
}

/// In-memory hot-load registry.
#[derive(Default)]
pub struct PluginHotRegistry {
    plugins: Mutex<BTreeMap<String, HotPlugin>>,
}

impl PluginHotRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans `root` for plugin manifests and (re)loads them.
    ///
    /// Recognizes `<root>/<id>/plugin.json` and `<root>/<id>/plugin.yml`.
    pub fn scan(&self, root: &Path) -> Result<usize, String> {
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error.to_string()),
        };
        let mut loaded = 0;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_owned();
            if id.is_empty() {
                continue;
            }
            let Some(manifest) = read_manifest(&path)? else {
                continue;
            };
            let name = manifest
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&id)
                .to_owned();
            let enabled = manifest
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            self.plugins
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    id.clone(),
                    HotPlugin {
                        id,
                        name,
                        path,
                        enabled,
                        manifest,
                    },
                );
            loaded += 1;
        }
        Ok(loaded)
    }

    /// Enables or disables a plugin by id.
    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let mut plugins = self
            .plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plugin = plugins
            .get_mut(id)
            .ok_or_else(|| format!("plugin `{id}` is not loaded"))?;
        plugin.enabled = enabled;
        Ok(())
    }

    /// Unloads a plugin.
    pub fn unload(&self, id: &str) -> bool {
        self.plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
            .is_some()
    }

    /// Lists loaded plugins.
    #[must_use]
    pub fn list(&self) -> Vec<HotPlugin> {
        self.plugins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Builds the `dsh_plugin_packages` request extension from enabled plugins.
    ///
    /// Returns `None` when nothing is enabled so callers omit the field rather than forge an empty
    /// inventory.
    #[must_use]
    pub fn dsh_plugin_packages(&self) -> Option<Value> {
        let packages: Vec<Value> = self
            .list()
            .into_iter()
            .filter(|plugin| plugin.enabled)
            .map(|plugin| {
                json!({
                    "id": plugin.id,
                    "name": plugin.name,
                    "path": plugin.path.display().to_string(),
                })
            })
            .collect();
        (!packages.is_empty()).then_some(json!({ "packages": packages }))
    }
}

fn read_manifest(dir: &Path) -> Result<Option<Value>, String> {
    let json_path = dir.join("plugin.json");
    if json_path.is_file() {
        let text = std::fs::read_to_string(&json_path).map_err(|e| e.to_string())?;
        return Ok(Some(
            serde_json::from_str(&text).map_err(|e| e.to_string())?,
        ));
    }
    let yml_path = dir.join("plugin.yml");
    if yml_path.is_file() {
        let text = std::fs::read_to_string(&yml_path).map_err(|e| e.to_string())?;
        return Ok(Some(
            serde_norway::from_str(&text).map_err(|e| e.to_string())?,
        ));
    }
    Ok(None)
}

/// Process-global hot registry.
#[must_use]
pub fn global() -> &'static Arc<PluginHotRegistry> {
    static REGISTRY: std::sync::OnceLock<Arc<PluginHotRegistry>> = std::sync::OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(PluginHotRegistry::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_loads_json_manifest_and_builds_inventory() {
        let root = std::env::temp_dir().join(format!("girder-hot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let plugin = root.join("demo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            r#"{"name":"Demo","enabled":true}"#,
        )
        .unwrap();
        let reg = PluginHotRegistry::new();
        assert_eq!(reg.scan(&root).unwrap(), 1);
        let inv = reg.dsh_plugin_packages().unwrap();
        assert_eq!(inv["packages"][0]["id"], "demo");
        let _ = std::fs::remove_dir_all(&root);
    }
}
