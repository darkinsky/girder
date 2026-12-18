//! One-shot run control, without a Cordis loader.
//!
//! Upstream `packages/bundle/headless/src/index.ts`. The checks run in that order: loader, required
//! services, blank id, permission and approval and `--add-dir` before stdin, then persistence
//! before any live-agent look, adoptability before the exclusive-interval refusal, flush before
//! exit. The exit code is 0 only when the last `turn/end` in the owned interval completed.

use super::json_stream::{AssistantBlock, ProjectEvent, TurnReason, project_json_run};
use super::startup::HeadlessStartup;

/// Session facts that decide whether the runner may drive it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AdoptionHeader {
    /// Directory the session was recorded in.
    pub cwd: Option<String>,
    /// `subagent` when this session is not a root conversation.
    pub origin: Option<String>,
    /// Preset recorded at creation.
    pub agent_preset: Option<String>,
}

/// One durable event the adoption scan understands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptionEvent {
    /// `agent-preset/selected` with a non-empty preset name.
    PresetSelected(String),
    /// `agent-preset/selected` whose payload is not a non-empty string.
    MalformedPreset,
    /// Any other event.
    Other,
}

/// Why adoption refused a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptionIssue {
    /// The message the runner throws.
    pub message: String,
}

/// The preset a session currently runs under.
///
/// The header is only the creation fact. The last well-formed `agent-preset/selected` replaces it.
/// A corrupt record is not "no preset": that would let the run continue under this bundle.
///
/// # Errors
///
/// A malformed `agent-preset/selected` event.
pub fn current_preset(
    header: &AdoptionHeader,
    events: &[AdoptionEvent],
    session_id: &str,
) -> Result<Option<String>, AdoptionIssue> {
    let mut preset = header.agent_preset.clone();
    for event in events {
        match event {
            AdoptionEvent::PresetSelected(name) => preset = Some(name.clone()),
            AdoptionEvent::MalformedPreset => {
                return Err(AdoptionIssue {
                    message: format!(
                        "session \"{session_id}\" records a malformed agent-preset/selected event and cannot be adopted"
                    ),
                });
            }
            AdoptionEvent::Other => {}
        }
    }
    Ok(preset)
}

/// Reject a session the one-shot runner must not adopt.
///
/// # Errors
///
/// Preset, subagent origin, missing directory, or a directory that is not `cwd`.
pub fn assert_adoptable(
    header: &AdoptionHeader,
    events: &[AdoptionEvent],
    session_id: &str,
    cwd: &str,
) -> Result<(), AdoptionIssue> {
    if let Some(preset) = current_preset(header, events, session_id)? {
        return Err(AdoptionIssue {
            message: format!(
                "session \"{session_id}\" runs under agent preset \"{preset}\", which the one-shot runner does not compose"
            ),
        });
    }
    if header.origin.as_deref() == Some("subagent") {
        return Err(AdoptionIssue {
            message: format!(
                "session \"{session_id}\" is a subagent session and cannot be driven directly"
            ),
        });
    }
    let Some(recorded) = header.cwd.as_deref() else {
        return Err(AdoptionIssue {
            message: format!(
                "session \"{session_id}\" recorded no working directory, so it cannot be adopted"
            ),
        });
    };
    if recorded != cwd {
        return Err(AdoptionIssue {
            message: format!(
                "session \"{session_id}\" was recorded in \"{recorded}\", not \"{cwd}\""
            ),
        });
    }
    Ok(())
}

/// One look in the post-turn idle loop.
///
/// Upstream waits with `whenIdle`, then `waitForTreeWork`, then requires the parent to still be
/// idle with the same session sequence. A look that still sees child work, a busy parent, or a
/// moved sequence does not finish the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettleLook {
    /// `waitForTreeWork` observed descendant work.
    pub child_work: bool,
    /// The parent was idle after that wait.
    pub parent_idle: bool,
    /// The session sequence was unchanged across the wait.
    pub seq_unchanged: bool,
}

/// Whether one idle observation is stable enough to finish.
#[must_use]
pub fn observation_settled(child_work: bool, parent_idle: bool, seq_unchanged: bool) -> bool {
    !child_work && parent_idle && seq_unchanged
}

