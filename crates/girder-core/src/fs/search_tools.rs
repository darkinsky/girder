//! The discovery tools: `glob` and `grep`.
//!
//! Aligned field-for-field with upstream `deepseek-harness/packages/fs/tool-fs-search/src/{glob,grep}.ts`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};

/// Default maximum files returned by `glob` (upstream `globMaxResults = 100`).
pub const GLOB_MAX_RESULTS: usize = 100;

/// Default maximum matches returned by `grep` (upstream `grepMaxResults = 250`).
pub const GREP_MAX_RESULTS: usize = 250;

/// Compatibility alias for legacy callers referencing `DEFAULT_LIMIT`.
pub const DEFAULT_LIMIT: usize = GLOB_MAX_RESULTS;

/// Maximum bytes of one matched line preview (upstream `2000` bytes).
pub const GREP_PREVIEW_BYTES: usize = 2000;

const MAX_DEPTH: usize = 32;

const VCS_DIRS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

fn is_vcs_dir(name: &str) -> bool {
    VCS_DIRS.contains(&name)
}

fn has_rg() -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join("rg").is_file()))
}

async fn resolve_search_root(
    args: &Value,
    base: &Path,
    workspace: &Path,
    allow_outside: bool,
) -> Result<PathBuf, String> {
    let workspace = crate::e2b::tool_io::execution_path(workspace);
    let base = crate::e2b::tool_io::execution_path(base);
    match args.get("path") {
        None | Some(Value::Null) => {
            if crate::workspace::path::contains(&workspace, &base) {
                Ok(base)
            } else {
                Ok(workspace)
            }
        }
        Some(Value::String(raw)) => {
            if raw.trim().is_empty() {
                return Err("`path` must not be empty".to_owned());
            }
            let lexical = crate::workspace::path::normalize(&crate::workspace::path::resolve(
                Some(&base),
                raw,
            ));
            if !allow_outside && !crate::workspace::path::contains(&workspace, &lexical) {
                return Err(format!("`path` = `{raw}` is outside the workspace"));
            }
            if !allow_outside && crate::e2b::host::e2b_active() {
                crate::e2b::tool_io::assert_search_contained(&workspace, &lexical, raw).await?;
            } else if !allow_outside
                && let (Ok(root), Ok(real)) = (
                    std::fs::canonicalize(&workspace),
                    std::fs::canonicalize(&lexical),
                )
                && !crate::workspace::path::contains(&root, &real)
            {
                return Err(format!("`path` = `{raw}` is outside the workspace"));
            }
            Ok(lexical)
        }
        Some(_) => Err("`path` must be a string".to_owned()),
    }
}

