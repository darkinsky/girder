//! The `pnpm` process Host `plugin-manager` actually runs.
//!
//! The decision layer in [`crate::boot::install`] classifies a run after it has ended. This module
//! is the run: `pnpm view`, `pnpm add`, and the `allowBuilds` map `pnpm-workspace.yaml` keeps.
//! A missing `pnpm` is `pnpm-missing`. A missing registry answer is a refusal. Neither path invents
//! a version list.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use serde_norway::{Mapping, Value as Yaml};

use crate::boot::install::{
    FailedAt, InstallFailureFacts, InstallFailureKind, NewerVersionsError, ParsedSpec,
    PublishedVersion, Registries, RegistryRequest, SemVer, attribute_failure,
    classify_install_failure, newer_versions, registry_plan,
};
use crate::util::atomic_write::{self, Mode};

/// Fields `pnpm view <name> versions time dist-tags --json` prints.
const VERSION_LIST_FIELDS: [&str; 3] = ["versions", "time", "dist-tags"];
/// Fields read for one exact version.
const VERSION_FIELDS: [&str; 6] = [
    "name",
    "version",
    "engines",
    "peerDependencies",
    "deprecated",
    "dsh",
];
/// How many newer versions a listing returns. The rest are counted in `omitted`.
const VERSION_LIST_LIMIT: usize = 20;
/// `pnpm view` bound. A registry that does not answer is a failure, not a hang.
const VIEW_TIMEOUT: Duration = Duration::from_secs(20);
/// `pnpm add` bound. Longer than a view because it may unpack a tarball.
const ADD_TIMEOUT: Duration = Duration::from_secs(120);
/// The value pnpm leaves while a build script still needs a decision.
const UNDECIDED_BUILD: &str = "set this to true or false";
/// Captured output kept on a failure. The tail is what classification reads.
const OUTPUT_CAP: usize = 256 * 1024;

/// One finished `pnpm` process.
#[derive(Clone, Debug)]
pub struct PnpmRun {
    /// Exit status, when the process produced one.
    pub status: Option<i32>,
    /// Standard output, ANSI stripped, capped.
    pub stdout: String,
    /// Standard error, ANSI stripped, capped.
    pub stderr: String,
    /// The run was killed because it outlived its bound.
    pub timed_out: bool,
    /// Spawn error code. `ENOENT` means the executable was not found.
    pub cause_code: Option<String>,
}

/// The executable a deployment named, or `pnpm` on `PATH`.
///
/// `GIRDER_PNPM` overrides the default for one process. Tests that run beside each other pass a
/// command into [`crate::boot::plugin_entries::Registry::set_pnpm_command`] instead, because an
/// environment variable is process-wide.
#[must_use]
pub fn configured_command() -> String {
    std::env::var("GIRDER_PNPM").unwrap_or_else(|_| "pnpm".to_owned())
}

/// Run `command` with `args` in `cwd`, reading both pipes on side threads so a full pipe cannot
/// stall the child.
pub fn run_pnpm(command: &str, args: &[String], cwd: &Path, timeout: Duration) -> PnpmRun {
    let mut command = Command::new(command);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let code = if error.kind() == std::io::ErrorKind::NotFound {
                "ENOENT"
            } else {
                "EIO"
            };
            return PnpmRun {
                status: None,
                stdout: String::new(),
                stderr: error.to_string(),
                timed_out: false,
                cause_code: Some(code.to_owned()),
            };
        }
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = thread::spawn(move || read_capped(stdout));
    let err_thread = thread::spawn(move || read_capped(stderr));
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if started.elapsed() > timeout => {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let stdout = strip_ansi(&out_thread.join().unwrap_or_default());
    let stderr = strip_ansi(&err_thread.join().unwrap_or_default());
    PnpmRun {
        status,
        stdout,
        stderr,
        timed_out,
        cause_code: None,
    }
}

