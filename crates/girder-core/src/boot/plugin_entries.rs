//! The plugin entry registry: the explicit replacement for Cordis's entry tree.
//!
//! # What upstream reads
//!
//! `packages/boot/plugin-manager/src/index.ts` answers `listPlugins` from three sources that all
//! describe one thing -- the loader's entry tree:
//!
//! ```typescript
//! const rows = flatten(composeEntries([readProfilePatches('dsh', this.profile)]))
//! const snapshot = await readPluginInventory(this.ctx)
//! const actual = [...this.ctx.loader.entries()].find(row => row.id === entry.entryId)
//! ```
//!
//! The tree exists because Cordis mounts plugins into a mutable, hierarchical structure at runtime.
//! This port replaced that with `ServiceKey`, so there is no tree to walk.
//!
//! # What this port does instead
//!
//! An explicit registry: a `BTreeMap` of entries keyed by id, each carrying the facts
//! `listPlugins` actually reads. That is the same **data**, obtained by a different **mechanism** --
//! and the mechanism keeps what the tree cannot: every entry is a typed row this compiler checks,
//! and nothing can appear in it that was not put there.
//!
//! # The two read-only reasons, and why they survive the substitution
//!
//! Upstream marks an entry `management-required` when it is protected (the harness manages it, so a
//! user must not remove it) or when it *is* the entry asking. It marks one `unaddressable` when the
//! tree cannot give it a stable address: no matching profile row, more than one row claiming it, a
//! name that disagrees with the row, or a parent that is not the include root.
//!
//! **Both are facts about data, not about a tree**, so both are computable here. `unaddressable` in
//! particular reduces to four checks a registry can make: does a row exist, is there exactly one, does
//! its name match, and is the parent the include root. That is what [`address`] does.

use std::collections::BTreeMap;

/// Published after plugin inventory or enablement changes.
pub struct PluginManagerChanged;

impl crate::Event for PluginManagerChanged {
    const NAME: &'static str = "plugin-manager/changed";
    type Args = serde_json::Value;
}

/// Published while a plugin install job advances.
pub struct PluginInstallState;

impl crate::Event for PluginInstallState {
    const NAME: &'static str = "plugin-manager/install-state";
    type Args = serde_json::Value;
}

/// Published as a plugin install job streams stdout/stderr log lines.
pub struct PluginInstallLog;

impl crate::Event for PluginInstallLog {
    const NAME: &'static str = "plugin-manager/install-log";
    type Args = serde_json::Value;
}

/// Published while a plugin update check/apply advances.
pub struct PluginUpdateState;

impl crate::Event for PluginUpdateState {
    const NAME: &'static str = "plugin-manager/update-state";
    type Args = serde_json::Value;
}

/// One manager invocation started or settled — upstream `plugin-manager/operation`.
///
/// Upstream delivers this with `parallel` so a slow subscriber cannot delay the management
/// result. This bus emits it: listeners still see the same record, and a missing subscriber
/// changes nothing about the result.
pub struct PluginOperation;

impl crate::Event for PluginOperation {
    const NAME: &'static str = "plugin-manager/operation";
    type Args = serde_json::Value;
}

/// One row in the profile a plugin entry may be addressed by.
///
/// Upstream's `readProfilePatches` output, reduced to the fields the address check reads. A profile
/// row is what a patch applies to: it names a plugin and the spec that loads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileRow {
    /// The row's identity, which becomes an entry's `patchId` when it matches.
    pub id: String,
    /// The plugin the row patches.
    pub name: String,
    /// The parent this row sits under. `include` is the root upstream compares against.
    pub parent: String,
}

/// One installed plugin, as `listPlugins` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The entry id, which is what a client addresses it by.
    pub entry_id: String,
    /// The package name.
    pub module_name: String,
    /// The loader's `options.id` for this entry -- the key a profile row is matched against.
    ///
    /// **Not the module name**, which is the mistake an earlier version of this struct made.
    /// Upstream matches `rows.filter(row => row.id === actual?.options.id)`: the row's id against the
    /// entry's *options* id, and only then compares `candidate.name !== entry.moduleName` as a
    /// separate check. Collapsing the two would make a row whose id happens to equal the module name
    /// match for the wrong reason.
    pub options_id: String,
}

/// Why an entry cannot be managed, when it cannot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// The harness manages this plugin, or it is the entry asking the question.
    ManagementRequired,
    /// No stable profile address: missing, ambiguous, misnamed, or not under the include root.
    Unaddressable,
}

impl ReadOnly {
    /// The wire spelling, matching upstream's discriminator.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ManagementRequired => "management-required",
            Self::Unaddressable => "unaddressable",
        }
    }
}

/// Resolves an entry's profile address, or says why it has none.
///
/// Upstream's four conditions, in the order its `||` chain evaluates them, so a caller that logged the
/// reason upstream would get the same one here:
///
/// 1. no row whose id matches the entry's `options.id`,
/// 2. more than one row claiming that id,
/// 3. the row's name disagreeing with the entry's module name,
/// 4. a parent that is not the include root.
///
/// Returns the row id, which is the `patchId` upstream reports on a manageable entry.
#[must_use]
pub fn address<'a>(entry: &Entry, rows: &'a [ProfileRow]) -> Option<&'a str> {
    let candidates: Vec<&ProfileRow> = rows
        .iter()
        .filter(|row| row.id == entry.options_id)
        .collect();
    if candidates.len() != 1 {
        return None;
    }
    let row = candidates[0];
    if row.name != entry.module_name {
        return None;
    }
    if row.parent != INCLUDE_ROOT {
        return None;
    }
    Some(row.id.as_str())
}

/// The parent name upstream compares against.
///
/// `actual?.parent.tree.ctx.fiber.entry?.id !== 'include'`: an entry not mounted under the include
/// root has no address a patch can name.
pub const INCLUDE_ROOT: &str = "include";

/// The plugins the harness manages itself.
///
/// Upstream's `PROTECTED_PLUGINS`, from `official-bundles`. Kept as a list because that is what it is:
/// a fixed set of names whose removal would break the harness, so a client is told "you cannot manage
/// this" rather than being allowed to try.
pub const PROTECTED: &[&str] = &[
    "@deepseek-ai/dsh",
    "@deepseek-ai/dsh-app-boot",
    "@deepseek-ai/dsh-boot",
    "@deepseek-ai/dsh-llm",
    "@deepseek-ai/dsh-session-controller",
];

/// One package this profile installed from a local directory.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct BundleRecord {
    /// Package name from `package.json`.
    name: String,
    /// Manifest version. Empty when the manifest names none.
    version: String,
    /// The spec the operator installed.
    spec: String,
    /// The package directory. A copied profile package, or the source when nothing was copied.
    directory: String,
    /// Whether `directory` is a copy this profile owns and may delete.
    copied: bool,
    /// The entry id `listPlugins` uses.
    entry_id: String,
    /// The package asked for a process restart, usually because it has a native build.
    #[serde(default)]
    native: bool,
    /// A Girder extension definition shipped in the package, loaded into the live profile.
    #[serde(default)]
    extension: Option<serde_json::Value>,
}

/// Installed entries, the profile rows that address them, and the bundles the installer recorded.
#[derive(Default)]
struct Inventory {
    entries: BTreeMap<String, Entry>,
    rows: Vec<ProfileRow>,
    bundles: Vec<BundleRecord>,
    /// The profile directory, when enablement was loaded from one.
    profile: Option<std::path::PathBuf>,
    /// `girder serve` lists the built-in web bundle and the document rows it mounts.
    document_builtins: bool,
}

/// Desired enablement, and the file it is read back from after a restart.
struct Enablement {
    /// Explicit choices. An entry that is absent is enabled, which is how a compile-time plugin starts.
    values: BTreeMap<String, bool>,
    /// Where a change is written. Absent in a process that only answers from memory.
    store: Option<std::path::PathBuf>,
    /// Exemptions kept in memory when no profile directory has been named.
    compatibility: crate::boot::install::CompatibilityFile,
}

impl Default for Enablement {
    fn default() -> Self {
        Self {
            values: BTreeMap::new(),
            store: None,
            compatibility: crate::boot::install::CompatibilityFile {
                exemptions: BTreeMap::new(),
                warnings: Vec::new(),
                rewritable: true,
            },
        }
    }
}

/// The entry registry.
#[derive(Default)]
pub struct Registry {
    inventory: std::sync::Mutex<Inventory>,
    owner: std::sync::Mutex<Option<String>>,
    enabled: std::sync::Mutex<Enablement>,
    jobs: std::sync::Mutex<InstallBook>,
    operations: std::sync::atomic::AtomicU64,
    live: std::sync::Mutex<crate::boot::plugin_runtime::LiveRuntime>,
    model_tools: std::sync::Mutex<Option<std::sync::Arc<crate::core::tools::ToolRegistry>>>,
    published: std::sync::Mutex<Vec<String>>,
    /// Empty means [`crate::boot::pnpm_host::configured_command`].
    pnpm_command: std::sync::Mutex<String>,
}

/// Installs this process has started, newest last.
#[derive(Default)]
struct InstallBook {
    jobs: Vec<InstallJob>,
    active: Option<String>,
}

struct InstallJob {
    id: String,
    stage: String,
    status: String,
    result: Option<serde_json::Value>,
    control: crate::boot::plugin_fetch::FetchControl,
    /// The caller supplied a request id, so progress events name this job.
    announce: bool,
    /// The registry this attempt asks, when the caller named one.
    registry: Option<String>,
}

