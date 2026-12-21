//! Pinned upstream skill files and the DingTalk `dws` release check.
//!
//! Upstream `packages/connector/upstream-skills` downloads one GitHub commit archive, keeps a
//! directory plus the license, and refuses the set unless the sorted-path digest matches the pin.
//! DingTalk's executable (`packages/connector/dingtalk/src/release.ts`) is the same idea for one
//! release asset: the size and SHA-256 are checked before the file is published. A mismatch is a
//! hard failure. Nothing here embeds a vendor credential.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Which files of a repository archive are kept.
#[derive(Clone, Copy, Debug)]
pub struct SkillSelection {
    /// `<owner>/<repository>`.
    pub repository: &'static str,
    /// Full commit id.
    pub commit: &'static str,
    /// Directory relative to the repository root, without a trailing slash.
    pub directory: &'static str,
    /// Paths under `directory` that are not kept, relative to the repository root.
    pub exclude: &'static [&'static str],
    /// License file kept beside the directory.
    pub license: &'static str,
}

/// A selection pinned by size and digest.
#[derive(Clone, Copy, Debug)]
pub struct SkillSet {
    /// Which files to keep.
    pub selection: SkillSelection,
    /// Total bytes of the kept files. Reading stops once they exceed it.
    pub bytes: u64,
    /// Lowercase SHA-256 of the kept files' sorted paths and contents.
    pub sha256: &'static str,
}

/// WeCom guides. Upstream `WECOM_SKILLS`.
pub const WECOM_SKILLS: SkillSet = SkillSet {
    selection: SkillSelection {
        repository: "WecomTeam/wecom-cli",
        commit: "4c74ff28838d8fba267eaab5179d9d56f9ca61ae",
        directory: "skills",
        exclude: &[],
        license: "LICENSE",
    },
    bytes: 1_754_686,
    sha256: "c75045cc5297d5886c8a7ff01c993a782e50cbd4aa6f6559394b695157d52e10",
};

/// Tencent Meeting guide, without `scripts/agent_init.py`. Upstream `TMEET_SKILLS`.
pub const TMEET_SKILLS: SkillSet = SkillSet {
    selection: SkillSelection {
        repository: "TencentCloud/tencentmeeting-cli",
        commit: "e631b355da2b001d24b82f453b65d96f39c59865",
        directory: "skills/tmeet-skill",
        exclude: &["skills/tmeet-skill/scripts/agent_init.py"],
        license: "LICENSE",
    },
    bytes: 181_429,
    sha256: "9bbdf81af17a49e1610063acd2a29f274313411e64a91e028588e3feb55bb7db",
};

/// One release asset described by size and digest.
#[derive(Clone, Copy, Debug)]
pub struct AssetPin {
    /// Asset file name.
    pub name: &'static str,
    /// Exact byte length.
    pub bytes: u64,
    /// Lowercase SHA-256 of the asset bytes.
    pub sha256: &'static str,
}

/// The pinned `dws` release. Upstream `DWS_RELEASE`.
pub const DWS_VERSION: &str = "1.0.64";

/// Linux x64 `dws` archive.
pub const DWS_LINUX_X64: AssetPin = AssetPin {
    name: "dws-linux-amd64.tar.gz",
    bytes: 18_807_746,
    sha256: "68fd68effdb05c4f7af5771dfc7bf6c10d97d219b3fb992dc99165b198fddb32",
};

/// Linux arm64 `dws` archive.
pub const DWS_LINUX_ARM64: AssetPin = AssetPin {
    name: "dws-linux-arm64.tar.gz",
    bytes: 17_654_096,
    sha256: "351504a475b60c51a7b4abeb1a79f4e8de8b2ce1f06f97e0a5791a996bfe29a9",
};

/// macOS arm64 `dws` archive.
pub const DWS_DARWIN_ARM64: AssetPin = AssetPin {
    name: "dws-darwin-arm64.tar.gz",
    bytes: 16_333_159,
    sha256: "6a33ac7573343ba1cfb26ef126cfa1bdd17e126ddfdff49e450bae336107da23",
};

/// macOS x64 `dws` archive.
pub const DWS_DARWIN_X64: AssetPin = AssetPin {
    name: "dws-darwin-amd64.tar.gz",
    bytes: 17_987_992,
    sha256: "c3c7cde614012ef217debaeb80b42857b0f49e2227bfd8d88718c7aff8718e26",
};

/// Windows x64 `dws` archive. A zip whose root file is `dws.exe`.
pub const DWS_WINDOWS_X64: AssetPin = AssetPin {
    name: "dws-windows-amd64.zip",
    bytes: 20_453_705,
    sha256: "c037bd1a66d50d8427b446ae479e60b8548600f0b5296c0d90d97c8ab898bdd6",
};

/// `dws-skills.zip` pin. Kept files are `multi/` plus the root `LICENSE` and `NOTICE`.
pub const DWS_SKILLS: AssetPin = AssetPin {
    name: "dws-skills.zip",
    bytes: 3_260_967,
    sha256: "106999fc60c713aabbcf67fc183553d62feae210bf650a148ed38670468389de",
};

