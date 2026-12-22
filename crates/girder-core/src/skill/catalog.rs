//! Skill discovery: which skill files exist under a set of roots, what they are called, and how that
//! list reads in a prompt.
//!
//! A skill on disk is either a directory bundle (`<root>/<dir>/SKILL.md`) or a flat Markdown file
//! (`<root>/<name>.md`). In both shapes the same front matter carries the name and the description,
//! and the body carries the procedure. This module only reads the front matter: the body is what a
//! loader reads after the model has already chosen, and reading it here would make a catalog scan pay
//! for every skill's instructions.
//!
//! # Why discovery is one level deep
//!
//! A root is a shelf of skills, not a tree: `<root>/<name>/SKILL.md` and `<root>/<name>.md` are the
//! only two shapes upstream accepts, and a recursive walk would turn a nested `references/` directory
//! into a phantom skill. Keeping the walk shallow also keeps the cost of a scan proportional to the
//! number of skills instead of the number of files in a bundle.
//!
//! # Why a hand-written front-matter reader
//!
//! A YAML library would be the single heaviest dependency in this crate, and a catalog needs exactly
//! two scalar fields. [`parse_frontmatter`] documents the subset it accepts — enough for the files
//! people actually write, and explicit about what it silently ignores.
//!
//! # Why failures are skipped rather than reported
//!
//! [`discover`] returns a plain list: a project with no skills directory is normal, and one unreadable
//! or malformed skill file must not hide the others. The alternative — a `Result` that aborts the scan
//! — would let a single bad file in `~/.agents/skills` empty the whole catalog. A caller that wants to
//! report the casualties can parse each file itself with [`parse_frontmatter`].

use std::collections::HashSet;
use std::path::PathBuf;

/// The file name of a directory-bundle skill.
const SKILL_FILE: &str = "SKILL.md";

/// One skill's metadata, read from its `SKILL.md` front matter.
///
/// The description is what a model reads when deciding whether a skill applies; [`SkillMeta::path`] is
/// where the body and the skill's resource files live. Loaders use the path's parent directory as the
/// base for relative references in the body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillMeta {
    /// The name a consumer invokes.
    pub name: String,
    /// One line, shown in the catalog.
    pub description: String,
    /// The skill file itself — `SKILL.md` for a bundle, `<name>.md` for a flat skill.
    ///
    /// This is the file, not its directory: the directory is the resource base and follows from
    /// `path.parent()`, while the reverse does not hold for a flat skill, whose resources are shared
    /// with its sibling skills.
    pub path: PathBuf,
    /// Whether the model may load this skill on its own initiative.
    ///
    /// Upstream `skill.invocation.modelInvocable`, defaulting to `true`: a skill that says nothing
    /// about invocation is loadable both ways. `false` means a human decides when it applies -- the
    /// skill is listed to a person but withheld from the model, which is what stops an
    /// expensive-or-irreversible procedure from being chosen by a model that saw a matching word.
    pub model_invocable: bool,
    /// Whether a human-facing command may see and load this skill.
    ///
    /// Upstream `skill.invocation.userInvocable`, also defaulting to `true`. `false` marks a skill
    /// that exists for the model only: it still appears in the model's catalog and is still loaded by
    /// name, but a person's skill picker does not offer it.
    pub user_invocable: bool,
}

/// Scans each root for skills, in the order the roots are given.
///
/// # Order and duplicates
///
/// Roots are visited in the caller's order and their entries in byte order of the file name, so the
/// result is deterministic across runs and platforms. The first skill to claim a name keeps it and a
/// later one is dropped: the caller passes the most specific root first (a project's `.dsh/skills`
/// before the user's `~/.agents/skills`), which makes "first wins" the same precedence upstream gets
/// from ranking roots. Keeping both copies would leave two entries with one name in the catalog and
/// make a lookup ambiguous for no gain.
///
/// # What is skipped, and why
///
/// A missing root, an unreadable directory, a non-UTF-8 or unreadable file, a file without front
/// matter, and a file whose front matter lacks a name or a description are all skipped silently (the
/// module documentation says why). A directory entry whose name starts with `.` is skipped too: a
/// dot-directory in a skills shelf is bookkeeping (`.system`, `.git`), not a skill.
///
/// Symlinks are followed, so a shared skill directory can be linked into a project root.
#[must_use]
pub fn discover(roots: &[PathBuf]) -> Vec<SkillMeta> {
    discover_host(roots)
}