impl Registry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The `pnpm` executable later installs and version listings run.
    ///
    /// Tests pass a missing path or a fixture script. An empty command restores the process default.
    pub fn set_pnpm_command(&self, command: impl Into<String>) {
        *self
            .pnpm_command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = command.into();
    }

    fn pnpm_command(&self) -> String {
        let command = self
            .pnpm_command
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if command.is_empty() {
            crate::boot::pnpm_host::configured_command()
        } else {
            command
        }
    }

    /// Adds one installed plugin.
    pub fn insert(&mut self, entry: Entry) {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .insert(entry.entry_id.clone(), entry);
    }

    /// Adds one profile row.
    pub fn push_row(&mut self, row: ProfileRow) {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .rows
            .push(row);
    }

    /// Mounts the document plugins `girder serve` actually runs, so the official plugin page can
    /// join `listBundles` rows with `listPlugins`.
    ///
    /// This is an inventory, not a Cordis loader: the three rows are `office-kit`, `skill-office`,
    /// and `tool-office`, with the upstream module names. Locale titles come from shipped JSON.
    pub fn mount_builtin_document(&mut self) {
        let mut inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inventory.document_builtins = true;
        for (entry_id, module_name) in crate::boot::plugin_meta::DOCUMENT_ROWS {
            inventory
                .entries
                .entry((*entry_id).to_owned())
                .or_insert(Entry {
                    entry_id: (*entry_id).to_owned(),
                    module_name: (*module_name).to_owned(),
                    options_id: (*entry_id).to_owned(),
                });
            if !inventory.rows.iter().any(|row| row.id == *entry_id) {
                inventory.rows.push(ProfileRow {
                    id: (*entry_id).to_owned(),
                    name: (*module_name).to_owned(),
                    parent: INCLUDE_ROOT.to_owned(),
                });
            }
        }
    }

    /// Loads enablement from `path` and writes later changes back there.
    ///
    /// A missing file is the first run. A file that is not the map this method writes is ignored,
    /// so a damaged record cannot turn every plugin off. `bundles.json` beside it is the installer's
    /// record; a damaged one is ignored rather than dropping plugins that were mounted in code.
    pub fn load_enablement(&mut self, path: impl Into<std::path::PathBuf>) {
        let path = path.into();
        let mut state = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(bytes) = std::fs::read(&path) {
            if let Ok(values) = serde_json::from_slice::<BTreeMap<String, bool>>(&bytes) {
                state.values = values;
            }
        }
        state.store = Some(path.clone());
        drop(state);
        let mut inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inventory.profile = path.parent().map(std::path::Path::to_path_buf);
        if let Some(dir) = &inventory.profile {
            if let Ok(bytes) = std::fs::read(dir.join("bundles.json")) {
                if let Ok(bundles) = serde_json::from_slice::<Vec<BundleRecord>>(&bytes) {
                    restore_bundles(&mut inventory, bundles);
                }
            }
        }
    }

    /// Records whether `id` should run, without announcing the change.
    ///
    /// A compiled entry has no module cache to replace, so a saved choice answers
    /// `restart-required`. A bundle this process loaded is started or stopped by
    /// [`Self::set_bundle_enabled`] instead, and [`Self::list`] reports that fiber.
    fn write_plugin_enabled(&self, id: &str, enabled: bool) -> serde_json::Value {
        let (entry, rows) = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(entry) = inventory.entries.get(id).cloned() else {
                return failed_enable(id, enabled, "unknown-plugin");
            };
            (entry, inventory.rows.clone())
        };
        if let Err(reason) = self.patch_id_with(&entry, &rows) {
            return failed_enable(id, enabled, reason.as_str());
        }
        let mut state = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = state.values.get(id).copied().unwrap_or(true);
        let changed = previous != enabled;
        if changed {
            if let Some(path) = state.store.clone() {
                let mut next = state.values.clone();
                next.insert(id.to_owned(), enabled);
                if let Err(error) = write_enablement(&path, &next) {
                    return serde_json::json!({
                        "changed": false,
                        "application": "failed",
                        "stage": "enable",
                        "target": id,
                        "enabled": enabled,
                        "error": { "code": "operation-error", "diagnostic": error },
                    });
                }
            }
            state.values.insert(id.to_owned(), enabled);
        }
        drop(state);
        let _ = self.persist_profile();
        serde_json::json!({
            "changed": changed,
            "application": "restart-required",
            "restartReason": "no-hmr",
            "stage": "enable",
            "target": id,
            "enabled": enabled,
        })
    }

    /// Records whether `id` should run and announces `plugin-manager/operation`.
    ///
    /// A compiled entry has no module cache to replace, so a saved choice answers
    /// `restart-required`.
    #[must_use]
    pub fn set_plugin_enabled(&self, id: &str, enabled: bool) -> serde_json::Value {
        let result = self.write_plugin_enabled(id, enabled);
        let known = result
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
            != Some("unknown-plugin");
        let target = known.then(|| operation_target("plugin", id)).flatten();
        self.publish_operation(
            "plugin",
            "enable",
            target.as_deref(),
            Some(enabled),
            None,
            &result,
        );
        result
    }

    /// The exemptions `listVersionExemptions` answers.
    ///
    /// A named profile is read from `compatibility.json` beside the enablement file. Without one,
    /// the answer is the grants recorded in this process.
    #[must_use]
    pub fn version_exemptions(&self) -> serde_json::Value {
        let state = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = compatibility_of(&state);
        serde_json::json!({
            "exemptions": file.exemptions,
            "warnings": file.warnings,
        })
    }

    /// The same exemptions as a map, for a caller that evaluates them rather than reports them.
    ///
    /// [`version_exemptions`](Self::version_exemptions) answers a client, so it serializes. The
    /// market listing *decides* with these — [`crate::boot::market_compat::compatibility_of`] takes
    /// exactly this type — and routing a decision through JSON and back would turn a typed map into
    /// a parse that can fail.
    #[must_use]
    pub fn version_exemption_table(&self) -> BTreeMap<String, Vec<String>> {
        let state = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        compatibility_of(&state).exemptions
    }

    /// Grants or revokes one exact package/runtime exemption, as `setVersionExemption` answers.
    ///
    /// A saved change waits for the next start. The running version is this crate's version, so a
    /// grant for any other runtime is refused rather than recorded.
    #[must_use]
    pub fn set_version_exemption(
        &self,
        package_version: &str,
        runtime_version: &str,
        enabled: bool,
        accept_risk: bool,
    ) -> serde_json::Value {
        let mut state = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = compatibility_of(&state);
        let before = file.exemptions.clone();
        let next = match crate::boot::install::update_profile_compatibility(
            &file,
            package_version,
            runtime_version,
            enabled,
            accept_risk,
            env!("CARGO_PKG_VERSION"),
        ) {
            Ok(next) => next,
            Err(error) => {
                drop(state);
                let failed = failed_exemption(package_version, enabled, &error.to_string());
                let (target, version) = exemption_identity(package_version, runtime_version);
                self.publish_operation(
                    "bundle",
                    "enable",
                    target.as_deref(),
                    Some(enabled),
                    version.as_deref(),
                    &failed,
                );
                return failed;
            }
        };
        let changed = next != before;
        if changed {
            if let Err(error) = store_compatibility(&mut state, &next) {
                drop(state);
                let failed = failed_exemption(package_version, enabled, &error);
                let (target, version) = exemption_identity(package_version, runtime_version);
                self.publish_operation(
                    "bundle",
                    "enable",
                    target.as_deref(),
                    Some(enabled),
                    version.as_deref(),
                    &failed,
                );
                return failed;
            }
        }
        drop(state);
        let result = serde_json::json!({
            "changed": changed,
            "application": "restart-required",
            "restartReason": "no-hmr",
            "stage": "enable",
            "target": package_version,
            "enabled": enabled,
        });
        let (target, version) = exemption_identity(package_version, runtime_version);
        self.publish_operation(
            "bundle",
            "enable",
            target.as_deref(),
            Some(enabled),
            version.as_deref(),
            &result,
        );
        result
    }

    /// Names the entry that is asking, so it reports itself as management-required.
    ///
    /// Upstream reads `ctx.fiber.entry?.id`: the plugin manager cannot manage the entry it belongs
    /// to, because doing so would unload itself mid-call.
    pub fn set_owner(&mut self, entry_id: impl Into<String>) {
        *self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(entry_id.into());
    }

    fn notify_changed(&self, reason: &str) {
        if !matches!(reason, "plugin" | "bundle" | "install" | "remove") {
            return;
        }
        if let Some(bus) = crate::session::event_bus() {
            // Upstream `PluginChange` is only `{ reason }`. Install and update progress travel on
            // their own events, and only while a request id is live.
            bus.emit::<PluginManagerChanged>(serde_json::json!({ "reason": reason }));
        }
    }

    fn publish_operation(
        &self,
        reason: &str,
        stage: &str,
        target: Option<&str>,
        enabled: Option<bool>,
        version: Option<&str>,
        result: &serde_json::Value,
    ) {
        self.notify_changed(reason);
        let Some(bus) = crate::session::event_bus() else {
            return;
        };
        let id = self
            .operations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let mut facts = serde_json::json!({
            "id": format!("op-{id}"),
            "time": utc_now(),
            "reason": reason,
            "stage": stage,
            "target": target,
            "phase": "started",
        });
        if let Some(enabled) = enabled {
            facts["enabled"] = serde_json::json!(enabled);
        }
        if let Some(version) = version.filter(|version| !version.is_empty() && version.len() <= 128)
        {
            facts["version"] = serde_json::json!(version);
        }
        bus.emit::<PluginOperation>(facts.clone());
        facts["time"] = serde_json::json!(utc_now());
        facts["phase"] = serde_json::json!("settled");
        if let Some(stage) = result.get("stage").and_then(serde_json::Value::as_str) {
            facts["stage"] = serde_json::json!(stage);
        }
        let settled_target = result
            .get("bundle")
            .and_then(serde_json::Value::as_str)
            .map(|bundle| install_operation_target(bundle))
            .unwrap_or_else(|| target.map(str::to_owned));
        facts["target"] = match settled_target {
            Some(value) => serde_json::Value::String(value),
            None => serde_json::Value::Null,
        };
        facts["application"] = result
            .get("application")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        facts["changed"] = result
            .get("changed")
            .cloned()
            .unwrap_or(serde_json::Value::Bool(false));
        if let Some(code) = result
            .pointer("/error/code")
            .and_then(serde_json::Value::as_str)
        {
            facts["errorCode"] = serde_json::json!(code);
        }
        if let Some(restart) = result
            .get("restartReason")
            .and_then(serde_json::Value::as_str)
        {
            facts["restartReason"] = serde_json::json!(restart);
        }
        if let Some(version) = result
            .get("version")
            .and_then(serde_json::Value::as_str)
            .filter(|version| !version.is_empty() && version.len() <= 128)
        {
            facts["version"] = serde_json::json!(version);
        }
        bus.emit::<PluginOperation>(facts);
    }

    /// Every entry, in id order so two runs agree.
    #[must_use]
    pub fn entries(&self) -> Vec<Entry> {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .values()
            .cloned()
            .collect()
    }

    /// The row a patch may address, when the entry is manageable.
    ///
    /// Returns `Ok(patch_id)` for a manageable entry and `Err(reason)` otherwise. The two checks run
    /// in upstream's order: protected first, because a protected entry is never addressable for
    /// management regardless of what the profile says.
    ///
    /// # Errors
    ///
    /// [`ReadOnly`] naming why.
    fn patch_id_with<'a>(
        &self,
        entry: &Entry,
        rows: &'a [ProfileRow],
    ) -> Result<&'a str, ReadOnly> {
        let owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if PROTECTED.contains(&entry.module_name.as_str())
            || owner.as_deref() == Some(entry.entry_id.as_str())
        {
            return Err(ReadOnly::ManagementRequired);
        }
        address(entry, rows).ok_or(ReadOnly::Unaddressable)
    }

    /// Renders every entry the way `listPlugins` answers.
    #[must_use]
    pub fn list(&self) -> Vec<serde_json::Value> {
        let owner = self
            .owner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let (entries, rows, directories) = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                inventory.entries.values().cloned().collect::<Vec<_>>(),
                inventory.rows.clone(),
                bundle_directories(&inventory),
            )
        };
        let enabled = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values
            .clone();
        entries
            .iter()
            .map(|entry| {
                let on = enabled.get(&entry.entry_id).copied().unwrap_or(true);
                let phase = self
                    .live
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .fiber_phase(&entry.entry_id);
                let mut row = serde_json::json!({
                    "entryId": entry.entry_id,
                    "moduleName": entry.module_name,
                    "enabled": on,
                    "fiberPhase": phase,
                });
                let manageable = if PROTECTED.contains(&entry.module_name.as_str())
                    || owner.as_deref() == Some(entry.entry_id.as_str())
                {
                    Err(ReadOnly::ManagementRequired)
                } else {
                    address(entry, &rows)
                        .map(str::to_owned)
                        .ok_or(ReadOnly::Unaddressable)
                };
                match manageable {
                    Ok(patch_id) => row["patchId"] = serde_json::json!(patch_id),
                    Err(reason) => row["readOnlyReason"] = serde_json::json!(reason.as_str()),
                }
                if let Some(meta) = meta_for_module(&entry.module_name, &directories) {
                    row["meta"] = meta;
                }
                row
            })
            .collect()
    }

    /// The bundles this profile installed, plus the built-in web bundle when `girder serve` mounted it.
    #[must_use]
    pub fn list_bundles(&self) -> Vec<serde_json::Value> {
        let inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let enabled = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut bundles = inventory.bundles.clone();
        bundles.sort_by(|left, right| left.name.cmp(&right.name));
        let directories = bundle_directories(&inventory);
        let mut listed: Vec<serde_json::Value> = bundles
            .into_iter()
            .map(|bundle| installed_bundle_json(&bundle, &enabled, &directories))
            .collect();
        if inventory.document_builtins
            && !listed.iter().any(|bundle| {
                bundle.get("name").and_then(serde_json::Value::as_str)
                    == Some(crate::boot::plugin_meta::WEB_APP_BUNDLE)
            })
        {
            listed.push(builtin_web_app_bundle(&enabled, &directories));
            listed.sort_by(|left, right| {
                left.get("name")
                    .and_then(serde_json::Value::as_str)
                    .cmp(&right.get("name").and_then(serde_json::Value::as_str))
            });
        }
        listed
    }

    fn document_builtins(&self) -> bool {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .document_builtins
    }

    /// The same bundles as the facts a market listing compares against.
    #[must_use]
    pub fn bundle_facts(&self) -> Vec<crate::boot::market_compat::BundleFacts> {
        self.inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bundles
            .iter()
            .map(|bundle| crate::boot::market_compat::BundleFacts {
                name: bundle.name.clone(),
                installed: true,
                availability: crate::boot::market_compat::BundleAvailability::Profile,
                version: (!bundle.version.is_empty()).then(|| bundle.version.clone()),
                update: None,
                source: Some(bundle.spec.clone()),
            })
            .collect()
    }

    /// Installs `spec` from a local directory.
    #[must_use]
    pub fn install_bundle(&self, spec: &str) -> serde_json::Value {
        self.install_request(spec, None, None, None)
    }

    /// Published versions newer than an installed registry package.
    ///
    /// A path or git install is `not-updatable` and does not spawn `pnpm`. A registry install runs
    /// `pnpm view`. A missing `pnpm` is `pnpm-missing` inside the refusal reason.
    #[must_use]
    pub fn list_published_versions(&self, name: &str) -> serde_json::Value {
        let (version, spec, profile) = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match inventory.bundles.iter().find(|bundle| bundle.name == name) {
                Some(bundle) => (
                    bundle.version.clone(),
                    bundle.spec.clone(),
                    inventory.profile.clone(),
                ),
                None => {
                    return serde_json::json!({
                        "status": "refused",
                        "problem": "not-updatable",
                        "reason": crate::boot::pnpm_host::refusal_reason(name, "not-installed"),
                        "attempts": [],
                    });
                }
            }
        };
        match crate::boot::pnpm_host::version_target(name, &version, &spec) {
            crate::boot::pnpm_host::VersionTarget::Refused(kind) => serde_json::json!({
                "status": "refused",
                "problem": "not-updatable",
                "reason": crate::boot::pnpm_host::refusal_reason(name, kind),
                "attempts": [],
            }),
            crate::boot::pnpm_host::VersionTarget::Registry { installed } => {
                let cwd = profile.unwrap_or_else(std::env::temp_dir);
                crate::boot::pnpm_host::list_versions(
                    &self.pnpm_command(),
                    &cwd,
                    name,
                    &installed,
                    None,
                    &self.version_exemption_table(),
                    env!("CARGO_PKG_VERSION"),
                )
            }
        }
    }

    /// Installs `spec`, recording a job `waitForInstall` and `cancelInstall` can see.
    ///
    /// A path is copied. A tarball is extracted, a git spec is cloned, and a registry spec is
    /// fetched when the version is exact or `latest`. The inventory updates immediately. A package
    /// that declares a native build stays `restart-required`; every other package is `applied`,
    /// and a `girder.extension` object in its manifest is part of the live profile.
    #[must_use]
    pub fn install_request(
        &self,
        spec: &str,
        request_id: Option<&str>,
        registry: Option<&str>,
        enabled: Option<bool>,
    ) -> serde_json::Value {
        self.install_request_approved(spec, request_id, registry, enabled, None)
    }

    /// [`install_request`](Self::install_request), and approve `approved` build scripts first.
    ///
    /// A name that is not still pending is `stale-approval` and `pnpm` does not run.
    #[must_use]
    pub fn install_request_approved(
        &self,
        spec: &str,
        request_id: Option<&str>,
        registry: Option<&str>,
        enabled: Option<bool>,
        approved: Option<&[String]>,
    ) -> serde_json::Value {
        let control = match self.open_job(spec, request_id, registry) {
            Ok(control) => control,
            Err(refusal) => return refusal,
        };
        let outcome = self.perform_install(spec, registry, enabled, approved, &control);
        self.finish_job(&control.id, &outcome);
        let version = outcome.get("version").and_then(serde_json::Value::as_str);
        self.publish_operation(
            "install",
            "install",
            operation_target("install", spec).as_deref(),
            Some(enabled != Some(false)),
            version,
            &outcome,
        );
        outcome
    }

    fn perform_install(
        &self,
        spec: &str,
        registry: Option<&str>,
        enabled: Option<bool>,
        approved: Option<&[String]>,
        control: &crate::boot::plugin_fetch::FetchControl,
    ) -> serde_json::Value {
        let parsed = match crate::boot::install::parse_install_spec(spec) {
            Ok(parsed) => parsed,
            Err(error) => return failed_install(spec, &error.reason),
        };
        let profile = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .profile
            .clone();
        if let Some(names) = approved
            && !names.is_empty()
        {
            let Some(dir) = profile.as_ref() else {
                return failed_coded(spec, "stale-approval");
            };
            if let Err(error) = crate::boot::pnpm_host::approve_builds(dir, names) {
                return failed_coded(spec, &error);
            }
        }
        self.set_stage(&control.id, "fetch");
        let materialized = match materialize_for_install(
            &parsed,
            spec,
            registry,
            &profile,
            &self.pnpm_command(),
            control,
        ) {
            Ok(materialized) => materialized,
            Err(error) => return failed_install(spec, &error),
        };
        let path = materialized.directory.display().to_string();
        self.set_stage(&control.id, "applying");
        if control.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            if let Some(cleanup) = &materialized.cleanup {
                let _ = std::fs::remove_dir_all(cleanup);
            }
            return failed_install(spec, "the install was cancelled");
        }
        let manifest = match read_bundle_manifest(std::path::Path::new(&path)) {
            Ok(manifest) => manifest,
            Err(error) => {
                if let Some(cleanup) = &materialized.cleanup {
                    let _ = std::fs::remove_dir_all(cleanup);
                }
                return failed_install(spec, &error);
            }
        };
        let mut inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inventory
            .bundles
            .iter()
            .any(|bundle| bundle.name == manifest.name)
            || inventory
                .entries
                .values()
                .any(|entry| entry.module_name == manifest.name)
        {
            if let Some(cleanup) = &materialized.cleanup {
                let _ = std::fs::remove_dir_all(cleanup);
            }
            return failed_install(spec, &format!("{} is already installed", manifest.name));
        }
        let (directory, copied) = match inventory.profile.clone() {
            Some(profile) => {
                let destination = profile.join("plugins").join(sanitize_name(&manifest.name));
                if destination.exists() {
                    if let Some(cleanup) = &materialized.cleanup {
                        let _ = std::fs::remove_dir_all(cleanup);
                    }
                    return failed_install(
                        spec,
                        &format!("the profile already has a directory for {}", manifest.name),
                    );
                }
                if let Err(error) = copy_package(std::path::Path::new(&path), &destination) {
                    let _ = std::fs::remove_dir_all(&destination);
                    if let Some(cleanup) = &materialized.cleanup {
                        let _ = std::fs::remove_dir_all(cleanup);
                    }
                    return failed_install(spec, &error);
                }
                (destination.display().to_string(), true)
            }
            None => (path.clone(), false),
        };
        let entry_id = manifest.name.clone();
        inventory.bundles.push(BundleRecord {
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            spec: spec.to_owned(),
            directory: directory.clone(),
            copied,
            entry_id: entry_id.clone(),
            native: manifest.native,
            extension: manifest.extension.clone(),
        });
        inventory.entries.insert(
            entry_id.clone(),
            Entry {
                entry_id: entry_id.clone(),
                module_name: manifest.name.clone(),
                options_id: entry_id.clone(),
            },
        );
        inventory.rows.push(ProfileRow {
            id: entry_id.clone(),
            name: manifest.name.clone(),
            parent: INCLUDE_ROOT.to_owned(),
        });
        if let Err(error) = {
            let enabled = self
                .enabled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            persist_bundles(&inventory, &enabled)
        } {
            inventory.bundles.pop();
            inventory.entries.remove(&entry_id);
            inventory.rows.pop();
            if let Some(cleanup) = &materialized.cleanup {
                let _ = std::fs::remove_dir_all(cleanup);
            }
            return failed_install(spec, &error);
        }
        drop(inventory);
        if enabled == Some(false) {
            let _ = self.write_plugin_enabled(&entry_id, false);
        }
        if let Some(cleanup) = &materialized.cleanup {
            let _ = std::fs::remove_dir_all(cleanup);
        }
        let outcome = if manifest.native {
            crate::boot::plugin_runtime::LoadOutcome::native()
        } else {
            self.live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mount(
                    &manifest.name,
                    std::path::Path::new(&directory),
                    manifest.extension.clone(),
                    enabled != Some(false),
                )
        };
        let application = outcome.application;
        let mut change = installed_change("install", &manifest.name, application, outcome.reason);
        change["bundle"] = serde_json::json!(manifest.name);
        if !manifest.version.is_empty() {
            change["version"] = serde_json::json!(manifest.version);
        }
        change["runtime"] = serde_json::json!(if outcome.loaded { "live" } else { "inventory" });
        change["hmr"] = serde_json::json!(outcome.application);
        change["generation"] = serde_json::json!(outcome.generation);
        change["modules"] = serde_json::json!(outcome.modules);
        change["execution"] = serde_json::json!(outcome.execution);
        change["tools"] = serde_json::json!(
            outcome
                .tools
                .iter()
                .map(|(name, description)| {
                    serde_json::json!({ "name": name, "description": description })
                })
                .collect::<Vec<_>>()
        );
        if let Some(diagnostic) = &outcome.diagnostic {
            change["error"] = serde_json::json!({
                "code": "plugin-start",
                "diagnostic": diagnostic,
            });
        }
        if let Some(extension) = manifest.extension {
            change["loaded"] = extension;
        }
        if let Some(names) = approved {
            change["approvedBuilds"] = serde_json::json!(names);
        }
        self.sync_tools();
        change["modelTools"] = serde_json::json!(self.published_names());
        change
    }

    /// Replaces one installed bundle. The answer is upstream `PluginUpdateResult`.
    ///
    /// `version` is the exact version `updateBundle` names. `spec` is the Git or path spec, when
    /// the caller has one; otherwise an exact `version` installs `name@version`. Without hot
    /// reload, the installed copy is removed before the target is installed, and a failed target
    /// is put back from the spec that was saved.
    #[must_use]
    pub fn update_bundle(
        &self,
        name: &str,
        version: Option<&str>,
        spec: Option<&str>,
    ) -> serde_json::Value {
        let (from, previous) = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match inventory.bundles.iter().find(|bundle| bundle.name == name) {
                Some(bundle) => (bundle.version.clone(), Some(bundle.spec.clone())),
                None => (String::new(), None),
            }
        };
        let version = version.unwrap_or("").trim();
        let spec = spec.map(str::trim).filter(|spec| !spec.is_empty());
        let to = if !version.is_empty() {
            version.to_owned()
        } else {
            spec.unwrap_or("").to_owned()
        };
        let refused = |step: &str, diagnostic: String| {
            serde_json::json!({
                "from": from,
                "to": to,
                "step": step,
                "result": {
                    "changed": false,
                    "application": "failed",
                    "stage": "install",
                    "target": name,
                    "error": { "code": "invalid-spec", "diagnostic": diagnostic },
                },
            })
        };
        if previous.is_none() {
            return refused(
                "check",
                format!("{name} is not a third-party package installed in this profile"),
            );
        }
        if !version.is_empty()
            && let (Some(installed), Some(next)) = (
                crate::boot::install::SemVer::parse(&from),
                crate::boot::install::SemVer::parse(version),
            )
            && next <= installed
        {
            return refused(
                "check",
                format!("{version} is not a version newer than the installed {from}"),
            );
        }
        let install_spec = if let Some(spec) = spec {
            match crate::boot::install::parse_install_spec(spec) {
                Ok(crate::boot::install::ParsedSpec::Path { path, .. }) => {
                    match read_bundle_manifest(std::path::Path::new(&path)) {
                        Ok(manifest) if manifest.name == name => {}
                        Ok(_) => {
                            return refused(
                                "check",
                                "the package directory names a different bundle".to_owned(),
                            );
                        }
                        Err(error) => return refused("check", error),
                    }
                }
                Ok(_) => {}
                Err(error) => return refused("check", error.reason),
            }
            spec.to_owned()
        } else if crate::boot::install::is_exact_plugin_version(version) {
            format!("{name}@{version}")
        } else {
            return refused(
                "check",
                "an update needs an exact version or a package spec".to_owned(),
            );
        };
        let removed = self.remove_bundle(name);
        if removed
            .get("application")
            .and_then(serde_json::Value::as_str)
            == Some("failed")
        {
            return serde_json::json!({
                "from": from,
                "to": to,
                "step": "remove",
                "result": removed,
            });
        }
        let installed = self.install_bundle(&install_spec);
        let mut answer = serde_json::json!({
            "from": from,
            "to": to,
            "step": "install",
            "result": installed,
        });
        if installed
            .get("application")
            .and_then(serde_json::Value::as_str)
            == Some("failed")
            && let Some(previous) = previous
        {
            answer["restore"] = self.install_bundle(&previous);
        }
        answer
    }

    /// Removes a bundle this profile installed. A compile-time entry is not one of those.
    #[must_use]
    pub fn remove_bundle(&self, name: &str) -> serde_json::Value {
        let mut inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(index) = inventory
            .bundles
            .iter()
            .position(|bundle| bundle.name == name)
        else {
            drop(inventory);
            let failed = failed_change(
                "remove",
                name,
                "code=not-installed; the profile has no such bundle",
            );
            self.publish_operation(
                "remove",
                "remove",
                operation_target("remove", name).as_deref(),
                None,
                None,
                &failed,
            );
            return failed;
        };
        let bundle = inventory.bundles.remove(index);
        inventory.entries.remove(&bundle.entry_id);
        inventory
            .rows
            .retain(|row| !(row.id == bundle.entry_id && row.name == bundle.name));
        if bundle.copied {
            let directory = std::path::PathBuf::from(&bundle.directory);
            if let Some(profile) = &inventory.profile {
                if directory.starts_with(profile.join("plugins")) {
                    let _ = std::fs::remove_dir_all(directory);
                }
            }
        }
        if let Err(error) = {
            let enabled = self
                .enabled
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            persist_bundles(&inventory, &enabled)
        } {
            return failed_change("remove", name, &error);
        }
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .unmount(name);
        self.sync_tools();
        let change = installed_change("remove", name, "applied", None);
        self.publish_operation(
            "remove",
            "remove",
            operation_target("remove", name).as_deref(),
            None,
            diagnostic_version(&bundle.version).as_deref(),
            &change,
        );
        change
    }

    /// Enables or disables one installed bundle. A name that is not a bundle stays `not-bundle`.
    #[must_use]
    pub fn set_bundle_enabled(&self, name: &str, enabled: bool) -> serde_json::Value {
        let entry_id = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inventory
                .bundles
                .iter()
                .find(|bundle| bundle.name == name)
                .map(|bundle| bundle.entry_id.clone())
        };
        let Some(entry_id) = entry_id else {
            let failed = serde_json::json!({
                "changed": false,
                "application": "failed",
                "stage": "enable",
                "target": name,
                "enabled": enabled,
                "error": { "code": "not-bundle" },
            });
            self.publish_operation(
                "bundle",
                "enable",
                operation_target("bundle", name).as_deref(),
                Some(enabled),
                None,
                &failed,
            );
            return failed;
        };
        let mut saved = self.write_plugin_enabled(&entry_id, enabled);
        if saved["application"] == "failed" {
            self.publish_operation(
                "bundle",
                "enable",
                operation_target("bundle", name).as_deref(),
                Some(enabled),
                None,
                &saved,
            );
            return saved;
        }
        let outcome = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_active(&entry_id, enabled);
        if let Some(outcome) = outcome {
            saved["application"] = serde_json::json!(outcome.application);
            saved["restartReason"] = match outcome.reason {
                Some(reason) => serde_json::Value::String(reason.to_owned()),
                None => serde_json::Value::Null,
            };
            saved["hmr"] = serde_json::json!(outcome.application);
            saved["generation"] = serde_json::json!(outcome.generation);
        }
        self.sync_tools();
        let version = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inventory
                .bundles
                .iter()
                .find(|bundle| bundle.name == name)
                .map(|bundle| bundle.version.clone())
        };
        self.publish_operation(
            "bundle",
            "enable",
            operation_target("bundle", name).as_deref(),
            Some(enabled),
            version.as_deref(),
            &saved,
        );
        saved
    }

    /// Re-reads loaded bundles and replaces modules whose source changed.
    ///
    /// `name` limits the reload to one bundle. A bundle the runtime never loaded answers
    /// `restart-required`, because there is no source to replace.
    #[must_use]
    pub fn reload_live(&self, name: Option<&str>) -> serde_json::Value {
        let outcome = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reload(name);
        let mut change = installed_change(
            "reload",
            name.unwrap_or("*"),
            outcome.application,
            outcome.reason,
        );
        change["runtime"] = serde_json::json!(if outcome.loaded { "live" } else { "inventory" });
        change["hmr"] = serde_json::json!(outcome.application);
        change["generation"] = serde_json::json!(outcome.generation);
        change["modules"] = serde_json::json!(outcome.modules);
        self.sync_tools();
        change
    }

    /// Scans loaded bundle directories and reloads the ones whose files changed.
    #[must_use]
    pub fn poll_plugins(&self) -> serde_json::Value {
        let outcome = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .poll();
        let mut change = installed_change("reload", "*", outcome.application, outcome.reason);
        change["hmr"] = serde_json::json!(outcome.application);
        change["generation"] = serde_json::json!(outcome.generation);
        change["execution"] = serde_json::json!(outcome.execution);
        self.sync_tools();
        change
    }

    /// Classifies one changed file and applies the reload that classification selects.
    #[must_use]
    pub fn note_plugin_change(&self, path: &str) -> serde_json::Value {
        let outcome = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_path(path);
        let mut change = installed_change("reload", path, outcome.application, outcome.reason);
        change["hmr"] = serde_json::json!(outcome.application);
        change["generation"] = serde_json::json!(outcome.generation);
        self.sync_tools();
        change
    }

    /// The live module cache: loaded fibers and the `file:` URLs they evaluate.
    #[must_use]
    pub fn live_snapshot(&self) -> serde_json::Value {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot()
    }

    /// Gives the model registry the tools `apply` registered.
    ///
    /// Later installs, reloads, and enablement changes replace that set. A tool is named
    /// `plugin__<plugin>__<tool>` and, when called, loads the entry in Node again and runs the
    /// function `registerTool` received.
    pub fn attach_tools(&self, tools: std::sync::Arc<crate::core::tools::ToolRegistry>) {
        *self
            .model_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tools);
        self.sync_tools();
    }

    /// Calls one tool an active plugin registered.
    ///
    /// # Errors
    ///
    /// The plugin is not active, the tool was not registered, or Node rejected the call.
    pub fn call_plugin_tool(
        &self,
        plugin: &str,
        tool: &str,
        args: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let entry = {
            let live = self
                .live
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            live.published_tools()
                .into_iter()
                .find(|item| item.plugin == plugin && item.name == tool)
                .map(|item| item.entry)
        };
        let Some(entry) = entry else {
            return Err(format!("`{plugin}` has no active tool `{tool}`"));
        };
        crate::boot::plugin_runtime::call_plugin_tool(&entry, tool, args)
    }

    /// The source of one loaded plugin entry.
    #[must_use]
    pub fn plugin_source(&self, name: &str) -> Option<String> {
        self.live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source_of(name)
    }

    fn published_names(&self) -> Vec<String> {
        self.published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn sync_tools(&self) {
        let Some(registry) = self
            .model_tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let tools = self
            .live
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .published_tools();
        let mut published = self
            .published
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for name in published.iter() {
            registry.remove(name);
        }
        published.clear();
        for tool in tools {
            let Some(wire) =
                crate::boot::plugin_runtime::plugin_tool_name(&tool.plugin, &tool.name)
            else {
                continue;
            };
            let entry = tool.entry.clone();
            let tool_name = tool.name.clone();
            let failed_name = wire.clone();
            let execute: crate::core::tools::ToolBody = std::sync::Arc::new(move |args, _ctx| {
                let entry = entry.clone();
                let tool_name = tool_name.clone();
                let failed_name = failed_name.clone();
                Box::pin(async move {
                    let join_name = failed_name.clone();
                    let value = tokio::task::spawn_blocking(move || {
                        crate::boot::plugin_runtime::call_plugin_tool(&entry, &tool_name, &args)
                    })
                    .await
                    .map_err(|error| crate::core::tools::ToolError::Failed {
                        tool: join_name,
                        message: error.to_string(),
                    })?
                    .map_err(|message| {
                        crate::core::tools::ToolError::Failed {
                            tool: failed_name,
                            message,
                        }
                    })?;
                    Ok(crate::core::tools::ToolResult::json(value))
                })
            });
            let description = if tool.description.is_empty() {
                format!("Tool `{}` from plugin `{}`.", tool.name, tool.plugin)
            } else {
                format!("{} (plugin `{}`).", tool.description, tool.plugin)
            };
            registry.register(
                crate::core::tools::ToolDefinition::new(
                    wire.clone(),
                    description,
                    serde_json::json!({
                        "type": "object",
                        "additionalProperties": true
                    }),
                    execute,
                )
                .with_call_kind(crate::core::presentation::CallKind::Other),
            );
            published.push(wire);
        }
    }

    /// A bundle's long description, as `readBundleDetail` answers.
    ///
    /// An installed bundle is read from its directory: the Markdown file its locale `meta.detail`
    /// names, otherwise its README. A bundle with neither answers `{status: none}`. Official
    /// bundles that are not installed are not fetched; this build has no npm file CDN client, so
    /// they also answer `none` rather than a document this process did not read.
    ///
    /// # Errors
    ///
    /// `plugin-manager/unknown-bundle` when `name` is not installed here, `plugin-manager/invalid-language`
    /// when `language` is not a language id, and `plugin-manager/detail-unavailable` when a named
    /// detail file cannot be read.
    pub fn bundle_detail(&self, name: &str, language: &str) -> Result<serde_json::Value, String> {
        let directory = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            inventory
                .bundles
                .iter()
                .find(|bundle| bundle.name == name)
                .map(|bundle| bundle.directory.clone())
        };
        let Some(directory) = directory else {
            if self.document_builtins() && name == crate::boot::plugin_meta::WEB_APP_BUNDLE {
                let _ = language_chain(language)?;
                return Ok(serde_json::json!({ "status": "none" }));
            }
            return Err(format!(
                "plugin-manager/unknown-bundle: No such bundle: {name}"
            ));
        };
        let languages = language_chain(language)?;
        let root = std::path::Path::new(&directory);
        read_bundle_document(name, root, &languages)
    }

    /// The composed profile: built-in entries first, then bundles this profile installed.
    #[must_use]
    pub fn profile(&self) -> serde_json::Value {
        let inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let enabled = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        serde_json::json!({ "layers": profile_layers(&inventory, &enabled) })
    }

    fn persist_profile(&self) -> Result<(), String> {
        let inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let enabled = self
            .enabled
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        persist_bundles(&inventory, &enabled)
    }

    /// The latest install, or the one named by `id`.
    #[must_use]
    pub fn install_job(&self, id: Option<&str>) -> Option<serde_json::Value> {
        let book = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let job = match id {
            Some(id) => book.jobs.iter().find(|job| job.id == id),
            None => book.jobs.last(),
        }?;
        Some(serde_json::json!({
            "id": job.id,
            "status": job.status,
            "stage": job.stage,
            "result": job.result.clone().unwrap_or(serde_json::Value::Null),
        }))
    }

    /// Asks one installation to stop. The answer is upstream `PluginInstallCancellation`.
    ///
    /// A missing id, a finished job, and an id this manager does not own are `not-running`. A job
    /// that has already started applying the bundle is `too-late`.
    #[must_use]
    pub fn cancel_install(&self, id: Option<&str>) -> serde_json::Value {
        let Some(id) = id.filter(|id| !id.is_empty()) else {
            return serde_json::json!({ "status": "not-running" });
        };
        let pid = {
            let book = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(job) = book.jobs.iter().find(|job| job.id == id) else {
                return serde_json::json!({ "status": "not-running" });
            };
            if job.status != "running" {
                return serde_json::json!({ "status": "not-running" });
            }
            if job.stage == "applying" {
                return serde_json::json!({ "status": "too-late" });
            }
            job.control
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let pid = job.control.pid.lock().ok().and_then(|mut slot| slot.take());
            pid
        };
        self.set_stage(id, "cancelling");
        if let Some(pid) = pid {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
        serde_json::json!({ "status": "cancelled" })
    }

    fn open_job(
        &self,
        spec: &str,
        request_id: Option<&str>,
        registry: Option<&str>,
    ) -> Result<crate::boot::plugin_fetch::FetchControl, serde_json::Value> {
        let mut book = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(active) = &book.active {
            return Err(failed_install(
                spec,
                &format!("an install is already running ({active})"),
            ));
        }
        let supplied = request_id.filter(|id| !id.is_empty()).map(str::to_owned);
        let id = supplied
            .clone()
            .unwrap_or_else(|| format!("install-{}", book.jobs.len() + 1));
        let control = crate::boot::plugin_fetch::FetchControl::idle(&id);
        book.active = Some(id.clone());
        book.jobs.push(InstallJob {
            id: id.clone(),
            stage: "resolve".to_owned(),
            status: "running".to_owned(),
            result: None,
            control: control.clone(),
            announce: supplied.is_some(),
            registry: registry.map(str::to_owned),
        });
        if book.jobs.len() > 32 {
            let overflow = book.jobs.len() - 32;
            book.jobs.drain(0..overflow);
        }
        Ok(control)
    }

    fn set_stage(&self, id: &str, stage: &str) {
        let announced = {
            let mut book = self
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(job) = book.jobs.iter_mut().find(|job| job.id == id) else {
                return;
            };
            job.stage = stage.to_owned();
            job.announce.then(|| job.registry.clone())
        };
        let Some(registry) = announced else {
            return;
        };
        let Some(bus) = crate::session::event_bus() else {
            return;
        };
        let (phase, attempt) = match stage {
            "fetch" => (
                "installing",
                Some(serde_json::json!({
                    "registry": registry,
                    "index": 1,
                    "total": 1,
                })),
            ),
            "applying" => ("applying", None),
            "cancelling" => ("cancelling", None),
            _ => return,
        };
        let mut body = serde_json::json!({ "requestId": id, "phase": phase });
        if let Some(attempt) = attempt {
            body["attempt"] = attempt;
        }
        bus.emit::<PluginInstallState>(body);
    }

    fn finish_job(&self, id: &str, outcome: &serde_json::Value) {
        let mut book = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if book.active.as_deref() == Some(id) {
            book.active = None;
        }
        if let Some(job) = book.jobs.iter_mut().find(|job| job.id == id) {
            let diagnostic = outcome
                .pointer("/error/diagnostic")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            job.status = if diagnostic.contains("cancelled") {
                "cancelled".to_owned()
            } else if outcome
                .get("application")
                .and_then(serde_json::Value::as_str)
                == Some("failed")
            {
                "failed".to_owned()
            } else {
                "done".to_owned()
            };
            job.stage = "done".to_owned();
            job.result = Some(outcome.clone());
        }
        drop(book);
    }
}