/// The pinned archive for one OS and CPU, including the Windows zip.
#[must_use]
pub fn dws_archive_for(os: &str, arch: &str) -> Option<&'static AssetPin> {
    match (os, arch) {
        ("linux", "x86_64") => Some(&DWS_LINUX_X64),
        ("linux", "aarch64") => Some(&DWS_LINUX_ARM64),
        ("macos" | "darwin", "aarch64") => Some(&DWS_DARWIN_ARM64),
        ("macos" | "darwin", "x86_64") => Some(&DWS_DARWIN_X64),
        ("windows", "x86_64") => Some(&DWS_WINDOWS_X64),
        _ => None,
    }
}

/// The pinned archive for this process.
#[must_use]
pub fn host_dws_archive() -> Option<&'static AssetPin> {
    dws_archive_for(std::env::consts::OS, std::env::consts::ARCH)
}

/// `dws` on Unix, `dws.exe` on Windows. Upstream `executableFileName`.
#[must_use]
pub fn dws_executable_name(os: &str) -> &'static str {
    if os == "windows" { "dws.exe" } else { "dws" }
}

/// Pinned `dws-skills.zip`.
#[must_use]
pub fn dws_skills_pin() -> &'static AssetPin {
    &DWS_SKILLS
}

/// Whether `bytes` is a zip local-file header.
#[must_use]
pub fn is_zip(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0] == b'P' && bytes[1] == b'K' && bytes[2] == 3 && bytes[3] == 4
}

/// Default DingTalk release prefixes. Upstream `releaseUrls`.
pub const DWS_RELEASE_URLS: &[&str] = &[
    "https://github.com/DingTalk-Real-AI/dingtalk-workspace-cli/releases/download",
    "https://gitee.com/dingtalk-real-ai/dingtalk-workspace-cli/releases/download",
];

/// Default skill-archive prefix. Upstream `skillsUrls`.
pub const DEFAULT_SKILLS_URL: &str = "https://codeload.github.com";

/// Where an entry skill's upstream files stand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillsState {
    /// The pin directory is present.
    Installed,
    /// A download is in progress.
    Downloading,
    /// The pin is absent.
    Failed,
}

impl SkillsState {
    /// The wire name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Downloading => "downloading",
            Self::Failed => "failed",
        }
    }
}

/// Digest of kept files: sorted path, NUL, decimal length, NUL, bytes.
#[must_use]
pub fn digest_files(files: &BTreeMap<String, Vec<u8>>) -> String {
    let mut hasher = Sha256::new();
    for (path, content) in files {
        hasher.update(format!("{path}\0{}\0", content.len()).as_bytes());
        hasher.update(content);
    }
    hex::encode(hasher.finalize())
}

/// Refuses `data` unless its length and SHA-256 match `pin`.
///
/// # Errors
///
/// The length or the digest differs. The message does not include the bytes.
pub fn verify_asset(data: &[u8], pin: &AssetPin) -> Result<(), String> {
    if data.len() as u64 != pin.bytes {
        return Err(format!(
            "connector/failed: {} is {} bytes, not {}",
            pin.name,
            data.len(),
            pin.bytes
        ));
    }
    let digest = hex::encode(Sha256::digest(data));
    if digest != pin.sha256 {
        return Err(format!(
            "connector/failed: {} does not match the pinned digest",
            pin.name
        ));
    }
    Ok(())
}

/// An HTTPS archive prefix with no credentials, query, or fragment.
#[must_use]
pub fn skills_prefix_ok(value: &str) -> bool {
    if !value.starts_with("https://") || value.contains([' ', '?', '#', '@']) {
        return false;
    }
    url::Url::parse(value).is_ok()
}

/// `<prefix>/<owner>/<repository>/tar.gz/<commit>`.
///
/// # Errors
///
/// The prefix is not an HTTPS URL without credentials, a query, or a fragment, or the repository
/// is not `owner/name`.
pub fn archive_url(prefix: &str, selection: &SkillSelection) -> Result<String, String> {
    if !skills_prefix_ok(prefix) {
        return Err(format!(
            "connector/failed: {prefix} is not an HTTPS URL without credentials, a query, or a fragment"
        ));
    }
    let mut parts = selection.repository.split('/');
    let (Some(owner), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "connector/failed: {} is not an owner/repository",
            selection.repository
        ));
    };
    if owner.is_empty() || name.is_empty() || selection.commit.is_empty() {
        return Err("connector/failed: the skill pin is incomplete".to_owned());
    }
    let base = prefix.trim_end_matches('/');
    Ok(format!("{base}/{owner}/{name}/tar.gz/{}", selection.commit))
}