/// Builds the `glob` tool.
#[must_use]
pub fn glob_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    ToolDefinition::new(
        "glob",
        "Finds files whose path matches a glob pattern, sorted by modification time",
        json!({
            "type": "object",
            "properties": {
                "pattern": {
                    "type": "string",
                    "description": "Glob pattern, such as `**/*.rs` or `src/**/*.{ts,tsx}`"
                },
                "path": {
                    "type": "string",
                    "description": "Directory to search in; defaults to the session workspace"
                }
            },
            "required": ["pattern"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = ctx.workspace_root(&workspace).to_path_buf();
            let base = ctx.path_base(&workspace).to_path_buf();
            let allow_outside = ctx.allows_outside_workspace();
            Box::pin(async move { Ok(glob(&args, &base, &workspace, allow_outside).await) })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Search)
}

async fn glob(args: &Value, base: &Path, workspace: &Path, allow_outside: bool) -> ToolResult {
    let pattern = args
        .get("pattern")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if pattern.trim().is_empty() {
        return ToolResult::error("`pattern` is required");
    }
    let workspace = crate::e2b::tool_io::execution_path(workspace);
    let root = match resolve_search_root(args, base, &workspace, allow_outside).await {
        Ok(root) => root,
        Err(error) => return ToolResult::error(error),
    };
    let root_str = root.display().to_string();

    let root_exists = if crate::e2b::host::e2b_active() {
        crate::e2b::tool_io::exists(&root).await
    } else {
        root.exists()
    };
    if !root_exists {
        return ToolResult::error(format!("search path `{root_str}` does not exist"));
    }

    let boundary = if allow_outside {
        None
    } else if crate::e2b::host::e2b_active() {
        Some(crate::e2b::tool_io::sandbox_boundary(&workspace).await)
    } else {
        Some(std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone()))
    };

    let mut matched = if crate::e2b::host::e2b_active() {
        match run_rg_glob_sandbox(&root, pattern, boundary.as_deref()).await {
            Ok(Some(found)) => found,
            Ok(None) => fallback_glob_sandbox(&root, pattern, boundary.as_deref()).await,
            Err(error) => return ToolResult::error(error),
        }
    } else {
        run_rg_glob(&root, pattern, boundary.as_deref())
            .unwrap_or_else(|| fallback_glob(&root, pattern, boundary.as_deref()))
    };

    // Sort newest modified first (when rg wasn't used or to guarantee deterministic tie-breaking).
    matched.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let total = matched.len();
    if total == 0 {
        return ToolResult::with_value("No files found", json!({ "root": root_str, "paths": [] }));
    }

    let shown: Vec<String> = matched
        .into_iter()
        .take(GLOB_MAX_RESULTS)
        .map(|(p, _)| crate::workspace::path::display(Some(&root), &p))
        .collect();

    let mut out = shown.join("\n");
    if total > GLOB_MAX_RESULTS {
        let _ = write!(
            out,
            "\n\n(Showing {} of {total} paths; narrow the pattern or path to see the rest.)",
            shown.len()
        );
    }

    ToolResult::with_value(out, json!({ "root": root_str, "paths": shown }))
}

fn run_rg_glob(
    root: &Path,
    pattern: &str,
    boundary: Option<&Path>,
) -> Option<Vec<(PathBuf, u128)>> {
    if !has_rg() {
        return None;
    }
    let mut cmd = Command::new("rg");
    cmd.current_dir(root);
    cmd.args(["--files", "--sort=modified", "--no-ignore", "--hidden"]);
    for vcs in VCS_DIRS {
        cmd.arg("--glob").arg(format!("!{vcs}"));
        cmd.arg("--glob").arg(format!("!{vcs}/**"));
    }
    cmd.arg("--glob").arg(pattern);
    cmd.arg(".");
    let output = cmd.output().ok()?;
    // rg exits 0 (found) or 1 (no matches); exit 2 is an error (e.g. bad glob).
    if output.status.code() == Some(2) {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut results = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rel = trimmed.strip_prefix("./").unwrap_or(trimmed);
        let path = root.join(rel);
        if let Some(bound) = boundary {
            let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !crate::workspace::path::contains(bound, &real) {
                continue;
            }
        }
        let mtime = file_mtime_nanos(&path);
        results.push((path, mtime));
    }
    Some(results)
}

fn fallback_glob(root: &Path, pattern: &str, boundary: Option<&Path>) -> Vec<(PathBuf, u128)> {
    let patterns = expand_braces(&pattern.replace('\\', "/"));
    let mut found = Vec::new();
    walk_files(root, 0, boundary, &mut |path| {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if patterns.iter().any(|pat| {
            if pat.contains('/') {
                glob_match_path(pat, &rel)
            } else {
                glob_match_segment(pat, &name)
            }
        }) {
            found.push((path.to_path_buf(), file_mtime_nanos(path)));
        }
    });
    found
}

fn file_mtime_nanos(path: &Path) -> u128 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos())
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let Some(open) = pattern.find('{') else {
        return vec![pattern.to_owned()];
    };
    let Some(close_rel) = pattern[open + 1..].find('}') else {
        return vec![pattern.to_owned()];
    };
    let close = open + 1 + close_rel;
    let prefix = &pattern[..open];
    let inner = &pattern[open + 1..close];
    let suffix = &pattern[close + 1..];
    let mut out = Vec::new();
    for alt in inner.split(',') {
        let combined = format!("{prefix}{alt}{suffix}");
        out.extend(expand_braces(&combined));
    }
    out
}

