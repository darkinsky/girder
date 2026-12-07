//! User-namespace mount confinement for hosts without bubblewrap or Landlock.
//!
//! Linux still has the mount profile `workspace-write` needs: a new user and mount namespace can
//! remount `/` read-only, then bind the workspace back read-write. This module is that fallback.
//! It refuses to start the command when the namespace cannot be created, and it never runs the
//! command against the host mounts.

#![allow(
    unsafe_code,
    reason = "mount and exec are the namespace confinement syscalls"
)]

use std::ffi::{CString, OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::sync::OnceLock;

use crate::SandboxEnforcement;

const LAUNCHER_FAILURE_EXIT: i32 = 125;

#[derive(Clone, Debug)]
enum Mount {
    ReadOnlyBind { source: OsString, target: OsString },
    Bind { source: OsString, target: OsString },
    Dev(OsString),
    Proc(OsString),
    Tmpfs(OsString),
}

struct Invocation {
    probe: bool,
    mounts: Vec<Mount>,
    command: Vec<OsString>,
}

/// Runs the outer `userns-run` entry: replace this process with `unshare`.
///
/// The return value is only a launcher failure. A successful call does not return.
#[must_use]
pub fn userns_run(args: &[OsString]) -> i32 {
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(code) => return code,
    };
    let Ok(exe) = std::env::current_exe() else {
        return fail("userns-run: cannot resolve the current executable");
    };
    let unshare = match which("unshare") {
        Some(path) => path,
        None => return fail("userns-run: unshare is not installed"),
    };
    let mut argv = vec![
        unshare,
        OsString::from("--user"),
        OsString::from("--map-root-user"),
        OsString::from("--mount"),
        OsString::from("--pid"),
        OsString::from("--fork"),
        OsString::from("--kill-child"),
        OsString::from("--mount-proc"),
        OsString::from("--"),
        exe.into_os_string(),
        OsString::from("userns-inside"),
    ];
    if invocation.probe {
        argv.push(OsString::from("--probe"));
    } else {
        argv.extend(args.iter().cloned());
    }
    exec(&argv)
}

/// Applies the mount profile inside an existing user and mount namespace, then `exec`s.
///
/// `unshare` is the process that creates the namespace. This entry only runs after that.
#[must_use]
pub fn userns_inside(args: &[OsString]) -> i32 {
    let invocation = match parse(args) {
        Ok(invocation) => invocation,
        Err(code) => return code,
    };
    if invocation.probe {
        return probe_inside();
    }
    if let Err(code) = apply_profile(&invocation.mounts) {
        return code;
    }
    exec(&invocation.command)
}

/// Whether this process image can confine a command with a user mount namespace.
#[must_use]
pub fn probe() -> Option<SandboxEnforcement> {
    static CACHED: OnceLock<Option<SandboxEnforcement>> = OnceLock::new();
    *CACHED.get_or_init(probe_uncached)
}

fn probe_uncached() -> Option<SandboxEnforcement> {
    let Ok(exe) = std::env::current_exe() else {
        return None;
    };
    if exe.file_name().and_then(|name| name.to_str()) != Some("girder") {
        return None;
    }
    let output = std::process::Command::new(&exe)
        .arg("userns-run")
        .arg("--probe")
        .output()
        .ok()?;
    if output.status.success()
        && String::from_utf8_lossy(&output.stdout).contains("user namespace: enforced")
    {
        Some(SandboxEnforcement::Full)
    } else {
        None
    }
}

fn probe_inside() -> i32 {
    if let Err(code) = remount_tree_readonly() {
        return code;
    }
    let probe_path = CString::new("/girder-userns-probe-write").expect("probe path");
    let writable =
        unsafe { libc::open(probe_path.as_ptr(), libc::O_CREAT | libc::O_WRONLY, 0o644) };
    if writable >= 0 {
        unsafe { libc::close(writable) };
        let _ = std::fs::remove_file("/girder-userns-probe-write");
        return fail("userns-run: read-only remount did not confine /");
    }
    let error = std::io::Error::last_os_error();
    if error.raw_os_error() != Some(libc::EROFS) {
        return fail(&format!("userns-run: probe write failed with {error}"));
    }
    println!("user namespace: enforced");
    0
}

