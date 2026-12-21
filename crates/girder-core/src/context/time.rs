//! Durable per-step clock context. Upstream `packages/context/time-context`.
//!
//! Eligible steps append a sourced user-role reading with the current time, the browser-zone
//! policy, and elapsed time. Default `refreshIntervalMs` is 600000. Mixed or missing browser
//! zones tell the model to ask the user to clarify.

use crate::session::SessionEvent;
use crate::session::message::{Message, MessageSource, Role};
use crate::util::brand::MessageId;

/// Default minimum milliseconds between durable injections.
pub const DEFAULT_REFRESH_INTERVAL_MS: u64 = 600_000;

/// Browser-zone facts for the open turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrowserZone {
    /// Exactly one canonical zone.
    Resolved(String),
    /// More than one distinct zone.
    Mixed(Vec<String>),
    /// No zone was reported.
    Missing,
}

/// Projection-like fold of time-context state from the durable log.
#[derive(Clone, Debug, Default)]
pub struct TimeContextState {
    /// Time of the latest model-visible event.
    pub last_message_time: Option<u64>,
    /// Time of the latest durable injection.
    pub last_injection_time: Option<u64>,
    /// Latest injection time in the open turn.
    pub last_turn_injection_time: Option<u64>,
    /// Latest entered turn.
    pub browser_turn: Option<u64>,
    /// Distinct reported zones in encounter order.
    pub browser_time_zones: Vec<String>,
}

/// Folds `timeContext` projection state from session events and their timestamps.
#[must_use]
pub fn fold_state(events: &[SessionEvent], times: &[Option<u64>]) -> TimeContextState {
    let mut state = TimeContextState::default();
    for (index, event) in events.iter().enumerate() {
        let time = times.get(index).copied().flatten();
        match event {
            SessionEvent::TurnStart { turn } => {
                state.last_turn_injection_time = None;
                state.browser_turn = Some(*turn);
                state.browser_time_zones.clear();
            }
            SessionEvent::TurnEnd { .. } => {
                state.last_turn_injection_time = None;
            }
            SessionEvent::UserMessage { message } => {
                if let Some(time) = time {
                    state.last_message_time = Some(time);
                }
                if let Some(zone) = reported_zone(message)
                    && state.browser_turn.is_some()
                    && !state.browser_time_zones.iter().any(|seen| seen == &zone)
                {
                    state.browser_time_zones.push(zone);
                }
                if matches!(message.source, MessageSource::TimeContext { .. })
                    && let Some(time) = time
                {
                    state.last_injection_time = Some(time);
                    state.last_turn_injection_time = Some(time);
                }
            }
            SessionEvent::AssistantMessage { .. } | SessionEvent::ToolResult { .. } => {
                if let Some(time) = time {
                    state.last_message_time = Some(time);
                }
            }
            _ => {}
        }
    }
    state
}

/// JSON fold of [`TimeContextState`] using recorded event timestamps.
#[must_use]
pub fn fold_state_json(events: &[SessionEvent], times: &[Option<u64>]) -> serde_json::Value {
    let state = fold_state(events, times);
    serde_json::json!({
        "lastMessageTime": state.last_message_time,
        "lastInjectionTime": state.last_injection_time,
        "lastTurnInjectionTime": state.last_turn_injection_time,
        "browserTurn": state.browser_turn,
        "browserTimeZones": state.browser_time_zones,
    })
}

fn reported_zone(message: &Message) -> Option<String> {
    match &message.source {
        MessageSource::User {
            client_time_zone, ..
        } => client_time_zone.clone(),
        _ => None,
    }
}

/// Derives unique, mixed, or missing browser-zone facts.
#[must_use]
pub fn derive_browser_zone(entered: &[String], proposed: &[Message]) -> BrowserZone {
    let mut zones: Vec<String> = entered.to_vec();
    for message in proposed {
        if let Some(zone) = reported_zone(message)
            && !zones.iter().any(|seen| seen == &zone)
        {
            zones.push(zone);
        }
    }
    zones.sort();
    zones.dedup();
    match zones.as_slice() {
        [] => BrowserZone::Missing,
        [one] => BrowserZone::Resolved(one.clone()),
        _ => BrowserZone::Mixed(zones),
    }
}

/// Model-facing policy line. Mixed and missing both ask the user to clarify.
#[must_use]
pub fn render_browser_zone(context: &BrowserZone) -> String {
    match context {
        BrowserZone::Resolved(zone) => format!(
            "Browser time zone for this request: {zone}. Interpret otherwise-unqualified dates and times in this zone."
        ),
        BrowserZone::Mixed(zones) => {
            let json = serde_json::to_string(zones).unwrap_or_else(|_| "[]".to_owned());
            format!(
                "Browser time zone for this request: mixed {json}. Ask the user to clarify otherwise-unqualified dates and times."
            )
        }
        BrowserZone::Missing => {
            "Browser time zone for this request: unavailable. Ask the user to clarify otherwise-unqualified dates and times.".to_owned()
        }
    }
}

/// Compact whole-second elapsed duration. Backward clocks clamp to zero.
#[must_use]
pub fn format_duration(elapsed_ms: i64) -> String {
    let total = u64::try_from(elapsed_ms.max(0) / 1000).unwrap_or(0);
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    parts.push(format!("{seconds}s"));
    parts.join(" ")
}

/// Process fallback zone: `$TZ`, then `/etc/localtime`, then `UTC`.
#[must_use]
pub fn process_time_zone() -> String {
    if let Ok(raw) = std::env::var("TZ") {
        let raw = raw.trim().trim_start_matches(':');
        if !raw.is_empty() {
            return raw.to_owned();
        }
    }
    if let (Ok(canon), Ok(root)) = (
        std::fs::canonicalize("/etc/localtime"),
        std::fs::canonicalize("/usr/share/zoneinfo"),
    ) && let Ok(relative) = canon.strip_prefix(&root)
        && let Some(name) = relative.to_str()
        && name != "Etc/Unknown"
    {
        return name.to_owned();
    }
    "UTC".to_owned()
}

