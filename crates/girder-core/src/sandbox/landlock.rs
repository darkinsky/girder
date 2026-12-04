//! The `landlock-run` launcher: install a Landlock ruleset, then `exec` the command.
//!
//! The flag grammar, exit code 125, and report lines follow the upstream CLI contract in
//! `native/system/docs/cli-contract.md`. `--ro` grants read and execute; `--rw` grants every
//! filesystem access the running ABI can govern. A kernel that cannot enforce Landlock exits
//! before the command starts.

use std::ffi::{CString, OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::sync::OnceLock;

use girder_core::SandboxEnforcement;

const LAUNCHER_FAILURE_EXIT: i32 = 125;
const MAX_ABI: i64 = 5;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const SYS_CREATE_RULESET: i64 = 444;
const SYS_ADD_RULE: i64 = 445;
const SYS_RESTRICT_SELF: i64 = 446;

const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
const FS_REFER: u64 = 1 << 13;
const FS_TRUNCATE: u64 = 1 << 14;
const FS_IOCTL_DEV: u64 = 1 << 15;
const ABI1_MASK: u64 = FS_EXECUTE
    | FS_WRITE_FILE
    | FS_READ_FILE
    | FS_READ_DIR
    | FS_REMOVE_DIR
    | FS_REMOVE_FILE
    | FS_MAKE_CHAR
    | FS_MAKE_DIR
    | FS_MAKE_REG
    | FS_MAKE_SOCK
    | FS_MAKE_FIFO
    | FS_MAKE_BLOCK
    | FS_MAKE_SYM;
const FILE_BITS: u64 = FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV;
const READ_SIDE: u64 = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// The ABI version, or `None` when this kernel has no Landlock.
#[must_use]
pub fn abi() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: a null ruleset and a zero size with the version flag is the documented probe.
        // The kernel writes nothing and the pointer is not dereferenced.
        #[allow(unsafe_code, reason = "Landlock ABI probe is a documented raw syscall")]
        let result = unsafe {
            libc::syscall(
                SYS_CREATE_RULESET,
                std::ptr::null::<u8>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
        };
        if result < 0 {
            None
        } else {
            u32::try_from(result).ok()
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Parses `landlock-run` arguments and either probes or confines then `exec`s.
///
/// The return value is the process exit code. A successful `exec` does not return.
#[must_use]
pub fn landlock_run(args: &[OsString]) -> i32 {
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(code) => return code,
    };
    if invocation.probe {
        return probe_and_report();
    }
    match restrict(&invocation.readonly, &invocation.readwrite) {
        Ok(partial) => {
            if partial {
                let _ = writeln!(
                    std::io::stderr(),
                    "landlock-run: partial enforcement (older Landlock ABI)"
                );
            }
            exec_command(&invocation.command)
        }
        Err(code) => code,
    }
}

/// Functional probe of this process image, cached for the process lifetime.
///
/// Only the `girder` and `landlock-run` binaries understand the launcher entry, so any other
/// executable (a test harness, for example) is reported as unusable rather than re-executed.
#[must_use]
pub fn probe() -> Option<SandboxEnforcement> {
    static CACHED: OnceLock<Option<SandboxEnforcement>> = OnceLock::new();
    *CACHED.get_or_init(probe_uncached)
}

fn probe_uncached() -> Option<SandboxEnforcement> {
    if abi().is_none() {
        return None;
    }
    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    let name = exe.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if name != "girder" && name != "landlock-run" {
        return None;
    }
    let mut command = std::process::Command::new(&exe);
    if name != "landlock-run" {
        command.arg("landlock-run");
    }
    command.arg("--probe").stdin(std::process::Stdio::null());
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.contains("partially enforced") {
        Some(SandboxEnforcement::Partial)
    } else if stdout.contains("fully enforced") {
        Some(SandboxEnforcement::Full)
    } else {
        None
    }
}

struct Invocation {
    probe: bool,
    readonly: Vec<OsString>,
    readwrite: Vec<OsString>,
    command: Vec<OsString>,
}

fn parse(args: &[OsString]) -> Result<Invocation, i32> {
    let mut invocation = Invocation {
        probe: false,
        readonly: Vec::new(),
        readwrite: Vec::new(),
        command: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "--probe" {
            if args.len() != 1 {
                return Err(fail_usage("--probe takes no other arguments"));
            }
            invocation.probe = true;
            index += 1;
        } else if arg == "--ro" || arg == "--rw" {
            let Some(path) = args.get(index + 1) else {
                return Err(fail_usage(&format!("{arg} requires a path")));
            };
            if arg == "--ro" {
                invocation.readonly.push(path.clone());
            } else {
                invocation.readwrite.push(path.clone());
            }
            index += 2;
        } else if arg == "--" {
            invocation.command.extend(args[index + 1..].iter().cloned());
            break;
        } else {
            return Err(fail_usage(&format!("unknown argument: {arg}")));
        }
    }
    if !invocation.probe && invocation.command.first().is_none() {
        return Err(fail_usage("missing `-- <argv>...` command"));
    }
    Ok(invocation)
}

fn probe_and_report() -> i32 {
    match restrict(&[OsString::from("/")], &[]) {
        Ok(partial) => {
            let line = if partial {
                "landlock: partially enforced (older ABI)"
            } else {
                "landlock: fully enforced"
            };
            println!("{line}");
            0
        }
        Err(code) => code,
    }
}

fn restrict(readonly: &[OsString], readwrite: &[OsString]) -> Result<bool, i32> {
    let Some(version) = abi() else {
        return Err(fail(
            "landlock is not enforced by this kernel (ABI unsupported or disabled)",
        ));
    };
    let abi = i64::from(version);
    let partial = abi < MAX_ABI;
    let handled = fs_mask(if partial { abi } else { MAX_ABI });
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: `attr` is a live ruleset attribute of the size passed to the kernel.
    #[allow(unsafe_code, reason = "Landlock ruleset creation is a raw syscall")]
    let ruleset = unsafe {
        libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::from_ref(&attr),
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if ruleset < 0 {
        return Err(fail_errno("landlock ruleset error"));
    }
    let ruleset_fd = i32::try_from(ruleset).unwrap_or(-1);
    for path in readonly {
        add_rule(ruleset_fd, path, READ_SIDE & handled)?;
    }
    for path in readwrite {
        add_rule(ruleset_fd, path, handled)?;
    }
    // SAFETY: `PR_SET_NO_NEW_PRIVS` takes no pointers. It is required before an unprivileged
    // `landlock_restrict_self`.
    #[allow(
        unsafe_code,
        reason = "no_new_privs is required before Landlock restrict"
    )]
    let no_new_privs = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    if no_new_privs != 0 {
        return Err(fail_errno("landlock ruleset error"));
    }
    // SAFETY: `ruleset_fd` is the ruleset created above. A zero flags word adds no extra behavior.
    #[allow(unsafe_code, reason = "Landlock restrict_self is a raw syscall")]
    let restricted = unsafe { libc::syscall(SYS_RESTRICT_SELF, ruleset_fd, 0u32) };
    if restricted != 0 {
        return Err(fail_errno("landlock ruleset error"));
    }
    // SAFETY: the ruleset fd is ours and is not used again after restrict.
    #[allow(unsafe_code, reason = "close the ruleset fd after it is installed")]
    unsafe {
        libc::close(ruleset_fd);
    }
    Ok(partial)
}

fn add_rule(ruleset_fd: i32, path: &OsStr, mut access: u64) -> Result<(), i32> {
    let Ok(c_path) = CString::new(path.as_bytes()) else {
        return Err(fail("cannot open rule path: path contains a NUL"));
    };
    // SAFETY: `c_path` is a NUL-terminated path. `O_PATH` does not open the file for I/O.
    #[allow(unsafe_code, reason = "O_PATH open of a Landlock grant root")]
    let path_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if path_fd < 0 {
        let message = format!(
            "cannot open rule path: {}: {}",
            path.to_string_lossy(),
            std::io::Error::last_os_error()
        );
        return Err(fail(&message));
    }
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `path_fd` is open and `stat` is a valid out-buffer for `fstat`.
    #[allow(
        unsafe_code,
        reason = "fstat decides which Landlock bits a non-directory may carry"
    )]
    let stat_ok = unsafe { libc::fstat(path_fd, stat.as_mut_ptr()) };
    if stat_ok == 0 {
        // SAFETY: `fstat` returned 0, so the buffer is initialized.
        #[allow(unsafe_code, reason = "read the mode fstat just wrote")]
        let mode = unsafe { stat.assume_init().st_mode };
        if (mode & libc::S_IFMT) != libc::S_IFDIR {
            access &= FILE_BITS;
        }
    }
    let attr = PathBeneathAttr {
        allowed_access: access,
        parent_fd: path_fd,
    };
    // SAFETY: `attr` matches the packed Landlock path-beneath layout and `path_fd` is open.
    #[allow(unsafe_code, reason = "Landlock add_rule is a raw syscall")]
    let added = unsafe {
        libc::syscall(
            SYS_ADD_RULE,
            ruleset_fd,
            RULE_PATH_BENEATH,
            std::ptr::from_ref(&attr),
            0u32,
        )
    };
    // SAFETY: the path fd is ours and the rule has either been copied or rejected.
    #[allow(unsafe_code, reason = "close the grant fd after add_rule")]
    unsafe {
        libc::close(path_fd);
    }
    if added != 0 {
        return Err(fail_errno("landlock ruleset error"));
    }
    Ok(())
}

fn exec_command(command: &[OsString]) -> i32 {
    let Some(program) = command.first() else {
        return fail("exec failed: missing program");
    };
    let mut child = std::process::Command::new(program);
    child.args(&command[1..]);
    // `exec` replaces this process and does not run destructors, matching the upstream `execvp`.
    let error = std::os::unix::process::CommandExt::exec(&mut child);
    fail(&format!("exec failed: {error}"))
}

fn fs_mask(abi: i64) -> u64 {
    let mut mask = ABI1_MASK;
    if abi >= 2 {
        mask |= FS_REFER;
    }
    if abi >= 3 {
        mask |= FS_TRUNCATE;
    }
    if abi >= 5 {
        mask |= FS_IOCTL_DEV;
    }
    mask
}

fn fail(message: &str) -> i32 {
    let _ = writeln!(std::io::stderr(), "landlock-run: {message}");
    LAUNCHER_FAILURE_EXIT
}

fn fail_usage(message: &str) -> i32 {
    fail(&format!("usage error: {message}"))
}

fn fail_errno(prefix: &str) -> i32 {
    fail(&format!("{prefix}: {}", std::io::Error::last_os_error()))
}
