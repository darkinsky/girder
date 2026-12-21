//! Opt-in tmux location context. Upstream `packages/context/tmux-context`.
//!
//! Injects on the first step of a turn when the rendered location changed. A process that merely
//! inherited `$TMUX`/`$TMUX_PANE` without owning the pane tty injects nothing. Query failure is a
//! no-op and does not fail the turn.

use crate::session::SessionEvent;
use crate::session::message::{Message, MessageSource, Role};
use crate::util::brand::MessageId;

const READING_PREFIX: &str = "tmux location (turn ";
const FIELD_SEP: &str = "\\t";

/// Parsed tmux location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TmuxLocation {
    /// Session name.
    pub session_name: String,
    /// Window index.
    pub window_index: String,
    /// Window name.
    pub window_name: String,
    /// Pane index.
    pub pane_index: String,
    /// Pane id.
    pub pane_id: String,
    /// Window active flag.
    pub window_active: String,
    /// Pane active flag.
    pub pane_active: String,
    /// Compact pane-tree layout.
    pub window_layout: String,
}

/// Latest durable tmux injection: stable state block and event time.
#[must_use]
pub fn previous_injection(events: &[SessionEvent], times: &[Option<u64>]) -> Option<(String, u64)> {
    for (index, event) in events.iter().enumerate().rev() {
        if let SessionEvent::UserMessage { message } = event
            && matches!(message.source, MessageSource::TmuxContext { .. })
        {
            let text = message.text();
            let newline = text.find('\n').unwrap_or(text.len());
            let state = if newline == text.len() {
                String::new()
            } else {
                text[newline + 1..].to_owned()
            };
            let time = times.get(index).copied().flatten().unwrap_or(0);
            return Some((state, time));
        }
    }
    None
}

/// Latest durable tmux injection using only recorded timestamps.
#[must_use]
pub fn previous_injection_timed(
    events: &[SessionEvent],
    times: &[Option<u64>],
) -> Option<(String, Option<u64>)> {
    for (index, event) in events.iter().enumerate().rev() {
        if let SessionEvent::UserMessage { message } = event
            && matches!(message.source, MessageSource::TmuxContext { .. })
        {
            let text = message.text();
            let newline = text.find('\n').unwrap_or(text.len());
            let state = if newline == text.len() {
                String::new()
            } else {
                text[newline + 1..].to_owned()
            };
            return Some((state, times.get(index).copied().flatten()));
        }
    }
    None
}

/// JSON fold of the private `tmuxContext` projection.
#[must_use]
pub fn fold_state_json(events: &[SessionEvent], times: &[Option<u64>]) -> serde_json::Value {
    match previous_injection_timed(events, times) {
        Some((state, Some(time))) => serde_json::json!({ "state": state, "time": time }),
        Some((state, None)) => {
            serde_json::json!({ "state": state, "time": serde_json::Value::Null })
        }
        None => serde_json::Value::Null,
    }
}

/// Stable state block compared for change suppression.
#[must_use]
pub fn render_state(location: &TmuxLocation) -> String {
    format!(
        "session {}, window {} {}, pane {} {}\nwindow active={}, pane active={}, layout {}",
        location.session_name,
        location.window_index,
        serde_json::to_string(&location.window_name).unwrap_or_else(|_| "\"\"".to_owned()),
        location.pane_index,
        location.pane_id,
        location.window_active,
        location.pane_active,
        location.window_layout
    )
}

/// Full durable reading including the turn preamble.
#[must_use]
pub fn render_reading(location: &TmuxLocation, turn: u64) -> String {
    format!("{READING_PREFIX}{turn}):\n{}", render_state(location))
}

/// Queries this process's tmux location, or `None` when not genuinely in the named pane.
#[must_use]
pub fn query_location() -> Option<TmuxLocation> {
    let pane = std::env::var("TMUX_PANE").ok().filter(|v| !v.is_empty())?;
    let pid = std::process::id();
    let self_tty = tty_of(pid)?;
    let pane_tty = tmux_display(&pane, "#{pane_tty}")?;
    if pane_tty != format!("/dev/{self_tty}") {
        return None;
    }
    let format = [
        "#{session_name}",
        "#{window_index}",
        "#{window_name}",
        "#{pane_index}",
        "#{pane_id}",
        "#{window_active}",
        "#{pane_active}",
        "#{window_layout}",
    ]
    .join(FIELD_SEP);
    let line = tmux_display(&pane, &format)?;
    let parts: Vec<&str> = line.split(FIELD_SEP).collect();
    if parts.len() != 8 {
        return None;
    }
    if parts[4].is_empty() {
        return None;
    }
    Some(TmuxLocation {
        session_name: parts[0].to_owned(),
        window_index: parts[1].to_owned(),
        window_name: parts[2].to_owned(),
        pane_index: parts[3].to_owned(),
        pane_id: parts[4].to_owned(),
        window_active: parts[5].to_owned(),
        pane_active: parts[6].to_owned(),
        window_layout: parts[7].to_owned(),
    })
}

fn tty_of(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "tty=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let tty = String::from_utf8_lossy(&output.stdout)
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>();
    if tty.is_empty() || tty == "?" {
        None
    } else {
        Some(tty)
    }
}

fn tmux_display(pane: &str, format: &str) -> Option<String> {
    let output = std::process::Command::new("tmux")
        .args(["display-message", "-t", pane, "-p", format])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_owned();
    if line.is_empty() { None } else { Some(line) }
}

/// Whether an injection is due under the optional refresh floor.
#[must_use]
pub fn injection_due(
    previous: Option<&(String, u64)>,
    now_ms: u64,
    refresh_interval_ms: u64,
) -> bool {
    if refresh_interval_ms == 0 {
        return true;
    }
    match previous {
        Some((_, time)) if now_ms >= *time && now_ms - *time < refresh_interval_ms => false,
        _ => true,
    }
}

/// Builds the durable tmux-context message.
#[must_use]
pub fn tmux_message(id: MessageId, text: String) -> Message {
    Message::new(
        id,
        Role::User,
        MessageSource::TmuxContext {
            form: Some(crate::session::message::ContextForm::Snapshot),
            sections: vec![crate::session::message::ContextSnapshotSection {
                name: "tmux-context".to_owned(),
                text: text.clone(),
            }],
        },
        vec![crate::llm::ContentBlock::Text { text }],
    )
}

/// Private `tmuxContext` projection. Upstream `packages/context/tmux-context`.
pub struct TmuxContextProjection;

impl crate::session::projection::Projection for TmuxContextProjection {
    fn key(&self) -> &'static str {
        "tmuxContext"
    }

    fn init(&self) -> serde_json::Value {
        serde_json::Value::Null
    }

    fn apply(
        &self,
        state: serde_json::Value,
        event: &crate::session::SessionEvent,
        _seq: crate::session::projection::Seq,
    ) -> serde_json::Value {
        let crate::session::SessionEvent::UserMessage { message } = event else {
            return state;
        };
        if !matches!(message.source, MessageSource::TmuxContext { .. }) {
            return state;
        }
        let text = message.text();
        let newline = text.find('\n').unwrap_or(text.len());
        let stable = if newline == text.len() {
            String::new()
        } else {
            text[newline + 1..].to_owned()
        };
        serde_json::json!({ "state": stable, "time": serde_json::Value::Null })
    }

    fn in_summary(&self) -> bool {
        false
    }
}
