//! Host-side assembly of the six bundle profiles.
//!
//! Upstream describes these as Cordis patches with `!!js` gates. Girder does not embed Cordis.
//! The fixtures under `fixtures/bundle` are those patches with each known expression translated to
//! a `when:` condition or a `{from: ...}` value. An expression this module does not know fails the
//! compose instead of being invented. Client UI rows are recorded and left unmounted. Cordis
//! runtime rows are refused the same way.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::headless::HeadlessStartup;
use crate::settings::config::{ConfigValue, Entry, EntryList, Environment, Patch, Template, When};

const BASE: &str = include_str!("../../fixtures/bundle/base.yml");
const HEADLESS: &str = include_str!("../../fixtures/bundle/headless.yml");
const ACP: &str = include_str!("../../fixtures/bundle/acp.yml");
const SDK: &str = include_str!("../../fixtures/bundle/sdk.yml");
const SDK_MINIMAL: &str = include_str!("../../fixtures/bundle/sdk-minimal.yml");
const WEB: &str = include_str!("../../fixtures/bundle/web.yml");
const PRESET_STANDARD: &str = include_str!("../../fixtures/bundle/preset-standard.yml");
const PRESET_PTC: &str = include_str!("../../fixtures/bundle/preset-ptc.yml");
const PRESET_MINIMAL: &str = include_str!("../../fixtures/bundle/preset-minimal.yml");
const PRESET_CORDIS: &str = include_str!("../../fixtures/bundle/preset-cordis.yml");

/// How a declared row relates to the host this process can mount.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// A host plugin or tool Girder can mount.
    Host,
    /// A browser UI plugin. The host records it and does not execute it.
    ClientUi,
    /// A Cordis runtime this build refuses to invent.
    CordisRefused,
    /// A `cordis:group` container. Its children are the mountable rows.
    Structural,
}

/// Certificate files from `--tls-cert` and `--tls-key`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebTls {
    /// PEM certificate chain.
    pub cert_file: String,
    /// Unencrypted PEM private key.
    pub key_file: String,
}

/// Web flag service. Omitted flags stay absent so each consumer applies its own default.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebFlags {
    /// `--host`, when the invocation named one.
    pub host: Option<String>,
    /// `--port`, when the invocation named one.
    pub port: Option<u64>,
    /// Certificate pair, when both flags were present.
    pub tls: Option<WebTls>,
    /// `--public-url`, raw text. Advertisement normalizes it later.
    pub public_url: Option<String>,
    /// Whether to open a browser. The zero-flag default is true.
    pub open_browser: bool,
    /// `--trusted-host` authorities, in argument order.
    pub trusted_hosts: Vec<String>,
}

impl Default for WebFlags {
    fn default() -> Self {
        Self {
            host: None,
            port: None,
            tls: None,
            public_url: None,
            open_browser: true,
            trusted_hosts: Vec::new(),
        }
    }
}

/// Facts a compose resolves `${}` and `{from}` against.
#[derive(Clone, Debug)]
pub struct BundleEnv {
    /// Platform, profile, services, and variables.
    pub environment: Environment,
    /// Headless startup service. Fields the invocation omitted stay empty.
    pub headless: HeadlessStartup,
    /// Web startup service.
    pub web: WebFlags,
}

impl BundleEnv {
    /// An environment for `profile` on this host, with the profile service published.
    #[must_use]
    pub fn for_profile(profile: &str) -> Self {
        let mut environment = Environment::from_process().with_profile(profile);
        if !environment
            .services
            .iter()
            .any(|service| service == "profileContext")
        {
            environment.services.push("profileContext".to_owned());
        }
        if environment.dsh_home.is_none() {
            environment.dsh_home = Some(default_dsh_home());
        }
        Self {
            environment,
            headless: HeadlessStartup {
                task: None,
                session_id: None,
                json: false,
                permission_mode: None,
                approval_policy: None,
                additional_writable_roots: None,
            },
            web: WebFlags::default(),
        }
    }
}

fn default_dsh_home() -> String {
    if let Ok(home) = std::env::var("DSH_HOME") {
        return home;
    }
    let base = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    format!("{base}/.dsh")
}

