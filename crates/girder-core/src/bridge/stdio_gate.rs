//! ACP and SDK startup gates.
//!
//! Upstream `packages/bundle/acp-app` and `packages/bundle/sdk-app`. Help prints and does not claim
//! stdin. A successful parse publishes readiness and names the stdin-EOF exit. The transport itself
//! stays in [`super::rpc`]; this module only decides whether that transport may start.

/// Outcome of an ACP or SDK invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StdioGate {
    /// Help was requested. Stdin must not be bound, and EOF must not request another exit.
    Help {
        /// Help text.
        text: String,
    },
    /// The invocation was accepted.
    Accepted {
        /// Service payload `{ accepted: true }`.
        accepted: bool,
        /// `exitOnStdinEnd` name.
        exit_name: &'static str,
    },
    /// Usage error.
    Error {
        /// Message, including Commander's `error: ` prefix.
        message: String,
    },
}

impl StdioGate {
    /// Process exit when the gate itself ends the process. `None` means the transport runs.
    #[must_use]
    pub fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Help { .. } => Some(0),
            Self::Error { .. } => Some(1),
            Self::Accepted { .. } => None,
        }
    }
}

/// Parse `dsh --profile acp`.
#[must_use]
pub fn parse_acp(argv: &[String]) -> StdioGate {
    parse_zero(
        "acp",
        "Serve automation clients over Agent Client Protocol stdio.",
        "serve ACP until the client disconnects",
        "acp-app.stdin",
        argv,
    )
}

/// Parse `dsh --profile <profile>` for an SDK profile.
#[must_use]
pub fn parse_sdk(profile: &str, argv: &[String]) -> StdioGate {
    parse_zero(
        profile,
        "Serve DeepSeek Harness SDK clients over stdio JSON-RPC.",
        &format!("serve one SDK runtime until its client disconnects"),
        "sdk-app.stdin",
        argv,
    )
}

fn parse_zero(
    profile: &str,
    description: &str,
    example: &str,
    exit_name: &'static str,
    argv: &[String],
) -> StdioGate {
    if argv.iter().any(|arg| arg == "--help" || arg == "-h") {
        return StdioGate::Help {
            text: format!(
                "\
Usage: dsh --profile {profile} [options]

{description}

Options:
  -h, --help  show this help

Example:
  dsh --profile {profile}     {example}
"
            ),
        };
    }
    if let Some(unknown) = argv.iter().find(|arg| arg.starts_with('-')) {
        return StdioGate::Error {
            message: format!("error: unknown option '{unknown}'"),
        };
    }
    if !argv.is_empty() {
        return StdioGate::Error {
            message: format!("error: too many arguments for dsh --profile {profile}"),
        };
    }
    StdioGate::Accepted {
        accepted: true,
        exit_name,
    }
}

/// Stdin reached EOF. The named exit is code 0, matching `exitOnStdinEnd`.
#[must_use]
pub fn stdin_end_exit(gate: &StdioGate) -> Option<(&'static str, i32)> {
    match gate {
        StdioGate::Accepted { exit_name, .. } => Some((*exit_name, 0)),
        StdioGate::Help { .. } | StdioGate::Error { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn acp_zero_args_accept_and_help_does_not_bind_stdin() {
        let gate = parse_acp(&[]);
        assert_eq!(
            gate,
            StdioGate::Accepted {
                accepted: true,
                exit_name: "acp-app.stdin",
            }
        );
        assert_eq!(stdin_end_exit(&gate), Some(("acp-app.stdin", 0)));
        let help = parse_acp(&args(&["--help"]));
        let StdioGate::Help { text } = &help else {
            panic!("help");
        };
        assert!(text.contains("dsh --profile acp"));
        assert_eq!(help.exit_code(), Some(0));
        assert_eq!(stdin_end_exit(&help), None);
    }

    #[test]
    fn sdk_help_uses_the_profile_name_and_zero_args_accept() {
        let help = parse_sdk("sdk-minimal", &args(&["--help"]));
        let StdioGate::Help { text } = &help else {
            panic!("help");
        };
        assert!(text.contains("dsh --profile sdk-minimal"));
        assert_eq!(stdin_end_exit(&help), None);
        let gate = parse_sdk("sdk", &[]);
        assert_eq!(stdin_end_exit(&gate), Some(("sdk-app.stdin", 0)));
        assert!(gate.exit_code().is_none());
    }
}