/// How many looks ran before the first stable idle, counting that look.
///
/// `None` when every look still had child work, a busy parent, or a moved sequence. The runner
/// must not treat that as a finished turn.
#[must_use]
pub fn looks_until_settled(looks: &[SettleLook]) -> Option<usize> {
    looks
        .iter()
        .position(|look| observation_settled(look.child_work, look.parent_idle, look.seq_unchanged))
        .map(|index| index + 1)
}

/// In-process sessions a one-shot runner already owns.
///
/// A second adopt of the same id is refused after the adoptability checks, matching upstream's
/// live-agent refusal. Tests use [`LiveTable::new`] so they do not share the process table.
#[derive(Debug)]
pub struct LiveTable {
    ids: std::sync::Mutex<std::collections::BTreeSet<String>>,
}

impl LiveTable {
    /// An empty table.
    #[must_use]
    pub fn new() -> Self {
        Self {
            ids: std::sync::Mutex::new(std::collections::BTreeSet::new()),
        }
    }

    /// The table for this process. A guard from [`LiveClaim::try_process`] releases on drop.
    #[must_use]
    pub fn process() -> &'static Self {
        static TABLE: std::sync::OnceLock<LiveTable> = std::sync::OnceLock::new();
        TABLE.get_or_init(LiveTable::new)
    }

    /// Whether `id` is already owned.
    #[must_use]
    pub fn contains(&self, id: &str) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(id)
    }

    /// Own `id`. `false` when another owner already has it.
    pub fn try_claim(&self, id: &str) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id.to_owned())
    }

    /// Drop ownership of `id`.
    pub fn release(&self, id: &str) {
        self.ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
    }
}

impl Default for LiveTable {
    fn default() -> Self {
        Self::new()
    }
}

/// Ownership of one id in [`LiveTable::process`], released on drop.
pub struct LiveClaim {
    id: String,
}

impl LiveClaim {
    /// Claim `id` in the process table.
    ///
    /// `None` when the id is already owned. The caller still runs adoptability first and only then
    /// reports the exclusive-interval refusal.
    #[must_use]
    pub fn try_process(id: &str) -> Option<Self> {
        LiveTable::process()
            .try_claim(id)
            .then(|| Self { id: id.to_owned() })
    }
}

impl Drop for LiveClaim {
    fn drop(&mut self) {
        LiveTable::process().release(&self.id);
    }
}

/// Header and preset events read from one session log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdoptionLog {
    /// Creation header. Missing `cwd` stays `None`, which adoption refuses.
    pub header: AdoptionHeader,
    /// `agent-preset/selected` events, in log order.
    pub events: Vec<AdoptionEvent>,
}

/// Read the adoption facts from a Girder zstd session log.
///
/// `Ok(None)` when `path` is not a file: the id does not exist. A file whose header omits `cwd`
/// is returned with `header.cwd == None`, and [`assert_adoptable`] then fails closed. Older logs
/// that began with events and never recorded a directory take that same refusal. A log this
/// process wrote through the headless runner includes `cwd`, so a later `--session-id` can apply
/// the directory, preset, and subagent checks.
///
/// # Errors
///
/// The file cannot be read, decompressed, or decoded as UTF-8.
pub fn load_adoption_log(path: &std::path::Path) -> Result<Option<AdoptionLog>, String> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    if bytes.is_empty() {
        return Ok(Some(AdoptionLog {
            header: AdoptionHeader::default(),
            events: Vec::new(),
        }));
    }
    let decoded = zstd::decode_all(bytes.as_slice()).map_err(|error| error.to_string())?;
    let text = String::from_utf8(decoded).map_err(|error| error.to_string())?;
    let mut header = AdoptionHeader::default();
    let mut events = Vec::new();
    let mut saw_header = false;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|error| error.to_string())?;
        let kind = value.get("type").and_then(serde_json::Value::as_str);
        if !saw_header && kind == Some("session") {
            header = header_from_value(&value);
            saw_header = true;
            continue;
        }
        if let Some(event) = preset_event(&value) {
            events.push(event);
        }
    }
    Ok(Some(AdoptionLog { header, events }))
}

fn header_from_value(value: &serde_json::Value) -> AdoptionHeader {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
    };
    AdoptionHeader {
        cwd: text("cwd"),
        origin: text("origin"),
        agent_preset: text("agentPreset"),
    }
}

