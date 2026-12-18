//! `--json` run projection.
//!
//! Upstream `packages/bundle/headless/src/json-stream.ts`. Committed session events become
//! newline-delimited records. Text and reasoning are taken from the committed assistant message,
//! never from a live attempt that can still be discarded. The terminal `final` record is not bounded.

use serde_json::Value;

/// Default per-string and per-key cap.
pub const MAX_STRING_BYTES: usize = 8 * 1024;

/// Default cap on one projected line, newline included. `final` is exempt.
pub const MAX_EVENT_BYTES: usize = 32 * 1024;

const MAX_DEPTH: usize = 64;

/// A JSON value whose object keys keep insertion order, matching `JSON.stringify`.
#[derive(Clone, Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(serde_json::Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn from_value(value: &Value) -> Self {
        match value {
            Value::Null => Self::Null,
            Value::Bool(flag) => Self::Bool(*flag),
            Value::Number(number) => Self::Number(number.clone()),
            Value::String(text) => Self::String(text.clone()),
            Value::Array(items) => Self::Array(items.iter().map(Self::from_value).collect()),
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), Self::from_value(item)))
                    .collect(),
            ),
        }
    }

    fn is_scalar(&self) -> bool {
        !matches!(self, Self::Array(_) | Self::Object(_))
    }

    fn stringify(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Number(number) => out.push_str(&number.to_string()),
            Self::String(text) => {
                out.push('"');
                out.push_str(&escape_json(text));
                out.push('"');
            }
            Self::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Self::Object(pairs) => {
                out.push('{');
                for (index, (key, value)) in pairs.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('"');
                    out.push_str(&escape_json(key));
                    out.push_str("\":");
                    value.write(out);
                }
                out.push('}');
            }
        }
    }
}

fn escape_json(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{code:04x}", code = control as u32));
            }
            other => out.push(other),
        }
    }
    out
}

fn set_key(pairs: &mut Vec<(String, Json)>, key: &str, value: Json) {
    if let Some((_, slot)) = pairs.iter_mut().find(|(name, _)| name == key) {
        *slot = value;
    } else {
        pairs.push((key.to_owned(), value));
    }
}

struct BoundState {
    truncated: bool,
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let decoded = String::from_utf8_lossy(&text.as_bytes()[..max_bytes]).into_owned();
    if decoded.ends_with('\u{FFFD}') {
        let mut trimmed = decoded;
        trimmed.pop();
        trimmed
    } else {
        decoded
    }
}

fn bound_key(key: &str, max_bytes: usize, state: &mut BoundState) -> String {
    if key.len() <= max_bytes {
        key.to_owned()
    } else {
        state.truncated = true;
        truncate_utf8(key, max_bytes)
    }
}

fn bound_json(value: &Json, max_bytes: usize, state: &mut BoundState, depth: usize) -> Json {
    match value {
        Json::String(text) => {
            if text.len() <= max_bytes {
                Json::String(text.clone())
            } else {
                state.truncated = true;
                Json::String(truncate_utf8(text, max_bytes))
            }
        }
        Json::Array(items) => {
            if depth >= MAX_DEPTH {
                state.truncated = true;
                return Json::String("[truncated: depth]".to_owned());
            }
            Json::Array(
                items
                    .iter()
                    .map(|item| bound_json(item, max_bytes, state, depth + 1))
                    .collect(),
            )
        }
        Json::Object(pairs) => {
            if depth >= MAX_DEPTH {
                state.truncated = true;
                return Json::String("[truncated: depth]".to_owned());
            }
            let mut bounded = Vec::with_capacity(pairs.len());
            for (key, item) in pairs {
                let key = bound_key(key, max_bytes, state);
                let item = bound_json(item, max_bytes, state, depth + 1);
                if let Some((_, slot)) = bounded.iter_mut().find(|(name, _)| name == &key) {
                    *slot = item;
                } else {
                    bounded.push((key, item));
                }
            }
            Json::Object(bounded)
        }
        other => other.clone(),
    }
}

