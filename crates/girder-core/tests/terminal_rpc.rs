//! Tests for the `terminal.*` Remote methods.
//!
//! The methods are a client-facing face over [`girder_core::TerminalRegistry`], and the properties
//! worth pinning are the ones a page depends on and a plausible implementation gets wrong:
//!
//! - `create` must return a terminal that `list` then shows, or a client draws an empty pane it
//!   believes is a live shell
//! - `create` must be idempotent for an id that already exists, or a retried request starts a second
//!   process that nobody closes
//! - `close` must succeed for an id that is already gone, because that is the state the caller asked
//!   for, while every other close failure must still be reported
//! - a launcher that refuses must have its own words forwarded, or the person who wired the
//!   deployment cannot see what was refused
//!
//! The shells here are fakes. A real pty would add a platform dependency and a timing race to
//! properties that are about the RPC surface, not about process control.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "a test asserts by panicking; a failed expectation is the result it is reporting"
)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use girder_core::{
    BoxFut, RemoteCall, RemoteError, RemoteRegistry, Shell, TerminalError, TerminalLaunch,
    TerminalLauncher, TerminalRegistry,
};
use girder_core::{
    TERMINAL_DEFAULT_READ_WAIT_MS as DEFAULT_READ_WAIT_MS, TERMINAL_MAX_WAIT_MS as MAX_WAIT_MS,
    register_terminal_rename_method, register_terminal_retain_method,
    register_terminal_rpc_methods as register_terminal_methods,
};
use serde_json::{Value, json};

// ---- fixtures ---------------------------------------------------------------------------------

/// Names a scratch directory uniquely enough for tests that may run in one process at once.
///
/// The registry is built rather than shared, but the directory is where a `cwd` argument points, and
/// two tests writing into one would disagree about what exists.
fn scratch(name: &str) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "girder-trpc-{name}-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("created");
    dir
}

/// A shell that records input and leaves closing under the test's control.
struct FakeShell {
    /// Inputs received, in order.
    written: std::sync::Mutex<Vec<String>>,
    /// Output waiting for the next read.
    pending: std::sync::Mutex<Option<String>>,
    /// Whether `close` was called.
    closed: std::sync::atomic::AtomicBool,
    /// Whether `close` reports a failure, for the test that needs one.
    close_fails: bool,
    /// Becomes not-alive once a read finds no output.
    exit_when_idle: bool,
    /// What [`Shell::is_alive`] reports.
    alive: std::sync::atomic::AtomicBool,
}

impl FakeShell {
    fn new(chunk: Option<&str>) -> Self {
        Self {
            written: std::sync::Mutex::new(Vec::new()),
            pending: std::sync::Mutex::new(chunk.map(ToOwned::to_owned)),
            closed: std::sync::atomic::AtomicBool::new(false),
            close_fails: false,
            exit_when_idle: false,
            alive: std::sync::atomic::AtomicBool::new(true),
        }
    }

    fn exits_when_idle(chunk: Option<&str>) -> Self {
        Self {
            exit_when_idle: true,
            ..Self::new(chunk)
        }
    }

    fn refusing_close() -> Self {
        Self {
            close_fails: true,
            ..Self::new(None)
        }
    }

