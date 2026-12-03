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
    /// This build has no hot reload, so a change that was saved answers `restart-required`. The
    /// plugin stays mounted until the next start, and [`Self::list`] already reports the saved choice.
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
    fn patch_id_with<'a>(&self, entry: &Entry, rows: &'a [ProfileRow]) -> Result<&'a str, ReadOnly> {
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
                let mut row = serde_json::json!({
                    "entryId": entry.entry_id,
                    "moduleName": entry.module_name,
                    "enabled": on,
                    "fiberPhase": serde_json::Value::Null,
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

    /// Copies a local package directory into the profile and records it.
    ///
    /// A registry, git, or tarball spec is refused: this installer does not download. A package
    /// without `dsh.bundle` is not a bundle. The change takes effect at the next start.
    #[must_use]
    pub fn install_bundle(&self, spec: &str) -> serde_json::Value {
        let parsed = match crate::boot::install::parse_install_spec(spec) {
            Ok(parsed) => parsed,
            Err(error) => return failed_install(spec, &error.reason),
        };
        let crate::boot::install::ParsedSpec::Path { path, .. } = parsed else {
            return failed_install(
                spec,
                "code=registry_fetch; this installer copies a local package directory and does not download from a registry or git host",
            );
        };
        let manifest = match read_bundle_manifest(std::path::Path::new(&path)) {
            Ok(manifest) => manifest,
            Err(error) => return failed_install(spec, &error),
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
            return failed_install(spec, &format!("{} is already installed", manifest.name));
        }
        let (directory, copied) = match inventory.profile.clone() {
            Some(profile) => {
                let destination = profile.join("plugins").join(sanitize_name(&manifest.name));
                if destination.exists() {
                    return failed_install(
                        spec,
                        &format!("the profile already has a directory for {}", manifest.name),
                    );
                }
                if let Err(error) = copy_package(std::path::Path::new(&path), &destination) {
                    let _ = std::fs::remove_dir_all(&destination);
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
            directory,
            copied,
            entry_id: entry_id.clone(),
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
        if let Err(error) = persist_bundles(&inventory) {
            inventory.bundles.pop();
            inventory.entries.remove(&entry_id);
            inventory.rows.pop();
            return failed_install(spec, &error);
        }
        installed_change("install", &manifest.name)
    }

    /// Replaces one installed bundle with another local package of the same name.
    #[must_use]
    pub fn update_bundle(&self, name: &str, spec: Option<&str>) -> serde_json::Value {
        let Some(spec) = spec.filter(|spec| !spec.trim().is_empty()) else {
            return failed_change(
                "install",
                name,
                "code=registry_fetch; an update needs a local package directory, because this installer does not query a registry",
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
        let parsed = match crate::boot::install::parse_install_spec(spec) {
            Ok(crate::boot::install::ParsedSpec::Path { path, .. }) => path,
            Ok(_) => {
                return failed_change(
                    "install",
                    name,
                    "code=registry_fetch; an update needs a local package directory, because this installer does not query a registry",
                );
            }
            Err(error) => return failed_change("install", name, &error.reason),
        };
        let manifest = match read_bundle_manifest(std::path::Path::new(&parsed)) {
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
        let removed = self.remove_bundle(name);
        if removed["application"] != "restart-required" {
            return removed;
        }
        let installed = self.install_bundle(spec);
        if installed["application"] != "restart-required" {
            return installed;
        }
        installed_change("install", name)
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
        if let Err(error) = persist_bundles(&inventory) {
            return failed_change("remove", name, &error);
        }
        installed_change("remove", name)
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
        self.set_plugin_enabled(&entry_id, enabled)
    }

    /// The manifest of one installed bundle, for `readBundleDetail`.
    #[must_use]
    pub fn bundle_detail(&self, name: &str) -> Option<serde_json::Value> {
        let inventory = self
            .inventory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let bundle = inventory.bundles.iter().find(|bundle| bundle.name == name)?;
        let text = std::fs::read_to_string(std::path::Path::new(&bundle.directory).join("package.json")).ok()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        Some(serde_json::json!({
            "name": bundle.name,
            "version": bundle.version,
            "description": value.get("description").and_then(serde_json::Value::as_str).unwrap_or(""),
            "source": bundle.spec,
        }))
    }
}

struct BundleManifest {
    name: String,
    version: String,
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
    Ok(BundleManifest {
        name: name.to_owned(),
        version: value
            .get("version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

fn copy_package(from: &std::path::Path, to: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|error| error.to_string())?;
    let mut copied = 0_usize;
    copy_tree(from, to, &mut copied)
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path, copied: &mut usize) -> Result<(), String> {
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

fn persist_bundles(inventory: &Inventory) -> Result<(), String> {
    let Some(dir) = &inventory.profile else {
        return Ok(());
    };
    let body = serde_json::to_vec_pretty(&inventory.bundles).map_err(|error| error.to_string())?;
    write_private(&dir.join("bundles.json"), &body)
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

fn installed_change(stage: &str, target: &str) -> serde_json::Value {
    serde_json::json!({
        "changed": true,
        "application": "restart-required",
        "restartReason": "no-hmr",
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
        assert_eq!(installed["application"], "restart-required", "{installed}");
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
        assert_eq!(removed["application"], "restart-required", "{removed}");
        assert!(restored.list_bundles().is_empty());
        let refused = registry.install_bundle("local-plugin@1");
        assert!(
            refused["error"]["diagnostic"]
                .as_str()
                .unwrap_or_default()
                .contains("code=registry_fetch"),
            "{refused}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
