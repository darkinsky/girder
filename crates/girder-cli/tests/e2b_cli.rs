//! CLI selection for the E2B execution world. No real account or network.

use std::path::PathBuf;
use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_girder");

fn scratch() -> PathBuf {
    let dir = PathBuf::from("/data/workspace/github/girder/target")
        .join(format!("girder-e2b-cli-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[test]
fn selected_e2b_without_key_refuses_startup() {
    let sessions = scratch();
    let output = Command::new(BIN)
        .arg("--e2b")
        .arg("hello")
        .env_remove("E2B_API_KEY")
        .env_remove("GIRDER_E2B")
        .env("GIRDER_SESSIONS", &sessions)
        .output()
        .expect("spawn girder");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success(),
        "selected E2B with no key must refuse startup: {text}"
    );
    assert!(
        text.contains("dsh-e2b: configure apiKey or set E2B_API_KEY"),
        "{text}"
    );
}

#[test]
fn selected_profile_without_key_refuses_startup() {
    let output = Command::new(BIN)
        .args(["--profile", "acp", "--e2b"])
        .env_remove("E2B_API_KEY")
        .env_remove("GIRDER_E2B")
        .output()
        .expect("spawn girder");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("dsh-e2b: configure apiKey or set E2B_API_KEY"),
        "{text}"
    );
}

#[test]
fn serve_acp_sdk_e2b_after_subcommand_refuse_missing_key() {
    for args in [
        ["serve", "--e2b"].as_slice(),
        ["acp", "--e2b"].as_slice(),
        ["sdk", "--e2b"].as_slice(),
    ] {
        let output = Command::new(BIN)
            .args(args)
            .env_remove("E2B_API_KEY")
            .env_remove("GIRDER_E2B")
            .output()
            .expect("spawn girder");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !output.status.success(),
            "{args:?} --e2b with no key must refuse startup: {text}"
        );
        assert!(
            text.contains("dsh-e2b: configure apiKey or set E2B_API_KEY"),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn acp_and_sdk_dispose_installed_sandbox() {
    for command in ["acp", "sdk"] {
        let mock = girder_core::e2b::mock::MockE2B::start();
        let sessions = scratch();
        let mut child = Command::new(BIN)
            .args([command, "--e2b"])
            .env("E2B_API_KEY", "test-key")
            .env("E2B_API_URL", &mock.url)
            .env_remove("GIRDER_E2B")
            .env("GIRDER_SESSIONS", &sessions)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn");
        let started = std::time::Instant::now();
        let status = loop {
            if let Some(status) = child.try_wait().expect("wait") {
                break status;
            }
            if started.elapsed() > std::time::Duration::from_secs(12) {
                let _ = child.kill();
                panic!("{command} --e2b did not exit after stdin EOF");
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        let _ = status;
        assert!(
            mock.live_ids().is_empty(),
            "{command} --e2b must dispose the sandbox on exit; live={:?}",
            mock.live_ids()
        );
        assert!(
            !mock.live_ids().iter().any(|id| !mock.was_deleted(id)),
            "{command} dispose must delete created sandboxes"
        );
    }
}

#[test]
fn present_key_alone_does_not_select_e2b() {
    let sessions = scratch();
    let output = Command::new(BIN)
        .arg("hello")
        .env("E2B_API_KEY", "present-but-not-selected")
        .env_remove("GIRDER_E2B")
        .env("GIRDER_SESSIONS", &sessions)
        .output()
        .expect("spawn girder");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !text.contains("dsh-e2b:"),
        "a present key must not move the host onto E2B: {text}"
    );
}
