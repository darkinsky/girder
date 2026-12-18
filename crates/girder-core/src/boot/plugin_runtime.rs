//! Live plugin modules: load a bundle's entry graph, and replace it when the files change.
//!
//! The decision of *whether* a change can be applied is [`crate::boot::hmr`]. This module is the
//! cache that decision was missing: the source that is actually running, the import graph that
//! source produced, and the fiber each bundle owns. A native bundle is not loaded. A module the
//! process itself imported stays on the previous source and reports `host-module`. Everything else
//! is replaced in place, and the bundle's generation moves forward.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use serde_json::Value;

use crate::boot::hmr::{
    ChangeAction, ExportedPlugin, FiberRef, FileIdentity, Graph, ModuleFiles, PlanInput,
    ReplacementPlan, WatchRootState, WatchState, analyze_changes, classify_change,
    file_url_to_path, find_watch_root, hmr_ignored_dir, hmr_ignored_event, identity_path,
    path_to_file_url, plan_replacement, refresh_reaches, with_trailing_sep,
};
use crate::core::fiber::{Fiber, FiberState, PluginSpec};
use crate::fs::file_watch::PollingWatcher;

const MAX_MODULES: usize = 64;
const MAX_SOURCE: usize = 256 * 1024;

/// One module whose source is the source a later import would evaluate.
#[derive(Clone, Debug)]
struct LoadedModule {
    url: String,
    path: PathBuf,
    source: String,
    imports: Vec<String>,
    plugin: Option<String>,
}

/// One bundle this process has loaded.
#[derive(Clone, Debug)]
struct LivePlugin {
    entry: String,
    generation: u64,
    active: bool,
    extension: Option<Value>,
    directory: PathBuf,
    tools: Vec<(String, String)>,
    execution: &'static str,
    fiber: Option<Arc<Fiber>>,
}

/// What a load or a reload did.
#[derive(Clone, Debug)]
pub struct LoadOutcome {
    /// `applied` when the running source is the source on disk.
    pub application: &'static str,
    /// Why the previous source is still running, when it is.
    pub reason: Option<&'static str>,
    /// The generation now running. Zero when nothing was loaded.
    pub generation: u64,
    /// `file:` URLs now in the cache for this operation.
    pub modules: Vec<String>,
    /// Whether the bundle's source is in the live cache.
    pub loaded: bool,
    /// Tools `apply` registered, when the entry actually ran.
    pub tools: Vec<(String, String)>,
    /// `ran`, `skipped`, or `failed`.
    pub execution: &'static str,
    /// Why `apply` failed, when it did.
    pub diagnostic: Option<String>,
}

impl LoadOutcome {
    fn applied(generation: u64, modules: Vec<String>, loaded: bool) -> Self {
        Self {
            application: "applied",
            reason: None,
            generation,
            modules,
            loaded,
            tools: Vec::new(),
            execution: "skipped",
            diagnostic: None,
        }
    }

    fn restart(reason: &'static str) -> Self {
        Self {
            application: "restart-required",
            reason: Some(reason),
            generation: 0,
            modules: Vec::new(),
            loaded: false,
            tools: Vec::new(),
            execution: "skipped",
            diagnostic: None,
        }
    }

    /// A native bundle is recorded and not started.
    #[must_use]
    pub fn native() -> Self {
        let mut outcome = Self::restart("native-bundle");
        outcome.reason = Some("native-bundle");
        outcome
    }

    fn failed(diagnostic: String) -> Self {
        Self {
            application: "failed",
            reason: None,
            generation: 0,
            modules: Vec::new(),
            loaded: false,
            tools: Vec::new(),
            execution: "failed",
            diagnostic: Some(diagnostic),
        }
    }
}

/// The modules and bundle fibers a process is running.
#[derive(Debug)]
pub struct LiveRuntime {
    files: ModuleFiles,
    modules: BTreeMap<String, LoadedModule>,
    imports: Graph,
    imported_by: Graph,
    plugins: BTreeMap<String, LivePlugin>,
    host: BTreeSet<String>,
    unmanaged: BTreeSet<String>,
    watchers: BTreeMap<String, PollingWatcher>,
    /// Canonical config files whose changes belong to the config watch, not module reload.
    config_paths: BTreeSet<String>,
    /// Watchers rooted at the nearest existing ancestor of each config file.
    config_watches: Vec<ConfigWatch>,
}

/// One exact config path and the ancestor directory that can observe it being created.
#[derive(Debug)]
struct ConfigWatch {
    filename: String,
    root: String,
    watcher: PollingWatcher,
}

impl Default for LiveRuntime {
    fn default() -> Self {
        Self {
            files: ModuleFiles::new(0),
            modules: BTreeMap::new(),
            imports: Graph::new(),
            imported_by: Graph::new(),
            plugins: BTreeMap::new(),
            host: BTreeSet::new(),
            unmanaged: BTreeSet::new(),
            watchers: BTreeMap::new(),
            config_paths: BTreeSet::new(),
            config_watches: Vec::new(),
        }
    }
}