/// Reads the kept files of a gzip or ustar archive.
///
/// Entries must share one top-level directory, which is stripped. A path with an empty segment,
/// `.`, `..`, or a backslash is refused. A kept path that is not a regular file, or that appears
/// twice, is refused. The license file must be present. Reading stops when kept bytes exceed
/// `max_bytes`.
///
/// # Errors
///
/// The archive is malformed or violates one of those rules.
pub fn read_skill_archive(
    bytes: &[u8],
    selection: &SkillSelection,
    max_bytes: u64,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let plain = gunzip_if_needed(bytes)?;
    let entries = read_tar(&plain)?;
    let mut files = BTreeMap::new();
    let mut root: Option<String> = None;
    let mut total = 0_u64;
    for entry in entries {
        let segments = entry_segments(&entry.path)?;
        if segments.is_empty() {
            continue;
        }
        let top = segments[0].clone();
        match &root {
            None => root = Some(top.clone()),
            Some(existing) if existing != &top => {
                return Err(format!(
                    "connector/failed: the archive holds {} outside its top-level directory {existing}",
                    entry.path
                ));
            }
            Some(_) => {}
        }
        if segments.len() == 1 || entry.kind == EntryKind::Directory {
            continue;
        }
        let path = segments[1..].join("/");
        if !is_kept(selection, &path) {
            continue;
        }
        if entry.kind != EntryKind::File {
            return Err(format!(
                "connector/failed: the archive holds {path} as a {}, not a regular file",
                entry.kind.as_str()
            ));
        }
        if files.contains_key(&path) {
            return Err(format!("connector/failed: the archive holds {path} twice"));
        }
        total = total.saturating_add(entry.data.len() as u64);
        if total > max_bytes {
            return Err(format!(
                "connector/failed: the kept files of the archive exceed {max_bytes} bytes"
            ));
        }
        files.insert(path, entry.data);
    }
    if !files.contains_key(selection.license) {
        return Err(format!(
            "connector/failed: the archive holds no {}",
            selection.license
        ));
    }
    Ok(files)
}

/// Verifies a skill archive against its pin.
///
/// # Errors
///
/// [`read_skill_archive`] refused the archive, or the digest does not match.
pub fn verify_skill_archive(
    bytes: &[u8],
    set: &SkillSet,
) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let files = read_skill_archive(bytes, &set.selection, set.bytes)?;
    let digest = digest_files(&files);
    if digest != set.sha256 {
        return Err("connector/failed: the kept files do not match the pinned digest".to_owned());
    }
    Ok(files)
}

/// Writes `files` under `dest` by renaming a sibling staging directory.
///
/// An existing `dest` directory is left in place.
///
/// # Errors
///
/// A path escapes `dest`, or the rename fails and `dest` is still absent.
pub fn publish_files(files: &BTreeMap<String, Vec<u8>>, dest: &Path) -> Result<(), String> {
    if dest.is_dir() {
        return Ok(());
    }
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|_| "connector/failed: could not create the skill cache".to_owned())?;
    let staging = parent.join(format!(
        ".{}-{}",
        dest.file_name().and_then(|n| n.to_str()).unwrap_or("pin"),
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)
        .map_err(|_| "connector/failed: could not stage the skill files".to_owned())?;
    for (path, bytes) in files {
        let file = safe_join(&staging, path)?;
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)
                .map_err(|_| "connector/failed: could not create a skill directory".to_owned())?;
        }
        fs::write(&file, bytes)
            .map_err(|_| "connector/failed: could not write a skill file".to_owned())?;
    }
    match fs::rename(&staging, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.is_dir() => {
            let _ = fs::remove_dir_all(&staging);
            Ok(())
        }
        Err(_) => {
            let _ = fs::remove_dir_all(&staging);
            Err("connector/failed: could not publish the skill files".to_owned())
        }
    }
}

/// Deletes other `skills-*` directories beside `current`.
pub fn prune_other_pins(pins: &Path, current: &str) {
    let Ok(entries) = fs::read_dir(pins) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name != current && name.starts_with("skills-") {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Cache directory for one plugin's pin: `<cache>/<plugin>/skills-<digest16>`.
#[must_use]
pub fn pin_directory(cache: &Path, plugin: &str, sha256: &str) -> PathBuf {
    let prefix: String = sha256.chars().take(16).collect();
    cache.join(plugin).join(format!("skills-{prefix}"))
}

/// `installed` when `directory` exists, otherwise `failed`.
#[must_use]
pub fn directory_state(directory: &Path) -> SkillsState {
    if directory.is_dir() {
        SkillsState::Installed
    } else {
        SkillsState::Failed
    }
}

/// Parses a packaged entry `SKILL.md`.
///
/// # Errors
///
/// The file has no front matter, or the front matter has no skill name and description.
pub fn read_entry(raw: &str) -> Result<EntrySkill, String> {
    let (name, description) = crate::skill::catalog::parse_frontmatter(raw).ok_or_else(|| {
        "connector/failed: the entry skill needs a name and a description".to_owned()
    })?;
    if !crate::skill::policy::is_skill_name(&name) || description.is_empty() {
        return Err("connector/failed: the entry skill needs a name and a description".to_owned());
    }
    let body = body_after_frontmatter(raw).unwrap_or_default();
    if body.is_empty() {
        return Err("connector/failed: the entry skill has no instructions".to_owned());
    }
    Ok(EntrySkill {
        name,
        description,
        body,
    })
}

/// A packaged entry skill.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntrySkill {
    /// Front-matter name.
    pub name: String,
    /// Front-matter description.
    pub description: String,
    /// Instructions after the front matter.
    pub body: String,
}

fn body_after_frontmatter(raw: &str) -> Option<String> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let rest = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))?;
    let end = rest.find("\n---").map(|index| index + 1)?;
    let after = rest[end..].strip_prefix("---").unwrap_or(&rest[end..]);
    let after = after
        .strip_prefix("\r\n")
        .or_else(|| after.strip_prefix('\n'))?;
    Some(after.trim().to_owned())
}