/// Discovers skills, reading sandbox shelves when E2B owns those roots.
pub async fn discover_async(roots: &[PathBuf]) -> Vec<SkillMeta> {
    let mut skills: Vec<SkillMeta> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for root in roots {
        if girder_core::e2b::host::reads_sandbox(root) {
            discover_sandbox_root(root, &mut skills, &mut claimed).await;
            continue;
        }
        for meta in discover_host(std::slice::from_ref(root)) {
            if claimed.insert(meta.name.clone()) {
                skills.push(meta);
            }
        }
    }
    skills
}

async fn discover_sandbox_root(
    root: &PathBuf,
    skills: &mut Vec<SkillMeta>,
    claimed: &mut HashSet<String>,
) {
    let Some(world) = girder_core::e2b::host::current_world().await else {
        return;
    };
    let Ok(target) = world
        .mount
        .fs
        .resolve_target(&root.to_string_lossy(), None)
        .await
    else {
        return;
    };
    let Ok(entries) = world.mount.fs.list_dir_entries(&target).await else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries
        .into_iter()
        .map(|entry| root.join(entry.name))
        .collect();
    paths.sort();
    for path in paths {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if file_name.starts_with('.') {
            continue;
        }
        let spelled = path.to_string_lossy();
        let Ok(Some(info)) = world.mount.fs.lstat(&spelled, None).await else {
            continue;
        };
        let followed = if info.file_type == girder_core::fs::FsType::Symlink {
            match world.mount.fs.resolve_target(&spelled, None).await {
                Ok(target) => world
                    .mount
                    .fs
                    .lstat(girder_core::e2b::E2BFileSystem::process_path(&target), None)
                    .await
                    .ok()
                    .flatten(),
                Err(_) => None,
            }
        } else {
            Some(info)
        };
        let Some(metadata) = followed else {
            continue;
        };
        let file = if metadata.file_type == girder_core::fs::FsType::Directory {
            path.join(SKILL_FILE)
        } else if metadata.file_type == girder_core::fs::FsType::File && is_markdown(&path) {
            path
        } else {
            continue;
        };
        let Ok(text) =
            girder_core::e2b::host::sandbox_read_to_string(&file.to_string_lossy()).await
        else {
            continue;
        };
        let Some((name, description)) = parse_frontmatter(&text) else {
            continue;
        };
        if !claimed.insert(name.clone()) {
            continue;
        }
        let (model_invocable, user_invocable) = parse_invocation(&text);
        skills.push(SkillMeta {
            name,
            description,
            path: file,
            model_invocable,
            user_invocable,
        });
    }
}

fn discover_host(roots: &[PathBuf]) -> Vec<SkillMeta> {
    let mut skills: Vec<SkillMeta> = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        // Sorted before any parse so that a duplicate name is resolved the same way on every run and
        // on every filesystem.
        paths.sort();
        for path in paths {
            let file_name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if file_name.starts_with('.') {
                continue;
            }
            // `std::fs::metadata` follows symlinks; `DirEntry::metadata` would not, and a linked skill
            // directory is a normal way to share one bundle between projects.
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            let file = if metadata.is_dir() {
                path.join(SKILL_FILE)
            } else if metadata.is_file() && is_markdown(&path) {
                path
            } else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let Some((name, description)) = parse_frontmatter(&text) else {
                continue;
            };
            if !claimed.insert(name.clone()) {
                continue;
            }
            let (model_invocable, user_invocable) = parse_invocation(&text);
            skills.push(SkillMeta {
                name,
                description,
                path: file,
                model_invocable,
                user_invocable,
            });
        }
    }
    skills
}

/// One directory the filesystem skill provider scans.
///
/// `layer` uses this crate's rule that a higher layer wins. Upstream's ranks run the other way
/// (a project rank of 100 beats a user rank of 400), so the numbers here are the precedence
/// itself: project shelves sit above the user shelves, and a bundled shelf sits last.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkillRoot {
    /// The directory to scan. A missing directory contributes nothing.
    pub path: PathBuf,
    /// Provider name recorded on each skill found here.
    pub source: &'static str,
    /// Precedence. A higher layer hides the same name from a lower one.
    pub layer: u32,
}