struct BundleManifest {
    name: String,
    version: String,
    native: bool,
    extension: Option<serde_json::Value>,
}

fn bundle_directories(inventory: &Inventory) -> BTreeMap<String, std::path::PathBuf> {
    inventory
        .bundles
        .iter()
        .map(|bundle| {
            (
                bundle.name.clone(),
                std::path::PathBuf::from(&bundle.directory),
            )
        })
        .collect()
}

fn meta_for_module(
    module_name: &str,
    directories: &BTreeMap<String, std::path::PathBuf>,
) -> Option<serde_json::Value> {
    let package = crate::boot::plugin_meta::bare_package_name(module_name).unwrap_or(module_name);
    let directory = directories
        .get(module_name)
        .or_else(|| directories.get(package))
        .map(std::path::PathBuf::as_path);
    crate::boot::plugin_meta::plugin_meta(module_name, directory)
}

fn installed_bundle_json(
    bundle: &BundleRecord,
    enabled: &Enablement,
    directories: &BTreeMap<String, std::path::PathBuf>,
) -> serde_json::Value {
    let directory = std::path::Path::new(&bundle.directory);
    let rows = crate::boot::plugin_meta::bundle_rows(directory, &bundle.name, &bundle.entry_id)
        .into_iter()
        .map(|(row_id, module_name)| {
            let mut row = serde_json::json!({
                "rowId": row_id,
                "moduleName": module_name,
                "entryId": bundle.entry_id,
            });
            if let Some(meta) = meta_for_module(&module_name, directories) {
                row["meta"] = meta;
            }
            row
        })
        .collect::<Vec<_>>();
    let mut listed = serde_json::json!({
        "name": bundle.name,
        "version": bundle.version,
        "installed": true,
        "enabled": enabled.values.get(&bundle.entry_id).copied().unwrap_or(true),
        "source": bundle.spec,
        "availability": "profile",
        "official": false,
        "optional": false,
        "removable": true,
        "rows": rows,
        "overrides": [],
    });
    if let Some(meta) = meta_for_module(&bundle.name, directories) {
        listed["meta"] = meta;
    }
    listed
}