fn glob_match_path(pattern: &str, path: &str) -> bool {
    let pat_parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&pat_parts, &path_parts)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        return path.is_empty();
    }
    if pat[0] == "**" {
        return match_segments(&pat[1..], path)
            || (!path.is_empty() && match_segments(pat, &path[1..]));
    }
    if path.is_empty() {
        return false;
    }
    glob_match_segment(pat[0], path[0]) && match_segments(&pat[1..], &path[1..])
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn walk_files(
    directory: &Path,
    depth: usize,
    boundary: Option<&Path>,
    visit: &mut dyn FnMut(&Path),
) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_vcs_dir(&name) {
            continue;
        }
        let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if let Some(bound) = boundary
            && !crate::workspace::path::contains(bound, &real)
        {
            continue;
        }
        if path.is_dir() {
            walk_files(&path, depth + 1, boundary, visit);
        } else if path.is_file() {
            visit(&path);
        }
    }
}

pub(crate) fn validate_include_glob(raw: &str) -> Result<Option<&str>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.starts_with('!') {
        return Err(
            "`include` must be a single positive glob (negation `!` is not allowed)".to_owned(),
        );
    }
    let mut brace_depth: i32 = 0;
    for ch in raw.chars() {
        match ch {
            '{' => brace_depth += 1,
            '}' => brace_depth = (brace_depth - 1).max(0),
            ',' if brace_depth == 0 => {
                return Err(
                    "`include` must be a single glob; use brace syntax like `*.{ts,tsx}` instead of comma lists"
                        .to_owned(),
                );
            }
            _ => {}
        }
    }
    Ok(Some(raw))
}

/// Builds the `grep` tool.
#[must_use]
pub fn grep_tool(workspace: PathBuf) -> ToolDefinition {
    crate::e2b::host::remember_host_workspace(&workspace);
    ToolDefinition::new(
        "grep",
        "Searches file contents using a regular expression pattern (case-sensitive by default)",
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression pattern to search for" },
                "path": { "type": "string", "description": "File or directory to search; defaults to the session workspace" },
                "include": { "type": "string", "description": "Optional single file glob filter, e.g. `*.{ts,tsx}`" }
            },
            "required": ["pattern"]
        }),
        std::sync::Arc::new(move |args: Value, ctx: ToolRunContext| {
            let workspace = ctx.workspace_root(&workspace).to_path_buf();
            let base = ctx.path_base(&workspace).to_path_buf();
            let allow_outside = ctx.allows_outside_workspace();
            Box::pin(async move { Ok(grep(&args, &base, &workspace, allow_outside).await) })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Search)
}

struct GrepMatch {
    path: String,
    line_number: usize,
    line: String,
}