/// The skill directories that are not inside the workspace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillHomes {
    /// `$GIRDER_HOME/skills`, or `~/.girder/skills` when the override is absent.
    pub user_skills: Option<PathBuf>,
    /// `$GIRDER_AGENTS_HOME/skills`, or `~/.agents/skills`.
    pub agents_skills: Option<PathBuf>,
    /// `GIRDER_BUNDLED_SKILL_DIR`, already the shelf rather than its parent.
    pub bundled: Option<PathBuf>,
    /// Extra shelves from `GIRDER_SKILL_DIRS`, scanned after the project and before the user.
    pub custom: Vec<PathBuf>,
}

impl SkillHomes {
    /// Resolves the shelves from the same environment the process was given.
    ///
    /// A relative override is skipped. A home path that depends on the launch directory would
    /// find a different shelf every time the process was started from somewhere else.
    #[must_use]
    pub fn resolve(
        girder_home: Option<&str>,
        user_home: Option<&str>,
        agents_home: Option<&str>,
        bundled: Option<&str>,
        custom: Option<&str>,
    ) -> Self {
        Self {
            user_skills: absolute_child(girder_home, user_home, ".girder", "skills"),
            agents_skills: absolute_child(agents_home, user_home, ".agents", "skills"),
            bundled: absolute_path(bundled),
            custom: custom
                .unwrap_or("")
                .split(':')
                .filter_map(|item| absolute_path(Some(item)))
                .collect(),
        }
    }
}

fn absolute_path(value: Option<&str>) -> Option<PathBuf> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

fn absolute_child(
    override_home: Option<&str>,
    user_home: Option<&str>,
    fallback_dir: &str,
    child: &str,
) -> Option<PathBuf> {
    if override_home.is_some() {
        return absolute_path(override_home).map(|path| path.join(child));
    }
    absolute_path(user_home).map(|path| path.join(fallback_dir).join(child))
}

/// The shelves a session scans, most specific first.
#[must_use]
pub fn skill_roots(workspace: &std::path::Path, homes: &SkillHomes) -> Vec<SkillRoot> {
    let mut roots = vec![
        SkillRoot {
            path: workspace.join(".dsh/skills"),
            source: "project-dsh",
            layer: 600,
        },
        SkillRoot {
            path: workspace.join(".agents/skills"),
            source: "project-agents",
            layer: 500,
        },
    ];
    for path in &homes.custom {
        roots.push(SkillRoot {
            path: path.clone(),
            source: "custom",
            layer: 400,
        });
    }
    if let Some(path) = &homes.user_skills {
        roots.push(SkillRoot {
            path: path.clone(),
            source: "user-dsh",
            layer: 300,
        });
    }
    if let Some(path) = &homes.agents_skills {
        roots.push(SkillRoot {
            path: path.clone(),
            source: "user-agents",
            layer: 200,
        });
    }
    if let Some(path) = &homes.bundled {
        roots.push(SkillRoot {
            path: path.clone(),
            source: "bundled",
            layer: 100,
        });
    }
    roots
}

/// Loads every shelf into one registry. A project skill keeps a name a user skill also uses.
#[must_use]
pub fn load_skill_registry(roots: &[SkillRoot]) -> crate::skill::Registry {
    girder_core::e2b::host::block_on(load_skill_registry_async(roots.to_vec()))
}

/// Loads skill shelves, reading project roots from the sandbox when E2B is selected.
pub async fn load_skill_registry_async(roots: Vec<SkillRoot>) -> crate::skill::Registry {
    let registry = crate::skill::Registry::new();
    let mut index = 0;
    while index < roots.len() {
        let source = roots[index].source;
        let layer = roots[index].layer;
        let mut paths = Vec::new();
        while index < roots.len() && roots[index].source == source {
            paths.push(roots[index].path.clone());
            index += 1;
        }
        let mut provider = crate::skill::Static::new(source, layer);
        let metas = if paths
            .iter()
            .any(|path| girder_core::e2b::host::reads_sandbox(path))
        {
            discover_async(&paths).await
        } else {
            discover(&paths)
        };
        for meta in metas {
            let text = if girder_core::e2b::host::reads_sandbox(&meta.path) {
                match girder_core::e2b::host::sandbox_read_to_string(&meta.path.to_string_lossy())
                    .await
                {
                    Ok(text) => text,
                    Err(_) => continue,
                }
            } else {
                let Ok(text) = std::fs::read_to_string(&meta.path) else {
                    continue;
                };
                text
            };
            let mut summary =
                crate::skill::Summary::new(meta.name, meta.description, source, layer);
            summary.model_invocable = meta.model_invocable;
            summary.user_invocable = meta.user_invocable;
            if let Some(definition) = crate::skill::Definition::new(summary, text) {
                provider.add(definition);
            }
        }
        let _ = registry.register(std::sync::Arc::new(provider));
    }
    registry
}