/// ISO-shaped timestamp with numeric offset and IANA zone.
#[must_use]
pub fn format_timestamp(now_ms: u64, zone: &str) -> String {
    let secs = i64::try_from(now_ms / 1000).unwrap_or(0);
    if let Some(formatted) = format_with_date(secs, zone) {
        return formatted;
    }
    format_utc(now_ms, zone)
}

fn format_with_date(secs: i64, zone: &str) -> Option<String> {
    let output = std::process::Command::new("date")
        .env("TZ", zone)
        .arg(format!("-d@{secs}"))
        .arg("+%Y-%m-%dT%H:%M:%S%z")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8(output.stdout).ok()?;
    let raw = raw.trim();
    if raw.len() < 20 {
        return None;
    }
    let (stamp, offset) = raw.split_at(raw.len() - 5);
    let offset = if offset.len() == 5 {
        format!("{}:{}", &offset[..3], &offset[3..])
    } else {
        offset.to_owned()
    };
    Some(format!("{stamp}{offset}[{zone}]"))
}

fn format_utc(now_ms: u64, zone: &str) -> String {
    let secs = now_ms / 1000;
    let days = secs / 86_400;
    let tod = secs % 86_400;
    let hour = tod / 3600;
    let minute = (tod % 3600) / 60;
    let second = tod % 60;
    let (year, month, day) = civil_from_days(i64::try_from(days).unwrap_or(0));
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}+00:00[{zone}]")
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (
        i32::try_from(y).unwrap_or(1970),
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

/// Whether an injection is due given the refresh interval.
#[must_use]
pub fn injection_due(state: &TimeContextState, now_ms: u64, refresh_interval_ms: u64) -> bool {
    if refresh_interval_ms == 0 {
        return true;
    }
    match state.last_injection_time {
        Some(last) if now_ms >= last && now_ms - last < refresh_interval_ms => false,
        _ => true,
    }
}

/// Renders the three-line durable reading.
#[must_use]
pub fn render_reading(
    now_ms: u64,
    turn: u64,
    step: u64,
    previous: Option<u64>,
    zone: &str,
    browser: &BrowserZone,
) -> String {
    let elapsed = previous
        .map(|prev| format_duration(i64::try_from(now_ms.saturating_sub(prev)).unwrap_or(0)))
        .unwrap_or_else(|| "unavailable".to_owned());
    let baseline = if step == 1 {
        "model-visible message"
    } else {
        "step context"
    };
    format!(
        "Time sampled while preparing turn {turn}, step {step}: {}\n{}\nElapsed since the preceding {baseline}: {elapsed}.",
        format_timestamp(now_ms, zone),
        render_browser_zone(browser),
    )
}

/// Builds the durable time-context message.
#[must_use]
pub fn time_message(id: MessageId, text: String) -> Message {
    Message::new(
        id,
        Role::User,
        MessageSource::TimeContext {
            form: Some(crate::session::message::ContextForm::Snapshot),
            sections: vec![crate::session::message::ContextSnapshotSection {
                name: "time-context".to_owned(),
                text: text.clone(),
            }],
        },
        vec![crate::llm::ContentBlock::Text { text }],
    )
}

/// Private `timeContext` projection. Upstream `packages/context/time-context`.
///
/// [`Projection::apply`] folds browser-zone facts. Wall times come from the session log through
/// [`fold_state_json`] when the Host has recorded timestamps.
pub struct TimeContextProjection;

impl crate::session::projection::Projection for TimeContextProjection {
    fn key(&self) -> &'static str {
        "timeContext"
    }

    fn init(&self) -> serde_json::Value {
        serde_json::json!({
            "lastMessageTime": serde_json::Value::Null,
            "lastInjectionTime": serde_json::Value::Null,
            "lastTurnInjectionTime": serde_json::Value::Null,
            "browserTurn": serde_json::Value::Null,
            "browserTimeZones": [],
        })
    }

    fn apply(
        &self,
        mut state: serde_json::Value,
        event: &crate::session::SessionEvent,
        _seq: crate::session::projection::Seq,
    ) -> serde_json::Value {
        let Some(object) = state.as_object_mut() else {
            return state;
        };
        match event {
            crate::session::SessionEvent::TurnStart { turn } => {
                object.insert("lastTurnInjectionTime".to_owned(), serde_json::Value::Null);
                object.insert("browserTurn".to_owned(), serde_json::json!(turn));
                object.insert("browserTimeZones".to_owned(), serde_json::json!([]));
            }
            crate::session::SessionEvent::TurnEnd { .. } => {
                object.insert("lastTurnInjectionTime".to_owned(), serde_json::Value::Null);
            }
            crate::session::SessionEvent::UserMessage { message } => {
                if object
                    .get("browserTurn")
                    .is_some_and(|value| !value.is_null())
                    && let Some(zone) = reported_zone(message)
                {
                    let mut zones = object
                        .get("browserTimeZones")
                        .and_then(serde_json::Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if !zones
                        .iter()
                        .any(|seen| seen.as_str() == Some(zone.as_str()))
                    {
                        zones.push(serde_json::json!(zone));
                        object.insert(
                            "browserTimeZones".to_owned(),
                            serde_json::Value::Array(zones),
                        );
                    }
                }
            }
            _ => {}
        }
        state
    }

    fn in_summary(&self) -> bool {
        false
    }
}
