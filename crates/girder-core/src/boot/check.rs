//! Checking that a deployment is usable before it accepts a connection.
//!
//! A server that starts with a broken piece of its configuration serves errors to every client, one at a time, instead
//! of saying once that it cannot work. The checks here run at startup and answer in one place, so a misconfiguration is
//! one loud message rather than a hundred quiet ones.
//!
//! # Why a check is a value rather than a panic
//!
//! A deployment may want to start with a missing optional piece -- no provider means the offline path, no desktop means
//! no path handoff -- and refusing to start would take away a usable server. So each finding carries a severity, and
//! only an [`Severity::Fatal`] one refuses to start. The caller decides; this module only reports.
//!
//! # Why the checks take values rather than reading the world
//!
//! A check that called `std::env::var` could not be tested and would answer differently at a different moment. These take
//! the fact as an argument, so a test states the deployment it is describing.

use std::fmt::Write as _;
use std::path::Path;

/// How much a finding matters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// The server works, but something is worth saying.
    Note,
    /// A feature will refuse; the rest of the server works.
    Degraded,
    /// The server cannot work.
    Fatal,
}

/// One finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// What is wrong.
    pub subject: String,
    /// How much it matters.
    pub severity: Severity,
    /// What to do about it.
    pub remedy: String,
}

impl Finding {
    /// A finding that will not stop the server.
    #[must_use]
    pub fn degraded(subject: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            severity: Severity::Degraded,
            remedy: remedy.into(),
        }
    }

    /// A finding that stops the server.
    #[must_use]
    pub fn fatal(subject: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            severity: Severity::Fatal,
            remedy: remedy.into(),
        }
    }

    /// A finding worth mentioning that stops nothing.
    #[must_use]
    pub fn note(subject: impl Into<String>, remedy: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            severity: Severity::Note,
            remedy: remedy.into(),
        }
    }
}

/// Modules that are compiled and tested, and are not on the running path.
///
/// Each one is a finished decision with nowhere to run it: a driver, a notifier, or a bridge this
/// build does not have.
///
/// # What this list is, and what it is not
///
/// It is the *module-level* gaps: a file whose contents nothing outside its own tests reaches.
/// It is deliberately not the whole parity gap, because the more consequential omissions are
/// symbol-level — `core::ask::Settlement`, `core::system_prompt::assemble`,
/// `api::remote_access::MethodAccessResolver`, `host::webserver::WebRouter` all live in modules
/// that *are* mounted for other reasons, so no module-granular check can see them.
/// `docs/parity-gap.md` carries that list and the order it is being worked in; this function stays
/// the narrow thing a startup check can assert cheaply.
///
/// `core::ask` is the sharpest case of both halves of that distinction. Its batch scheduler —
/// [`execution_mode`](crate::core::ask::execution_mode),
/// [`plan_groups`](crate::core::ask::plan_groups),
/// [`resolve_max_parallel`](crate::core::ask::resolve_max_parallel) — sat here as a symbol-level gap
/// for as long as `core::agent_loop` ran tool calls in a serial loop, and is now the path every step
/// takes; [`Settlement`](crate::core::ask::Settlement) beside it is still unmounted, because
/// synthesizing results for calls that an abort never started is a decision this build makes
/// differently on purpose (a turn with no `turn/end` is the interruption marker, and the next replay
/// repairs it).
///
/// `core::system_prompt` is the same shape seen from the other side: its
/// [`Registry`](crate::PromptRegistry) **is** mounted — `core::agent_loop` assembles every system
/// prompt through it — while [`assemble`](crate::assemble_prompt) beside it still is not. A
/// module-granular check sees a mounted module and says nothing about either.
///
/// The entries are grouped by *why* they are unmounted, because the reasons need different work and
/// a flat list hides that: a missing call site is an afternoon, a missing host is a project.
///
/// There were three groups. The first — *reachable*, meaning the collaborator exists and nothing
/// calls through yet — is **empty**, and the empty group is the result rather than an omission:
/// `terminal::screen_rpc` and `boot::market_compat` were wired, `core::surface_tail` reached the
/// call sites upstream actually has, and `settings::config_schema` became the gate every
/// `settings` write passes through — the schema `settings.describe` publishes is now read back and
/// enforced rather than only handed to a browser. What is left needs a mechanism or a host, which
/// is why the two remaining groups are the two expensive ones.
#[must_use]
pub fn unmounted_gaps() -> &'static [(&'static str, &'static str)] {
    &[
        // Blocked: the consumer needs one mechanism this build has not built yet.
        (
            "core::surface_tail",
            "the subset gate runs on subagent output schemas and the author DSL compiles declared ones; upstream's remaining call site is `register`'s `output.schema`, and a tool here declares no output",
        ),
        (
            "core::presentation",
            "a tool cannot declare a presentation intent, so nothing produces these views",
        ),
        (
            "llm::retry_event",
            "no agent/request-error dispatch and no projection registry to hold the retry state",
        ),
        (
            "session::window",
            "the projection host that would own the window is itself unmounted",
        ),
        (
            "session::projection_cache",
            "same projection host; the persisted cache has nothing to cache for",
        ),
        (
            "shell::subprocess_deep",
            "no privileged runner speaks the protocol and no process table is inspected",
        ),
        // Absent: the thing that would call these does not exist in this build at all.
        (
            "boot::loader",
            "entry-tree reconciliation needs the fiber-based plugin runtime this build has none of",
        ),
        (
            "boot::hmr",
            "reload planning is pure; this build does not watch files or replace modules",
        ),
        (
            "hooks::audit",
            "the hook protocol has no Claude or Codex bridge to call it",
        ),
        (
            "hooks::audit2",
            "no session writes a subagent/descriptor event for the fold to read",
        ),
        (
            "core::intercept",
            "no service resolves its config through an intercept stack",
        ),
        (
            "subagent::deep",
            "the Codex app-server protocol is ported; this build has no Codex backend to speak it to",
        ),
    ]
}