fn bound_event(event: &Json, max_string_bytes: usize) -> Json {
    let mut state = BoundState { truncated: false };
    let mut bounded = bound_json(event, max_string_bytes, &mut state, 0);
    if state.truncated {
        if let Json::Object(pairs) = &mut bounded {
            set_key(pairs, "truncated", Json::Bool(true));
        }
    }
    bounded
}

/// Serialize one projected payload under the string cap and the line cap.
///
/// The line cap reserves the newline the writer appends. When the line is still too long, scalar
/// fields survive and structured fields are dropped. When even those are too long, only `type` and
/// `truncated` remain.
#[must_use]
pub fn bound_json_line(event: &Value, max_string_bytes: usize, max_event_bytes: usize) -> String {
    let limit = max_event_bytes.saturating_sub(1);
    let bounded = bound_event(&Json::from_value(event), max_string_bytes);
    let line = bounded.stringify();
    if line.len() <= limit {
        return line;
    }
    let Json::Object(pairs) = bounded else {
        return line;
    };
    let mut scalars: Vec<(String, Json)> = pairs
        .into_iter()
        .filter(|(_, value)| value.is_scalar())
        .collect();
    set_key(&mut scalars, "truncated", Json::Bool(true));
    let short = Json::Object(scalars).stringify();
    if short.len() <= limit {
        return short;
    }
    let type_value = event
        .get("type")
        .cloned()
        .map(|value| Json::from_value(&value))
        .unwrap_or(Json::Null);
    Json::Object(vec![
        ("type".to_owned(), type_value),
        ("truncated".to_owned(), Json::Bool(true)),
    ])
    .stringify()
}

/// Provider token sample carried by an assistant attempt or message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepUsage {
    /// Prompt tokens.
    pub input_tokens: u64,
    /// Completion tokens.
    pub output_tokens: u64,
    /// Total, when both sides of a sum reported it.
    pub total_tokens: Option<u64>,
    /// Cache read tokens, when every contribution reported the bucket.
    pub cache_read_tokens: Option<u64>,
    /// Cache write tokens, when every contribution reported the bucket.
    pub cache_write_tokens: Option<u64>,
    /// Reasoning tokens, when every contribution reported the bucket.
    pub reasoning_tokens: Option<u64>,
}

impl StepUsage {
    fn to_json(&self) -> Json {
        let mut pairs = vec![
            (
                "inputTokens".to_owned(),
                Json::Number(self.input_tokens.into()),
            ),
            (
                "outputTokens".to_owned(),
                Json::Number(self.output_tokens.into()),
            ),
        ];
        if let Some(total) = self.total_tokens {
            pairs.push(("totalTokens".to_owned(), Json::Number(total.into())));
        }
        if let Some(cache) = self.cache_read_tokens {
            pairs.push(("cacheReadTokens".to_owned(), Json::Number(cache.into())));
        }
        if let Some(cache) = self.cache_write_tokens {
            pairs.push(("cacheWriteTokens".to_owned(), Json::Number(cache.into())));
        }
        if let Some(reasoning) = self.reasoning_tokens {
            pairs.push(("reasoningTokens".to_owned(), Json::Number(reasoning.into())));
        }
        Json::Object(pairs)
    }
}

#[derive(Clone, Debug)]
struct UsageState {
    usage: Option<StepUsage>,
    complete: bool,
}

fn add_usage(state: UsageState, next: Option<StepUsage>) -> UsageState {
    let Some(next) = next else {
        return UsageState {
            usage: state.usage,
            complete: false,
        };
    };
    let Some(total) = state.usage else {
        return UsageState {
            usage: Some(next),
            complete: state.complete,
        };
    };
    let sum = |left: Option<u64>, right: Option<u64>| match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        _ => None,
    };
    UsageState {
        usage: Some(StepUsage {
            input_tokens: total.input_tokens.saturating_add(next.input_tokens),
            output_tokens: total.output_tokens.saturating_add(next.output_tokens),
            total_tokens: sum(total.total_tokens, next.total_tokens),
            cache_read_tokens: sum(total.cache_read_tokens, next.cache_read_tokens),
            cache_write_tokens: sum(total.cache_write_tokens, next.cache_write_tokens),
            reasoning_tokens: sum(total.reasoning_tokens, next.reasoning_tokens),
        }),
        complete: state.complete,
    }
}