fn read_capped(pipe: Option<impl Read>) -> String {
    let Some(mut pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 8192];
    while buf.len() < OUTPUT_CAP {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let room = OUTPUT_CAP - buf.len();
                buf.extend_from_slice(&chunk[..n.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// The `{ error: { code, message } }` object `pnpm view --json` prints on stdout.
#[must_use]
pub fn printed_error(printed: &str) -> String {
    let Ok(parsed) = serde_json::from_str::<Value>(printed.trim()) else {
        return String::new();
    };
    let Some(error) = parsed.get("error").filter(|value| value.is_object()) else {
        return String::new();
    };
    [error.get("code"), error.get("message")]
        .into_iter()
        .filter_map(|part| part.and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("  ")
}

fn failure_of(run: &PnpmRun) -> (InstallFailureKind, String) {
    let printed = printed_error(run.stdout.trim());
    let log = [
        run.stderr.trim(),
        printed.as_str(),
        run.cause_code.as_deref().unwrap_or(""),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n");
    let facts = InstallFailureFacts {
        log: &log,
        cause_code: run.cause_code.as_deref(),
        timed_out: run.timed_out,
    };
    let kind = classify_install_failure(&facts);
    let reason = if run.timed_out {
        format!("pnpm view timed out after {}ms", VIEW_TIMEOUT.as_millis())
    } else if kind == InstallFailureKind::PnpmMissing {
        "pnpm is not installed".to_owned()
    } else if !log.is_empty() {
        log
    } else if !run.stdout.trim().is_empty() {
        run.stdout.trim().to_owned()
    } else {
        format!("pnpm exited with {:?}", run.status)
    };
    (kind, reason)
}

fn problem_of(kind: InstallFailureKind) -> &'static str {
    match kind {
        InstallFailureKind::NotFound | InstallFailureKind::NoMatchingVersion => "not-found",
        InstallFailureKind::Network | InstallFailureKind::Timeout => "network",
        _ => "unknown",
    }
}

fn view_args(spec: &str, fields: &[&str], registry: Option<&str>) -> Vec<String> {
    let mut args = vec!["view".to_owned(), spec.to_owned()];
    args.extend(fields.iter().map(|field| (*field).to_owned()));
    args.push("--json".to_owned());
    if let Some(registry) = registry {
        args.push(format!("--registry={registry}"));
    }
    args.push("--config.fetch-retries=0".to_owned());
    args
}

struct Asked {
    answer: Value,
    registry: Option<String>,
    attempts: Vec<Value>,
}

fn ask_registries(
    command: &str,
    cwd: &Path,
    spec: &str,
    fields: &[&str],
    plan: &[Option<String>],
    parsed: &ParsedSpec,
) -> Result<Asked, Value> {
    let mut attempts = Vec::new();
    for (index, registry) in plan.iter().enumerate() {
        let run = run_pnpm(
            command,
            &view_args(spec, fields, registry.as_deref()),
            cwd,
            VIEW_TIMEOUT,
        );
        let failed = run.status != Some(0) || run.cause_code.is_some() || run.timed_out;
        if failed {
            let (kind, reason) = failure_of(&run);
            let problem = problem_of(kind);
            attempts.push(json!({
                "registry": registry,
                "problem": problem,
                "reason": reason,
            }));
            let more = index + 1 < plan.len()
                && attribute_failure(kind, &reason, parsed) == FailedAt::Registry;
            if more {
                continue;
            }
            return Err(json!({
                "status": "refused",
                "problem": problem,
                "reason": reason,
                "attempts": attempts,
            }));
        }
        let printed = run.stdout.trim();
        match serde_json::from_str::<Value>(if printed.is_empty() { "null" } else { printed }) {
            Ok(answer) => {
                attempts.push(json!({ "registry": registry }));
                return Ok(Asked {
                    answer,
                    registry: registry.clone(),
                    attempts,
                });
            }
            Err(error) => {
                let reason = format!("unreadable pnpm view output: {error}");
                attempts.push(json!({
                    "registry": registry,
                    "problem": "unknown",
                    "reason": reason,
                }));
                return Err(json!({
                    "status": "refused",
                    "problem": "unknown",
                    "reason": reason,
                    "attempts": attempts,
                }));
            }
        }
    }
    Err(json!({
        "status": "refused",
        "problem": "unknown",
        "reason": "no registry was asked",
        "attempts": attempts,
    }))
}

/// Why `listVersions` will not ask a registry, or the facts a listing needs.
pub enum VersionTarget {
    /// The bundle is not a registry package under its own name.
    Refused(&'static str),
    /// A registry package. `installed` is its semver.
    Registry { installed: String },
}

/// The refusal or listing target for one installed bundle — upstream `updateRefusal`'s registry half.
#[must_use]
pub fn version_target(name: &str, version: &str, spec: &str) -> VersionTarget {
    if spec.is_empty() {
        return VersionTarget::Refused("not-installed");
    }
    if SemVer::parse(version).is_none() {
        return VersionTarget::Refused("no-semver");
    }
    match crate::boot::install::parse_install_spec(spec) {
        Ok(ParsedSpec::Git { .. }) => VersionTarget::Refused("git"),
        Ok(ParsedSpec::Registry {
            name: spec_name,
            range,
            ..
        }) if spec_name == name && !range.as_deref().unwrap_or("").contains(':') => {
            VersionTarget::Registry {
                installed: version.to_owned(),
            }
        }
        _ => VersionTarget::Refused("neither"),
    }
}

/// The sentence upstream returns for each [`VersionTarget::Refused`] arm.
#[must_use]
pub fn refusal_reason(name: &str, kind: &str) -> String {
    match kind {
        "not-installed" => {
            format!("{name} is not a third-party package installed in this profile")
        }
        "no-semver" => format!("{name} declares no semver version"),
        "git" => format!("{name} is installed from Git, which lists no versions"),
        _ => format!(
            "{name} is installed neither from a registry under its own name nor from a Git commit"
        ),
    }
}

fn version_object(published: &PublishedVersion, facts: VersionFacts) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("version".to_owned(), json!(published.version));
    if let Some(at) = &published.published_at {
        object.insert("publishedAt".to_owned(), json!(at));
    }
    object.insert("tags".to_owned(), json!(published.tags));
    object.insert("prerelease".to_owned(), json!(published.prerelease));
    object.insert("bundle".to_owned(), json!(facts.bundle));
    if let Some(deprecated) = facts.deprecated {
        object.insert("deprecated".to_owned(), json!(deprecated));
    }
    if let Some(incompatible) = facts.incompatible {
        object.insert("incompatible".to_owned(), incompatible);
    }
    Value::Object(object)
}

struct VersionFacts {
    bundle: bool,
    deprecated: Option<String>,
    incompatible: Option<Value>,
    manifest: Value,
}

fn version_facts(answer: &Value, name: &str, version: &str) -> VersionFacts {
    let fields = match answer {
        Value::Array(items) => items.last().and_then(Value::as_object),
        Value::Object(fields) => Some(fields),
        _ => None,
    };
    let fields = fields.cloned().unwrap_or_default();
    let package_name = fields
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(name)
        .to_owned();
    let package_version = fields
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or(version)
        .to_owned();
    let bundle = fields
        .get("dsh")
        .and_then(Value::as_object)
        .and_then(|dsh| dsh.get("bundle"))
        .is_some_and(Value::is_object);
    let deprecated = fields
        .get("deprecated")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let mut manifest = serde_json::Map::new();
    manifest.insert("name".to_owned(), json!(package_name));
    manifest.insert("version".to_owned(), json!(package_version));
    if let Some(engines) = fields.get("engines") {
        manifest.insert("engines".to_owned(), engines.clone());
    }
    if let Some(peers) = fields.get("peerDependencies") {
        manifest.insert("peerDependencies".to_owned(), peers.clone());
    }
    VersionFacts {
        bundle,
        deprecated,
        incompatible: None,
        manifest: Value::Object(manifest),
    }
}

/// Published versions newer than `installed`, from `pnpm view`.
///
/// `registry` is the registry asked first. `None` asks the one pnpm's own configuration names.
#[must_use]
pub fn list_versions(
    command: &str,
    cwd: &Path,
    name: &str,
    installed: &str,
    registry: Option<&str>,
    exemptions: &BTreeMap<String, Vec<String>>,
    runtime_version: &str,
) -> Value {
    let parsed = ParsedSpec::Registry {
        spec: name.to_owned(),
        name: name.to_owned(),
        range: None,
    };
    let configured = Registries::default();
    let requested = match registry {
        Some(url) => RegistryRequest::Url(url.to_owned()),
        None => RegistryRequest::Configured,
    };
    let plan = registry_plan(&requested, &configured)
        .unwrap_or_else(|_| vec![registry.map(str::to_owned)]);
    let asked = match ask_registries(command, cwd, name, &VERSION_LIST_FIELDS, &plan, &parsed) {
        Ok(asked) => asked,
        Err(refusal) => return refusal,
    };
    let newer = match newer_versions(&asked.answer, installed) {
        Ok(newer) => newer,
        Err(NewerVersionsError::NoVersions) => {
            return json!({
                "status": "refused",
                "problem": "unknown",
                "reason": "pnpm view answered no versions",
                "attempts": asked.attempts,
            });
        }
        Err(NewerVersionsError::InvalidInstalled { installed }) => {
            return json!({
                "status": "refused",
                "problem": "unknown",
                "reason": format!("the installed version is not a semantic version: {installed}"),
                "attempts": asked.attempts,
            });
        }
    };
    let omitted = newer.len().saturating_sub(VERSION_LIST_LIMIT);
    let mut versions = Vec::new();
    let one = vec![asked.registry.clone()];
    for published in newer.into_iter().take(VERSION_LIST_LIMIT) {
        let spec = format!("{name}@{}", published.version);
        let exact = ParsedSpec::Registry {
            spec: spec.clone(),
            name: name.to_owned(),
            range: Some(published.version.clone()),
        };
        let answer = match ask_registries(command, cwd, &spec, &VERSION_FIELDS, &one, &exact) {
            Ok(answer) => answer,
            Err(mut refusal) => {
                let mut attempts = asked.attempts.clone();
                if let Some(extra) = refusal.get_mut("attempts").and_then(Value::as_array_mut) {
                    if attempts.len() > 1 {
                        attempts.pop();
                    } else {
                        attempts.clear();
                    }
                    attempts.append(extra);
                }
                refusal["attempts"] = json!(attempts);
                return refusal;
            }
        };
        let mut facts = version_facts(&answer.answer, name, &published.version);
        facts.incompatible = incompatible_of(&facts.manifest, exemptions, runtime_version);
        versions.push(version_object(&published, facts));
    }
    json!({
        "status": "listed",
        "installed": installed,
        "registry": asked.registry,
        "attempts": asked.attempts,
        "versions": versions,
        "omitted": omitted,
    })
}

fn incompatible_of(
    manifest: &Value,
    exemptions: &BTreeMap<String, Vec<String>>,
    runtime_version: &str,
) -> Option<Value> {
    let issue = crate::boot::app::evaluate_plugin_compatibility(
        manifest,
        exemptions,
        runtime_version,
        &crate::boot::market_compat::satisfies,
    )
    .ok()
    .flatten()?;
    if issue.exempted {
        return None;
    }
    Some(json!({
        "name": issue.name,
        "version": issue.version,
        "runtimeVersion": issue.runtime_version,
        "requirements": issue.requirements,
    }))
}

/// Where `pnpm add` put the package, when the run succeeded.
pub struct AddedPackage {
    /// The unpacked package directory under `node_modules`.
    pub directory: PathBuf,
}

/// Install a non-file registry spec with `pnpm add`.
///
/// # Errors
///
/// The child is missing, the run fails, or the package directory is not where pnpm unpacks it.
pub fn add_package(
    command: &str,
    cwd: &Path,
    spec: &str,
    package_name: &str,
    registry: Option<&str>,
) -> Result<AddedPackage, String> {
    let mut args = vec!["add".to_owned(), spec.to_owned()];
    if let Some(registry) = registry {
        args.push(format!("--registry={registry}"));
    }
    args.push("--config.fetch-retries=0".to_owned());
    let run = run_pnpm(command, &args, cwd, ADD_TIMEOUT);
    let failed = run.status != Some(0) || run.cause_code.is_some() || run.timed_out;
    if failed {
        let (kind, reason) = failure_of(&run);
        if kind == InstallFailureKind::BuildBlocked {
            let pending = record_pending_builds(cwd, &format!("{}\n{}", run.stdout, run.stderr))
                .unwrap_or_default();
            return Err(format!(
                "code=build-blocked; {reason}; pendingBuilds={}",
                serde_json::to_string(&pending).unwrap_or_else(|_| "[]".to_owned())
            ));
        }
        let label = kind.label();
        return Err(format!("code={label}; {reason}"));
    }
    let directory = node_modules_dir(cwd, package_name);
    if !directory.join("package.json").is_file() {
        return Err(format!(
            "code=unexpected-package; pnpm add finished without {package_name} in node_modules"
        ));
    }
    Ok(AddedPackage { directory })
}

fn node_modules_dir(cwd: &Path, name: &str) -> PathBuf {
    let mut path = cwd.join("node_modules");
    for part in name.split('/') {
        path.push(part);
    }
    path
}

/// Approve pending build scripts. Names that are not still pending are `stale-approval`, and
/// nothing is written.
///
/// # Errors
///
/// `stale-approval` when a name is not pending, or the workspace file is not a mapping.
pub fn approve_builds(dir: &Path, names: &[String]) -> Result<(), String> {
    let mut policy = read_policy(dir)?;
    if names
        .iter()
        .any(|name| !policy.pending.iter().any(|pending| pending == name))
    {
        return Err("stale-approval".to_owned());
    }
    if names.is_empty() {
        return Ok(());
    }
    for name in names {
        set_allow(&mut policy.document, name, Yaml::Bool(true));
    }
    write_policy(dir, &policy.document)
}

/// Record build scripts a failed run named, then return every exact key still awaiting a decision.
///
/// # Errors
///
/// The workspace file exists and is not a YAML mapping.
pub fn record_pending_builds(dir: &Path, output: &str) -> Result<Vec<String>, String> {
    let mut policy = read_policy(dir)?;
    let mut added = Vec::new();
    for name in blocked_build_names(output) {
        if policy.keys.iter().any(|key| key == &name) {
            continue;
        }
        set_allow(
            &mut policy.document,
            &name,
            Yaml::String(UNDECIDED_BUILD.to_owned()),
        );
        policy.keys.push(name.clone());
        added.push(name);
    }
    if !added.is_empty() {
        write_policy(dir, &policy.document)?;
    }
    policy.pending.extend(added);
    Ok(policy.pending)
}

/// Exact `allowBuilds` keys a pnpm log reported as ignored or refused to prepare.
#[must_use]
pub fn blocked_build_names(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        if let Some(rest) = line.split("Ignored build scripts: ").nth(1) {
            for name in rest.split(',') {
                push_build_name(&mut names, name);
            }
        }
    }
    if let Some(name) = git_dep_prepare_name(output) {
        push_build_name(&mut names, &name);
    }
    names
}

fn push_build_name(names: &mut Vec<String>, name: &str) {
    let name = name.trim();
    if name.is_empty() || name.contains('*') || name.contains('?') || carries_credential(name) {
        return;
    }
    names.push(name.to_owned());
}

fn git_dep_prepare_name(output: &str) -> Option<String> {
    let start = output.find("ERR_PNPM_GIT_DEP_PREPARE_NOT_ALLOWED")?;
    let tail = &output[start..];
    let allow = tail.find("allowBuilds:")?;
    let after = &tail[allow + "allowBuilds:".len()..];
    for line in after.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let name = trimmed.strip_suffix(": true")?.trim();
        return Some(name.to_owned());
    }
    None
}

fn carries_credential(key: &str) -> bool {
    let Some(at) = key.find("@git+") else {
        return false;
    };
    let url = key[at + "@git+".len()..].split('#').next().unwrap_or("");
    let Some(rest) = url.split("://").nth(1) else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or(rest);
    host.contains('@')
}

struct Policy {
    document: Yaml,
    pending: Vec<String>,
    keys: Vec<String>,
}

fn read_policy(dir: &Path) -> Result<Policy, String> {
    let path = dir.join("pnpm-workspace.yaml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "{}\n".to_owned(),
        Err(error) => return Err(error.to_string()),
    };
    let document: Yaml = if text.trim().is_empty() {
        Yaml::Mapping(Mapping::new())
    } else {
        serde_norway::from_str(&text).map_err(|error| error.to_string())?
    };
    let Yaml::Mapping(_) = &document else {
        return Err("pnpm-workspace.yaml must be a YAML mapping".to_owned());
    };
    let mut keys = Vec::new();
    let mut pending = Vec::new();
    if let Some(Yaml::Mapping(builds)) = mapping_get(&document, "allowBuilds") {
        for (key, value) in builds {
            let Some(name) = key.as_str() else {
                continue;
            };
            keys.push(name.to_owned());
            if name.contains('*') || name.contains('?') {
                continue;
            }
            if value.as_str() == Some(UNDECIDED_BUILD) {
                pending.push(name.to_owned());
            }
        }
    } else if mapping_get(&document, "allowBuilds").is_some() {
        return Err("allowBuilds must be a YAML mapping".to_owned());
    }
    Ok(Policy {
        document,
        pending,
        keys,
    })
}

fn mapping_get<'a>(document: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    let Yaml::Mapping(map) = document else {
        return None;
    };
    map.get(Yaml::String(key.to_owned()))
}

fn set_allow(document: &mut Yaml, name: &str, value: Yaml) {
    if !matches!(document, Yaml::Mapping(_)) {
        *document = Yaml::Mapping(Mapping::new());
    }
    let Yaml::Mapping(root) = document else {
        return;
    };
    let key = Yaml::String("allowBuilds".to_owned());
    if !matches!(root.get(&key), Some(Yaml::Mapping(_))) {
        root.insert(key.clone(), Yaml::Mapping(Mapping::new()));
    }
    if let Some(Yaml::Mapping(builds)) = root.get_mut(&key) {
        builds.insert(Yaml::String(name.to_owned()), value);
    }
}

fn write_policy(dir: &Path, document: &Yaml) -> Result<(), String> {
    let rendered = serde_norway::to_string(document).map_err(|error| error.to_string())?;
    let path = dir.join("pnpm-workspace.yaml");
    atomic_write::write_atomic(&path, rendered.as_bytes(), Mode::PRIVATE)
        .map_err(|error| error.to_string())
}

/// Ensure a profile directory exists and forward `args` to pnpm inside it.
pub fn forward_plugin(profile_dir: &Path, command: &str, args: &[String]) -> PnpmRun {
    if let Err(error) = std::fs::create_dir_all(profile_dir) {
        return PnpmRun {
            status: Some(1),
            stdout: String::new(),
            stderr: error.to_string(),
            timed_out: false,
            cause_code: None,
        };
    }
    let manifest = profile_dir.join("package.json");
    if !manifest.exists() {
        let _ = std::fs::write(&manifest, b"{\"private\":true}\n");
    }
    run_pnpm(command, args, profile_dir, ADD_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_pnpm_is_enoent() {
        let run = run_pnpm(
            "/girder-no-such-pnpm",
            &["view".to_owned(), "pkg".to_owned()],
            &std::env::temp_dir(),
            Duration::from_secs(2),
        );
        assert_eq!(run.cause_code.as_deref(), Some("ENOENT"));
        let (kind, _) = failure_of(&run);
        assert_eq!(kind, InstallFailureKind::PnpmMissing);
    }

    #[test]
    fn ignored_build_names_skip_wildcards_and_credentials() {
        let output =
            "Ignored build scripts: left, *, user:pass@git+https://user:secret@host/repo.git\n";
        assert_eq!(blocked_build_names(output), vec!["left".to_owned()]);
    }

    #[test]
    fn approve_writes_only_pending_names() {
        let dir = std::env::temp_dir().join(format!(
            "girder-pnpm-approve-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        std::fs::write(
            dir.join("pnpm-workspace.yaml"),
            "allowBuilds:\n  native: \"set this to true or false\"\n",
        )
        .expect("yaml");
        let error = approve_builds(&dir, &["other".to_owned()]).expect_err("stale");
        assert_eq!(error, "stale-approval");
        assert!(
            std::fs::read_to_string(dir.join("pnpm-workspace.yaml"))
                .expect("unchanged")
                .contains("set this to true or false")
        );
        approve_builds(&dir, &["native".to_owned()]).expect("approve");
        let saved = std::fs::read_to_string(dir.join("pnpm-workspace.yaml")).expect("saved");
        assert!(
            saved.contains("native: true") || saved.contains("native:true"),
            "{saved}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_scripted_view_lists_a_newer_version() {
        let dir = std::env::temp_dir().join(format!(
            "girder-pnpm-view-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let script = dir.join("pnpm");
        std::fs::write(
            &script,
            "#!/bin/sh\ncase \"$*\" in\n  *versions*)\n    printf '%s\\n' '{\"versions\":[\"1.0.0\",\"1.2.0\"],\"time\":{\"1.2.0\":\"2024-01-02T00:00:00.000Z\"},\"dist-tags\":{\"latest\":\"1.2.0\"}}'\n    ;;\n  *)\n    printf '%s\\n' '{\"name\":\"demo\",\"version\":\"1.2.0\",\"dsh\":{\"bundle\":{}}}'\n    ;;\nesac\nexit 0\n",
        )
        .expect("script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).expect("meta").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).expect("chmod");
        }
        let listed = list_versions(
            &script.display().to_string(),
            &dir,
            "demo",
            "1.0.0",
            None,
            &BTreeMap::new(),
            "1.0.0",
        );
        assert_eq!(listed["status"], "listed", "{listed}");
        assert_eq!(listed["versions"][0]["version"], "1.2.0");
        assert_eq!(listed["versions"][0]["bundle"], true);
        assert_eq!(listed["versions"][0]["tags"][0], "latest");
        assert_eq!(listed["omitted"], 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