fn preset_event(value: &serde_json::Value) -> Option<AdoptionEvent> {
    if value.get("type").and_then(serde_json::Value::as_str) != Some("agent-preset/selected") {
        return None;
    }
    let selected = value
        .get("data")
        .and_then(|data| data.get("agentPreset"))
        .or_else(|| value.get("agentPreset"));
    Some(match selected {
        Some(serde_json::Value::String(name)) if !name.is_empty() => {
            AdoptionEvent::PresetSelected(name.clone())
        }
        _ => AdoptionEvent::MalformedPreset,
    })
}

/// One committed turn the scripted runner summarizes.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptedTurn {
    /// Last non-empty assistant text.
    pub text: String,
    /// Durable `turn/end` reason.
    pub reason: TurnReason,
}

/// Services the runner reads. Missing required services are the shutdown race, not a failure.
#[derive(Clone, Debug)]
pub struct HeadlessServices {
    /// `loader.await()` rejected.
    pub loader_error: Option<String>,
    /// `agents`, `agentDefaultModel`, and `sessions` are all published.
    pub core_ready: bool,
    /// `sessionPersistence` is published.
    pub session_persistence: bool,
    /// `sessionQuery` is published.
    pub session_query: bool,
    /// `permissionPresets` is published.
    pub permission_presets: bool,
    /// Preset names `resolve` accepts.
    pub known_presets: Vec<String>,
    /// `approval` is published.
    pub approval: bool,
    /// `sandboxPolicy.additionalWritableRoots`, when the policy row exists.
    pub sandbox_roots: Option<Vec<String>>,
    /// An agent is already live under the requested id.
    pub live_agent: bool,
    /// The query service found the session.
    pub session_found: bool,
    /// Header and log of the session being adopted.
    pub header: AdoptionHeader,
    /// Log events, including any appended after resume.
    pub events: Vec<AdoptionEvent>,
    /// Events appended after `whenIdle`, rechecked before submit.
    pub events_after_idle: Vec<AdoptionEvent>,
    /// Header after idle, when a writer replaced it.
    pub header_after_idle: Option<AdoptionHeader>,
    /// How many times child work is still running when the parent looks.
    ///
    /// Used when [`Self::settle_looks`] is empty: that many busy looks, then one stable idle.
    pub subagent_busy_rounds: u32,
    /// Explicit post-turn idle looks. Empty means [`Self::subagent_busy_rounds`] plus one stable look.
    pub settle_looks: Vec<SettleLook>,
    /// Stdin text when the task is absent or `-`.
    pub stdin: String,
    /// Working directory the filesystem resolved.
    pub cwd: String,
    /// Turns committed during the owned interval.
    pub turns: Vec<ScriptedTurn>,
    /// Reasoning frames for this agent. Ignored in `--json`.
    pub reasoning: Vec<ReasoningFrame>,
}

impl Default for HeadlessServices {
    fn default() -> Self {
        Self {
            loader_error: None,
            core_ready: true,
            session_persistence: true,
            session_query: true,
            permission_presets: true,
            known_presets: vec![
                "read-only".to_owned(),
                "workspace-write".to_owned(),
                "danger-full-access".to_owned(),
            ],
            approval: true,
            sandbox_roots: Some(Vec::new()),
            live_agent: false,
            session_found: true,
            header: AdoptionHeader::default(),
            events: Vec::new(),
            events_after_idle: Vec::new(),
            header_after_idle: None,
            subagent_busy_rounds: 0,
            settle_looks: Vec::new(),
            stdin: String::new(),
            cwd: "/work".to_owned(),
            turns: vec![ScriptedTurn {
                text: "done".to_owned(),
                reason: TurnReason::Completed,
            }],
            reasoning: Vec::new(),
        }
    }
}

/// One assistant-stream frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReasoningFrame {
    /// A new attempt started.
    Start,
    /// The attempt ended.
    End,
    /// Provider reasoning text. Empty text is ignored.
    Reasoning(String),
    /// A non-reasoning chunk that closes an open reasoning line.
    Close,
    /// Usage, which does not close the line.
    Usage,
}

/// What the run asked the process to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunEffect {
    /// `appExit`.
    Exit(i32),
    /// Required services were already gone. The process is not asked to exit.
    ReturnedWithoutExit,
}

