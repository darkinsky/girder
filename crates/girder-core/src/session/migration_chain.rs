//! Whole-log session migration from released v0 through the current Girder event model.
//!
//! The row migrator can rewrite one JSON object, which is not enough for `v1 → v2` or `v2 → v3`:
//! those edges fold rows together or insert a system head and then renumber the log. This module
//! reads one compressed session file, walks the released chain, and projects the current envelope
//! onto [`SessionEvent`]. A log this build already wrote stays on the flat decoder.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use serde_json::{Map, Value};

use crate::api::remote::SessionHeaderMeta;
use crate::llm::ContentBlock;
use crate::session::message::{ContextForm, Message, MessageSource, Role};
use crate::session::migration_steps::{self, MigrationError};
use crate::session::{SessionError, SessionEvent, TurnEndReason};
use crate::util::brand::{AgentId, MessageId, ToolCallId};

/// A session log after migration into this build's event model.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoredSession {
    /// Header fields carried into the current catalog record.
    pub header: SessionHeaderMeta,
    /// Events in log order, with the durable millisecond timestamp when the row had one.
    pub events: Vec<(SessionEvent, Option<u64>)>,
}

/// Reads a session file, migrating an older released log before projection.
///
/// # Errors
///
/// Returns the same I/O, compression, and corruption errors as the flat reader. A log whose
/// generation is newer than this build returns [`SessionError::FormatTooNew`]. A log that is old
/// enough to migrate, but whose rows violate that migration, returns
/// [`SessionError::MigrationInvalid`] or [`SessionError::MigrationUnsupported`].
pub fn read_session_artifact(path: &Path) -> Result<RestoredSession, SessionError> {
    let text = read_log_text(path)?;
    if text.trim().is_empty() {
        return Ok(RestoredSession::default());
    }
    restore_text(&text, Some(path))
}

/// Only native rows can be acknowledged by a native append. Released envelopes can expand
/// or disappear during projection, so projected positions are not their durable watermarks.
pub(super) fn native_upload_snapshot(path: &Path) -> Option<RestoredSession> {
    let rows = numbered_rows(&read_log_text(path).ok()?).ok()?;
    let (_, first) = rows.first()?;
    if header_version(first)
        .is_some_and(|version| version != crate::FormatVersion::CURRENT.as_number())
        || rows.iter().any(|(_, row)| is_envelope(row))
    {
        return None;
    }
    let mut snapshot = decode_native(&rows).ok()?;
    if header_version(first).is_none() {
        snapshot.header.created_at = snapshot.events.first()?.1?;
    }
    Some(snapshot)
}

pub(crate) fn restore_text(
    text: &str,
    path: Option<&Path>,
) -> Result<RestoredSession, SessionError> {
    let rows = numbered_rows(text)?;
    let Some((_, first)) = rows.first() else {
        return Ok(RestoredSession::default());
    };
    let version = header_version(first);
    if matches!(version, Some(version) if version > 4) {
        return Err(SessionError::FormatTooNew {
            stored: version.unwrap_or(5),
            current: 4,
        });
    }
    let migrate = match version {
        Some(version) if version < 4 => true,
        Some(4) => rows.iter().skip(1).any(|(_, row)| is_envelope(row)),
        _ => false,
    };
    if !migrate {
        return decode_native(&rows);
    }
    let values: Vec<Value> = rows.into_iter().map(|(_, value)| value).collect();
    let (header, events) = decode_released(&values, version.unwrap_or(0))?;
    let children = if header.version <= 3 {
        historical_children(path, &header.id)?
    } else {
        Vec::new()
    };
    let (header, events) = migrate_released(header, events, &children).map_err(into_session)?;
    let mut restored = project_current(&header, &events).map_err(into_session)?;
    if restored.header.agent_preset.is_none() {
        restored.header.agent_preset = preset_from_events(&events);
    }
    Ok(restored)
}

fn read_log_text(path: &Path) -> Result<String, SessionError> {
    let mut bytes = Vec::new();
    File::open(path)?.read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Ok(String::new());
    }
    let decoded = zstd::decode_all(bytes.as_slice())
        .map_err(|error| SessionError::Compression(error.to_string()))?;
    String::from_utf8(decoded)
        .map_err(|error| SessionError::Compression(format!("session log is not UTF-8: {error}")))
}

fn numbered_rows(text: &str) -> Result<Vec<(usize, Value)>, SessionError> {
    let mut rows = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value = serde_json::from_str(line).map_err(|source| SessionError::Corrupt {
            line: index + 1,
            source,
        })?;
        rows.push((index + 1, value));
    }
    Ok(rows)
}

fn header_version(value: &Value) -> Option<u64> {
    if value.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    value.get("version").and_then(Value::as_u64)
}

fn is_envelope(value: &Value) -> bool {
    value.get("seq").and_then(Value::as_u64).is_some()
        && value.get("data").and_then(Value::as_object).is_some()
}

fn decode_native(rows: &[(usize, Value)]) -> Result<RestoredSession, SessionError> {
    let mut header = SessionHeaderMeta::default();
    let mut events = Vec::new();
    for (line, value) in rows {
        if header_version(value).is_some() {
            if header.created_at == 0 && header.cwd.is_none() && events.is_empty() {
                header = serde_json::from_value(value.clone()).unwrap_or_default();
            }
            continue;
        }
        let time = value.get("time").and_then(Value::as_u64);
        let event =
            serde_json::from_value(value.clone()).map_err(|source| SessionError::Corrupt {
                line: *line,
                source,
            })?;
        events.push((event, time));
    }
    Ok(RestoredSession { header, events })
}

#[derive(Clone, Debug)]
struct LogicalHeader {
    version: u64,
    id: String,
    created_at: i64,
    is_seeded: bool,
    delegation_depth: u64,
    cwd: Option<String>,
    parent_session: Option<String>,
    origin: Option<String>,
    agent_preset: Option<String>,
    inherited: usize,
}

#[derive(Clone, Debug)]
struct Row {
    type_: String,
    seq: usize,
    time: i64,
    data: Map<String, Value>,
    ignorable: bool,
    sources: Option<Vec<usize>>,
    surface: Option<Value>,
}

#[derive(Debug)]
enum Failure {
    Invalid(String),
    Unsupported(String),
}

fn into_session(error: Failure) -> SessionError {
    match error {
        Failure::Invalid(reason) => SessionError::MigrationInvalid(reason),
        Failure::Unsupported(reason) => SessionError::MigrationUnsupported(reason),
    }
}

fn invalid(reason: impl Into<String>) -> Failure {
    Failure::Invalid(reason.into())
}

fn unsupported(reason: impl Into<String>) -> Failure {
    Failure::Unsupported(reason.into())
}

fn migration_failure(error: MigrationError) -> Failure {
    let reason = error.to_string();
    if error.is_unsupported() {
        unsupported(reason)
    } else {
        invalid(reason)
    }
}

fn decode_released(
    values: &[Value],
    version: u64,
) -> Result<(LogicalHeader, Vec<Row>), SessionError> {
    let Some(header_value) = values.first() else {
        return Err(SessionError::MigrationInvalid(
            "session log has no header".to_owned(),
        ));
    };
    let header = parse_header(header_value, version).map_err(into_session)?;
    let mut events = Vec::new();
    let mut count = 0usize;
    for (index, value) in values.iter().enumerate().skip(1) {
        if version <= 1 && is_packed(value) {
            let packed = expand_packed(value, index, count).map_err(into_session)?;
            count += packed.len();
            events.extend(packed);
        } else {
            let row = parse_row(value, index, count).map_err(into_session)?;
            count += 1;
            events.push(row);
        }
    }
    if header.inherited > events.len() {
        return Err(SessionError::MigrationInvalid(
            "Session inheritedEventCount exceeds its event count".to_owned(),
        ));
    }
    Ok((header, events))
}

fn parse_header(value: &Value, version: u64) -> Result<LogicalHeader, Failure> {
    let record = object(value, "session header")?;
    let found = record
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid("session header version must be a non-negative integer"))?;
    if found != version {
        return Err(invalid(format!("expected format v{version} header")));
    }
    let id = record
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("session header id must be a string"))?
        .to_owned();
    let created_at = non_negative(record.get("createdAt"), "createdAt")?;
    let delegation_depth = non_negative(record.get("delegationDepth"), "delegationDepth")?;
    let (is_seeded, inherited) = if version <= 1 {
        match record.get("seedLength") {
            Some(seed) => (true, count_of(Some(seed), "seedLength")?),
            None => (
                record
                    .get("isSeeded")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                0,
            ),
        }
    } else {
        let seeded = record
            .get("isSeeded")
            .and_then(Value::as_bool)
            .ok_or_else(|| invalid("session header isSeeded must be a boolean"))?;
        (seeded, 0)
    };
    let string_field = |key: &str| -> Result<Option<String>, Failure> {
        match record.get(key) {
            None => Ok(None),
            Some(value) => value
                .as_str()
                .map(|text| Some(text.to_owned()))
                .ok_or_else(|| invalid(format!("session header {key} must be a string"))),
        }
    };
    let cwd = string_field("cwd")?;
    if cwd.as_ref().is_some_and(|path| !path.starts_with('/')) {
        return Err(invalid("session header cwd must be absolute"));
    }
    let origin = string_field("origin")?;
    if origin.as_deref().is_some_and(|value| value != "subagent") {
        return Err(invalid("session header origin must be \"subagent\""));
    }
    Ok(LogicalHeader {
        version,
        id,
        created_at,
        is_seeded,
        delegation_depth: u64::try_from(delegation_depth).unwrap_or(0),
        cwd,
        parent_session: string_field("parentSession")?,
        origin,
        agent_preset: string_field("agentPreset")?,
        inherited,
    })
}

fn is_packed(value: &Value) -> bool {
    matches!(
        value.get("type").and_then(Value::as_str),
        Some("text-chunks" | "reasoning-chunks" | "tool-call-chunks")
    )
}

fn expand_packed(value: &Value, index: usize, expected: usize) -> Result<Vec<Row>, Failure> {
    let row = object(value, "packed session row")?;
    let type_ = row
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let seq0 = count_of(row.get("seq0"), "seq0")?;
    if seq0 != expected {
        return Err(invalid(format!(
            "released Session row {index} has seq gap (expected {expected}, got {seq0})"
        )));
    }
    let time0 = signed(row.get("time0"), "time0")?;
    let data = object(row.get("data").unwrap_or(&Value::Null), "packed data")?;
    let turn = count_of(data.get("turn"), "turn")?;
    let step = count_of(data.get("step"), "step")?;
    let chunk_index = count_of(data.get("index"), "index")?;
    let tool = type_ == "tool-call-chunks";
    let payload_key = if tool { "args" } else { "texts" };
    let payload = data
        .get(payload_key)
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("packed payload must be a non-empty string array"))?;
    if payload.is_empty() || payload.iter().any(|item| !item.is_string()) {
        return Err(invalid("packed payload must be a non-empty string array"));
    }
    let gaps = data
        .get("dt")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("packed dt length must match its payload"))?;
    if gaps.len() + 1 != payload.len() {
        return Err(invalid("packed dt length must match its payload"));
    }
    let mut time = time0;
    let mut rows = Vec::with_capacity(payload.len());
    for (offset, text) in payload.iter().enumerate() {
        if offset > 0 {
            time = time.saturating_add(signed(Some(&gaps[offset - 1]), "dt")?);
        }
        let mut chunk = Map::new();
        chunk.insert("index".to_owned(), Value::from(chunk_index));
        let chunk_type = if type_ == "text-chunks" {
            chunk.insert("text".to_owned(), text.clone());
            "text-delta"
        } else if type_ == "reasoning-chunks" {
            chunk.insert("text".to_owned(), text.clone());
            "reasoning-delta"
        } else {
            let id = data
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| invalid("packed tool id must be a string"))?;
            chunk.insert("id".to_owned(), Value::String(id.to_owned()));
            if let Some(name) = data.get("name").and_then(Value::as_str) {
                chunk.insert("name".to_owned(), Value::String(name.to_owned()));
            }
            chunk.insert("argumentsDelta".to_owned(), text.clone());
            "tool-call-delta"
        };
        chunk.insert("type".to_owned(), Value::String(chunk_type.to_owned()));
        let mut event_data = Map::new();
        event_data.insert("turn".to_owned(), Value::from(turn));
        event_data.insert("step".to_owned(), Value::from(step));
        event_data.insert("chunk".to_owned(), Value::Object(chunk));
        rows.push(Row {
            type_: "assistant/chunk".to_owned(),
            seq: seq0 + offset,
            time,
            data: event_data,
            ignorable: false,
            sources: None,
            surface: None,
        });
    }
    Ok(rows)
}