    fn written(&self) -> Vec<String> {
        self.written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn was_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Shell for FakeShell {
    fn write(&self, input: &str) -> BoxFut<Result<(), TerminalError>> {
        let input = input.to_owned();
        self.written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(input);
        Box::pin(async { Ok(()) })
    }

    fn read(&self, _wait: Duration) -> BoxFut<Result<Option<String>, TerminalError>> {
        // The queue is the answer, with no sleep: a fake that produced output on a timer would make
        // every read a race, and what is under test is what the method does with a chunk.
        let chunk = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if chunk.is_none() && self.exit_when_idle {
            self.alive.store(false, Ordering::Relaxed);
        }
        Box::pin(async move { Ok(chunk) })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    fn close(&self) -> BoxFut<Result<(), TerminalError>> {
        self.closed.store(true, Ordering::Relaxed);
        let fails = self.close_fails;
        Box::pin(async move {
            if fails {
                Err(TerminalError::Spawn {
                    id: "fake".to_owned(),
                    reason: "the shell refused to stop".to_owned(),
                })
            } else {
                Ok(())
            }
        })
    }
}

/// A launcher that hands out one shell, or refuses with a fixed reason.
struct FakeLauncher {
    shell: Arc<FakeShell>,
    refusal: Option<String>,
    specs: std::sync::Mutex<Vec<TerminalLaunch>>,
}

impl FakeLauncher {
    fn serving(shell: Arc<FakeShell>) -> Self {
        Self {
            shell,
            refusal: None,
            specs: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn refusing(reason: &str) -> Self {
        Self {
            shell: Arc::new(FakeShell::new(None)),
            refusal: Some(reason.to_owned()),
            specs: std::sync::Mutex::new(Vec::new()),
        }
    }

    fn specs(&self) -> Vec<TerminalLaunch> {
        self.specs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl TerminalLauncher for FakeLauncher {
    fn launch(&self, spec: TerminalLaunch) -> BoxFut<Result<Arc<dyn Shell>, String>> {
        self.specs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(spec);
        let refusal = self.refusal.clone();
        let shell: Arc<dyn Shell> = Arc::clone(&self.shell) as Arc<dyn Shell>;
        Box::pin(async move { refusal.map_or(Ok(shell), Err) })
    }
}

/// One registered method set over its own registry and launcher.
struct Harness {
    registry: RemoteRegistry,
    terminals: Arc<TerminalRegistry>,
    launcher: Arc<FakeLauncher>,
}

impl Harness {
    fn serving(shell: Arc<FakeShell>) -> Self {
        Self::over(Arc::new(FakeLauncher::serving(shell)))
    }

    fn refusing(reason: &str) -> Self {
        Self::over(Arc::new(FakeLauncher::refusing(reason)))
    }

    fn over(launcher: Arc<FakeLauncher>) -> Self {
        let terminals = Arc::new(TerminalRegistry::new());
        let mut registry = RemoteRegistry::new();
        let dynamic: Arc<dyn TerminalLauncher> = Arc::clone(&launcher) as Arc<dyn TerminalLauncher>;
        register_terminal_methods(&mut registry, &terminals, &dynamic);
        register_terminal_rename_method(&mut registry, &terminals);
        Self {
            registry,
            terminals,
            launcher,
        }
    }

    async fn call(&self, method: &str, args: Value) -> Result<Value, RemoteError> {
        self.registry
            .dispatch(
                "terminal",
                method,
                RemoteCall {
                    args,
                    peer: "test".to_owned(),
                },
            )
            .await
    }

    async fn ok(&self, method: &str, args: Value) -> Value {
        self.call(method, args)
            .await
            .unwrap_or_else(|error| panic!("`terminal.{method}` failed: {error}"))
    }
}

/// The ids a listing reports, in order.
fn ids(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("an array of terminals")
        .iter()
        .map(|terminal| terminal["id"].as_str().expect("an id").to_owned())
        .collect()
}

// ---- list -------------------------------------------------------------------------------------





// ---- create -----------------------------------------------------------------------------------

#[tokio::test]
async fn create_uses_the_headless_size_when_none_is_given() {
    let _dir = scratch("defaults");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    let created = harness.ok("create", json!({"id": "t1"})).await;

    assert_eq!(created["cols"], 80);
    assert_eq!(created["rows"], 24);
    // The defaults reached the launcher, not just the response: a shell sized differently from the
    // record would answer width questions with numbers no client asked for.
    let specs = harness.launcher.specs();
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].size.columns, 80);
    assert_eq!(specs[0].size.rows, 24);
}

#[tokio::test]
async fn create_forwards_the_shell_directory_and_size_to_the_launcher() {
    let dir = scratch("forward");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));
    let cwd = dir.join("work");
    std::fs::create_dir_all(&cwd).expect("created");

    let created = harness
        .ok(
            "create",
            json!({"id": "t1", "shell": "/bin/sh", "cwd": cwd.to_str().expect("utf8"),
                   "columns": 120, "rows": 40}),
        )
        .await;

    assert_eq!(created["cols"], 120);
    assert_eq!(created["rows"], 40);
    let specs = harness.launcher.specs();
    assert_eq!(specs[0].shell.as_deref(), Some("/bin/sh"));
    assert_eq!(specs[0].cwd.as_deref(), Some(cwd.as_path()));
}


#[tokio::test]
async fn create_for_an_existing_id_returns_the_same_terminal() {
    let _dir = scratch("idempotent");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    let first = harness.ok("create", json!({"id": "t1"})).await;
    let second = harness
        .ok("create", json!({"id": "t1", "columns": 200}))
        .await;

    // The size of the first call wins: returning a second record for one shell would describe a
    // terminal that does not exist.
    assert_eq!(first, second);
    assert_eq!(harness.launcher.specs().len(), 1);
}

#[tokio::test]
async fn create_refuses_an_id_that_could_not_be_typed_back() {
    let _dir = scratch("bad-id");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    for id in ["", "with space", "a/b", "x".repeat(129).as_str()] {
        let error = harness
            .call("create", json!({"id": id}))
            .await
            .expect_err("an unacceptable id is refused");
        assert_eq!(error.code(), "INVALID_ARGUMENTS", "{id:?} gave {error}");
        // Nothing was started for a request that was refused, or a bad id would still cost a process.
        assert!(harness.launcher.specs().is_empty());
    }
}

#[tokio::test]
async fn create_refuses_a_zero_or_oversized_dimension() {
    let _dir = scratch("bad-size");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    for args in [
        json!({"id": "t1", "columns": 0}),
        json!({"id": "t1", "rows": 0}),
        json!({"id": "t1", "columns": 65_536}),
    ] {
        let error = harness
            .call("create", args.clone())
            .await
            .expect_err("an impossible size is refused");
        assert_eq!(error.code(), "INVALID_ARGUMENTS", "{args} gave {error}");
    }
    assert!(harness.launcher.specs().is_empty());
}

#[tokio::test]
async fn a_refusing_launcher_reaches_the_client_in_its_own_words() {
    let _dir = scratch("refused");
    let harness = Harness::refusing("no `Shell` implementation is wired into this deployment");

    let error = harness
        .call("create", json!({"id": "t1"}))
        .await
        .expect_err("a refusal is an error");

    assert_eq!(error.code(), "FAILED");
    let message = error.to_string();
    // The deployment's reason survives, and the id is named once by this layer: a client that sees
    // only "internal error" cannot tell a missing wiring step from a bug in its own request.
    assert!(
        message.contains("no `Shell` implementation is wired"),
        "{message}"
    );
    assert!(message.contains("t1"), "{message}");
    assert!(harness.terminals.ids().is_empty());
}

#[tokio::test]
async fn create_with_wrong_argument_types_is_invalid_arguments() {
    let _dir = scratch("bad-types");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    let error = harness
        .call("create", json!({"id": "t1", "columns": "wide"}))
        .await
        .expect_err("a string width is not a width");

    // A refusal the caller can act on, not a terminal created from a default width it never asked
    // for. The message is serde's, so it names the type it expected; the method is named by this
    // layer, which is what tells a client which call to fix.
    assert_eq!(error.code(), "INVALID_ARGUMENTS");
    assert!(error.to_string().contains("terminal.create"), "{error}");
    assert!(error.to_string().contains("u64"), "{error}");
    assert!(harness.launcher.specs().is_empty());
}

// ---- send -------------------------------------------------------------------------------------




// ---- read -------------------------------------------------------------------------------------



// ---- close ------------------------------------------------------------------------------------


#[tokio::test]
async fn close_of_an_unknown_id_succeeds_and_says_nothing_was_closed() {
    let _dir = scratch("close-unknown");
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));

    let value = harness.ok("close", json!({"id": "ghost"})).await;

    // The state the caller asked for is already true. Failing here would show an error in a UI for
    // the normal case of closing a pane whose shell exited on its own.
    assert_eq!(value, json!({"id": "ghost", "closed": false}));
}

#[tokio::test]
async fn a_close_that_the_shell_refuses_is_reported_and_keeps_the_id() {
    let _dir = scratch("close-fails");
    let shell = Arc::new(FakeShell::refusing_close());
    let harness = Harness::serving(Arc::clone(&shell));
    harness.ok("create", json!({"id": "t1"})).await;

    let error = harness
        .call("close", json!({"id": "t1"}))
        .await
        .expect_err("a shell that would not stop is a failure");

    assert_eq!(error.code(), "FAILED");
    assert!(error.to_string().contains("refused to stop"), "{error}");
    // The process is still alive, so its id stays addressable: dropping it would leave a shell no
    // caller could reach and therefore no caller could stop.
    assert_eq!(harness.terminals.ids(), vec!["t1".to_owned()]);
}

// ---- the declared surface ---------------------------------------------------------------------



#[tokio::test]
async fn watch_pushes_the_roster_then_the_next_change() {
    let harness = Harness::serving(Arc::new(FakeShell::new(None)));
    let call = RemoteCall {
        args: json!({ "sessionId": "s1" }),
        peer: "test".to_owned(),
    };
    let handler = harness
        .registry
        .stream_method("terminal", "watch", &call)
        .expect("watch is a stream");
    let inbox = Arc::new(girder_core::api::extra::UplinkInbox::new(
        1024,
        "terminal/watch",
    ));
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(call, inbox, cancel.clone());
    let running = tokio::spawn(async move {
        handler(open).await;
    });

    let first = frames.recv().await.expect("the roster opens").expect("ok");
    assert_eq!(first, json!([]));

    let terminal = Arc::new(girder_core::TerminalSession::new(
        "t1",
        Arc::new(FakeShell::new(None)),
        girder_core::TerminalSize::new(80, 24).expect("size"),
        1024,
    ));
    terminal.set_owner_session_id(Some("s1"));
    harness.terminals.add(terminal).expect("added");
    let second = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("the change arrives")
        .expect("frame")
        .expect("ok");
    assert_eq!(second[0]["id"], "t1");

    cancel.cancel();
    let _ = running.await;
}

#[tokio::test]
async fn attach_stream_starts_with_a_snapshot_and_pushes_output() {
    let shell = Arc::new(FakeShell::new(Some("ready\n")));
    let harness = Harness::serving(Arc::clone(&shell));
    harness
        .ok("create", json!({"id": "t1", "sessionId": "s1"}))
        .await;

    let call = RemoteCall {
        args: json!({"id": "t1", "sessionId": "s1"}),
        peer: "test".to_owned(),
    };
    let handler = harness
        .registry
        .stream_method("terminal", "attach", &call)
        .expect("attach is a stream");
    let inbox = Arc::new(girder_core::api::extra::UplinkInbox::new(
        1024,
        "terminal/attach",
    ));
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) =
        girder_core::StreamOpen::pair(call, Arc::clone(&inbox), cancel.clone());
    let running = tokio::spawn(async move {
        handler(open).await;
    });