/// One declared row after conditions and value expressions have been resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct MountedRow {
    /// Row id.
    pub id: String,
    /// Module specifier, when the row has one.
    pub name: Option<String>,
    /// Whether the row loads on this environment.
    pub enabled: bool,
    /// What the host should do with it.
    pub disposition: Disposition,
    /// Resolved config.
    pub config: Option<Value>,
    /// Resolved inject list.
    pub inject: Option<Value>,
}

/// A composed profile.
#[derive(Clone, Debug)]
pub struct ProfileTree {
    /// Profile name.
    pub profile: String,
    /// Rows in tree order, including nested preset plugins and group children.
    pub rows: Vec<MountedRow>,
    /// Skill directories whose package is not available to this build.
    pub unresolved: Vec<String>,
}

impl ProfileTree {
    /// The row with `id`, preferring the first declaration.
    #[must_use]
    pub fn row(&self, id: &str) -> Option<&MountedRow> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// Enabled host rows, in tree order. Client UI and refused Cordis rows are omitted.
    #[must_use]
    pub fn host_ids(&self) -> Vec<&str> {
        self.rows
            .iter()
            .filter(|row| row.enabled && row.disposition == Disposition::Host)
            .map(|row| row.id.as_str())
            .collect()
    }

    /// Ids the profile declared, including disabled and refused rows.
    #[must_use]
    pub fn declared_ids(&self) -> Vec<&str> {
        self.rows.iter().map(|row| row.id.as_str()).collect()
    }
}

/// Compose one of the six profiles.
///
/// # Errors
///
/// The profile name is unknown, a fixture does not parse, or a `{from}` kind has no translation.
pub fn compose(profile: &str, env: &BundleEnv) -> Result<ProfileTree, String> {
    let sources = match profile {
        "acp" => vec![BASE, ACP],
        "headless" => vec![BASE, HEADLESS],
        "sdk" => vec![BASE, SDK],
        "sdk-minimal" => vec![SDK_MINIMAL],
        "web" => vec![
            BASE,
            WEB,
            PRESET_STANDARD,
            PRESET_PTC,
            PRESET_MINIMAL,
            PRESET_CORDIS,
        ],
        other => return Err(format!("unknown bundle profile '{other}'")),
    };
    let mut list = EntryList::new(Vec::new());
    for source in sources {
        let patches = crate::settings::config::parse_patches(source)
            .map_err(|error| format!("bundle fixture: {error}"))?;
        list.apply(&patches, 0);
    }
    let mut environment = env.environment.clone();
    environment.platform = normalize_platform(&environment.platform);
    environment.profile = Some(profile.to_owned());
    if !environment
        .services
        .iter()
        .any(|service| service == "profileContext")
    {
        environment.services.push("profileContext".to_owned());
    }
    let mut unresolved = Vec::new();
    let mut rows = Vec::new();
    for entry in list.entries() {
        collect_entry(entry, &environment, env, &mut unresolved, &mut rows)?;
    }
    Ok(ProfileTree {
        profile: profile.to_owned(),
        rows,
        unresolved,
    })
}

fn normalize_platform(platform: &str) -> String {
    match platform {
        "win32" | "windows" => "windows".to_owned(),
        "darwin" | "macos" => "macos".to_owned(),
        other => other.to_owned(),
    }
}

fn collect_entry(
    entry: &Entry,
    environment: &Environment,
    bundle: &BundleEnv,
    unresolved: &mut Vec<String>,
    rows: &mut Vec<MountedRow>,
) -> Result<(), String> {
    let Some(id) = entry.id.clone() else {
        if let Some(children) = entry.config.as_ref().and_then(ConfigValue::as_entries) {
            for child in children {
                collect_entry(child, environment, bundle, unresolved, rows)?;
            }
        }
        return Ok(());
    };
    let name = entry.name.clone();
    let disposition = disposition(name.as_deref().unwrap_or(""));
    let enabled = entry.is_enabled(environment);
    let config = match &entry.config {
        Some(ConfigValue::Entries(children)) => {
            for child in children {
                collect_entry(child, environment, bundle, unresolved, rows)?;
            }
            None
        }
        Some(other) => {
            let value = config_to_value(other);
            let resolved = Template(value).resolve(environment);
            let materialized = materialize(&resolved, environment, bundle, unresolved)?;
            walk_config_plugins(&materialized, unresolved, rows);
            Some(materialized)
        }
        None => None,
    };
    let inject = entry.inject.as_ref().map(config_to_value);
    rows.push(MountedRow {
        id,
        name,
        enabled,
        disposition,
        config,
        inject,
    });
    Ok(())
}