fn is_kept(selection: &SkillSelection, path: &str) -> bool {
    path == selection.license
        || (path.starts_with(&format!("{}/", selection.directory))
            && !selection.exclude.contains(&path))
}

fn entry_segments(path: &str) -> Result<Vec<String>, String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment.contains('\\') {
            return Err(format!(
                "connector/failed: the archive holds the unsafe path {path}"
            ));
        }
        segments.push(segment.to_owned());
    }
    Ok(segments)
}

fn safe_join(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let mut out = root.to_path_buf();
    for segment in entry_segments(relative)? {
        out.push(segment);
    }
    if !out.starts_with(root) {
        return Err(format!(
            "connector/failed: {relative} escapes the skill directory"
        ));
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Other,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Directory => "directory",
            Self::Other => "other",
        }
    }
}

struct TarEntry {
    path: String,
    kind: EntryKind,
    data: Vec<u8>,
}

fn gunzip_if_needed(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() >= 2 && bytes[0] == 0x1f && bytes[1] == 0x8b {
        let mut decoder = flate2::read::GzDecoder::new(bytes);
        let mut plain = Vec::new();
        decoder
            .read_to_end(&mut plain)
            .map_err(|_| "connector/failed: the archive is not gzip".to_owned())?;
        Ok(plain)
    } else {
        Ok(bytes.to_vec())
    }
}

fn read_tar(bytes: &[u8]) -> Result<Vec<TarEntry>, String> {
    let mut offset = 0;
    let mut long_name: Option<String> = None;
    let mut entries = Vec::new();
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        offset += 512;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let typeflag = header[156];
        let size = parse_octal(&header[124..136])?;
        let data_len = usize::try_from(size).unwrap_or(usize::MAX);
        if offset.saturating_add(data_len) > bytes.len() {
            return Err("connector/failed: the archive is truncated".to_owned());
        }
        let data = bytes[offset..offset + data_len].to_vec();
        let padded = size.div_ceil(512) * 512;
        offset = offset.saturating_add(usize::try_from(padded).unwrap_or(usize::MAX));
        if typeflag == b'L' {
            long_name = Some(
                String::from_utf8_lossy(&data)
                    .trim_end_matches('\0')
                    .to_owned(),
            );
            continue;
        }
        if typeflag == b'x' || typeflag == b'g' {
            if let Some(path) = pax_path(&data) {
                long_name = Some(path);
            }
            continue;
        }
        let path = long_name.take().unwrap_or_else(|| header_path(header));
        if path.is_empty() {
            continue;
        }
        let kind = match typeflag {
            b'0' | b'\0' => EntryKind::File,
            b'5' => EntryKind::Directory,
            _ => EntryKind::Other,
        };
        entries.push(TarEntry { path, kind, data });
    }
    Ok(entries)
}

fn header_path(header: &[u8]) -> String {
    let name = cstr(&header[..100]);
    let prefix = cstr(&header[345..500]);
    if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    }
}

fn cstr(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).trim().to_owned()
}

fn parse_octal(bytes: &[u8]) -> Result<u64, String> {
    let text = cstr(bytes);
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text.trim(), 8)
        .map_err(|_| "connector/failed: the archive has a bad size".to_owned())
}

fn pax_path(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    for record in text.split('\n') {
        let Some((_, rest)) = record.split_once(' ') else {
            continue;
        };
        if let Some(path) = rest.strip_prefix("path=") {
            return Some(path.to_owned());
        }
    }
    None
}

/// Pulls one regular file whose final path segment is `name` out of a gzip or ustar archive.
///
/// # Errors
///
/// The archive is malformed, or it does not contain exactly one such file.
pub fn extract_named_file(bytes: &[u8], name: &str) -> Result<Vec<u8>, String> {
    let plain = gunzip_if_needed(bytes)?;
    let entries = read_tar(&plain)?;
    let mut found = None;
    for entry in entries {
        let segment = entry.path.rsplit('/').next().unwrap_or(entry.path.as_str());
        if segment == name && entry.kind == EntryKind::File {
            if found.is_some() {
                return Err(format!("connector/failed: the archive holds {name} twice"));
            }
            found = Some(entry.data);
        } else if segment == name && entry.kind != EntryKind::File {
            return Err(format!(
                "connector/failed: the archive holds {name} as a {}, not a regular file",
                entry.kind.as_str()
            ));
        }
    }
    found.ok_or_else(|| format!("connector/failed: the archive holds no {name}"))
}