async fn grep(args: &Value, base: &Path, workspace: &Path, allow_outside: bool) -> ToolResult {
    // Upstream only rejects length 0; whitespace-only regex patterns are allowed.
    let Some(pattern) = args.get("pattern").and_then(Value::as_str) else {
        return ToolResult::error("`pattern` is required");
    };
    if pattern.is_empty() {
        return ToolResult::error("`pattern` is required");
    }

    let include = match args.get("include") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => match validate_include_glob(s) {
            Ok(inc) => inc,
            Err(error) => return ToolResult::error(error),
        },
        Some(_) => return ToolResult::error("`include` must be a string"),
    };

    let workspace = crate::e2b::tool_io::execution_path(workspace);
    let root = match resolve_search_root(args, base, &workspace, allow_outside).await {
        Ok(root) => root,
        Err(error) => return ToolResult::error(error),
    };
    let root_exists = if crate::e2b::host::e2b_active() {
        crate::e2b::tool_io::exists(&root).await
    } else {
        root.exists()
    };
    if !root_exists {
        return ToolResult::error(format!("search path `{}` does not exist", root.display()));
    }

    let boundary = if allow_outside {
        None
    } else if crate::e2b::host::e2b_active() {
        Some(crate::e2b::tool_io::sandbox_boundary(&workspace).await)
    } else {
        Some(std::fs::canonicalize(&workspace).unwrap_or_else(|_| workspace.clone()))
    };

    let (matches, truncated) = if crate::e2b::host::e2b_active() {
        match run_rg_grep_sandbox(&root, pattern, include, boundary.as_deref()).await {
            Ok(Some(res)) => res,
            Ok(None) => {
                fallback_grep_sandbox(&root, &workspace, pattern, include, boundary.as_deref())
                    .await
            }
            Err(error) => return ToolResult::error(error),
        }
    } else {
        match run_rg_grep(&root, pattern, include, boundary.as_deref()) {
            Ok(Some(res)) => res,
            Ok(None) => fallback_grep(&root, &workspace, pattern, include, boundary.as_deref()),
            Err(error) => return ToolResult::error(error),
        }
    };

    if matches.is_empty() {
        return ToolResult::with_value("No matches found", json!({ "matches": [] }));
    }

    let mut out = String::new();
    let mut json_matches = Vec::with_capacity(matches.len());
    for m in &matches {
        let _ = writeln!(out, "{}:{}: {}", m.path, m.line_number, m.line);
        json_matches.push(json!({
            "path": m.path,
            "lineNumber": m.line_number,
            "line": m.line,
        }));
    }
    if truncated {
        let _ = write!(
            out,
            "\n(Showing first {} matches; narrow the pattern, path, or include glob to see more.)\n",
            matches.len()
        );
    }

    ToolResult::with_value(out, json!({ "matches": json_matches }))
}

fn truncate_preview(line: &str) -> String {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.len() <= GREP_PREVIEW_BYTES {
        return trimmed.to_owned();
    }
    let mut end = GREP_PREVIEW_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &trimmed[..end])
}

fn run_rg_grep(
    root: &Path,
    pattern: &str,
    include: Option<&str>,
    boundary: Option<&Path>,
) -> Result<Option<(Vec<GrepMatch>, bool)>, String> {
    if !has_rg() {
        return Ok(None);
    }
    let mut cmd = Command::new("rg");
    cmd.args(["--json", "--no-ignore", "--hidden"]);
    for vcs in VCS_DIRS {
        cmd.arg("--glob").arg(format!("!{vcs}"));
        cmd.arg("--glob").arg(format!("!{vcs}/**"));
    }
    if let Some(inc) = include {
        cmd.arg("--glob").arg(inc);
    }
    cmd.arg("--regexp").arg(pattern);
    cmd.arg(root);

    let output = match cmd.output() {
        Ok(o) => o,
        Err(_) => return Ok(None),
    };
    if output.status.code() == Some(2) {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            "invalid regex pattern".to_owned()
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut matches = Vec::new();
    let mut truncated = false;
    for raw in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let Some(data) = event.get("data") else {
            continue;
        };
        let Some(file_str) = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let file_path = PathBuf::from(file_str);
        if let Some(bound) = boundary {
            let real = std::fs::canonicalize(&file_path).unwrap_or_else(|_| file_path.clone());
            if !crate::workspace::path::contains(bound, &real) {
                continue;
            }
        }
        let line_number =
            usize::try_from(data.get("line_number").and_then(Value::as_u64).unwrap_or(1))
                .unwrap_or(1);
        let line_text = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();

        if matches.len() >= GREP_MAX_RESULTS {
            truncated = true;
            break;
        }
        matches.push(GrepMatch {
            path: crate::workspace::path::display(Some(root), &file_path),
            line_number,
            line: truncate_preview(line_text),
        });
    }

    Ok(Some((matches, truncated)))
}

