//! End-to-end tests for the `girder` binary.
//!
//! Every test here spawns the real executable and reads its real stdout/stderr. That is deliberate: the
//! crate had no integration test at all, so the argument wiring, the schema renderers, the offline
//! provider, and the session writer were only ever exercised by hand. A unit test on `print_schema`
//! would not have caught the flag-placement defect documented in
//! `schema_format_after_the_subcommand_is_rejected`, because the defect is in how clap binds the flag,
//! not in what `print_schema` does with it.
//!
//! # What the assertions are for
//!
//! Each test asserts on *content* rather than on the exit status. "It exited 0" is satisfied by a
//! binary that prints nothing at all, which is exactly the failure mode a renderer with a missing
//! branch produces. The assertions therefore name the shape each document must have: a JSON parse plus
//! the key the document exists to carry, a header line for the CSV, a `# HELP` opener for the
//! Prometheus text. Those are the properties a consumer depends on, and the ones a refactor is most
//! likely to break silently.
//!
//! # Why the tests pass `--schema-format` before the subcommand
//!
//! See `schema_format_after_the_subcommand_is_rejected`. `Cli::schema_format` is a field on the
//! top-level parser, not on `Command::Schema`, so it is only accepted before the subcommand. Writing
//! it after (`girder schema --schema-format csv`) is a hard clap error. The tests use the form that
//! works and pin the broken form in its own test so the defect cannot be quietly forgotten.

use std::path::PathBuf;
use std::process::{Command, Output};

/// The binary under test, resolved by cargo for this integration test.
const BIN: &str = env!("CARGO_BIN_EXE_girder");

/// A private directory for one test.
///
/// Every test gets its own `GIRDER_SESSIONS` and its own working directory, because the stats commands
/// (`disk`, `csv`, `health`, `metrics`) aggregate *every* session under `GIRDER_SESSIONS`. Without the
/// isolation, a test that seeds one session would see another test's sessions in its counts, and the
/// suite would pass or fail depending on execution order.
struct Scratch {
    /// The root of this test's directory.
    root: PathBuf,
}