/// Kept files of `dws-skills.zip`: `multi/` with that prefix removed, plus root `LICENSE` and `NOTICE`.
///
/// A symlink, a non-regular file, an unsafe path, a duplicate, or a missing `LICENSE` is refused.
/// The caller checks the archive digest before calling this.
///
/// # Errors
///
/// The zip cannot be read, or a kept entry breaks one of those rules.
pub fn unpack_skill_zip(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let entries = read_zip(bytes)?;
    let mut files = BTreeMap::new();
    for entry in entries {
        let Some(path) = skill_zip_path(&entry.name)? else {
            continue;
        };
        if entry.symlink || entry.directory || !entry.regular {
            return Err(format!(
                "connector/failed: dws-skills.zip holds {path} as a link or directory, not a regular file"
            ));
        }
        if files.contains_key(&path) {
            return Err(format!(
                "connector/failed: dws-skills.zip holds {path} twice"
            ));
        }
        files.insert(path, entry.data);
    }
    if !files.contains_key("LICENSE") {
        return Err("connector/failed: dws-skills.zip holds no LICENSE".to_owned());
    }
    Ok(files)
}

/// The single regular file named `file_name` at any depth of a zip release archive.
///
/// Upstream Windows `dws` archives carry `dws.exe` at the root. A symlink or a second copy is refused.
///
/// # Errors
///
/// The zip cannot be read, or it does not hold exactly one regular file of that name.
pub fn unpack_executable_zip(bytes: &[u8], file_name: &str) -> Result<Vec<u8>, String> {
    let entries = read_zip(bytes)?;
    let mut found = None;
    for entry in entries {
        let segment = entry
            .name
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(entry.name.as_str());
        if segment != file_name {
            continue;
        }
        if entry.name.contains('\\') || skill_segments_ok(&entry.name).is_err() {
            return Err(format!(
                "connector/failed: the archive holds the unsafe path {}",
                entry.name
            ));
        }
        if entry.symlink || entry.directory || !entry.regular {
            return Err(format!(
                "connector/failed: the archive holds {file_name} as a link or directory, not a regular file"
            ));
        }
        if found.is_some() {
            return Err(format!(
                "connector/failed: the archive holds {file_name} twice"
            ));
        }
        found = Some(entry.data);
    }
    found.ok_or_else(|| format!("connector/failed: the archive holds no {file_name}"))
}

/// Writes a verified skills zip under `dest`.
///
/// # Errors
///
/// [`unpack_skill_zip`] or [`publish_files`] failed.
pub fn publish_skill_zip(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let files = unpack_skill_zip(bytes)?;
    publish_files(&files, dest)
}

struct ZipEntry {
    name: String,
    data: Vec<u8>,
    symlink: bool,
    directory: bool,
    regular: bool,
}

fn skill_zip_path(name: &str) -> Result<Option<String>, String> {
    if name.ends_with('/') {
        return Ok(None);
    }
    let rel = if let Some(rest) = name.strip_prefix("multi/") {
        if rest.is_empty() {
            return Ok(None);
        }
        rest
    } else if name == "LICENSE" || name == "NOTICE" {
        name
    } else {
        return Ok(None);
    };
    skill_segments_ok(rel)
        .map_err(|_| format!("connector/failed: dws-skills.zip holds the unsafe path {name}"))?;
    Ok(Some(rel.to_owned()))
}

fn skill_segments_ok(path: &str) -> Result<(), ()> {
    if path.starts_with('/') || path.contains('\\') {
        return Err(());
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(());
        }
    }
    Ok(())
}