/// What a deployment looks like, as far as the checks care.
///
/// The booleans are each a distinct fact about a deployment rather than a set of flags to be combined, which is why
/// they stay named fields instead of being folded into a bitfield or a nested struct that would repeat the names.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Default)]
pub struct Deployment {
    /// Whether a model provider is configured.
    pub provider: bool,
    /// The sessions directory, when one is configured.
    pub sessions_root: Option<std::path::PathBuf>,
    /// The workspace a session may run in.
    pub workspace: Option<std::path::PathBuf>,
    /// Whether a terminal launcher is available.
    pub terminal: bool,
    /// Whether the desktop can open a path.
    pub desktop: bool,
    /// Whether a shell was found for the tools that need one.
    pub shell: bool,
}

/// Runs every check against a deployment.
///
/// The order is fatal first, then degraded, then notes: a caller reading the report stops at the first line that tells
/// it the server cannot run, rather than scrolling past three warnings to find it.
#[must_use]
pub fn check(deployment: &Deployment) -> Vec<Finding> {
    let mut findings = Vec::new();

    // No provider is not fatal: the offline path is a supported way to drive the real tools without a model, and a
    // deployment that uses it should not have to set a dummy key to start.
    if !deployment.provider {
        findings.push(Finding::degraded(
            "no model provider is configured",
            "set DEEPSEEK_API_KEY (or ANTHROPIC_API_KEY) to use a live model, or leave it unset for the offline path",
        ));
    }

    if let Some(root) = &deployment.workspace {
        if !root.is_dir() {
            // Fatal: every tool that touches a file would fail, one call at a time, with a message about a path rather
            // than about the deployment.
            findings.push(Finding::fatal(
                format!("the workspace `{}` is not a directory", root.display()),
                "create it, or point the workspace at one that exists",
            ));
        }
    }

    if let Some(root) = &deployment.sessions_root {
        if root.exists() && !root.is_dir() {
            findings.push(Finding::fatal(
                format!("the sessions root `{}` is not a directory", root.display()),
                "remove the file, or choose a different directory for the session logs",
            ));
        } else if !root.exists() {
            // Not fatal: the store creates the directory on first write, so a fresh deployment is normal.
            findings.push(Finding::note(
                format!("the sessions root `{}` does not exist yet", root.display()),
                "it will be created on the first session",
            ));
        }
    }

    if !deployment.shell {
        findings.push(Finding::degraded(
            "no shell was found on PATH",
            "the command tools will refuse; install a POSIX shell or set SHELL",
        ));
    }

    if !deployment.terminal {
        findings.push(Finding::degraded(
            "no terminal launcher is available",
            "terminal methods will refuse; a deployment that does not need terminals may ignore this",
        ));
    }

    if !deployment.desktop {
        findings.push(Finding::note(
            "no desktop is available to open paths",
            "host.openPath and session.openWorkspacePath will refuse; this is normal on a server",
        ));
    }

    // Sorted so the report is stable between runs: a caller diffing two reports should see what changed, not how the
    // checks happen to have been ordered.
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.subject.cmp(&b.subject))
    });
    findings
}

/// Whether the findings include one that stops the server.
#[must_use]
pub fn is_fatal(findings: &[Finding]) -> bool {
    findings
        .iter()
        .any(|finding| finding.severity == Severity::Fatal)
}

/// Renders the findings as lines a person reads at startup.
#[must_use]
pub fn report(findings: &[Finding]) -> String {
    let mut out = String::new();
    for finding in findings {
        let label = match finding.severity {
            Severity::Fatal => "fatal",
            Severity::Degraded => "degraded",
            Severity::Note => "note",
        };
        let _ = writeln!(out, "{label}: {}", finding.subject);
        let _ = writeln!(out, "  {}", finding.remedy);
    }
    out
}

/// Checks whether a path looks like a directory without touching it first.
///
/// A missing path answers `true`: it may be about to be created, and a check that treated absent as broken would report
/// every fresh deployment as fatal.
#[must_use]
pub fn may_be_a_directory(path: &Path) -> bool {
    !path.exists() || path.is_dir()
}