/// One chunk of an assistant attempt stream. Only `usage` is read back.
#[derive(Clone, Debug, PartialEq)]
pub enum AttemptChunk {
    /// Anything other than a usage sample.
    Other,
    /// A provider usage sample.
    Usage(StepUsage),
}

/// Assistant content the projection knows how to emit.
#[derive(Clone, Debug, PartialEq)]
pub enum AssistantBlock {
    /// Reasoning text.
    Reasoning(String),
    /// Visible text.
    Text(String),
    /// A tool call. The projection does not emit it from the message.
    Other,
}

/// Why a durable turn ended. Serialized as upstream's `reason` object.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnReason {
    /// The turn finished.
    Completed,
    /// The turn stopped on a model error.
    Error { code: String, message: String },
    /// Any other durable reason, kept as JSON.
    Other(Value),
}

impl TurnReason {
    fn to_json(&self) -> Json {
        match self {
            Self::Completed => Json::Object(vec![(
                "kind".to_owned(),
                Json::String("completed".to_owned()),
            )]),
            Self::Error { code, message } => Json::Object(vec![
                ("kind".to_owned(), Json::String("error".to_owned())),
                (
                    "error".to_owned(),
                    Json::Object(vec![
                        ("code".to_owned(), Json::String(code.clone())),
                        ("message".to_owned(), Json::String(message.clone())),
                    ]),
                ),
            ]),
            Self::Other(value) => Json::from_value(value),
        }
    }
}

/// One durable session event the projection understands.
#[derive(Clone, Debug, PartialEq)]
pub enum ProjectEvent {
    /// `turn/start`.
    TurnStart { turn: u64 },
    /// `step/start`.
    StepStart { turn: u64, step: u64 },
    /// A discarded or retried attempt. Its usage still counts.
    AssistantAttempt { stream: Vec<AttemptChunk> },
    /// The committed assistant message.
    AssistantMessage {
        /// Blocks in content order.
        content: Vec<AssistantBlock>,
        /// Usage on the message, when the field is present.
        usage: Option<StepUsage>,
        /// Stream samples used when `usage` is absent.
        stream: Vec<AttemptChunk>,
    },
    /// `step/end`.
    StepEnd { turn: u64, step: u64 },
    /// `turn/end`.
    TurnEnd { turn: u64, reason: TurnReason },
    /// `tool/call`.
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// `tool/result`. Replacements (`surfaceOp != append`) are skipped.
    ToolResult {
        /// `true` when `surfaceOp` is `append`.
        append: bool,
        call_id: String,
        is_error: bool,
        result: String,
        error: Option<Value>,
    },
    /// An event this projection does not emit.
    Ignore,
}

/// Live handle of one `--json` projection.
pub struct JsonProjection<W> {
    sink: W,
    session_id: String,
    max_string_bytes: usize,
    disposed: bool,
    usage: UsageState,
}

impl<W: std::io::Write> JsonProjection<W> {
    fn write_value(&mut self, event: &Json) {
        let line = bound_json_line_json(event, self.max_string_bytes, MAX_EVENT_BYTES);
        let _ = writeln!(self.sink, "{line}");
    }