    let snapshot = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("snapshot")
        .expect("stream")
        .expect("frame");
    assert_eq!(snapshot["type"], "snapshot");
    assert_eq!(snapshot["info"]["id"], "t1");
    assert_eq!(snapshot["screen"], "");
    assert_eq!(snapshot["inputWindow"]["maxBytes"], 65_536);

    let output = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("output")
        .expect("stream")
        .expect("frame");
    assert_eq!(output["type"], "output");
    assert_eq!(output["sequence"], 1);
    assert_eq!(output["data"], "ready\n");

    inbox
        .push(json!({"type": "write", "sequence": 4, "data": "pwd\n"}), 64)
        .expect("uplink");
    let ack = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("ack")
        .expect("stream")
        .expect("frame");
    assert_eq!(ack, json!({"type": "ack", "sequence": 4}));
    assert_eq!(shell.written(), vec!["pwd\n".to_owned()]);

    inbox
        .push(
            json!({"type": "resize", "sequence": 5, "cols": 100, "rows": 30}),
            64,
        )
        .expect("uplink");
    let state = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("state")
        .expect("stream")
        .expect("frame");
    assert_eq!(state["type"], "state");
    assert_eq!(state["info"]["cols"], 100);
    assert_eq!(state["info"]["rows"], 30);
    let ack = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("resize ack")
        .expect("stream")
        .expect("frame");
    assert_eq!(ack, json!({"type": "ack", "sequence": 5}));
    assert_eq!(
        harness.terminals.get("t1").expect("session").size(),
        girder_core::TerminalSize::new(100, 30).expect("size")
    );