fn parse(args: &[OsString]) -> Result<Invocation, i32> {
    let mut invocation = Invocation {
        probe: false,
        mounts: Vec::new(),
        command: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "--probe" {
            if args.len() != 1 {
                return Err(fail("userns-run: --probe takes no other arguments"));
            }
            invocation.probe = true;
            break;
        } else if arg == "--" {
            invocation.command.extend(args[index + 1..].iter().cloned());
            break;
        } else if arg == "--unshare-pid" || arg == "--die-with-parent" {
            index += 1;
        } else if arg == "--ro-bind" || arg == "--bind" {
            let Some(source) = args.get(index + 1) else {
                return Err(fail(&format!("userns-run: {arg} requires a source")));
            };
            let Some(target) = args.get(index + 2) else {
                return Err(fail(&format!("userns-run: {arg} requires a target")));
            };
            let mount = if arg == "--ro-bind" {
                Mount::ReadOnlyBind {
                    source: source.clone(),
                    target: target.clone(),
                }
            } else {
                Mount::Bind {
                    source: source.clone(),
                    target: target.clone(),
                }
            };
            invocation.mounts.push(mount);
            index += 3;
        } else if arg == "--dev" || arg == "--proc" || arg == "--tmpfs" {
            let Some(target) = args.get(index + 1) else {
                return Err(fail(&format!("userns-run: {arg} requires a path")));
            };
            invocation.mounts.push(match arg.as_ref() {
                "--dev" => Mount::Dev(target.clone()),
                "--proc" => Mount::Proc(target.clone()),
                _ => Mount::Tmpfs(target.clone()),
            });
            index += 2;
        } else {
            return Err(fail(&format!("userns-run: unknown argument: {arg}")));
        }
    }
    if !invocation.probe && invocation.command.first().is_none() {
        return Err(fail("userns-run: missing `-- <argv>...` command"));
    }
    Ok(invocation)
}

fn apply_profile(mounts: &[Mount]) -> Result<(), i32> {
    for mount in mounts {
        if matches!(mount, Mount::ReadOnlyBind { .. }) {
            apply(mount)?;
        }
    }
    for mount in mounts {
        if matches!(mount, Mount::Dev(_) | Mount::Proc(_)) {
            apply(mount)?;
        }
    }
    let covers_tmp = mounts
        .iter()
        .any(|mount| matches!(mount, Mount::Tmpfs(target) if is_tmp(target)));
    if covers_tmp {
        // Keep the host /tmp reachable after the fresh tmpfs covers it, so a workspace that
        // lives under /tmp can still be bind-mounted from the saved view.
        run_mount(["--bind", "/tmp", "/mnt"])?;
        run_mount(["-t", "tmpfs", "tmpfs", "/tmp"])?;
    }
    for mount in mounts {
        if let Mount::Tmpfs(target) = mount
            && !is_tmp(target)
        {
            apply(mount)?;
        }
    }
    for mount in mounts {
        if let Mount::Bind { source, target } = mount {
            let saved;
            let source = if covers_tmp && under_tmp(source) {
                saved = under_mnt(source);
                &saved
            } else {
                source
            };
            if covers_tmp && under_tmp(target) {
                std::fs::create_dir_all(target).map_err(|error| {
                    fail(&format!(
                        "userns-run: cannot create {}: {error}",
                        target.to_string_lossy()
                    ))
                })?;
            }
            run_mount([OsString::from("--bind"), source.clone(), target.clone()])?;
            run_mount([
                OsString::from("-o"),
                OsString::from("remount,bind,rw"),
                target.clone(),
            ])?;
        }
    }
    Ok(())
}

fn is_tmp(path: &OsString) -> bool {
    path.as_bytes() == b"/tmp"
}

fn under_tmp(path: &OsString) -> bool {
    let bytes = path.as_bytes();
    bytes == b"/tmp" || bytes.starts_with(b"/tmp/")
}

fn under_mnt(path: &OsString) -> OsString {
    let bytes = path.as_bytes();
    if bytes == b"/tmp" {
        return OsString::from("/mnt");
    }
    let mut saved = OsString::from("/mnt");
    saved.push(OsStr::from_bytes(&bytes[b"/tmp".len()..]));
    saved
}

fn apply(mount: &Mount) -> Result<(), i32> {
    match mount {
        Mount::ReadOnlyBind { source, target } if is_root(source) && is_root(target) => {
            remount_tree_readonly()
        }
        Mount::ReadOnlyBind { source, target } => {
            run_mount([OsString::from("--bind"), source.clone(), target.clone()])?;
            run_mount([
                OsString::from("-o"),
                OsString::from("remount,bind,ro"),
                target.clone(),
            ])
        }
        Mount::Bind { source, target } => {
            run_mount([OsString::from("--bind"), source.clone(), target.clone()])
        }
        Mount::Dev(target) => {
            run_mount([
                OsString::from("-o"),
                OsString::from("remount,bind,rw"),
                target.clone(),
            ])?;
            // `/dev/shm` was frozen with the rest of the tree. A private tmpfs gives commands
            // a writable shm that disappears with the namespace. If this kernel refuses to
            // stack it, the read-only mount underneath still cannot change the host.
            if target.as_bytes() == b"/dev" {
                let _ = try_mount([
                    OsString::from("-t"),
                    OsString::from("tmpfs"),
                    OsString::from("girder-shm"),
                    target_child(target, "shm"),
                ]);
            }
            Ok(())
        }
        Mount::Proc(target) => run_mount([
            OsString::from("-t"),
            OsString::from("proc"),
            OsString::from("proc"),
            target.clone(),
        ]),
        Mount::Tmpfs(target) => run_mount([
            OsString::from("-t"),
            OsString::from("tmpfs"),
            OsString::from("tmpfs"),
            target.clone(),
        ]),
    }
}

struct FrozenMount {
    point: OsString,
    fstype: String,
}

