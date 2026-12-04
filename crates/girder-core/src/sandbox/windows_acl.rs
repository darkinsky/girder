//! Windows ACL sandbox: identities, the runner contract, and fail-closed confinement.
//!
//! SID derivation and the argv contract are pure. Restricted tokens, NTFS ACEs, and
//! `CreateProcessAsUserW` exist only in the Windows runner. On every other host the runner prints
//! `windows-acl-run:` and exits 127 without starting the wrapped command.

use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::sandbox::policy::{SandboxRootError, assert_temp_root_outside_workspace};

const SUBAUTHORITY_MODULUS: u32 = (1 << 30) - 1;
const RUNNER_NAME: &str = "windows-acl-run";
const FAILURE_EXIT: i32 = 127;
/// `FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD`, with `STANDARD_RIGHTS_WRITE` removed.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const GRANT_MASK: u32 = 0x0011_0156;
/// `FILE_DELETE_CHILD`, denied to Everyone on a granted directory.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const WORLD_DELETE_CHILD: u32 = 0x40;

/// How a prepared run confines the child.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AclMode {
    /// No capability SID is placed on the restricting list.
    ReadOnly,
    /// Workspace and private-temp capability SIDs join the restricting list.
    WorkspaceWrite,
}

/// One `EXPLICIT_ACCESS_W` record, 48 bytes on 64-bit Windows.
#[cfg_attr(not(windows), allow(dead_code))]
#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub(crate) struct ExplicitAccess {
    bytes: [u8; 48],
}

impl ExplicitAccess {
    /// Packs one trustee entry. `sid_address` is the native SID pointer.
    #[cfg_attr(not(windows), allow(dead_code))]
    #[must_use]
    pub(crate) fn new(sid_address: u64, mode: u32, permissions: u32, inheritance: u32) -> Self {
        let mut bytes = [0u8; 48];
        bytes[0..4].copy_from_slice(&permissions.to_le_bytes());
        bytes[4..8].copy_from_slice(&mode.to_le_bytes());
        bytes[8..12].copy_from_slice(&inheritance.to_le_bytes());
        bytes[28..32].copy_from_slice(&0u32.to_le_bytes());
        bytes[40..48].copy_from_slice(&sid_address.to_le_bytes());
        Self { bytes }
    }
}

impl std::fmt::Debug for ExplicitAccess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExplicitAccess")
            .field(
                "permissions",
                &u32::from_le_bytes(self.bytes[0..4].try_into().expect("perm")),
            )
            .field(
                "mode",
                &u32::from_le_bytes(self.bytes[4..8].try_into().expect("mode")),
            )
            .finish()
    }
}

/// A run whose token and grants have been decided, but not yet applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreparedRun {
    /// File-effect mode selecting the restricting SID list.
    pub mode: AclMode,
    /// Canonical workspace receiving the standing grant under workspace-write.
    pub workspace: PathBuf,
    /// Private temp directory receiving the revocable grant.
    pub private_temp: PathBuf,
    /// Workspace capability SID, absent under read-only.
    pub workspace_sid: Option<String>,
    /// Temp capability SID, absent under read-only.
    pub temp_sid: Option<String>,
    /// Whether this process writes the DACLs. Seam-supplied SIDs mean the caller already did.
    pub manage_dacls: bool,
    /// Quoted command line passed to `CreateProcessAsUserW`.
    pub command_line: String,
    /// Child working directory.
    pub cwd: String,
    /// Value assigned to `TMP` and `TEMP` before the child inherits the environment.
    pub private_temp_env: Option<String>,
}

/// The two roots an ACL runner must keep separate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AclRoots {
    /// The canonical workspace root receiving the standing workspace grant.
    pub workspace: PathBuf,
    /// The canonical private temporary root receiving the session grant.
    pub temp: PathBuf,
}

/// Validates the workspace and private temporary roots before ACL materialization.
///
/// This is deliberately separate from SID derivation and from the Windows-only ACL writer. It
/// prevents a caller from accidentally giving a private temporary directory the workspace grant,
/// while still allowing the eventual Windows runner to perform the privileged materialization.
///
/// # Errors
///
/// Returns [`SandboxRootError`] for relative roots, unresolved paths, or a temporary root inside
/// the workspace.
pub fn validate_roots(workspace: &Path, temp: &Path) -> Result<AclRoots, SandboxRootError> {
    if !workspace.is_absolute() {
        return Err(SandboxRootError::new(
            workspace.to_string_lossy(),
            "sandbox workspace root",
            "expected an absolute path",
        ));
    }
    if !temp.is_absolute() {
        return Err(SandboxRootError::new(
            temp.to_string_lossy(),
            "platform temp root",
            "expected an absolute path",
        ));
    }
    assert_temp_root_outside_workspace(workspace, temp)?;
    Ok(AclRoots {
        workspace: workspace.to_path_buf(),
        temp: temp.to_path_buf(),
    })
}