    inbox
        .push(
            json!({"type": "resize", "sequence": 6, "cols": 1, "rows": 24}),
            64,
        )
        .expect("uplink");
    let rejected = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("rejection")
        .expect("stream")
        .expect_err("a column count below 2 ends the attachment");
    assert!(rejected.to_string().contains("dimensions"), "{rejected}");

    cancel.cancel();
    let _ = running.await;
}

#[tokio::test]
async fn attach_stream_reports_exit_when_the_shell_stops() {
    let shell = Arc::new(FakeShell::exits_when_idle(Some("done\n")));
    let harness = Harness::serving(Arc::clone(&shell));
    harness
        .ok("create", json!({"id": "t1", "sessionId": "s1"}))
        .await;

    let call = RemoteCall {
        args: json!({"id": "t1", "sessionId": "s1"}),
        peer: "test".to_owned(),
    };
    let handler = harness
        .registry
        .stream_method("terminal", "attach", &call)
        .expect("attach is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        call,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "terminal/attach",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });
    let _snapshot = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("snapshot")
        .expect("stream")
        .expect("frame");
    let output = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("output")
        .expect("stream")
        .expect("frame");
    assert_eq!(output["data"], "done\n");

    let started = std::time::Instant::now();
    let state = tokio::time::timeout(Duration::from_millis(500), frames.recv())
        .await
        .expect("exit state")
        .expect("stream")
        .expect("frame");
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "exit waited on a poll"
    );
    assert_eq!(state["type"], "state");
    assert_eq!(state["writable"], false);
    assert_eq!(state["info"]["state"], "exited");

    cancel.cancel();
    let _ = running.await;
}