impl LiveRuntime {
    /// A runtime that has loaded nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a module the process itself imported, so a later edit cannot replace it.
    pub fn mark_host(&mut self, url: &str) {
        self.host.insert(url.to_owned());
    }

    /// Records a bundle whose fiber no loader entry owns.
    pub fn mark_unmanaged(&mut self, name: &str) {
        self.unmanaged.insert(name.to_owned());
    }

    /// Loads `directory` as `name` and starts its fiber when `active` is set.
    ///
    /// A bundle that is already loaded is refreshed from disk instead of mounted twice.
    pub fn mount(
        &mut self,
        name: &str,
        directory: &Path,
        extension: Option<Value>,
        active: bool,
    ) -> LoadOutcome {
        if self.plugins.contains_key(name) {
            if let Some(plugin) = self.plugins.get_mut(name) {
                plugin.directory = directory.to_path_buf();
                plugin.extension = extension;
                plugin.active = active;
            }
            return self.reload(Some(name));
        }
        let drafts = read_package(directory, name);
        let urls: Vec<String> = drafts.iter().map(|draft| draft.url.clone()).collect();
        let plan = self.plan(&urls);
        if let Some(reason) = plan.pending.first().map(|pending| pending.reason.as_str()) {
            return LoadOutcome::restart(reason);
        }
        let entry = drafts
            .iter()
            .find(|draft| draft.plugin.as_deref() == Some(name))
            .map(|draft| draft.url.clone())
            .unwrap_or_default();
        for draft in drafts {
            self.modules.insert(draft.url.clone(), draft);
        }
        self.plugins.insert(
            name.to_owned(),
            LivePlugin {
                entry: entry.clone(),
                generation: 1,
                active,
                extension,
                directory: directory.to_path_buf(),
                tools: Vec::new(),
                execution: "skipped",
                fiber: None,
            },
        );
        self.rebuild();
        self.remember();
        self.arm_watch(name);
        let execution = match self.entry_path(name).filter(|path| js_entry(path)) {
            Some(path) => match execute_entry(&path, None) {
                Ok(execution) => execution,
                Err(error) => {
                    self.unmount(name);
                    return LoadOutcome::failed(error);
                }
            },
            None => Execution::skipped(),
        };
        if let Some(plugin) = self.plugins.get_mut(name) {
            plugin.tools.clone_from(&execution.tools);
            plugin.execution = execution.kind;
        }
        if active {
            self.start_fiber(name);
        }
        let mut outcome = LoadOutcome::applied(1, urls, true);
        outcome.tools = execution.tools;
        outcome.execution = execution.kind;
        outcome
    }

    /// Drops a bundle and every module that was loaded from its directory.
    pub fn unmount(&mut self, name: &str) -> LoadOutcome {
        let Some(plugin) = self.plugins.remove(name) else {
            return LoadOutcome::applied(0, Vec::new(), false);
        };
        if let Some(fiber) = plugin.fiber.clone() {
            let _ = drive_fiber(&fiber, false);
        }
        self.watchers.remove(name);
        self.unmanaged.remove(name);
        self.modules
            .retain(|_, module| !module.path.starts_with(&plugin.directory));
        self.rebuild();
        self.remember();
        LoadOutcome::applied(0, Vec::new(), false)
    }

    /// Starts or stops a loaded fiber without reading the disk again.
    pub fn set_active(&mut self, name: &str, active: bool) -> Option<LoadOutcome> {
        {
            let plugin = self.plugins.get_mut(name)?;
            plugin.active = active;
        }
        if active {
            self.start_fiber(name);
        } else {
            self.stop_fiber(name);
        }
        let generation = self.generation(Some(name));
        let modules = self.module_urls(Some(name));
        let tools = self
            .plugins
            .get(name)
            .map(|plugin| plugin.tools.clone())
            .unwrap_or_default();
        let mut outcome = LoadOutcome::applied(generation, modules, true);
        outcome.tools = tools;
        Some(outcome)
    }