fn subauthorities(input: &[u8]) -> (u32, u32) {
    let digest = Sha256::digest(input);
    let first = (u32::from_le_bytes(digest[0..4].try_into().expect("fixed digest width"))
        % SUBAUTHORITY_MODULUS)
        + 1;
    let second = (u32::from_le_bytes(digest[4..8].try_into().expect("fixed digest width"))
        % SUBAUTHORITY_MODULUS)
        + 1;
    (first, second)
}

/// Derives the stable write identity for one canonical workspace.
///
/// The returned SDDL form is `S-1-4-x-y`.  The identity has no authority by itself: it becomes
/// useful only when an ACL grants it access and a restricted token carries it.
#[must_use]
pub fn workspace_write_sid(canonical_workspace: &str) -> String {
    let (first, second) = subauthorities(canonical_workspace.as_bytes());
    format!("S-1-4-{first}-{second}")
}

/// Derives the private write identity for one canonical temporary directory.
///
/// The `temp\0` domain separator and trailing `-1` keep temporary-directory identities distinct
/// from workspace identities and from one another.
#[must_use]
pub fn temp_write_sid(canonical_temp_dir: &str) -> String {
    let mut input = Vec::with_capacity(5 + canonical_temp_dir.len());
    input.extend_from_slice(b"temp\0");
    input.extend_from_slice(canonical_temp_dir.as_bytes());
    let (first, second) = subauthorities(&input);
    format!("S-1-4-{first}-{second}-1")
}

/// Quotes one Windows command-line argument using `CommandLineToArgvW` rules.
#[must_use]
pub fn quote_windows_arg(argument: &str) -> String {
    if !argument.is_empty() && !argument.contains([' ', '\t', '"']) {
        return argument.to_owned();
    }
    let mut quoted = String::from("\"");
    let mut slashes = 0usize;
    for character in argument.chars() {
        match character {
            '\\' => slashes += 1,
            '"' => {
                quoted.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                quoted.push('"');
                slashes = 0;
            }
            other => {
                quoted.extend(std::iter::repeat_n('\\', slashes));
                quoted.push(other);
                slashes = 0;
            }
        }
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}

/// The `girder windows-acl-run` prefix for one workspace, temp root, and mode.
#[must_use]
pub fn invocation_args(workspace: &str, temp: &str, mode: &str) -> Vec<String> {
    let mut prefix = launcher_prefix();
    prefix.extend([
        "--workspace".to_owned(),
        workspace.to_owned(),
        "--temp".to_owned(),
        temp.to_owned(),
        "--mode".to_owned(),
        mode.to_owned(),
    ]);
    prefix
}

fn launcher_prefix() -> Vec<String> {
    match std::env::current_exe() {
        Ok(path) => {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let program = path.to_string_lossy().into_owned();
            if name == RUNNER_NAME {
                vec![program]
            } else {
                vec![program, RUNNER_NAME.to_owned()]
            }
        }
        Err(_) => vec![RUNNER_NAME.to_owned()],
    }
}

struct ParsedRun {
    workspace: PathBuf,
    temp: PathBuf,
    mode: AclMode,
    write_sid: Option<String>,
    temp_write_sid: Option<String>,
    command: Vec<String>,
}

fn parse_runner_args(args: &[OsString]) -> Result<ParsedRun, String> {
    let mut workspace = None;
    let mut temp = None;
    let mut mode = None;
    let mut write_sid = None;
    let mut temp_write_sid = None;
    let mut index = 0;
    while index < args.len() {
        let token = arg_text(&args[index])?;
        if token == "--" {
            index += 1;
            break;
        }
        index += 1;
        let Some(value) = args.get(index) else {
            return Err(format!("missing value after {token}"));
        };
        let value = arg_text(value)?;
        match token.as_str() {
            "--workspace" => workspace = Some(PathBuf::from(&value)),
            "--temp" => temp = Some(PathBuf::from(&value)),
            "--mode" => mode = Some(value),
            "--write-sid" => write_sid = Some(value),
            "--temp-write-sid" => temp_write_sid = Some(value),
            other => return Err(format!("unknown argument: {other}")),
        }
        index += 1;
    }
    let workspace = workspace.ok_or_else(|| "missing --workspace".to_owned())?;
    let temp = temp.ok_or_else(|| "missing --temp".to_owned())?;
    let mode = match mode.as_deref() {
        Some("read-only") => AclMode::ReadOnly,
        Some("workspace-write") => AclMode::WorkspaceWrite,
        Some(other) => return Err(format!("unknown mode: {other}")),
        None => return Err("unknown mode: ".to_owned()),
    };
    if mode == AclMode::ReadOnly && (write_sid.is_some() || temp_write_sid.is_some()) {
        return Err("read-only does not accept --write-sid or --temp-write-sid".to_owned());
    }
    if mode == AclMode::WorkspaceWrite && write_sid.is_some() != temp_write_sid.is_some() {
        return Err(
            "workspace-write requires --write-sid and --temp-write-sid together".to_owned(),
        );
    }
    let command = args[index..]
        .iter()
        .map(|value| arg_text(value))
        .collect::<Result<Vec<_>, _>>()?;
    if command.is_empty() {
        return Err("missing command after --".to_owned());
    }
    Ok(ParsedRun {
        workspace,
        temp,
        mode,
        write_sid,
        temp_write_sid,
        command,
    })
}

fn arg_text(value: &OsStr) -> Result<String, String> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "windows-acl arguments must be Unicode".to_owned())
}