    /// Project one durable event for this session.
    pub fn push(&mut self, event: &ProjectEvent) {
        if self.disposed {
            return;
        }
        match event {
            ProjectEvent::TurnStart { turn } => {
                self.write_value(&status("turn_start", *turn, None, None))
            }
            ProjectEvent::StepStart { turn, step } => {
                self.write_value(&status("step_start", *turn, Some(*step), None));
            }
            ProjectEvent::AssistantAttempt { stream } => {
                self.usage = add_usage(std::mem::take(&mut self.usage), stream_usage(stream));
            }
            ProjectEvent::AssistantMessage {
                content,
                usage,
                stream,
            } => {
                let sample = usage.clone().or_else(|| stream_usage(stream));
                self.usage = add_usage(std::mem::take(&mut self.usage), sample);
                for block in content {
                    match block {
                        AssistantBlock::Reasoning(text) => self.write_value(&Json::Object(vec![
                            ("type".to_owned(), Json::String("thinking".to_owned())),
                            ("text".to_owned(), Json::String(text.clone())),
                        ])),
                        AssistantBlock::Text(text) => self.write_value(&Json::Object(vec![
                            ("type".to_owned(), Json::String("text".to_owned())),
                            ("text".to_owned(), Json::String(text.clone())),
                        ])),
                        AssistantBlock::Other => {}
                    }
                }
            }
            ProjectEvent::StepEnd { turn, step } => {
                let state = std::mem::replace(
                    &mut self.usage,
                    UsageState {
                        usage: None,
                        complete: true,
                    },
                );
                let usage = (state.complete).then_some(state.usage).flatten();
                self.write_value(&status("step_end", *turn, Some(*step), usage.as_ref()));
            }
            ProjectEvent::TurnEnd { turn, reason } => {
                let mut pairs = status_pairs("turn_end", *turn, None, None);
                pairs.push(("reason".to_owned(), reason.to_json()));
                self.write_value(&Json::Object(pairs));
            }
            ProjectEvent::ToolCall {
                call_id,
                name,
                arguments,
            } => self.write_value(&Json::Object(vec![
                ("type".to_owned(), Json::String("tool_call".to_owned())),
                ("callId".to_owned(), Json::String(call_id.clone())),
                ("tool".to_owned(), Json::String(name.clone())),
                ("input".to_owned(), parse_arguments(arguments)),
            ])),
            ProjectEvent::ToolResult {
                append,
                call_id,
                is_error,
                result,
                error,
            } => {
                if !append {
                    return;
                }
                let mut pairs = vec![
                    ("type".to_owned(), Json::String("tool_result".to_owned())),
                    ("callId".to_owned(), Json::String(call_id.clone())),
                    (
                        "status".to_owned(),
                        Json::String(if *is_error { "error" } else { "completed" }.to_owned()),
                    ),
                    ("result".to_owned(), Json::String(result.clone())),
                ];
                if let Some(error) = error {
                    pairs.push(("error".to_owned(), Json::from_value(error)));
                }
                self.write_value(&Json::Object(pairs));
            }
            ProjectEvent::Ignore => {}
        }
    }

    /// Write the lossless terminal record. A disposed projection writes nothing.
    pub fn finish(&mut self, text: &str, reason: Option<&TurnReason>) {
        if self.disposed {
            return;
        }
        let event = Json::Object(vec![
            ("type".to_owned(), Json::String("final".to_owned())),
            (
                "sessionId".to_owned(),
                Json::String(self.session_id.clone()),
            ),
            (
                "reason".to_owned(),
                reason.map(TurnReason::to_json).unwrap_or(Json::Null),
            ),
            ("text".to_owned(), Json::String(text.to_owned())),
        ]);
        let _ = writeln!(self.sink, "{}", event.stringify());
    }

    /// Stop observing. Later `push` and `finish` calls write nothing.
    pub fn dispose(&mut self) {
        self.disposed = true;
    }
}

impl Default for UsageState {
    fn default() -> Self {
        Self {
            usage: None,
            complete: true,
        }
    }
}

fn status(phase: &str, turn: u64, step: Option<u64>, usage: Option<&StepUsage>) -> Json {
    Json::Object(status_pairs(phase, turn, step, usage))
}

fn status_pairs(
    phase: &str,
    turn: u64,
    step: Option<u64>,
    usage: Option<&StepUsage>,
) -> Vec<(String, Json)> {
    let mut pairs = vec![
        ("type".to_owned(), Json::String("status".to_owned())),
        ("phase".to_owned(), Json::String(phase.to_owned())),
        ("turn".to_owned(), Json::Number(turn.into())),
    ];
    if let Some(step) = step {
        pairs.push(("step".to_owned(), Json::Number(step.into())));
    }
    if let Some(usage) = usage {
        pairs.push(("usage".to_owned(), usage.to_json()));
    }
    pairs
}