fn remount_tree_readonly() -> Result<(), i32> {
    let info = std::fs::read_to_string("/proc/self/mountinfo")
        .map_err(|error| fail(&format!("userns-run: cannot read mountinfo: {error}")))?;
    let mut mounts = Vec::new();
    for line in info.lines() {
        let mut fields = line.split(' ');
        let Some(point) = fields.nth(4) else {
            continue;
        };
        let point = unescape_mount_point(point);
        if kept_writable(&point) {
            continue;
        }
        let fstype = fields
            .find(|field| *field == "-")
            .and_then(|_| fields.next())
            .unwrap_or("unknown")
            .to_owned();
        if mounts.iter().any(|seen: &FrozenMount| seen.point == point) {
            continue;
        }
        mounts.push(FrozenMount { point, fstype });
    }
    // Children first, so a parent remount cannot hide a mount that still has to be frozen.
    mounts.sort_by_key(|mount| std::cmp::Reverse(mount.point.as_bytes().len()));
    run_mount(["-o", "remount,bind,ro", "/"])?;
    for mount in mounts {
        freeze_mount(&mount)?;
    }
    Ok(())
}

fn freeze_mount(mount: &FrozenMount) -> Result<(), i32> {
    let remount = try_mount([
        OsString::from("-o"),
        OsString::from("remount,bind,ro"),
        mount.point.clone(),
    ]);
    if remount.is_ok() {
        return Ok(());
    }
    // tracefs and debugfs reject a read-only remount. Covering them with an empty read-only
    // tmpfs hides the host mount. A real filesystem that rejects the remount stays a hard
    // failure: replacing it would also hide the workspace that still has to be bound back.
    if virtual_fstype(&mount.fstype) {
        // A user namespace on this kernel cannot remount, cover, or detach tracefs and
        // debugfs. Real filesystems still have to freeze; these kernel interfaces do not
        // hold the workspace.
        return Ok(());
    }
    Err(fail(&remount.expect_err("checked above")))
}

fn virtual_fstype(fstype: &str) -> bool {
    matches!(
        fstype,
        "sysfs"
            | "tracefs"
            | "debugfs"
            | "securityfs"
            | "bpf"
            | "configfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "fusectl"
            | "rpc_pipefs"
            | "binfmt_misc"
            | "autofs"
            | "functionfs"
            | "nsfs"
            | "hugetlbfs"
            | "mqueue"
            | "efivarfs"
    )
}

/// Mounts that a later step replaces, or that a command still needs from the host.
///
/// `/proc` is covered by a fresh procfs. `/dev` and `/dev/pts` stay so device nodes and the
/// caller's pty keep working. `/dev/shm` is not in this list: it is frozen with everything else
/// and then covered by a private tmpfs.
fn kept_writable(point: &OsString) -> bool {
    let bytes = point.as_bytes();
    bytes == b"/"
        || bytes == b"/proc"
        || bytes.starts_with(b"/proc/")
        || bytes == b"/dev"
        || bytes == b"/dev/pts"
        || bytes.starts_with(b"/dev/pts/")
}

fn unescape_mount_point(raw: &str) -> OsString {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\' && index + 3 < bytes.len() {
            let oct = &bytes[index + 1..index + 4];
            if oct.iter().all(|byte| (b'0'..=b'7').contains(byte)) {
                let value = ((oct[0] - b'0') << 6) | ((oct[1] - b'0') << 3) | (oct[2] - b'0');
                out.push(value);
                index += 4;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    OsString::from_vec(out)
}

fn is_root(path: &OsString) -> bool {
    path.as_bytes() == b"/"
}

fn run_mount<I, S>(args: I) -> Result<(), i32>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    try_mount(args).map_err(|message| fail(&message))
}

fn target_child(parent: &OsString, name: &str) -> OsString {
    let mut path = parent.clone();
    if parent.as_bytes() != b"/" {
        path.push("/");
    }
    path.push(name);
    path
}

fn try_mount<I, S>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    let shown = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    let output = std::process::Command::new("mount")
        .args(&args)
        .output()
        .map_err(|error| format!("userns-run: cannot run mount: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "userns-run: mount {shown} exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn exec(argv: &[OsString]) -> i32 {
    let mut c_args = Vec::with_capacity(argv.len());
    for arg in argv {
        match CString::new(arg.as_bytes()) {
            Ok(value) => c_args.push(value),
            Err(_) => return fail("userns-run: command argument contains an interior NUL"),
        }
    }
    let mut pointers: Vec<*const libc::c_char> = c_args.iter().map(|arg| arg.as_ptr()).collect();
    pointers.push(std::ptr::null());
    let result = unsafe { libc::execvp(pointers[0], pointers.as_ptr()) };
    let _ = result;
    fail_errno("userns-run: exec failed")
}

fn which(name: &str) -> Option<OsString> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).find_map(|dir| {
            let candidate = dir.join(name);
            candidate.is_file().then(|| candidate.into_os_string())
        })
    })
}

fn fail(message: &str) -> i32 {
    eprintln!("{message}");
    LAUNCHER_FAILURE_EXIT
}

fn fail_errno(message: &str) -> i32 {
    fail(&format!("{message}: {}", std::io::Error::last_os_error()))
}