#[tokio::test]
async fn retain_stream_emits_retained_frame_then_stays_open() {
    let _dir = scratch("retain-stream");
    let shell = Arc::new(FakeShell::new(Some("persist me\n")));
    let mut harness = Harness::serving(Arc::clone(&shell));
    harness
        .ok("create", json!({"id": "t1", "sessionId": "s1"}))
        .await;

    register_terminal_retain_method(&mut harness.registry, &harness.terminals);
    let call = RemoteCall {
        args: json!({"id": "t1", "sessionId": "s1"}),
        peer: "test".to_owned(),
    };
    let handler = harness
        .registry
        .stream_method("terminal", "retain", &call)
        .expect("retain is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let (open, mut frames) = girder_core::StreamOpen::pair(
        call,
        Arc::new(girder_core::api::extra::UplinkInbox::new(
            1024,
            "terminal/retain",
        )),
        cancel.clone(),
    );
    let running = tokio::spawn(async move {
        handler(open).await;
    });

    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("retained")
        .expect("stream")
        .expect("frame");
    assert_eq!(frame, json!({"type": "retained"}));

    cancel.cancel();
    let _ = running.await;
}

#[tokio::test]
async fn retain_stream_handles_empty_transcript_uplink_end_and_terminal_close() {
    let _dir = scratch("retain-empty");
    let shell = Arc::new(FakeShell::new(None));
    let mut harness = Harness::serving(Arc::clone(&shell));
    harness
        .ok("create", json!({"id": "t1", "sessionId": "s1"}))
        .await;

    register_terminal_retain_method(&mut harness.registry, &harness.terminals);
    let call = RemoteCall {
        args: json!({"id": "t1", "sessionId": "s1"}),
        peer: "test".to_owned(),
    };
    let handler = harness
        .registry
        .stream_method("terminal", "retain", &call)
        .expect("retain is a stream");
    let cancel = tokio_util::sync::CancellationToken::new();
    let inbox = Arc::new(girder_core::api::extra::UplinkInbox::new(
        1024,
        "terminal/retain",
    ));
    // Simulate a downlink-only client ending its uplink immediately (like mux.ts does).
    inbox.end();
    let (open, mut frames) = girder_core::StreamOpen::pair(call, inbox, cancel.clone());
    let running = tokio::spawn(async move {
        handler(open).await;
    });

    let frame = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("retained frame")
        .expect("stream still open")
        .expect("retained payload");
    assert_eq!(frame, json!({"type": "retained"}));

    // Stay open across a short delay even though uplink is closed.
    let early = tokio::time::timeout(Duration::from_millis(50), frames.recv()).await;
    assert!(early.is_err(), "retain stream must stay open: {early:?}");

    // Closing the terminal removes it and ends the hold cleanly.
    harness
        .ok("close", json!({"id": "t1", "sessionId": "s1"}))
        .await;
    let end = tokio::time::timeout(Duration::from_secs(1), frames.recv())
        .await
        .expect("stream ends on close");
    assert!(end.is_none(), "expected hold stream to close, got {end:?}");
    let _ = running.await;
}