fn stream_usage(stream: &[AttemptChunk]) -> Option<StepUsage> {
    stream.iter().rev().find_map(|chunk| match chunk {
        AttemptChunk::Usage(usage) => Some(usage.clone()),
        AttemptChunk::Other => None,
    })
}

fn parse_arguments(raw: &str) -> Json {
    if raw.is_empty() {
        return Json::Object(Vec::new());
    }
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => return Json::String(raw.to_owned()),
    };
    if has_non_finite(&parsed) {
        return Json::String(raw.to_owned());
    }
    Json::from_value(&parsed)
}

fn has_non_finite(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_none_or(|value| !value.is_finite()),
        Value::Array(items) => items.iter().any(has_non_finite),
        Value::Object(map) => map.values().any(has_non_finite),
        _ => false,
    }
}

fn bound_json_line_json(event: &Json, max_string_bytes: usize, max_event_bytes: usize) -> String {
    let limit = max_event_bytes.saturating_sub(1);
    let bounded = bound_event(event, max_string_bytes);
    let line = bounded.stringify();
    if line.len() <= limit {
        return line;
    }
    let Json::Object(pairs) = bounded else {
        return line;
    };
    let mut scalars: Vec<(String, Json)> = pairs
        .into_iter()
        .filter(|(_, value)| value.is_scalar())
        .collect();
    set_key(&mut scalars, "truncated", Json::Bool(true));
    let short = Json::Object(scalars).stringify();
    if short.len() <= limit {
        return short;
    }
    let type_value = event_type(event);
    Json::Object(vec![
        ("type".to_owned(), type_value),
        ("truncated".to_owned(), Json::Bool(true)),
    ])
    .stringify()
}

fn event_type(event: &Json) -> Json {
    let Json::Object(pairs) = event else {
        return Json::Null;
    };
    pairs
        .iter()
        .find(|(key, _)| key == "type")
        .map(|(_, value)| value.clone())
        .unwrap_or(Json::Null)
}

/// Open a projection and write the `session` record before any later event.
pub fn project_json_run<W: std::io::Write>(
    sink: W,
    session_id: impl Into<String>,
    cwd: impl Into<String>,
    max_string_bytes: Option<usize>,
) -> JsonProjection<W> {
    let mut projection = JsonProjection {
        sink,
        session_id: session_id.into(),
        max_string_bytes: max_string_bytes.unwrap_or(MAX_STRING_BYTES),
        disposed: false,
        usage: UsageState::default(),
    };
    let cwd = cwd.into();
    projection.write_value(&Json::Object(vec![
        ("type".to_owned(), Json::String("session".to_owned())),
        (
            "sessionId".to_owned(),
            Json::String(projection.session_id.clone()),
        ),
        ("cwd".to_owned(), Json::String(cwd)),
    ]));
    projection
}

/// One `--json` usage or runner error, with `type` before `message`.
#[must_use]
pub fn error_event_line(message: &str) -> String {
    bound_json_line_json(
        &Json::Object(vec![
            ("type".to_owned(), Json::String("error".to_owned())),
            ("message".to_owned(), Json::String(message.to_owned())),
        ]),
        MAX_STRING_BYTES,
        MAX_EVENT_BYTES,
    )
}

/// Parse one NDJSON line the projection wrote.
#[must_use]
pub fn parse_line(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or(Value::Null)
}

