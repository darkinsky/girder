//! The Landlock launcher's usage failures, which exit 125 before any ruleset is installed.

use std::ffi::OsString;

#[test]
fn usage_errors_exit_125_without_running_a_command() {
    let code = |args: &[&str]| {
        let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
        girder_core::sandbox::landlock::landlock_run(&owned)
    };
    assert_eq!(code(&[]), 125);
    assert_eq!(code(&["--probe", "--ro", "/"]), 125);
    assert_eq!(code(&["--unknown"]), 125);
    assert_eq!(code(&["--ro"]), 125);
}

#[test]
fn a_kernel_without_landlock_refuses_the_probe() {
    if girder_core::landlock_abi().is_some() {
        return;
    }
    let code = girder_core::sandbox::landlock::landlock_run(&[OsString::from("--probe")]);
    assert_eq!(code, 125);
    assert!(girder_core::sandbox::landlock::probe().is_none());
}

#[test]
fn host_diagnostic_names_the_platform_backend() {
    let line = girder_core::sandbox_host_line();
    match std::env::consts::OS {
        "linux" if girder_core::bwrap_usable() => {
            assert!(line.contains("enforced with bubblewrap"))
        }
        "linux" if girder_core::landlock_abi().is_none() => {
            assert!(line.contains("this kernel has no Landlock"), "{line}");
        }
        "linux" => assert!(line.to_ascii_lowercase().contains("landlock"), "{line}"),
        "macos" => assert!(line.contains("sandbox-exec"), "{line}"),
        "windows" => assert!(line.contains("Windows ACL"), "{line}"),
        _ => assert!(line.contains("no runner"), "{line}"),
    }
}