fn read_zip(bytes: &[u8]) -> Result<Vec<ZipEntry>, String> {
    if !is_zip(bytes)
        && !bytes
            .windows(4)
            .any(|window| window == [0x50, 0x4b, 0x05, 0x06])
    {
        return Err("connector/failed: the archive is not a zip".to_owned());
    }
    let eocd = find_eocd(bytes)?;
    let count = read_u16(bytes, eocd + 10)? as usize;
    let cd_len = read_u32(bytes, eocd + 12)? as usize;
    let cd_off = read_u32(bytes, eocd + 16)? as usize;
    if cd_off == u32::MAX as usize || cd_len == u32::MAX as usize {
        return Err("connector/failed: a zip64 archive is not accepted".to_owned());
    }
    if cd_off.saturating_add(cd_len) > bytes.len() {
        return Err("connector/failed: the zip directory is truncated".to_owned());
    }
    let mut cursor = cd_off;
    let end = cd_off + cd_len;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        if cursor + 46 > end {
            return Err("connector/failed: the zip directory is truncated".to_owned());
        }
        if read_u32(bytes, cursor)? != 0x0201_4b50 {
            return Err("connector/failed: the zip directory is not a central header".to_owned());
        }
        let version_made = read_u16(bytes, cursor + 4)?;
        let flags = read_u16(bytes, cursor + 8)?;
        let method = read_u16(bytes, cursor + 10)?;
        let crc = read_u32(bytes, cursor + 16)?;
        let compressed = read_u32(bytes, cursor + 20)? as usize;
        let uncompressed = read_u32(bytes, cursor + 24)? as usize;
        let name_len = read_u16(bytes, cursor + 28)? as usize;
        let extra_len = read_u16(bytes, cursor + 30)? as usize;
        let comment_len = read_u16(bytes, cursor + 32)? as usize;
        let external = read_u32(bytes, cursor + 38)?;
        let local_off = read_u32(bytes, cursor + 42)? as usize;
        let name_at = cursor + 46;
        let name_end = name_at + name_len;
        if name_end + extra_len + comment_len > end {
            return Err("connector/failed: the zip directory is truncated".to_owned());
        }
        let name = std::str::from_utf8(&bytes[name_at..name_end])
            .map_err(|_| "connector/failed: a zip path is not UTF-8".to_owned())?
            .to_owned();
        cursor = name_end + extra_len + comment_len;
        if flags & 1 != 0 {
            return Err(format!(
                "connector/failed: the zip encrypts {name}, which this Host will not read"
            ));
        }
        if compressed == u32::MAX as usize || local_off == u32::MAX as usize {
            return Err("connector/failed: a zip64 archive is not accepted".to_owned());
        }
        let data = inflate_local(
            bytes,
            local_off,
            method,
            compressed,
            uncompressed,
            crc,
            &name,
        )?;
        let symlink = zip_symlink(version_made, external);
        let directory = name.ends_with('/') || zip_directory(version_made, external);
        entries.push(ZipEntry {
            name,
            data,
            symlink,
            directory,
            regular: !symlink && !directory,
        });
    }
    Ok(entries)
}

fn inflate_local(
    bytes: &[u8],
    local_off: usize,
    method: u16,
    compressed: usize,
    uncompressed: usize,
    crc: u32,
    name: &str,
) -> Result<Vec<u8>, String> {
    if local_off + 30 > bytes.len() || read_u32(bytes, local_off)? != 0x0403_4b50 {
        return Err(format!("connector/failed: {name} has no local zip header"));
    }
    let name_len = read_u16(bytes, local_off + 26)? as usize;
    let extra_len = read_u16(bytes, local_off + 28)? as usize;
    let data_at = local_off + 30 + name_len + extra_len;
    let data_end = data_at.saturating_add(compressed);
    if data_end > bytes.len() {
        return Err(format!("connector/failed: {name} is truncated"));
    }
    let raw = &bytes[data_at..data_end];
    let plain = match method {
        0 => raw.to_vec(),
        8 => {
            let mut decoder = flate2::read::DeflateDecoder::new(raw);
            let mut plain = Vec::new();
            decoder
                .read_to_end(&mut plain)
                .map_err(|_| format!("connector/failed: {name} is not deflate"))?;
            plain
        }
        _ => {
            return Err(format!(
                "connector/failed: {name} uses compression method {method}, which this Host will not read"
            ));
        }
    };
    if plain.len() != uncompressed {
        return Err(format!(
            "connector/failed: {name} expanded to {} bytes, not {uncompressed}",
            plain.len()
        ));
    }
    if crc32(&plain) != crc {
        return Err(format!("connector/failed: {name} does not match its crc"));
    }
    Ok(plain)
}

fn zip_symlink(version_made: u16, external: u32) -> bool {
    let host = version_made >> 8;
    let mode = external >> 16;
    (host == 3 || host == 19 || mode != 0) && mode & 0o170_000 == 0o120_000
}

fn zip_directory(version_made: u16, external: u32) -> bool {
    let host = version_made >> 8;
    let mode = external >> 16;
    (host == 3 || host == 19) && mode & 0o170_000 == 0o040_000
}

fn find_eocd(bytes: &[u8]) -> Result<usize, String> {
    if bytes.len() < 22 {
        return Err("connector/failed: the archive is not a zip".to_owned());
    }
    let start = bytes.len().saturating_sub(22 + 65_535);
    let mut index = bytes.len() - 22;
    loop {
        if bytes[index..index + 4] == [0x50, 0x4b, 0x05, 0x06] {
            let comment = read_u16(bytes, index + 20)? as usize;
            if index + 22 + comment == bytes.len() {
                return Ok(index);
            }
        }
        if index == start {
            break;
        }
        index -= 1;
    }
    Err("connector/failed: the zip has no end directory".to_owned())
}

