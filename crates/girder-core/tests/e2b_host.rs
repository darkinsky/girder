//! E2B Host contracts against a local control-plane + envd mock. No real account.

use girder_core::Session;
use girder_core::e2b::fs::EditRequest;
use girder_core::e2b::mock::MockE2B;
use girder_core::e2b::pty::PtySpawn;
use girder_core::e2b::subprocess::SpawnSpec;
use girder_core::e2b::{Config, E2BError, Runtime, mount_selected, try_mount};
use girder_core::fs::FileSystem;
use tokio_util::sync::CancellationToken;

fn world_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn config_for(mock: &MockE2B) -> Config {
    Config {
        api_key: Some("test-key".to_owned()),
        api_url: Some(mock.url.clone()),
        cwd: "/home/user/workspace".to_owned(),
        timeout_ms: 5_000.0,
        ..Config::default()
    }
}

#[test]
fn selection_off_ignores_present_key() {
    let mounted = try_mount(Config {
        api_key: Some("present".to_owned()),
        ..Config::default()
    })
    .expect("ok");
    assert!(mounted.is_none());
    assert!(girder_core::e2b::selected_from_env(true));
    if std::env::var_os("GIRDER_E2B").is_none() {
        assert!(!girder_core::e2b::selected_from_env(false));
    }
}

#[test]
fn selected_empty_key_fails_with_exact_text() {
    let error = mount_selected(Config {
        api_key: Some(String::new()),
        ..Config::default()
    })
    .expect_err("blank configured key");
    assert_eq!(
        error.to_string(),
        "dsh-e2b: configure apiKey or set E2B_API_KEY"
    );
}

#[test]
fn relative_cwd_and_bad_timeout_fail() {
    let cwd = Runtime::new(Config {
        api_key: Some("k".to_owned()),
        cwd: "relative".to_owned(),
        ..Config::default()
    })
    .expect_err("relative cwd");
    assert!(cwd.to_string().contains("absolute Linux path"));
    let timeout = Runtime::new(Config {
        api_key: Some("k".to_owned()),
        timeout_ms: 0.0,
        ..Config::default()
    })
    .expect_err("timeout");
    assert_eq!(
        timeout.to_string(),
        "dsh-e2b: timeoutMs must be a positive finite number"
    );
}

#[tokio::test]
async fn runtime_root_file_rejected_and_setup_rolls_back() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    mock.reject_runtime_root_file();
    let runtime = Runtime::new(config_for(&mock)).expect("runtime");
    let error = runtime.get_sandbox().await.expect_err("file root");
    assert!(
        error
            .to_string()
            .contains("runtime root must be a real directory"),
        "{error}"
    );
    assert!(
        mock.live_ids().is_empty(),
        "setup failure must kill the sandbox"
    );
}

#[tokio::test]
async fn runtime_root_symlink_rejected_and_setup_rolls_back() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    mock.reject_runtime_root_symlink();
    let runtime = Runtime::new(config_for(&mock)).expect("runtime");
    let error = runtime.get_sandbox().await.expect_err("symlink root");
    assert!(
        error
            .to_string()
            .contains("runtime root must be a real directory"),
        "{error}"
    );
    assert!(mock.live_ids().is_empty());
}

#[tokio::test]
async fn create_sends_secure_and_kill_lifecycle() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let runtime = Runtime::new(config_for(&mock)).expect("runtime");
    let info = runtime.get_sandbox().await.expect("sandbox");
    let created = mock.last_create().expect("create body");
    assert_eq!(created["secure"], true);
    assert_eq!(created["lifecycle"]["onTimeout"], "kill");
    assert_eq!(runtime.cwd(), "/home/user/workspace");
    runtime.dispose().await.expect("dispose");
    assert!(mock.was_deleted(&info.sandbox_id));
    let disposed = runtime.get_sandbox().await.expect_err("disposed");
    assert_eq!(disposed, E2BError::Disposed);
}