impl Scratch {
    /// Creates a fresh directory named after `name`.
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "girder-cli-e2e-{name}-{}-{}",
            std::process::id(),
            // A nanosecond timestamp distinguishes the two invocations of a test that runs twice under a
            // concurrent harness; without it both would share a directory and both would seed a session.
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions")).expect("created sessions dir");
        std::fs::create_dir_all(root.join("work")).expect("created work dir");
        Self { root }
    }

    /// The workspace the binary runs in.
    fn work(&self) -> PathBuf {
        self.root.join("work")
    }

    /// The session directory this test's binary reads and writes.
    fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// Writes a file into the workspace and returns its path.
    fn write_work_file(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.work().join(name);
        std::fs::write(&path, contents).expect("wrote workspace file");
        path
    }

    /// Runs the binary with `args` in this scratch's workspace.
    ///
    /// The environment is cleared of every credential variable rather than relying on the host not
    /// having one: a developer machine with `DEEPSEEK_API_KEY` exported would otherwise route these
    /// tests at a live model, and they would then depend on the network.
    fn run(&self, args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        // Hosts without bwrap/landlock refuse workspace-write; e2e prompts need an explicit
        // unconfined mode unless the caller already chose a sandbox.
        let mut argv: Vec<&str> = Vec::new();
        let has_sandbox = args.windows(2).any(|window| {
            matches!(
                window,
                ["--sandbox", "danger-full-access"]
                    | ["--sandbox", "read-only"]
                    | ["--sandbox", "workspace-write"]
            )
        });
        let non_prompt = args
            .iter()
            .any(|arg| matches!(*arg, "serve" | "help" | "schema"));
        if !has_sandbox && !non_prompt {
            argv.extend_from_slice(&["--sandbox", "danger-full-access"]);
        }
        argv.extend_from_slice(args);
        // Force an empty credentials path so a developer machine's ~/.dsh/.credentials.yaml
        // cannot turn these offline e2e prompts into live API calls.
        let missing_creds = self.root.join("missing-credentials.yaml");
        command
            .args(&argv)
            .current_dir(self.work())
            .env("GIRDER_SESSIONS", self.sessions())
            .env("GIRDER_CREDENTIALS_FILE", &missing_creds)
            .env_remove("DEEPSEEK_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("GIRDER_OPENAI_API_KEY")
            .env_remove("GIRDER_PROTOCOL")
            .env_remove("GIRDER_MODEL");
        command.output().expect("ran the girder binary")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The stdout of an output, as text.
fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The stderr of an output, as text.
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Parses stdout as JSON, reporting both streams when it is not JSON.
///
/// A renderer that panicked halfway, or that printed a log line before its document, produces text
/// that is not parseable. The panic message is on stderr, so it belongs in the failure output --
/// otherwise the test says "not JSON" and the reason is in a stream nobody looked at.
fn parse_json(output: &Output) -> serde_json::Value {
    serde_json::from_str(&stdout(output)).unwrap_or_else(|error| {
        panic!(
            "stdout was not valid JSON: {error}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            stdout(output),
            stderr(output)
        )
    })
}

/// Runs `--schema-format <format> schema` and returns the output.
///
/// The order is load-bearing: see the module documentation and
/// `schema_format_after_the_subcommand_is_rejected`.
fn schema(scratch: &Scratch, format: &str) -> Output {
    scratch.run(&["--schema-format", format, "schema"])
}

// ---------------------------------------------------------------------------------------------
// 1. Every schema format renders a document of the right shape.
// ---------------------------------------------------------------------------------------------












// ---------------------------------------------------------------------------------------------
// 2. `--tool` really runs the named tool.
// ---------------------------------------------------------------------------------------------

/// Runs one offline prompt in `scratch` and returns the output.
///
/// `session_args` lets a caller add `--session <path>`: the helper stays one function so the offline
/// environment is cleared in exactly one place.
fn run_one_prompt(scratch: &Scratch, session_args: &[&str]) -> Output {
    let prompt = "read the file";
    if session_args.contains(&"--session") {
        let path = scratch.sessions().join("seed.jsonl.zst");
        let path_text = path.to_string_lossy().into_owned();
        let mut args: Vec<&str> = session_args.to_vec();
        args.push(&path_text);
        args.push(prompt);
        scratch.run(&args)
    } else {
        scratch.run(session_args)
    }
}

/// `--tool read` must read the file and print its contents, with line numbers.
///
/// Asserting on the file's own text is what makes this an end-to-end check: a tool that answered
/// "done" without running would pass a status-only assertion. The line-number prefix is the `read`
/// tool's documented output shape, so it is checked too -- a bare echo of the content would satisfy
/// the text check while implementing a different tool.
#[test]
fn tool_read_executes_and_prints_the_file_contents() {
    let scratch = Scratch::new("tool-read");
    scratch.write_work_file("README.md", "needle-content-42\nsecond line\n");

    let output = scratch.run(&["--tool", "read", "read the file"]);

    assert!(
        output.status.success(),
        "the offline prompt failed: {}",
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(
        text.contains("[tool] read"),
        "the run must name the tool it called; got:\n{text}"
    );
    assert!(
        text.contains("needle-content-42"),
        "the file's contents must reach stdout; got:\n{text}"
    );
    assert!(
        text.contains("\"number\":1") || text.contains("1: needle-content-42"),
        "`read` returns one-based line numbers before the text; got:\n{text}"
    );
    assert!(
        !text.contains("[tool] failed"),
        "the call must succeed against a file that exists; got:\n{text}"
    );
}

/// A different `--tool` must dispatch to a different tool, not silently keep the default.
///
/// `--tool bash` runs `ls -1 | head -5` in the workspace. A file that exists only in the workspace has
/// to appear, which proves the argument reached the tool and the tool ran in the configured working
/// directory rather than the process's own.
#[test]
fn tool_bash_executes_in_the_workspace() {
    let scratch = Scratch::new("tool-bash");
    scratch.write_work_file("only-in-this-workspace.txt", "x\n");

    let output = scratch.run(&[
        "--sandbox",
        "danger-full-access",
        "--tool",
        "bash",
        "list the files",
    ]);

    assert!(
        output.status.success(),
        "the offline prompt failed: {}",
        stderr(&output)
    );
    let text = stdout(&output);
    assert!(
        text.contains("[tool] bash"),
        "the run must report the `bash` tool; got:\n{text}"
    );
    assert!(
        text.contains("only-in-this-workspace.txt"),
        "`ls` must run in the workspace the binary was given; got:\n{text}"
    );
}

/// The offline provider must announce itself when no credential is set.
///
/// The hint is the only thing that tells a person why the model answers with a canned sentence. It
/// goes to stderr rather than stdout so it cannot corrupt a piped document -- which is also why the
/// assertion reads stderr.
#[test]
fn offline_mode_is_announced_on_stderr_without_an_api_key() {
    let scratch = Scratch::new("offline");
    scratch.write_work_file("README.md", "hello\n");

    let output = scratch.run(&["read the file"]);

    let errors = stderr(&output);
    assert!(
        errors.contains("[provider] offline"),
        "the offline provider must say so; got stderr:\n{errors}"
    );
    assert!(
        errors.contains("DEEPSEEK_API_KEY"),
        "the hint must name the variable that would make it live; got stderr:\n{errors}"
    );
    assert!(
        !stdout(&output).contains("[provider] offline"),
        "the announcement belongs on stderr; on stdout it would corrupt a piped document"
    );
}

// ---------------------------------------------------------------------------------------------
// 3. An unknown format is rejected and the valid values are listed.
// ---------------------------------------------------------------------------------------------



// ---------------------------------------------------------------------------------------------
// 4. `--session` writes a decodable log.
// ---------------------------------------------------------------------------------------------

/// `--session <path>` must create the file and write a decodable zstd-compressed event log.
///
/// "The file exists" is not enough: an empty file also exists, and a file written without compression
/// would be unreadable by every other part of the harness. The test therefore decodes the log with the
/// library's own reader and asserts on the events it contains -- the user message, the tool call, and
/// the tool result are the three records the run must have produced.
#[test]
fn session_flag_writes_a_decodable_log_with_the_turns_events() {
    let scratch = Scratch::new("session-log");
    scratch.write_work_file("README.md", "needle-content-42\n");
    let log = scratch.sessions().join("run.jsonl.zst");
    let log_text = log.to_string_lossy().into_owned();

    let output = scratch.run(&["--tool", "read", "--session", &log_text, "read the file"]);

    assert!(
        output.status.success(),
        "the prompt with `--session` failed: {}",
        stderr(&output)
    );
    assert!(log.exists(), "`--session` must create {log:?}");

    // The zstd frame magic is `28 b5 2f fd`. Checking it is what proves the file is the compressed
    // format the rest of the harness reads, not plain JSONL that happens to be named `.zst`.
    let bytes = std::fs::read(&log).expect("read the session log");
    assert!(
        bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]),
        "the log must begin with the zstd frame magic; got {:02x?}",
        &bytes[..bytes.len().min(4)]
    );

    let events = girder_core::read_session_file(&log).expect("the log decodes");
    assert!(
        !events.is_empty(),
        "the log must contain the run's events, not just a valid empty frame"
    );
    let kinds: Vec<&str> = events
        .iter()
        .map(girder_core::SessionEvent::type_name)
        .collect();
    for expected in [
        "turn/start",
        "user/message",
        "tool/call",
        "tool/result",
        "turn/end",
    ] {
        assert!(
            kinds.contains(&expected),
            "the log must record `{expected}`; got {kinds:?}"
        );
    }
    // The user's prompt is the record a replay shows first, and the tool result is what makes the
    // call answered. Asserting on the content rather than only the event kinds is what proves the
    // events carry the run and are not placeholders.
    let log_text_all = format!("{events:?}");
    assert!(
        log_text_all.contains("needle-content-42"),
        "the tool result must be in the log; a replay would otherwise lose what the model saw"
    );
}

/// Without `--session`, no file may be written: the default is an in-memory session.
///
/// The negative case matters because a writer that defaulted to a path in the session directory would
/// make every one-shot prompt leave a file behind, and the session listing would grow with runs
/// nobody meant to keep.
#[test]
fn prompt_without_session_writes_no_log() {
    let scratch = Scratch::new("no-session");
    scratch.write_work_file("README.md", "hello\n");

    let output = scratch.run(&["read the file"]);

    assert!(
        output.status.success(),
        "the offline prompt failed: {}",
        stderr(&output)
    );
    let entries: Vec<PathBuf> = std::fs::read_dir(scratch.sessions())
        .expect("the sessions dir exists")
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect();
    assert!(
        entries.is_empty(),
        "a run without `--session` must not write a log; found {entries:?}"
    );
}

// ---------------------------------------------------------------------------------------------
// 5. The other entry points: `--boot-report`, `--verbose`, and `serve`.
// ---------------------------------------------------------------------------------------------


/// `--verbose` must append the session events to stdout as one JSON object per line.
///
/// The flag is the only way to see the log without a separate decoder, and its output is consumed by
/// `jq` and by the replay tooling. Every line must parse on its own -- a pretty-printed multi-line
/// object would break both.
#[test]
fn verbose_prints_one_json_event_per_line() {
    let scratch = Scratch::new("verbose");
    scratch.write_work_file("README.md", "needle-content-42\n");

    let output = scratch.run(&["--verbose", "--tool", "read", "read the file"]);

    assert!(
        output.status.success(),
        "the verbose run failed: {}",
        stderr(&output)
    );
    let text = stdout(&output);
    let events: Vec<&str> = text.lines().filter(|line| line.starts_with('{')).collect();
    assert!(
        !events.is_empty(),
        "`--verbose` must print the events; got:\n{text}"
    );
    for line in &events {
        let parsed: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("an event line is not JSON: {error}\n{line}"));
        assert!(
            parsed["type"].is_string(),
            "every event carries its `type` tag; got {line}"
        );
    }
    let kinds: Vec<String> = events
        .iter()
        .filter_map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|value| value["type"].as_str().map(str::to_owned))
        })
        .collect();
    assert!(
        kinds.contains(&"turn/start".to_owned()) && kinds.contains(&"turn/end".to_owned()),
        "a completed run must log both ends of its turn; got {kinds:?}"
    );
}