/// Object-key order helper used by tests that care about `__proto__`.
#[must_use]
pub fn object_keys(value: &Value) -> Vec<&str> {
    match value {
        Value::Object(map) => map.keys().map(String::as_str).collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(event: Value) -> String {
        bound_json_line(&event, MAX_STRING_BYTES, MAX_EVENT_BYTES)
    }

    fn ordered(pairs: &[(&str, Value)], max_string: usize, max_event: usize) -> String {
        let event = Json::Object(
            pairs
                .iter()
                .map(|(key, value)| ((*key).to_owned(), Json::from_value(value)))
                .collect(),
        );
        bound_json_line_json(&event, max_string, max_event)
    }

    #[test]
    fn truncates_strings_keys_depth_and_keeps_raw_non_finite_arguments() {
        let mut projection = project_json_run(Vec::<u8>::new(), "s1", "/work", Some(5));
        projection.push(&ProjectEvent::AssistantMessage {
            content: vec![AssistantBlock::Text("ééé".to_owned())],
            usage: None,
            stream: Vec::new(),
        });
        // The sink is owned. Re-run through the line helper for the byte cut.
        let text = bound_json_line(&json!({"type": "text", "text": "ééé"}), 5, 4096);
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            parsed,
            json!({"type": "text", "text": "éé", "truncated": true})
        );

        let mut sink = Vec::new();
        let mut projection = project_json_run(&mut sink, "s1", "/work", Some(11));
        projection.push(&ProjectEvent::ToolCall {
            call_id: "raw".to_owned(),
            name: "bash".to_owned(),
            arguments: "not json".to_owned(),
        });
        projection.push(&ProjectEvent::ToolCall {
            call_id: "nested".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"items": ["éééééé", null, true], "n": 1}).to_string(),
        });
        projection.push(&ProjectEvent::ToolCall {
            call_id: "inf".to_owned(),
            name: "bash".to_owned(),
            arguments: "{\"n\":1e400}".to_owned(),
        });
        projection.push(&ProjectEvent::ToolCall {
            call_id: "empty".to_owned(),
            name: "bash".to_owned(),
            arguments: String::new(),
        });
        projection.push(&ProjectEvent::ToolCall {
            call_id: "p".to_owned(),
            name: "bash".to_owned(),
            arguments: "{\"__proto__\":{\"polluted\":true},\"a\":1}".to_owned(),
        });
        let text = String::from_utf8(sink).unwrap();
        let events: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events[0]["type"], "session");
        assert_eq!(events[1]["input"], "not json");
        assert_eq!(events[2]["input"]["items"][0], "ééééé");
        assert_eq!(events[2]["truncated"], true);
        assert_eq!(events[3]["input"], "{\"n\":1e400}");
        assert_eq!(events[4]["input"], json!({}));
        let keys: Vec<&String> = events[5]["input"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["__proto__", "a"]);
        assert_eq!(events[5]["input"]["__proto__"], json!({"polluted": true}));
    }

    #[test]
    fn line_cap_drops_structure_before_scalars_and_reserves_the_newline() {
        let input: Vec<Value> = (0..20_000).map(Value::from).collect();
        let capped = bound_json_line(
            &json!({"type": "tool_call", "callId": "c", "tool": "bash", "input": input}),
            MAX_STRING_BYTES,
            1024,
        );
        assert!(capped.len() <= 1023);
        assert_eq!(
            serde_json::from_str::<Value>(&capped).unwrap(),
            json!({"type": "tool_call", "callId": "c", "tool": "bash", "truncated": true})
        );

        let reduced = ordered(
            &[("type", json!("text")), ("text", json!("x".repeat(2000)))],
            4096,
            64,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&reduced).unwrap(),
            json!({"type": "text", "truncated": true})
        );

        let reserved = ordered(
            &[("type", json!("text")), ("text", json!("x".repeat(39)))],
            4096,
            64,
        );
        assert!(reserved.len() + 1 <= 64);
        assert_eq!(
            serde_json::from_str::<Value>(&reserved).unwrap(),
            json!({"type": "text", "truncated": true})
        );

        let controls =
            line(json!({"type": "error", "message": "\u{0000}".repeat(MAX_STRING_BYTES)}));
        assert!(controls.len() + 1 <= MAX_EVENT_BYTES);
        assert_eq!(
            serde_json::from_str::<Value>(&controls).unwrap()["truncated"],
            true
        );
    }

    #[test]
    fn depth_cut_and_string_cap() {
        let mut deep = json!("leaf");
        for _ in 0..200 {
            deep = json!([deep]);
        }
        let parsed: Value =
            serde_json::from_str(&line(json!({"type": "tool_call", "input": deep}))).unwrap();
        assert_eq!(parsed["type"], "tool_call");
        assert_eq!(parsed["truncated"], true);

        let capped = bound_json_line(
            &json!({"type": "error", "message": "x".repeat(20)}),
            8,
            4096,
        );
        assert_eq!(
            serde_json::from_str::<Value>(&capped).unwrap(),
            json!({"type": "error", "message": "xxxxxxxx", "truncated": true})
        );
    }

    #[test]
    fn usage_sums_attempts_and_final_is_unbounded() {
        let mut sink = Vec::new();
        let mut projection = project_json_run(&mut sink, "s", "/work", None);
        let sample = |input, output, total, cache| StepUsage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: total,
            cache_read_tokens: cache,
            cache_write_tokens: None,
            reasoning_tokens: None,
        };
        projection.push(&ProjectEvent::AssistantAttempt {
            stream: vec![AttemptChunk::Usage(sample(10, 2, Some(12), Some(4)))],
        });
        projection.push(&ProjectEvent::AssistantMessage {
            content: vec![AssistantBlock::Text("ok".to_owned())],
            usage: Some(sample(3, 1, Some(4), None)),
            stream: Vec::new(),
        });
        projection.push(&ProjectEvent::StepEnd { turn: 1, step: 1 });
        let text = String::from_utf8(sink).unwrap();
        let events: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let step = events
            .iter()
            .rev()
            .find(|event| event["phase"] == "step_end")
            .unwrap();
        assert_eq!(
            step,
            &json!({
                "type": "status",
                "phase": "step_end",
                "turn": 1,
                "step": 1,
                "usage": { "inputTokens": 13, "outputTokens": 3, "totalTokens": 16 }
            })
        );

        let mut sink = Vec::new();
        let mut projection = project_json_run(&mut sink, "session-exact", "/work", Some(4));
        projection.finish("abcdefgh", Some(&TurnReason::Completed));
        let text = String::from_utf8(sink).unwrap();
        let final_event: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(
            final_event,
            json!({
                "type": "final",
                "sessionId": "session-exact",
                "reason": { "kind": "completed" },
                "text": "abcdefgh"
            })
        );
    }

    #[test]
    fn omits_step_usage_when_any_attempt_has_no_sample() {
        let mut sink = Vec::new();
        let mut projection = project_json_run(&mut sink, "s", "/work", None);
        projection.push(&ProjectEvent::AssistantAttempt {
            stream: vec![AttemptChunk::Usage(StepUsage {
                input_tokens: 7,
                output_tokens: 3,
                ..StepUsage::default()
            })],
        });
        projection.push(&ProjectEvent::AssistantMessage {
            content: vec![AssistantBlock::Text("ok".to_owned())],
            usage: None,
            stream: Vec::new(),
        });
        projection.push(&ProjectEvent::StepEnd { turn: 1, step: 1 });
        let text = String::from_utf8(sink).unwrap();
        let step: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(
            step,
            json!({"type": "status", "phase": "step_end", "turn": 1, "step": 1})
        );
    }

    #[test]
    fn dispose_stops_later_writes_and_skips_non_append_results() {
        let mut sink = Vec::new();
        let mut projection = project_json_run(&mut sink, "s", "/work", None);
        projection.dispose();
        projection.push(&ProjectEvent::AssistantMessage {
            content: vec![AssistantBlock::Text("late".to_owned())],
            usage: None,
            stream: Vec::new(),
        });
        projection.finish("ignored", None);
        projection = project_json_run(&mut sink, "s", "/work", None);
        projection.push(&ProjectEvent::ToolResult {
            append: false,
            call_id: "c".to_owned(),
            is_error: false,
            result: "hidden".to_owned(),
            error: None,
        });
        let text = String::from_utf8(sink).unwrap();
        let types: Vec<&str> = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter_map(|event| event["type"].as_str().map(str::to_owned))
            .map(|owned| match owned.as_str() {
                "session" => "session",
                other => panic!("unexpected {other}"),
            })
            .collect();
        assert_eq!(types, vec!["session", "session"]);
    }
}