/// Reads `name` and `description` out of a skill file's front matter.
///
/// Returns `None` when the file has no front matter, when the front matter is not terminated, or
/// when either field is absent or blank after trimming.
///
/// # The supported subset
///
/// This is deliberately not YAML. Each item below is the whole rule, not a summary of one:
///
/// - The front matter must start at the first byte of the file, after an optional UTF-8 BOM, with a
///   line that is exactly `---`. The closing line is the next line that is exactly `---`. A file
///   that ends before the closing fence has no front matter.
/// - Only unindented `key: value` lines are read. A key is ASCII alphanumeric, `-`, or `_`. Nested
///   maps, lists, anchors, tags, and multi-document files are ignored, not rejected — the two fields
///   read here never need them.
/// - Only `name` and `description` are extracted; every other key is ignored. The first occurrence of
///   a key wins, so a later line that happens to look like a key cannot silently rename a skill.
/// - A value is either inline (`name: demo`), folded from the lines that follow it (each indented or
///   blank, joined with single spaces), a block scalar introduced by `>` or `|` (with an optional
///   `-`/`+` chomping indicator), or quoted with `"` or `'`.
/// - In a double-quoted value, `\\`, `\"`, `\t` and `\n` are decoded; any other backslash is kept
///   literally, and an unterminated quote drops the key. In a single-quoted value, `''` is one quote.
///   A quoted value ends at its closing quote, so following indented lines are not appended to it.
/// - In an unquoted (plain) or block value, ` #` starts a comment and is dropped, along with what
///   follows; a `#` not preceded by whitespace stays (so `https://host/#anchor` survives).
/// - Line endings may be `\n` or `\r\n`.
///
/// # Why multi-line values are folded to one line
///
/// A description is a catalog line; a newline inside it would break the one-line-per-skill rendering
/// in [`render_list`]. Rather than teach every consumer to flatten it, the parser folds continuation
/// lines, and folds `|` literal blocks too — a literal block's newlines are meaningless for the only
/// two fields read here.
///
/// # Why the name is not validated against upstream's charset
///
/// Upstream requires `^[a-z0-9]+(-[a-z0-9]+)*$` and drops the file when it fails. This parser only
/// requires a non-blank name, because rejecting here would delete a real skill from the catalog over
/// a formatting choice, and the party that owns the rule (the registry, which must match a lookup by
/// name) can apply it while holding the parsed value. [`render_list`] escapes and flattens whatever
/// name it is given, so a lax name cannot break the catalog's shape either.
#[must_use]
pub fn parse_frontmatter(text: &str) -> Option<(String, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text.lines();
    if !lines.next().is_some_and(is_fence) {
        return None;
    }
    let mut body: Vec<&str> = Vec::new();
    let mut terminated = false;
    for line in lines {
        if is_fence(line) {
            terminated = true;
            break;
        }
        body.push(line);
    }
    if !terminated {
        return None;
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut index = 0;
    while index < body.len() {
        let line = body[index];
        index += 1;
        let Some((key, inline)) = split_key(line) else {
            continue;
        };
        let Some(value) = read_value(inline, &body, &mut index) else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "name" if name.is_none() => name = Some(value.to_owned()),
            "description" if description.is_none() => description = Some(value.to_owned()),
            _ => {}
        }
    }

    let name = name?;
    let description = description?;
    Some((name, description))
}