fn fallback_grep(
    root: &Path,
    workspace: &Path,
    pattern: &str,
    include: Option<&str>,
    boundary: Option<&Path>,
) -> (Vec<GrepMatch>, bool) {
    let include_pats = include.map(|s| expand_braces(&s.replace('\\', "/")));
    let mut matches = Vec::new();
    let mut truncated = false;

    let mut search_file = |path: &Path| {
        if truncated {
            return;
        }
        if let Some(pats) = &include_pats {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            if !pats.iter().any(|p| {
                if p.contains('/') {
                    glob_match_path(p, &rel)
                } else {
                    glob_match_segment(p, &name)
                }
            }) {
                return;
            }
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for (idx, line) in text.lines().enumerate() {
            if line.contains(pattern) {
                if matches.len() >= GREP_MAX_RESULTS {
                    truncated = true;
                    return;
                }
                matches.push(GrepMatch {
                    path: crate::workspace::path::display(Some(workspace), path),
                    line_number: idx + 1,
                    line: truncate_preview(line),
                });
            }
        }
    };

    if root.is_file() {
        search_file(root);
    } else {
        walk_files(root, 0, boundary, &mut search_file);
    }

    (matches, truncated)
}

async fn run_rg_glob_sandbox(
    root: &Path,
    pattern: &str,
    boundary: Option<&Path>,
) -> Result<Option<Vec<(PathBuf, u128)>>, String> {
    let mut command = String::from("rg --files --sort=modified --no-ignore --hidden");
    for vcs in VCS_DIRS {
        command.push_str(" --glob ");
        command.push_str(&crate::e2b::quote_e2b_shell_arg(&format!("!{vcs}")));
        command.push_str(" --glob ");
        command.push_str(&crate::e2b::quote_e2b_shell_arg(&format!("!{vcs}/**")));
    }
    command.push_str(" --glob ");
    command.push_str(&crate::e2b::quote_e2b_shell_arg(pattern));
    command.push_str(" .");
    let (code, stdout, stderr) = crate::e2b::tool_io::run_search(&command, root).await?;
    if code == Some(2) {
        let text = stderr.trim();
        return Err(if text.is_empty() {
            "invalid glob pattern".to_owned()
        } else {
            text.to_owned()
        });
    }
    if code != Some(0) && code != Some(1) {
        return Ok(None);
    }
    let mut results = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rel = trimmed.strip_prefix("./").unwrap_or(trimmed);
        let path = root.join(rel);
        if let Some(bound) = boundary {
            let real = crate::e2b::tool_io::sandbox_real(&path).await;
            if !crate::workspace::path::contains(bound, &real) {
                continue;
            }
        }
        let mtime = crate::e2b::tool_io::mtime_nanos(&path).await;
        results.push((path, mtime));
    }
    Ok(Some(results))
}