fn parse_row(value: &Value, index: usize, expected: usize) -> Result<Row, Failure> {
    let record = object(value, "session row")?;
    let type_ = record
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("session event type must be a string"))?
        .to_owned();
    let seq = count_of(record.get("seq"), "seq")?;
    if seq != expected {
        return Err(invalid(format!(
            "released Session row {index} has seq gap (expected {expected}, got {seq})"
        )));
    }
    let sources = match record.get("sourceEventSeqs") {
        None => None,
        Some(value) => Some(decode_sources(value, seq)?),
    };
    Ok(Row {
        type_,
        seq,
        time: signed(record.get("time"), "time")?,
        data: object(record.get("data").unwrap_or(&Value::Null), "event data")?.clone(),
        ignorable: record
            .get("ignorable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sources,
        surface: record.get("surfaceOp").cloned(),
    })
}

fn decode_sources(value: &Value, seq: usize) -> Result<Vec<usize>, Failure> {
    let entries = value
        .as_array()
        .ok_or_else(|| invalid("sourceEventSeqs must be an array"))?;
    let mut output = Vec::new();
    let mut ranged = false;
    for entry in entries {
        if let Some(number) = entry.as_u64() {
            output.push(usize::try_from(number).unwrap_or(usize::MAX));
            continue;
        }
        let pair = entry
            .as_array()
            .filter(|pair| pair.len() == 2)
            .ok_or_else(|| invalid("sourceEventSeqs range must be a [start, end] pair"))?;
        let start = count_of(Some(&pair[0]), "source start")?;
        let end = count_of(Some(&pair[1]), "source end")?;
        if end < start {
            return Err(invalid("sourceEventSeqs range exceeds its event seq"));
        }
        ranged = true;
        output.extend(start..=end);
    }
    if output.len() > seq || output.iter().any(|item| *item >= seq) {
        return Err(invalid("sourceEventSeqs exceeds its event seq"));
    }
    if ranged && output.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(invalid(
            "sourceEventSeqs ranges must be strictly increasing",
        ));
    }
    Ok(output)
}

fn migrate_released(
    mut header: LogicalHeader,
    mut rows: Vec<Row>,
    children: &[Value],
) -> Result<(LogicalHeader, Vec<Row>), Failure> {
    if header.version == 0 {
        rows = normalize_v0(&header, rows)?;
        header.version = 1;
    }
    if header.version == 1 {
        let (migrated, inherited) = fold_v1(&header, rows)?;
        rows = migrated;
        header.version = 2;
        header.inherited = inherited;
    }
    if header.version == 2 {
        let artifact = migrate_v2(&header, rows)?;
        header = header_from_steps(&artifact.header);
        header.inherited = artifact.inherited_event_count;
        rows = artifact
            .events
            .iter()
            .map(event_to_row)
            .collect::<Result<_, _>>()?;
        header.version = 3;
    }
    if header.version <= 3 {
        if header.agent_preset.as_deref() == Some("code") {
            header.agent_preset = Some("ptc".to_owned());
        }
        let (migrated, inherited) = migrate_v3(&header, rows, children)?;
        rows = migrated;
        header.version = 4;
        header.inherited = inherited;
    }
    Ok((header, rows))
}

struct V0State {
    message_ids: HashMap<usize, String>,
    retry_ids: HashMap<String, String>,
    compaction_id: Option<String>,
}

fn normalize_v0(header: &LogicalHeader, rows: Vec<Row>) -> Result<Vec<Row>, Failure> {
    let mut state = V0State {
        message_ids: HashMap::new(),
        retry_ids: HashMap::new(),
        compaction_id: None,
    };
    rows.into_iter()
        .map(|row| normalize_v0_row(header, row, &mut state))
        .collect()
}

fn normalize_v0_row(
    header: &LogicalHeader,
    mut row: Row,
    state: &mut V0State,
) -> Result<Row, Failure> {
    row.type_ = match row.type_.as_str() {
        "compact/start" => "compaction/start".to_owned(),
        "compact/summary" => "compaction/summary".to_owned(),
        "compact/end" => "compaction/end".to_owned(),
        "compact/prune" => "compaction/prune".to_owned(),
        other => other.to_owned(),
    };
    if matches!(row.type_.as_str(), "request/header-delta" | "mode/set") {
        return Err(unsupported(format!(
            "session {} contains unsupported legacy {} event at seq {}",
            header.id, row.type_, row.seq
        )));
    }
    if row.type_ == "request/header"
        && row.data.get("reason").and_then(Value::as_str) == Some("fallback")
    {
        return Err(unsupported(format!(
            "session {} contains unsupported request/header reason \"fallback\" at seq {}",
            header.id, row.seq
        )));
    }
    normalize_turn_start(&mut row)?;
    normalize_turn_end(&mut row)?;
    normalize_request_header(&mut row)?;
    normalize_steering(header, &mut row)?;
    normalize_retry(header, &mut row, state);
    normalize_compaction(header, &mut row, state);
    normalize_message(header, &mut row, state)?;
    if let Some(id) = message_identity(&row) {
        state.message_ids.insert(row.seq, id);
    }
    let inherited = header.parent_session.is_some() && row.seq < header.inherited;
    if row.type_ == "session-log-deepseek/delivery-accepted" && !inherited {
        let accepted = row
            .data
            .get("sessionFormatVersion")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let session = row.data.get("sessionId").and_then(Value::as_str);
        if accepted == 0 && session != Some(header.id.as_str()) {
            return Err(invalid(
                "current-generation delivery marker names the wrong Session",
            ));
        }
    }
    Ok(row)
}

fn normalize_turn_start(row: &mut Row) -> Result<(), Failure> {
    if row.type_ != "turn/start" || !row.data.contains_key("trigger") {
        return Ok(());
    }
    let turn = count_of(row.data.get("turn"), "turn")?;
    if turn < 1 {
        return Err(invalid(format!("malformed turn/start at seq {}", row.seq)));
    }
    row.data = Map::from_iter([("turn".to_owned(), Value::from(turn))]);
    Ok(())
}

fn normalize_turn_end(row: &mut Row) -> Result<(), Failure> {
    if row.type_ != "turn/end" {
        return Ok(());
    }
    let turn = count_of(row.data.get("turn"), "turn")?;
    let Some(reason) = row.data.get("reason").and_then(Value::as_object).cloned() else {
        return Ok(());
    };
    let kind = reason
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let replacement = match kind {
        "aborted" if !reason.contains_key("reason") => Some(json_map(&[
            ("kind", Value::String("aborted".to_owned())),
            (
                "reason",
                Value::Object(json_map(&[("kind", Value::String("legacy".to_owned()))])),
            ),
        ])),
        "disposed" => Some(json_map(&[
            ("kind", Value::String("aborted".to_owned())),
            (
                "reason",
                Value::Object(json_map(&[("kind", Value::String("disposed".to_owned()))])),
            ),
        ])),
        "error" if !reason.contains_key("error") => Some(legacy_error_reason(&reason)?),
        _ => None,
    };
    if let Some(reason) = replacement {
        row.data.insert("turn".to_owned(), Value::from(turn));
        row.data.insert("reason".to_owned(), Value::Object(reason));
    }
    Ok(())
}

fn legacy_error_reason(reason: &Map<String, Value>) -> Result<Map<String, Value>, Failure> {
    let message = reason
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("legacy error");
    let code = reason
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    let error = json_map(&[
        ("message", Value::String(message.to_owned())),
        ("code", Value::String(code.to_owned())),
    ]);
    Ok(json_map(&[
        ("kind", Value::String("error".to_owned())),
        ("error", Value::Object(error)),
    ]))
}

fn normalize_request_header(row: &mut Row) -> Result<(), Failure> {
    if row.type_ != "request/header" {
        return Ok(());
    }
    let Some(header) = row.data.get("header").and_then(Value::as_object).cloned() else {
        return Ok(());
    };
    if !header.contains_key("messagePrefix") {
        return Ok(());
    }
    if !header.get("messagePrefix").is_some_and(Value::is_array) {
        return Err(invalid(format!(
            "malformed request/header messagePrefix at seq {}",
            row.seq
        )));
    }
    let mut header = header;
    header.remove("messagePrefix");
    row.data.insert("header".to_owned(), Value::Object(header));
    Ok(())
}

fn normalize_steering(header: &LogicalHeader, row: &mut Row) -> Result<(), Failure> {
    if row.type_ != "steering/message" {
        return Ok(());
    }
    row.type_ = "user/message".to_owned();
    if let Some(message) = row.data.get("message").cloned() {
        let Some(message) = message.as_object().cloned() else {
            return Err(invalid("steering message must be an object"));
        };
        row.data = message;
        return Ok(());
    }
    let mut message = row.data.clone();
    message.remove("turn");
    message.insert(
        "id".to_owned(),
        Value::String(format!("legacy-message:{}:{}", header.id, row.seq)),
    );
    message.insert("role".to_owned(), Value::String("user".to_owned()));
    row.data = message;
    Ok(())
}