fn walk_config_plugins(value: &Value, unresolved: &mut Vec<String>, rows: &mut Vec<MountedRow>) {
    let Value::Object(map) = value else {
        return;
    };
    if let Some(plugins) = map.get("plugins") {
        walk_plugin_list(plugins, unresolved, rows);
    }
}

fn walk_plugin_list(value: &Value, unresolved: &mut Vec<String>, rows: &mut Vec<MountedRow>) {
    let Value::Array(items) = value else {
        return;
    };
    for item in items {
        let Value::Object(map) = item else {
            continue;
        };
        if let Some(id) = map.get("id").and_then(Value::as_str) {
            let name = map.get("name").and_then(Value::as_str).map(str::to_owned);
            let disabled = map
                .get("disabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let explicit_on = map.get("disabled") == Some(&Value::Bool(false));
            let disposition = disposition(name.as_deref().unwrap_or(""));
            rows.push(MountedRow {
                id: id.to_owned(),
                name,
                enabled: explicit_on || !disabled,
                disposition,
                config: map.get("config").cloned(),
                inject: map.get("inject").cloned(),
            });
        }
        if let Some(config) = map.get("config") {
            match config {
                Value::Array(_) => walk_plugin_list(config, unresolved, rows),
                Value::Object(_) => walk_config_plugins(config, unresolved, rows),
                _ => {}
            }
        }
    }
}

fn disposition(name: &str) -> Disposition {
    if name.contains("dsh-client-ui") || name.contains("client-ui") {
        Disposition::ClientUi
    } else if name.contains("cordis-plugin")
        || name.contains("dsh-cordis")
        || name.contains("dsh-tool-cordis")
    {
        Disposition::CordisRefused
    } else if name == "cordis:group" {
        Disposition::Structural
    } else {
        Disposition::Host
    }
}

fn config_to_value(config: &ConfigValue) -> Value {
    match config {
        ConfigValue::Map(map) => Value::Object(map.clone()),
        ConfigValue::Json(value) => value.clone(),
        ConfigValue::Entries(entries) => Value::Array(entries.iter().map(entry_to_value).collect()),
    }
}

fn entry_to_value(entry: &Entry) -> Value {
    let mut map = Map::new();
    if let Some(id) = &entry.id {
        map.insert("id".to_owned(), Value::String(id.clone()));
    }
    if let Some(name) = &entry.name {
        map.insert("name".to_owned(), Value::String(name.clone()));
    }
    if let Some(disabled) = entry.disabled {
        map.insert("disabled".to_owned(), Value::Bool(disabled));
    }
    if let Some(config) = &entry.config {
        map.insert("config".to_owned(), config_to_value(config));
    }
    if let Some(inject) = &entry.inject {
        map.insert("inject".to_owned(), config_to_value(inject));
    }
    Value::Object(map)
}

fn materialize(
    value: &Value,
    environment: &Environment,
    bundle: &BundleEnv,
    unresolved: &mut Vec<String>,
) -> Result<Value, String> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(materialize(item, environment, bundle, unresolved)?);
            }
            Ok(Value::Array(out))
        }
        Value::Object(map) => {
            if let Some(kind) = map.get("from").and_then(Value::as_str) {
                return eval_from(kind, map, environment, bundle, unresolved);
            }
            let mut out = Map::new();
            for (key, item) in map {
                if key == "when" {
                    continue;
                }
                out.insert(
                    key.clone(),
                    materialize(item, environment, bundle, unresolved)?,
                );
            }
            if let Some(when) = map.get("when") {
                let condition: When = serde_json::from_value(when.clone())
                    .map_err(|error| format!("untranslated condition: {error}"))?;
                let explicit_on = map.get("disabled") == Some(&Value::Bool(false));
                if !explicit_on && !condition.evaluate(environment) {
                    out.insert("disabled".to_owned(), Value::Bool(true));
                }
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn eval_from(
    kind: &str,
    map: &Map<String, Value>,
    environment: &Environment,
    bundle: &BundleEnv,
    unresolved: &mut Vec<String>,
) -> Result<Value, String> {
    match kind {
        "headless.task" => Ok(match &bundle.headless.task {
            Some(task) => Value::String(task.clone()),
            None => Value::Null,
        }),
        "headless.sessionId" => Ok(match &bundle.headless.session_id {
            Some(id) => Value::String(id.clone()),
            None => Value::Null,
        }),
        "headless.json" => Ok(Value::Bool(bundle.headless.json)),
        "headless.additionalWritableRoots" => {
            Ok(match &bundle.headless.additional_writable_roots {
                Some(roots) => Value::Array(roots.iter().cloned().map(Value::String).collect()),
                None => Value::Null,
            })
        }
        "web.host" => Ok(Value::String(
            bundle
                .web
                .host
                .clone()
                .or_else(|| {
                    map.get("default")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "127.0.0.1".to_owned()),
        )),
        "web.port" => Ok(Value::from(
            bundle
                .web
                .port
                .or_else(|| map.get("default").and_then(Value::as_u64))
                .unwrap_or(3080),
        )),
        "web.tls" => Ok(match &bundle.web.tls {
            Some(tls) => serde_json::json!({ "certFile": tls.cert_file, "keyFile": tls.key_file }),
            None => Value::Null,
        }),
        "web.publicUrl" => Ok(match &bundle.web.public_url {
            Some(url) => Value::String(url.clone()),
            None => Value::Null,
        }),
        "web.openBrowser" => Ok(Value::Bool(bundle.web.open_browser)),
        "web.trustedHosts" => Ok(Value::Array(
            bundle
                .web
                .trusted_hosts
                .iter()
                .cloned()
                .map(Value::String)
                .collect(),
        )),
        "env-number" => env_number(map, environment),
        "env-json" => env_json(map, environment),
        "env-optional" => {
            let name = required_string(map, "name")?;
            Ok(match environment.vars.get(&name) {
                Some(value) => Value::String(value.clone()),
                None => Value::Null,
            })
        }
        "desktop-platform" => Ok(desktop_platform(environment)),
        "unresolved" => {
            let dependency = required_string(map, "dependency")?;
            let path = required_string(map, "path")?;
            unresolved.push(format!("{dependency}/{path}"));
            Ok(serde_json::json!({
                "unresolved": true,
                "dependency": dependency,
                "path": path,
            }))
        }
        other => Err(format!("untranslated value expression '{other}'")),
    }
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, String> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("value expression is missing '{key}'"))
}

fn env_number(map: &Map<String, Value>, environment: &Environment) -> Result<Value, String> {
    let name = required_string(map, "name")?;
    let default = map.get("default").cloned().unwrap_or(Value::Null);
    let Some(raw) = environment.vars.get(&name) else {
        return Ok(default);
    };
    if let Ok(value) = raw.parse::<u64>() {
        return Ok(Value::from(value));
    }
    if let Ok(value) = raw.parse::<f64>() {
        return Ok(serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null));
    }
    Err(format!("{name} is not a number"))
}

fn env_json(map: &Map<String, Value>, environment: &Environment) -> Result<Value, String> {
    let name = required_string(map, "name")?;
    let Some(raw) = environment.vars.get(&name) else {
        return Ok(map.get("default").cloned().unwrap_or(Value::Null));
    };
    serde_json::from_str(raw).map_err(|_| format!("{name} is not JSON"))
}

fn desktop_platform(environment: &Environment) -> Value {
    if environment.profile.as_deref() != Some("desktop") {
        return Value::Null;
    }
    match environment.platform.as_str() {
        "windows" => Value::String("win32".to_owned()),
        "macos" => Value::String("darwin".to_owned()),
        _ => Value::Null,
    }
}

/// Parsed patches of one fixture, for tests that inspect the translation itself.
///
/// # Errors
///
/// The fixture does not parse.
pub fn fixture_patches(profile_layer: &str) -> Result<Vec<Patch>, String> {
    let source = match profile_layer {
        "base" => BASE,
        "headless" => HEADLESS,
        "acp" => ACP,
        "sdk" => SDK,
        "sdk-minimal" => SDK_MINIMAL,
        "web" => WEB,
        "preset-standard" => PRESET_STANDARD,
        "preset-ptc" => PRESET_PTC,
        "preset-minimal" => PRESET_MINIMAL,
        "preset-cordis" => PRESET_CORDIS,
        other => return Err(format!("unknown fixture '{other}'")),
    };
    crate::settings::config::parse_patches(source).map_err(|error| error.to_string())
}

/// One line per unresolved skill directory, for a host roster or a startup log.
#[must_use]
pub fn unresolved_skill_diagnostic(tree: &ProfileTree) -> Option<String> {
    if tree.unresolved.is_empty() {
        return None;
    }
    Some(
        tree.unresolved
            .iter()
            .map(|item| format!("skill directory unresolved: {item}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Presets declared by `tree`, with unresolved skill directories left visible.
///
/// `None` when the profile declares no agent preset. A preset whose config still carries an
/// unresolved skill directory gets that diagnostic on [`crate::preset::agent_presets::Preset::broken`],
/// which `agentPresets.list` returns.
#[must_use]
pub fn agent_presets_from_profile(
    tree: &ProfileTree,
) -> Option<std::sync::Arc<crate::preset::agent_presets::Registry>> {
    let diagnostic = unresolved_skill_diagnostic(tree);
    let mut registry = crate::preset::agent_presets::Registry::new();
    let mut any = false;
    for row in &tree.rows {
        if row
            .name
            .as_deref()
            .is_none_or(|name| !name.contains("dsh-agent-preset"))
        {
            continue;
        }
        let Some(config) = row.config.as_ref() else {
            continue;
        };
        let Some(id) = config
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let mut preset = crate::preset::agent_presets::Preset::new(id);
        preset.order = config
            .get("order")
            .and_then(Value::as_u64)
            .and_then(|order| u32::try_from(order).ok());
        preset.name = config
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        preset.description = config
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if value_has_unresolved(config) {
            preset.broken = diagnostic.clone();
        }
        registry.insert(preset);
        any = true;
    }
    any.then(|| std::sync::Arc::new(registry))
}

fn value_has_unresolved(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(value_has_unresolved),
        Value::Object(map) => {
            map.get("unresolved")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || map.values().any(value_has_unresolved)
        }
        _ => false,
    }
}

/// Profile names this assembler knows.
#[must_use]
pub fn profile_names() -> &'static [&'static str] {
    &["acp", "headless", "sdk", "sdk-minimal", "web"]
}

/// Borrowed so a test can name the service map without importing `BTreeMap` twice.
#[allow(dead_code)]
pub type ServiceMap = BTreeMap<String, Value>;

#[cfg(test)]
mod tests {
    use super::*;

    fn linux(profile: &str) -> BundleEnv {
        let mut env = BundleEnv::for_profile(profile);
        env.environment.platform = "linux".to_owned();
        env.environment.cwd = Some("/work".to_owned());
        env.environment.dsh_home = Some("/home/dsh".to_owned());
        env
    }

    #[test]
    fn fixtures_parse_without_js() {
        for layer in [
            "base",
            "headless",
            "acp",
            "sdk",
            "sdk-minimal",
            "web",
            "preset-standard",
            "preset-ptc",
            "preset-minimal",
            "preset-cordis",
        ] {
            let patches = fixture_patches(layer).unwrap_or_else(|error| panic!("{layer}: {error}"));
            assert!(!patches.is_empty(), "{layer}");
        }
    }

    #[test]
    fn shell_stacks_are_symmetric_across_platforms() {
        for (platform, bash, pwsh) in [
            ("linux", true, false),
            ("win32", false, true),
            ("darwin", true, false),
        ] {
            let mut env = linux("acp");
            env.environment.platform = platform.to_owned();
            let tree = compose("acp", &env).unwrap();
            for (id, enabled) in [
                ("tool-bash", bash),
                ("bash-sandbox", bash),
                ("tool-pwsh", pwsh),
                ("pwsh-sandbox", pwsh),
            ] {
                let row = tree.row(id).unwrap_or_else(|| panic!("missing {id}"));
                assert_eq!(row.enabled, enabled, "{id} on {platform}");
            }
        }
    }

    #[test]
    fn headless_disables_interactive_services_and_grants_add_dir() {
        let mut env = linux("headless");
        env.environment.vars.remove("DSH_PERMISSION_MODE");
        env.headless.additional_writable_roots = Some(vec!["/repo/.git".to_owned()]);
        env.headless.task = Some("run the tests".to_owned());
        env.headless.json = true;
        let tree = compose("headless", &env).unwrap();
        for id in ["credentials", "authorization", "deepseek-account", "hmr"] {
            assert!(!tree.row(id).unwrap().enabled, "{id}");
        }
        assert!(tree.row("session-title-llm").unwrap().enabled);
        let sandbox = tree.row("sandbox-policy").unwrap();
        let config = sandbox.config.as_ref().unwrap();
        assert_eq!(config["workspaceRoot"], "/work");
        assert_eq!(
            config["additionalWritableRoots"],
            serde_json::json!(["/repo/.git"])
        );
        assert_eq!(config["mode"], "workspace-write");
        let runner = tree.row("headless-runner").unwrap();
        assert_eq!(runner.config.as_ref().unwrap()["task"], "run the tests");
        assert_eq!(runner.config.as_ref().unwrap()["json"], true);
        assert_eq!(
            runner.inject.as_ref().unwrap(),
            &serde_json::json!(["headlessStartup"])
        );
    }

    #[test]
    fn acp_and_sdk_gates_match_their_patches() {
        let acp = compose("acp", &linux("acp")).unwrap();
        assert!(!acp.row("session-title-llm").unwrap().enabled);
        assert!(!acp.row("hmr").unwrap().enabled);
        let bridge = acp.row("acp").unwrap();
        assert_eq!(
            bridge.config.as_ref().unwrap()["model"],
            "deepseek-v4-flash"
        );
        assert_eq!(
            bridge.config.as_ref().unwrap()["provider"],
            "deepseek-official"
        );
        assert_eq!(
            bridge.inject.as_ref().unwrap(),
            &serde_json::json!(["acpAppStartup"])
        );

        let mut env = linux("sdk");
        env.environment.vars.remove("DSH_MAX_TOKENS_AS_SUCCESS");
        let sdk = compose("sdk", &env).unwrap();
        assert!(!sdk.row("session-title-llm").unwrap().enabled);
        assert!(!sdk.row("hmr").unwrap().enabled);
        assert!(sdk.row("tool-plugin-manager").unwrap().enabled);
        assert_eq!(
            sdk.row("sdk-jsonrpc-server")
                .unwrap()
                .config
                .as_ref()
                .unwrap()["maxTokensAsSuccess"],
            true
        );
        let mut env = linux("sdk");
        env.environment
            .vars
            .insert("DSH_MAX_TOKENS_AS_SUCCESS".to_owned(), "false".to_owned());
        let sdk = compose("sdk", &env).unwrap();
        assert_eq!(
            sdk.row("sdk-jsonrpc-server")
                .unwrap()
                .config
                .as_ref()
                .unwrap()["maxTokensAsSuccess"],
            false
        );
    }

    #[test]
    fn sdk_minimal_is_a_standalone_tree() {
        let mut env = linux("sdk-minimal");
        env.environment.vars.remove("DSH_SYSTEM_PROMPT");
        env.environment.vars.remove("DSH_CONTEXT_WINDOW");
        let tree = compose("sdk-minimal", &env).unwrap();
        let ids = tree.declared_ids();
        assert_eq!(
            ids,
            vec![
                "sdk-app-startup",
                "sdk-jsonrpc-server",
                "deepseek-llm-api-extensions",
                "session-log-deepseek",
                "plugin-package-inventory-deepseek",
                "deepseek-auth",
                "llm-deepseek",
                "sandbox",
                "filesystem",
                "attachment-local",
                "tool-fs",
                "working-directory",
                "session-projection",
                "token-meter",
                "compaction-basic",
                "image-offload",
                "sandbox-policy",
                "subprocess",
                "pty",
                "terminal-bash",
                "terminal-pwsh",
                "timer",
                "llm",
                "session",
                "session-title",
                "system-prompt",
                "tools",
                "tool-executor-native",
                "mcp-resources",
                "agent",
                "llm-retry",
                "jobs",
                "agent-loop",
                "persistent-bash",
                "persistent-pwsh",
                "sessions",
                "session-checkpoint-policy",
            ]
        );
        assert!(tree.row("bash-sandbox").is_none());
        assert_eq!(
            tree.row("sdk-app-startup")
                .unwrap()
                .config
                .as_ref()
                .unwrap()["profile"],
            "sdk-minimal"
        );
        assert_eq!(
            tree.row("sdk-jsonrpc-server")
                .unwrap()
                .config
                .as_ref()
                .unwrap()["maxTokensAsSuccess"],
            false
        );
        let prompt = tree.row("system-prompt").unwrap().config.as_ref().unwrap();
        assert_eq!(prompt["includeHarnessIdentity"], false);
        assert_eq!(prompt["includeRuntimeContext"], false);
        assert_eq!(
            prompt["personaPrefix"],
            "You are a helpful software engineer assistant."
        );
        assert_eq!(
            tree.row("tool-fs").unwrap().config.as_ref().unwrap()["read"],
            false
        );
        assert_eq!(
            tree.row("sandbox-policy").unwrap().config.as_ref().unwrap()["mode"],
            "danger-full-access"
        );
        assert!(!tree.row("terminal-pwsh").unwrap().enabled);
        assert!(tree.row("terminal-bash").unwrap().enabled);
        assert_eq!(
            tree.row("timer").unwrap().disposition,
            Disposition::CordisRefused
        );
        assert!(!tree.host_ids().contains(&"timer"));
        let llm = tree.row("llm-deepseek").unwrap().config.as_ref().unwrap();
        assert_eq!(llm["defaultContextWindow"], 1_000_000);
        assert_eq!(llm["apiKeyEnv"], "DEEPSEEK_API_KEY");
    }

    #[test]
    fn web_presets_mount_host_tools_and_skip_client_ui_and_cordis() {
        let mut env = linux("web");
        env.web.public_url = Some("https://app.example/ui".to_owned());
        env.web.host = Some("127.0.0.1".to_owned());
        env.web.port = Some(8080);
        let tree = compose("web", &env).unwrap();
        assert!(tree.host_ids().contains(&"tool-bash"));
        assert!(!tree.row("tool-pwsh").unwrap().enabled);
        assert!(
            tree.rows
                .iter()
                .any(|row| row.disposition == Disposition::ClientUi)
        );
        assert!(tree.host_ids().iter().all(|id| {
            tree.row(id)
                .is_none_or(|row| row.disposition != Disposition::ClientUi)
        }));
        assert!(
            tree.unresolved
                .iter()
                .any(|item| item.contains("dsh-agent-preset/skills"))
        );
        let presets = agent_presets_from_profile(&tree).expect("web presets");
        let standard = presets.get("standard").expect("standard");
        assert!(
            standard
                .broken
                .as_deref()
                .is_some_and(|broken| broken.contains("dsh-agent-preset/skills")),
            "{:?}",
            standard.broken
        );
        assert!(presets.get("minimal").expect("minimal").broken.is_none());
        assert!(tree.rows.iter().any(|row| row.id == "tool-cordis" && row.disposition == Disposition::CordisRefused));
        let server = tree.row("webserver").unwrap().config.as_ref().unwrap();
        assert_eq!(server["host"], "127.0.0.1");
        assert_eq!(server["port"], 8080);
        assert_eq!(
            tree.row("web-runtime").unwrap().config.as_ref().unwrap()["publicUrl"],
            "https://app.example/ui"
        );
        assert!(tree.row("preset-standard").is_some());
        assert!(tree.row("preset-minimal").is_some());
        assert!(tree.row("preset-cordis").is_some());
        assert!(tree.row("preset-ptc").is_some());
    }

    #[test]
    fn an_unknown_profile_fails_closed() {
        let error = compose("cordis-invented", &linux("cordis-invented")).unwrap_err();
        assert!(error.contains("unknown bundle profile"));
    }

    #[test]
    fn plugin_manager_follows_the_profile_service() {
        let tree = compose("headless", &linux("headless")).unwrap();
        assert!(tree.row("plugin-manager").unwrap().enabled);
        let mut env = linux("headless");
        env.environment
            .services
            .retain(|service| service != "profileContext");
        env.environment.profile = None;
        // compose republishes the service for a named profile. The row's own `when` is what the
        // fixture translated, so a profile boot enables it.
        let tree = compose("headless", &env).unwrap();
        assert!(tree.row("plugin-manager").unwrap().enabled);
    }
}