fn builtin_web_app_bundle(
    enabled: &Enablement,
    directories: &BTreeMap<String, std::path::PathBuf>,
) -> serde_json::Value {
    let rows = crate::boot::plugin_meta::DOCUMENT_ROWS
        .iter()
        .map(|(row_id, module_name)| {
            let mut row = serde_json::json!({
                "rowId": row_id,
                "moduleName": module_name,
                "entryId": row_id,
            });
            if let Some(meta) = meta_for_module(module_name, directories) {
                row["meta"] = meta;
            }
            row
        })
        .collect::<Vec<_>>();
    let mut listed = serde_json::json!({
        "name": crate::boot::plugin_meta::WEB_APP_BUNDLE,
        "version": crate::boot::plugin_meta::builtin_version(crate::boot::plugin_meta::WEB_APP_BUNDLE)
            .unwrap_or(""),
        "installed": true,
        "enabled": enabled
            .values
            .get(crate::boot::plugin_meta::WEB_APP_BUNDLE)
            .copied()
            .unwrap_or(true),
        "availability": "installation",
        "official": true,
        "optional": false,
        "removable": false,
        "readOnlyReason": "management-required",
        "rows": rows,
        "overrides": [],
    });
    if let Some(description) =
        crate::boot::plugin_meta::builtin_description(crate::boot::plugin_meta::WEB_APP_BUNDLE)
    {
        listed["description"] = serde_json::json!(description);
    }
    if let Some(meta) = meta_for_module(crate::boot::plugin_meta::WEB_APP_BUNDLE, directories) {
        listed["meta"] = meta;
    }
    listed
}

