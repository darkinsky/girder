//! Headless command line.
//!
//! Upstream `packages/bundle/headless/src/startup.ts`. `--json` usage errors are one NDJSON `error`
//! record and do not keep Commander's `error: ` prefix. A literal `--json` used as an option value
//! or a positional after `--` does not select that contract.

/// Approval policies the one-shot flag accepts.
pub const APPROVAL_POLICIES: &[&str] = &["ask", "never"];

const TASK_REQUIRED: &str =
    "a task is required, for example: dsh --profile headless \"run the tests\"";

/// Parsed one-shot invocation. Absent fields were not named on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadlessStartup {
    /// Joined task text. `Some("-")` means the runner reads stdin. `None` means stdin because no
    /// positional was given and stdin is not a terminal.
    pub task: Option<String>,
    /// Exact session id, whitespace included.
    pub session_id: Option<String>,
    /// Machine-readable stdout.
    pub json: bool,
    /// Permission preset, trimmed.
    pub permission_mode: Option<String>,
    /// Approval policy after the preset.
    pub approval_policy: Option<String>,
    /// Absolute write grants, de-duplicated, argument order kept.
    pub additional_writable_roots: Option<Vec<String>>,
}

/// What parsing the headless command produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeadlessParse {
    /// `--help`. The runner must not start.
    Help(String),
    /// Usage error. `json` selects the NDJSON contract.
    Error {
        /// Message without a leading `error: `.
        message: String,
        /// Whether `--json` was a real flag of this invocation.
        json: bool,
    },
    /// The startup service value.
    Ready(HeadlessStartup),
}

impl HeadlessParse {
    /// Process exit code.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::Help(_) | Self::Ready(_) => 0,
            Self::Error { .. } => 1,
        }
    }

    /// Stdout for this outcome. JSON errors and help go here. A ready parse prints nothing.
    #[must_use]
    pub fn stdout(&self) -> String {
        match self {
            Self::Help(text) => text.clone(),
            Self::Error {
                message,
                json: true,
            } => {
                format!("{}\n", super::json_stream::error_event_line(message))
            }
            Self::Error { json: false, .. } | Self::Ready(_) => String::new(),
        }
    }

    /// Stderr for this outcome. JSON mode keeps stderr empty so diagnostics stay `dsh:` lines.
    #[must_use]
    pub fn stderr(&self) -> String {
        match self {
            Self::Error {
                message,
                json: false,
            } => format!("error: {message}\n"),
            Self::Help(_) | Self::Error { json: true, .. } | Self::Ready(_) => String::new(),
        }
    }
}

/// Whether `--json` is a flag of this invocation.
///
/// The scan stops at `--` and skips the operands of options that take a value, so a literal
/// `--json` used as a session id or a positional never installs the JSON error contract.
#[must_use]
pub fn json_requested(argv: &[String]) -> bool {
    let mut index = 0;
    while index < argv.len() {
        let argument = &argv[index];
        if argument == "--" {
            return false;
        }
        if argument == "--json" {
            return true;
        }
        if matches!(
            argument.as_str(),
            "--session-id" | "--permission-mode" | "--approval-policy" | "--add-dir"
        ) {
            index += 1;
        }
        index += 1;
    }
    false
}

/// Help text for `dsh --profile headless`.
#[must_use]
pub fn headless_help() -> String {
    "\
Usage: dsh --profile headless [options] [task...]

Answer one task and exit; the answer goes to stdout and diagnostics to stderr.

Options:
  -h, --help                 show this help
  --json                     write newline-delimited run events to stdout instead of the final message
  --session-id <id>          adopt the persisted Session with this id; an unknown id is an error
  --permission-mode <preset> select a configured permission preset for this task, including on resume
  --approval-policy <policy> set approval behavior after selecting the permission preset (choices: ask, never)
  --add-dir <path>           allow an additional physical absolute directory under workspace-write (repeatable)

Examples:
  dsh --profile headless \"run the tests\"          answer one task and exit
  echo \"run the tests\" | dsh --profile headless   read the task from stdin
  dsh --profile headless --json \"run the tests\"   emit machine-readable run events
  dsh --profile headless --session-id session-… \"continue\"   resume an existing Session
"
    .to_owned()
}