/// Renders the catalog as prompt text: a count line, then one line per skill, sorted by name.
///
/// The shape is fixed because a prompt is compared against itself across turns; a reordering that no
/// one intended would invalidate the model's cached prefix. Sorting also means the caller's slice
/// order — which [`discover`] uses for precedence — cannot leak into the prompt.
///
/// ```text
/// 2 skills available
/// - `demo`: does something
/// - `other`: does something else
/// ```
///
/// The count is omitted from the skill lines and always present, because a model reading a truncated
/// list needs one number to tell whether it saw all of them. An empty slice renders a single sentence
/// rather than an empty string: a prompt section that vanished would read as a rendering bug.
///
/// Names and descriptions are flattened to one line and `&`, `<`, `>` are escaped, so a description
/// cannot close the frame the catalog is placed in or inject markup. This function does not dedupe;
/// [`discover`] already guarantees one entry per name, and a caller that assembles a list by hand is
/// responsible for its own.
#[must_use]
pub fn render_list(skills: &[SkillMeta]) -> String {
    if skills.is_empty() {
        return String::from("no skills are available");
    }
    let mut ordered: Vec<&SkillMeta> = skills.iter().collect();
    // Stable, so two entries that share a name keep the caller's order instead of swapping between
    // runs.
    ordered.sort_by(|left, right| left.name.cmp(&right.name));

    let mut out = format!(
        "{} skill{} available",
        ordered.len(),
        if ordered.len() == 1 { "" } else { "s" }
    );
    for skill in ordered {
        out.push_str("\n- `");
        out.push_str(&escape_prose(&one_line(&skill.name)));
        out.push_str("`: ");
        out.push_str(&escape_prose(&one_line(&skill.description)));
    }
    out
}

/// Whether a directory entry is a flat Markdown skill.
///
/// The extension is compared case-insensitively because a skill written on a case-insensitive
/// filesystem may be named `SKILL.MD`, and dropping it would make the catalog depend on which machine
/// checked the files out.
fn is_markdown(path: &std::path::Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
}

/// Whether a line is a front-matter fence.
///
/// Trailing whitespace is tolerated because it is invisible and a hard-to-diagnose reason to ignore a
/// whole skill; leading whitespace is not, because an indented `---` inside a block scalar is content.
fn is_fence(line: &str) -> bool {
    line.trim_end() == "---"
}

/// Splits an unindented `key: value` line, rejecting anything that is not a top-level mapping entry.
///
/// A line that does not match is not an error: it may be a list item, a nested key, or prose before
/// the fence, and ignoring it is how the subset stays predictable.
fn split_key(line: &str) -> Option<(&str, &str)> {
    if line.starts_with([' ', '\t']) {
        return None;
    }
    let (key, rest) = line.split_once(':')?;
    let key = key.trim();
    let valid = !key.is_empty()
        && key.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        });
    valid.then_some((key, rest))
}

/// Reads one value, advancing `index` past the lines it consumed.
///
/// Returns `None` when a quoted value is unterminated or the escape sequence makes it unusable; the
/// caller drops the key, which leaves a missing name or description and therefore no skill.
fn read_value(inline: &str, body: &[&str], index: &mut usize) -> Option<String> {
    let raw = inline.trim_start();
    if let Some(rest) = raw.strip_prefix(['"', '\'']) {
        return parse_quoted(raw.chars().next()?, rest);
    }
    if raw.starts_with(['>', '|']) {
        // The block header itself carries no text: the indicator, an optional chomping marker, and
        // an optional explicit indentation number are all structural.
        return Some(fold(&collect_continuation(body, index)));
    }
    let first = strip_comment(raw);
    let mut pieces = vec![first.to_owned()];
    pieces.push(fold(&collect_continuation(body, index)));
    Some(pieces.join(" "))
}

/// Collects the indented and blank lines that belong to the value that just started.
///
/// A blank line is consumed but contributes nothing, which is what makes a trailing empty line before
/// the next key disappear instead of leaving a double space in the description.
fn collect_continuation<'a>(body: &[&'a str], index: &mut usize) -> Vec<&'a str> {
    let mut lines: Vec<&str> = Vec::new();
    while *index < body.len() {
        let line = body[*index];
        if !(line.trim().is_empty() || line.starts_with([' ', '\t'])) {
            break;
        }
        *index += 1;
        let content = line.trim();
        if !content.is_empty() {
            lines.push(content);
        }
    }
    lines
}

/// Joins folded lines with single spaces, dropping leading and trailing space.
///
/// Used for both block scalars and plain multi-line values: the only fields read here are a name and
/// a one-line description, so a newline has no meaning left to preserve.
fn fold(lines: &[&str]) -> String {
    lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect::<Vec<&str>>()
        .join(" ")
}