fn restore_bundles(inventory: &mut Inventory, bundles: Vec<BundleRecord>) {
    for bundle in bundles {
        inventory.entries.insert(
            bundle.entry_id.clone(),
            Entry {
                entry_id: bundle.entry_id.clone(),
                module_name: bundle.name.clone(),
                options_id: bundle.entry_id.clone(),
            },
        );
        inventory.rows.push(ProfileRow {
            id: bundle.entry_id.clone(),
            name: bundle.name.clone(),
            parent: INCLUDE_ROOT.to_owned(),
        });
        inventory.bundles.push(bundle);
    }
}

fn read_bundle_manifest(directory: &std::path::Path) -> Result<BundleManifest, String> {
    if !directory.is_dir() {
        return Err("the path is not a package directory".to_owned());
    }
    let manifest = directory.join("package.json");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|error| format!("no readable package.json at the path: {error}"))?;
    if text.len() > 1_048_576 {
        return Err("the manifest is larger than 1MiB".to_owned());
    }
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("no readable package.json at the path: {error}"))?;
    let name = value
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| "the package.json names no package".to_owned())?;
    if PROTECTED.contains(&name) {
        return Err(format!("{name} is managed by the harness"));
    }
    let bundle = value
        .get("dsh")
        .and_then(|dsh| dsh.get("bundle"))
        .and_then(serde_json::Value::as_object)
        .is_some();
    if !bundle {
        return Err(format!("{name} declares no dsh.bundle"));
    }
    let native = value
        .pointer("/dsh/bundle/native")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok(BundleManifest {
        name: name.to_owned(),
        version: value
            .get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned(),
        native,
        extension: value
            .get("girder")
            .and_then(|girder| girder.get("extension"))
            .cloned(),
    })
}