/// Observed effects of one scripted run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunReport {
    /// Exit request.
    pub effect: RunEffect,
    /// Stdout, including a JSON stream when requested.
    pub stdout: String,
    /// Stderr.
    pub stderr: String,
    /// The session log was flushed before exit.
    pub flushed: bool,
    /// Adoptability was decided before the exclusive-live refusal.
    pub checked_adoptable_before_exclusive: bool,
    /// Idle looks taken after the parent turn, including the stable one.
    pub idle_rechecks: u32,
}

/// Run one task against `services` and return the process effects.
pub fn run_headless(startup: &HeadlessStartup, services: &HeadlessServices) -> RunReport {
    if let Err(report) = gate_headless(startup, services) {
        return report;
    }
    render_owned_run(startup, services)
}

/// Refuse a run that the one-shot runner must not own. `Ok(())` means the task may be submitted.
pub fn gate_headless(
    startup: &HeadlessStartup,
    services: &HeadlessServices,
) -> Result<(), RunReport> {
    let mut stdout = String::new();
    let mut stderr = String::new();
    let checked_before_exclusive = std::cell::Cell::new(false);
    let fail = |message: String, json: bool, stdout: &mut String, stderr: &mut String| {
        Err(RunReport {
            effect: RunEffect::Exit(1),
            stdout: {
                if json {
                    let line = super::json_stream::error_event_line(&message);
                    stdout.push_str(&line);
                    stdout.push('\n');
                }
                stdout.clone()
            },
            stderr: {
                stderr.push_str(&format!("dsh: {message}\n"));
                stderr.clone()
            },
            flushed: false,
            checked_adoptable_before_exclusive: checked_before_exclusive.get(),
            idle_rechecks: 0,
        })
    };

    if let Some(message) = &services.loader_error {
        return fail(message.clone(), startup.json, &mut stdout, &mut stderr);
    }
    if !services.core_ready {
        return Err(RunReport {
            effect: RunEffect::ReturnedWithoutExit,
            stdout,
            stderr,
            flushed: false,
            checked_adoptable_before_exclusive: false,
            idle_rechecks: 0,
        });
    }
    if startup
        .session_id
        .as_ref()
        .is_some_and(|id| id.trim().is_empty())
    {
        return fail(
            "headless-runner: sessionId must not be blank".to_owned(),
            startup.json,
            &mut stdout,
            &mut stderr,
        );
    }
    if let Some(mode) = &startup.permission_mode {
        if !services.permission_presets {
            return fail(
                "headless --permission-mode requires the permissionPresets service".to_owned(),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
        if !services.known_presets.iter().any(|known| known == mode) {
            let known = services.known_presets.join(", ");
            return fail(
                format!("permission: unknown preset \"{mode}\" (known: {known})"),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
    }
    if startup.approval_policy.is_some() && !services.approval {
        return fail(
            "headless --approval-policy requires the approval service".to_owned(),
            startup.json,
            &mut stdout,
            &mut stderr,
        );
    }
    if let Some(roots) = &startup.additional_writable_roots {
        if !roots.is_empty() {
            let covered = services.sandbox_roots.as_ref().is_some_and(|granted| {
                roots
                    .iter()
                    .all(|root| granted.iter().any(|have| have == root))
            });
            if !covered {
                return fail(
                    "headless --add-dir requires the sandbox-policy row to include headlessStartup.additionalWritableRoots; check the profile overlays".to_owned(),
                    startup.json,
                    &mut stdout,
                    &mut stderr,
                );
            }
        }
    }

    let task = match startup.task.as_deref() {
        None | Some("-") => services.stdin.clone(),
        Some(task) => task.to_owned(),
    };
    if task.trim().is_empty() {
        return fail(
            "a task is required, for example: dsh --profile headless \"run the tests\"".to_owned(),
            startup.json,
            &mut stdout,
            &mut stderr,
        );
    }

    if let Some(session_id) = &startup.session_id {
        if !services.session_persistence {
            return fail(
                "headless --session-id requires the sessionPersistence service; the Session would not survive this process".to_owned(),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
        if !services.session_query {
            return fail(
                "headless --session-id requires the sessionQuery service; dsh-base provides it"
                    .to_owned(),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
        if services.live_agent {
            checked_before_exclusive.set(true);
            if let Err(issue) = assert_adoptable(
                &services.header,
                &services.events,
                session_id,
                &services.cwd,
            ) {
                return fail(issue.message, startup.json, &mut stdout, &mut stderr);
            }
            return fail(
                format!(
                    "session \"{session_id}\" is live in this process, so the one-shot runner cannot own an exclusive run interval"
                ),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
        if !services.session_found {
            return fail(
                format!(
                    "session \"{session_id}\" does not exist; omit --session-id to start a new Session"
                ),
                startup.json,
                &mut stdout,
                &mut stderr,
            );
        }
        if let Err(issue) = assert_adoptable(
            &services.header,
            &services.events,
            session_id,
            &services.cwd,
        ) {
            return fail(issue.message, startup.json, &mut stdout, &mut stderr);
        }
        let header = services
            .header_after_idle
            .as_ref()
            .unwrap_or(&services.header);
        let events =
            if services.events_after_idle.is_empty() && services.header_after_idle.is_none() {
                services.events.as_slice()
            } else {
                services.events_after_idle.as_slice()
            };
        if let Err(issue) = assert_adoptable(header, events, session_id, &services.cwd) {
            return fail(issue.message, startup.json, &mut stdout, &mut stderr);
        }
    }

    Ok(())
}

fn render_owned_run(startup: &HeadlessStartup, services: &HeadlessServices) -> RunReport {
    let looks = settle_looks(services);
    let Some(rechecks) = looks_until_settled(&looks) else {
        let message = "headless runner did not observe a stable idle after nested subagent work";
        let mut stdout = String::new();
        if startup.json {
            stdout.push_str(&super::json_stream::error_event_line(message));
            stdout.push('\n');
        }
        return RunReport {
            effect: RunEffect::Exit(1),
            stdout,
            stderr: format!("dsh: {message}\n"),
            flushed: false,
            checked_adoptable_before_exclusive: false,
            idle_rechecks: u32::try_from(looks.len()).unwrap_or(u32::MAX),
        };
    };
    let idle_rechecks = u32::try_from(rechecks).unwrap_or(u32::MAX);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut json_buf = Vec::new();
    if startup.json {
        let mut projection = project_json_run(&mut json_buf, "session-new", &services.cwd, None);
        for (index, turn) in services.turns.iter().enumerate() {
            let turn_no = (index as u64) + 1;
            projection.push(&ProjectEvent::TurnStart { turn: turn_no });
            if !turn.text.is_empty() {
                projection.push(&ProjectEvent::AssistantMessage {
                    content: vec![AssistantBlock::Text(turn.text.clone())],
                    usage: None,
                    stream: Vec::new(),
                });
            }
            projection.push(&ProjectEvent::TurnEnd {
                turn: turn_no,
                reason: turn.reason.clone(),
            });
        }
        let last = services.turns.last();
        let text = last.map(|turn| turn.text.clone()).unwrap_or_default();
        let reason = last.map(|turn| turn.reason.clone());
        projection.finish(&text, reason.as_ref());
        drop(projection);
        stdout.push_str(&String::from_utf8_lossy(&json_buf));
        if let Some(TurnReason::Error { code, message }) = reason {
            stderr.push_str(&format!("dsh: {code}: {message}\n"));
        }
        let code = match services.turns.last().map(|turn| &turn.reason) {
            Some(TurnReason::Completed) => 0,
            _ => 1,
        };
        return RunReport {
            effect: RunEffect::Exit(code),
            stdout,
            stderr,
            flushed: true,
            checked_adoptable_before_exclusive: false,
            idle_rechecks,
        };
    }
    stderr.push_str(&render_reasoning(&services.reasoning));
    let last = services.turns.last();
    let text = last.map(|turn| turn.text.clone()).unwrap_or_default();
    let reason = last.map(|turn| turn.reason.clone());
    stdout.push_str(&text);
    stdout.push('\n');
    if let Some(TurnReason::Error { code, message }) = &reason {
        stderr.push_str(&format!("dsh: {code}: {message}\n"));
    }
    let code = match reason {
        Some(TurnReason::Completed) => 0,
        _ => 1,
    };
    RunReport {
        effect: RunEffect::Exit(code),
        stdout,
        stderr,
        flushed: true,
        checked_adoptable_before_exclusive: false,
        idle_rechecks,
    }
}

fn settle_looks(services: &HeadlessServices) -> Vec<SettleLook> {
    if !services.settle_looks.is_empty() {
        return services.settle_looks.clone();
    }
    let mut looks = Vec::new();
    for _ in 0..services.subagent_busy_rounds {
        looks.push(SettleLook {
            child_work: true,
            parent_idle: true,
            seq_unchanged: true,
        });
    }
    looks.push(SettleLook {
        child_work: false,
        parent_idle: true,
        seq_unchanged: true,
    });
    looks
}

/// Render reasoning the way the stderr stream does: a `dsh: reasoning:` banner, then chunks, and
/// a closing newline when the last chunk did not end with one.
#[must_use]
pub fn render_reasoning(frames: &[ReasoningFrame]) -> String {
    let mut out = String::new();
    let mut open = false;
    let mut ends_with_newline = true;
    let close = |out: &mut String, open: &mut bool, ends_with_newline: &mut bool| {
        if !*open {
            return;
        }
        if !*ends_with_newline {
            out.push('\n');
        }
        *open = false;
        *ends_with_newline = true;
    };
    for frame in frames {
        match frame {
            ReasoningFrame::Start | ReasoningFrame::End | ReasoningFrame::Close => {
                close(&mut out, &mut open, &mut ends_with_newline);
            }
            ReasoningFrame::Usage => {}
            ReasoningFrame::Reasoning(text) => {
                if text.is_empty() {
                    continue;
                }
                if !open {
                    out.push_str("dsh: reasoning:\n");
                    open = true;
                }
                out.push_str(text);
                ends_with_newline = text.ends_with('\n');
            }
        }
    }
    close(&mut out, &mut open, &mut ends_with_newline);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn startup() -> HeadlessStartup {
        HeadlessStartup {
            task: Some("run the tests".to_owned()),
            session_id: None,
            json: false,
            permission_mode: None,
            approval_policy: None,
            additional_writable_roots: None,
        }
    }

    #[test]
    fn refuses_preset_subagent_missing_cwd_and_cwd_mismatch() {
        let id = "s";
        let header = AdoptionHeader {
            cwd: Some("/work".to_owned()),
            agent_preset: Some("standard".to_owned()),
            ..AdoptionHeader::default()
        };
        let error = assert_adoptable(&header, &[], id, "/work").unwrap_err();
        assert!(
            error
                .message
                .contains("runs under agent preset \"standard\"")
        );
        let header = AdoptionHeader {
            cwd: Some("/work".to_owned()),
            origin: Some("subagent".to_owned()),
            ..AdoptionHeader::default()
        };
        assert!(
            assert_adoptable(&header, &[], id, "/work")
                .unwrap_err()
                .message
                .contains("subagent session")
        );
        let header = AdoptionHeader::default();
        assert!(
            assert_adoptable(&header, &[], id, "/work")
                .unwrap_err()
                .message
                .contains("recorded no working directory")
        );
        let header = AdoptionHeader {
            cwd: Some("/other".to_owned()),
            ..AdoptionHeader::default()
        };
        let error = assert_adoptable(&header, &[], id, "/work").unwrap_err();
        assert!(
            error
                .message
                .contains("was recorded in \"/other\", not \"/work\"")
        );
    }

    #[test]
    fn malformed_preset_is_not_treated_as_absent() {
        let header = AdoptionHeader {
            cwd: Some("/work".to_owned()),
            ..AdoptionHeader::default()
        };
        let error =
            assert_adoptable(&header, &[AdoptionEvent::MalformedPreset], "s", "/work").unwrap_err();
        assert!(error.message.contains("malformed agent-preset/selected"));
    }

    #[test]
    fn selected_preset_overrides_an_empty_header() {
        let header = AdoptionHeader {
            cwd: Some("/work".to_owned()),
            ..AdoptionHeader::default()
        };
        let error = assert_adoptable(
            &header,
            &[AdoptionEvent::PresetSelected("ptc".to_owned())],
            "s",
            "/work",
        )
        .unwrap_err();
        assert!(error.message.contains("agent preset \"ptc\""));
    }

    #[test]
    fn persistence_is_required_before_a_live_agent_check() {
        let mut startup = startup();
        startup.session_id = Some("live".to_owned());
        let mut services = HeadlessServices {
            live_agent: true,
            session_persistence: false,
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(
            report
                .stderr
                .contains("requires the sessionPersistence service")
        );
        assert!(!report.checked_adoptable_before_exclusive);
        services.session_persistence = true;
        services.session_query = false;
        let report = run_headless(&startup, &services);
        assert!(report.stderr.contains("requires the sessionQuery service"));
    }

    #[test]
    fn a_live_agent_is_named_for_its_mismatch_before_the_exclusive_refusal() {
        let mut startup = startup();
        startup.session_id = Some("live".to_owned());
        let services = HeadlessServices {
            live_agent: true,
            header: AdoptionHeader {
                cwd: Some("/elsewhere".to_owned()),
                ..AdoptionHeader::default()
            },
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(report.stderr.contains("was recorded in \"/elsewhere\""));
        assert!(report.checked_adoptable_before_exclusive);
        assert!(!report.stderr.contains("exclusive run interval"));
    }

    #[test]
    fn an_adoptable_live_agent_is_refused_as_exclusive() {
        let mut startup = startup();
        startup.session_id = Some("live".to_owned());
        let services = HeadlessServices {
            live_agent: true,
            header: AdoptionHeader {
                cwd: Some("/work".to_owned()),
                ..AdoptionHeader::default()
            },
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(report.stderr.contains("exclusive run interval"));
        assert!(report.checked_adoptable_before_exclusive);
        assert!(!report.flushed);
    }

    #[test]
    fn a_missing_session_does_not_start_a_new_one() {
        let mut startup = startup();
        startup.session_id = Some("missing".to_owned());
        let services = HeadlessServices {
            session_found: false,
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(report.stderr.contains("does not exist; omit --session-id"));
        assert!(!report.flushed);
    }

    #[test]
    fn permission_and_add_dir_are_checked_before_stdin() {
        let mut startup = startup();
        startup.task = None;
        startup.permission_mode = Some("yolo".to_owned());
        let services = HeadlessServices {
            permission_presets: false,
            stdin: String::new(),
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(
            report
                .stderr
                .contains("requires the permissionPresets service")
        );
        startup.permission_mode = None;
        startup.additional_writable_roots = Some(vec!["/repo/.git".to_owned()]);
        let services = HeadlessServices {
            sandbox_roots: None,
            stdin: String::new(),
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert!(report.stderr.contains("additionalWritableRoots"));
    }

    #[test]
    fn exit_code_follows_the_last_turn_and_reasoning_uses_the_dsh_prefix() {
        let mut startup = startup();
        let services = HeadlessServices {
            reasoning: vec![
                ReasoningFrame::Reasoning("think".to_owned()),
                ReasoningFrame::Close,
            ],
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert_eq!(report.effect, RunEffect::Exit(0));
        assert!(report.flushed);
        assert_eq!(report.stdout, "done\n");
        assert!(report.stderr.contains("dsh: reasoning:\nthink\n"));
        startup.json = true;
        let services = HeadlessServices {
            turns: vec![ScriptedTurn {
                text: "nope".to_owned(),
                reason: TurnReason::Error {
                    code: "MODEL".to_owned(),
                    message: "unavailable".to_owned(),
                },
            }],
            reasoning: vec![ReasoningFrame::Reasoning("hidden".to_owned())],
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &services);
        assert_eq!(report.effect, RunEffect::Exit(1));
        assert!(report.stderr.contains("dsh: MODEL: unavailable"));
        assert!(!report.stderr.contains("dsh: reasoning:"));
    }

    #[test]
    fn a_missing_core_service_does_not_request_exit() {
        let services = HeadlessServices {
            core_ready: false,
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup(), &services);
        assert_eq!(report.effect, RunEffect::ReturnedWithoutExit);
        assert!(!report.flushed);
    }

    #[test]
    fn blank_session_id_fails_in_the_runner() {
        let mut startup = startup();
        startup.session_id = Some("   ".to_owned());
        let report = run_headless(&startup, &HeadlessServices::default());
        assert!(report.stderr.contains("sessionId must not be blank"));
    }

    #[test]
    fn child_work_is_rechecked_until_the_parent_is_stably_idle() {
        let mut services = HeadlessServices {
            subagent_busy_rounds: 2,
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup(), &services);
        assert_eq!(report.effect, RunEffect::Exit(0));
        assert_eq!(report.idle_rechecks, 3);
        services.settle_looks = vec![
            SettleLook {
                child_work: true,
                parent_idle: true,
                seq_unchanged: true,
            },
            SettleLook {
                child_work: false,
                parent_idle: false,
                seq_unchanged: true,
            },
            SettleLook {
                child_work: false,
                parent_idle: true,
                seq_unchanged: false,
            },
        ];
        let report = run_headless(&startup(), &services);
        assert_eq!(report.effect, RunEffect::Exit(1));
        assert!(!report.flushed);
        assert!(report.stderr.contains("did not observe a stable idle"));
    }

    #[test]
    fn a_second_live_claim_keeps_adoptability_ahead_of_the_exclusive_refusal() {
        let table = LiveTable::new();
        assert!(table.try_claim("live"));
        let mut startup = startup();
        startup.session_id = Some("live".to_owned());
        let adoptable = HeadlessServices {
            live_agent: table.contains("live"),
            header: AdoptionHeader {
                cwd: Some("/work".to_owned()),
                ..AdoptionHeader::default()
            },
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &adoptable);
        assert!(report.stderr.contains("exclusive run interval"));
        assert!(report.checked_adoptable_before_exclusive);
        let mismatch = HeadlessServices {
            live_agent: table.contains("live"),
            header: AdoptionHeader {
                cwd: Some("/elsewhere".to_owned()),
                ..AdoptionHeader::default()
            },
            ..HeadlessServices::default()
        };
        let report = run_headless(&startup, &mismatch);
        assert!(report.stderr.contains("was recorded in \"/elsewhere\""));
        assert!(!report.stderr.contains("exclusive run interval"));
        table.release("live");
    }

    #[test]
    fn a_log_without_cwd_fails_closed_and_a_recorded_cwd_can_be_adopted() {
        let path = std::env::temp_dir().join(format!(
            "girder-adopt-{}-{}.jsonl.zst",
            std::process::id(),
            crate::now_millis()
        ));
        let _ = std::fs::remove_file(&path);
        let bare = "{\"type\":\"session\",\"version\":4,\"id\":\"s\"}\n";
        std::fs::write(&path, zstd::encode_all(bare.as_bytes(), 3).expect("frame")).expect("write");
        let log = load_adoption_log(&path).expect("read").expect("present");
        assert!(log.header.cwd.is_none());
        assert!(
            assert_adoptable(&log.header, &log.events, "s", "/work")
                .unwrap_err()
                .message
                .contains("recorded no working directory")
        );
        let recorded = "{\"type\":\"session\",\"version\":4,\"id\":\"s\",\"cwd\":\"/work\",\"origin\":\"subagent\"}\n{\"type\":\"agent-preset/selected\",\"data\":{\"agentPreset\":7}}\n";
        std::fs::write(
            &path,
            zstd::encode_all(recorded.as_bytes(), 3).expect("frame"),
        )
        .expect("rewrite");
        let log = load_adoption_log(&path).expect("read").expect("present");
        assert_eq!(log.header.cwd.as_deref(), Some("/work"));
        assert!(
            assert_adoptable(&log.header, &log.events, "s", "/work")
                .unwrap_err()
                .message
                .contains("malformed agent-preset/selected")
        );
        let clean = "{\"type\":\"session\",\"version\":4,\"id\":\"s\",\"cwd\":\"/work\"}\n";
        std::fs::write(&path, zstd::encode_all(clean.as_bytes(), 3).expect("frame"))
            .expect("rewrite");
        let log = load_adoption_log(&path).expect("read").expect("present");
        assert!(assert_adoptable(&log.header, &log.events, "s", "/work").is_ok());
        assert!(
            assert_adoptable(&log.header, &log.events, "s", "/other")
                .unwrap_err()
                .message
                .contains("not \"/other\"")
        );
        let _ = std::fs::remove_file(&path);
        assert!(load_adoption_log(&path).expect("missing").is_none());
    }
}