fn require_directory(label: &str, path: &Path) -> Result<(), String> {
    if path.is_dir() {
        Ok(())
    } else {
        Err(format!(
            "{label} is not an existing directory: {}",
            path.display()
        ))
    }
}

fn prepare_run(parsed: &ParsedRun) -> Result<PreparedRun, String> {
    require_directory("--workspace", &parsed.workspace)?;
    require_directory("--temp", &parsed.temp)?;
    let command_line = parsed
        .command
        .iter()
        .map(|argument| quote_windows_arg(argument))
        .collect::<Vec<_>>()
        .join(" ");
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| parsed.workspace.display().to_string());
    match parsed.mode {
        AclMode::ReadOnly => Ok(PreparedRun {
            mode: AclMode::ReadOnly,
            workspace: parsed.workspace.clone(),
            private_temp: parsed.temp.clone(),
            workspace_sid: None,
            temp_sid: None,
            manage_dacls: false,
            command_line,
            cwd,
            private_temp_env: None,
        }),
        AclMode::WorkspaceWrite => {
            assert_temp_root_outside_workspace(&parsed.workspace, &parsed.temp)
                .map_err(|error| error.to_string())?;
            let (private_temp, manage_dacls, temp_sid) =
                if let Some(expected) = &parsed.temp_write_sid {
                    let derived_workspace =
                        workspace_write_sid(&parsed.workspace.display().to_string());
                    if parsed.write_sid.as_deref() != Some(derived_workspace.as_str()) {
                        return Err("--write-sid does not match --workspace".to_owned());
                    }
                    let derived_temp = temp_write_sid(&parsed.temp.display().to_string());
                    if expected != &derived_temp {
                        return Err("--temp-write-sid does not match --temp".to_owned());
                    }
                    (parsed.temp.clone(), false, derived_temp)
                } else {
                    let private_temp = private_temp_dir(&parsed.temp)?;
                    let derived_temp = temp_write_sid(&private_temp.display().to_string());
                    (private_temp, true, derived_temp)
                };
            Ok(PreparedRun {
                mode: AclMode::WorkspaceWrite,
                workspace_sid: Some(workspace_write_sid(&parsed.workspace.display().to_string())),
                temp_sid: Some(temp_sid),
                private_temp_env: Some(private_temp.display().to_string()),
                private_temp,
                workspace: parsed.workspace.clone(),
                manage_dacls,
                command_line,
                cwd,
            })
        }
    }
}

fn private_temp_dir(root: &Path) -> Result<PathBuf, String> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let path = root.join(format!("girder-{nanos}-{}", std::process::id()));
    std::fs::create_dir(&path).map_err(|error| {
        format!(
            "cannot create private temp directory {}: {error}",
            path.display()
        )
    })?;
    Ok(path)
}

struct PrivateTemp(Option<PathBuf>);