fn copy_package(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| error.to_string())?;
    let mut copied = 0_usize;
    copy_tree(from, to, &mut copied)
}

fn copy_tree(
    from: &std::path::Path,
    to: &std::path::Path,
    copied: &mut usize,
) -> Result<(), String> {
    for entry in std::fs::read_dir(from).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let label = name.to_string_lossy();
        if label == "node_modules" || label == ".git" {
            continue;
        }
        let kind = entry.file_type().map_err(|error| error.to_string())?;
        if kind.is_symlink() {
            continue;
        }
        *copied += 1;
        if *copied > 128 {
            return Err("the package has more than 128 files".to_owned());
        }
        let target = to.join(&name);
        if kind.is_dir() {
            std::fs::create_dir_all(&target).map_err(|error| error.to_string())?;
            copy_tree(&entry.path(), &target, copied)?;
        } else {
            let metadata = entry.metadata().map_err(|error| error.to_string())?;
            if metadata.len() > 1_048_576 {
                return Err(format!("{label} is larger than 1MiB"));
            }
            std::fs::copy(entry.path(), &target).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn persist_bundles(inventory: &Inventory, enabled: &Enablement) -> Result<(), String> {
    let Some(dir) = &inventory.profile else {
        return Ok(());
    };
    let body = serde_json::to_vec_pretty(&inventory.bundles).map_err(|error| error.to_string())?;
    write_private(&dir.join("bundles.json"), &body)?;
    let profile = serde_json::json!({ "layers": profile_layers(inventory, enabled) });
    let rendered = serde_json::to_vec_pretty(&profile).map_err(|error| error.to_string())?;
    write_private(&dir.join("profile.json"), &rendered)
}

fn profile_layers(inventory: &Inventory, enabled: &Enablement) -> Vec<serde_json::Value> {
    let mut layers = Vec::new();
    for entry in inventory.entries.values() {
        if inventory
            .bundles
            .iter()
            .any(|bundle| bundle.entry_id == entry.entry_id)
        {
            continue;
        }
        layers.push(serde_json::json!({
            "name": entry.module_name,
            "source": "builtin",
            "enabled": enabled.values.get(&entry.entry_id).copied().unwrap_or(true),
        }));
    }
    for bundle in &inventory.bundles {
        layers.push(serde_json::json!({
            "name": bundle.name,
            "version": bundle.version,
            "spec": bundle.spec,
            "source": "profile",
            "enabled": enabled.values.get(&bundle.entry_id).copied().unwrap_or(true),
            "extension": bundle.extension,
        }));
    }
    layers
}

fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn installed_change(
    stage: &str,
    target: &str,
    application: &str,
    reason: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "changed": true,
        "application": application,
        "restartReason": if application == "restart-required" {
            serde_json::Value::String(reason.unwrap_or("native-bundle").to_owned())
        } else {
            serde_json::Value::Null
        },
        "stage": stage,
        "target": target,
    })
}

fn failed_install(target: &str, diagnostic: &str) -> serde_json::Value {
    failed_change("install", target, diagnostic)
}

fn failed_coded(target: &str, code: &str) -> serde_json::Value {
    serde_json::json!({
        "changed": false,
        "application": "failed",
        "stage": "install",
        "target": target,
        "error": { "code": code },
    })
}

fn is_file_registry(registry: Option<&str>) -> bool {
    registry.is_some_and(|url| url.starts_with("file:"))
}

fn materialize_for_install(
    parsed: &crate::boot::install::ParsedSpec,
    spec: &str,
    registry: Option<&str>,
    profile: &Option<std::path::PathBuf>,
    command: &str,
    control: &crate::boot::plugin_fetch::FetchControl,
) -> Result<crate::boot::plugin_fetch::Materialized, String> {
    if let crate::boot::install::ParsedSpec::Registry { name, .. } = parsed
        && !is_file_registry(registry)
    {
        let cwd = profile.clone().unwrap_or_else(std::env::temp_dir);
        let added = crate::boot::pnpm_host::add_package(command, &cwd, spec, name, registry)?;
        return Ok(crate::boot::plugin_fetch::Materialized {
            directory: added.directory,
            cleanup: None,
        });
    }
    crate::boot::plugin_fetch::materialize(parsed, registry, control)
}

#[derive(Clone)]
struct InstalledDetail {
    bundle: String,
    root: std::path::PathBuf,
    markdown: String,
}

fn bundle_documents() -> &'static std::sync::Mutex<BTreeMap<String, InstalledDetail>> {
    static DOCS: std::sync::OnceLock<std::sync::Mutex<BTreeMap<String, InstalledDetail>>> =
        std::sync::OnceLock::new();
    DOCS.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

fn remember_bundle_document(bundle: &str, root: &std::path::Path, markdown: &str) -> String {
    let id = crate::boot::market_net::document_id(&format!("bundle:{bundle}"), markdown);
    if let Ok(mut docs) = bundle_documents().lock() {
        docs.insert(
            id.clone(),
            InstalledDetail {
                bundle: bundle.to_owned(),
                root: root.to_path_buf(),
                markdown: markdown.to_owned(),
            },
        );
    }
    id
}

/// An image beside an installed bundle's detail document.
///
/// `None` means this process has not read that document. A known document with a missing image is
/// 404.
#[must_use]
pub fn published_bundle_image(
    bundle: &str,
    document: &str,
    destination: &str,
) -> Option<crate::boot::market_net::DetailImageHttp> {
    let record = bundle_documents().lock().ok()?.get(document)?.clone();
    if record.bundle != bundle {
        return None;
    }
    Some(crate::boot::market_net::local_detail_image(
        &record.root,
        &record.markdown,
        destination,
    ))
}

fn failed_change(stage: &str, target: &str, diagnostic: &str) -> serde_json::Value {
    serde_json::json!({
        "changed": false,
        "application": "failed",
        "stage": stage,
        "target": target,
        "error": { "code": "operation-error", "diagnostic": diagnostic },
    })
}

fn compatibility_of(state: &Enablement) -> crate::boot::install::CompatibilityFile {
    match profile_dir(state) {
        Some(dir) => crate::boot::install::read_profile_compatibility(&dir),
        None => state.compatibility.clone(),
    }
}

fn profile_dir(state: &Enablement) -> Option<std::path::PathBuf> {
    state
        .store
        .as_ref()
        .and_then(|path| path.parent())
        .map(std::path::Path::to_path_buf)
        .filter(|dir| !dir.as_os_str().is_empty())
}

fn store_compatibility(
    state: &mut Enablement,
    exemptions: &BTreeMap<String, Vec<String>>,
) -> Result<(), String> {
    if let Some(dir) = profile_dir(state) {
        let path = dir.join(crate::boot::install::PROFILE_COMPATIBILITY_FILENAME);
        let body = crate::boot::install::render_compatibility(exemptions);
        return write_private(&path, body.as_bytes());
    }
    state.compatibility.exemptions = exemptions.clone();
    state.compatibility.warnings.clear();
    state.compatibility.rewritable = true;
    Ok(())
}

fn write_private(path: &std::path::Path, body: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| error.to_string())?;
        use std::io::Write;
        file.write_all(body).map_err(|error| error.to_string())?;
        file.sync_all().map_err(|error| error.to_string())?;
    }
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

fn operation_target(reason: &str, target: &str) -> Option<String> {
    if reason == "plugin" {
        return (target.len() <= 256).then(|| target.to_owned());
    }
    let name = install_operation_target(target)?;
    if reason == "install" || name == target {
        Some(name)
    } else {
        None
    }
}

fn install_operation_target(spec: &str) -> Option<String> {
    match crate::boot::install::parse_install_spec(spec) {
        Ok(crate::boot::install::ParsedSpec::Registry { name, .. }) => Some(name),
        _ => None,
    }
}

fn exemption_identity(
    package_version: &str,
    runtime_version: &str,
) -> (Option<String>, Option<String>) {
    if crate::boot::install::validate_plugin_version_exemption(package_version, runtime_version)
        .is_err()
    {
        return (None, None);
    }
    let Some(separator) = package_version.rfind('@') else {
        return (None, None);
    };
    (
        install_operation_target(&package_version[..separator]),
        diagnostic_version(&package_version[separator + 1..]),
    )
}

fn diagnostic_version(value: &str) -> Option<String> {
    (!value.is_empty() && value.len() <= 128).then(|| value.to_owned())
}

fn utc_now() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0);
    utc_millis(millis)
}