#[tokio::test]
async fn filesystem_atomic_write_edit_and_errors() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let fs = &mount.fs;
    fs.write_text("/home/user/workspace/note.txt", "hello\n")
        .await
        .expect("write");
    let text = fs
        .read_text_path("/home/user/workspace/note.txt")
        .await
        .expect("read");
    assert_eq!(text, "hello\n");
    let version = fs
        .version_of("/home/user/workspace/note.txt")
        .await
        .expect("version")
        .expect("present");
    fs.edit_text(
        "/home/user/workspace/note.txt",
        &EditRequest {
            old_string: "hello".to_owned(),
            new_string: "world".to_owned(),
            replace_all: false,
        },
        Some(&version),
    )
    .await
    .expect("edit");
    let edited = fs
        .read_text_path("/home/user/workspace/note.txt")
        .await
        .expect("read edited");
    assert_eq!(edited, "world\n");
    let stale = fs
        .edit_text(
            "/home/user/workspace/note.txt",
            &EditRequest {
                old_string: "world".to_owned(),
                new_string: "again".to_owned(),
                replace_all: false,
            },
            Some(&version),
        )
        .await
        .expect_err("stale");
    assert!(stale.to_string().contains("changed since it was read"));

    fs.write_text("/home/user/workspace/crlf.txt", "a\r\nb\r\n")
        .await
        .expect("crlf write");
    fs.edit_text(
        "/home/user/workspace/crlf.txt",
        &EditRequest {
            old_string: "a".to_owned(),
            new_string: "z".to_owned(),
            replace_all: false,
        },
        None,
    )
    .await
    .expect("crlf edit");
    let crlf = fs
        .read_bytes_limited(
            &fs.resolve_target("/home/user/workspace/crlf.txt", None)
                .await
                .expect("resolve crlf"),
            64,
            None,
        )
        .await
        .expect("crlf bytes");
    assert_eq!(crlf, b"z\r\nb\r\n");

    let missing = fs
        .read_text_path("/home/user/workspace/nope.txt")
        .await
        .expect_err("missing");
    assert!(
        missing.to_string().to_lowercase().contains("not found")
            || missing.to_string().contains("Missing")
            || missing.to_string().contains("does not exist"),
        "{missing}"
    );

    fs.write_bytes("/home/user/workspace/bin.dat", &[0, 1, 2, 3])
        .await
        .expect("bin");
    let binary = fs
        .read_text_path("/home/user/workspace/bin.dat")
        .await
        .expect_err("binary");
    assert!(
        binary.to_string().contains("binary")
            || binary.to_string().contains("UTF-8")
            || binary.to_string().contains("NotText"),
        "{binary}"
    );

    let target = fs
        .resolve_target("/home/user/workspace/note.txt", None)
        .await
        .expect("resolve");
    let too_large = fs
        .read_bytes_limited(&target, 1, None)
        .await
        .expect_err("too large");
    assert!(matches!(too_large, girder_core::FsError::TooLarge { .. }));

    let listed = fs.list_dir("/home/user/workspace").await.expect("list");
    let mut sorted = listed.clone();
    sorted.sort();
    assert_eq!(listed, sorted);

    let streamed = fs.stream_text(&target, None).await.expect("stream");
    assert_eq!(streamed.concat(), "world\n");
    let window = fs
        .read_byte_range(&target, 1, 3, None)
        .await
        .expect("range");
    assert_eq!(window, b"orl");

    let cancel = CancellationToken::new();
    cancel.cancel();
    let aborted = FileSystem::read_text(fs, &target, cancel)
        .await
        .expect_err("abort");
    assert!(matches!(aborted, girder_core::FsError::Cancelled));

    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn subprocess_spawn_resolve_scrub_and_terminate() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let bash = mount
        .subprocess
        .resolve_executable("/bin/bash", None)
        .await
        .expect("abs");
    assert_eq!(bash, "/bin/bash");
    let relative = mount
        .subprocess
        .resolve_executable("bin/bash", None)
        .await
        .expect_err("relative");
    assert!(relative.to_string().contains("relative path"));
    let resolved = mount
        .subprocess
        .resolve_executable("bash", None)
        .await
        .expect("path");
    assert!(resolved.starts_with('/'), "{resolved}");

    let stdin_handle = mount
        .subprocess
        .spawn(SpawnSpec {
            argv: vec!["/bin/cat".to_owned()],
            stdin: Some(b"stdin-bytes".to_vec()),
            cwd: Some("/home/user/workspace".to_owned()),
            grace_ms: 500,
            ..SpawnSpec::default()
        })
        .await
        .expect("stdin spawn");
    let stdin_code = stdin_handle.wait().await.expect("stdin wait");
    let stdin_out = String::from_utf8_lossy(&stdin_handle.stdout().await).into_owned();
    let _stdin_err = String::from_utf8_lossy(&stdin_handle.stderr().await).into_owned();
    assert_eq!(stdin_code, Some(0));
    assert!(stdin_out.contains("stdin-bytes"), "{stdin_out}");

    let handle = mount
        .subprocess
        .spawn(SpawnSpec {
            argv: vec![
                "/bin/bash".to_owned(),
                "-c".to_owned(),
                "printf 'KEY=<%s> DSH=<%s> KEEP=<%s>\\n' \"$E2B_API_KEY\" \"$DSH_STALE\" \"$KEEP\""
                    .to_owned(),
            ],
            env: vec![("KEEP".to_owned(), Some("visible".to_owned()))],
            cwd: Some("/home/user/workspace".to_owned()),
            grace_ms: 500,
            ..SpawnSpec::default()
        })
        .await
        .expect("spawn");
    let code = handle.wait().await.expect("wait");
    assert_eq!(code, Some(0));
    let stdout = String::from_utf8_lossy(&handle.stdout().await).into_owned();
    assert!(stdout.contains("KEEP=<visible>"), "{stdout}");
    assert!(!stdout.contains("test-key"), "{stdout}");

    let sleeper = mount
        .subprocess
        .spawn(SpawnSpec {
            argv: vec![
                "/bin/bash".to_owned(),
                "-c".to_owned(),
                "sleep 30".to_owned(),
            ],
            cwd: Some("/home/user/workspace".to_owned()),
            grace_ms: 300,
            ..SpawnSpec::default()
        })
        .await
        .expect("sleep");
    sleeper.terminate().await.expect("terminate");

    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn pty_input_signal_and_cleanup() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let pty = mount
        .subprocess
        .spawn_terminal(PtySpawn {
            argv: vec![
                "/bin/bash".to_owned(),
                "--noprofile".to_owned(),
                "--norc".to_owned(),
            ],
            cwd: Some("/home/user/workspace".to_owned()),
            ..PtySpawn::default()
        })
        .await
        .expect("pty");
    pty.send_input(b"printf 'PTY-OK\\n'\n")
        .await
        .expect("input");
    let mut data = String::new();
    for _ in 0..40 {
        data.push_str(&String::from_utf8_lossy(&pty.data().await));
        if data.contains("PTY-OK") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(data.contains("PTY-OK"), "{data}");
    let foreground = pty.inspect_foreground().await.expect("inspect");
    assert!(foreground.is_some());
    let _ = pty.signal_foreground("INT").await;
    pty.terminate().await.expect("cleanup");
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn connect_failure_is_surfaced() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    mock.fail_next_connect();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let pty = mount
        .subprocess
        .spawn_terminal(PtySpawn {
            argv: vec![
                "/bin/bash".to_owned(),
                "--noprofile".to_owned(),
                "--norc".to_owned(),
            ],
            cwd: Some("/home/user/workspace".to_owned()),
            ..PtySpawn::default()
        })
        .await;
    match pty {
        Err(error) => assert!(
            error.to_string().contains("Connect") || error.to_string().contains("boundary"),
            "{error}"
        ),
        Ok(pty) => {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let error = pty.stream_error().await;
            assert!(
                error
                    .as_deref()
                    .is_some_and(|text| text.contains("Connect") || text.contains("failed")),
                "{error:?}"
            );
            let _ = pty.terminate().await;
        }
    }
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn shared_registration_routes_tools_to_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let tools = girder_core::ToolRegistry::new();
    tools.register(girder_core::read_tool(std::path::PathBuf::from(
        "/data/workspace/github/girder/target",
    )));
    tools.register(girder_core::write_tool(std::path::PathBuf::from(
        "/data/workspace/github/girder/target",
    )));
    tools.register(girder_core::bash_tool(girder_core::PathPolicy::new(
        "/data/workspace/github/girder/target",
    )));
    girder_core::e2b::host::overlay_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
    );

    let write = tools.get("write").expect("write");
    let write_result = (write.execute)(
        serde_json::json!({"file_path":"from-tool.txt","content":"sandbox-bytes"}),
        dummy_ctx(),
    )
    .await
    .expect("write run");
    assert!(!write_result.is_error, "{write_result:?}");

    let bash = tools.get("bash").expect("bash");
    let bash_result = (bash.execute)(
        serde_json::json!({"command":"cat from-tool.txt","description":"read sandbox file"}),
        dummy_ctx(),
    )
    .await
    .expect("bash run");
    let bash_text = format!("{bash_result:?}");
    assert!(bash_text.contains("sandbox-bytes"), "{bash_text}");
    assert!(
        !std::path::Path::new("/data/workspace/github/girder/target/from-tool.txt").exists(),
        "host files must not be the execution world"
    );
    assert!(
        mock.local_path("/home/user/workspace/from-tool.txt")
            .exists(),
        "tool write must land in the mock sandbox"
    );

    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn model_file_tools_use_the_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let tools = girder_core::ToolRegistry::new();
    let images = std::sync::Arc::new(
        girder_core::AttachmentFileStore::open(mock.local_path("/home/user/workspace/attachments"))
            .expect("attachments"),
    );
    girder_core::fs::model_tools::register_model_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
        images,
    );
    let editor = tools.get("str_replace_editor").expect("editor");
    let created = (editor.execute)(
        serde_json::json!({
            "command": "create",
            "path": "editor.txt",
            "file_text": "alpha\n"
        }),
        dummy_ctx(),
    )
    .await
    .expect("create");
    assert!(!created.is_error, "{created:?}");
    assert!(
        mock.local_path("/home/user/workspace/editor.txt").exists(),
        "str_replace_editor must write the sandbox"
    );
    assert!(
        !std::path::Path::new("/data/workspace/github/girder/target/editor.txt").exists(),
        "host files must not receive editor writes"
    );
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn lsp_stdio_roundtrip_and_connect_failure() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let stdio = girder_core::e2b::lsp_stdio::E2bStdio::spawn(
        std::sync::Arc::clone(&mount.runtime),
        &["/bin/cat".to_owned()],
        "/home/user/workspace",
    )
    .await
    .expect("lsp spawn");
    stdio.write_all(b"lsp-bytes").await.expect("stdin");
    let mut buf = [0_u8; 64];
    let n = tokio::time::timeout(std::time::Duration::from_secs(6), stdio.read(&mut buf))
        .await
        .expect("read timeout")
        .expect("read");
    assert_eq!(&buf[..n], b"lsp-bytes");
    stdio.terminate().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    mock.fail_next_connect();
    let failing = girder_core::e2b::lsp_stdio::E2bStdio::spawn(
        std::sync::Arc::clone(&mount.runtime),
        &["/bin/cat".to_owned()],
        "/home/user/workspace",
    )
    .await
    .expect("second spawn");
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let error = failing.stream_error().await;
    let mut probe = [0_u8; 8];
    let read = failing.read(&mut probe).await;
    assert!(
        error
            .as_deref()
            .is_some_and(|text| text.contains("Connect"))
            || read
                .as_ref()
                .err()
                .is_some_and(|text| text.contains("Connect")),
        "Connect failure must surface: error={error:?} read={read:?}"
    );
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn workspace_file_rpc_reads_the_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/from-rpc.txt", "rpc-bytes\n")
        .await
        .expect("write");

    let workspaces = std::sync::Arc::new(girder_core::api::config::WorkspaceRegistry::new());
    workspaces
        .register(
            "ws-e2b",
            "/data/workspace/github/girder/target",
            Some("e2b".to_owned()),
            0,
        )
        .expect("workspace");
    let fs = world.filesystem();
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::register_workspace_file_extras(&mut registry, &fs, &workspaces);
    girder_core::register_workspace_file_methods(&mut registry, &fs, &workspaces);

    let listed = registry
        .dispatch(
            "workspaceFiles",
            "list",
            girder_core::RemoteCall {
                args: serde_json::json!({"workspaceId":"ws-e2b","path":""}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("list");
    let names: Vec<&str> = listed["entries"]
        .as_array()
        .expect("entries")
        .iter()
        .filter_map(|entry| entry["name"].as_str())
        .collect();
    assert!(names.contains(&"from-rpc.txt"), "{listed}");

    let stat = registry
        .dispatch(
            "workspaceFiles",
            "stat",
            girder_core::RemoteCall {
                args: serde_json::json!({"workspaceId":"ws-e2b","path":"from-rpc.txt"}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("stat");
    assert_eq!(stat["bytes"], 10);

    let page = registry
        .dispatch(
            "workspaceFiles",
            "read",
            girder_core::RemoteCall {
                args: serde_json::json!({"workspaceId":"ws-e2b","path":"from-rpc.txt"}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("read");
    assert!(
        page["text"]
            .as_str()
            .is_some_and(|text| text.contains("rpc-bytes")),
        "{page}"
    );

    let binary = registry
        .dispatch_binary(
            "workspaceFiles",
            "readBytes",
            girder_core::RemoteCall {
                args: serde_json::json!({"workspaceId":"ws-e2b","path":"from-rpc.txt"}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("readBytes");
    assert_eq!(binary.attachments[0].bytes, b"rpc-bytes\n");
    assert!(
        !std::path::Path::new("/data/workspace/github/girder/target/from-rpc.txt").exists(),
        "workspace RPC must not read or write the host execution world"
    );

    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn selected_misconfiguration_refuses_startup() {
    let _guard = world_lock();
    let error = girder_core::e2b::install_config(Config {
        api_key: Some(String::new()),
        cwd: "/home/user/workspace".to_owned(),
        timeout_ms: 5_000.0,
        ..Config::default()
    })
    .await
    .expect_err("missing key");
    assert_eq!(
        error.to_string(),
        "dsh-e2b: configure apiKey or set E2B_API_KEY"
    );
}

#[tokio::test]
async fn selection_off_does_not_install_even_with_key_in_config() {
    let _guard = world_lock();
    let world = girder_core::e2b::install_from_cli(false)
        .await
        .expect("local");
    if !girder_core::e2b::selected_from_env(false) {
        assert!(world.is_none());
        assert!(girder_core::e2b::host::current_world_blocking().is_none());
    }
}

fn dummy_ctx() -> girder_core::ToolRunContext {
    girder_core::ToolRunContext::new(
        girder_core::ToolExecution {
            call_id: girder_core::ToolCallId::new("c").expect("id"),
            name: "t".to_owned(),
            arguments: "{}".to_owned(),
            agent_id: girder_core::AgentId::new("agent").expect("id"),
        },
        CancellationToken::new(),
    )
}

fn text_of(result: &girder_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            girder_core::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn present_sees_sandbox_file_not_host_only_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/deliver.txt", "sandbox-present\n")
        .await
        .expect("write");
    let host_only = std::path::PathBuf::from("/data/workspace/github/girder/target")
        .join(format!("e2b-present-host-only-{}", std::process::id()));
    std::fs::write(&host_only, "host-only\n").expect("host file");

    let session = std::sync::Arc::new(girder_core::MemorySession::new());
    session
        .append(girder_core::SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("turn");
    let set = std::sync::Arc::new(std::sync::Mutex::new(girder_core::DeliverableSet::default()));
    let tool = girder_core::present_tool(
        std::path::PathBuf::from("/home/user/workspace"),
        std::sync::Arc::clone(&set),
    );
    let mut ctx = dummy_ctx();
    ctx.session = Some(session);
    ctx.cwd = Some(std::path::PathBuf::from("/home/user/workspace"));
    ctx.workspace = Some(std::path::PathBuf::from("/home/user/workspace"));

    let presented = (tool.execute)(
        serde_json::json!({"files":[{"path":"deliver.txt"}]}),
        ctx.clone(),
    )
    .await
    .expect("present sandbox");
    assert!(!presented.is_error, "{}", text_of(&presented));
    assert!(
        text_of(&presented).contains("/home/user/workspace/deliver.txt")
            || format!("{presented:?}").contains("deliver.txt"),
        "{}",
        text_of(&presented)
    );

    let host = (tool.execute)(
        serde_json::json!({"files":[{"path": host_only.to_string_lossy()}]}),
        ctx,
    )
    .await
    .expect("present host");
    assert!(host.is_error, "host-only file must not present under E2B");
    let _ = std::fs::remove_file(&host_only);

    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn office_render_reads_sandbox_and_convert_refuses_remote() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_bytes("/home/user/workspace/book.xlsx", b"SANDBOX-OFFICE-BYTES")
        .await
        .expect("write");
    girder_core::document::tools::mark_activated("agent");
    let tools = girder_core::ToolRegistry::new();
    girder_core::document::tools::register_office_tools(&tools);

    let mut ctx = dummy_ctx();
    ctx.cwd = Some(std::path::PathBuf::from("/home/user/workspace"));
    ctx.workspace = Some(std::path::PathBuf::from("/home/user/workspace"));
    ctx.accepts_images = Some(true);

    let render = tools.get("office_render").expect("render");
    let rendered = (render.execute)(serde_json::json!({"input":"book.xlsx"}), ctx.clone())
        .await
        .expect("render run");
    let render_text = format!("{} {:?}", text_of(&rendered), rendered.error);
    assert!(
        !render_text.to_lowercase().contains("not found"),
        "office_render must read the sandbox source: {render_text}"
    );

    let convert = tools.get("office_convert").expect("convert");
    let converted = (convert.execute)(
        serde_json::json!({"input":"book.xlsx","format":"xlsx"}),
        ctx.clone(),
    )
    .await
    .expect("convert run");
    assert_eq!(
        converted.error_code(),
        Some("OFFICE_UNSUPPORTED_REMOTE_WORKSPACE")
    );
    assert!(
        text_of(&converted)
            .contains("converted files are not available when the workspace is on a remote host"),
        "{}",
        text_of(&converted)
    );

    let recalc = tools.get("office_recalculate").expect("recalculate");
    let recalculated = (recalc.execute)(
        serde_json::json!({"input":"book.xlsx","format":"xlsx"}),
        ctx,
    )
    .await
    .expect("recalculate run");
    assert_eq!(
        recalculated.error_code(),
        Some("OFFICE_UNSUPPORTED_REMOTE_WORKSPACE")
    );

    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn todo_write_under_e2b_skips_host_sidecar() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let session = std::sync::Arc::new(girder_core::MemorySession::new());
    let tool = girder_core::todo_tool(std::path::PathBuf::from(
        "/home/user/workspace/.girder-todos.json",
    ));
    let mut ctx = dummy_ctx();
    ctx.session = Some(session.clone());
    ctx.workspace = Some(std::path::PathBuf::from("/home/user/workspace"));
    let result = (tool.execute)(
        serde_json::json!({"todos":[{"content":"ship e2b","status":"pending"}]}),
        ctx,
    )
    .await
    .expect("todo");
    assert!(!result.is_error, "{}", text_of(&result));
    assert!(
        !mock
            .local_path("/home/user/workspace/.girder-todos.json")
            .exists(),
        "todo sidecar must not land on the sandbox alias path"
    );
    assert!(
        !std::path::Path::new("/home/user/workspace/.girder-todos.json").exists(),
        "todo sidecar must not land on the host execution path"
    );
    let events = session.replay().await.expect("replay");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, girder_core::SessionEvent::TodoWrite { .. })),
        "session todo/write event must remain"
    );

    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn symlink_lstat_and_non_directory_list() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    mount
        .fs
        .write_text("/home/user/workspace/note.txt", "hello\n")
        .await
        .expect("write");
    std::os::unix::fs::symlink("note.txt", mock.local_path("/home/user/workspace/link.txt"))
        .expect("symlink");
    let listed = mount
        .fs
        .lstat("/home/user/workspace/link.txt", None)
        .await
        .expect("lstat")
        .expect("present");
    assert_eq!(listed.file_type, girder_core::FsType::Symlink);

    let listed_file = mount.fs.list_dir("/home/user/workspace/note.txt").await;
    let error = listed_file.expect_err("list file");
    assert!(error.to_string().contains("not a directory"), "{error}");
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn staging_chmod_failure_fails_closed() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    mock.fail_chmod();
    let error = mount
        .fs
        .write_text("/home/user/workspace/chmod.txt", "nope\n")
        .await
        .expect_err("chmod");
    assert!(
        error.to_string().contains("chmod") || error.to_string().contains("failed"),
        "{error}"
    );
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn subprocess_spill_and_completion_frame() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let handle = mount
        .subprocess
        .spawn(SpawnSpec {
            argv: vec![
                "/bin/bash".to_owned(),
                "-c".to_owned(),
                "printf 'SPILL-OUT\\n'; printf 'SPILL-ERR\\n' >&2".to_owned(),
            ],
            cwd: Some("/home/user/workspace".to_owned()),
            grace_ms: 500,
            spill_bytes: Some(1024),
            ..SpawnSpec::default()
        })
        .await
        .expect("spawn");
    let code = handle.wait().await.expect("wait");
    assert_eq!(code, Some(0));
    let stdout = String::from_utf8_lossy(&handle.stdout().await).into_owned();
    let stderr = String::from_utf8_lossy(&handle.stderr().await).into_owned();
    assert!(stdout.contains("SPILL-OUT"), "{stdout}");
    assert!(stderr.contains("SPILL-ERR"), "{stderr}");
    assert!(
        !stdout.contains("!dsh-e2b-output-complete!"),
        "decoded stdout must not keep the completion frame: {stdout}"
    );

    let root = mock.local_path("/home/user/workspace/.dsh-e2b/processes");
    let mut found_stdout = false;
    let mut found_stderr = false;
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let stdout_log = entry.path().join("stdout.log");
            let stderr_log = entry.path().join("stderr.log");
            if stdout_log.exists() {
                let text = std::fs::read_to_string(&stdout_log).unwrap_or_default();
                if text.contains("SPILL-OUT") {
                    found_stdout = true;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = std::fs::metadata(&stdout_log)
                            .expect("mode")
                            .permissions()
                            .mode()
                            & 0o777;
                        assert_eq!(mode, 0o600, "stdout spill must be private");
                    }
                }
            }
            if stderr_log.exists() {
                let text = std::fs::read_to_string(&stderr_log).unwrap_or_default();
                if text.contains("SPILL-ERR") {
                    found_stderr = true;
                }
            }
        }
    }
    assert!(found_stdout, "stdout spill file must retain command bytes");
    assert!(found_stderr, "stderr spill file must retain command bytes");
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn pty_cleanup_fails_when_session_remains() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    let pty = mount
        .subprocess
        .spawn_terminal(PtySpawn {
            argv: vec![
                "/bin/bash".to_owned(),
                "--noprofile".to_owned(),
                "--norc".to_owned(),
            ],
            cwd: Some("/home/user/workspace".to_owned()),
            grace_ms: 150,
            ..PtySpawn::default()
        })
        .await
        .expect("pty");
    mock.stick_pty_cleanup();
    let error = pty.terminate().await.expect_err("cleanup must fail");
    assert!(
        error.to_string().contains("surviving") || error.to_string().contains("cleanup failed"),
        "{error}"
    );
    mount.dispose().await.expect("dispose");
}

#[tokio::test]
async fn dispose_during_open_waits_and_kills() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    mock.delay_create(250);
    let runtime = std::sync::Arc::new(Runtime::new(config_for(&mock)).expect("runtime"));
    let opening = {
        let runtime = std::sync::Arc::clone(&runtime);
        tokio::spawn(async move { runtime.get_sandbox().await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    runtime.dispose().await.expect("dispose");
    let opened = opening.await.expect("join");
    assert!(
        opened.is_err(),
        "in-flight open must observe dispose: {opened:?}"
    );
    assert!(
        mock.live_ids().is_empty(),
        "dispose during open must delete the sandbox created by setup"
    );
}

#[tokio::test]
async fn overlay_glob_matches_local_rg_rules() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/keep.rs", "fn main() {}\n")
        .await
        .expect("rs");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/skip.txt", "nope\n")
        .await
        .expect("txt");
    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
    );
    let glob = tools.get("glob").expect("glob");
    let result = (glob.execute)(serde_json::json!({"pattern":"**/*.rs"}), dummy_ctx())
        .await
        .expect("glob run");
    let text = text_of(&result);
    assert!(text.contains("keep.rs"), "{text}");
    assert!(!text.contains("skip.txt"), "{text}");
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn resolve_observes_remote_canonical_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let mount = mount_selected(config_for(&mock)).expect("mount");
    mount.warm().await.expect("warm");
    mount
        .fs
        .write_text("/home/user/workspace/real.txt", "canon\n")
        .await
        .expect("write");
    std::os::unix::fs::symlink(
        "real.txt",
        mock.local_path("/home/user/workspace/alias.txt"),
    )
    .expect("symlink");
    let target = mount
        .fs
        .resolve_target("/home/user/workspace/alias.txt", None)
        .await
        .expect("resolve");
    assert!(
        target.key.0.ends_with("/home/user/workspace/real.txt")
            || target.key.0.ends_with("real.txt"),
        "{}",
        target.key.0
    );
    assert_ne!(target.key.0, target.display_path);
    mount.dispose().await.expect("dispose");
}

struct HostDecoy {
    path: std::path::PathBuf,
    created_file: bool,
    created_dirs: Vec<std::path::PathBuf>,
}

impl Drop for HostDecoy {
    fn drop(&mut self) {
        if self.created_file {
            let _ = std::fs::remove_file(&self.path);
        }
        for dir in &self.created_dirs {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

fn write_host_decoy(path: &str, bytes: &[u8]) -> HostDecoy {
    let host = std::path::PathBuf::from(path);
    if host.exists() {
        return HostDecoy {
            path: host,
            created_file: false,
            created_dirs: Vec::new(),
        };
    }
    let mut created_dirs = Vec::new();
    if let Some(parent) = host.parent() {
        let mut current = parent.to_path_buf();
        while !current.as_os_str().is_empty() && !current.exists() {
            created_dirs.push(current.clone());
            if !current.pop() {
                break;
            }
        }
        let _ = std::fs::create_dir_all(parent);
    }
    let created_file = std::fs::write(&host, bytes).is_ok();
    HostDecoy {
        path: host,
        created_file,
        created_dirs,
    }
}

#[tokio::test]
async fn file_references_list_sandbox_names() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/sandbox-only.txt", "sandbox\n")
        .await
        .expect("write");
    let _ = write_host_decoy("/home/user/workspace/host-only.txt", b"host\n");
    let listed = girder_core::api::tools::list(
        std::path::Path::new("/home/user/workspace"),
        &girder_core::api::tools::ListRequest {
            agent_id: "agent".to_owned(),
            query: String::new(),
        },
    )
    .expect("list");
    let names: Vec<_> = listed.iter().map(|item| item.path.as_str()).collect();
    assert!(
        names.iter().any(|name| name.contains("sandbox-only.txt")),
        "{names:?}"
    );
    assert!(
        !names.iter().any(|name| name.contains("host-only.txt")),
        "{names:?}"
    );
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn instruction_discovery_reads_sandbox_agents() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text(
            "/home/user/workspace/AGENTS.md",
            "SANDBOX-INSTRUCTION-MARKER\n",
        )
        .await
        .expect("write");
    let _ = write_host_decoy(
        "/home/user/workspace/AGENTS.md",
        b"HOST-INSTRUCTION-DECOY\n",
    );
    let mut limits = girder_core::context::instructions::InstructionLimits::default();
    limits.include_global = false;
    let loaded = girder_core::context::instructions::load_baseline(
        std::path::Path::new("/home/user/workspace"),
        &limits,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect("baseline")
    .expect("rendered");
    assert!(
        loaded.0.text.contains("SANDBOX-INSTRUCTION-MARKER"),
        "{}",
        loaded.0.text
    );
    assert!(
        !loaded.0.text.contains("HOST-INSTRUCTION-DECOY"),
        "{}",
        loaded.0.text
    );
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn skill_discovery_reads_sandbox_skill() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .make_dir("/home/user/workspace/.dsh/skills/demo")
        .await
        .expect("dir");
    world
        .mount
        .fs
        .write_text(
            "/home/user/workspace/.dsh/skills/demo/SKILL.md",
            "---\nname: demo\ndescription: SANDBOX-SKILL-MARKER\n---\nDo the sandbox thing.\n",
        )
        .await
        .expect("skill");
    let _ = write_host_decoy(
        "/home/user/workspace/.dsh/skills/demo/SKILL.md",
        b"---\nname: demo\ndescription: HOST-SKILL-DECOY\n---\nHost.\n",
    );
    let roots = girder_core::skill::catalog::skill_roots(
        std::path::Path::new("/home/user/workspace"),
        &girder_core::skill::catalog::SkillHomes::default(),
    );
    let project: Vec<_> = roots
        .into_iter()
        .filter(|root| matches!(root.source, "project-dsh" | "project-agents"))
        .collect();
    let registry = girder_core::skill::catalog::load_skill_registry_async(project).await;
    let loaded = registry.load("demo").await.expect("load");
    assert!(
        loaded.summary.description.contains("SANDBOX-SKILL-MARKER"),
        "{}",
        loaded.summary.description
    );
    assert!(
        !loaded.summary.description.contains("HOST-SKILL-DECOY"),
        "{}",
        loaded.summary.description
    );
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn glob_outside_sandbox_workspace_is_refused() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/outside.txt", "nope\n")
        .await
        .expect("outside");
    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let glob = tools.get("glob").expect("glob");
    let result = (glob.execute)(
        serde_json::json!({"pattern":"*","path":"/home/user"}),
        dummy_ctx(),
    )
    .await
    .expect("glob run");
    let text = text_of(&result);
    assert!(result.is_error, "{text}");
    assert!(text.contains("outside the workspace"), "{text}");
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn edit_echoes_canonical_remote_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/real-edit.txt", "alpha\n")
        .await
        .expect("write");
    std::os::unix::fs::symlink(
        "real-edit.txt",
        mock.local_path("/home/user/workspace/alias-edit.txt"),
    )
    .expect("symlink");
    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let edit = tools.get("edit").expect("edit");
    let result = (edit.execute)(
        serde_json::json!({
            "file_path": "alias-edit.txt",
            "old_string": "alpha",
            "new_string": "beta"
        }),
        dummy_ctx(),
    )
    .await
    .expect("edit run");
    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.contains(
            "The file /home/user/workspace/alias-edit.txt has been updated successfully."
        ),
        "{text}"
    );
    let edited = world
        .mount
        .fs
        .read_text_path("/home/user/workspace/real-edit.txt")
        .await
        .expect("edited");
    assert_eq!(edited, "beta\n");
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

fn config_for_timeout(mock: &MockE2B, timeout_ms: f64) -> Config {
    Config {
        timeout_ms,
        ..config_for(mock)
    }
}

fn require_node() {
    assert!(
        std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_ok(),
        "node is required for Office kit tests"
    );
}

#[tokio::test]
async fn office_kit_render_reads_sandbox_bytes_not_host_decoy() {
    let _guard = world_lock();
    require_node();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for_timeout(&mock, 60_000.0))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_bytes("/home/user/workspace/report.docx", b"SANDBOX-OFFICE-SOURCE")
        .await
        .expect("sandbox source");
    let _decoy = write_host_decoy("/home/user/workspace/report.docx", b"HOST-OFFICE-DECOY");
    let kit_dir =
        std::env::temp_dir().join(format!("girder-e2b-office-kit-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&kit_dir);
    let kit = kit_dir.join("kit.mjs");
    std::fs::write(
        &kit,
        r#"
import { readFileSync, writeFileSync } from 'node:fs';
export async function createConverter() {
  return {
    async render({ inputPath, outputPath }) {
      const src = readFileSync(inputPath);
      writeFileSync(outputPath, Buffer.concat([Buffer.from('%PDF-1.4\n'), src, Buffer.from('\n%%EOF\n')]));
      return { missingFonts: [] };
    },
  };
}
"#,
    )
    .expect("kit");
    girder_core::document::office_engine::set_test_kit(Some(kit));
    let workspaces = std::sync::Arc::new(girder_core::WorkspaceRegistry::new());
    workspaces
        .register(
            "ws-1",
            std::path::Path::new("/home/user/workspace"),
            Some("e2b".to_owned()),
            0,
        )
        .expect("workspace");
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::document::office_kit::register_office_kit_methods_with_sessions(
        &mut registry,
        Some(workspaces),
        None,
        None,
    );
    let result = registry
        .dispatch_binary(
            "officeKit",
            "render",
            girder_core::RemoteCall {
                args: serde_json::json!({
                    "workspaceFileScopeId": "ws-1",
                    "path": "report.docx",
                    "priority": "foreground"
                }),
                peer: String::new(),
            },
        )
        .await
        .expect("render");
    girder_core::document::office_engine::set_test_kit(None);
    let _ = std::fs::remove_dir_all(&kit_dir);
    assert_eq!(result.attachments.len(), 1);
    let pdf = String::from_utf8_lossy(&result.attachments[0].bytes);
    assert!(pdf.contains("SANDBOX-OFFICE-SOURCE"), "{pdf}");
    assert!(!pdf.contains("HOST-OFFICE-DECOY"), "{pdf}");
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

fn git_local(cwd: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_COUNT", "0")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

#[tokio::test]
async fn workspace_changes_see_sandbox_edit_not_host_decoy() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for_timeout(&mock, 60_000.0))
        .await
        .expect("install");
    let repo = mock.local_path("/home/user/workspace");
    git_local(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "before\n").expect("seed");
    git_local(&repo, &["add", "-A"]);
    git_local(
        &repo,
        &[
            "-c",
            "user.email=girder@example.com",
            "-c",
            "user.name=girder",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    );
    let _decoy = write_host_decoy(
        "/home/user/workspace/host-only-change.txt",
        b"HOST-ONLY-CHANGE\n",
    );
    let session = std::sync::Arc::new(girder_core::MemorySession::new());
    session
        .append(girder_core::SessionEvent::TurnStart { turn: 1 })
        .await
        .expect("turn");
    let config = girder_core::deliverables::workspace_changes::ChangesConfig::default();
    let recorder = girder_core::deliverables::workspace_changes::recorder::TurnRecorder::new(
        std::sync::Arc::clone(&session) as std::sync::Arc<dyn Session>,
        "/home/user/workspace".to_owned(),
        girder_core::deliverables::workspace_changes::recorder::RecorderEnvironment {
            git: Some(
                girder_core::deliverables::workspace_changes::git::GitRunner::new(
                    "git",
                    girder_core::deliverables::workspace_changes::git::GitLimits {
                        timeout_ms: config.timeout_ms,
                        output_max_bytes: config.output_max_bytes,
                    },
                ),
            ),
            temp_root: std::env::temp_dir(),
            config,
        },
    );
    recorder.start(1).await;
    world
        .mount
        .fs
        .write_text("/home/user/workspace/a.txt", "after-sandbox\n")
        .await
        .expect("sandbox edit");
    session
        .append(girder_core::SessionEvent::ToolResult {
            id: girder_core::ToolCallId::new("t1").expect("id"),
            content: Vec::new(),
            is_error: false,
            error: None,
            meta: None,
        })
        .await
        .expect("tool");
    recorder.observe_tool_result().await;
    recorder.stopping(1).await;
    let events = session.replay().await.expect("replay");
    let seq = events
        .iter()
        .enumerate()
        .find_map(|(index, event)| {
            matches!(
                event,
                girder_core::SessionEvent::WorkspaceChanges { turn: 1 }
            )
            .then_some(index as u64)
        })
        .expect("workspace/changes");
    let summary = recorder.summary(seq).await.expect("summary");
    let paths: Vec<_> = summary
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert!(
        paths.iter().any(|path| *path == "a.txt"),
        "sandbox edit missing: {summary:?}"
    );
    assert!(
        !paths.iter().any(|path| path.contains("host-only-change")),
        "host-only decoy leaked: {paths:?}"
    );
    let index = summary
        .files
        .iter()
        .position(|file| file.path == "a.txt")
        .expect("a.txt index");
    let diff = recorder
        .diff(seq, index)
        .await
        .expect("diff")
        .expect("diff body");
    let rendered = format!("{diff:?}");
    assert!(rendered.contains("after-sandbox"), "{rendered}");
    assert!(!rendered.contains("HOST-ONLY-CHANGE"), "{rendered}");
    recorder.dispose().await;
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

struct RecordingOpener {
    opened: std::sync::Mutex<Vec<std::path::PathBuf>>,
}

impl girder_core::Opener for RecordingOpener {
    fn open(&self, path: &std::path::Path) -> Result<(), String> {
        self.opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(path.to_path_buf());
        Ok(())
    }

    fn reveal(&self, path: &std::path::Path) -> Result<(), String> {
        self.open(path)
    }
}

#[tokio::test]
async fn open_workspace_path_refuses_without_calling_opener() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/open-me.txt", "sandbox\n")
        .await
        .expect("write");
    let _decoy = write_host_decoy("/home/user/workspace/open-me.txt", b"host\n");
    let opener = std::sync::Arc::new(RecordingOpener {
        opened: std::sync::Mutex::new(Vec::new()),
    });
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::register_open_workspace_path(
        &mut registry,
        std::path::Path::new("/home/user/workspace"),
        &(std::sync::Arc::clone(&opener) as std::sync::Arc<dyn girder_core::Opener>),
    );
    let error = registry
        .dispatch(
            "session",
            "openWorkspacePath",
            girder_core::RemoteCall {
                args: serde_json::json!({"path":"open-me.txt"}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect_err("unmapped");
    assert!(
        error.to_string().contains("Path has no verified Host path"),
        "{error}"
    );
    assert!(
        opener
            .opened
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty(),
        "opener must not run"
    );
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

fn read_only_ctx() -> girder_core::ToolRunContext {
    let mut ctx = dummy_ctx();
    let mut state = girder_core::PermissionState::default();
    state.set_knobs(girder_core::Knobs::read_only());
    ctx.permissions = Some(std::sync::Arc::new(state));
    ctx
}

async fn install_overlay() -> (
    MockE2B,
    girder_core::e2b::HostWorld,
    girder_core::ToolRegistry,
) {
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let tools = girder_core::ToolRegistry::new();
    tools.register(girder_core::bash_tool(girder_core::PathPolicy::new(
        "/data/workspace/github/girder/target",
    )));
    girder_core::e2b::host::overlay_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
    );
    (mock, world, tools)
}

async fn dispose_world(world: girder_core::e2b::HostWorld) {
    world.mount.dispose().await.expect("dispose");
    girder_core::e2b::host::dispose_installed()
        .await
        .expect("dispose");
}

#[tokio::test]
async fn overlay_keeps_local_tool_schemas() {
    let _guard = world_lock();
    let (_mock, world, tools) = install_overlay().await;
    let local_read = girder_core::read_tool(std::path::PathBuf::from("/home/user/workspace"));
    let overlay_read = tools.get("read").expect("read");
    assert_eq!(overlay_read.description, local_read.description);
    assert_eq!(overlay_read.parameters, local_read.parameters);
    let local_write = girder_core::write_tool(std::path::PathBuf::from("/home/user/workspace"));
    let overlay_write = tools.get("write").expect("write");
    assert_eq!(overlay_write.parameters, local_write.parameters);
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_file_tools_refuse_paths_outside_the_sandbox_workspace() {
    let _guard = world_lock();
    let (mock, world, tools) = install_overlay().await;
    world
        .mount
        .fs
        .write_text("/home/user/outside.txt", "secret-outside\n")
        .await
        .expect("outside");
    let outside = "/home/user/outside.txt";
    let expected = format!("`file_path` = `{outside}` is outside the workspace");

    let read = tools.get("read").expect("read");
    let read_result = (read.execute)(serde_json::json!({"file_path": outside}), dummy_ctx())
        .await
        .expect("read");
    assert!(read_result.is_error, "{}", text_of(&read_result));
    assert_eq!(text_of(&read_result), expected);

    let write = tools.get("write").expect("write");
    let write_result = (write.execute)(
        serde_json::json!({"file_path": outside, "content": "nope"}),
        dummy_ctx(),
    )
    .await
    .expect("write");
    assert!(write_result.is_error, "{}", text_of(&write_result));
    assert_eq!(text_of(&write_result), expected);

    let edit = tools.get("edit").expect("edit");
    let edit_result = (edit.execute)(
        serde_json::json!({
            "file_path": outside,
            "old_string": "secret-outside",
            "new_string": "changed"
        }),
        dummy_ctx(),
    )
    .await
    .expect("edit");
    assert!(edit_result.is_error, "{}", text_of(&edit_result));
    assert_eq!(text_of(&edit_result), expected);
    assert_eq!(
        std::fs::read_to_string(mock.local_path(outside)).expect("sandbox outside"),
        "secret-outside\n"
    );
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_read_only_session_refuses_write_edit_and_apply_patch() {
    let _guard = world_lock();
    let (mock, world, tools) = install_overlay().await;
    world
        .mount
        .fs
        .write_text("/home/user/workspace/keep.txt", "keep\n")
        .await
        .expect("keep");
    let refusal = "this session is read-only, so this tool may not change files";

    let write = tools.get("write").expect("write");
    let write_result = (write.execute)(
        serde_json::json!({"file_path": "keep.txt", "content": "changed\n"}),
        read_only_ctx(),
    )
    .await
    .expect("write");
    assert_eq!(text_of(&write_result), refusal);

    let edit = tools.get("edit").expect("edit");
    let edit_result = (edit.execute)(
        serde_json::json!({
            "file_path": "keep.txt",
            "old_string": "keep",
            "new_string": "changed"
        }),
        read_only_ctx(),
    )
    .await
    .expect("edit");
    assert_eq!(text_of(&edit_result), refusal);

    let patch = tools.get("apply_patch").expect("apply_patch");
    let patch_result = (patch.execute)(
        serde_json::json!({
            "input": "*** Begin Patch\n*** Update File: keep.txt\n@@\n-keep\n+changed\n*** End Patch\n"
        }),
        read_only_ctx(),
    )
    .await
    .expect("patch");
    assert_eq!(text_of(&patch_result), refusal);
    assert_eq!(
        std::fs::read_to_string(mock.local_path("/home/user/workspace/keep.txt")).expect("keep"),
        "keep\n"
    );
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_read_honors_offset_limit_and_caps() {
    let _guard = world_lock();
    let (_mock, world, tools) = install_overlay().await;
    world
        .mount
        .fs
        .write_text("/home/user/workspace/range.txt", "a\nb\nc\nd\n")
        .await
        .expect("range");
    let read = tools.get("read").expect("read");
    let ranged = (read.execute)(
        serde_json::json!({"file_path": "range.txt", "offset": 2, "limit": 2}),
        dummy_ctx(),
    )
    .await
    .expect("range read");
    let ranged_text = text_of(&ranged);
    assert!(ranged_text.contains("2: b"), "{ranged_text}");
    assert!(ranged_text.contains("3: c"), "{ranged_text}");
    assert!(!ranged_text.contains("1: a"), "{ranged_text}");
    assert!(!ranged_text.contains("4: d"), "{ranged_text}");

    let long_line = "x".repeat(girder_core::fs::file_tools::MAX_LINE_LENGTH + 8);
    world
        .mount
        .fs
        .write_text("/home/user/workspace/long.txt", &format!("{long_line}\n"))
        .await
        .expect("long");
    let long = (read.execute)(serde_json::json!({"file_path": "long.txt"}), dummy_ctx())
        .await
        .expect("long read");
    let long_text = text_of(&long);
    assert!(long_text.contains("... (truncated)"), "{long_text}");

    let mut bulky = String::new();
    for index in 0..80 {
        bulky.push_str(&format!("{index}:{}\n", "y".repeat(800)));
    }
    world
        .mount
        .fs
        .write_text("/home/user/workspace/bulky.txt", &bulky)
        .await
        .expect("bulky");
    let capped = (read.execute)(serde_json::json!({"file_path": "bulky.txt"}), dummy_ctx())
        .await
        .expect("capped read");
    let capped_text = text_of(&capped);
    assert!(capped_text.contains("Output capped at"), "{capped_text}");
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_bash_honors_read_only_refusal_and_cancellation() {
    let _guard = world_lock();
    let (_mock, world, tools) = install_overlay().await;
    let bash = tools.get("bash").expect("bash");

    let refused = (bash.execute)(
        serde_json::json!({"command": "echo hi", "description": "print hi"}),
        read_only_ctx(),
    )
    .await
    .expect("bash");
    assert_eq!(
        text_of(&refused),
        "this session is read-only, so a shell command may not run"
    );

    let cancelled = dummy_ctx();
    cancelled.cancel.cancel();
    let cancelled_result = (bash.execute)(
        serde_json::json!({"command": "echo hi", "description": "print hi"}),
        cancelled,
    )
    .await
    .expect("bash cancel");
    assert_eq!(text_of(&cancelled_result), "cancelled");
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_session_cwd_keeps_remote_spelling_despite_host_decoy() {
    let _guard = world_lock();
    let decoy = std::path::Path::new("/home/user/workspace");
    let created_root = if decoy.exists() {
        false
    } else {
        std::fs::create_dir_all(decoy).is_ok()
    };
    let marker = decoy.join("girder-e2b-host-decoy.txt");
    let wrote_marker = std::fs::write(&marker, "HOST-DECOY\n").is_ok();

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let spelled = girder_core::e2b::tool_io::session_cwd_spelling(std::path::Path::new(
        "/home/user/workspace",
    ));
    assert_eq!(spelled, std::path::PathBuf::from("/home/user/workspace"));
    dispose_world(world).await;

    if wrote_marker {
        let _ = std::fs::remove_file(&marker);
    }
    if created_root {
        let _ = std::fs::remove_dir(decoy);
        let _ = std::fs::remove_dir("/home/user");
    }
}

#[tokio::test]
async fn e2b_str_replace_editor_refuses_paths_outside_the_sandbox_workspace() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/outside-editor.txt", "secret\n")
        .await
        .expect("outside");
    let tools = girder_core::ToolRegistry::new();
    let images = std::sync::Arc::new(
        girder_core::AttachmentFileStore::open(mock.local_path("/home/user/workspace/attachments"))
            .expect("attachments"),
    );
    girder_core::fs::model_tools::register_model_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
        images,
    );
    let editor = tools.get("str_replace_editor").expect("editor");
    let result = (editor.execute)(
        serde_json::json!({
            "command": "view",
            "path": "/home/user/outside-editor.txt"
        }),
        dummy_ctx(),
    )
    .await
    .expect("view");
    let text = text_of(&result);
    assert!(result.is_error, "{text}");
    assert_eq!(
        text,
        "`file_path` = `/home/user/outside-editor.txt` is outside the workspace"
    );
    dispose_world(world).await;
}

fn json_of(result: &girder_core::ToolResult) -> serde_json::Value {
    match &result.value {
        Some(girder_core::ToolValue::Json(value)) => value.clone(),
        other => panic!("expected Json ToolValue, got {other:?}"),
    }
}

fn sandbox_ctx() -> girder_core::ToolRunContext {
    let mut ctx = dummy_ctx();
    ctx.cwd = Some(std::path::PathBuf::from("/home/user/workspace"));
    ctx.workspace = Some(std::path::PathBuf::from("/home/user/workspace"));
    ctx
}

struct HostWorkspaceDecoy {
    created_root: bool,
    files: Vec<std::path::PathBuf>,
}

impl HostWorkspaceDecoy {
    fn install(names: &[(&str, &str)]) -> Self {
        let decoy = std::path::Path::new("/home/user/workspace");
        let created_root = if decoy.exists() {
            false
        } else {
            std::fs::create_dir_all(decoy).is_ok()
        };
        let mut files = Vec::new();
        for (name, content) in names {
            let path = decoy.join(name);
            if std::fs::write(&path, content).is_ok() {
                files.push(path);
            }
        }
        Self {
            created_root,
            files,
        }
    }

    fn assert_untouched(&self, name: &str, original: &str) {
        let path = std::path::Path::new("/home/user/workspace").join(name);
        if path.exists() {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            assert_eq!(
                text, original,
                "host decoy {name} must keep its original bytes, got {text:?}"
            );
        }
        let target = std::path::Path::new("/data/workspace/github/girder/target").join(name);
        assert!(
            !target.exists(),
            "host target must not receive sandbox job file {name}"
        );
    }
}

impl Drop for HostWorkspaceDecoy {
    fn drop(&mut self) {
        for path in &self.files {
            let _ = std::fs::remove_file(path);
        }
        if self.created_root {
            let _ = std::fs::remove_dir("/home/user/workspace");
            let _ = std::fs::remove_dir("/home/user");
        }
    }
}

async fn install_job_overlay() -> (
    MockE2B,
    girder_core::e2b::HostWorld,
    girder_core::ToolRegistry,
    std::sync::Arc<girder_core::JobRegistry>,
) {
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let jobs = std::sync::Arc::new(girder_core::JobRegistry::new(64 * 1024));
    let tools = girder_core::ToolRegistry::new();
    tools.register(girder_core::bash_tool_with_jobs(
        girder_core::PathPolicy::new("/data/workspace/github/girder/target"),
        Some(std::sync::Arc::clone(&jobs)),
    ));
    girder_core::register_job_tools(&tools, std::sync::Arc::clone(&jobs));
    girder_core::e2b::host::overlay_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
    );
    (mock, world, tools, jobs)
}

async fn wait_job_settled(registry: &girder_core::JobRegistry, id: &str) -> girder_core::Job {
    for _ in 0..400 {
        let job = registry.get(id).expect("registered");
        if job.is_settled() {
            return job;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("job `{id}` did not settle");
}

struct FakePwsh {
    path: std::path::PathBuf,
}

impl FakePwsh {
    fn install() -> Option<Self> {
        if girder_core::has_program("pwsh") {
            return None;
        }
        let path_var = std::env::var_os("PATH")?;
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_dir() {
                continue;
            }
            let candidate = dir.join("pwsh");
            if candidate.exists() {
                continue;
            }
            let script = "#!/bin/sh\nprintf 'pwsh-ran\\n' > pwsh-world.txt\nprintf 'pwsh-ok\\n'\n";
            if std::fs::write(&candidate, script).is_err() {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let Ok(meta) = std::fs::metadata(&candidate) else {
                    let _ = std::fs::remove_file(&candidate);
                    continue;
                };
                let mut perms = meta.permissions();
                perms.set_mode(0o755);
                if std::fs::set_permissions(&candidate, perms).is_err() {
                    let _ = std::fs::remove_file(&candidate);
                    continue;
                }
            }
            return Some(Self { path: candidate });
        }
        None
    }
}

impl Drop for FakePwsh {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[tokio::test]
async fn e2b_background_bash_writes_sandbox_file_not_host() {
    let _guard = world_lock();
    let decoy = HostWorkspaceDecoy::install(&[("bg-job-write.txt", "HOST-DECOY\n")]);
    let (mock, world, tools, jobs) = install_job_overlay().await;
    let bash = tools.get("bash").expect("bash");
    let started = (bash.execute)(
        serde_json::json!({
            "command": "printf 'from-sandbox-bg\\n' > bg-job-write.txt && printf 'bg-out\\n'",
            "description": "write sandbox marker",
            "run_in_background": true
        }),
        sandbox_ctx(),
    )
    .await
    .expect("background bash");
    assert!(!started.is_error, "{}", text_of(&started));
    let value = json_of(&started);
    assert_eq!(value["kind"], "background");
    assert_eq!(value["cwd"], "/home/user/workspace");
    let id = value["jobId"].as_str().expect("jobId").to_owned();
    let job = wait_job_settled(&jobs, &id).await;
    assert_eq!(job.status, girder_core::JobStatus::Completed);
    let sandbox = std::fs::read_to_string(mock.local_path("/home/user/workspace/bg-job-write.txt"))
        .expect("sandbox write");
    assert_eq!(sandbox, "from-sandbox-bg\n");
    decoy.assert_untouched("bg-job-write.txt", "HOST-DECOY\n");
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_job_output_returns_sandbox_command_output() {
    let _guard = world_lock();
    let decoy = HostWorkspaceDecoy::install(&[("bg-job-read.txt", "HOST-DECOY\n")]);
    let (mock, world, tools, jobs) = install_job_overlay().await;
    world
        .mount
        .fs
        .write_text("/home/user/workspace/bg-job-read.txt", "SANDBOX-BYTES\n")
        .await
        .expect("sandbox seed");
    let bash = tools.get("bash").expect("bash");
    let started = (bash.execute)(
        serde_json::json!({
            "command": "cat bg-job-read.txt",
            "description": "read sandbox marker",
            "run_in_background": true
        }),
        sandbox_ctx(),
    )
    .await
    .expect("background bash");
    assert!(!started.is_error, "{}", text_of(&started));
    let id = json_of(&started)["jobId"]
        .as_str()
        .expect("jobId")
        .to_owned();
    let _ = wait_job_settled(&jobs, &id).await;
    let output = tools.get("job_output").expect("job_output");
    let read = (output.execute)(
        serde_json::json!({"job_id": id, "wait": true, "timeout_ms": 5000}),
        sandbox_ctx(),
    )
    .await
    .expect("job_output");
    let text = text_of(&read);
    assert!(text.contains("SANDBOX-BYTES"), "{text}");
    assert!(!text.contains("HOST-DECOY"), "{text}");
    decoy.assert_untouched("bg-job-read.txt", "HOST-DECOY\n");
    let _ = mock;
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_job_kill_stops_sandbox_process() {
    let _guard = world_lock();
    let decoy = HostWorkspaceDecoy::install(&[]);
    let (mock, world, tools, jobs) = install_job_overlay().await;
    let bash = tools.get("bash").expect("bash");
    let started_at = std::time::Instant::now();
    let started = (bash.execute)(
        serde_json::json!({
            "command": "sleep 8; printf 'survived\\n' > killed-survived.txt",
            "description": "sleep then write",
            "run_in_background": true
        }),
        sandbox_ctx(),
    )
    .await
    .expect("background bash");
    assert!(
        started_at.elapsed() < std::time::Duration::from_secs(3),
        "background ack must not wait for the sandbox command"
    );
    assert!(!started.is_error, "{}", text_of(&started));
    let id = json_of(&started)["jobId"]
        .as_str()
        .expect("jobId")
        .to_owned();
    let kill = tools.get("job_kill").expect("job_kill");
    let killed = (kill.execute)(serde_json::json!({"job_id": id}), sandbox_ctx())
        .await
        .expect("job_kill");
    assert!(!killed.is_error, "{}", text_of(&killed));
    let job = wait_job_settled(&jobs, &id).await;
    assert_eq!(job.status, girder_core::JobStatus::Killed);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !mock
            .local_path("/home/user/workspace/killed-survived.txt")
            .exists(),
        "killed sandbox process must not write its marker"
    );
    decoy.assert_untouched("killed-survived.txt", "");
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_job_output_sees_live_sandbox_output_before_exit() {
    let _guard = world_lock();
    let (_mock, world, tools, jobs) = install_job_overlay().await;
    let bash = tools.get("bash").expect("bash");
    let started = (bash.execute)(
        serde_json::json!({
            "command": "printf 'live-marker\\n'; sleep 8",
            "description": "print then stay alive",
            "run_in_background": true
        }),
        sandbox_ctx(),
    )
    .await
    .expect("background bash");
    assert!(!started.is_error, "{}", text_of(&started));
    let id = json_of(&started)["jobId"]
        .as_str()
        .expect("jobId")
        .to_owned();
    let output = tools.get("job_output").expect("job_output");
    let mut seen = String::new();
    for _ in 0..80 {
        let job = jobs.get(&id).expect("registered");
        assert!(
            !job.is_settled(),
            "job settled before live output was observed: {:?}",
            job.status
        );
        let read = (output.execute)(serde_json::json!({"job_id": id}), sandbox_ctx())
            .await
            .expect("job_output");
        if let Some(chunk) = json_of(&read)["text"].as_str() {
            seen.push_str(chunk);
        }
        if seen.contains("live-marker") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        seen.contains("live-marker"),
        "running sandbox job must publish output before exit: {seen}"
    );
    let live = jobs.get(&id).expect("registered");
    assert!(
        !live.is_settled(),
        "job must still be running after live output: {:?}",
        live.status
    );
    let kill = tools.get("job_kill").expect("job_kill");
    let killed = (kill.execute)(serde_json::json!({"job_id": id}), sandbox_ctx())
        .await
        .expect("job_kill");
    assert!(!killed.is_error, "{}", text_of(&killed));
    let job = wait_job_settled(&jobs, &id).await;
    assert_eq!(job.status, girder_core::JobStatus::Killed);
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_pwsh_runs_in_sandbox_or_refuses_without_host_execution() {
    let _guard = world_lock();
    let decoy = HostWorkspaceDecoy::install(&[("pwsh-world.txt", "HOST-DECOY\n")]);
    let fake = FakePwsh::install();
    let (mock, world, tools, _jobs) = install_job_overlay().await;
    girder_core::register_pwsh_tool(&tools);
    let pwsh = tools.get("pwsh").expect("pwsh");
    let result = (pwsh.execute)(
        serde_json::json!({
            "command": "Write-Output hi",
            "description": "run pwsh"
        }),
        sandbox_ctx(),
    )
    .await
    .expect("pwsh");
    let text = text_of(&result);
    decoy.assert_untouched("pwsh-world.txt", "HOST-DECOY\n");
    if fake.is_some() {
        assert!(!result.is_error, "{text}");
        assert!(text.contains("pwsh-ok"), "{text}");
        let sandbox =
            std::fs::read_to_string(mock.local_path("/home/user/workspace/pwsh-world.txt"))
                .expect("sandbox pwsh marker");
        assert_eq!(sandbox, "pwsh-ran\n");
    } else if result.is_error {
        assert!(
            text.contains("no_pwsh") || text.contains("sandbox") || text.contains("E2B"),
            "{text}"
        );
    }
    drop(fake);
    dispose_world(world).await;
}

#[tokio::test]
async fn host_home_outside_sandbox_roots_stays_on_host() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let host_home = std::env::var("HOME").unwrap_or_else(|_| "/home/jacksonyhe".to_owned());
    assert!(
        !girder_core::e2b::host::reads_sandbox(std::path::Path::new("/home/jacksonyhe")),
        "Host home /home/jacksonyhe must stay on the Host"
    );
    assert!(
        !girder_core::e2b::host::reads_sandbox(std::path::Path::new(&host_home)),
        "process HOME {host_home} must stay on the Host"
    );
    assert!(girder_core::e2b::host::reads_sandbox(std::path::Path::new(
        "/home/user/workspace"
    )));
    assert!(girder_core::e2b::host::reads_sandbox(std::path::Path::new(
        "/home/user"
    )));

    let shelf = std::path::PathBuf::from(&host_home)
        .join(format!(".girder-e2b-host-home-{}", std::process::id()));
    let skill_dir = shelf.join("hosthome");
    std::fs::create_dir_all(&skill_dir).expect("host skill dir");
    let skill_path = skill_dir.join("SKILL.md");
    std::fs::write(
        &skill_path,
        "---\nname: hosthome\ndescription: HOST-HOME-SKILL-MARKER\n---\nHost home skill.\n",
    )
    .expect("host skill");
    let host_file = shelf.join("host-only.txt");
    std::fs::write(&host_file, "HOST-HOME-FILE-MARKER\n").expect("host file");

    let host_read = girder_core::e2b::tool_io::read_to_string(&host_file).await;
    assert!(
        host_read
            .as_ref()
            .map(|text| text != "HOST-HOME-FILE-MARKER\n")
            .unwrap_or(true),
        "model tool_io must not read a Host-home path from the Host: {host_read:?}"
    );

    let roots = vec![girder_core::SkillRoot {
        path: shelf.clone(),
        source: "custom",
        layer: 400,
    }];
    let registry = girder_core::skill::catalog::load_skill_registry_async(roots).await;
    let loaded = registry.load("hosthome").await.expect("host skill load");
    assert!(
        loaded
            .summary
            .description
            .contains("HOST-HOME-SKILL-MARKER"),
        "{}",
        loaded.summary.description
    );

    let _ = std::fs::remove_dir_all(&shelf);
    dispose_world(world).await;
}

#[tokio::test]
async fn read_host_attachment_under_e2b_returns_attachment_bytes() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let objects = girder_core::attachment::environment_root()
        .join("objects")
        .join("e2")
        .join(format!("e2b-attachment-{}", std::process::id()));
    std::fs::create_dir_all(objects.parent().expect("shard")).expect("objects");
    std::fs::write(&objects, "ATTACHMENT-BYTES-MARKER\n").expect("attachment");
    let canonical = std::fs::canonicalize(&objects).expect("canonical attachment");

    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let read = tools.get("read").expect("read");
    let result = (read.execute)(
        serde_json::json!({"file_path": canonical.to_string_lossy()}),
        dummy_ctx(),
    )
    .await
    .expect("read");
    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(text.contains("ATTACHMENT-BYTES-MARKER"), "{text}");

    let _ = std::fs::remove_file(&canonical);
    dispose_world(world).await;
}

#[tokio::test]
async fn sandbox_glob_orders_by_sandbox_mtime() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/older.txt", "older\n")
        .await
        .expect("older");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/newer.txt", "newer\n")
        .await
        .expect("newer");
    set_mtime(
        &mock.local_path("/home/user/workspace/older.txt"),
        1_600_000_000,
    );
    set_mtime(
        &mock.local_path("/home/user/workspace/newer.txt"),
        1_700_000_000,
    );
    let host_older = write_host_decoy("/home/user/workspace/older.txt", b"host-older\n");
    let host_newer = write_host_decoy("/home/user/workspace/newer.txt", b"host-newer\n");
    if host_older.created_file {
        set_mtime(
            std::path::Path::new("/home/user/workspace/older.txt"),
            1_800_000_000,
        );
    }
    if host_newer.created_file {
        set_mtime(
            std::path::Path::new("/home/user/workspace/newer.txt"),
            1_500_000_000,
        );
    }

    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let glob = tools.get("glob").expect("glob");
    let result = (glob.execute)(serde_json::json!({"pattern":"*.txt"}), dummy_ctx())
        .await
        .expect("glob");
    let text = text_of(&result);
    let newer = text.find("newer.txt").expect("newer");
    let older = text.find("older.txt").expect("older");
    assert!(
        newer < older,
        "sandbox glob must list newest sandbox mtime first: {text}"
    );

    drop(host_older);
    drop(host_newer);
    dispose_world(world).await;
}

#[tokio::test]
async fn lsp_registry_omits_server_absent_from_sandbox_path() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let registry = girder_core::discover_lsp_registry(std::path::Path::new("/home/user/workspace"));
    let names = registry.names();
    let missing: Vec<_> = ["pyright-langserver", "typescript-language-server", "clangd"]
        .into_iter()
        .filter(|name| !which_on_path(name))
        .collect();
    assert!(
        !missing.is_empty(),
        "need at least one language server absent from PATH to prove sandbox discovery"
    );
    for absent in missing {
        assert!(
            !names.iter().any(|name| name == absent),
            "sandbox PATH lacks {absent}: {names:?}"
        );
    }
    for present in ["rust-analyzer", "gopls"] {
        if which_on_path(present) {
            assert!(
                names.iter().any(|name| name == present),
                "sandbox PATH has {present}: {names:?}"
            );
        }
    }
    dispose_world(world).await;
}

#[tokio::test]
async fn acp_new_session_keeps_remote_cwd_spelling() {
    let _guard = world_lock();
    let host_cwd = std::path::Path::new("/home/user/workspace");
    let created_host_cwd = if host_cwd.exists() {
        false
    } else {
        std::fs::create_dir_all(host_cwd).is_ok()
    };

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    assert_eq!(
        acp_listed_cwd(),
        "/home/user/workspace",
        "ACP session cwd must keep the remote spelling"
    );
    dispose_world(world).await;
    if created_host_cwd {
        let _ = std::fs::remove_dir(host_cwd);
        let _ = std::fs::remove_dir("/home/user");
    }

    let remote_cwd =
        std::env::temp_dir().join(format!("girder-e2b-acp-remote-{}", std::process::id()));
    let real_cwd = std::env::temp_dir().join(format!("girder-e2b-acp-real-{}", std::process::id()));
    let _ = std::fs::remove_file(&remote_cwd);
    let _ = std::fs::remove_dir_all(&remote_cwd);
    let _ = std::fs::remove_dir_all(&real_cwd);
    std::fs::create_dir_all(real_cwd.join(".dsh-e2b")).expect("realpath");
    std::os::unix::fs::symlink(&real_cwd, &remote_cwd).expect("host symlink");
    let mock = MockE2B::start();
    let mut config = config_for(&mock);
    config.cwd = remote_cwd.to_string_lossy().into_owned();
    let world = girder_core::e2b::install_config(config)
        .await
        .expect("install custom cwd");
    let listed = acp_listed_cwd();
    let host_real = std::fs::canonicalize(&remote_cwd).expect("host realpath");
    assert_eq!(listed, remote_cwd.to_string_lossy());
    assert_ne!(
        listed,
        host_real.to_string_lossy(),
        "ACP must not rewrite the remote cwd to the Host realpath"
    );
    dispose_world(world).await;
    let _ = std::fs::remove_file(&remote_cwd);
    let _ = std::fs::remove_dir_all(&real_cwd);
}

fn acp_listed_cwd() -> String {
    let server = girder_core::bridge::AcpServer::new();
    let created = server
        .handle(
            "session/new",
            &serde_json::json!({ "cwd": "/tmp/host-acp-cwd" }),
        )
        .expect("new");
    let id = created["sessionId"].as_str().expect("id").to_owned();
    server
        .handle("session/close", &serde_json::json!({ "sessionId": id }))
        .expect("close");
    let listed = server
        .handle("session/list", &serde_json::json!({}))
        .expect("list");
    listed["sessions"]
        .as_array()
        .and_then(|sessions| {
            sessions
                .iter()
                .find(|session| session["sessionId"] == id)
                .and_then(|session| session["cwd"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn startup_discovery_loads_workspace_skill_from_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .make_dir("/home/user/workspace/.dsh/skills/startup")
        .await
        .expect("dir");
    world
        .mount
        .fs
        .write_text(
            "/home/user/workspace/.dsh/skills/startup/SKILL.md",
            "---\nname: startupskill\ndescription: SANDBOX-STARTUP-SKILL\n---\nStartup.\n",
        )
        .await
        .expect("skill");
    let _ = write_host_decoy(
        "/home/user/workspace/.dsh/skills/startup/SKILL.md",
        b"---\nname: startupskill\ndescription: HOST-STARTUP-DECOY\n---\nHost.\n",
    );
    let workspace =
        girder_core::e2b_execution_cwd(std::path::Path::new("/data/workspace/github/girder"));
    assert_eq!(workspace, std::path::PathBuf::from("/home/user/workspace"));
    let homes = girder_core::SkillHomes::resolve(
        std::env::var("GIRDER_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
        std::env::var("GIRDER_AGENTS_HOME").ok().as_deref(),
        std::env::var("GIRDER_BUNDLED_SKILL_DIR").ok().as_deref(),
        std::env::var("GIRDER_SKILL_DIRS").ok().as_deref(),
    );
    let registry = girder_core::load_skill_registry(&girder_core::skill_roots(&workspace, &homes));
    let loaded = registry.load("startupskill").await.expect("startup skill");
    assert!(
        loaded.summary.description.contains("SANDBOX-STARTUP-SKILL"),
        "{}",
        loaded.summary.description
    );
    assert!(
        !loaded.summary.description.contains("HOST-STARTUP-DECOY"),
        "{}",
        loaded.summary.description
    );
    dispose_world(world).await;
}

fn set_mtime(path: &std::path::Path, secs: u64) {
    let file = std::fs::File::open(path).expect("mtime file");
    file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .expect("set mtime");
}

fn which_on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let candidate = dir.join(program);
                candidate.is_file()
            })
        })
        .unwrap_or(false)
}

#[tokio::test]
async fn host_private_write_and_exists_stay_off_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    assert_eq!(world.sandbox_home, "/home/user");

    world.mount.fs.make_dir("/etc").await.expect("sandbox /etc");
    let etc_file = format!("/etc/girder-e2b-tool-io-{}", std::process::id());
    girder_core::e2b::tool_io::write_text(std::path::Path::new(&etc_file), "MODEL-ETC-WRITE\n")
        .await
        .expect("sandbox /etc write");
    assert_eq!(
        std::fs::read_to_string(mock.local_path(&etc_file)).expect("sandbox /etc bytes"),
        "MODEL-ETC-WRITE\n"
    );
    assert!(
        !std::path::Path::new(&etc_file).exists(),
        "model tool_io must not write /etc on the Host"
    );
    assert!(girder_core::e2b::tool_io::exists(std::path::Path::new(&etc_file)).await);
    assert!(girder_core::e2b::tool_io::exists_blocking(
        std::path::Path::new(&etc_file)
    ));

    let attachment = girder_core::attachment::environment_root()
        .join("objects")
        .join("e2")
        .join(format!("e2b-host-io-{}", std::process::id()));
    std::fs::create_dir_all(attachment.parent().expect("shard")).expect("objects");
    std::fs::write(&attachment, "ATTACHMENT-EXISTS\n").expect("attachment");
    let attachment_spelling = attachment.to_string_lossy().into_owned();
    assert!(girder_core::e2b::tool_io::exists(&attachment).await);
    assert!(girder_core::e2b::tool_io::exists_blocking(&attachment));
    assert!(
        !mock.local_path(&attachment_spelling).exists(),
        "Host attachment exists must not observe a sandbox mapping"
    );

    let sandbox_path = std::path::Path::new("/home/user/workspace/sandbox-io.txt");
    girder_core::e2b::tool_io::write_text(sandbox_path, "SANDBOX-WRITE\n")
        .await
        .expect("sandbox write");
    assert_eq!(
        std::fs::read_to_string(mock.local_path("/home/user/workspace/sandbox-io.txt"))
            .expect("sandbox bytes"),
        "SANDBOX-WRITE\n"
    );
    assert!(girder_core::e2b::tool_io::exists(sandbox_path).await);
    assert!(
        !std::path::Path::new("/home/user/workspace/sandbox-io.txt").exists()
            || std::fs::read_to_string("/home/user/workspace/sandbox-io.txt")
                .ok()
                .as_deref()
                != Some("SANDBOX-WRITE\n"),
        "sandbox write must land in the sandbox"
    );

    let listed = girder_core::e2b::tool_io::list_dir(std::path::Path::new("/etc"))
        .await
        .expect("sandbox /etc list");
    let etc_name = std::path::Path::new(&etc_file)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("etc name");
    assert!(listed.iter().any(|name| name == etc_name), "{listed:?}");

    let _ = std::fs::remove_file(&attachment);
    dispose_world(world).await;
}

fn full_access_ctx() -> girder_core::ToolRunContext {
    let mut ctx = dummy_ctx().in_workspace("/home/user/workspace");
    let mut state = girder_core::PermissionState::default();
    state.set_knobs(girder_core::Knobs::unrestricted());
    ctx.permissions = Some(std::sync::Arc::new(state));
    ctx
}

const TINY_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 252, 207, 192, 80, 15, 0, 4,
    133, 1, 128, 132, 169, 140, 33, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

#[tokio::test]
async fn full_access_etc_read_write_stays_in_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world.mount.fs.make_dir("/etc").await.expect("sandbox /etc");
    world
        .mount
        .fs
        .write_text("/etc/passwd", "SANDBOX-PASSWD-MARKER\n")
        .await
        .expect("sandbox passwd");
    let host_passwd = std::fs::read_to_string("/etc/passwd").expect("host passwd");
    assert!(
        host_passwd.contains("root:"),
        "Host decoy /etc/passwd must stay the real Host file"
    );

    let tools = girder_core::ToolRegistry::new();
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let read = tools.get("read").expect("read");
    let read_result = (read.execute)(
        serde_json::json!({"file_path": "/etc/passwd"}),
        full_access_ctx(),
    )
    .await
    .expect("read");
    let read_text = text_of(&read_result);
    assert!(!read_result.is_error, "{read_text}");
    assert!(read_text.contains("SANDBOX-PASSWD-MARKER"), "{read_text}");
    assert!(
        !read_text.contains("root:"),
        "full-access read of /etc/passwd must not return Host bytes: {read_text}"
    );

    let write_name = format!("/etc/girder-e2b-model-{}", std::process::id());
    let write = tools.get("write").expect("write");
    let write_result = (write.execute)(
        serde_json::json!({"file_path": write_name, "content": "SANDBOX-ETC-WRITE\n"}),
        full_access_ctx(),
    )
    .await
    .expect("write");
    assert!(!write_result.is_error, "{write_result:?}");
    assert_eq!(
        std::fs::read_to_string(mock.local_path(&write_name)).expect("sandbox write"),
        "SANDBOX-ETC-WRITE\n"
    );
    assert!(
        !std::path::Path::new(&write_name).exists(),
        "full-access write must not create a Host /etc file"
    );
    assert_eq!(
        girder_core::e2b::tool_io::read_to_string(std::path::Path::new("/etc/passwd"))
            .await
            .expect("tool_io passwd"),
        "SANDBOX-PASSWD-MARKER\n"
    );
    assert!(
        girder_core::e2b::tool_io::mtime_nanos(std::path::Path::new("/etc/passwd")).await > 0,
        "tool_io mtime of /etc/passwd must come from the sandbox"
    );
    dispose_world(world).await;
}

#[tokio::test]
async fn read_image_uses_sandbox_or_host_attachment_bytes() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_bytes("/home/user/workspace/shot.png", TINY_PNG)
        .await
        .expect("sandbox image");
    let host_decoy = std::path::PathBuf::from("/data/workspace/github/girder/target/shot.png");
    std::fs::write(&host_decoy, b"HOST-DECOY-NOT-IMAGE").expect("host decoy");

    let store_dir = std::env::temp_dir().join(format!("girder-e2b-images-{}", std::process::id()));
    let images = std::sync::Arc::new(
        girder_core::AttachmentFileStore::open(&store_dir).expect("image store"),
    );
    let tools = girder_core::ToolRegistry::new();
    girder_core::fs::model_tools::register_model_tools(
        &tools,
        std::path::PathBuf::from("/data/workspace/github/girder/target"),
        images,
    );
    let read_image = tools.get("read_image").expect("read_image");
    let sandbox_result = (read_image.execute)(
        serde_json::json!({"file_path": "shot.png"}),
        dummy_ctx().in_workspace("/home/user/workspace"),
    )
    .await
    .expect("sandbox image");
    let sandbox_text = text_of(&sandbox_result);
    assert!(!sandbox_result.is_error, "{sandbox_text}");
    assert!(sandbox_text.contains("image/png"), "{sandbox_text}");

    let objects = girder_core::attachment::environment_root()
        .join("objects")
        .join("e2")
        .join(format!("e2b-image-{}.png", std::process::id()));
    std::fs::create_dir_all(objects.parent().expect("shard")).expect("objects");
    std::fs::write(&objects, TINY_PNG).expect("attachment image");
    let canonical = std::fs::canonicalize(&objects).expect("canonical attachment");
    let sandbox_decoy = mock.local_path(&canonical.to_string_lossy());
    if let Some(parent) = sandbox_decoy.parent() {
        std::fs::create_dir_all(parent).expect("sandbox decoy dir");
    }
    std::fs::write(&sandbox_decoy, b"SANDBOX-DECOY-NOT-IMAGE").expect("sandbox decoy");

    let attachment_result = (read_image.execute)(
        serde_json::json!({"file_path": canonical.to_string_lossy()}),
        dummy_ctx().in_workspace("/home/user/workspace"),
    )
    .await
    .expect("attachment image");
    let attachment_text = text_of(&attachment_result);
    assert!(!attachment_result.is_error, "{attachment_text}");
    assert!(attachment_text.contains("image/png"), "{attachment_text}");

    let _ = std::fs::remove_file(&host_decoy);
    let _ = std::fs::remove_file(&canonical);
    let _ = std::fs::remove_dir_all(&store_dir);
    dispose_world(world).await;
}

#[tokio::test]
async fn sdk_working_directory_keeps_remote_cwd_spelling() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let server = girder_core::bridge::SdkServer::new();
    server
        .handle(
            "initialize",
            &serde_json::json!({
                "cwd": "/home/user/workspace",
                "provider": "deepseek",
                "model": "test-model"
            }),
        )
        .expect("init");
    let initial = server
        .handle(
            "session/working-directory/get",
            &serde_json::json!({ "sessionId": "e2b-sdk-cwd" }),
        )
        .expect("get");
    assert_eq!(initial["cwd"], "/home/user/workspace");
    dispose_world(world).await;

    let remote_cwd =
        std::env::temp_dir().join(format!("girder-e2b-sdk-remote-{}", std::process::id()));
    let real_cwd = std::env::temp_dir().join(format!("girder-e2b-sdk-real-{}", std::process::id()));
    let _ = std::fs::remove_file(&remote_cwd);
    let _ = std::fs::remove_dir_all(&remote_cwd);
    let _ = std::fs::remove_dir_all(&real_cwd);
    std::fs::create_dir_all(&real_cwd).expect("realpath");
    std::os::unix::fs::symlink(&real_cwd, &remote_cwd).expect("host symlink");
    let mock = MockE2B::start();
    let mut config = config_for(&mock);
    config.cwd = remote_cwd.to_string_lossy().into_owned();
    let world = girder_core::e2b::install_config(config)
        .await
        .expect("install custom cwd");
    let server = girder_core::bridge::SdkServer::new();
    server
        .handle(
            "initialize",
            &serde_json::json!({
                "cwd": remote_cwd.to_string_lossy(),
                "provider": "deepseek",
                "model": "test-model"
            }),
        )
        .expect("init custom");
    let listed = server
        .handle(
            "session/working-directory/get",
            &serde_json::json!({ "sessionId": "e2b-sdk-symlink" }),
        )
        .expect("get custom");
    let host_real = std::fs::canonicalize(&remote_cwd).expect("host realpath");
    assert_eq!(listed["cwd"], remote_cwd.to_string_lossy().as_ref());
    assert_ne!(
        listed["cwd"],
        host_real.to_string_lossy().as_ref(),
        "SDK must not rewrite the remote cwd to the Host realpath"
    );
    dispose_world(world).await;
    let _ = std::fs::remove_file(&remote_cwd);
    let _ = std::fs::remove_dir_all(&real_cwd);
}

#[tokio::test]
async fn workflow_script_writes_sandbox_not_host_decoy() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let host_workspace = std::path::PathBuf::from("/data/workspace/github/girder/target");
    let host_decoy = host_workspace.join(format!("e2b-workflow-decoy-{}", std::process::id()));
    std::fs::write(&host_decoy, "HOST-WORKFLOW-DECOY\n").expect("host decoy");
    let sandbox_name = format!("e2b-workflow-out-{}.txt", std::process::id());
    let registry = girder_core::WorkflowRegistry::with_engine(std::sync::Arc::new(
        girder_core::NodeScriptEngine::new(&host_workspace),
    ));
    let script = format!(
        "require('fs').writeFileSync({sandbox_name:?}, 'SANDBOX-WORKFLOW\\n'); process.stdout.write('ok')"
    );
    let request = girder_core::WorkflowStartRequest::new(script, "sandbox-write").expect("request");
    let outcome = registry
        .start(
            girder_core::RunId::new("e2b-workflow").expect("id"),
            request,
            1,
        )
        .await;
    match outcome {
        Ok(run) => {
            let result = run.result.expect("result");
            assert_eq!(result["stdout"], "ok");
        }
        Err(error) => panic!("workflow must run in the sandbox: {error}"),
    }
    assert_eq!(
        std::fs::read_to_string(mock.local_path(&format!("/home/user/workspace/{sandbox_name}")))
            .expect("sandbox workflow file"),
        "SANDBOX-WORKFLOW\n"
    );
    assert!(
        !host_workspace.join(&sandbox_name).exists(),
        "workflow must not write the Host directory that shares the engine workspace spelling"
    );
    assert_eq!(
        std::fs::read_to_string(&host_decoy).expect("decoy"),
        "HOST-WORKFLOW-DECOY\n"
    );
    let _ = std::fs::remove_file(&host_decoy);
    dispose_world(world).await;
}

#[tokio::test]
async fn mcp_stdio_under_e2b_does_not_spawn_on_the_host() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    let marker = std::env::temp_dir().join(format!("girder-e2b-mcp-marker-{}", std::process::id()));
    let script = std::env::temp_dir().join(format!("girder-e2b-mcp-server-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    std::fs::write(
        &script,
        format!(
            "#!/bin/bash\necho HOST-MCP-STARTED > {}\nsleep 30\n",
            marker.display()
        ),
    )
    .expect("script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&script).expect("meta").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("chmod");
    }
    let host_cwd = std::env::temp_dir();
    let transport =
        girder_core::McpSubprocess::new(script.to_string_lossy().into_owned(), Vec::new())
            .with_current_dir(&host_cwd);
    let started = girder_core::McpTransport::start(&transport).await;
    assert!(
        started.is_err(),
        "E2B MCP stdio must fail closed or stay in the sandbox"
    );
    let error = started.expect_err("fail closed").to_string();
    assert!(
        error.contains("E2B") || error.contains("Host"),
        "fail-closed error must be clear: {error}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !marker.exists(),
        "MCP stdio must not start a Host process when E2B is selected"
    );

    let server = girder_core::bridge::AcpServer::new();
    let created = server.handle(
        "session/new",
        &serde_json::json!({
            "cwd": "/home/user/workspace",
            "mcpServers": [{
                "name": "decoy",
                "command": script.to_string_lossy(),
                "args": [],
                "env": []
            }]
        }),
    );
    assert!(
        created.is_err(),
        "ACP must not start Host MCP stdio: {created:?}"
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(
        !marker.exists(),
        "ACP MCP stdio must not start a Host process against the remote cwd"
    );

    let _ = std::fs::remove_file(&script);
    let _ = std::fs::remove_file(&marker);
    dispose_world(world).await;
}

#[tokio::test]
async fn e2b_bash_workdir_etc_stays_in_sandbox() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world.mount.fs.make_dir("/etc").await.expect("sandbox /etc");
    let tools = girder_core::ToolRegistry::new();
    tools.register(girder_core::bash_tool(girder_core::PathPolicy::new(
        "/home/user/workspace",
    )));
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from("/home/user/workspace"));
    let bash = tools.get("bash").expect("bash");
    let result = (bash.execute)(
        serde_json::json!({
            "command": "pwd",
            "description": "print workdir",
            "workdir": "/etc"
        }),
        full_access_ctx(),
    )
    .await
    .expect("bash");
    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.contains("/etc"),
        "full-access bash workdir=/etc must stay /etc, got {text}"
    );
    assert!(
        !text.contains("/home/user/workspace"),
        "workdir=/etc must not become the remote cwd: {text}"
    );
    let value = json_of(&result);
    assert_eq!(value["cwd"], "/etc", "{value}");
    assert_eq!(
        girder_core::e2b::tool_io::execution_path(std::path::Path::new("/etc")),
        std::path::PathBuf::from("/etc")
    );
    dispose_world(world).await;
    let _ = mock;
}

#[tokio::test]
async fn e2b_run_code_reads_sandbox_bytes_not_host_decoy() {
    let _guard = world_lock();
    let cwd = format!("/tmp/girder-e2b-runcode-{}", std::process::id());
    let marker = format!("{cwd}/marker.txt");
    std::fs::create_dir_all(&cwd).expect("host decoy dir");
    std::fs::write(&marker, "HOST-DECOY\n").expect("host decoy");

    let mock = MockE2B::start();
    let mut config = config_for(&mock);
    config.cwd = cwd.clone();
    config.timeout_ms = 60_000.0;
    let world = girder_core::e2b::install_config(config)
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text(&marker, "SANDBOX-BYTES\n")
        .await
        .expect("sandbox marker");

    let tools = std::sync::Arc::new(girder_core::ToolRegistry::new());
    girder_core::register_run_code_tool(&tools);
    let tool = tools.get("run_code").expect("run_code");
    let mut ctx = dummy_ctx().in_workspace(cwd.clone());
    ctx.cwd = Some(std::path::PathBuf::from(&cwd));
    let result = (tool.execute)(
        serde_json::json!({
            "description": "read workspace marker",
            "code": format!(
                "const fs = await import('node:fs'); return fs.readFileSync({marker:?}, 'utf8');"
            )
        }),
        ctx,
    )
    .await
    .expect("run_code");
    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.contains("SANDBOX-BYTES"),
        "run_code must see sandbox bytes: {text}"
    );
    assert!(
        !text.contains("HOST-DECOY"),
        "run_code must not read the Host decoy: {text}"
    );
    assert_eq!(
        std::fs::read_to_string(&marker).expect("host decoy still present"),
        "HOST-DECOY\n"
    );

    dispose_world(world).await;
    let _ = std::fs::remove_file(&marker);
    let _ = std::fs::remove_dir(&cwd);
    let _ = mock;
}

#[tokio::test]
async fn e2b_initialize_default_uses_remote_cwd_not_host_documents() {
    let _guard = world_lock();
    let documents =
        std::env::temp_dir().join(format!("girder-e2b-documents-{}", std::process::id()));
    let host_default = documents.join("deepseek-harness").join("default-workspace");
    let _ = std::fs::remove_dir_all(&documents);
    std::fs::create_dir_all(&documents).expect("documents");

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/workspace/marker.txt", "SANDBOX-BYTES\n")
        .await
        .expect("sandbox marker");

    let workspaces = std::sync::Arc::new(girder_core::WorkspaceRegistry::new());
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::register_initialize_default_with_sessions(
        &mut registry,
        &workspaces,
        std::sync::Arc::new(girder_core::ConfiguredDocuments::new(documents.clone())),
        None,
        None,
    );
    let page = registry
        .dispatch(
            "workspace",
            "initializeDefault",
            girder_core::RemoteCall {
                args: serde_json::json!({}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("initializeDefault");
    assert_eq!(page["workspace"]["path"], "/home/user/workspace", "{page}");
    assert!(
        !host_default.exists(),
        "E2B initializeDefault must not create the Host Documents default directory"
    );
    assert!(
        world
            .mount
            .fs
            .exists("/home/user/workspace")
            .await
            .expect("sandbox cwd"),
        "remote cwd must exist in the sandbox"
    );

    let sessions_dir = documents.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions");
    let catalog: std::sync::Arc<dyn girder_core::SessionCatalog> =
        std::sync::Arc::new(girder_core::DirectoryCatalog::new(sessions_dir));
    let places = std::sync::Arc::new(std::sync::Mutex::new(
        girder_core::session::workspace::Index::new(),
    ));
    girder_core::bind_session_places(&mut registry, &catalog, &places, Some(&workspaces), None);
    let created = registry
        .dispatch(
            "session",
            "create",
            girder_core::RemoteCall {
                args: serde_json::json!({
                    "workspaceId": page["workspace"]["workspaceId"]
                }),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("session.create");
    let session_id = created["sessionId"].as_str().expect("sessionId");
    let header = catalog.session_header(session_id).expect("header");
    assert_eq!(
        header.cwd.as_deref(),
        Some("/home/user/workspace"),
        "{header:?}"
    );

    std::fs::create_dir_all(&host_default).expect("host documents decoy dir");
    std::fs::write(host_default.join("marker.txt"), "HOST-DOCUMENTS-DECOY\n")
        .expect("host documents decoy");

    let workspace_path = page["workspace"]["path"]
        .as_str()
        .expect("workspace path")
        .to_owned();
    let tools = girder_core::ToolRegistry::new();
    tools.register(girder_core::read_tool(std::path::PathBuf::from(
        &workspace_path,
    )));
    girder_core::e2b::host::overlay_tools(&tools, std::path::PathBuf::from(&workspace_path));
    let read = tools.get("read").expect("read");
    let mut ctx = dummy_ctx().in_workspace(workspace_path.clone());
    ctx.cwd = Some(std::path::PathBuf::from(&workspace_path));
    let result = (read.execute)(serde_json::json!({"file_path": "marker.txt"}), ctx)
        .await
        .expect("read");
    let text = text_of(&result);
    assert!(!result.is_error, "{text}");
    assert!(
        text.contains("SANDBOX-BYTES"),
        "relative read must see sandbox bytes: {text}"
    );
    assert!(
        !text.contains("HOST-DOCUMENTS-DECOY"),
        "relative read must not see the Host Documents decoy: {text}"
    );

    dispose_world(world).await;
    let _ = std::fs::remove_dir_all(&documents);
    let _ = mock;
}

async fn chmod_sandbox(world: &girder_core::e2b::HostWorld, path: &str) {
    world
        .mount
        .subprocess
        .run_control(&format!("chmod 755 -- {path}"))
        .await
        .expect("chmod sandbox executable");
}

fn config_with_cwd(mock: &MockE2B, cwd: &str) -> Config {
    Config {
        cwd: cwd.to_owned(),
        ..config_for(mock)
    }
}

#[tokio::test]
async fn e2b_terminal_shells_lists_sandbox_shell_not_host_only() {
    let _guard = world_lock();
    let host_only = format!("/tmp/girder-e2b-host-only-shell-{}", std::process::id());
    std::fs::write(&host_only, "#!/bin/sh\necho HOST-ONLY-SHELL\n").expect("host-only shell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = std::fs::metadata(&host_only).expect("meta").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&host_only, permissions).expect("chmod host-only");
    }

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/sandbox-sh", "#!/bin/sh\necho SANDBOX-SHELL\n")
        .await
        .expect("sandbox shell");
    chmod_sandbox(&world, "/home/user/sandbox-sh").await;
    world.mount.fs.make_dir("/etc").await.expect("sandbox /etc");
    world
        .mount
        .fs
        .write_text("/etc/shells", "/home/user/sandbox-sh\n/bin/bash\n")
        .await
        .expect("sandbox shells file");

    let mut registry = girder_core::RemoteRegistry::new();
    let terminals = std::sync::Arc::new(girder_core::TerminalRegistry::new());
    let launcher: std::sync::Arc<dyn girder_core::TerminalLauncher> = world.terminal_launcher();
    girder_core::register_terminal_rpc_methods(&mut registry, &terminals, &launcher);
    let shells = registry
        .dispatch(
            "terminal",
            "shells",
            girder_core::RemoteCall {
                args: serde_json::json!({}),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("terminal.shells");
    let listed: Vec<String> = shells
        .as_array()
        .expect("shell array")
        .iter()
        .filter_map(|entry| entry["path"].as_str().map(ToOwned::to_owned))
        .collect();
    assert!(
        listed.iter().any(|path| path == "/home/user/sandbox-sh"
            || path.ends_with("/bash")
            || path.ends_with("/sh")),
        "terminal.shells must list a sandbox shell: {listed:?}"
    );
    assert!(
        listed.iter().any(|path| path == "/home/user/sandbox-sh"),
        "sandbox-only shell must be listed: {listed:?}"
    );
    assert!(
        !listed.iter().any(|path| path == &host_only),
        "Host-only shell must not be listed: {listed:?}"
    );

    dispose_world(world).await;
    let _ = std::fs::remove_file(&host_only);
    let _ = mock;
}

#[tokio::test]
async fn e2b_terminal_create_without_shell_starts_sandbox_shell() {
    let _guard = world_lock();
    let host_only = format!(
        "/tmp/girder-e2b-host-only-create-shell-{}",
        std::process::id()
    );
    std::fs::write(&host_only, "#!/bin/sh\necho HOST-ONLY-SHELL\n").expect("host-only shell");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = std::fs::metadata(&host_only).expect("meta").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&host_only, permissions).expect("chmod host-only");
    }

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/user/sandbox-sh", "#!/bin/sh\necho SANDBOX-SHELL\n")
        .await
        .expect("sandbox shell");
    chmod_sandbox(&world, "/home/user/sandbox-sh").await;
    world.mount.fs.make_dir("/etc").await.expect("sandbox /etc");
    world
        .mount
        .fs
        .write_text("/etc/shells", "/home/user/sandbox-sh\n/bin/bash\n")
        .await
        .expect("sandbox shells file");

    let mut registry = girder_core::RemoteRegistry::new();
    let terminals = std::sync::Arc::new(girder_core::TerminalRegistry::new());
    let launcher: std::sync::Arc<dyn girder_core::TerminalLauncher> = world.terminal_launcher();
    girder_core::register_terminal_rpc_methods(&mut registry, &terminals, &launcher);
    let created = registry
        .dispatch(
            "terminal",
            "create",
            girder_core::RemoteCall {
                args: serde_json::json!({ "id": "e2b-default-shell" }),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("terminal.create");
    let path = created["shell"]["path"].as_str().expect("shell path");
    assert_ne!(path, host_only, "{created}");
    assert!(
        path == "/home/user/sandbox-sh" || path.ends_with("/bash") || path.ends_with("/sh"),
        "default terminal.create must start a sandbox shell: {created}"
    );
    assert!(
        world
            .mount
            .subprocess
            .resolve_executable(path, None)
            .await
            .is_ok(),
        "launched shell must resolve in the sandbox: {path}"
    );
    let refused = registry
        .dispatch(
            "terminal",
            "create",
            girder_core::RemoteCall {
                args: serde_json::json!({
                    "id": "e2b-host-only-shell",
                    "shell": host_only,
                }),
                peer: "test".to_owned(),
            },
        )
        .await;
    assert!(
        refused.is_err(),
        "Host-only shell must not launch: {refused:?}"
    );

    let _ = registry
        .dispatch(
            "terminal",
            "close",
            girder_core::RemoteCall {
                args: serde_json::json!({ "id": "e2b-default-shell" }),
                peer: "test".to_owned(),
            },
        )
        .await;

    dispose_world(world).await;
    let _ = std::fs::remove_file(&host_only);
    let _ = mock;
}

#[tokio::test]
async fn e2b_skills_list_without_session_cwd_uses_remote_cwd() {
    let _guard = world_lock();
    let host_default = std::env::temp_dir().join(format!(
        "girder-e2b-skills-host-default-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&host_default);
    std::fs::create_dir_all(host_default.join(".dsh/skills/host-only")).expect("host skill dir");
    std::fs::write(
        host_default.join(".dsh/skills/host-only/SKILL.md"),
        "---\nname: host-only\ndescription: HOST-DEFAULT-SKILL\n---\nHost.\n",
    )
    .expect("host skill");

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .make_dir("/home/user/workspace/.dsh/skills/remote-default")
        .await
        .expect("sandbox skill dir");
    world
        .mount
        .fs
        .write_text(
            "/home/user/workspace/.dsh/skills/remote-default/SKILL.md",
            "---\nname: remote-default\ndescription: SANDBOX-DEFAULT-SKILL\n---\nSandbox.\n",
        )
        .await
        .expect("sandbox skill");

    let sessions =
        girder_core::skill::skill_final::FixedSessions::new().with_session("sess-no-cwd", None);
    let host = girder_core::skill::skill_final::FilesystemHost::new(
        std::sync::Arc::new(sessions),
        host_default.to_string_lossy().into_owned(),
    )
    .with_roots(girder_core::skill::skill_final::RootConfig {
        include_defaults: true,
        ..girder_core::skill::skill_final::RootConfig::default()
    });
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::skill::skill_final::register_skill_methods(
        &mut registry,
        std::sync::Arc::new(host),
    );
    let page = registry
        .dispatch(
            "skills",
            "list",
            girder_core::RemoteCall {
                args: serde_json::json!({ "sessionId": "sess-no-cwd" }),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("skills.list");
    let names: Vec<String> = page["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .filter_map(|entry| entry["name"].as_str().map(ToOwned::to_owned))
        .collect();
    assert!(
        names.iter().any(|name| name == "remote-default"),
        "skills.list without session cwd must use remote cwd: {page}"
    );
    assert!(
        !names.iter().any(|name| name == "host-only"),
        "skills.list must not use the Host default directory: {page}"
    );

    dispose_world(world).await;
    let _ = std::fs::remove_dir_all(&host_default);
    let _ = mock;
}

#[tokio::test]
async fn e2b_skills_list_keeps_sandbox_path_despite_host_symlink() {
    let _guard = world_lock();
    let cwd = format!("/tmp/girder-e2b-skill-path-{}", std::process::id());
    let skill_rel = ".dsh/skills/demo/SKILL.md";
    let skill_path = format!("{cwd}/{skill_rel}");
    let decoy_dir =
        std::env::temp_dir().join(format!("girder-e2b-skill-decoy-{}", std::process::id()));
    let decoy_file = decoy_dir.join("SKILL.md");
    let _ = std::fs::remove_dir_all(&decoy_dir);
    std::fs::create_dir_all(&decoy_dir).expect("decoy dir");
    std::fs::write(
        &decoy_file,
        "---\nname: demo\ndescription: HOST-SYMLINK-DECOY\n---\nHost.\n",
    )
    .expect("decoy skill");
    let _ = std::fs::remove_file(&skill_path);
    if let Some(parent) = std::path::Path::new(&skill_path).parent() {
        std::fs::create_dir_all(parent).expect("host skill parents");
    }
    std::os::unix::fs::symlink(&decoy_file, &skill_path).expect("host symlink");

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_with_cwd(&mock, &cwd))
        .await
        .expect("install");
    world
        .mount
        .fs
        .make_dir(&format!("{cwd}/.dsh/skills/demo"))
        .await
        .expect("sandbox skill dir");
    world
        .mount
        .fs
        .write_text(
            &skill_path,
            "---\nname: demo\ndescription: SANDBOX-SKILL-PATH\n---\nSandbox.\n",
        )
        .await
        .expect("sandbox skill");

    let sessions = girder_core::skill::skill_final::FixedSessions::new()
        .with_session("sess-skill-path", Some(cwd.clone()));
    let host = girder_core::skill::skill_final::FilesystemHost::new(
        std::sync::Arc::new(sessions),
        cwd.clone(),
    )
    .with_roots(girder_core::skill::skill_final::RootConfig {
        include_defaults: true,
        ..girder_core::skill::skill_final::RootConfig::default()
    });
    let mut registry = girder_core::RemoteRegistry::new();
    girder_core::skill::skill_final::register_skill_methods(
        &mut registry,
        std::sync::Arc::new(host),
    );
    let page = registry
        .dispatch(
            "skills",
            "list",
            girder_core::RemoteCall {
                args: serde_json::json!({ "sessionId": "sess-skill-path" }),
                peer: "test".to_owned(),
            },
        )
        .await
        .expect("skills.list");
    let entry = page["skills"]
        .as_array()
        .expect("skills")
        .iter()
        .find(|entry| entry["name"] == "demo")
        .unwrap_or_else(|| panic!("demo skill missing: {page}"));
    assert_eq!(entry["description"], "SANDBOX-SKILL-PATH", "{page}");
    let reported = entry["path"].as_str().expect("path");
    assert_eq!(reported, skill_path, "{page}");
    assert_ne!(
        reported,
        decoy_file.to_string_lossy(),
        "skills.list must not rewrite the sandbox path to the Host symlink target: {page}"
    );

    dispose_world(world).await;
    let _ = std::fs::remove_file(&skill_path);
    let _ = std::fs::remove_dir_all(std::path::Path::new(&cwd).join(".dsh"));
    let _ = std::fs::remove_dir_all(&decoy_dir);
    let _ = mock;
}

#[tokio::test]
async fn e2b_nested_agents_scope_follows_sandbox_not_host_symlink() {
    let _guard = world_lock();
    let cwd = format!("/tmp/girder-e2b-nested-agents-{}", std::process::id());
    let decoy =
        std::env::temp_dir().join(format!("girder-e2b-nested-decoy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&decoy);
    std::fs::create_dir_all(decoy.join("pkg")).expect("decoy pkg");
    std::fs::write(decoy.join(".git"), "").expect("decoy git");
    std::fs::write(decoy.join("pkg/AGENTS.md"), "HOST-NESTED-DECOY\n").expect("decoy agents");
    let _ = std::fs::remove_file(&cwd);
    let _ = std::fs::remove_dir_all(&cwd);
    std::os::unix::fs::symlink(&decoy, &cwd).expect("host cwd symlink");

    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_with_cwd(&mock, &cwd))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text(&format!("{cwd}/.git"), "")
        .await
        .expect("sandbox git");
    world
        .mount
        .fs
        .make_dir(&format!("{cwd}/pkg"))
        .await
        .expect("sandbox pkg");
    world
        .mount
        .fs
        .write_text(&format!("{cwd}/pkg/AGENTS.md"), "SANDBOX-NESTED-AGENTS\n")
        .await
        .expect("sandbox nested agents");
    world
        .mount
        .fs
        .write_text(&format!("{cwd}/pkg/file.txt"), "touched\n")
        .await
        .expect("touched");

    let nested = girder_core::context::instructions::descendant_dirs_between(
        std::path::Path::new(&cwd),
        std::path::Path::new(&format!("{cwd}/pkg/file.txt")),
    );
    assert!(
        nested
            .iter()
            .any(|dir| dir == std::path::Path::new(&format!("{cwd}/pkg"))),
        "nested scope must follow the sandbox path: {nested:?}"
    );
    assert!(
        !nested.iter().any(|dir| dir.starts_with(&decoy)),
        "nested scope must not follow the Host symlink decoy: {nested:?}"
    );

    let mut limits = girder_core::context::instructions::InstructionLimits::default();
    limits.include_global = false;
    let loaded = girder_core::context::instructions::load_baseline(
        std::path::Path::new(&format!("{cwd}/pkg")),
        &limits,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect("baseline")
    .expect("rendered");
    assert!(
        loaded.0.text.contains("SANDBOX-NESTED-AGENTS"),
        "{}",
        loaded.0.text
    );
    assert!(
        !loaded.0.text.contains("HOST-NESTED-DECOY"),
        "{}",
        loaded.0.text
    );

    dispose_world(world).await;
    let _ = std::fs::remove_file(&cwd);
    let _ = std::fs::remove_dir_all(&decoy);
    let _ = mock;
}

#[tokio::test]
async fn e2b_agents_scope_reads_sandbox_home_ancestor() {
    let _guard = world_lock();
    let mock = MockE2B::start();
    let world = girder_core::e2b::install_config(config_for(&mock))
        .await
        .expect("install");
    world
        .mount
        .fs
        .write_text("/home/.git", "")
        .await
        .expect("sandbox /home git");
    world
        .mount
        .fs
        .write_text("/home/AGENTS.md", "SANDBOX-HOME-ANCESTOR-AGENTS\n")
        .await
        .expect("sandbox /home agents");
    world
        .mount
        .fs
        .write_text(
            "/home/user/workspace/AGENTS.md",
            "SANDBOX-WORKSPACE-AGENTS\n",
        )
        .await
        .expect("sandbox workspace agents");

    assert!(
        girder_core::e2b::host::sandbox_instruction_path(std::path::Path::new("/home")),
        "/home is an ancestor of the sandbox home"
    );
    assert!(
        girder_core::e2b::host::sandbox_instruction_path(std::path::Path::new("/home/AGENTS.md")),
        "/home/AGENTS.md sits in a sandbox ancestor directory"
    );
    assert!(
        !girder_core::e2b::host::reads_sandbox(std::path::Path::new("/home/jacksonyhe")),
        "Host home must stay off the sandbox skill shelf"
    );

    let nested = girder_core::context::instructions::descendant_dirs_between(
        std::path::Path::new("/home"),
        std::path::Path::new("/home/user/workspace/pkg/file.txt"),
    );
    assert!(
        nested
            .iter()
            .any(|dir| dir == std::path::Path::new("/home/user")),
        "nested scope must keep the sandbox /home/user ancestor: {nested:?}"
    );
    assert!(
        nested
            .iter()
            .any(|dir| dir == std::path::Path::new("/home/user/workspace")),
        "nested scope must follow the sandbox workspace path: {nested:?}"
    );

    let mut limits = girder_core::context::instructions::InstructionLimits::default();
    limits.include_global = false;
    let loaded = girder_core::context::instructions::load_baseline(
        std::path::Path::new("/home/user/workspace"),
        &limits,
        false,
        &CancellationToken::new(),
    )
    .await
    .expect("baseline")
    .expect("rendered");
    assert!(
        loaded.0.text.contains("SANDBOX-HOME-ANCESTOR-AGENTS"),
        "{}",
        loaded.0.text
    );
    assert!(
        loaded.0.text.contains("SANDBOX-WORKSPACE-AGENTS"),
        "{}",
        loaded.0.text
    );

    dispose_world(world).await;
    let _ = mock;
}