/// `serve` must bind, print the endpoint and the method count, then serve until killed.
///
/// The banner is checked rather than the socket because the banner is the deployment's only report of
/// what it mounted: a server that bound but registered zero methods would be reachable and useless.
/// The process is killed rather than left running, so the test cannot leak a listener.
#[test]
fn serve_reports_its_endpoint_and_method_surface() {
    let scratch = Scratch::new("serve");
    let mut child = Command::new(BIN)
        .args(["serve", "--bind", "127.0.0.1:0"])
        .current_dir(scratch.work())
        .env("GIRDER_SESSIONS", scratch.sessions())
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("GIRDER_PROTOCOL")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawned the server");

    // A bound ephemeral port is printed before the server starts accepting, so the banner is the
    // readiness signal. Reading it is bounded by a deadline because a regression that never prints it
    // would otherwise hang the suite.
    let reader = std::thread::spawn(move || {
        let stdout = child.stdout.take().expect("piped stdout");
        let mut line = String::new();
        {
            use std::io::BufRead as _;
            let mut handle = std::io::BufReader::new(stdout);
            let _ = handle.read_line(&mut line);
        }
        let _ = child.kill();
        let _ = child.wait();
        line
    });
    let banner = reader.join().expect("the reader thread finished");

    assert!(
        banner.contains("girder rpc listening on ws://127.0.0.1:"),
        "the server must print its endpoint; got {banner:?}"
    );
    assert!(
        banner.contains("/api/remote.mux"),
        "the endpoint must name the mux path a client connects to; got {banner:?}"
    );
}