pub(crate) fn utc_millis(millis: u64) -> String {
    let secs = millis / 1000;
    let ms = millis % 1000;
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let hour = tod / 3600;
    let minute = (tod % 3600) / 60;
    let second = tod % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

const DETAIL_MAX_BYTES: u64 = 1024 * 1024;

pub(crate) fn language_chain(language: &str) -> Result<Vec<String>, String> {
    let id = language.to_ascii_lowercase();
    if !is_language_id(&id) {
        return Err(format!(
            "plugin-manager/invalid-language: Not a language id: {language}"
        ));
    }
    let parts: Vec<&str> = id.split('-').collect();
    let mut chain = Vec::new();
    for length in (1..=parts.len()).rev() {
        let item = parts[..length].join("-");
        if !chain.contains(&item) {
            chain.push(item);
        }
    }
    if !chain.iter().any(|item| item == "en") {
        chain.push("en".to_owned());
    }
    Ok(chain)
}

fn is_language_id(id: &str) -> bool {
    let mut segments = id.split('-');
    let Some(first) = segments.next() else {
        return false;
    };
    if !(2..=8).contains(&first.len()) || !first.chars().all(|ch| ch.is_ascii_lowercase()) {
        return false;
    }
    segments.all(|segment| {
        (1..=8).contains(&segment.len())
            && segment
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    })
}

fn read_bundle_document(
    bundle: &str,
    root: &std::path::Path,
    languages: &[String],
) -> Result<serde_json::Value, String> {
    if let Some(path) = locale_detail(root, languages)? {
        let bytes = read_inside(root, &path, DETAIL_MAX_BYTES)?.ok_or_else(|| {
            format!(
                "plugin-manager/detail-unavailable: {path}, named by meta.detail, does not exist"
            )
        })?;
        return Ok(found_bundle_document(bundle, root, &path, "locale", &bytes));
    }
    if let Some((path, bytes)) = readme_of(root)? {
        return Ok(found_bundle_document(bundle, root, &path, "readme", &bytes));
    }
    Ok(serde_json::json!({ "status": "none" }))
}

fn found_bundle_document(
    bundle: &str,
    root: &std::path::Path,
    path: &str,
    origin: &str,
    bytes: &[u8],
) -> serde_json::Value {
    let document = remember_bundle_document(bundle, root, path);
    serde_json::json!({
        "status": "found",
        "origin": origin,
        "path": path,
        "markdown": markdown_of(bytes),
        "document": document,
    })
}

fn locale_detail(root: &std::path::Path, languages: &[String]) -> Result<Option<String>, String> {
    for language in languages {
        let mut names = vec![language.clone()];
        let parts: Vec<&str> = language.split('-').collect();
        if parts.len() == 2
            && (2..=3).contains(&parts[0].len())
            && parts[1].len() == 2
            && parts[1].chars().all(|ch| ch.is_ascii_lowercase())
        {
            names.push(format!("{}-{}", parts[0], parts[1].to_ascii_uppercase()));
        }
        names.dedup();
        for name in names {
            let relative = format!("locale/{name}.json");
            let Some(bytes) = read_inside(root, &relative, DETAIL_MAX_BYTES)? else {
                continue;
            };
            let text = String::from_utf8_lossy(&bytes);
            let value: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                format!("plugin-manager/detail-unavailable: {relative}: {error}")
            })?;
            let detail = value.get("meta").and_then(|meta| meta.get("detail"));
            if detail.is_none() {
                break;
            }
            return Ok(Some(detail_path(detail.unwrap(), &relative)?));
        }
    }
    Ok(None)
}

fn detail_path(value: &serde_json::Value, label: &str) -> Result<String, String> {
    let Some(path) = value.as_str().filter(|path| !path.trim().is_empty()) else {
        return Err(format!(
            "plugin-manager/detail-unavailable: {label}: meta.detail must be a non-empty string"
        ));
    };
    let scheme = path.split_once(':').is_some_and(|(head, _)| {
        !head.is_empty()
            && head
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic())
            && head
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.'))
    });
    if path.contains('\\')
        || scheme
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || !path.rsplit('.').next().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
        })
    {
        return Err(format!(
            "plugin-manager/detail-unavailable: {label}: meta.detail must be a relative Markdown path inside the package"
        ));
    }
    Ok(path.to_owned())
}

fn readme_of(root: &std::path::Path) -> Result<Option<(String, Vec<u8>)>, String> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return Ok(None),
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() || file_type.is_symlink() {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    let Some(name) = readme_name(&names) else {
        return Ok(None);
    };
    Ok(read_inside(root, &name, DETAIL_MAX_BYTES)?.map(|bytes| (name, bytes)))
}

fn readme_name(names: &[String]) -> Option<String> {
    const ORDER: [&str; 5] = [
        "README.md",
        "readme.md",
        "Readme.md",
        "README.markdown",
        "README",
    ];
    let mut matches: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            lower == "readme" || lower == "readme.md" || lower == "readme.markdown"
        })
        .collect();
    matches.sort_by(|left, right| {
        let rank = |name: &str| {
            ORDER
                .iter()
                .position(|item| *item == name)
                .unwrap_or(ORDER.len())
        };
        rank(left).cmp(&rank(right)).then_with(|| left.cmp(right))
    });
    matches.first().map(|name| (*name).to_owned())
}

fn read_inside(
    root: &std::path::Path,
    relative: &str,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, String> {
    if relative.contains('\\') || relative.split('/').any(|segment| segment == "..") {
        return Ok(None);
    }
    let path = root.join(relative);
    let Ok(root_real) = root.canonicalize() else {
        return Ok(None);
    };
    let Ok(file_real) = path.canonicalize() else {
        return Ok(None);
    };
    if !file_real.starts_with(&root_real) {
        return Ok(None);
    }
    let Ok(info) = std::fs::metadata(&file_real) else {
        return Ok(None);
    };
    if !info.is_file() {
        return Ok(None);
    }
    if info.len() > max_bytes {
        return Err(format!(
            "plugin-manager/detail-unavailable: {relative} exceeds {max_bytes} bytes"
        ));
    }
    let bytes = std::fs::read(&file_real)
        .map_err(|error| format!("plugin-manager/detail-unavailable: {relative}: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "plugin-manager/detail-unavailable: {relative} exceeds {max_bytes} bytes"
        ));
    }
    Ok(Some(bytes))
}

fn markdown_of(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Some(rest) = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))
    else {
        return text.to_owned();
    };
    let newline = if text.starts_with("---\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let marker = format!("{newline}---");
    let Some(index) = rest.find(&marker) else {
        return text.to_owned();
    };
    let mut after = &rest[index + marker.len()..];
    let spaces = after.len() - after.trim_start_matches([' ', '\t']).len();
    after = &after[spaces..];
    if let Some(body) = after.strip_prefix("\r\n") {
        return body.to_owned();
    }
    if let Some(body) = after.strip_prefix('\n') {
        return body.to_owned();
    }
    if after.is_empty() {
        return String::new();
    }
    text.to_owned()
}

fn failed_exemption(target: &str, enabled: bool, diagnostic: &str) -> serde_json::Value {
    serde_json::json!({
        "changed": false,
        "application": "failed",
        "stage": "enable",
        "target": target,
        "enabled": enabled,
        "error": { "code": "operation-error", "diagnostic": diagnostic },
    })
}

fn failed_enable(id: &str, enabled: bool, code: &str) -> serde_json::Value {
    serde_json::json!({
        "changed": false,
        "application": "failed",
        "stage": "enable",
        "target": id,
        "enabled": enabled,
        "error": { "code": code },
    })
}

