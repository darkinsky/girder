//! The user-namespace sandbox has to confine a real command on this host.

use std::path::{Path, PathBuf};
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_girder");

#[test]
fn the_probe_reports_enforcement() {
    let output = Command::new(BIN)
        .args(["userns-run", "--probe"])
        .output()
        .expect("probe");
    assert!(
        output.status.success(),
        "probe failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("user namespace: enforced"),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let host = std::fs::read_to_string("/proc/self/mountinfo").expect("host mountinfo");
    assert!(
        host.contains(" /sys/kernel/debug/tracing "),
        "detaching a virtual mount in the sandbox must leave the host mount in place"
    );
}

#[test]
fn workspace_write_allows_the_workspace_and_refuses_the_rest() {
    let root = std::env::temp_dir().join(format!(
        "girder-userns-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.subsec_nanos())
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    // The scratch directory lives on a child mount on this host (`/data`), so a root-only
    // remount would still leave this file writable.
    let outside = scratch().join(format!("girder-userns-outside-{}", std::process::id()));
    std::fs::write(&outside, "secret").expect("outside");
    let marker = format!("girder-userns-marker-{}", std::process::id());
    let shm = PathBuf::from(format!("/dev/shm/{marker}"));
    let _ = std::fs::remove_file(&shm);
    let script = format!(
        "echo changed > {outside:?} ; echo outside:$? > {result:?} ; echo ok > {inside:?} ; echo inside:$? >> {result:?} ; echo tmp > /tmp/{marker} ; echo tmp:$? >> {result:?} ; echo shm > /dev/shm/{marker} ; echo shm:$? >> {result:?}",
        outside = outside,
        result = workspace.join("result.txt"),
        inside = workspace.join("inside.txt"),
    );
    let result = run_profile(&workspace, &script);
    assert!(
        result.contains("outside:1"),
        "a write outside the workspace must fail: {result}"
    );
    assert!(
        result.contains("inside:0"),
        "a write inside the workspace must succeed: {result}"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("inside.txt")).expect("inside"),
        "ok\n"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).expect("outside"),
        "secret"
    );
    std::fs::write(&outside, "secret-after").expect("host mount must stay writable");
    assert!(
        result.contains("tmp:0"),
        "workspace-write must provide a private /tmp: {result}"
    );
    assert!(
        !std::path::Path::new(&format!("/tmp/{marker}")).exists(),
        "the private /tmp must not leak onto the host"
    );
    assert!(
        result.contains("shm:0") || result.contains("shm:1"),
        "the /dev/shm probe must run: {result}"
    );
    assert!(!shm.exists(), "a /dev/shm write must not land on the host");
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_file(&outside);
    let _ = std::fs::remove_file(&shm);
}

#[test]
fn a_workspace_on_a_child_mount_stays_writable() {
    let root = scratch().join(format!("girder-userns-child-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("ws");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let outside = root.join("outside.txt");
    std::fs::write(&outside, "secret").expect("outside");
    let script = format!(
        "echo changed > {outside:?} ; echo outside:$? > {result:?} ; echo ok > {inside:?} ; echo inside:$? >> {result:?}",
        outside = outside,
        result = workspace.join("result.txt"),
        inside = workspace.join("inside.txt"),
    );
    let result = run_profile(&workspace, &script);
    assert!(
        result.contains("outside:1"),
        "a sibling on the same child mount must stay read-only: {result}"
    );
    assert!(
        result.contains("inside:0"),
        "the workspace bind must be writable after its parent mount was frozen: {result}"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).expect("outside"),
        "secret"
    );
    std::fs::write(&outside, "secret-after").expect("host mount must stay writable");
    assert_eq!(
        std::fs::read_to_string(workspace.join("inside.txt")).expect("inside"),
        "ok\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn scratch() -> PathBuf {
    if let Some(dir) = std::env::var_os("CARGO_TARGET_TMPDIR") {
        let path = PathBuf::from(dir);
        std::fs::create_dir_all(&path).expect("scratch");
        return path;
    }
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        let path = PathBuf::from(dir).join("userns-scratch");
        std::fs::create_dir_all(&path).expect("scratch");
        return path;
    }
    let info = std::fs::read_to_string("/proc/self/mountinfo").expect("mountinfo");
    for line in info.lines() {
        let mut fields = line.split(' ');
        let Some(point) = fields.nth(4) else {
            continue;
        };
        if point == "/"
            || point.starts_with("/proc")
            || point.starts_with("/sys")
            || point.starts_with("/dev")
            || point.starts_with("/run")
            || point == "/tmp"
            || point.starts_with("/tmp/")
        {
            continue;
        }
        let candidate = Path::new(point).join(format!(".girder-userns-{}", std::process::id()));
        if std::fs::create_dir_all(&candidate).is_ok() {
            return candidate;
        }
    }
    panic!("need a writable directory on a mount other than / and /tmp");
}

fn run_profile(workspace: &Path, script: &str) -> String {
    let workspace_arg = workspace.to_string_lossy().into_owned();
    let output = Command::new(BIN)
        .args([
            "userns-run",
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--bind",
            &workspace_arg,
            &workspace_arg,
            "--",
            "/bin/sh",
            "-c",
            script,
        ])
        .output()
        .expect("spawn sandbox");
    std::fs::read_to_string(workspace.join("result.txt")).unwrap_or_else(|_| {
        panic!(
            "sandbox produced no result: status {:?} stderr {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
    })
}