/// Decodes a quoted scalar that starts with `quote`.
///
/// `rest` is everything after the opening quote. Text after the closing quote is discarded, which
/// covers the two things that legitimately follow it — a ` #` comment and nothing at all.
fn parse_quoted(quote: char, rest: &str) -> Option<String> {
    let mut out = String::new();
    let mut characters = rest.chars();
    if quote == '\'' {
        while let Some(character) = characters.next() {
            if character == '\'' {
                // A doubled quote is the YAML escape for one quote; a single one ends the value.
                if characters.as_str().starts_with('\'') {
                    out.push('\'');
                    characters.next();
                } else {
                    return Some(out);
                }
            } else {
                out.push(character);
            }
        }
        return None;
    }
    while let Some(character) = characters.next() {
        match character {
            '"' => return Some(out),
            '\\' => match characters.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(escaped) => out.push(escaped),
                // A trailing backslash means the value was cut off; there is nothing to decode.
                None => return None,
            },
            other => out.push(other),
        }
    }
    None
}

/// Cuts a plain scalar at its trailing comment.
///
/// `#` only introduces a comment after whitespace in YAML, which is what keeps a URL fragment such as
/// `https://host/page#section` intact instead of truncating it at the `#`.
fn strip_comment(raw: &str) -> &str {
    let mut previous_was_space = false;
    for (position, character) in raw.char_indices() {
        if character == '#' && previous_was_space {
            return raw[..position].trim_end();
        }
        previous_was_space = character.is_whitespace();
    }
    raw.trim_end()
}

/// Collapses every run of whitespace to a single space, so a value occupies one line.
fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<&str>>().join(" ")
}

/// Escapes the three characters that could close or open markup around model-facing prose.
///
/// `&` goes first; escaping it after `<` and `>` would double-escape the entities this function just
/// produced.
fn escape_prose(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Reads a skill's `invocation` block out of its front matter.
///
/// Returns `(model_invocable, user_invocable)`, both defaulting to `true`. The default is upstream's
/// and it is the safe one for a *catalog*: a skill that declares nothing is offered both ways, which
/// is what every skill file written before this field existed expects. Defaulting to `false` would
/// silently hide every such skill from the model.
///
/// The accepted spelling is a nested block, either inline or on following lines:
///
/// ```text
/// invocation: { modelInvocable: false }
/// invocation:
///   modelInvocable: false
///   userInvocable: true
/// ```
///
/// Only those two keys are read; anything else in the block is ignored, because the front matter is
/// a document a person writes by hand and a typo in an unrelated key should not make a skill vanish.
///
/// A missing or unparseable `invocation` is the default rather than `None`: the caller is building a
/// catalog entry, and "declares nothing" and "declares this badly" both mean the same thing to a
/// model deciding whether it may load it.
#[must_use]
pub fn parse_invocation(text: &str) -> (bool, bool) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(block) = front_matter_block(text) else {
        return (true, true);
    };
    // Flatten the block so both spellings read the same: the inline form `invocation: { a: b }`
    // becomes two lines, and the nested form is already lines.
    let flattened = block
        .iter()
        .map(|line| line.replace(['{', '}'], ""))
        .collect::<Vec<_>>()
        .join("\n");
    let Some(start) = flattened.find("invocation:") else {
        return (true, true);
    };
    let tail = &flattened[start + "invocation:".len()..];
    // Stop at the next top-level key so an `invocation` block cannot capture a later sibling.
    let scope = tail.split_once('\n').map_or_else(
        || tail.to_owned(),
        |(first, rest)| {
            let mut scope = String::from(first);
            for line in rest.lines() {
                let indented = line.starts_with(' ') || line.starts_with('\t');
                if !indented && !line.trim().is_empty() {
                    break;
                }
                scope.push('\n');
                scope.push_str(line);
            }
            scope
        },
    );
    let read = |key: &str| -> bool {
        scope
            .split([',', '\n'])
            .filter_map(|entry| entry.split_once(':'))
            .find(|(name, _)| name.trim() == key)
            .is_none_or(|(_, value)| value.trim() != "false")
    };
    (read("modelInvocable"), read("userInvocable"))
}

