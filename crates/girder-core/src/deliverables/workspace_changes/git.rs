//! Git working-tree snapshots, tree diffs, and ignore checks.
//!
//! Upstream `packages/deliverables/workspace-changes/src/git.ts`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

use super::numstat::{NumstatEntry, parse_numstat};
use super::paths::{canonical_path, is_inside, to_posix};

/// Settled git command facts.
#[derive(Clone, Debug)]
pub struct GitRunResult {
    /// Exit code, or `None` when the process was killed.
    pub exit_code: Option<i32>,
    /// Collected stdout.
    pub stdout: String,
    /// Collected stderr.
    pub stderr: String,
    /// True when stdout exceeded the output cap.
    pub truncated: bool,
}

/// Bounds every git command runs under.
#[derive(Clone, Debug)]
pub struct GitLimits {
    /// Milliseconds before a command is terminated.
    pub timeout_ms: u64,
    /// In-memory stdout cap in bytes.
    pub output_max_bytes: usize,
}

/// Runs one resolved git executable with a scrubbed environment.
#[derive(Clone, Debug)]
pub struct GitRunner {
    executable: PathBuf,
    limits: GitLimits,
}

impl GitRunner {
    /// Builds a runner for `executable`.
    #[must_use]
    pub fn new(executable: impl Into<PathBuf>, limits: GitLimits) -> Self {
        Self {
            executable: executable.into(),
            limits,
        }
    }

