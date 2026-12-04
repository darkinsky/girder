//! Turns an install spec into a package directory.
//!
//! A path is used as it is. A tarball is extracted, a git spec is cloned, and a registry spec is
//! read from the npm registry (or a `file:` registry a test can serve). Downloads go through
//! `curl`, clones through `git`, and archives through `tar`. A missing tool is an error that names
//! the tool, not a silent fallback that pretends the package was installed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::boot::install::{OFFICIAL_NPM_REGISTRY, ParsedSpec, is_exact_plugin_version};

/// Cancellation and the child a fetch is allowed to kill.
#[derive(Clone)]
pub struct FetchControl {
    /// The install this fetch belongs to.
    pub id: String,
    /// Set when `cancelInstall` asks the fetch to stop.
    pub cancel: Arc<AtomicBool>,
    /// The child to kill, when one is running.
    pub pid: Arc<Mutex<Option<u32>>>,
}

impl FetchControl {
    /// A control that nothing is waiting to cancel.
    #[must_use]
    pub fn idle(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            cancel: Arc::new(AtomicBool::new(false)),
            pid: Arc::new(Mutex::new(None)),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// A directory that holds one package, and the temporary tree the caller must delete.
pub struct Materialized {
    /// The package root, which contains `package.json`.
    pub directory: PathBuf,
    /// The temporary fetch to delete after the package has been copied. `None` for a user path.
    pub cleanup: Option<PathBuf>,
}

/// Resolves `parsed` into a package directory.
///
/// # Errors
///
/// A range that is not an exact version, a URL that carries credentials, a missing `curl`/`git`/`tar`,
/// or a fetch that was cancelled.
pub fn materialize(
    parsed: &ParsedSpec,
    registry: Option<&str>,
    control: &FetchControl,
) -> Result<Materialized, String> {
    if control.cancelled() {
        return Err("the install was cancelled".to_owned());
    }
    if has_credentials(parsed.spec()) {
        return Err(
            "the spec embeds credentials; put them in a credential store instead".to_owned(),
        );
    }
    match parsed {
        ParsedSpec::Path { path, .. } => Ok(Materialized {
            directory: PathBuf::from(path),
            cleanup: None,
        }),
        ParsedSpec::Tarball { spec, path, .. } => {
            let dest = scratch_dir()?;
            let archive = match path {
                Some(path) => PathBuf::from(path),
                None => {
                    let archive = dest.join("package.tgz");
                    download(spec, &archive, control)
                        .map_err(|error| format!("code=tarball; {error}"))?;
                    archive
                }
            };
            extract_tarball(&archive, &dest, control)
                .map_err(|error| format!("code=tarball; {error}"))?;
            Ok(Materialized {
                directory: package_root(&dest),
                cleanup: Some(dest),
            })
        }
        ParsedSpec::Git { spec, .. } => {
            let dest = scratch_dir()?;
            clone_git(spec, &dest, control).map_err(|error| format!("code=git_fetch; {error}"))?;
            Ok(Materialized {
                directory: package_root(&dest),
                cleanup: Some(dest),
            })
        }
        ParsedSpec::Registry { name, range, .. } => {
            let version = match range.as_deref() {
                Some("latest") => "latest",
                Some(version) if is_exact_plugin_version(version) => version,
                Some(version) => {
                    return Err(format!(
                        "code=registry_fetch; `{version}` is a range, and this installer only fetches an exact version or `latest`"
                    ));
                }
                None => {
                    return Err(
                        "code=registry_fetch; a registry spec needs an exact version or `latest`"
                            .to_owned(),
                    );
                }
            };
            let dest = scratch_dir()?;
            fetch_registry(registry, name, version, &dest, control)
                .map_err(|error| format!("code=registry_fetch; {error}"))?;
            Ok(Materialized {
                directory: package_root(&dest),
                cleanup: Some(dest),
            })
        }
    }
}

fn fetch_registry(
    registry: Option<&str>,
    name: &str,
    version: &str,
    dest: &Path,
    control: &FetchControl,
) -> Result<(), String> {
    let registry = registry.unwrap_or(OFFICIAL_NPM_REGISTRY);
    let document = if let Some(root) = file_url_path(registry) {
        let path = root.join(encode_name(name)).join(version);
        std::fs::read_to_string(&path)
            .or_else(|_| std::fs::read_to_string(format!("{}.json", path.display())))
            .map_err(|error| error.to_string())?
    } else {
        let url = format!(
            "{}/{}/{}",
            registry.trim_end_matches('/'),
            encode_name(name),
            version
        );
        let body = dest.join("registry.json");
        download(&url, &body, control)?;
        std::fs::read_to_string(body).map_err(|error| error.to_string())?
    };
    let value: serde_json::Value = serde_json::from_str(&document)
        .map_err(|error| format!("the registry document is not json: {error}"))?;
    let tarball = value
        .pointer("/dist/tarball")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "the registry document has no dist.tarball".to_owned())?;
    let archive = dest.join("package.tgz");
    if let Some(path) = file_url_path(tarball) {
        std::fs::copy(path, &archive).map_err(|error| error.to_string())?;
    } else {
        download(tarball, &archive, control)?;
    }
    extract_tarball(&archive, dest, control)
}

fn clone_git(spec: &str, dest: &Path, control: &FetchControl) -> Result<(), String> {
    let (remote, branch) = git_remote(spec)?;
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg("protocol.file.allow=always")
        .arg("clone")
        .arg("--depth")
        .arg("1");
    if let Some(branch) = branch {
        command.arg("--branch").arg(branch);
    }
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(|error| error.to_string())?;
    }
    command.arg(remote).arg(dest);
    run(control, command)
}