fn normalize_retry(header: &LogicalHeader, row: &mut Row, state: &mut V0State) {
    if row.type_ != "llm/retry" {
        return;
    }
    let chain = ["turn", "step", "provider", "policyKey"]
        .into_iter()
        .map(|key| {
            serde_json::to_string(row.data.get(key).unwrap_or(&Value::Null)).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\u{0}");
    if let Some(retry_id) = row.data.get("retryId").and_then(Value::as_str) {
        if !retry_id.is_empty() {
            state.retry_ids.insert(chain, retry_id.to_owned());
        }
        return;
    }
    let retry_id = state
        .retry_ids
        .get(&chain)
        .cloned()
        .unwrap_or_else(|| format!("legacy-retry:{}:{}", header.id, row.seq));
    state.retry_ids.insert(chain, retry_id.clone());
    row.data
        .insert("retryId".to_owned(), Value::String(retry_id));
}

fn normalize_compaction(header: &LogicalHeader, row: &mut Row, state: &mut V0State) {
    if row.type_ == "session/end-seed" {
        state.compaction_id = None;
        return;
    }
    if row.type_ == "compaction/start" {
        if let Some(id) = row
            .data
            .get("compactionId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            state.compaction_id = Some(id.to_owned());
            return;
        }
        if row.data.contains_key("compactionId") {
            return;
        }
        let id = format!("legacy-compaction:{}:{}", header.id, row.seq);
        state.compaction_id = Some(id.clone());
        row.data
            .insert("compactionId".to_owned(), Value::String(id));
        return;
    }
    let Some(compaction_id) = state.compaction_id.clone() else {
        return;
    };
    if matches!(row.type_.as_str(), "compaction/summary" | "compaction/end")
        && !row.data.contains_key("compactionId")
    {
        row.data.insert(
            "compactionId".to_owned(),
            Value::String(compaction_id.clone()),
        );
        if row.type_ == "compaction/end" {
            state.compaction_id = None;
        }
        return;
    }
    if row.type_ == "user/message" {
        let Some(source) = row.data.get("source").and_then(Value::as_object).cloned() else {
            return;
        };
        if source.get("kind").and_then(Value::as_str) == Some("plugin")
            && source.get("plugin").and_then(Value::as_str) == Some("compact")
            && !source.contains_key("compactionId")
        {
            let mut source = source;
            source.insert("compactionId".to_owned(), Value::String(compaction_id));
            row.data.insert("source".to_owned(), Value::Object(source));
        }
    }
}

fn normalize_message(
    header: &LogicalHeader,
    row: &mut Row,
    state: &V0State,
) -> Result<(), Failure> {
    match row.type_.as_str() {
        "user/message"
            if !row.data.contains_key("id")
                && !row.data.contains_key("role")
                && row.data.contains_key("content")
                && row.data.contains_key("source") =>
        {
            row.data.insert(
                "id".to_owned(),
                Value::String(format!("legacy-message:{}:{}", header.id, row.seq)),
            );
            row.data
                .insert("role".to_owned(), Value::String("user".to_owned()));
        }
        "assistant/message"
            if !row.data.contains_key("message")
                && row.data.contains_key("content")
                && row.data.contains_key("provenance") =>
        {
            let content = row.data.get("content").cloned().unwrap_or(Value::Null);
            let mut source = row
                .data
                .get("provenance")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            source.insert("kind".to_owned(), Value::String("model".to_owned()));
            let mut message = Map::new();
            message.insert(
                "id".to_owned(),
                Value::String(format!("legacy-message:{}:{}", header.id, row.seq)),
            );
            message.insert("role".to_owned(), Value::String("assistant".to_owned()));
            message.insert("content".to_owned(), content);
            message.insert("source".to_owned(), Value::Object(source));
            row.data.remove("content");
            row.data.remove("provenance");
            row.data
                .insert("message".to_owned(), Value::Object(message));
        }
        "tool/result"
            if !row.data.contains_key("message")
                && row.data.contains_key("callId")
                && row.data.contains_key("content")
                && row.data.contains_key("isError") =>
        {
            let call_id = row
                .data
                .get("callId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let content = row.data.get("content").cloned().unwrap_or(Value::Null);
            let is_error = row
                .data
                .get("isError")
                .cloned()
                .unwrap_or(Value::Bool(false));
            let inherited = replacement_start(row.surface.as_ref());
            let message_id = if let Some(start) = inherited {
                state.message_ids.get(&start).cloned().ok_or_else(|| {
                    invalid(format!(
                        "tool/result {} replacement cites a message without identity",
                        row.seq
                    ))
                })?
            } else {
                format!("legacy-message:{}:{}", header.id, row.seq)
            };
            let block = json_map(&[
                ("type", Value::String("tool-result".to_owned())),
                ("toolCallId", Value::String(call_id.clone())),
                ("content", content),
                ("isError", is_error),
            ]);
            let mut source = Map::new();
            source.insert("kind".to_owned(), Value::String("tool".to_owned()));
            source.insert("callId".to_owned(), Value::String(call_id));
            let mut message = Map::new();
            message.insert("id".to_owned(), Value::String(message_id));
            message.insert("role".to_owned(), Value::String("user".to_owned()));
            message.insert(
                "content".to_owned(),
                Value::Array(vec![Value::Object(block)]),
            );
            message.insert("source".to_owned(), Value::Object(source));
            row.data.remove("callId");
            row.data.remove("content");
            row.data.remove("isError");
            row.data
                .insert("message".to_owned(), Value::Object(message));
        }
        _ => {}
    }
    Ok(())
}

fn replacement_start(surface: Option<&Value>) -> Option<usize> {
    let record = surface?.as_object()?;
    if record.get("op").and_then(Value::as_str) != Some("replace") {
        return None;
    }
    record
        .get("start")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
}

fn message_identity(row: &Row) -> Option<String> {
    let message = if row.type_ == "user/message" {
        &row.data
    } else {
        row.data.get("message")?.as_object()?
    };
    message.get("id").and_then(Value::as_str).map(str::to_owned)
}

struct Attempt {
    turn: usize,
    step: usize,
    seqs: Vec<usize>,
    stream: Vec<Value>,
    last_seq: usize,
    last_time: i64,
    terminal: bool,
    after: Vec<Row>,
}

struct TurnCursor {
    open_turn: Option<usize>,
    open_step: Option<usize>,
    previous: Option<Row>,
}

fn fold_v1(header: &LogicalHeader, rows: Vec<Row>) -> Result<(Vec<Row>, usize), Failure> {
    let mut output = Vec::new();
    let mut mapping = HashMap::<usize, usize>::new();
    let mut pending: Option<Attempt> = None;
    let mut cursor = TurnCursor {
        open_turn: None,
        open_step: None,
        previous: None,
    };
    let mut target_seq = 0usize;
    let mut target_cut = if header.is_seeded { None } else { Some(0) };
    let mut last_time = header.created_at;
    let source_cut = header.inherited;
    for row in rows {
        if !released_v1_type(&row.type_) {
            return Err(unsupported(format!(
                "format v1 contains unknown event type {} at seq {}",
                row.type_, row.seq
            )));
        }
        let interrupted = interrupted_turn(&cursor, &row);
        if row.type_ == "turn/start" && cursor.open_turn.is_some() && interrupted.is_none() {
            return Err(unsupported(format!(
                "turn/start {} does not close the prior turn",
                count_of(row.data.get("turn"), "turn")?
            )));
        }
        check_v1_delivery(header, source_cut, &row)?;
        observe_turn(&mut cursor, &row);
        last_time = row.time;
        if let Some(end) = interrupted {
            finish_attempt(
                &mut pending,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            emit_generated(
                &end,
                row.seq,
                &mut output,
                &mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
        }
        if let Some((change, message)) = split_goal(&row)? {
            emit_generated(
                &change,
                row.seq,
                &mut output,
                &mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            emit_source(
                &message,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            continue;
        }
        if row.type_ == "assistant/chunk" {
            absorb_chunk(
                &mut pending,
                row,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            continue;
        }
        if row.type_ == "assistant/message" {
            absorb_message(
                &mut pending,
                row,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            continue;
        }
        if closes_attempt(&row.type_) {
            finish_attempt(
                &mut pending,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            emit_source(
                &row,
                &mut output,
                &mut mapping,
                &mut target_seq,
                &mut target_cut,
                header,
                source_cut,
            )?;
            continue;
        }
        if let Some(attempt) = pending.as_mut() {
            attempt.after.push(row);
            continue;
        }
        emit_source(
            &row,
            &mut output,
            &mut mapping,
            &mut target_seq,
            &mut target_cut,
            header,
            source_cut,
        )?;
    }
    finish_attempt(
        &mut pending,
        &mut output,
        &mut mapping,
        &mut target_seq,
        &mut target_cut,
        header,
        source_cut,
    )?;
    if header.is_seeded && target_cut.is_none() {
        let end = Row {
            type_: "session/end-seed".to_owned(),
            seq: target_seq,
            time: last_time,
            data: json_map(&[("inherited", Value::Bool(true))]),
            ignorable: false,
            sources: None,
            surface: None,
        };
        output.push(end);
        target_cut = Some(target_seq);
    }
    Ok((output, target_cut.unwrap_or(0)))
}

fn released_v1_type(type_: &str) -> bool {
    const TYPES: &[&str] = &[
        "agent-preset/selected",
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "assistant/chunk",
        "assistant/message",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "compaction/summary",
        "feedback/record",
        "goal/change",
        "hook/invoked",
        "hook/result",
        "llm/retry",
        "llm/retry-started",
        "model/selection",
        "permission/preset",
        "plan/mode",
        "request/context",
        "request/header",
        "sandbox/mode",
        "schedule/change",
        "session-log-deepseek/delivery-accepted",
        "session/end-seed",
        "session/title",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/descriptor",
        "subagent/model-selection-policy",
        "team/member",
        "team/message/delivered",
        "team/message/queued",
        "team/task",
        "todo/write",
        "tool-workflow/agent-end",
        "tool-workflow/agent-start",
        "tool-workflow/run-end",
        "tool-workflow/run-start",
        "tool/call",
        "tool/code-dispatch",
        "tool/code-dispatch-start",
        "tool/result",
        "turn/end",
        "turn/start",
        "user/message",
        "web/deepseek-search-llm-request",
    ];
    TYPES.binary_search(&type_).is_ok()
}

fn interrupted_turn(cursor: &TurnCursor, row: &Row) -> Option<Row> {
    if row.type_ != "turn/start" || cursor.open_step.is_some() {
        return None;
    }
    let open = cursor.open_turn?;
    let turn = row.data.get("turn").and_then(Value::as_u64)?;
    if usize::try_from(turn).ok()? != open + 1 {
        return None;
    }
    let previous = cursor.previous.as_ref()?;
    if previous.type_ != "agent/inbox/spliced" {
        return None;
    }
    if previous.data.get("target").and_then(Value::as_str) != Some("next-turn") {
        return None;
    }
    if previous
        .data
        .get("inserted")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
    {
        return None;
    }
    Some(Row {
        type_: "turn/end".to_owned(),
        seq: row.seq,
        time: row.time,
        data: json_map(&[
            ("turn", Value::from(open)),
            (
                "reason",
                Value::Object(json_map(&[(
                    "kind",
                    Value::String("interrupted".to_owned()),
                )])),
            ),
        ]),
        ignorable: false,
        sources: None,
        surface: None,
    })
}

fn observe_turn(cursor: &mut TurnCursor, row: &Row) {
    match row.type_.as_str() {
        "turn/start" => {
            cursor.open_turn = row
                .data
                .get("turn")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok());
            cursor.open_step = None;
        }
        "turn/end" => {
            cursor.open_turn = None;
            cursor.open_step = None;
        }
        "step/start" => {
            cursor.open_step = row
                .data
                .get("step")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok());
        }
        "step/end" => cursor.open_step = None,
        _ => {}
    }
    cursor.previous = Some(row.clone());
}

fn split_goal(row: &Row) -> Result<Option<(Row, Row)>, Failure> {
    if row.type_ != "user/message" {
        return Ok(None);
    }
    let Some(source) = row.data.get("source").and_then(Value::as_object) else {
        return Ok(None);
    };
    if source.get("kind").and_then(Value::as_str) != Some("goal") || !source.contains_key("change")
    {
        return Ok(None);
    }
    let change = source
        .get("change")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid("goal change must be an object"))?;
    let mut message = row.clone();
    let mut source = Map::new();
    source.insert("kind".to_owned(), Value::String("plugin".to_owned()));
    source.insert("plugin".to_owned(), Value::String("goal".to_owned()));
    message
        .data
        .insert("source".to_owned(), Value::Object(source));
    Ok(Some((
        Row {
            type_: "goal/change".to_owned(),
            seq: row.seq,
            time: row.time,
            data: change,
            ignorable: false,
            sources: None,
            surface: None,
        },
        message,
    )))
}

fn closes_attempt(type_: &str) -> bool {
    matches!(
        type_,
        "turn/end" | "step/end" | "llm/retry" | "llm/retry-started"
    )
}

fn check_v1_delivery(header: &LogicalHeader, cut: usize, row: &Row) -> Result<(), Failure> {
    if row.type_ != "session-log-deepseek/delivery-accepted" {
        return Ok(());
    }
    let inherited = header.parent_session.is_some() && row.seq < cut;
    if row.data.get("sessionFormatVersion").and_then(Value::as_u64) == Some(1)
        && !inherited
        && row.data.get("sessionId").and_then(Value::as_str) != Some(header.id.as_str())
    {
        return Err(unsupported(
            "current-generation delivery marker names the wrong Session",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn absorb_chunk(
    pending: &mut Option<Attempt>,
    row: Row,
    output: &mut Vec<Row>,
    mapping: &mut HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    let turn = count_of(row.data.get("turn"), "turn")?;
    let step = count_of(row.data.get("step"), "step")?;
    let chunk = row
        .data
        .get("chunk")
        .cloned()
        .ok_or_else(|| invalid("assistant chunk requires chunk"))?;
    if pending
        .as_ref()
        .is_some_and(|attempt| attempt.terminal || attempt.turn != turn || attempt.step != step)
    {
        finish_attempt(
            pending, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
    } else if let Some(attempt) = pending.as_mut() {
        flush_after(
            attempt, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
    }
    let attempt = pending.get_or_insert_with(|| Attempt {
        turn,
        step,
        seqs: Vec::new(),
        stream: Vec::new(),
        last_seq: row.seq,
        last_time: row.time,
        terminal: false,
        after: Vec::new(),
    });
    if (attempt.seqs.first().copied().unwrap_or(row.seq) < source_cut) != (row.seq < source_cut) {
        return Err(unsupported(format!(
            "inherited Session cut {source_cut} splits one Assistant attempt"
        )));
    }
    let mut record = Map::new();
    record.insert("type".to_owned(), Value::String("chunk".to_owned()));
    record.insert("time".to_owned(), Value::from(row.time));
    record.insert("chunk".to_owned(), chunk);
    attempt.stream.push(Value::Object(record));
    attempt.seqs.push(row.seq);
    attempt.last_seq = row.seq;
    attempt.last_time = row.time;
    if row
        .data
        .get("chunk")
        .and_then(|chunk| chunk.get("type"))
        .and_then(Value::as_str)
        == Some("finish")
        || chunk_type(&row) == Some("finish")
    {
        attempt.terminal = true;
    }
    Ok(())
}

fn chunk_type(row: &Row) -> Option<&str> {
    row.data
        .get("chunk")
        .and_then(|chunk| chunk.get("type"))
        .and_then(Value::as_str)
}

#[allow(clippy::too_many_arguments)]
fn absorb_message(
    pending: &mut Option<Attempt>,
    mut row: Row,
    output: &mut Vec<Row>,
    mapping: &mut HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    let turn = count_of(row.data.get("turn"), "turn")?;
    let step = count_of(row.data.get("step"), "step")?;
    let sources = row.sources.clone();
    if pending
        .as_ref()
        .is_some_and(|attempt| attempt.turn != turn || attempt.step != step)
    {
        finish_attempt(
            pending, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
        row.sources = None;
        row.data
            .insert("stream".to_owned(), Value::Array(Vec::new()));
        emit_source(
            &row, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
        return Ok(());
    }
    let Some(sources) = sources else {
        if pending.is_some() {
            return Err(unsupported(format!(
                "assistant/message {} does not cite its complete v1 chunk attempt",
                row.seq
            )));
        }
        row.data
            .insert("stream".to_owned(), Value::Array(Vec::new()));
        emit_source(
            &row, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
        return Ok(());
    };
    if sources.is_empty() {
        finish_attempt(
            pending, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
        row.sources = None;
        row.data
            .insert("stream".to_owned(), Value::Array(Vec::new()));
        emit_source(
            &row, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
        return Ok(());
    }
    let matched = pending
        .as_ref()
        .is_some_and(|attempt| attempt.seqs == sources);
    if !matched {
        return Err(unsupported(format!(
            "assistant/message {} chunk references are not one complete ordered attempt",
            row.seq
        )));
    }
    let Some(attempt) = pending.as_mut() else {
        return Err(unsupported(format!(
            "assistant/message {} chunk references are not one complete ordered attempt",
            row.seq
        )));
    };
    if (attempt.seqs.first().copied().unwrap_or(row.seq) < source_cut) != (row.seq < source_cut) {
        return Err(unsupported(format!(
            "inherited Session cut {source_cut} splits one Assistant attempt"
        )));
    }
    attempt.terminal = true;
    let stream = attempt.stream.clone();
    flush_after(
        attempt, output, mapping, target_seq, target_cut, header, source_cut,
    )?;
    row.sources = None;
    row.data.insert("stream".to_owned(), Value::Array(stream));
    emit_source(
        &row, output, mapping, target_seq, target_cut, header, source_cut,
    )?;
    *pending = None;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_attempt(
    pending: &mut Option<Attempt>,
    output: &mut Vec<Row>,
    mapping: &mut HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    let Some(mut attempt) = pending.take() else {
        return Ok(());
    };
    let row = Row {
        type_: "assistant/attempt".to_owned(),
        seq: attempt.last_seq,
        time: attempt.last_time,
        data: json_map(&[
            ("turn", Value::from(attempt.turn)),
            ("step", Value::from(attempt.step)),
            ("stream", Value::Array(std::mem::take(&mut attempt.stream))),
        ]),
        ignorable: false,
        sources: None,
        surface: None,
    };
    emit_generated(
        &row,
        attempt.last_seq,
        output,
        mapping,
        target_seq,
        target_cut,
        header,
        source_cut,
    )?;
    flush_after(
        &mut attempt,
        output,
        mapping,
        target_seq,
        target_cut,
        header,
        source_cut,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_after(
    attempt: &mut Attempt,
    output: &mut Vec<Row>,
    mapping: &mut HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    for row in std::mem::take(&mut attempt.after) {
        emit_source(
            &row, output, mapping, target_seq, target_cut, header, source_cut,
        )?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_source(
    row: &Row,
    output: &mut Vec<Row>,
    mapping: &mut HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    let mut row = row.clone();
    if header.is_seeded && row.seq == source_cut && row.type_ == "session/end-seed" {
        row.data = json_map(&[("inherited", Value::Bool(true))]);
    }
    ensure_cut(
        row.seq, row.time, &row.type_, output, target_seq, target_cut, header, source_cut,
    )?;
    mapping.insert(row.seq, *target_seq);
    output.push(remap_row(row, *target_seq, mapping)?);
    *target_seq += 1;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_generated(
    row: &Row,
    origin: usize,
    output: &mut Vec<Row>,
    mapping: &HashMap<usize, usize>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    ensure_cut(
        origin, row.time, &row.type_, output, target_seq, target_cut, header, source_cut,
    )?;
    output.push(remap_row(row.clone(), *target_seq, mapping)?);
    *target_seq += 1;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ensure_cut(
    origin: usize,
    time: i64,
    type_: &str,
    output: &mut Vec<Row>,
    target_seq: &mut usize,
    target_cut: &mut Option<usize>,
    header: &LogicalHeader,
    source_cut: usize,
) -> Result<(), Failure> {
    if !header.is_seeded || target_cut.is_some() || origin < source_cut {
        return Ok(());
    }
    *target_cut = Some(*target_seq);
    if origin == source_cut && type_ == "session/end-seed" {
        return Ok(());
    }
    output.push(Row {
        type_: "session/end-seed".to_owned(),
        seq: *target_seq,
        time,
        data: json_map(&[("inherited", Value::Bool(true))]),
        ignorable: false,
        sources: None,
        surface: None,
    });
    *target_seq += 1;
    Ok(())
}

fn remap_row(mut row: Row, seq: usize, mapping: &HashMap<usize, usize>) -> Result<Row, Failure> {
    if let Some(sources) = row.sources.take() {
        row.sources = Some(map_list(
            &sources,
            mapping,
            &format!("{} sources", row.type_),
        )?);
    }
    if let Some(surface) = row.surface.as_ref().and_then(Value::as_object) {
        if surface.get("op").and_then(Value::as_str) == Some("replace") {
            let start = map_one(
                count_of(
                    surface.get("start").or_else(|| surface.get("startSeq")),
                    "start",
                )?,
                mapping,
                "surface start",
            )?;
            let end = map_one(
                count_of(surface.get("end").or_else(|| surface.get("endSeq")), "end")?,
                mapping,
                "surface end",
            )?;
            row.surface = Some(Value::Object(json_map(&[
                ("op", Value::String("replace".to_owned())),
                ("start", Value::from(start)),
                ("end", Value::from(end)),
            ])));
        }
    }
    row.data = remap_payload(&row, mapping)?;
    row.seq = seq;
    if row.type_ == "session-log-deepseek/delivery-accepted" {
        row.data.remove("sessionFormatVersion");
    }
    Ok(row)
}

fn remap_payload(
    row: &Row,
    mapping: &HashMap<usize, usize>,
) -> Result<Map<String, Value>, Failure> {
    let mut data = row.data.clone();
    match row.type_.as_str() {
        "command/done" if data.contains_key("sourceEventSeq") => {
            let mapped = map_one(
                count_of(data.get("sourceEventSeq"), "sourceEventSeq")?,
                mapping,
                "sourceEventSeq",
            )?;
            data.insert("sourceEventSeq".to_owned(), Value::from(mapped));
        }
        "compaction/summary" | "compaction/prune" => {
            let range = data
                .get("shadowedRange")
                .and_then(Value::as_object)
                .cloned()
                .ok_or_else(|| invalid("shadowedRange must be an object"))?;
            let start = map_one(
                count_of(range.get("start"), "start")?,
                mapping,
                "shadowed start",
            )?;
            let end = map_one(count_of(range.get("end"), "end")?, mapping, "shadowed end")?;
            data.insert(
                "shadowedRange".to_owned(),
                Value::Object(json_map(&[
                    ("start", Value::from(start)),
                    ("end", Value::from(end)),
                ])),
            );
            let seqs = number_list(data.get("shadowedSeqs"))?;
            data.insert(
                "shadowedSeqs".to_owned(),
                Value::Array(
                    map_list(&seqs, mapping, "shadowedSeqs")?
                        .into_iter()
                        .map(Value::from)
                        .collect(),
                ),
            );
        }
        "session/title" | "session/title-llm-request" => {
            let seqs = number_list(data.get("messageSeqs"))?;
            data.insert(
                "messageSeqs".to_owned(),
                Value::Array(
                    map_list(&seqs, mapping, "messageSeqs")?
                        .into_iter()
                        .map(Value::from)
                        .collect(),
                ),
            );
        }
        _ => {}
    }
    Ok(data)
}

fn map_list(
    values: &[usize],
    mapping: &HashMap<usize, usize>,
    label: &str,
) -> Result<Vec<usize>, Failure> {
    values
        .iter()
        .map(|value| map_one(*value, mapping, label))
        .collect()
}

fn map_one(value: usize, mapping: &HashMap<usize, usize>, label: &str) -> Result<usize, Failure> {
    mapping
        .get(&value)
        .copied()
        .ok_or_else(|| unsupported(format!("{label} targets consumed assistant/chunk {value}")))
}

fn migrate_v2(
    header: &LogicalHeader,
    mut rows: Vec<Row>,
) -> Result<migration_steps::SessionArtifact, Failure> {
    // Released v2→v3 needs a step before every surface row so it can place the protected system
    // head. Older logs can contain a message before that boundary; the prefix keeps the message
    // and gives the head a real turn and step instead of dropping the log.
    ensure_step_before_surface(&mut rows);
    let source = migration_steps::Header {
        version: 2,
        id: header.id.clone(),
        created_at: header.created_at,
        is_seeded: header.is_seeded,
        delegation_depth: usize::try_from(header.delegation_depth).unwrap_or(usize::MAX),
        cwd: header.cwd.clone(),
        parent_session: header.parent_session.clone(),
        origin: header.origin.clone(),
        agent_preset: header.agent_preset.clone(),
    };
    let events = rows
        .iter()
        .map(|row| {
            let mut prepared = row.clone();
            if prepared.surface.is_none() && is_surface(&prepared.type_) {
                prepared.surface = Some(Value::String("append".to_owned()));
            }
            migration_steps::Event::from_value(&prepared.to_value()).map_err(migration_failure)
        })
        .collect::<Result<Vec<_>, _>>()?;
    migration_steps::migrate_session(&source, events, Some(header.inherited))
        .map_err(migration_failure)
}

fn ensure_step_before_surface(rows: &mut Vec<Row>) {
    let Some(index) = rows.iter().position(|row| is_surface(&row.type_)) else {
        return;
    };
    if rows[..index].iter().any(|row| row.type_ == "step/start") {
        return;
    }
    let time = rows[index].time;
    let turn = rows[index]
        .data
        .get("turn")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let step = rows[index]
        .data
        .get("step")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let mut prefix = Vec::new();
    if !rows[..index].iter().any(|row| row.type_ == "turn/start") {
        prefix.push(Row {
            type_: "turn/start".to_owned(),
            seq: 0,
            time,
            data: json_map(&[("turn", Value::from(turn))]),
            ignorable: false,
            sources: None,
            surface: None,
        });
    }
    prefix.push(Row {
        type_: "step/start".to_owned(),
        seq: 0,
        time,
        data: json_map(&[("turn", Value::from(turn)), ("step", Value::from(step))]),
        ignorable: false,
        sources: None,
        surface: None,
    });
    let shift = prefix.len();
    rows.splice(index..index, prefix);
    for row in rows.iter_mut() {
        if row.seq >= index {
            row.seq += shift;
        }
        if let Some(sources) = row.sources.as_mut() {
            for source in sources {
                if *source >= index {
                    *source += shift;
                }
            }
        }
        shift_surface(row.surface.as_mut(), index, shift);
        shift_payload(&mut row.data, &row.type_, index, shift);
    }
    for (seq, row) in rows.iter_mut().enumerate() {
        row.seq = seq;
    }
}

fn shift_surface(surface: Option<&mut Value>, index: usize, shift: usize) {
    let Some(surface) = surface.and_then(Value::as_object_mut) else {
        return;
    };
    for key in ["start", "end", "startSeq", "endSeq"] {
        if let Some(value) = surface.get(key).and_then(Value::as_u64) {
            let value = usize::try_from(value).unwrap_or(usize::MAX);
            if value >= index {
                surface.insert(key.to_owned(), Value::from(value + shift));
            }
        }
    }
}

fn shift_payload(data: &mut Map<String, Value>, type_: &str, index: usize, shift: usize) {
    let shift_one = |value: &mut Value| {
        if let Some(number) = value.as_u64() {
            let number = usize::try_from(number).unwrap_or(usize::MAX);
            if number >= index {
                *value = Value::from(number + shift);
            }
        }
    };
    match type_ {
        "command/done" => {
            if let Some(value) = data.get_mut("sourceEventSeq") {
                shift_one(value);
            }
        }
        "compaction/summary" | "compaction/prune" => {
            if let Some(range) = data.get_mut("shadowedRange").and_then(Value::as_object_mut) {
                for key in ["start", "end"] {
                    if let Some(value) = range.get_mut(key) {
                        shift_one(value);
                    }
                }
            }
            if let Some(values) = data.get_mut("shadowedSeqs").and_then(Value::as_array_mut) {
                values.iter_mut().for_each(shift_one);
            }
        }
        "session/title" | "session/title-llm-request" => {
            if let Some(values) = data.get_mut("messageSeqs").and_then(Value::as_array_mut) {
                values.iter_mut().for_each(shift_one);
            }
        }
        _ => {}
    }
}

fn event_to_row(event: &migration_steps::Event) -> Result<Row, Failure> {
    parse_loose_row(&event.to_value())
}

fn parse_loose_row(value: &Value) -> Result<Row, Failure> {
    let record = object(value, "migrated event")?;
    Ok(Row {
        type_: record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        seq: count_of(record.get("seq"), "seq")?,
        time: signed(record.get("time"), "time")?,
        data: object(record.get("data").unwrap_or(&Value::Null), "data")?.clone(),
        ignorable: record
            .get("ignorable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sources: match record.get("sourceEventSeqs") {
            None => None,
            Some(value) => Some(number_list(Some(value))?),
        },
        surface: record.get("surfaceOp").cloned(),
    })
}

fn migrate_v3(
    header: &LogicalHeader,
    rows: Vec<Row>,
    children: &[Value],
) -> Result<(Vec<Row>, usize), Failure> {
    let mut mapping = Vec::new();
    let mut output = Vec::new();
    let mut next_seq = 0usize;
    let mut turn = None::<usize>;
    let mut step_open = false;
    let mut next_turn_spliced = false;
    let mut cut = if header.is_seeded { None } else { Some(0) };
    let mut source_cut = cut;
    let mut catalogs: Vec<Value> = Vec::new();
    let mut foreign = None::<usize>;
    let mut time = header.created_at;
    for row in rows {
        if row.seq != mapping.len() {
            return Err(invalid("V3 source events must be dense"));
        }
        if let Some(interrupted) = restart_turn(&row, turn, step_open, next_turn_spliced) {
            output.push(Row {
                type_: "turn/end".to_owned(),
                seq: next_seq,
                time: row.time,
                data: json_map(&[
                    ("turn", Value::from(interrupted)),
                    (
                        "reason",
                        Value::Object(json_map(&[(
                            "kind",
                            Value::String("interrupted".to_owned()),
                        )])),
                    ),
                ]),
                ignorable: false,
                sources: None,
                surface: None,
            });
            next_seq += 1;
        }
        next_turn_spliced = row.type_ == "agent/inbox/spliced"
            && row.data.get("target").and_then(Value::as_str) == Some("next-turn")
            && row
                .data
                .get("inserted")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty());
        match row.type_.as_str() {
            "turn/start" => {
                turn = row
                    .data
                    .get("turn")
                    .and_then(Value::as_u64)
                    .and_then(|value| usize::try_from(value).ok())
            }
            "turn/end" => turn = None,
            "step/start" => step_open = true,
            "step/end" => step_open = false,
            _ => {}
        }
        let target = next_seq;
        next_seq += 1;
        time = row.time;
        if row.type_ == "session/end-seed"
            && row.data.get("inherited").and_then(Value::as_bool) == Some(true)
        {
            if !header.is_seeded {
                return Err(invalid(
                    "unseeded format v3 Session contains an inherited end-seed marker",
                ));
            }
            source_cut = Some(row.seq);
            cut = Some(target);
            catalogs.clear();
        } else if row.type_ == "subagent/catalog" {
            catalogs.push(Value::Object(row.data.clone()));
        }
        if row.type_ == "session-log-deepseek/delivery-accepted" {
            if row.data.get("sessionFormatVersion").and_then(Value::as_u64) == Some(4) {
                return Err(unsupported(
                    "format v3 delivery marker claims target format v4",
                ));
            }
            if row.data.get("sessionFormatVersion").and_then(Value::as_u64) == Some(3)
                && row.data.get("sessionId").and_then(Value::as_str) != Some(header.id.as_str())
            {
                foreign = Some(row.seq);
            }
        }
        if row.ignorable && !released_v3_type(&row.type_) {
            let mut opaque = row;
            opaque.type_ = format!("plugin:{}", opaque.type_);
            opaque.seq = target;
            mapping.push(target);
            output.push(opaque);
            continue;
        }
        if !released_v3_type(&row.type_) {
            return Err(unsupported(format!(
                "format v3 contains unknown event type {} at seq {}",
                row.type_, row.seq
            )));
        }
        let mut remapped = remap_v3(row, target, &mapping)?;
        mapping.push(target);
        rewrite_sources(&mut remapped)?;
        lift_tool_result(&mut remapped)?;
        namespace_content(&mut remapped)?;
        output.push(remapped);
    }
    let source_cut = source_cut.ok_or_else(|| invalid("V3 inherited event count"))?;
    if let Some(seq) = foreign
        && (header.parent_session.is_none() || seq >= source_cut)
    {
        return Err(invalid(
            "current-generation delivery marker names the wrong Session",
        ));
    }
    let mut seen = BTreeMap::new();
    for catalog in &catalogs {
        let id = catalog
            .get("childId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if seen.insert(id.clone(), catalog.clone()).is_some() {
            return Err(unsupported(format!("duplicate catalog child {id}")));
        }
    }
    let mut candidates = children.to_vec();
    candidates.sort_by(|left, right| {
        let left_time = left
            .get("childCreatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let right_time = right
            .get("childCreatedAt")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        left_time.cmp(&right_time).then_with(|| {
            left.get("childId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .cmp(
                    right
                        .get("childId")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
        })
    });
    for child in candidates {
        let id = child
            .get("childId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if seen.contains_key(id) {
            continue;
        }
        let fact = child_catalog_fact(&child).unwrap_or_else(|| {
            json_map(&[
                ("version", Value::from(1)),
                ("childId", Value::String(id.to_owned())),
                (
                    "childCreatedAt",
                    child
                        .get("childCreatedAt")
                        .cloned()
                        .unwrap_or(Value::from(0)),
                ),
                ("mode", Value::String("unknown".to_owned())),
            ])
        });
        seen.insert(id.to_owned(), Value::Object(fact.clone()));
        output.push(Row {
            type_: "subagent/catalog".to_owned(),
            seq: next_seq,
            time,
            data: fact,
            ignorable: false,
            sources: None,
            surface: None,
        });
        next_seq += 1;
    }
    Ok((output, cut.unwrap_or(source_cut)))
}

fn restart_turn(row: &Row, turn: Option<usize>, step_open: bool, spliced: bool) -> Option<usize> {
    if row.type_ != "turn/start" || step_open || !spliced {
        return None;
    }
    let open = turn?;
    let next = row.data.get("turn").and_then(Value::as_u64)?;
    (usize::try_from(next).ok()? == open + 1).then_some(open)
}

fn remap_v3(mut row: Row, seq: usize, mapping: &[usize]) -> Result<Row, Failure> {
    let original = row.seq;
    let reference = |value: usize| -> Result<usize, Failure> {
        if value >= original {
            return Err(invalid("V3 reference must name an earlier source event"));
        }
        mapping
            .get(value)
            .copied()
            .ok_or_else(|| invalid("V3 reference must name an earlier source event"))
    };
    match row.type_.as_str() {
        "command/done" if row.data.contains_key("sourceEventSeq") => {
            let mapped = reference(count_of(row.data.get("sourceEventSeq"), "sourceEventSeq")?)?;
            row.data
                .insert("sourceEventSeq".to_owned(), Value::from(mapped));
        }
        "compaction/summary" | "compaction/prune" => {
            let range = row
                .data
                .get("shadowedRange")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let start = reference(count_of(range.get("start"), "start")?)?;
            let end = reference(count_of(range.get("end"), "end")?)?;
            row.data.insert(
                "shadowedRange".to_owned(),
                Value::Object(json_map(&[
                    ("start", Value::from(start)),
                    ("end", Value::from(end)),
                ])),
            );
            let seqs = number_list(row.data.get("shadowedSeqs"))?;
            row.data.insert(
                "shadowedSeqs".to_owned(),
                Value::Array(
                    seqs.into_iter()
                        .map(|value| reference(value).map(Value::from))
                        .collect::<Result<_, _>>()?,
                ),
            );
        }
        "session/title" | "session/title-llm-request" => {
            let seqs = number_list(row.data.get("messageSeqs"))?;
            row.data.insert(
                "messageSeqs".to_owned(),
                Value::Array(
                    seqs.into_iter()
                        .map(|value| reference(value).map(Value::from))
                        .collect::<Result<_, _>>()?,
                ),
            );
        }
        "image/offload" => {
            let targets = row
                .data
                .get("targets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut mapped = Vec::new();
            for target in targets {
                let mut target = target
                    .as_object()
                    .cloned()
                    .ok_or_else(|| invalid("image offload target must be an object"))?;
                let seq = reference(count_of(target.get("seq"), "seq")?)?;
                target.insert("seq".to_owned(), Value::from(seq));
                mapped.push(Value::Object(target));
            }
            row.data.insert("targets".to_owned(), Value::Array(mapped));
        }
        _ => {}
    }
    if let Some(sources) = row.sources.take() {
        row.sources = Some(
            sources
                .into_iter()
                .map(reference)
                .collect::<Result<_, _>>()?,
        );
    }
    if let Some(surface) = row
        .surface
        .clone()
        .and_then(|value| value.as_object().cloned())
    {
        if surface.get("op").and_then(Value::as_str) == Some("replace") {
            let start = reference(count_of(
                surface.get("startSeq").or_else(|| surface.get("start")),
                "startSeq",
            )?)?;
            let end = reference(count_of(
                surface.get("endSeq").or_else(|| surface.get("end")),
                "endSeq",
            )?)?;
            let mut surface = surface;
            surface.insert("startSeq".to_owned(), Value::from(start));
            surface.insert("endSeq".to_owned(), Value::from(end));
            row.surface = Some(Value::Object(surface));
        }
    }
    row.seq = seq;
    Ok(row)
}

fn rewrite_sources(row: &mut Row) -> Result<(), Failure> {
    let rewrite = |message: &mut Map<String, Value>| -> Result<(), Failure> {
        let Some(source) = message.get("source").and_then(Value::as_object).cloned() else {
            return Ok(());
        };
        let role = message.get("role").and_then(Value::as_str);
        message.insert(
            "source".to_owned(),
            Value::Object(rewrite_source(source, role)?),
        );
        Ok(())
    };
    match row.type_.as_str() {
        "user/message" => rewrite(&mut row.data)?,
        "assistant/message" | "tool/result" | "system/message" | "developer/message" => {
            if let Some(message) = row.data.get("message").and_then(Value::as_object).cloned() {
                let mut message = message;
                rewrite(&mut message)?;
                row.data
                    .insert("message".to_owned(), Value::Object(message));
            }
        }
        "agent/inbox/spliced" | "session/title-llm-request" => {
            let key = if row.type_ == "agent/inbox/spliced" {
                "inserted"
            } else {
                "messages"
            };
            if let Some(messages) = row.data.get(key).and_then(Value::as_array).cloned() {
                let mut rewritten = Vec::new();
                for message in messages {
                    let mut message = message
                        .as_object()
                        .cloned()
                        .ok_or_else(|| invalid("message must be an object"))?;
                    rewrite(&mut message)?;
                    rewritten.push(Value::Object(message));
                }
                row.data.insert(key.to_owned(), Value::Array(rewritten));
            }
        }
        _ => {}
    }
    Ok(())
}

fn rewrite_source(
    mut source: Map<String, Value>,
    role: Option<&str>,
) -> Result<Map<String, Value>, Failure> {
    if source.get("kind").and_then(Value::as_str) != Some("plugin") {
        return Ok(source);
    }
    let plugin = source
        .get("plugin")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("plugin source requires a string"))?
        .to_owned();
    let kind = match plugin.as_str() {
        "@deepseek-ai/dsh-system-prompt" if role == Some("system") => "system-prompt",
        "@deepseek-ai/dsh-system-prompt" => "runtime-context",
        "compact" => "compact-checkpoint",
        "tools-code-mode" | "tools-ptc" => "ptc-mode",
        "dsh-compaction-basic" => "compact-basic",
        "agent-instructions" | "session-reference" | "team-message" | "goal"
        | "skill-invocation" | "skill-catalog" | "coordinator" | "subagent-report"
        | "subagent-settled" | "webhook" | "agent-message" => plugin.as_str(),
        other => {
            let namespaced = format!("plugin:{other}");
            source.remove("plugin");
            source.insert("kind".to_owned(), Value::String(namespaced));
            return Ok(source);
        }
    };
    source.remove("plugin");
    source.insert("kind".to_owned(), Value::String(kind.to_owned()));
    Ok(source)
}

fn lift_tool_result(row: &mut Row) -> Result<(), Failure> {
    if row.type_ != "tool/result" {
        return Ok(());
    }
    let Some(message) = row.data.get("message").and_then(Value::as_object).cloned() else {
        return Ok(());
    };
    if message.get("role").and_then(Value::as_str) != Some("user") {
        return Ok(());
    }
    let source = message.get("source").and_then(Value::as_object).cloned();
    let call_id = source
        .as_ref()
        .and_then(|source| source.get("callId"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let content = message.get("content").and_then(Value::as_array);
    let wrapper = content
        .and_then(|items| items.first())
        .and_then(Value::as_object);
    let valid = message
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| !id.is_empty())
        && source
            .as_ref()
            .and_then(|source| source.get("kind"))
            .and_then(Value::as_str)
            == Some("tool")
        && !call_id.is_empty()
        && wrapper
            .and_then(|block| block.get("type"))
            .and_then(Value::as_str)
            == Some("tool-result")
        && wrapper
            .and_then(|block| block.get("toolCallId"))
            .and_then(Value::as_str)
            == Some(call_id.as_str());
    if !valid {
        return Err(invalid(format!(
            "format v3 tool/result at seq {} requires exactly one tool-result wrapper",
            row.seq
        )));
    }
    let wrapper = wrapper.cloned().unwrap_or_default();
    if wrapper
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool-result"))
        })
    {
        return Err(unsupported(
            "tool result contains a nested tool-result unsupported by this converter",
        ));
    }
    let mut lifted = message;
    lifted.insert("role".to_owned(), Value::String("tool".to_owned()));
    lifted.insert("toolCallId".to_owned(), Value::String(call_id));
    lifted.insert(
        "content".to_owned(),
        wrapper
            .get("content")
            .cloned()
            .unwrap_or(Value::Array(Vec::new())),
    );
    if let Some(is_error) = wrapper.get("isError").cloned() {
        lifted.insert("isError".to_owned(), is_error);
    }
    row.data.insert("message".to_owned(), Value::Object(lifted));
    Ok(())
}

fn namespace_content(row: &mut Row) -> Result<(), Failure> {
    if row.type_ == "request/header"
        && row
            .data
            .get("header")
            .and_then(|header| header.get("tools"))
            .and_then(Value::as_array)
            .is_some_and(|tools| {
                tools.iter().any(|tool| {
                    tool.as_object()
                        .is_some_and(|tool| tool.contains_key("deferLoading"))
                })
            })
    {
        return Err(unsupported(
            "request/header tool contains deferLoading, which is only defined in V4",
        ));
    }
    let rewrite_blocks = |value: &Value| -> Value {
        let Some(blocks) = value.as_array() else {
            return value.clone();
        };
        Value::Array(
            blocks
                .iter()
                .map(|block| {
                    let Some(record) = block.as_object() else {
                        return block.clone();
                    };
                    let Some(type_) = record.get("type").and_then(Value::as_str) else {
                        return block.clone();
                    };
                    if known_block(type_) {
                        return block.clone();
                    }
                    let mut record = record.clone();
                    record.insert("type".to_owned(), Value::String(format!("plugin:{type_}")));
                    Value::Object(record)
                })
                .collect(),
        )
    };
    for key in ["content", "summary", "rawOutput"] {
        if row.data.contains_key(key) {
            let rewritten = rewrite_blocks(&row.data[key]);
            row.data.insert(key.to_owned(), rewritten);
        }
    }
    if let Some(message) = row.data.get("message").and_then(Value::as_object).cloned() {
        let mut message = message;
        if message.contains_key("content") {
            let rewritten = rewrite_blocks(&message["content"]);
            message.insert("content".to_owned(), rewritten);
        }
        row.data
            .insert("message".to_owned(), Value::Object(message));
    }
    Ok(())
}

fn known_block(type_: &str) -> bool {
    matches!(
        type_,
        "text" | "reasoning" | "image" | "file" | "tool-call" | "tool-result"
    ) || type_.starts_with("plugin:")
}

fn child_catalog_fact(source: &Value) -> Option<Map<String, Value>> {
    let descriptor = source.get("descriptor")?.as_object()?;
    let count = source.get("descriptorCount").and_then(Value::as_u64)?;
    let version = descriptor.get("version").and_then(Value::as_u64)?;
    if count != 1 || !matches!(version, 1 | 2 | 3) {
        return None;
    }
    let mode = if version == 1 {
        "continuable"
    } else {
        descriptor.get("mode").and_then(Value::as_str)?
    };
    if !matches!(mode, "continuable" | "one-shot") {
        return None;
    }
    let mut fact = json_map(&[
        ("version", Value::from(1)),
        (
            "childId",
            Value::String(
                source
                    .get("childId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            ),
        ),
        (
            "childCreatedAt",
            source
                .get("childCreatedAt")
                .cloned()
                .unwrap_or(Value::from(0)),
        ),
        ("mode", Value::String(mode.to_owned())),
    ]);
    if let Some(label) = descriptor.get("label").and_then(Value::as_str) {
        fact.insert("label".to_owned(), Value::String(label.to_owned()));
    }
    Some(fact)
}

fn historical_children(path: Option<&Path>, parent_id: &str) -> Result<Vec<Value>, SessionError> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let Some(directory) = path.parent() else {
        return Ok(Vec::new());
    };
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut children = Vec::new();
    for entry in entries {
        let entry = entry?;
        let child = entry.path();
        if child == path || child.extension().and_then(|value| value.to_str()) != Some("zst") {
            continue;
        }
        let text = match read_log_text(&child) {
            Ok(text) => text,
            Err(SessionError::Compression(_) | SessionError::Corrupt { .. }) => continue,
            Err(error) => return Err(error),
        };
        if text.trim().is_empty() {
            continue;
        }
        let values = match numbered_rows(&text) {
            Ok(rows) => rows.into_iter().map(|(_, value)| value).collect::<Vec<_>>(),
            Err(_) => continue,
        };
        let Some(version) = values.first().and_then(header_version) else {
            continue;
        };
        if version > 3 {
            continue;
        }
        let (header, events) = match decode_released(&values, version) {
            Ok(decoded) => decoded,
            Err(_) => continue,
        };
        if header.origin.as_deref() != Some("subagent")
            || header.parent_session.as_deref() != Some(parent_id)
        {
            continue;
        }
        let (header, events) = migrate_released(header, events, &[]).map_err(into_session)?;
        let descriptors: Vec<&Row> = events
            .iter()
            .filter(|row| row.type_ == "subagent/descriptor" && row.seq >= header.inherited)
            .collect();
        let mut fact = Map::new();
        fact.insert("childId".to_owned(), Value::String(header.id));
        fact.insert("childCreatedAt".to_owned(), Value::from(header.created_at));
        fact.insert("descriptorCount".to_owned(), Value::from(descriptors.len()));
        fact.insert(
            "descriptor".to_owned(),
            descriptors
                .first()
                .map(|row| Value::Object(row.data.clone()))
                .unwrap_or(Value::Null),
        );
        if let Some(path) = child.to_str() {
            fact.insert("sourcePath".to_owned(), Value::String(path.to_owned()));
        }
        children.push(Value::Object(fact));
    }
    Ok(children)
}

fn project_current(header: &LogicalHeader, rows: &[Row]) -> Result<RestoredSession, Failure> {
    let mut events = Vec::new();
    for row in rows {
        if !known_current(&row.type_) && !row.ignorable && !row.type_.starts_with("plugin:") {
            return Err(unsupported(format!(
                "format v4 contains unknown event type {} at seq {}",
                row.type_, row.seq
            )));
        }
        let time = u64::try_from(row.time).ok();
        events.extend(
            project_row(row, rows)?
                .into_iter()
                .map(|event| (event, time)),
        );
    }
    Ok(RestoredSession {
        header: SessionHeaderMeta {
            created_at: u64::try_from(header.created_at).unwrap_or(0),
            cwd: header.cwd.clone(),
            parent_session: header.parent_session.clone(),
            origin: header.origin.clone(),
            agent_preset: header.agent_preset.clone(),
            is_seeded: header.is_seeded,
            delegation_depth: header.delegation_depth,
        },
        events,
    })
}

fn project_row(row: &Row, rows: &[Row]) -> Result<Vec<SessionEvent>, Failure> {
    let event = match row.type_.as_str() {
        "turn/start" => SessionEvent::TurnStart {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
        },
        "turn/end" => SessionEvent::TurnEnd {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            reason: turn_reason(row.data.get("reason"))?,
        },
        "step/start" => SessionEvent::StepStart {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            step: count_of(row.data.get("step"), "step")? as u64,
        },
        "step/end" => SessionEvent::StepEnd {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            step: count_of(row.data.get("step"), "step")? as u64,
        },
        "user/message" => SessionEvent::UserMessage {
            message: message_from(&row.data, Role::User)?,
        },
        "developer/message" => SessionEvent::DeveloperMessage {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            step: count_of(row.data.get("step"), "step")? as u64,
            message: message_from(message_record(&row.data)?, Role::Developer)?,
            header_seq: row.data.get("headerSeq").and_then(Value::as_u64),
        },
        "system/message" => SessionEvent::SystemMessage {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            step: count_of(row.data.get("step"), "step")? as u64,
            message: message_from(message_record(&row.data)?, Role::System)?,
        },
        "assistant/message" => {
            let message_record = message_record(&row.data)?;
            let message = message_from(message_record, Role::Assistant)?;
            let mut events = vec![SessionEvent::AssistantMessage {
                message: message.clone(),
            }];
            if let Some(usage) = usage_event(row.data.get("usage"), &message) {
                events.push(usage);
            }
            return Ok(events);
        }
        "tool/result" => {
            let message = message_record(&row.data)?;
            let call = message
                .get("toolCallId")
                .or_else(|| {
                    message
                        .get("source")
                        .and_then(|source| source.get("callId"))
                })
                .and_then(Value::as_str)
                .unwrap_or_default();
            let error = row.data.get("error").and_then(|value| {
                let name = value.get("name").and_then(Value::as_str)?;
                let code = value.get("code").and_then(Value::as_str)?;
                Some(crate::core::tools::ToolFailureInfo {
                    name: name.to_owned(),
                    code: code.to_owned(),
                    reason: value
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                })
            });
            return Ok(vec![SessionEvent::ToolResult {
                id: tool_id(call)?,
                content: content_blocks(message.get("content"))?,
                is_error: message
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || error.is_some()
                    || row.data.get("error").is_some(),
                error,
                meta: row
                    .data
                    .get("meta")
                    .cloned()
                    .filter(|value| !value.is_null()),
            }]);
        }
        "model/selection" => SessionEvent::ModelSelection {
            selection: crate::core::agent::ModelSelection {
                provider: text_field(&row.data, "provider"),
                model: text_field(&row.data, "model"),
                reasoning_effort: row
                    .data
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        },
        "permission/preset" => SessionEvent::PermissionPreset {
            preset: text_field(&row.data, "preset"),
        },
        "plan/mode" => SessionEvent::PlanMode {
            active: row
                .data
                .get("active")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "goal/change" => SessionEvent::GoalChange {
            operation: text_field(&row.data, "operation"),
            goal: row
                .data
                .get("goal")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| invalid(format!("goal/change goal is invalid: {error}")))?,
            rounds_started: count_of(row.data.get("roundsStarted"), "roundsStarted")? as u32,
            created_at: count_of(row.data.get("createdAt"), "createdAt")? as u64,
            updated_at: count_of(row.data.get("updatedAt"), "updatedAt")? as u64,
        },
        "workspace-root/change" | "working-directory/change" => SessionEvent::WorkspaceRootChange {
            cwd: directory_field(&row.data),
        },
        "sandbox/mode" => SessionEvent::SandboxMode {
            mode: text_field(&row.data, "mode"),
            source: row
                .data
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "approval/policy" => SessionEvent::ApprovalPolicy {
            policy: text_field(&row.data, "policy"),
        },
        "request/context" => SessionEvent::RequestContext {
            provider: text_field(&row.data, "provider"),
            model: text_field(&row.data, "model"),
            context_window: row.data.get("contextWindow").and_then(Value::as_u64),
            system_prompt_update: row
                .data
                .get("systemPromptUpdate")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "request/header" => SessionEvent::RequestHeader {
            header: row.data.get("header").cloned().unwrap_or(Value::Null),
        },
        "session/title" => SessionEvent::SessionTitle {
            title: text_field(&row.data, "title"),
            message_seqs: number_list(row.data.get("messageSeqs"))?
                .into_iter()
                .map(|value| value as u64)
                .collect(),
            source: row
                .data
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    row.data
                        .get("source")
                        .and_then(|source| source.get("kind"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "unknown".to_owned()),
        },
        "llm/retry" => SessionEvent::LlmRetry {
            attempt: u32::try_from(count_of(row.data.get("retry"), "retry")?).unwrap_or(u32::MAX),
            reason: row
                .data
                .get("failure")
                .and_then(|failure| failure.get("message"))
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "feedback/message-put" => return feedback_put(&row.data),
        "feedback/message-delete" => SessionEvent::MessageFeedbackDelete {
            message_id: row
                .data
                .get("messageId")
                .or_else(|| row.data.get("item").and_then(|item| item.get("messageId")))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        },
        "feedback/record" => SessionEvent::SessionFeedbackRecord {
            text: row
                .data
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned),
            category: row
                .data
                .get("category")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "compaction/summary" => {
            let seqs = number_list(row.data.get("shadowedSeqs"))?;
            return Ok(vec![SessionEvent::compaction_summary(
                text_field(&row.data, "compactionId"),
                content_text(row.data.get("summary")),
                shadowed_ids(rows, &seqs),
            )]);
        }
        "image/offload" => SessionEvent::ImageOffload {
            attachments: offloaded_attachments(row, rows),
            targets: Vec::new(),
        },
        "subagent/descriptor" => {
            // Credible v3 payloads fold; anything else still emits a non-credible one-shot so
            // projections reset to null without aborting the restore.
            match serde_json::from_value::<crate::subagent::descriptor::SubagentDescriptorData>(
                Value::Object(row.data.clone()),
            ) {
                Ok(data) => SessionEvent::SubagentDescriptor(data),
                Err(_) => SessionEvent::SubagentDescriptor(
                    crate::subagent::descriptor::SubagentDescriptorData::OneShot {
                        version: 0,
                        provider: String::new(),
                        label: None,
                    },
                ),
            }
        }
        "team/mode" => SessionEvent::TeamMode {
            enabled: row
                .data
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        "team/task" => SessionEvent::TeamTask {
            version: row.data.get("version").and_then(Value::as_u64).unwrap_or(0),
            team_id: text_field(&row.data, "teamId"),
            task: row.data.get("task").cloned().unwrap_or(Value::Null),
        },
        "action-cards/decision" => SessionEvent::ActionCardsDecision {
            card_id: text_field(&row.data, "cardId"),
            action: text_field(&row.data, "action"),
            phase: text_field(&row.data, "phase"),
            data: row.data.get("data").cloned(),
        },
        "todo/write" => SessionEvent::TodoWrite {
            todos: serde_json::from_value(
                row.data
                    .get("todos")
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new())),
            )
            .map_err(|error| invalid(format!("todo/write is not a todo list: {error}")))?,
        },
        "agent/inbox/spliced" => SessionEvent::InboxSpliced {
            target: text_field(&row.data, "target"),
            start: row
                .data
                .get("start")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok())
                .unwrap_or(0),
            removed_count: row
                .data
                .get("removedCount")
                .and_then(Value::as_u64)
                .and_then(|value| usize::try_from(value).ok()),
            inserted: inbox_inserted(&row.data)?,
            outcome: row
                .data
                .get("outcome")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        "assistant/attempt" => SessionEvent::AssistantAttempt {
            turn: count_of(row.data.get("turn"), "turn")? as u64,
            step: count_of(row.data.get("step"), "step")? as u64,
            stream: row
                .data
                .get("stream")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        },
        "tool/ptc-dispatch-start" => SessionEvent::PtcDispatchStart {
            root_call_id: tool_id(&text_field(&row.data, "rootCallId"))?,
            parent_call_id: tool_id(&text_field(&row.data, "parentCallId"))?,
            sub_call_id: tool_id(&text_field(&row.data, "subCallId"))?,
            name: text_field(&row.data, "name"),
            arguments: row
                .data
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
        },
        "tool/ptc-dispatch" => SessionEvent::PtcDispatch {
            root_call_id: tool_id(&text_field(&row.data, "rootCallId"))?,
            parent_call_id: tool_id(&text_field(&row.data, "parentCallId"))?,
            sub_call_id: tool_id(&text_field(&row.data, "subCallId"))?,
            name: text_field(&row.data, "name"),
            arguments: row
                .data
                .get("arguments")
                .cloned()
                .unwrap_or(Value::Object(Map::new())),
            is_error: row
                .data
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            content: content_blocks(row.data.get("content"))?,
        },
        _ => return Ok(Vec::new()),
    };
    Ok(vec![event])
}

fn feedback_put(data: &Map<String, Value>) -> Result<Vec<SessionEvent>, Failure> {
    let item = data.get("item").and_then(Value::as_object);
    let source = item.unwrap_or(data);
    let rating = source.get("rating").cloned().unwrap_or(Value::Null);
    let rating = serde_json::from_value(rating)
        .map_err(|error| invalid(format!("feedback rating is invalid: {error}")))?;
    Ok(vec![SessionEvent::MessageFeedbackPut {
        message_id: source
            .get("messageId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        rating,
        note: source
            .get("note")
            .and_then(Value::as_str)
            .map(str::to_owned),
        category: source
            .get("category")
            .and_then(Value::as_str)
            .map(str::to_owned),
        version: source
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("1")
            .to_owned(),
        created_at: source.get("createdAt").and_then(Value::as_i64).unwrap_or(0),
        updated_at: source.get("updatedAt").and_then(Value::as_i64).unwrap_or(0),
    }])
}

fn inbox_inserted(data: &Map<String, Value>) -> Result<Vec<Message>, Failure> {
    let Some(items) = data.get("inserted").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut messages = Vec::with_capacity(items.len());
    for item in items {
        let record = item
            .as_object()
            .ok_or_else(|| invalid("inbox splice inserted item must be an object"))?;
        messages.push(message_from(record, Role::User)?);
    }
    Ok(messages)
}

fn message_record(data: &Map<String, Value>) -> Result<&Map<String, Value>, Failure> {
    data.get("message")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("event message must be an object"))
}

fn message_from(record: &Map<String, Value>, fallback: Role) -> Result<Message, Failure> {
    let role = match record.get("role").and_then(Value::as_str) {
        Some("system") => Role::System,
        Some("developer") => Role::Developer,
        Some("assistant") => Role::Assistant,
        Some("tool") => Role::Tool,
        Some("user") => Role::User,
        _ => fallback,
    };
    let id = record
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("message");
    let id =
        MessageId::new(id).map_err(|error| invalid(format!("message id is invalid: {error}")))?;
    let source_record = record.get("source").and_then(Value::as_object);
    Ok(Message::new(
        id,
        role,
        message_source(role, source_record)?,
        content_blocks(record.get("content"))?,
    ))
}

fn message_source(
    role: Role,
    source: Option<&Map<String, Value>>,
) -> Result<MessageSource, Failure> {
    if role == Role::System {
        let source = source.cloned().unwrap_or_default();
        let reset = source.get("reset").and_then(Value::as_bool) == Some(true);
        let complete = source.get("complete").and_then(Value::as_bool) == Some(true);
        let sections = source
            .get("sections")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(crate::session::message::SystemPromptSection {
                            name: row.get("name").and_then(Value::as_str)?.to_owned(),
                            state: row.get("state").and_then(Value::as_str).map(str::to_owned),
                            content_index: row
                                .get("contentIndex")
                                .and_then(Value::as_u64)
                                .and_then(|n| usize::try_from(n).ok()),
                            order: row
                                .get("order")
                                .and_then(Value::as_i64)
                                .and_then(|n| i32::try_from(n).ok()),
                            notice_index: row
                                .get("noticeIndex")
                                .and_then(Value::as_array)
                                .map(|indexes| {
                                    indexes
                                        .iter()
                                        .filter_map(|value| {
                                            value.as_u64().and_then(|n| usize::try_from(n).ok())
                                        })
                                        .collect()
                                })
                                .unwrap_or_default(),
                        })
                    })
                    .collect()
            });
        return Ok(MessageSource::SystemPrompt {
            reset,
            complete,
            sections,
        });
    }
    let source = source.cloned().unwrap_or_default();
    let kind = source.get("kind").and_then(Value::as_str).unwrap_or("user");
    let rpc_id = source
        .get("rpcId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let client_time_zone = source
        .get("clientTimeZone")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if role == Role::Assistant || kind == "model" {
        return Ok(MessageSource::Model {
            provider: source
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            model: source
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned(),
            replay_state: source
                .get("replayState")
                .or_else(|| source.get("replay_state"))
                .cloned(),
        });
    }
    if kind == "tool-registry" {
        return Ok(MessageSource::ToolRegistry);
    }
    if kind == "tool" {
        let call = source
            .get("callId")
            .or_else(|| source.get("call_id"))
            .and_then(Value::as_str)
            .unwrap_or("tool");
        return Ok(MessageSource::Tool {
            call_id: tool_id(call)?,
        });
    }
    if kind == "retry" {
        return Ok(MessageSource::Retry {
            rpc_id,
            client_time_zone,
        });
    }
    if kind == "goal" {
        let goal_id = source
            .get("goalId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if goal_id.is_empty() {
            return Err(invalid("goal message source requires goalId"));
        }
        let revision = source
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("goal message source requires a revision"))?;
        let round = source
            .get("round")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("goal message source requires a round"))?;
        let round = u32::try_from(round)
            .map_err(|_| invalid("goal message source round must fit in 32 bits"))?;
        return Ok(MessageSource::Goal {
            goal_id,
            revision,
            round,
        });
    }
    if kind == "user-question-reply" {
        return Ok(MessageSource::UserQuestionReply {
            call_id: source
                .get("callId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            outcome: source
                .get("outcome")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        });
    }
    if matches!(kind, "relay" | "agent-message")
        && source
            .get("form")
            .and_then(Value::as_str)
            .unwrap_or("relay")
            == "relay"
        && let Some(from) = source
            .get("from")
            .or_else(|| source.get("senderSessionId"))
            .and_then(Value::as_str)
            .and_then(|id| AgentId::new(id).ok())
    {
        return Ok(MessageSource::Relay { from });
    }
    if kind == "runtime-context" {
        let sections = source
            .get("sections")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let name = row.get("name").and_then(Value::as_str)?.to_owned();
                        let text = row.get("text").and_then(Value::as_str)?.to_owned();
                        Some(crate::session::message::ContextSnapshotSection { name, text })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Ok(MessageSource::RuntimeContext {
            form: Some(ContextForm::Snapshot),
            sections,
        });
    }
    if kind == "time-context" {
        return Ok(MessageSource::TimeContext {
            form: Some(context_form(kind)),
            sections: snapshot_sections(&source),
        });
    }
    if kind == "tmux-context" {
        return Ok(MessageSource::TmuxContext {
            form: Some(context_form(kind)),
            sections: snapshot_sections(&source),
        });
    }
    if kind == "agent-instructions" {
        let changes = source
            .get("changes")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(crate::session::message::AgentInstructionChange {
                            action: row.get("action").and_then(Value::as_str)?.to_owned(),
                            scope: row.get("scope").and_then(Value::as_str)?.to_owned(),
                            path: row.get("path").and_then(Value::as_str)?.to_owned(),
                            digest: row.get("digest").and_then(Value::as_str).map(str::to_owned),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Ok(MessageSource::AgentInstructions {
            form: Some(ContextForm::Instructions),
            baseline: source.get("baseline").and_then(Value::as_bool) == Some(true),
            baseline_identity: source
                .get("baselineIdentity")
                .and_then(Value::as_str)
                .map(str::to_owned),
            changes,
        });
    }
    if kind == "session-reference" {
        let references = source
            .get("references")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some(crate::session::message::SessionReferenceRecord {
                            session_id: row
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            label: row
                                .get("label")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            captured_format_version: row
                                .get("capturedFormatVersion")
                                .and_then(Value::as_u64),
                            captured_through_seq: row
                                .get("capturedThroughSeq")
                                .and_then(Value::as_u64),
                            compacted: row.get("compacted").and_then(Value::as_bool) == Some(true),
                            original_messages: row
                                .get("originalMessages")
                                .and_then(Value::as_u64)
                                .and_then(|n| usize::try_from(n).ok())
                                .unwrap_or(0),
                            retained_messages: row
                                .get("retainedMessages")
                                .and_then(Value::as_u64)
                                .and_then(|n| usize::try_from(n).ok())
                                .unwrap_or(0),
                            omitted_messages: row
                                .get("omittedMessages")
                                .and_then(Value::as_u64)
                                .and_then(|n| usize::try_from(n).ok())
                                .unwrap_or(0),
                            omitted_bytes: row
                                .get("omittedBytes")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                            truncated: row.get("truncated").and_then(Value::as_bool) == Some(true),
                            input_index: row
                                .get("inputIndex")
                                .and_then(Value::as_u64)
                                .and_then(|n| usize::try_from(n).ok())
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        return Ok(MessageSource::SessionReference {
            form: Some(ContextForm::Recall),
            version: source
                .get("version")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(1),
            references,
        });
    }
    let form = if kind == "user" {
        None
    } else {
        Some(context_form(kind))
    };
    Ok(MessageSource::User {
        form,
        rpc_id,
        client_time_zone,
    })
}

fn snapshot_sections(
    source: &Map<String, Value>,
) -> Vec<crate::session::message::ContextSnapshotSection> {
    source
        .get("sections")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let name = row.get("name").and_then(Value::as_str)?.to_owned();
                    let text = row.get("text").and_then(Value::as_str)?.to_owned();
                    Some(crate::session::message::ContextSnapshotSection { name, text })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn context_form(kind: &str) -> ContextForm {
    match kind {
        "agent-instructions" | "instructions" => ContextForm::Instructions,
        "skill-catalog" | "catalog" => ContextForm::Catalog,
        "runtime-context" | "time-context" | "tmux-context" | "snapshot" => ContextForm::Snapshot,
        "session-reference" | "recall" => ContextForm::Recall,
        "relay" | "agent-message" => ContextForm::Relay,
        _ => ContextForm::Notice,
    }
}

fn content_blocks(value: Option<&Value>) -> Result<Vec<ContentBlock>, Failure> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Some(blocks) = value.as_array() else {
        return Err(invalid("message content must be an array"));
    };
    blocks.iter().map(content_block).collect()
}

fn content_block(value: &Value) -> Result<ContentBlock, Failure> {
    let Some(record) = value.as_object() else {
        return Ok(ContentBlock::Text {
            text: value.to_string(),
        });
    };
    let type_ = record.get("type").and_then(Value::as_str).unwrap_or("text");
    match type_ {
        "text" | "reasoning" => {
            let text = record
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if type_ == "reasoning" {
                Ok(ContentBlock::Reasoning { text })
            } else {
                Ok(ContentBlock::Text { text })
            }
        }
        "tool-call" => {
            let id = record
                .get("id")
                .or_else(|| record.get("callId"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let arguments = match record.get("arguments") {
                Some(Value::String(text)) => text.clone(),
                Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned()),
                None => String::new(),
            };
            Ok(ContentBlock::ToolCall {
                id: tool_id(id)?,
                name: record
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                arguments,
            })
        }
        "image" => Ok(ContentBlock::Image {
            attachment: image_content_ref(record.get("attachment")),
        }),
        "file" => Ok(ContentBlock::File {
            attachment: attachment_id(record.get("attachment")),
        }),
        _ => Ok(ContentBlock::Text {
            text: serde_json::to_string(value).unwrap_or_else(|_| type_.to_owned()),
        }),
    }
}

fn image_content_ref(value: Option<&Value>) -> crate::llm::ImageContentRef {
    match value {
        Some(value @ (Value::String(_) | Value::Object(_))) => {
            serde_json::from_value(value.clone()).unwrap_or_else(|_| {
                crate::llm::ImageContentRef::id_only(attachment_id(Some(value)))
            })
        }
        other => crate::llm::ImageContentRef::id_only(attachment_id(other)),
    }
}

fn attachment_id(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Object(record)) => record
            .get("attachmentId")
            .or_else(|| record.get("id"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

fn usage_event(value: Option<&Value>, message: &Message) -> Option<SessionEvent> {
    let usage = value?.as_object()?;
    let input = usage
        .get("inputTokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)?;
    let output = usage
        .get("outputTokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)?;
    let model = match &message.source {
        MessageSource::Model { model, .. } => model.clone(),
        _ => "unknown".to_owned(),
    };
    Some(SessionEvent::ModelUsage {
        model,
        input_tokens: input,
        output_tokens: output,
    })
}

fn turn_reason(value: Option<&Value>) -> Result<TurnEndReason, Failure> {
    let record = value.and_then(Value::as_object);
    let kind = record
        .and_then(|record| record.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("completed");
    Ok(match kind {
        "completed" => TurnEndReason::Completed,
        "blocked" => TurnEndReason::Blocked,
        "max-tokens" => TurnEndReason::Budget,
        "interrupted" => TurnEndReason::Aborted {
            cause: "interrupted".to_owned(),
        },
        "forked" => TurnEndReason::Aborted {
            cause: "forked".to_owned(),
        },
        "aborted" => TurnEndReason::Aborted {
            cause: record
                .and_then(|record| record.get("reason"))
                .and_then(|reason| {
                    reason
                        .get("kind")
                        .and_then(Value::as_str)
                        .or_else(|| reason.as_str())
                })
                .unwrap_or("aborted")
                .to_owned(),
        },
        "error" => {
            let error = record
                .and_then(|record| record.get("error"))
                .and_then(Value::as_object);
            TurnEndReason::Failed {
                message: error
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("error")
                    .to_owned(),
                code: error
                    .and_then(|error| error.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("UNKNOWN")
                    .to_owned(),
            }
        }
        other => TurnEndReason::Aborted {
            cause: other.to_owned(),
        },
    })
}

fn shadowed_ids(rows: &[Row], seqs: &[usize]) -> Vec<String> {
    let selected = seqs.iter().copied().collect::<BTreeSet<_>>();
    let mut ids = Vec::new();
    for row in rows {
        if selected.contains(&row.seq) {
            ids.extend(row_shadow_ids(row));
        }
        if row.type_ == "user/message"
            && row
                .data
                .get("source")
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                == Some("compact-checkpoint")
            && row
                .sources
                .as_ref()
                .is_some_and(|sources| sources.iter().any(|seq| selected.contains(seq)))
            && let Some(id) = row.data.get("id").and_then(Value::as_str)
        {
            ids.push(id.to_owned());
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

fn row_shadow_ids(row: &Row) -> Vec<String> {
    let mut ids = Vec::new();
    let message = if row.type_ == "user/message" {
        Some(&row.data)
    } else {
        row.data.get("message").and_then(Value::as_object)
    };
    if let Some(id) = message
        .and_then(|message| message.get("id"))
        .and_then(Value::as_str)
    {
        ids.push(id.to_owned());
    }
    if let Some(content) = message
        .and_then(|message| message.get("content"))
        .and_then(Value::as_array)
    {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("tool-call")
                && let Some(id) = block.get("id").and_then(Value::as_str)
            {
                ids.push(id.to_owned());
            }
        }
    }
    if let Some(call) = message
        .and_then(|message| message.get("toolCallId"))
        .and_then(Value::as_str)
    {
        ids.push(call.to_owned());
    }
    ids
}

fn offloaded_attachments(row: &Row, rows: &[Row]) -> Vec<String> {
    if let Some(attachments) = row.data.get("attachments").and_then(Value::as_array) {
        return attachments
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    let Some(targets) = row.data.get("targets").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    for target in targets {
        let Some(target) = target.as_object() else {
            continue;
        };
        let Some(seq) = target
            .get("seq")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
        else {
            continue;
        };
        let Some(source) = rows.iter().find(|row| row.seq == seq) else {
            continue;
        };
        let content = if source.type_ == "user/message" {
            source.data.get("content")
        } else {
            source
                .data
                .get("message")
                .and_then(|message| message.get("content"))
        };
        let Some(blocks) = content.and_then(Value::as_array) else {
            continue;
        };
        let indexes = target
            .get("imageIndexes")
            .and_then(Value::as_array)
            .cloned();
        for (index, block) in blocks.iter().enumerate() {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let selected = indexes.as_ref().is_none_or(|indexes| {
                indexes
                    .iter()
                    .any(|value| value.as_u64() == Some(index as u64))
            });
            if selected {
                attachments.push(attachment_id(block.get("attachment")));
            }
        }
    }
    attachments
}

fn preset_from_events(rows: &[Row]) -> Option<String> {
    rows.iter().rev().find_map(|row| {
        if row.type_ == "agent-preset/selected" {
            row.data
                .get("agentPreset")
                .and_then(Value::as_str)
                .map(|preset| {
                    if preset == "code" {
                        "ptc".to_owned()
                    } else {
                        preset.to_owned()
                    }
                })
        } else {
            None
        }
    })
}

fn content_text(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    value
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn directory_field(data: &Map<String, Value>) -> String {
    ["cwd", "directory", "root", "path"]
        .into_iter()
        .find_map(|key| data.get(key).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

fn text_field(data: &Map<String, Value>, key: &str) -> String {
    data.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn tool_id(value: &str) -> Result<ToolCallId, Failure> {
    ToolCallId::new(value).map_err(|error| invalid(format!("tool call id is invalid: {error}")))
}

fn known_current(type_: &str) -> bool {
    const TYPES: &[&str] = &[
        "action-cards/decision",
        "agent-preset/selected",
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "assistant/attempt",
        "assistant/message",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "compaction/summary",
        "deliverables/presented",
        "developer/message",
        "feedback/message-delete",
        "feedback/message-put",
        "feedback/record",
        "goal/change",
        "hook/invoked",
        "hook/result",
        "image/offload",
        "job/registered",
        "job/settled",
        "llm/retry",
        "llm/retry-started",
        "model/selection",
        "permission/preset",
        "plan/mode",
        "request/context",
        "request/header",
        "sandbox/mode",
        "schedule/change",
        "session-log-deepseek/delivery-accepted",
        "session/end-seed",
        "session/title",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/catalog",
        "subagent/descriptor",
        "subagent/model-selection-policy",
        "system/message",
        "team/member",
        "team/message/delivered",
        "team/message/queued",
        "team/mode",
        "team/task",
        "todo/write",
        "tool-workflow/agent-end",
        "tool-workflow/agent-start",
        "tool-workflow/run-end",
        "tool-workflow/run-start",
        "tool/call",
        "tool/ptc-dispatch",
        "tool/ptc-dispatch-start",
        "tool/result",
        "turn/end",
        "turn/start",
        "user/message",
        "web/deepseek-search-llm-request",
        "working-directory/change",
        "workspace-root/change",
        "workspace/changes",
    ];
    TYPES.binary_search(&type_).is_ok()
}

fn released_v3_type(type_: &str) -> bool {
    const TYPES: &[&str] = &[
        "agent-preset/selected",
        "agent/inbox/spliced",
        "approval/asked",
        "approval/decided",
        "approval/policy",
        "assistant/attempt",
        "assistant/message",
        "command/done",
        "command/run",
        "compaction/end",
        "compaction/prune",
        "compaction/start",
        "compaction/summary",
        "deliverables/presented",
        "feedback/message-delete",
        "feedback/message-put",
        "feedback/record",
        "goal/change",
        "hook/invoked",
        "hook/result",
        "image/offload",
        "llm/retry",
        "llm/retry-started",
        "model/selection",
        "permission/preset",
        "plan/mode",
        "request/context",
        "request/header",
        "sandbox/mode",
        "schedule/change",
        "session-log-deepseek/delivery-accepted",
        "session/end-seed",
        "session/title",
        "session/title-llm-request",
        "step/end",
        "step/start",
        "subagent/catalog",
        "subagent/descriptor",
        "subagent/model-selection-policy",
        "system/message",
        "team/member",
        "team/message/delivered",
        "team/message/queued",
        "team/task",
        "todo/write",
        "tool-workflow/agent-end",
        "tool-workflow/agent-start",
        "tool-workflow/run-end",
        "tool-workflow/run-start",
        "tool/call",
        "tool/ptc-dispatch",
        "tool/ptc-dispatch-start",
        "tool/result",
        "turn/end",
        "turn/start",
        "user/message",
        "web/deepseek-search-llm-request",
        "workspace/changes",
    ];
    TYPES.binary_search(&type_).is_ok()
}

fn header_from_steps(header: &migration_steps::Header) -> LogicalHeader {
    LogicalHeader {
        version: header.version,
        id: header.id.clone(),
        created_at: header.created_at,
        is_seeded: header.is_seeded,
        delegation_depth: u64::try_from(header.delegation_depth).unwrap_or(u64::MAX),
        cwd: header.cwd.clone(),
        parent_session: header.parent_session.clone(),
        origin: header.origin.clone(),
        agent_preset: header.agent_preset.clone(),
        inherited: 0,
    }
}

impl Row {
    fn to_value(&self) -> Value {
        let mut row = Map::new();
        row.insert("type".to_owned(), Value::String(self.type_.clone()));
        row.insert("seq".to_owned(), Value::from(self.seq));
        row.insert("time".to_owned(), Value::from(self.time));
        row.insert("data".to_owned(), Value::Object(self.data.clone()));
        if self.ignorable {
            row.insert("ignorable".to_owned(), Value::Bool(true));
        }
        if let Some(sources) = &self.sources {
            row.insert(
                "sourceEventSeqs".to_owned(),
                Value::Array(sources.iter().copied().map(Value::from).collect()),
            );
        }
        if let Some(surface) = &self.surface {
            row.insert("surfaceOp".to_owned(), surface.clone());
        }
        Value::Object(row)
    }
}

fn is_surface(type_: &str) -> bool {
    matches!(
        type_,
        "system/message" | "user/message" | "assistant/message" | "tool/result"
    )
}

fn object<'a>(value: &'a Value, label: &str) -> Result<&'a Map<String, Value>, Failure> {
    value
        .as_object()
        .ok_or_else(|| invalid(format!("{label} must be an object")))
}

fn count_of(value: Option<&Value>, label: &str) -> Result<usize, Failure> {
    let number = value
        .and_then(Value::as_u64)
        .ok_or_else(|| invalid(format!("{label} must be a non-negative integer")))?;
    usize::try_from(number).map_err(|_| invalid(format!("{label} must be a non-negative integer")))
}

fn non_negative(value: Option<&Value>, label: &str) -> Result<i64, Failure> {
    let number = signed(value, label)?;
    if number < 0 {
        return Err(invalid(format!("{label} must be a non-negative integer")));
    }
    Ok(number)
}

fn signed(value: Option<&Value>, label: &str) -> Result<i64, Failure> {
    value
        .and_then(Value::as_i64)
        .or_else(|| {
            value
                .and_then(Value::as_u64)
                .and_then(|number| i64::try_from(number).ok())
        })
        .ok_or_else(|| invalid(format!("{label} must be an integer")))
}

fn number_list(value: Option<&Value>) -> Result<Vec<usize>, Failure> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or_else(|| invalid("sequence list must be an array"))?
        .iter()
        .map(|item| count_of(Some(item), "sequence"))
        .collect()
}

fn json_map(entries: &[(&str, Value)]) -> Map<String, Value> {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}