/// Parse the one-shot command.
///
/// `stdin_is_tty` is the process stdin, not a project env file. An interactive terminal with no
/// task is a usage error; a pipe with no task is deferred to the runner.
#[must_use]
pub fn parse_headless(argv: &[String], stdin_is_tty: bool) -> HeadlessParse {
    let json = json_requested(argv);
    let mut session_id = None;
    let mut permission_mode = None;
    let mut approval_policy = None;
    let mut add_dir: Vec<String> = Vec::new();
    let mut saw_add_dir = false;
    let mut positionals = Vec::new();
    let mut index = 0;
    let mut options = true;
    while index < argv.len() {
        let argument = &argv[index];
        if options && argument == "--" {
            options = false;
            index += 1;
            continue;
        }
        if options && (argument == "--help" || argument == "-h") {
            return HeadlessParse::Help(headless_help());
        }
        if options && argument == "--json" {
            index += 1;
            continue;
        }
        if options && argument.starts_with("--") {
            let name = argument.as_str();
            let needs_value = matches!(
                name,
                "--session-id" | "--permission-mode" | "--approval-policy" | "--add-dir"
            );
            if !needs_value {
                return HeadlessParse::Error {
                    message: format!("unknown option '{name}'"),
                    json,
                };
            }
            let Some(value) = argv.get(index + 1) else {
                return HeadlessParse::Error {
                    message: format!("option '{name}' argument missing"),
                    json,
                };
            };
            match name {
                "--session-id" => session_id = Some(value.clone()),
                "--permission-mode" => permission_mode = Some(value.clone()),
                "--approval-policy" => {
                    if !APPROVAL_POLICIES.contains(&value.as_str()) {
                        return HeadlessParse::Error {
                            message: format!(
                                "option '--approval-policy <policy>' value '{value}' is invalid. Allowed choices are ask, never."
                            ),
                            json,
                        };
                    }
                    approval_policy = Some(value.clone());
                }
                "--add-dir" => {
                    saw_add_dir = true;
                    add_dir.push(value.clone());
                }
                _ => {}
            }
            index += 2;
            continue;
        }
        positionals.push(argument.clone());
        index += 1;
    }

    if positionals.len() > 1 && positionals.iter().any(|word| word == "-") {
        return HeadlessParse::Error {
            message: "`-` must be the only task argument".to_owned(),
            json,
        };
    }
    let joined = positionals.join(" ");
    if !positionals.is_empty() && joined.trim().is_empty() {
        return HeadlessParse::Error {
            message: TASK_REQUIRED.to_owned(),
            json,
        };
    }
    let task = if positionals.is_empty() {
        None
    } else {
        Some(joined)
    };
    if task.is_none() && stdin_is_tty {
        return HeadlessParse::Error {
            message: TASK_REQUIRED.to_owned(),
            json,
        };
    }
    if session_id.as_ref().is_some_and(|id| id.trim().is_empty()) {
        return HeadlessParse::Error {
            message: "--session-id requires a non-empty session id".to_owned(),
            json,
        };
    }
    if permission_mode
        .as_ref()
        .is_some_and(|mode| mode.trim().is_empty())
    {
        return HeadlessParse::Error {
            message: "--permission-mode requires a non-empty preset name".to_owned(),
            json,
        };
    }
    if add_dir
        .iter()
        .any(|path| !std::path::Path::new(path).is_absolute() || path.contains('\0'))
    {
        return HeadlessParse::Error {
            message: "--add-dir requires an absolute directory path in the execution environment"
                .to_owned(),
            json,
        };
    }
    let mut roots = Vec::new();
    for path in add_dir {
        if !roots.iter().any(|seen| seen == &path) {
            roots.push(path);
        }
    }
    HeadlessParse::Ready(HeadlessStartup {
        task,
        session_id,
        json,
        permission_mode: permission_mode.map(|mode| mode.trim().to_owned()),
        approval_policy,
        additional_writable_roots: saw_add_dir.then_some(roots),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn joins_the_task_and_keeps_json_off() {
        let parsed = parse_headless(&args(&["run", "the", "tests"]), true);
        match parsed {
            HeadlessParse::Ready(startup) => {
                assert_eq!(startup.task.as_deref(), Some("run the tests"));
                assert!(!startup.json);
                assert_eq!(startup.session_id, None);
            }
            other => panic!("ready, got {other:?}"),
        }
    }

    #[test]
    fn publishes_json_and_the_exact_session_id() {
        let HeadlessParse::Ready(startup) = parse_headless(
            &args(&["--json", "--session-id", " session-x ", "do", "it"]),
            true,
        ) else {
            panic!("ready");
        };
        assert!(startup.json);
        assert_eq!(startup.session_id.as_deref(), Some(" session-x "));
        assert_eq!(startup.task.as_deref(), Some("do it"));
    }

    #[test]
    fn approval_policies_and_json_rejection() {
        for policy in ["ask", "never"] {
            let HeadlessParse::Ready(startup) =
                parse_headless(&args(&["--approval-policy", policy, "do it"]), false)
            else {
                panic!("ready");
            };
            assert_eq!(startup.approval_policy.as_deref(), Some(policy));
        }
        let error = parse_headless(
            &args(&["--json", "--approval-policy", "always", "do it"]),
            false,
        );
        let HeadlessParse::Error {
            message,
            json: true,
        } = &error
        else {
            panic!("error");
        };
        assert!(message.contains("approval-policy"));
        assert!(error.stderr().is_empty());
        let event: Value = serde_json::from_str(error.stdout().lines().next().unwrap()).unwrap();
        assert_eq!(event["type"], "error");
    }

    #[test]
    fn stdin_marker_and_deferred_empty_task() {
        let HeadlessParse::Ready(startup) = parse_headless(&args(&["-"]), false) else {
            panic!("ready");
        };
        assert_eq!(startup.task.as_deref(), Some("-"));
        let HeadlessParse::Ready(startup) = parse_headless(&args(&[]), false) else {
            panic!("ready");
        };
        assert_eq!(startup.task, None);
    }

    #[test]
    fn rejects_an_interactive_invocation_with_no_task() {
        for argv in [Vec::<String>::new(), args(&["   "])] {
            let error = parse_headless(&argv, true);
            assert!(
                error.stdout().is_empty()
                    || error.stderr().contains("a task is required")
                    || error.stdout().contains("a task is required")
            );
            assert!(matches!(error, HeadlessParse::Error { .. }));
            let HeadlessParse::Error { message, .. } = &error else {
                unreachable!();
            };
            assert!(message.contains("a task is required"));
        }
    }

    #[test]
    fn json_usage_error_has_no_error_prefix_and_empty_stderr() {
        let error = parse_headless(&args(&["--json"]), true);
        let event: Value = serde_json::from_str(error.stdout().trim()).unwrap();
        assert_eq!(
            event,
            json!({
                "type": "error",
                "message": "a task is required, for example: dsh --profile headless \"run the tests\""
            })
        );
        assert!(error.stderr().is_empty());
        assert!(!error.stdout().contains("error: "));
    }

    #[test]
    fn unknown_option_is_a_json_grammar_error() {
        let error = parse_headless(&args(&["--json", "--bogus", "do", "it"]), false);
        let event: Value = serde_json::from_str(error.stdout().trim()).unwrap();
        assert_eq!(
            event,
            json!({ "type": "error", "message": "unknown option '--bogus'" })
        );
        assert!(error.stderr().is_empty());
    }

    #[test]
    fn option_operands_and_double_dash_do_not_select_json() {
        let error = parse_headless(&args(&["--session-id", "--json"]), true);
        assert!(matches!(error, HeadlessParse::Error { json: false, .. }));
        assert!(!error.stdout().contains("\"type\":\"error\""));
        assert!(error.stderr().contains("a task is required"));
        let HeadlessParse::Ready(startup) = parse_headless(&args(&["--", "--json"]), false) else {
            panic!("ready");
        };
        assert!(!startup.json);
        assert_eq!(startup.task.as_deref(), Some("--json"));
    }

    #[test]
    fn add_dir_dedup_and_rejections() {
        let directory = std::env::temp_dir().join("headless-grant");
        let path = directory.display().to_string();
        let HeadlessParse::Ready(startup) = parse_headless(
            &args(&[
                "--permission-mode",
                "workspace-write",
                "--add-dir",
                &path,
                "--add-dir",
                &path,
                "do it",
            ]),
            false,
        ) else {
            panic!("ready");
        };
        assert_eq!(startup.permission_mode.as_deref(), Some("workspace-write"));
        assert_eq!(
            startup.additional_writable_roots.as_deref(),
            Some([path.clone()].as_slice())
        );
        for (flag, value) in [
            ("--permission-mode", " "),
            ("--add-dir", "relative"),
            ("--add-dir", ""),
        ] {
            let error = parse_headless(&args(&["--json", flag, value, "do it"]), false);
            assert!(matches!(error, HeadlessParse::Error { json: true, .. }));
            let event: Value = serde_json::from_str(error.stdout().trim()).unwrap();
            assert_eq!(event["type"], "error");
        }
    }

    #[test]
    fn help_does_not_start_the_runner() {
        let help = parse_headless(&args(&["--help"]), true);
        let HeadlessParse::Help(text) = &help else {
            panic!("help");
        };
        assert!(text.contains("dsh --profile headless"));
        assert!(text.contains("the answer goes to stdout and diagnostics to stderr"));
        assert!(text.contains("--session-id"));
        assert_eq!(help.exit_code(), 0);
    }

    #[test]
    fn mixed_stdin_marker_is_rejected() {
        let error = parse_headless(&args(&["-", "do", "it"]), false);
        let HeadlessParse::Error { message, .. } = &error else {
            panic!("error");
        };
        assert!(message.contains("`-` must be the only task argument"));
    }
}
