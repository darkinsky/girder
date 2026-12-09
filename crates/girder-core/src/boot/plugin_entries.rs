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
    live: std::sync::Mutex<crate::boot::plugin_runtime::LiveRuntime>,
    model_tools: std::sync::Mutex<Option<std::sync::Arc<crate::core::tools::ToolRegistry>>>,
    published: std::sync::Mutex<Vec<String>>,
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
}

impl Registry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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

    /// Records whether `id` should run, and reports the outcome `setPluginEnabled` returns.
    ///
    /// A compiled entry has no module cache to replace, so a saved choice answers
    /// `restart-required`. A bundle this process loaded is started or stopped by
    /// [`Self::set_bundle_enabled`] instead, and [`Self::list`] reports that fiber.
    #[must_use]
    pub fn set_plugin_enabled(&self, id: &str, enabled: bool) -> serde_json::Value {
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
        if changed {
            self.notify_changed("enable", id);
        }
        serde_json::json!({
            "changed": changed,
            "application": "restart-required",
            "restartReason": "no-hmr",
            "stage": "enable",
            "target": id,
            "enabled": enabled,
        })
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
                return failed_exemption(package_version, enabled, &error.to_string());
            }
        };
        let changed = next != before;
        if changed {
            if let Err(error) = store_compatibility(&mut state, &next) {
                return failed_exemption(package_version, enabled, &error);
            }
            self.notify_changed("version-exemption", package_version);
        }
        serde_json::json!({
            "changed": changed,
            "application": "restart-required",
            "restartReason": "no-hmr",
            "stage": "enable",
            "target": package_version,
            "enabled": enabled,
        })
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

    fn notify_changed(&self, reason: &str, target: &str) {
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<PluginManagerChanged>(serde_json::json!({
                "reason": reason,
                "target": target,
            }));
            // Install/update progress events share the same bus so UI surfaces that only listen for
            // install-log / update-state still learn about profile mutations that advance those jobs.
            if reason.contains("install") {
                bus.emit::<PluginInstallState>(serde_json::json!({
                    "reason": reason,
                    "target": target,
                    "state": "idle",
                }));
                bus.emit::<PluginInstallLog>(serde_json::json!({
                    "reason": reason,
                    "target": target,
                    "line": format!("{reason}: {target}"),
                }));
            }
            if reason.contains("update") || reason.contains("version") {
                bus.emit::<PluginUpdateState>(serde_json::json!({
                    "reason": reason,
                    "target": target,
                    "state": "idle",
                }));
            }
        }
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
        let (entries, rows) = {
            let inventory = self
                .inventory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                inventory.entries.values().cloned().collect::<Vec<_>>(),
                inventory.rows.clone(),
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
                row
            })
            .collect()
    }

    /// The bundles this profile installed, in name order.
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
        bundles
            .into_iter()
            .map(|bundle| {
                serde_json::json!({
                    "name": bundle.name,
                    "version": bundle.version,
                    "installed": true,
                    "enabled": enabled.values.get(&bundle.entry_id).copied().unwrap_or(true),
                    "source": bundle.spec,
                    "availability": "profile",
                })
            })
            .collect()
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
        let control = match self.open_job(spec, request_id) {
            Ok(control) => control,
            Err(refusal) => return refusal,
        };
        let outcome = self.perform_install(spec, registry, enabled, &control);
        self.finish_job(&control.id, &outcome);
        if outcome
            .get("application")
            .and_then(serde_json::Value::as_str)
            != Some("failed")
        {
            self.notify_changed("install", spec);
        }
        outcome
    }

    fn perform_install(
        &self,
        spec: &str,
        registry: Option<&str>,
        enabled: Option<bool>,
        control: &crate::boot::plugin_fetch::FetchControl,
    ) -> serde_json::Value {
        let parsed = match crate::boot::install::parse_install_spec(spec) {
            Ok(parsed) => parsed,
            Err(error) => return failed_install(spec, &error.reason),
        };
        self.set_stage(&control.id, "fetch");
        let materialized = match crate::boot::plugin_fetch::materialize(&parsed, registry, control)
        {
            Ok(materialized) => materialized,
            Err(error) => return failed_install(spec, &error),
        };
        let path = materialized.directory.display().to_string();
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
            let _ = self.set_plugin_enabled(&entry_id, false);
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
        self.sync_tools();
        change["modelTools"] = serde_json::json!(self.published_names());
        change
    }

    /// Replaces one installed bundle with another local package of the same name.
    #[must_use]
    pub fn update_bundle(&self, name: &str, spec: Option<&str>) -> serde_json::Value {
        let Some(spec) = spec.filter(|spec| !spec.trim().is_empty()) else {
            return failed_change(
                "install",
                name,
                "code=registry_fetch; an update needs a package spec",
            );
        };
        let present = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .bundles
            .iter()
            .any(|bundle| bundle.name == name);
        if !present {
            return failed_change(
                "install",
                name,
                "code=not-installed; the profile has no such bundle",
            );
        }
        match crate::boot::install::parse_install_spec(spec) {
            Ok(crate::boot::install::ParsedSpec::Path { path, .. }) => {
                let manifest = match read_bundle_manifest(std::path::Path::new(&path)) {
                    Ok(manifest) => manifest,
                    Err(error) => return failed_change("install", name, &error),
                };
                if manifest.name != name {
                    return failed_change(
                        "install",
                        name,
                        "code=wrong-package; the package directory names a different bundle",
                    );
                }
            }
            Ok(_) => {}
            Err(error) => return failed_change("install", name, &error.reason),
        }
        let removed = self.remove_bundle(name);
        if removed["application"] == "failed" {
            return removed;
        }
        self.install_bundle(spec)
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
            return failed_change(
                "remove",
                name,
                "code=not-installed; the profile has no such bundle",
            );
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
        self.notify_changed("remove", name);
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
            return serde_json::json!({
                "changed": false,
                "application": "failed",
                "stage": "enable",
                "target": name,
                "enabled": enabled,
                "error": { "code": "not-bundle" },
            });
        };
        let mut saved = self.set_plugin_enabled(&entry_id, enabled);
        if saved["application"] == "failed" {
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
        if saved["changed"].as_bool().unwrap_or(false) {
            self.notify_changed("enable", name);
        }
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

    /// The manifest of one installed bundle, for `readBundleDetail`.
    #[must_use]
    pub fn bundle_detail(&self, name: &str) -> Option<serde_json::Value> {
        let inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bundle = inventory
            .bundles
            .iter()
            .find(|bundle| bundle.name == name)?;
        let text =
            std::fs::read_to_string(std::path::Path::new(&bundle.directory).join("package.json"))
                .ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(serde_json::json!({
            "name": bundle.name,
            "version": bundle.version,
            "description": value.get("description").and_then(serde_json::Value::as_str).unwrap_or(""),
            "source": bundle.spec,
            "extension": bundle.extension.clone().unwrap_or(serde_json::Value::Null),
        }))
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

    /// Asks a running install to stop. An idle registry has nothing to cancel.
    #[must_use]
    pub fn cancel_install(&self, id: Option<&str>) -> serde_json::Value {
        let book = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(job) = (match id {
            Some(id) => book.jobs.iter().find(|job| job.id == id),
            None => book.jobs.iter().rev().find(|job| job.status == "running"),
        }) else {
            return serde_json::json!({
                "ok": false,
                "code": "no_install",
                "message": "no install is in progress",
            });
        };
        if job.status != "running" {
            return serde_json::json!({ "status": job.status, "id": job.id });
        }
        job.control
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(pid) = job.control.pid.lock().ok().and_then(|mut slot| slot.take()) {
            let _ = std::process::Command::new("kill")
                .arg(pid.to_string())
                .status();
        }
        serde_json::json!({ "status": "cancelled", "id": job.id })
    }

    fn open_job(
        &self,
        spec: &str,
        request_id: Option<&str>,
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
        let id = request_id
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("install-{}", book.jobs.len() + 1));
        let control = crate::boot::plugin_fetch::FetchControl::idle(&id);
        book.active = Some(id.clone());
        book.jobs.push(InstallJob {
            id: id.clone(),
            stage: "resolve".to_owned(),
            status: "running".to_owned(),
            result: None,
            control: control.clone(),
        });
        if book.jobs.len() > 32 {
            let overflow = book.jobs.len() - 32;
            book.jobs.drain(0..overflow);
        }
        Ok(control)
    }

    fn set_stage(&self, id: &str, stage: &str) {
        let mut book = self
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(job) = book.jobs.iter_mut().find(|job| job.id == id) {
            job.stage = stage.to_owned();
        }
        drop(book);
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<PluginInstallState>(serde_json::json!({
                "requestId": id,
                "phase": stage,
                "attempt": 1,
            }));
        }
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
        let refused = registry.install_bundle("local-plugin@1");
        assert!(
            refused["error"]["diagnostic"]
                .as_str()
                .unwrap_or_default()
                .contains("code=registry_fetch"),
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
            assert_eq!(registry.cancel_install(None)["code"], "no_install");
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
}