fn read_u16(bytes: &[u8], at: usize) -> Result<u16, String> {
    let slice = bytes
        .get(at..at + 2)
        .ok_or_else(|| "connector/failed: the zip is truncated".to_owned())?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, String> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or_else(|| "connector/failed: the zip is truncated".to_owned())?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection() -> SkillSelection {
        SkillSelection {
            repository: "vendor/skills-repo",
            commit: "0123456789abcdef0123456789abcdef01234567",
            directory: "skills",
            exclude: &["skills/skip.md"],
            license: "LICENSE",
        }
    }

    fn ustar(path: &str, typeflag: u8, data: &[u8]) -> Vec<u8> {
        let mut header = vec![0_u8; 512];
        let bytes = path.as_bytes();
        header[..bytes.len().min(100)].copy_from_slice(&bytes[..bytes.len().min(100)]);
        let size = format!("{:o}", data.len());
        let size_bytes = size.as_bytes();
        header[124..124 + size_bytes.len()].copy_from_slice(size_bytes);
        header[156] = typeflag;
        header[257..262].copy_from_slice(b"ustar");
        let mut block = header;
        block.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        block.extend(std::iter::repeat_n(0, pad));
        block
    }

    fn archive(files: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for (path, kind, data) in files {
            bytes.extend(ustar(path, *kind, data));
        }
        bytes.extend(std::iter::repeat_n(0, 1024));
        bytes
    }

    #[test]
    fn digest_covers_sorted_paths_and_lengths() {
        let mut files = BTreeMap::new();
        files.insert("LICENSE".to_owned(), b"x".to_vec());
        files.insert("skills/b.md".to_owned(), "é".as_bytes().to_vec());
        let digest = digest_files(&files);
        let mut hasher = Sha256::new();
        hasher.update(b"LICENSE\x001\x00");
        hasher.update(b"x");
        hasher.update(b"skills/b.md\x002\x00");
        hasher.update("é".as_bytes());
        assert_eq!(digest, hex::encode(hasher.finalize()));
    }

    #[test]
    fn an_unsafe_path_a_symlink_and_a_missing_license_are_refused() {
        let sel = selection();
        let dot = archive(&[
            ("repo/skills/./a.md", b'0', b"a"),
            ("repo/LICENSE", b'0', b"l"),
        ]);
        assert!(
            read_skill_archive(&dot, &sel, 100)
                .unwrap_err()
                .contains("unsafe path")
        );
        let link = archive(&[
            ("repo/skills/a.md", b'2', b"/etc/passwd"),
            ("repo/LICENSE", b'0', b"l"),
        ]);
        assert!(
            read_skill_archive(&link, &sel, 100)
                .unwrap_err()
                .contains("not a regular file")
        );
        let no_license = archive(&[("repo/skills/a.md", b'0', b"a")]);
        assert!(
            read_skill_archive(&no_license, &sel, 100)
                .unwrap_err()
                .contains("no LICENSE")
        );
    }

    #[test]
    fn kept_files_drop_the_top_level_directory_and_exclusions() {
        let sel = selection();
        let bytes = archive(&[
            ("repo/LICENSE", b'0', b"mit"),
            ("repo/skills/a.md", b'0', b"alpha"),
            ("repo/skills/skip.md", b'0', b"nope"),
            ("repo/other/nope.md", b'0', b"nope"),
        ]);
        let files = read_skill_archive(&bytes, &sel, 100).expect("kept");
        assert_eq!(
            files.get("LICENSE").map(Vec::as_slice),
            Some(b"mit".as_slice())
        );
        assert_eq!(
            files.get("skills/a.md").map(Vec::as_slice),
            Some(b"alpha".as_slice())
        );
        assert!(!files.contains_key("skills/skip.md"));
        assert!(!files.contains_key("other/nope.md"));
    }

    #[test]
    fn a_mismatched_asset_is_refused_without_echoing_the_bytes() {
        let pin = AssetPin {
            name: "dws.tar.gz",
            bytes: 4,
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        };
        let error = verify_asset(b"nope", &pin).unwrap_err();
        assert!(error.contains("pinned digest") || error.contains("bytes"));
        assert!(!error.contains("nope"));
    }

    #[test]
    fn a_skill_url_with_credentials_or_a_query_is_refused() {
        let sel = selection();
        assert!(archive_url("http://codeload.github.com", &sel).is_err());
        assert!(archive_url("https://user@codeload.github.com", &sel).is_err());
        assert!(archive_url("https://codeload.github.com/x?y", &sel).is_err());
        assert_eq!(
            archive_url("https://codeload.github.com/", &sel).unwrap(),
            "https://codeload.github.com/vendor/skills-repo/tar.gz/0123456789abcdef0123456789abcdef01234567"
        );
    }

    fn crc32_bytes(data: &[u8]) -> u32 {
        crc32(data)
    }

    fn zip_archive(files: &[(&str, &[u8], u16, u16)]) -> Vec<u8> {
        let mut locals = Vec::new();
        let mut centrals = Vec::new();
        let mut offset = 0_u32;
        for (name, data, mode, method) in files {
            let name_bytes = name.as_bytes();
            let crc = crc32_bytes(data);
            let stored = if *method == 0 {
                data.to_vec()
            } else {
                use std::io::Write;
                let mut encoder =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(data).expect("deflate");
                encoder.finish().expect("deflate")
            };
            let mut local = Vec::new();
            local.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
            local.extend_from_slice(&20_u16.to_le_bytes());
            local.extend_from_slice(&0_u16.to_le_bytes());
            local.extend_from_slice(&method.to_le_bytes());
            local.extend_from_slice(&0_u16.to_le_bytes());
            local.extend_from_slice(&0_u16.to_le_bytes());
            local.extend_from_slice(&crc.to_le_bytes());
            local.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            local.extend_from_slice(&(data.len() as u32).to_le_bytes());
            local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            local.extend_from_slice(&0_u16.to_le_bytes());
            local.extend_from_slice(name_bytes);
            local.extend_from_slice(&stored);
            let mut central = Vec::new();
            central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
            central.extend_from_slice(&((3_u16 << 8) | 20).to_le_bytes());
            central.extend_from_slice(&20_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&method.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&crc.to_le_bytes());
            central.extend_from_slice(&(stored.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&0_u16.to_le_bytes());
            central.extend_from_slice(&(u32::from(*mode) << 16).to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name_bytes);
            offset += u32::try_from(local.len()).unwrap_or(u32::MAX);
            locals.extend(local);
            centrals.extend(central);
        }
        let directory_at = u32::try_from(locals.len()).unwrap_or(u32::MAX);
        let directory_len = u32::try_from(centrals.len()).unwrap_or(u32::MAX);
        let mut out = locals;
        out.extend(centrals);
        out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&directory_len.to_le_bytes());
        out.extend_from_slice(&directory_at.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out
    }

    #[test]
    fn a_skills_zip_keeps_multi_and_the_license_and_refuses_the_rest() {
        let good = zip_archive(&[
            ("multi/calendar/SKILL.md", b"body", 0o100644, 8),
            ("multi/notes.txt", b"n", 0o100644, 0),
            ("LICENSE", b"mit", 0o100644, 0),
            ("NOTICE", b"note", 0o100644, 0),
            ("ignored.txt", b"no", 0o100644, 0),
        ]);
        let files = unpack_skill_zip(&good).expect("skills");
        assert_eq!(
            files.get("calendar/SKILL.md").map(Vec::as_slice),
            Some(b"body".as_slice())
        );
        assert_eq!(
            files.get("LICENSE").map(Vec::as_slice),
            Some(b"mit".as_slice())
        );
        assert_eq!(
            files.get("NOTICE").map(Vec::as_slice),
            Some(b"note".as_slice())
        );
        assert!(!files.contains_key("ignored.txt"));
        assert!(!files.contains_key("multi/calendar/SKILL.md"));

        let traversal = zip_archive(&[
            ("multi/../SECRET", b"x", 0o100644, 0),
            ("LICENSE", b"mit", 0o100644, 0),
        ]);
        assert!(
            unpack_skill_zip(&traversal)
                .unwrap_err()
                .contains("unsafe path")
        );

        let link = zip_archive(&[
            ("multi/calendar/SKILL.md", b"/etc/passwd", 0o120777, 0),
            ("LICENSE", b"mit", 0o100644, 0),
        ]);
        assert!(
            unpack_skill_zip(&link)
                .unwrap_err()
                .contains("not a regular file")
        );

        let no_license = zip_archive(&[("multi/calendar/SKILL.md", b"body", 0o100644, 0)]);
        assert!(
            unpack_skill_zip(&no_license)
                .unwrap_err()
                .contains("no LICENSE")
        );
    }

    #[test]
    fn a_windows_executable_zip_keeps_one_regular_dws_exe() {
        assert_eq!(
            dws_archive_for("windows", "x86_64").map(|pin| pin.name),
            Some("dws-windows-amd64.zip")
        );
        assert_eq!(dws_executable_name("windows"), "dws.exe");
        let archive = zip_archive(&[
            ("dws.exe", b"elf", 0o100755, 0),
            ("README", b"hi", 0o100644, 0),
        ]);
        assert_eq!(
            unpack_executable_zip(&archive, "dws.exe").expect("exe"),
            b"elf"
        );
        let link = zip_archive(&[("dws.exe", b"elsewhere", 0o120777, 0)]);
        assert!(
            unpack_executable_zip(&link, "dws.exe")
                .unwrap_err()
                .contains("not a regular file")
        );
    }

    #[test]
    fn the_packaged_entries_have_a_skill_name_and_a_body() {
        for raw in [
            include_str!("entries/feishu.md"),
            include_str!("entries/dingtalk.md"),
            include_str!("entries/wecom.md"),
            include_str!("entries/tencent-meeting.md"),
        ] {
            let entry = read_entry(raw).expect("entry");
            assert!(!entry.name.is_empty());
            assert!(!entry.body.contains("name:"));
        }
    }
}