fn git_remote(spec: &str) -> Result<(String, Option<String>), String> {
    let (base, branch) = spec
        .split_once('#')
        .map(|(base, branch)| (base, Some(branch.to_owned())))
        .unwrap_or((spec, None));
    if let Some(repo) = base.strip_prefix("github:") {
        return Ok((format!("https://github.com/{repo}.git"), branch));
    }
    if let Some(repo) = base.strip_prefix("gitlab:") {
        return Ok((format!("https://gitlab.com/{repo}.git"), branch));
    }
    if let Some(repo) = base.strip_prefix("bitbucket:") {
        return Ok((format!("https://bitbucket.org/{repo}.git"), branch));
    }
    if let Some(url) = base.strip_prefix("git+") {
        return Ok((url.to_owned(), branch));
    }
    Ok((base.to_owned(), branch))
}

fn extract_tarball(archive: &Path, dest: &Path, control: &FetchControl) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|error| error.to_string())?;
    let mut command = Command::new("tar");
    command.arg("-xzf").arg(archive).arg("-C").arg(dest);
    run(control, command)
}

fn download(url: &str, dest: &Path, control: &FetchControl) -> Result<(), String> {
    if let Some(path) = file_url_path(url) {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        std::fs::copy(path, dest).map_err(|error| error.to_string())?;
        return Ok(());
    }
    let mut command = Command::new("curl");
    command
        .arg("-fsSL")
        .arg("--max-time")
        .arg("60")
        .arg("-o")
        .arg(dest)
        .arg(url);
    run(control, command)
}

fn run(control: &FetchControl, mut command: Command) -> Result<(), String> {
    if control.cancelled() {
        return Err("the install was cancelled".to_owned());
    }
    let program = command.get_program().to_string_lossy().into_owned();
    command.stdout(Stdio::null()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{program} is not installed")
        } else {
            error.to_string()
        }
    })?;
    let stderr = child.stderr.take().map(|mut stderr| {
        thread::spawn(move || {
            use std::io::Read;
            let mut detail = String::new();
            let _ = stderr.read_to_string(&mut detail);
            detail
        })
    });
    if let Ok(mut slot) = control.pid.lock() {
        *slot = Some(child.id());
    }
    let status = loop {
        if control.cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(stderr) = stderr {
                let _ = stderr.join();
            }
            if let Ok(mut slot) = control.pid.lock() {
                *slot = None;
            }
            return Err("the install was cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(Duration::from_millis(30)),
            Err(error) => return Err(error.to_string()),
        }
    };
    if let Ok(mut slot) = control.pid.lock() {
        *slot = None;
    }
    if status.success() {
        if let Some(stderr) = stderr {
            let _ = stderr.join();
        }
        return Ok(());
    }
    let detail = stderr
        .and_then(|stderr| stderr.join().ok())
        .unwrap_or_default();
    let detail = detail.trim();
    if detail.is_empty() {
        Err(format!("the fetch command exited with {status}"))
    } else {
        Err(detail.to_owned())
    }
}

fn package_root(dest: &Path) -> PathBuf {
    if dest.join("package.json").is_file() {
        return dest.to_path_buf();
    }
    let nested = dest.join("package");
    if nested.join("package.json").is_file() {
        return nested;
    }
    if let Ok(entries) = std::fs::read_dir(dest) {
        for entry in entries.flatten() {
            if entry.path().join("package.json").is_file() {
                return entry.path();
            }
        }
    }
    dest.to_path_buf()
}

fn scratch_dir() -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let path = std::env::temp_dir().join(format!(
        "girder-plugin-fetch-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&path).map_err(|error| error.to_string())?;
    Ok(path)
}

fn encode_name(name: &str) -> String {
    name.replace('/', "%2F")
}

fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = rest.split_once('#').map_or(rest, |(path, _)| path);
    if path.is_empty() {
        return None;
    }
    Some(PathBuf::from(path))
}

fn has_credentials(spec: &str) -> bool {
    let Some(scheme) = spec.find("://") else {
        return false;
    };
    let rest = &spec[scheme + 3..];
    match rest.find('@') {
        Some(at) => !rest[..at].contains('/'),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancelled_command_stops() {
        let control = FetchControl::idle("job");
        let flag = Arc::clone(&control.cancel);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            flag.store(true, Ordering::Relaxed);
        });
        let mut command = Command::new("sleep");
        command.arg("30");
        let error = run(&control, command).expect_err("cancelled");
        assert!(error.contains("cancelled"), "{error}");
    }
}