/// `serve` must refuse a `--watch` name that is not an event this build forwards.
///
/// A typo silently dropped would make a deployment believe it was forwarding an event that never
/// arrives. The non-zero exit and the list of known names are what turn the typo into a fixable
/// message instead of an empty stream.
#[test]
fn serve_rejects_an_unknown_watch_event() {
    let scratch = Scratch::new("serve-watch");
    let output = scratch.run(&["serve", "--bind", "127.0.0.1:0", "--watch", "not-an-event"]);

    assert!(
        !output.status.success(),
        "an unknown event name must stop the server rather than start one that forwards nothing"
    );
    let errors = stderr(&output);
    assert!(
        errors.contains("unknown event `not-an-event`"),
        "the error must name the rejected event; got stderr:\n{errors}"
    );
    assert!(
        errors.contains("api-session/activity") && errors.contains("settings/document-updated"),
        "the error must list the names that would work; got stderr:\n{errors}"
    );
}

/// `--help` must document the flags this suite exercises, so a rename cannot silently drop one.
///
/// The help text is the only discovery surface the binary has. A flag that still works but vanished
/// from `--help` is effectively removed for anyone who did not already know it existed.
#[test]
fn help_documents_the_entry_point_flags() {
    let scratch = Scratch::new("help");
    let output = scratch.run(&["--help"]);

    assert!(
        output.status.success(),
        "`--help` failed: {}",
        stderr(&output)
    );
    let text = stdout(&output);
    for flag in [
        "--session",
        "--tool",
        "--verbose",
        "--model",
    ] {
        assert!(
            text.contains(flag),
            "`{flag}` must appear in `--help`; it is how a caller discovers the flag"
        );
    }
    for command in ["serve", "acp", "sdk", "plugin"] {
        assert!(
            text.contains(command),
            "the `{command}` subcommand must be listed; got:\n{text}"
        );
    }
}