impl Drop for PrivateTemp {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn spawn_prepared(run: &PreparedRun) -> Result<i32, String> {
    #[cfg(windows)]
    {
        super::windows_acl_os::spawn_restricted(run)
    }
    #[cfg(not(windows))]
    {
        let _ = run;
        Err("restricted tokens require Windows; refusing to run the command unconfined".to_owned())
    }
}

/// Runs the Windows ACL runner.
///
/// The wrapped command starts only after Windows has created a restricted token. Any other host,
/// and every preparation failure, exits [`FAILURE_EXIT`] without spawning that command.
#[must_use]
pub fn windows_acl_run(args: &[OsString]) -> i32 {
    let parsed = match parse_runner_args(args) {
        Ok(parsed) => parsed,
        Err(detail) => return runner_failure(&detail),
    };
    let owns_temp = parsed.mode == AclMode::WorkspaceWrite && parsed.temp_write_sid.is_none();
    let prepared = match prepare_run(&parsed) {
        Ok(prepared) => prepared,
        Err(detail) => return runner_failure(&detail),
    };
    let cleanup = PrivateTemp(owns_temp.then(|| prepared.private_temp.clone()));
    let code = match spawn_prepared(&prepared) {
        Ok(code) => code,
        Err(detail) => runner_failure(&detail),
    };
    drop(cleanup);
    code
}

fn runner_failure(detail: &str) -> i32 {
    let _ = writeln!(std::io::stderr(), "{RUNNER_NAME}: {detail}");
    FAILURE_EXIT
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        ExplicitAccess, GRANT_MASK, WORLD_DELETE_CHILD, quote_windows_arg, temp_write_sid,
        validate_roots, windows_acl_run, workspace_write_sid,
    };

    #[test]
    fn workspace_sid_is_stable_and_uses_the_workspace_domain() {
        assert_eq!(
            workspace_write_sid(r"C:\work\repo"),
            "S-1-4-134294048-709749585"
        );
        assert_eq!(
            workspace_write_sid(r"C:\work\repo"),
            workspace_write_sid(r"C:\work\repo")
        );
    }

    #[test]
    fn temp_sid_is_domain_separated_from_workspace_sid() {
        assert_eq!(
            temp_write_sid(r"C:\Users\alice\AppData\Local\Temp\girder-abc"),
            "S-1-4-900620610-69315959-1"
        );
        assert_ne!(
            temp_write_sid(r"C:\work\repo"),
            workspace_write_sid(r"C:\work\repo")
        );
    }

    #[test]
    fn roots_require_absolute_paths() {
        let error = validate_roots(Path::new("workspace"), Path::new("/tmp/girder-temp"))
            .expect_err("relative workspace");
        assert_eq!(error.code(), "SANDBOX_INVALID_ROOT");
        assert!(error.to_string().contains("absolute"));
    }

    #[test]
    fn roots_reject_a_private_directory_inside_the_workspace() {
        let base = std::env::temp_dir().join(format!("girder-acl-roots-{}", std::process::id()));
        let workspace = base.join("workspace");
        let temp = workspace.join("temp");
        std::fs::create_dir_all(&temp).expect("directories");
        let error = validate_roots(&workspace, &temp).expect_err("inherited workspace grant");
        assert!(error.to_string().contains("must be outside the workspace"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn an_argument_with_spaces_is_quoted_for_the_windows_command_line() {
        assert_eq!(quote_windows_arg("plain"), "plain");
        assert_eq!(quote_windows_arg("two words"), "\"two words\"");
        assert_eq!(quote_windows_arg("say \"hi\""), "\"say \\\"hi\\\"\"");
    }

    #[test]
    fn the_grant_mask_excludes_standard_rights_write() {
        let file_generic_write = 0x0012_0116u32;
        let delete = 0x0001_0000u32;
        let standard_rights_write = 0x0002_0000u32;
        assert_eq!(
            GRANT_MASK,
            (file_generic_write | delete | WORLD_DELETE_CHILD) & !standard_rights_write
        );
        let entry = ExplicitAccess::new(0x1234, 1, GRANT_MASK, 0x3);
        assert_eq!(&entry.bytes[0..4], &GRANT_MASK.to_le_bytes());
        assert_eq!(&entry.bytes[40..48], &0x1234u64.to_le_bytes());
    }

    #[cfg(not(windows))]
    #[test]
    fn the_runner_refuses_to_start_the_command_without_a_windows_token() {
        let root = std::env::temp_dir().join(format!("girder-acl-run-{}", std::process::id()));
        let workspace = root.join("workspace");
        let temp = root.join("temp");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&temp).expect("temp");
        let marker = root.join("ran");
        let code = windows_acl_run(&[
            "--workspace".into(),
            workspace.into(),
            "--temp".into(),
            temp.into(),
            "--mode".into(),
            "read-only".into(),
            "--".into(),
            "touch".into(),
            marker.clone().into(),
        ]);
        assert_eq!(code, 127);
        assert!(!marker.exists(), "the wrapped command must not run");
        let _ = std::fs::remove_dir_all(root);
    }
}