/// The front matter's lines, when the file has a terminated block.
fn front_matter_block(text: &str) -> Option<Vec<&str>> {
    let mut lines = text.lines();
    if !lines.next().is_some_and(is_fence) {
        return None;
    }
    let mut body = Vec::new();
    for line in lines {
        if is_fence(line) {
            return Some(body);
        }
        body.push(line);
    }
    None
}

#[cfg(test)]
mod invocation_tests {
    use super::*;

    #[test]
    fn a_skill_declaring_nothing_is_invocable_both_ways() {
        // The default every skill file written before this field existed relies on.
        let text = "---\nname: demo\ndescription: does something\n---\nbody\n";
        assert_eq!(parse_invocation(text), (true, true));
    }

    #[test]
    fn an_inline_block_is_read() {
        let text = "---\nname: demo\ninvocation: { modelInvocable: false }\n---\n";
        assert_eq!(parse_invocation(text), (false, true));
    }

    #[test]
    fn a_nested_block_is_read() {
        let text =
            "---\nname: demo\ninvocation:\n  modelInvocable: false\n  userInvocable: true\n---\n";
        assert_eq!(parse_invocation(text), (false, true));
    }

    #[test]
    fn a_later_sibling_key_does_not_leak_into_the_block() {
        // Without a scope limit, `invocation:` would capture `modelInvocable: false` written under
        // some other top-level key.
        let text =
            "---\ninvocation:\n  userInvocable: false\nother:\n  modelInvocable: false\n---\n";
        assert_eq!(parse_invocation(text), (true, false));
    }

    #[test]
    fn no_front_matter_is_the_default() {
        assert_eq!(parse_invocation("just body text\n"), (true, true));
    }
}

#[cfg(test)]
mod root_tests {
    use super::{SkillHomes, load_skill_registry, skill_roots};

    fn skill(dir: &std::path::Path, name: &str, description: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let body =
            format!("---\nname: {name}\ndescription: {description}\n---\nFollow {description}.\n");
        std::fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    #[test]
    fn shelves_run_from_the_project_down_to_the_bundle() {
        let homes = SkillHomes::resolve(
            Some("/data/girder"),
            Some("/home/dev"),
            None,
            Some("/opt/skills"),
            Some("/extra/one:/extra/two"),
        );
        let roots = skill_roots(std::path::Path::new("/work"), &homes);
        let sources: Vec<_> = roots.iter().map(|root| root.source).collect();
        assert_eq!(
            sources,
            vec![
                "project-dsh",
                "project-agents",
                "custom",
                "custom",
                "user-dsh",
                "user-agents",
                "bundled",
            ]
        );
        assert_eq!(roots[0].path, std::path::Path::new("/work/.dsh/skills"));
        assert_eq!(roots[4].path, std::path::Path::new("/data/girder/skills"));
        assert_eq!(
            roots[5].path,
            std::path::Path::new("/home/dev/.agents/skills")
        );
    }

    #[test]
    fn a_relative_home_override_does_not_fall_back_to_the_user_directory() {
        let homes = SkillHomes::resolve(
            Some("relative"),
            Some("/home/dev"),
            None,
            Some("bundle"),
            None,
        );
        assert!(homes.user_skills.is_none());
        assert!(homes.bundled.is_none());
        assert_eq!(
            homes.agents_skills.as_deref(),
            Some(std::path::Path::new("/home/dev/.agents/skills"))
        );
    }

    #[tokio::test]
    async fn a_project_skill_hides_the_user_copy_and_a_personal_skill_remains() {
        let root = std::env::temp_dir().join(format!("girder-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("ws");
        skill(
            &workspace.join(".dsh/skills/shared"),
            "shared",
            "from the project",
        );
        let user = root.join("user-skills");
        skill(&user.join("shared"), "shared", "from the user");
        skill(&user.join("personal"), "personal", "only the user");
        let homes = SkillHomes {
            user_skills: Some(user),
            ..SkillHomes::default()
        };
        let registry = load_skill_registry(&skill_roots(&workspace, &homes));
        let catalog = registry.catalog().await.expect("catalog");
        let shared = catalog
            .iter()
            .find(|skill| skill.name == "shared")
            .expect("shared");
        assert_eq!(shared.description, "from the project");
        assert_eq!(shared.provider, "project-dsh");
        assert!(catalog.iter().any(|skill| skill.name == "personal"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