async fn fallback_glob_sandbox(
    root: &Path,
    pattern: &str,
    boundary: Option<&Path>,
) -> Vec<(PathBuf, u128)> {
    let patterns = expand_braces(&pattern.replace('\\', "/"));
    let mut found = Vec::new();
    walk_files_sandbox(root, 0, boundary, &mut |path| {
        let rel = path
            .strip_prefix(root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if patterns.iter().any(|pat| {
            if pat.contains('/') {
                glob_match_path(pat, &rel)
            } else {
                glob_match_segment(pat, &name)
            }
        }) {
            found.push((path.to_path_buf(), 0));
        }
    })
    .await;
    for item in &mut found {
        item.1 = crate::e2b::tool_io::mtime_nanos(&item.0).await;
    }
    found
}

async fn run_rg_grep_sandbox(
    root: &Path,
    pattern: &str,
    include: Option<&str>,
    boundary: Option<&Path>,
) -> Result<Option<(Vec<GrepMatch>, bool)>, String> {
    let mut command = String::from("rg --json --no-ignore --hidden");
    for vcs in VCS_DIRS {
        command.push_str(" --glob ");
        command.push_str(&crate::e2b::quote_e2b_shell_arg(&format!("!{vcs}")));
        command.push_str(" --glob ");
        command.push_str(&crate::e2b::quote_e2b_shell_arg(&format!("!{vcs}/**")));
    }
    if let Some(inc) = include {
        command.push_str(" --glob ");
        command.push_str(&crate::e2b::quote_e2b_shell_arg(inc));
    }
    command.push_str(" --regexp ");
    command.push_str(&crate::e2b::quote_e2b_shell_arg(pattern));
    command.push(' ');
    command.push_str(&crate::e2b::quote_e2b_shell_arg(&root.to_string_lossy()));
    let (code, stdout, stderr) = crate::e2b::tool_io::run_command(&command).await?;
    if code == Some(2) {
        let text = stderr.trim();
        return Err(if text.is_empty() {
            "invalid regex pattern".to_owned()
        } else {
            text.to_owned()
        });
    }
    if code != Some(0) && code != Some(1) {
        return Ok(None);
    }
    let mut matches = Vec::new();
    let mut truncated = false;
    for raw in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let Some(data) = event.get("data") else {
            continue;
        };
        let Some(file_str) = data
            .get("path")
            .and_then(|p| p.get("text"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let file_path = PathBuf::from(file_str);
        if let Some(bound) = boundary {
            let real = crate::e2b::tool_io::sandbox_real(&file_path).await;
            if !crate::workspace::path::contains(bound, &real) {
                continue;
            }
        }
        let line_number =
            usize::try_from(data.get("line_number").and_then(Value::as_u64).unwrap_or(1))
                .unwrap_or(1);
        let line_text = data
            .get("lines")
            .and_then(|l| l.get("text"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches.len() >= GREP_MAX_RESULTS {
            truncated = true;
            break;
        }
        matches.push(GrepMatch {
            path: crate::workspace::path::display(Some(root), &file_path),
            line_number,
            line: truncate_preview(line_text),
        });
    }
    Ok(Some((matches, truncated)))
}

async fn fallback_grep_sandbox(
    root: &Path,
    workspace: &Path,
    pattern: &str,
    include: Option<&str>,
    boundary: Option<&Path>,
) -> (Vec<GrepMatch>, bool) {
    let include_pats = include.map(|s| expand_braces(&s.replace('\\', "/")));
    let mut files = Vec::new();
    if crate::e2b::tool_io::is_dir(root).await {
        walk_files_sandbox(root, 0, boundary, &mut |path| {
            files.push(path.to_path_buf());
        })
        .await;
    } else {
        files.push(root.to_path_buf());
    }
    let mut matches = Vec::new();
    let mut truncated = false;
    for path in files {
        if truncated {
            break;
        }
        if let Some(pats) = &include_pats {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            if !pats.iter().any(|p| {
                if p.contains('/') {
                    glob_match_path(p, &rel)
                } else {
                    glob_match_segment(p, &name)
                }
            }) {
                continue;
            }
        }
        let Ok(text) = crate::e2b::tool_io::read_to_string(&path).await else {
            continue;
        };
        for (idx, line) in text.lines().enumerate() {
            if line.contains(pattern) {
                if matches.len() >= GREP_MAX_RESULTS {
                    truncated = true;
                    break;
                }
                matches.push(GrepMatch {
                    path: crate::workspace::path::display(Some(workspace), &path),
                    line_number: idx + 1,
                    line: truncate_preview(line),
                });
            }
        }
    }
    (matches, truncated)
}

async fn walk_files_sandbox(
    directory: &Path,
    depth: usize,
    boundary: Option<&Path>,
    visit: &mut (dyn FnMut(&Path) + Send),
) {
    if depth > MAX_DEPTH {
        return;
    }
    let Ok(names) = crate::e2b::tool_io::list_dir(directory).await else {
        return;
    };
    for name in names {
        if is_vcs_dir(&name) {
            continue;
        }
        let path = directory.join(&name);
        let real = crate::e2b::tool_io::sandbox_real(&path).await;
        if let Some(bound) = boundary
            && !crate::workspace::path::contains(bound, &real)
        {
            continue;
        }
        if crate::e2b::tool_io::is_dir(&path).await {
            Box::pin(walk_files_sandbox(&path, depth + 1, boundary, visit)).await;
        } else if crate::e2b::tool_io::exists(&path).await {
            visit(&path);
        }
    }
}