fn write_enablement(path: &std::path::Path, values: &BTreeMap<String, bool>) -> Result<(), String> {
    let body = serde_json::to_vec_pretty(values).map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension("json.tmp");
    std::fs::write(&temporary, body).map_err(|error| error.to_string())?;
    std::fs::rename(&temporary, path).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An entry whose options id equals its module name, which is the ordinary case: a plugin
    /// mounted under the name it was installed as.
    fn entry(id: &str, module: &str) -> Entry {
        Entry {
            entry_id: id.to_owned(),
            module_name: module.to_owned(),
            options_id: module.to_owned(),
        }
    }

    fn row(id: &str, name: &str, parent: &str) -> ProfileRow {
        ProfileRow {
            id: id.to_owned(),
            name: name.to_owned(),
            parent: parent.to_owned(),
        }
    }

    #[test]
    fn a_protected_plugin_is_management_required() {
        // Checked before the address, because a protected entry is never manageable regardless of
        // what the profile says.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "@deepseek-ai/dsh"));
        let listed = registry.list();
        assert_eq!(listed[0]["readOnlyReason"], "management-required");
    }

    #[test]
    fn the_entry_asking_cannot_manage_itself() {
        // Upstream reads `ctx.fiber.entry?.id`: managing yourself would unload yourself mid-call.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("r1", "some-plugin", INCLUDE_ROOT));
        registry.set_owner("e1");
        assert_eq!(registry.list()[0]["readOnlyReason"], "management-required");
    }

    #[test]
    fn a_matching_row_under_the_include_root_is_addressable() {
        // A profile row's id is what a patch names, and `options.id` is that same value -- upstream
        // matches `row.id === actual?.options.id`. The row's id is therefore the plugin's options id,
        // not an arbitrary label.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("some-plugin", "some-plugin", INCLUDE_ROOT));
        assert_eq!(registry.list()[0]["patchId"], "some-plugin");
    }

    #[test]
    fn a_row_whose_id_is_not_the_options_id_does_not_match() {
        // The bug an earlier version of this module had: matching the row by module name instead of
        // by the entry's `options.id`, which would address a plugin for the wrong reason.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("r1", "some-plugin", INCLUDE_ROOT));
        assert_eq!(registry.list()[0]["readOnlyReason"], "unaddressable");
    }

    #[test]
    fn two_rows_claiming_one_name_is_unaddressable() {
        // Ambiguity: a patch that named either row would be a guess.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("r1", "some-plugin", INCLUDE_ROOT));
        registry.push_row(row("r2", "some-plugin", INCLUDE_ROOT));
        assert_eq!(registry.list()[0]["readOnlyReason"], "unaddressable");
    }

    #[test]
    fn a_missing_row_is_unaddressable() {
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        assert_eq!(registry.list()[0]["readOnlyReason"], "unaddressable");
    }

    #[test]
    fn a_misnamed_row_is_unaddressable() {
        // A row whose name disagrees with the installed module would address the wrong plugin.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("r1", "another-plugin", INCLUDE_ROOT));
        assert_eq!(registry.list()[0]["readOnlyReason"], "unaddressable");
    }

    #[test]
    fn a_row_outside_the_include_root_is_unaddressable() {
        // `parent !== 'include'`: an entry not mounted at the root has no address a patch can name.
        let mut registry = Registry::new();
        registry.insert(entry("e1", "some-plugin"));
        registry.push_row(row("r1", "some-plugin", "nested"));
        assert_eq!(registry.list()[0]["readOnlyReason"], "unaddressable");
    }

    #[test]
    fn entries_are_listed_in_id_order() {
        // Two runs of the same registry must answer the same order.
        let mut registry = Registry::new();
        registry.insert(entry("b", "b"));
        registry.insert(entry("a", "a"));
        let ids: Vec<String> = registry
            .entries()
            .into_iter()
            .map(|entry| entry.entry_id)
            .collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    fn manageable(id: &str) -> Registry {
        let mut registry = Registry::new();
        registry.insert(entry(id, "some-plugin"));
        registry.push_row(row("some-plugin", "some-plugin", INCLUDE_ROOT));
        registry
    }

    #[test]
    fn disabling_a_plugin_is_saved_and_listed() {
        let registry = manageable("e1");
        let first = registry.set_plugin_enabled("e1", false);
        assert_eq!(first["changed"], true);
        assert_eq!(first["application"], "restart-required");
        assert_eq!(first["restartReason"], "no-hmr");
        assert_eq!(first["enabled"], false);
        assert_eq!(registry.list()[0]["enabled"], false);

        let again = registry.set_plugin_enabled("e1", false);
        assert_eq!(again["changed"], false);
        assert_eq!(again["application"], "restart-required");

        let restored = registry.set_plugin_enabled("e1", true);
        assert_eq!(restored["changed"], true);
        assert_eq!(registry.list()[0]["enabled"], true);
    }

    #[test]
    fn an_unknown_or_protected_plugin_is_not_changed() {
        let registry = manageable("e1");
        let missing = registry.set_plugin_enabled("missing", false);
        assert_eq!(missing["application"], "failed");
        assert_eq!(missing["error"]["code"], "unknown-plugin");

        let mut protected = Registry::new();
        protected.insert(entry("core", "@deepseek-ai/dsh"));
        let refused = protected.set_plugin_enabled("core", false);
        assert_eq!(refused["error"]["code"], "management-required");
        assert_eq!(protected.list()[0]["enabled"], true);
    }

    #[test]
    fn enablement_survives_a_new_registry() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-enable-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("plugin-enablement.json");
        let mut registry = manageable("e1");
        registry.load_enablement(&path);
        assert_eq!(registry.set_plugin_enabled("e1", false)["changed"], true);

        let mut restored = manageable("e1");
        restored.load_enablement(&path);
        assert_eq!(restored.list()[0]["enabled"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_version_exemption_needs_consent_and_this_runtime() {
        let runtime = env!("CARGO_PKG_VERSION");
        let registry = Registry::new();
        let refused = registry.set_version_exemption("some-plugin@1.2.3", runtime, true, false);
        assert_eq!(refused["application"], "failed");
        assert!(
            refused["error"]["diagnostic"]
                .as_str()
                .unwrap_or_default()
                .contains("acceptRisk"),
            "{refused}"
        );
        let stale = registry.set_version_exemption("some-plugin@1.2.3", "9.9.9", true, true);
        assert!(
            stale["error"]["diagnostic"]
                .as_str()
                .unwrap_or_default()
                .contains("9.9.9"),
            "{stale}"
        );
        let granted = registry.set_version_exemption("some-plugin@1.2.3", runtime, true, true);
        assert_eq!(granted["changed"], true);
        assert_eq!(granted["application"], "restart-required");
        assert_eq!(granted["restartReason"], "no-hmr");
        assert_eq!(
            registry.version_exemptions()["exemptions"]["some-plugin@1.2.3"][0],
            runtime
        );
        assert_eq!(
            registry.set_version_exemption("some-plugin@1.2.3", runtime, true, true)["changed"],
            false
        );
        assert_eq!(
            registry.set_version_exemption("some-plugin@1.2.3", runtime, false, false)["changed"],
            true
        );
        assert!(
            registry.version_exemptions()["exemptions"]
                .as_object()
                .expect("map")
                .is_empty()
        );
    }

    #[test]
    fn a_damaged_compatibility_file_is_left_alone() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-compat-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let mut registry = Registry::new();
        registry.load_enablement(dir.join("plugin-enablement.json"));
        let path = dir.join("compatibility.json");
        std::fs::write(&path, "{not json").expect("damaged");
        let before = std::fs::read(&path).expect("read");
        let refused = registry.set_version_exemption(
            "some-plugin@1.2.3",
            env!("CARGO_PKG_VERSION"),
            true,
            true,
        );
        assert_eq!(refused["application"], "failed");
        assert_eq!(std::fs::read(&path).expect("unchanged"), before);
        assert!(
            !registry.version_exemptions()["warnings"]
                .as_array()
                .expect("warnings")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_bundle_is_installed_reloaded_and_removed() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-install-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("source");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"local-plugin","version":"1.2.3","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        let mut registry = Registry::new();
        registry.load_enablement(dir.join("plugin-enablement.json"));
        let spec = package.display().to_string();
        let installed = registry.install_bundle(&spec);
        assert_eq!(installed["application"], "applied", "{installed}");
        assert_eq!(registry.list_bundles()[0]["name"], "local-plugin");
        assert_eq!(registry.list_bundles()[0]["version"], "1.2.3");
        assert_eq!(registry.bundle_facts()[0].installed, true);

        let mut restored = Registry::new();
        restored.load_enablement(dir.join("plugin-enablement.json"));
        assert_eq!(restored.list_bundles().len(), 1);
        assert!(
            restored
                .list()
                .iter()
                .any(|entry| entry["moduleName"] == "local-plugin")
        );

        let removed = restored.remove_bundle("local-plugin");
        assert_eq!(removed["application"], "applied", "{removed}");
        assert!(restored.list_bundles().is_empty());
        registry.set_pnpm_command("/girder-no-such-pnpm");
        let refused = registry.install_bundle("local-plugin@1");
        assert!(
            refused["error"]["diagnostic"]
                .as_str()
                .unwrap_or_default()
                .contains("code=pnpm-missing"),
            "{refused}"
        );
        let layers = restored.profile()["layers"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(layers.iter().any(|layer| layer["source"] == "builtin") || layers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_tarball_a_git_repo_and_a_file_registry_install_into_the_profile() {
        let dir = std::env::temp_dir().join(format!(
            "girder-plugin-sources-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("pkg");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"fetched-plugin","version":"1.0.0","dsh":{"bundle":{}},"girder":{"extension":{"description":"hello"}}}"#,
        )
        .expect("manifest");
        let archive = dir.join("plugin.tgz");
        let packed = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&archive)
            .arg("-C")
            .arg(&dir)
            .arg("pkg")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        let mut registry = Registry::new();
        registry.load_enablement(dir.join("plugin-enablement.json"));
        if packed.as_ref().is_ok_and(|status| status.success()) {
            let installed = registry.install_bundle(&archive.display().to_string());
            assert_eq!(installed["application"], "applied", "{installed}");
            assert_eq!(installed["loaded"]["description"], "hello", "{installed}");
            assert_eq!(installed["hmr"], "applied", "{installed}");
            assert_eq!(registry.profile()["layers"][0]["source"], "profile");
            assert_eq!(
                registry.remove_bundle("fetched-plugin")["application"],
                "applied"
            );
        }

        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).expect("repo");
        std::fs::write(
            repo.join("package.json"),
            r#"{"name":"git-plugin","version":"2.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("git manifest");
        let git = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .arg("init")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if git.as_ref().is_ok_and(|status| status.success()) {
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["add", "package.json"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let _ = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "user.name=test",
                    "commit",
                    "-m",
                    "init",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            let spec = format!("git+file://{}", repo.display());
            let installed = registry.install_bundle(&spec);
            assert_eq!(installed["application"], "applied", "{installed}");
            assert_eq!(registry.list_bundles()[0]["name"], "git-plugin");
            assert_eq!(
                registry.remove_bundle("git-plugin")["application"],
                "applied"
            );
        }

        let registry_root = dir.join("registry");
        let version = registry_root.join("file-plugin");
        std::fs::create_dir_all(&version).expect("registry");
        std::fs::write(
            version.join("1.0.0"),
            format!(r#"{{"dist":{{"tarball":"file://{}"}}}}"#, archive.display()),
        )
        .expect("document");
        if archive.is_file() {
            let spec = "file-plugin@1.0.0";
            let registry_url = format!("file://{}/", registry_root.display());
            let installed =
                registry.install_request(spec, Some("req-1"), Some(&registry_url), Some(false));
            assert_eq!(installed["application"], "applied", "{installed}");
            assert_eq!(registry.list_bundles()[0]["enabled"], false);
            let job = registry.install_job(Some("req-1")).expect("job");
            assert_eq!(job["status"], "done");
            assert_eq!(registry.cancel_install(None)["status"], "not-running");
            assert_eq!(
                registry.cancel_install(Some("req-1"))["status"],
                "not-running"
            );
        }
        let native = dir.join("native");
        std::fs::create_dir_all(&native).expect("native");
        std::fs::write(
            native.join("package.json"),
            r#"{"name":"native-plugin","version":"1.0.0","dsh":{"bundle":{"native":true}}}"#,
        )
        .expect("native manifest");
        let installed = registry.install_bundle(&native.display().to_string());
        assert_eq!(installed["application"], "restart-required", "{installed}");
        assert_eq!(installed["restartReason"], "native-bundle", "{installed}");
        assert_eq!(installed["hmr"], "restart-required", "{installed}");
        assert!(
            registry.live_snapshot()["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .all(|plugin| plugin["name"] != "native-plugin")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_loaded_bundle_is_replaced_when_its_source_changes() {
        let dir = std::env::temp_dir().join(format!(
            "girder-live-bundle-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let package = dir.join("pkg");
        std::fs::create_dir_all(&package).expect("package");
        std::fs::write(
            package.join("package.json"),
            r#"{"name":"live-bundle","version":"1.0.0","main":"index.mjs","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(
            package.join("index.mjs"),
            "import { value } from './lib.mjs'\nexport function apply() { return value }\n",
        )
        .expect("entry");
        std::fs::write(package.join("lib.mjs"), "export const value = 1\n").expect("lib");
        let mut registry = Registry::new();
        registry.load_enablement(dir.join("plugin-enablement.json"));
        let installed = registry.install_bundle(&package.display().to_string());
        assert_eq!(installed["application"], "applied", "{installed}");
        assert_eq!(installed["runtime"], "live", "{installed}");
        assert_eq!(installed["generation"], 1, "{installed}");
        assert_eq!(installed["modules"].as_array().map(Vec::len), Some(2));
        let listed = registry.list();
        let row = listed
            .iter()
            .find(|row| row["moduleName"] == "live-bundle")
            .expect("listed");
        assert_eq!(row["fiberPhase"], "active");

        std::fs::write(package.join("lib.mjs"), "export const value = 2\n").expect("edit");
        let copied = dir.join("plugins").join("live-bundle").join("lib.mjs");
        std::fs::write(&copied, "export const value = 2\n").expect("copied edit");
        let reloaded = registry.note_plugin_change(&copied.display().to_string());
        assert_eq!(reloaded["application"], "applied", "{reloaded}");
        assert_eq!(reloaded["generation"], 2, "{reloaded}");

        let stopped = registry.set_bundle_enabled("live-bundle", false);
        assert_eq!(stopped["application"], "applied", "{stopped}");
        assert!(stopped["restartReason"].is_null(), "{stopped}");
        let listed = registry.list();
        let row = listed
            .iter()
            .find(|row| row["moduleName"] == "live-bundle")
            .expect("listed");
        assert_eq!(row["fiberPhase"], "stopped");
        assert_eq!(row["enabled"], false);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_millis_formats_the_unix_epoch() {
        assert_eq!(utc_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(utc_millis(86_400_000), "1970-01-02T00:00:00.000Z");
        assert_eq!(utc_millis(1_000), "1970-01-01T00:00:01.000Z");
    }
}