    /// The fiber phase `listPlugins` reports, when this runtime owns the entry.
    #[must_use]
    pub fn fiber_phase(&self, name: &str) -> Option<&'static str> {
        let plugin = self.plugins.get(name)?;
        Some(match plugin.fiber.as_ref().map(|fiber| fiber.state()) {
            Some(FiberState::Active | FiberState::Loading) => "active",
            Some(FiberState::Failed) => "failed",
            Some(_) => "stopped",
            None => {
                if plugin.active {
                    "active"
                } else {
                    "stopped"
                }
            }
        })
    }

    /// Scans each loaded bundle directory and replaces a bundle whose files changed.
    ///
    /// The first scan of a directory is a baseline and reports nothing. A later scan uses size and
    /// modification time, which is what [`PollingWatcher`] can see.
    /// Watch `path` from its nearest existing ancestor, and treat only that file as configuration.
    ///
    /// Sibling files under the ancestor are ignored. A module reload does not run for the config
    /// file itself.
    ///
    /// # Errors
    ///
    /// No ancestor of `path` exists, or an ancestor exists and is not a directory.
    pub fn watch_config_file(&mut self, path: &Path) -> Result<(), String> {
        let filename = slash_path(path);
        let stat = |candidate: &str| match std::fs::metadata(candidate) {
            Ok(meta) if meta.is_dir() => WatchRootState::Directory,
            Ok(_) => WatchRootState::NotADirectory,
            Err(_) => WatchRootState::Missing,
        };
        let canonicalize = |candidate: &str| {
            std::fs::canonicalize(candidate)
                .ok()
                .map(|resolved| slash_path(&resolved))
        };
        let planned =
            find_watch_root(&filename, &stat, &canonicalize).map_err(|error| error.message())?;
        let mut watcher = PollingWatcher::with_skip(
            PathBuf::from(&planned.root),
            Duration::from_secs(1),
            hmr_ignored_dir,
        );
        let _ = watcher.scan();
        self.config_paths.insert(slash_path(path));
        self.config_paths.insert(planned.filename.clone());
        self.config_watches.push(ConfigWatch {
            filename: planned.filename,
            root: planned.root,
            watcher,
        });
        Ok(())
    }

    pub fn poll(&mut self) -> LoadOutcome {
        let names = self
            .plugins
            .iter()
            .map(|(name, plugin)| (name.clone(), plugin.directory.clone()))
            .collect::<Vec<_>>();
        for watch in &mut self.config_watches {
            for change in watch.watcher.scan() {
                let event = if change.path.is_empty() {
                    watch.root.clone()
                } else {
                    format!(
                        "{}{}",
                        with_trailing_sep(&watch.root),
                        change.path.trim_start_matches('/')
                    )
                };
                // Only the configured file, or a directory that contains it, belongs to this watch.
                // A sibling under the same ancestor is not a config change and not a module reload.
                if !refresh_reaches(&event, &watch.filename)
                    && !refresh_reaches(&watch.filename, &event)
                {
                    continue;
                }
            }
        }
        let cached: BTreeSet<String> = self.modules.keys().cloned().collect();
        let mut restart = false;
        let mut changed = false;
        for (name, directory) in names {
            let watcher = self.watchers.entry(name).or_insert_with(|| {
                PollingWatcher::with_skip(
                    directory.clone(),
                    Duration::from_secs(1),
                    hmr_ignored_dir,
                )
            });
            let changes = watcher.scan();
            let base = slash_path(watcher.workspace());
            for change in changes {
                if hmr_ignored_event(&change.path) {
                    continue;
                }
                let state = WatchState {
                    base_dir: &base,
                    configured_base: &base,
                    config_paths: &self.config_paths,
                    externals: &self.host,
                    cached: &cached,
                    includes: &[],
                    canonicalize: identity_path,
                };
                match classify_change(&state, &change.path).action {
                    ChangeAction::Configured => {}
                    ChangeAction::Reload => restart = true,
                    _ => changed = true,
                }
            }
        }
        if restart {
            let mut outcome = LoadOutcome::restart("host-module");
            outcome.generation = self.generation(None);
            outcome.modules = self.module_urls(None);
            outcome.loaded = !self.modules.is_empty();
            return outcome;
        }
        if changed {
            self.reload(None)
        } else {
            LoadOutcome::applied(
                self.generation(None),
                self.module_urls(None),
                !self.modules.is_empty(),
            )
        }
    }

    /// Re-reads loaded bundles and replaces the ones whose source changed.
    ///
    /// `only` limits the comparison to one bundle. A pending plan leaves every previous source in
    /// place: a restart is a report, not a half-applied graph.
    pub fn reload(&mut self, only: Option<&str>) -> LoadOutcome {
        if let Some(name) = only {
            if !self.plugins.contains_key(name) {
                return LoadOutcome::restart("not-loaded");
            }
        }
        let mut next = self.modules.clone();
        for (name, plugin) in &self.plugins {
            if only.is_some_and(|only| only != name) {
                continue;
            }
            next.retain(|_, module| !module.path.starts_with(&plugin.directory));
            for draft in read_package(&plugin.directory, name) {
                next.insert(draft.url.clone(), draft);
            }
        }
        let mut stale = Vec::new();
        for (url, module) in &next {
            match self.modules.get(url) {
                Some(previous) if previous.source == module.source => {}
                _ => stale.push(url.clone()),
            }
        }
        for url in self.modules.keys() {
            if !next.contains_key(url) {
                stale.push(url.clone());
            }
        }
        let read = identities_of(&next);
        for url in self.files.compare(&read).stale {
            if !stale.contains(&url) {
                stale.push(url);
            }
        }
        if stale.is_empty() {
            let generation = self.generation(only);
            return LoadOutcome::applied(generation, self.module_urls(only), true);
        }
        // `analyze_changes` is the hot-reload gate. Changed modules start accepted, so this keeps
        // the set `plan_replacement` already walks; it does not add importers, because that walk
        // follows `imported_by` itself. Node's ESM `loadCache` is not evicted here.
        let stashed: BTreeSet<String> = stale.iter().cloned().collect();
        let analysis = analyze_changes(&self.imports, &stashed, &self.host);
        stale.retain(|url| analysis.accepted.contains(url) || self.host.contains(url));
        if stale.is_empty() {
            let generation = self.generation(only);
            return LoadOutcome::applied(generation, self.module_urls(only), true);
        }
        let plan = self.plan(&stale);
        if let Some(reason) = plan.pending.first().map(|pending| pending.reason.as_str()) {
            let mut outcome = LoadOutcome::restart(reason);
            outcome.generation = self.generation(only);
            outcome.modules = self.module_urls(only);
            outcome.loaded = true;
            return outcome;
        }
        let touched = self
            .plugins
            .iter()
            .filter(|(name, plugin)| {
                only.is_none_or(|only| only == name.as_str())
                    && stale.iter().any(|url| {
                        file_url_to_path(url)
                            .is_some_and(|path| Path::new(&path).starts_with(&plugin.directory))
                    })
            })
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        let mut executed = BTreeMap::new();
        for name in &touched {
            let entry = next
                .values()
                .find(|module| module.plugin.as_deref() == Some(name))
                .map(|module| module.path.clone());
            if let Some(path) = entry.filter(|path| js_entry(path)) {
                match execute_entry(&path, None) {
                    Ok(execution) => {
                        executed.insert(name.clone(), execution);
                    }
                    Err(error) => {
                        let mut outcome = LoadOutcome::failed(error);
                        outcome.loaded = true;
                        outcome.generation = self.generation(only);
                        outcome.modules = self.module_urls(only);
                        return outcome;
                    }
                }
            }
        }
        self.modules = next;
        for (name, plugin) in &mut self.plugins {
            if only.is_some_and(|only| only != name) {
                continue;
            }
            let touched = stale.iter().any(|url| {
                file_url_to_path(url)
                    .is_some_and(|path| Path::new(&path).starts_with(&plugin.directory))
            });
            if touched {
                plugin.generation = plugin.generation.saturating_add(1);
            }
            if let Some(entry) = self
                .modules
                .values()
                .find(|module| module.plugin.as_deref() == Some(name))
            {
                plugin.entry = entry.url.clone();
            }
        }
        self.rebuild();
        self.remember();
        for (name, execution) in &executed {
            if let Some(plugin) = self.plugins.get_mut(name) {
                plugin.tools.clone_from(&execution.tools);
                plugin.execution = execution.kind;
            }
        }
        let restart = touched.clone();
        for name in &restart {
            if self.plugins.get(name).is_some_and(|plugin| plugin.active) {
                self.stop_fiber(name);
                self.start_fiber(name);
            }
        }
        let mut outcome = LoadOutcome::applied(self.generation(only), self.module_urls(only), true);
        if let Some(name) = only {
            if let Some(plugin) = self.plugins.get(name) {
                outcome.tools.clone_from(&plugin.tools);
                outcome.execution = plugin.execution;
            }
        }
        outcome
    }

    /// Classifies one changed path and applies the reload that classification asks for.
    pub fn note_path(&mut self, path: &str) -> LoadOutcome {
        let cached = self.modules.keys().cloned().collect::<BTreeSet<_>>();
        let config = BTreeSet::new();
        let includes: [String; 0] = [];
        let base = self
            .plugins
            .values()
            .next()
            .map(|plugin| plugin.directory.display().to_string())
            .unwrap_or_else(|| "/".to_owned());
        let classified = classify_change(
            &WatchState {
                base_dir: &base,
                configured_base: &base,
                config_paths: &config,
                externals: &self.host,
                cached: &cached,
                includes: &includes,
                canonicalize: identity_path,
            },
            path,
        );
        match classified.action {
            ChangeAction::Configured => {
                LoadOutcome::applied(self.generation(None), Vec::new(), false)
            }
            ChangeAction::Reload => {
                let mut outcome = LoadOutcome::restart("host-module");
                outcome.generation = self.generation(None);
                outcome.loaded = true;
                outcome
            }
            ChangeAction::Stash | ChangeAction::Manifest | ChangeAction::Include => {
                self.reload(None)
            }
            ChangeAction::Emit => {
                if self.owns_path(path) {
                    self.reload(None)
                } else {
                    LoadOutcome::applied(self.generation(None), Vec::new(), false)
                }
            }
        }
    }

    /// The source of one loaded plugin's entry.
    #[must_use]
    pub fn source_of(&self, name: &str) -> Option<String> {
        let entry = self.plugins.get(name)?.entry.clone();
        self.source(&entry).map(str::to_owned)
    }

    /// The source the cache would evaluate for `url`.
    #[must_use]
    pub fn source(&self, url: &str) -> Option<&str> {
        self.modules.get(url).map(|module| module.source.as_str())
    }

    /// A JSON view of the fibers and modules that are live.
    #[must_use]
    pub fn snapshot(&self) -> Value {
        let plugins = self
            .plugins
            .iter()
            .map(|(name, plugin)| {
                let phase = match plugin.fiber.as_ref().map(|fiber| fiber.state()) {
                    Some(FiberState::Active | FiberState::Loading) => "active",
                    Some(FiberState::Failed) => "failed",
                    Some(_) => "stopped",
                    None => {
                        if plugin.active {
                            "active"
                        } else {
                            "stopped"
                        }
                    }
                };
                serde_json::json!({
                    "name": name,
                    "entry": plugin.entry,
                    "generation": plugin.generation,
                    "active": plugin.active,
                    "phase": phase,
                    "execution": plugin.execution,
                    "tools": plugin.tools.iter().map(|(tool, description)| serde_json::json!({
                        "name": tool,
                        "description": description,
                    })).collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "plugins": plugins,
            "modules": self.modules.keys().cloned().collect::<Vec<_>>(),
            "edges": self.imports.sources().count(),
        })
    }

    /// Tools an active plugin can be called through, with the entry file to load.
    #[must_use]
    pub fn published_tools(&self) -> Vec<PublishedTool> {
        let mut tools = Vec::new();
        for (plugin, live) in &self.plugins {
            if !live.active {
                continue;
            }
            let Some(entry) = self.entry_path(plugin) else {
                continue;
            };
            for (name, description) in &live.tools {
                tools.push(PublishedTool {
                    plugin: plugin.clone(),
                    entry: entry.clone(),
                    name: name.clone(),
                    description: description.clone(),
                });
            }
        }
        tools
    }

    fn entry_path(&self, name: &str) -> Option<PathBuf> {
        let entry = self.plugins.get(name)?.entry.clone();
        self.modules.get(&entry).map(|module| module.path.clone())
    }

    fn arm_watch(&mut self, name: &str) {
        let Some(directory) = self
            .plugins
            .get(name)
            .map(|plugin| plugin.directory.clone())
        else {
            return;
        };
        let mut watcher =
            PollingWatcher::with_skip(directory, Duration::from_secs(1), hmr_ignored_dir);
        let _ = watcher.scan();
        self.watchers.insert(name.to_owned(), watcher);
    }

    fn start_fiber(&mut self, name: &str) {
        let fiber = Fiber::new(
            next_fiber_uid(),
            PluginSpec {
                name: name.to_owned(),
                inject: Vec::new(),
                run: Box::new(|| {
                    Box::pin(async {
                        let dispose: crate::core::fiber::Disposer = Box::new(|| Box::pin(async {}));
                        Ok(dispose)
                    })
                }),
            },
        );
        if drive_fiber(&fiber, true).is_ok() {
            if let Some(plugin) = self.plugins.get_mut(name) {
                plugin.fiber = Some(fiber);
            }
        }
    }

    fn stop_fiber(&mut self, name: &str) {
        let fiber = self
            .plugins
            .get(name)
            .and_then(|plugin| plugin.fiber.clone());
        if let Some(fiber) = fiber {
            let _ = drive_fiber(&fiber, false);
        }
        if let Some(plugin) = self.plugins.get_mut(name) {
            plugin.fiber = None;
        }
    }

    fn plan(&self, stale: &[String]) -> ReplacementPlan {
        let exports = self.exports();
        let managed = self.managed();
        let roots = self.roots();
        plan_replacement(
            stale,
            &PlanInput {
                imported_by: &self.imported_by,
                host: &self.host,
                exports: &exports,
                managed: &managed,
                roots: &roots,
                manifests: &|path| Path::new(path).is_file(),
            },
        )
    }

    fn exports(&self) -> BTreeMap<String, Vec<ExportedPlugin>> {
        let mut exports = BTreeMap::new();
        for (name, plugin) in &self.plugins {
            if !plugin.active {
                continue;
            }
            let owner = if self.unmanaged.contains(name) {
                None
            } else {
                Some(name.clone())
            };
            exports
                .entry(plugin.entry.clone())
                .or_insert_with(Vec::new)
                .push(ExportedPlugin {
                    plugin: name.clone(),
                    fibers: vec![FiberRef {
                        id: format!("{name}#{}", plugin.generation),
                        owner,
                    }],
                });
        }
        exports
    }

    fn managed(&self) -> BTreeSet<String> {
        self.plugins
            .keys()
            .filter(|name| !self.unmanaged.contains(*name))
            .cloned()
            .collect()
    }

    fn roots(&self) -> Vec<String> {
        self.plugins
            .values()
            .map(|plugin| with_trailing_sep(&plugin.directory.display().to_string()))
            .collect()
    }

    fn rebuild(&mut self) {
        self.imports = Graph::new();
        self.imported_by = Graph::new();
        for (url, module) in &self.modules {
            for child in &module.imports {
                self.imports.insert(url.clone(), child.clone());
                self.imported_by.insert(child.clone(), url.clone());
            }
        }
    }

    fn remember(&mut self) {
        let urls: Vec<String> = self.modules.keys().cloned().collect();
        let modules = self.modules.clone();
        self.files.refresh(&urls, &|url| {
            modules
                .get(url)
                .and_then(|module| file_identity(&module.path))
        });
    }

    fn generation(&self, only: Option<&str>) -> u64 {
        match only {
            Some(name) => self
                .plugins
                .get(name)
                .map(|plugin| plugin.generation)
                .unwrap_or(0),
            None => self
                .plugins
                .values()
                .map(|plugin| plugin.generation)
                .max()
                .unwrap_or(0),
        }
    }

    fn module_urls(&self, only: Option<&str>) -> Vec<String> {
        match only {
            Some(name) => {
                let Some(plugin) = self.plugins.get(name) else {
                    return Vec::new();
                };
                self.modules
                    .iter()
                    .filter(|(_, module)| module.path.starts_with(&plugin.directory))
                    .map(|(url, _)| url.clone())
                    .collect()
            }
            None => self.modules.keys().cloned().collect(),
        }
    }

    fn owns_path(&self, path: &str) -> bool {
        let path = Path::new(path);
        self.plugins
            .values()
            .any(|plugin| path.starts_with(&plugin.directory))
    }
}

struct Execution {
    kind: &'static str,
    tools: Vec<(String, String)>,
    result: Option<Value>,
}

impl Execution {
    fn skipped() -> Self {
        Self {
            kind: "skipped",
            tools: Vec::new(),
            result: None,
        }
    }
}

/// The model-facing name of a tool a plugin registered.
#[must_use]
pub fn plugin_tool_name(plugin: &str, tool: &str) -> Option<String> {
    if ident(plugin) && ident(tool) {
        Some(format!("plugin__{plugin}__{tool}"))
    } else {
        None
    }
}

fn ident(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// One tool an active plugin published.
#[derive(Clone, Debug)]
pub struct PublishedTool {
    /// Plugin name.
    pub plugin: String,
    /// Entry file Node loads.
    pub entry: PathBuf,
    /// Name passed to `registerTool`.
    pub name: String,
    /// Description passed to `registerTool`.
    pub description: String,
}

fn js_entry(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("js" | "mjs" | "cjs")
    )
}

fn next_fiber_uid() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn drive_fiber(fiber: &Arc<Fiber>, start: bool) -> Result<(), String> {
    let fiber = Arc::clone(fiber);
    let run = async move {
        if start {
            fiber.start().await.map_err(|error| error.to_string())
        } else {
            fiber.unload().await;
            Ok(())
        }
    };
    if tokio::runtime::Handle::try_current().is_err() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        return runtime.block_on(run);
    }
    // The caller is already on a runtime. A current-thread runtime cannot poll a task spawned from
    // the same thread that is blocked waiting for it, so the fiber runs on its own thread.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(run),
            Err(error) => Err(error.to_string()),
        };
        let _ = sender.send(result);
    });
    receiver
        .recv()
        .unwrap_or_else(|_| Err("the plugin fiber task ended before it reported".to_owned()))
}