    /// Run `git <args>` to completion.
    pub async fn run(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdin: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<GitRunResult, String> {
        if crate::e2b::host::e2b_active() {
            return self.run_e2b(args, cwd, env, stdin, max_bytes).await;
        }
        let mut command = Command::new(&self.executable);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_CONFIG_COUNT", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("LC_ALL", "C");
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("git {} failed to spawn: {error}", args.join(" ")))?;
        if let Some(data) = stdin
            && let Some(mut pipe) = child.stdin.take()
        {
            pipe.write_all(data.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
        }
        let timeout = Duration::from_millis(self.limits.timeout_ms.max(1));
        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .map_err(|_| {
                format!(
                    "git {} timed out after {}ms",
                    args.join(" "),
                    self.limits.timeout_ms
                )
            })?
            .map_err(|error| error.to_string())?;
        let cap = max_bytes.unwrap_or(self.limits.output_max_bytes);
        let truncated = output.stdout.len() > cap;
        let stdout_bytes = if truncated {
            &output.stdout[..cap]
        } else {
            output.stdout.as_slice()
        };
        Ok(GitRunResult {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(stdout_bytes).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            truncated,
        })
    }

    async fn run_e2b(
        &self,
        args: &[&str],
        cwd: &Path,
        env: &BTreeMap<String, String>,
        stdin: Option<&str>,
        max_bytes: Option<usize>,
    ) -> Result<GitRunResult, String> {
        let Some(world) = crate::e2b::host::current_world().await else {
            return Err("E2B git runner is unavailable".to_owned());
        };
        let mut argv = vec!["git".to_owned()];
        argv.extend(args.iter().map(|arg| (*arg).to_owned()));
        let mut overlays = vec![
            ("GIT_CONFIG_COUNT".to_owned(), Some("0".to_owned())),
            ("GIT_TERMINAL_PROMPT".to_owned(), Some("0".to_owned())),
            ("GIT_OPTIONAL_LOCKS".to_owned(), Some("0".to_owned())),
            ("LC_ALL".to_owned(), Some("C".to_owned())),
        ];
        for (key, value) in env {
            overlays.push((key.clone(), Some(value.clone())));
        }
        let handle = world
            .mount
            .subprocess
            .spawn(crate::e2b::SpawnSpec {
                argv,
                cwd: Some(cwd.to_string_lossy().into_owned()),
                env: overlays,
                stdin: stdin.map(|text| text.as_bytes().to_vec()),
                grace_ms: 1_000,
                spill_bytes: None,
            })
            .await
            .map_err(|error| format!("git {} failed to spawn: {error}", args.join(" ")))?;
        let timeout = Duration::from_millis(self.limits.timeout_ms.max(1));
        let exit = tokio::time::timeout(timeout, handle.wait())
            .await
            .map_err(|_| {
                format!(
                    "git {} timed out after {}ms",
                    args.join(" "),
                    self.limits.timeout_ms
                )
            })?
            .map_err(|error| error.to_string())?;
        let stdout_bytes = handle.stdout().await;
        let stderr_bytes = handle.stderr().await;
        let cap = max_bytes.unwrap_or(self.limits.output_max_bytes);
        let truncated = stdout_bytes.len() > cap;
        let stdout_slice = if truncated {
            &stdout_bytes[..cap]
        } else {
            stdout_bytes.as_slice()
        };
        Ok(GitRunResult {
            exit_code: exit,
            stdout: String::from_utf8_lossy(stdout_slice).into_owned(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
            truncated,
        })
    }
}

fn ok(result: GitRunResult, what: &str) -> Result<GitRunResult, String> {
    if result.exit_code != Some(0) {
        return Err(format!("{what} failed: {}", result.stderr.trim()));
    }
    Ok(result)
}

/// The repository enclosing a Session working directory.
#[derive(Clone, Debug)]
pub struct GitWorkspace {
    /// Repository top-level directory.
    pub root: PathBuf,
    /// Absolute git directory holding the repository's index.
    pub git_dir: PathBuf,
    /// Private directory holding snapshot objects and scratch indexes.
    pub scratch: PathBuf,
    /// Environment that routes object writes to the private store.
    pub env: BTreeMap<String, String>,
    /// Work-tree paths a snapshot must skip.
    pub excludes: Vec<String>,
}

/// Locate the repository enclosing a working directory.
pub async fn locate_git_workspace(
    git: &GitRunner,
    cwd: &Path,
    scratch: &Path,
) -> Result<Option<GitWorkspace>, String> {
    let found = git
        .run(
            &[
                "rev-parse",
                "--show-toplevel",
                "--absolute-git-dir",
                "--git-path",
                "objects",
            ],
            cwd,
            &BTreeMap::new(),
            None,
            None,
        )
        .await?;
    if found.exit_code == Some(128)
        && found
            .stderr
            .to_ascii_lowercase()
            .contains("not a git repository")
    {
        return Ok(None);
    }
    let found = ok(found, "git rev-parse")?;
    let lines: Vec<PathBuf> = found
        .stdout
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let path = PathBuf::from(line);
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .collect();
    if lines.len() < 3 {
        return Err("git rev-parse returned fewer than three paths".to_owned());
    }
    let root = lines[0].clone();
    let git_dir = lines[1].clone();
    let repository_objects = lines[2].clone();
    let directory = canonical_path(scratch).await;
    let objects = directory.join("objects");
    create_dir_all(&objects).await?;
    let excludes = if is_inside(&root, &directory) {
        vec![to_posix(
            &directory
                .strip_prefix(&root)
                .unwrap_or(&directory)
                .to_string_lossy(),
        )]
    } else {
        Vec::new()
    };
    let mut env = BTreeMap::new();
    env.insert(
        "GIT_OBJECT_DIRECTORY".to_owned(),
        objects.to_string_lossy().into_owned(),
    );
    env.insert(
        "GIT_ALTERNATE_OBJECT_DIRECTORIES".to_owned(),
        repository_objects.to_string_lossy().into_owned(),
    );
    Ok(Some(GitWorkspace {
        root,
        git_dir,
        scratch: directory,
        env,
        excludes,
    }))
}

/// Write the complete work tree as a tree object through a private index.
pub async fn snapshot_tree(git: &GitRunner, workspace: &GitWorkspace) -> Result<String, String> {
    let scratch = workspace.scratch.join(format!(
        "index-{}-{}",
        std::process::id(),
        crate::now_millis()
    ));
    create_dir_all(&scratch).await?;
    let result = snapshot_tree_in(git, workspace, &scratch).await;
    let _ = remove_dir_all(&scratch).await;
    result
}

async fn snapshot_tree_in(
    git: &GitRunner,
    workspace: &GitWorkspace,
    scratch: &Path,
) -> Result<String, String> {
    let index = scratch.join("index");
    let repo_index = workspace.git_dir.join("index");
    if path_exists(&repo_index).await {
        copy_file(&repo_index, &index).await?;
    }
    let mut env = workspace.env.clone();
    env.insert(
        "GIT_INDEX_FILE".to_owned(),
        index.to_string_lossy().into_owned(),
    );
    let mut args = vec!["add", "--all", "--ignore-errors"];
    let exclude_specs: Vec<String>;
    if !workspace.excludes.is_empty() {
        args.push("--");
        args.push(".");
        exclude_specs = workspace
            .excludes
            .iter()
            .map(|path| format!(":(exclude){path}"))
            .collect();
        for spec in &exclude_specs {
            args.push(spec);
        }
    }
    let added = git.run(&args, &workspace.root, &env, None, None).await?;
    if added.exit_code != Some(1) {
        ok(added, &format!("git add in {}", workspace.root.display()))?;
    }
    let tree = ok(
        git.run(&["write-tree"], &workspace.root, &env, None, None)
            .await?,
        "git write-tree",
    )?;
    Ok(tree.stdout.trim().to_owned())
}

/// A blob one snapshot tree holds at a path.
#[derive(Clone, Debug)]
pub struct TreeBlob {
    /// Object id.
    pub oid: String,
    /// Object size in bytes.
    pub size: u64,
}

/// The blob a snapshot tree holds at one path.
pub async fn tree_blob(
    git: &GitRunner,
    workspace: &GitWorkspace,
    tree: &str,
    path: &str,
) -> Result<Option<TreeBlob>, String> {
    let mut env = workspace.env.clone();
    env.insert("GIT_LITERAL_PATHSPECS".to_owned(), "1".to_owned());
    let result = ok(
        git.run(
            &["ls-tree", "-z", "-l", tree, "--", path],
            &workspace.root,
            &env,
            None,
            None,
        )
        .await?,
        "git ls-tree",
    )?;
    let entry = result.stdout.split('\0').next().unwrap_or("");
    let Some(tab) = entry.find('\t') else {
        return Ok(None);
    };
    let header = &entry[..tab];
    let mut parts = header.split_whitespace();
    let _mode = parts.next();
    let kind = parts.next();
    let oid = parts.next();
    let size = parts.next();
    if kind != Some("blob") {
        return Ok(None);
    }
    let (Some(oid), Some(size)) = (oid, size) else {
        return Ok(None);
    };
    Ok(Some(TreeBlob {
        oid: oid.to_owned(),
        size: size.parse().unwrap_or(0),
    }))
}

/// The text of one blob.
pub async fn blob_text(
    git: &GitRunner,
    workspace: &GitWorkspace,
    oid: &str,
    max_bytes: usize,
) -> Result<String, String> {
    let result = ok(
        git.run(
            &["cat-file", "blob", oid],
            &workspace.root,
            &workspace.env,
            None,
            Some(max_bytes),
        )
        .await?,
        "git cat-file",
    )?;
    if result.truncated {
        return Err(format!("blob {oid} exceeds {max_bytes} bytes"));
    }
    Ok(result.stdout)
}

/// Per-file line counts between two snapshot trees.
pub async fn diff_trees(
    git: &GitRunner,
    workspace: &GitWorkspace,
    before: &str,
    after: &str,
) -> Result<Vec<NumstatEntry>, String> {
    if before == after {
        return Ok(Vec::new());
    }
    let result = ok(
        git.run(
            &["diff-tree", "-r", "-M", "-z", "--numstat", before, after],
            &workspace.root,
            &workspace.env,
            None,
            None,
        )
        .await?,
        "git diff-tree",
    )?;
    if result.truncated {
        return Err("git diff-tree output exceeded the configured cap".to_owned());
    }
    parse_numstat(&result.stdout)
}

/// Work-tree directories the index records as gitlinks.
pub async fn gitlink_paths(
    git: &GitRunner,
    workspace: &GitWorkspace,
) -> Result<HashSet<String>, String> {
    let result = ok(
        git.run(
            &["ls-files", "-z", "--stage"],
            &workspace.root,
            &workspace.env,
            None,
            None,
        )
        .await?,
        "git ls-files",
    )?;
    let mut links = HashSet::new();
    for entry in result.stdout.split('\0') {
        if entry.starts_with("160000 ")
            && let Some(tab) = entry.find('\t')
        {
            links.insert(entry[tab + 1..].to_owned());
        }
    }
    Ok(links)
}

/// The subset of work-tree paths that the repository ignores.
pub async fn ignored_paths(
    git: &GitRunner,
    workspace: &GitWorkspace,
    paths: &[String],
) -> Result<HashSet<String>, String> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let stdin = format!("{}\0", paths.join("\0"));
    let result = git
        .run(
            &["check-ignore", "-z", "--stdin"],
            &workspace.root,
            &workspace.env,
            Some(&stdin),
            None,
        )
        .await?;
    if result.exit_code == Some(1) {
        return Ok(HashSet::new());
    }
    let result = ok(result, "git check-ignore")?;
    Ok(result
        .stdout
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

async fn create_dir_all(path: &Path) -> Result<(), String> {
    if crate::e2b::host::e2b_active() {
        let Some(world) = crate::e2b::host::current_world().await else {
            return Err("E2B filesystem is unavailable".to_owned());
        };
        let spelled = path.to_string_lossy();
        let result = world
            .mount
            .subprocess
            .run_control(&format!(
                "mkdir -p -- {}",
                crate::e2b::quote_e2b_shell_arg(&spelled)
            ))
            .await
            .map_err(|error| error.to_string())?;
        if result.exit_code != Some(0) {
            return Err(format!(
                "cannot create `{spelled}`: {}",
                result.stderr.trim()
            ));
        }
        return Ok(());
    }
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|error| error.to_string())
}

async fn remove_dir_all(path: &Path) -> Result<(), String> {
    if crate::e2b::host::e2b_active() {
        let Some(world) = crate::e2b::host::current_world().await else {
            return Err("E2B filesystem is unavailable".to_owned());
        };
        let spelled = path.to_string_lossy();
        let result = world
            .mount
            .subprocess
            .run_control(&format!(
                "rm -rf -- {}",
                crate::e2b::quote_e2b_shell_arg(&spelled)
            ))
            .await
            .map_err(|error| error.to_string())?;
        if result.exit_code != Some(0) {
            return Err(format!(
                "cannot remove `{spelled}`: {}",
                result.stderr.trim()
            ));
        }
        return Ok(());
    }
    tokio::fs::remove_dir_all(path)
        .await
        .map_err(|error| error.to_string())
}

async fn path_exists(path: &Path) -> bool {
    if crate::e2b::host::e2b_active() {
        let Some(world) = crate::e2b::host::current_world().await else {
            return false;
        };
        return world
            .mount
            .fs
            .exists(&path.to_string_lossy())
            .await
            .unwrap_or(false);
    }
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

async fn copy_file(from: &Path, to: &Path) -> Result<(), String> {
    if crate::e2b::host::e2b_active() {
        let Some(world) = crate::e2b::host::current_world().await else {
            return Err("E2B filesystem is unavailable".to_owned());
        };
        let result = world
            .mount
            .subprocess
            .run_control(&format!(
                "cp -- {} {}",
                crate::e2b::quote_e2b_shell_arg(&from.to_string_lossy()),
                crate::e2b::quote_e2b_shell_arg(&to.to_string_lossy())
            ))
            .await
            .map_err(|error| error.to_string())?;
        if result.exit_code != Some(0) {
            return Err(format!(
                "cannot copy `{}` to `{}`: {}",
                from.display(),
                to.display(),
                result.stderr.trim()
            ));
        }
        return Ok(());
    }
    tokio::fs::copy(from, to)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Resolve the git executable. On macOS the Xcode stub counts as absent until developer tools exist.
pub async fn resolve_git() -> Option<PathBuf> {
    if crate::e2b::host::e2b_active() {
        let world = crate::e2b::host::current_world().await?;
        return world
            .mount
            .subprocess
            .resolve_executable("git", None)
            .await
            .ok()
            .map(PathBuf::from);
    }
    let path = which_git()?;
    if cfg!(target_os = "macos") && path == Path::new("/usr/bin/git") {
        let probe = Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .ok()?;
        if !probe.success() {
            return None;
        }
    }
    Some(path)
}

fn which_git() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join("git");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