fn execute_entry(path: &Path, call: Option<(&str, &Value)>) -> Result<Execution, String> {
    let script = r#"
import { pathToFileURL } from 'node:url';
import { readFileSync } from 'node:fs';
const entry = process.env.GIRDER_PLUGIN_ENTRY;
if (!entry) throw new Error('missing plugin entry');
const loaded = await import(pathToFileURL(entry).href);
const callName = process.env.GIRDER_PLUGIN_CALL || '';
const callArgs = callName ? JSON.parse(readFileSync(0, 'utf8') || '{}') : {};
const tools = [];
let result = null;
let called = false;
const ctx = {
  registerTool(name, description, handler) {
    if (typeof name !== 'string' || name.length === 0) return;
    tools.push({ name, description: description == null ? '' : String(description) });
    if (!callName || name !== callName) return;
    called = true;
    if (typeof handler !== 'function') {
      result = { ok: false, code: 'no-handler' };
      return;
    }
    result = handler(callArgs);
  },
};
if (typeof loaded.apply === 'function') await loaded.apply(ctx);
if (result instanceof Promise) result = await result;
process.stdout.write(JSON.stringify({ tools, result, called }));
"#;
    let mut command = Command::new("node");
    command
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .env_clear()
        .env("GIRDER_PLUGIN_ENTRY", path)
        .stdin(if call.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some((tool, _)) = call {
        command.env("GIRDER_PLUGIN_CALL", tool);
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        command.env("PATH", path_env);
    }
    if let Some(parent) = path.parent() {
        command.current_dir(parent);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Execution::skipped());
        }
        Err(error) => return Err(error.to_string()),
    };
    if let Some((_, args)) = call {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(args.to_string().as_bytes());
        }
    }
    let started = std::time::Instant::now();
    let status = loop {
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the plugin apply timed out".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(error.to_string()),
        }
    };
    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stdout);
    }
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    if !status.success() {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(if detail.is_empty() {
            format!("node exited with {status}")
        } else {
            detail.to_owned()
        });
    }
    let value: Value = serde_json::from_str(stdout.trim())
        .map_err(|error| format!("plugin apply did not return json: {error}"))?;
    let tools = value
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| {
                    let name = tool.get("name")?.as_str()?;
                    let description = tool
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    Some((name.to_owned(), description.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    let called = value
        .get("called")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some((tool, _)) = call {
        if !called {
            return Err(format!("the plugin does not register `{tool}`"));
        }
        if value.pointer("/result/code").and_then(Value::as_str) == Some("no-handler") {
            return Err("the plugin registered the tool without a function".to_owned());
        }
    }
    Ok(Execution {
        kind: "ran",
        tools,
        result: value.get("result").cloned(),
    })
}

/// Runs one tool function that `apply` registered, by loading the entry again.
///
/// # Errors
///
/// The entry is not JavaScript, Node is missing, `apply` throws, or the tool has no function.
pub fn call_plugin_tool(entry: &Path, tool: &str, args: &Value) -> Result<Value, String> {
    let execution = execute_entry(entry, Some((tool, args)))?;
    if execution.kind == "skipped" {
        return Err("node is not installed".to_owned());
    }
    Ok(execution.result.unwrap_or(Value::Null))
}

fn read_package(directory: &Path, name: &str) -> Vec<LoadedModule> {
    let entry = entry_path(directory);
    let mut queue = vec![entry.clone()];
    let mut seen = BTreeSet::new();
    let mut modules = Vec::new();
    while let Some(path) = queue.pop() {
        if modules.len() >= MAX_MODULES || !seen.insert(path.clone()) {
            continue;
        }
        if !path.starts_with(directory) {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        if source.len() > MAX_SOURCE {
            continue;
        }
        let url = path_to_file_url(&path.display().to_string());
        let mut imports = Vec::new();
        for specifier in static_specifiers(&source) {
            if let Some(resolved) = resolve_specifier(&path, &specifier) {
                imports.push(path_to_file_url(&resolved.display().to_string()));
                queue.push(resolved);
            }
        }
        let plugin = (path == entry).then(|| name.to_owned());
        modules.push(LoadedModule {
            url,
            path,
            source,
            imports,
            plugin,
        });
    }
    modules
}

fn entry_path(directory: &Path) -> PathBuf {
    let manifest = directory.join("package.json");
    if let Ok(text) = std::fs::read_to_string(&manifest) {
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            for pointer in ["/girder/entry", "/main"] {
                if let Some(relative) = value.pointer(pointer).and_then(Value::as_str) {
                    let candidate = directory.join(relative);
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
        }
    }
    for name in ["index.mjs", "index.js", "index.cjs"] {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return candidate;
        }
    }
    manifest
}

fn static_specifiers(source: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = source.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let rest = &source[index..];
        let matched = if rest.starts_with("from ") {
            Some(index + "from ".len())
        } else if rest.starts_with("import(") {
            Some(index + "import(".len())
        } else {
            None
        };
        if let Some(mut cursor) = matched {
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if let Some(specifier) = quoted(&source[cursor..]) {
                found.push(specifier);
            }
        }
        index += 1;
    }
    found
}

fn quoted(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let quote = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut specifier = String::new();
    for ch in chars {
        if ch == quote {
            return Some(specifier);
        }
        specifier.push(ch);
    }
    None
}

fn resolve_specifier(from: &Path, specifier: &str) -> Option<PathBuf> {
    if specifier.starts_with("node:") || !specifier.starts_with('.') {
        return None;
    }
    let base = from.parent()?;
    let joined = normalize_path(&base.join(specifier));
    [
        joined.clone(),
        joined.with_extension("mjs"),
        joined.with_extension("js"),
        joined.join("index.mjs"),
        joined.join("index.js"),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
}

fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn file_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|time| u64::try_from(time.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let inode = inode_of(&metadata);
    Some(FileIdentity::new(inode, metadata.len(), modified))
}

fn identities_of(
    modules: &BTreeMap<String, LoadedModule>,
) -> BTreeMap<String, Option<FileIdentity>> {
    modules
        .iter()
        .map(|(url, module)| (url.clone(), file_identity(&module.path)))
        .collect()
}

#[cfg(unix)]
fn inode_of(metadata: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(metadata)
}

#[cfg(not(unix))]
fn inode_of(_metadata: &std::fs::Metadata) -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_import_is_loaded_and_a_later_edit_replaces_it() {
        let dir = std::env::temp_dir().join(format!(
            "girder-live-plugin-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"live-plugin","version":"1.0.0","main":"index.mjs","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(
            dir.join("index.mjs"),
            "import { value } from './lib.mjs'\nexport function apply(ctx) { ctx.registerTool('live-tool', 'from the plugin'); return value }\n",
        )
        .expect("entry");
        std::fs::write(dir.join("lib.mjs"), "export const value = 1\n").expect("lib");

        let mut runtime = LiveRuntime::new();
        let mounted = runtime.mount("live-plugin", &dir, None, true);
        assert_eq!(mounted.application, "applied");
        assert_eq!(mounted.generation, 1);
        assert_eq!(mounted.modules.len(), 2, "{:?}", mounted.modules);
        assert_eq!(runtime.fiber_phase("live-plugin"), Some("active"));
        let node = Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if node.as_ref().is_ok_and(|status| status.success()) {
            assert_eq!(runtime.snapshot()["plugins"][0]["execution"], "ran");
            assert_eq!(
                runtime.snapshot()["plugins"][0]["tools"][0]["name"],
                "live-tool"
            );
        }

        std::fs::write(dir.join("lib.mjs"), "export const value = 22\n").expect("edit");
        let reloaded = runtime.reload(Some("live-plugin"));
        assert_eq!(reloaded.application, "applied", "{reloaded:?}");
        assert_eq!(reloaded.generation, 2);
        let lib = path_to_file_url(&dir.join("lib.mjs").display().to_string());
        assert_eq!(runtime.source(&lib), Some("export const value = 22\n"));
        std::fs::create_dir_all(dir.join("node_modules").join("pkg")).expect("modules");
        std::fs::write(
            dir.join("node_modules").join("pkg").join("index.js"),
            "export const ignored = 1\n",
        )
        .expect("ignored module");
        std::fs::create_dir_all(dir.join("cache")).expect("cache");
        std::fs::write(dir.join("cache").join("state"), "1").expect("cache file");
        std::fs::write(dir.join(".hidden"), "secret").expect("dotfile");
        runtime
            .watch_config_file(&dir.join("girder.config.json"))
            .expect("config watch");
        std::fs::write(dir.join("girder.config.json"), "{}\n").expect("config");
        let ignored = runtime.poll();
        assert_eq!(ignored.generation, 2, "{ignored:?}");
        std::fs::write(dir.join("lib.mjs"), "export const value = 333\n").expect("watched edit");
        let polled = runtime.poll();
        assert_eq!(polled.application, "applied", "{polled:?}");
        assert_eq!(polled.generation, 3, "{polled:?}");

        let entry = path_to_file_url(&dir.join("index.mjs").display().to_string());
        runtime.mark_host(&entry);
        std::fs::write(
            dir.join("index.mjs"),
            "import { value } from './lib.mjs'\nexport function apply() { return value + 1 }\n",
        )
        .expect("host edit");
        let blocked = runtime.reload(Some("live-plugin"));
        assert_eq!(blocked.application, "restart-required");
        assert_eq!(blocked.reason, Some("host-module"));
        assert_eq!(runtime.snapshot()["plugins"][0]["generation"], 3);

        runtime.unmount("live-plugin");
        assert!(runtime.snapshot()["modules"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unmanaged_fiber_is_not_replaced() {
        let dir = std::env::temp_dir().join(format!(
            "girder-unmanaged-plugin-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"wild","version":"1.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(dir.join("index.mjs"), "export function apply() {}\n").expect("entry");
        let mut runtime = LiveRuntime::new();
        assert_eq!(
            runtime.mount("wild", &dir, None, true).application,
            "applied"
        );
        runtime.mark_unmanaged("wild");
        std::fs::write(
            dir.join("index.mjs"),
            "export function apply() { return 1 }\n",
        )
        .expect("edit");
        let blocked = runtime.reload(Some("wild"));
        assert_eq!(blocked.reason, Some("unmanaged-plugin"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_registered_function_is_called_in_node() {
        let dir = std::env::temp_dir().join(format!(
            "girder-callable-plugin-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"callable","version":"1.0.0","dsh":{"bundle":{}}}"#,
        )
        .expect("manifest");
        std::fs::write(
            dir.join("index.mjs"),
            "export function apply(ctx) { ctx.registerTool('echo', 'echoes text', (args) => ({ echoed: args.text })); }\n",
        )
        .expect("entry");
        let mut runtime = LiveRuntime::new();
        let mounted = runtime.mount("callable", &dir, None, true);
        let node = Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if node.as_ref().is_ok_and(|status| status.success()) {
            assert_eq!(mounted.execution, "ran", "{mounted:?}");
            let entry = runtime.published_tools()[0].entry.clone();
            let value = call_plugin_tool(&entry, "echo", &serde_json::json!({ "text": "hi" }))
                .expect("call");
            assert_eq!(value["echoed"], "hi");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
