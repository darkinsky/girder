//! fd-3 wire codecs from `@deepseek-ai/dsh-code-runtime-python`.
//!
//! The published package has no `PythonCodeRuntime`. It owns the versionless JSON-lines protocol
//! on the child's file descriptor 3: frame shapes, the truncation marker, the iterative
//! lossless-JSON helpers, and [`validate_child_frame`], which rebuilds hostile frames so a forged
//! field cannot ride along.

use crate::code_runtime::json::{self, CodeJsonValue, has_non_lossless_number, is_neg_zero};

/// Child-side file descriptor of the framed JSON channel. The host pins stdio index 3.
pub const PROTOCOL_FD: i32 = 3;

/// One frame's wire keys, split the way Python's `TypedDict` reports them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WireFrameFields {
    pub frame: &'static str,
    pub required: &'static [&'static str],
    pub optional: &'static [&'static str],
}

/// `WIRE_FRAME_FIELDS`, in the upstream role-map order. Required and optional names are sorted.
pub static WIRE_FRAME_FIELDS: &[WireFrameFields] = &[
    WireFrameFields {
        frame: "BootMessage",
        required: &[
            "addressSpaceBytes",
            "cpuSeconds",
            "maxLogBytes",
            "maxValueBytes",
            "namespaces",
            "type",
        ],
        optional: &[],
    },
    WireFrameFields {
        frame: "Namespace",
        required: &["global", "names"],
        optional: &["errorClass"],
    },
    WireFrameFields {
        frame: "RunMessage",
        required: &["program", "type"],
        optional: &[],
    },
    WireFrameFields {
        frame: "BootAckMessage",
        required: &["type"],
        optional: &[],
    },
    WireFrameFields {
        frame: "CallMessage",
        required: &["args", "global", "id", "name", "type"],
        optional: &[],
    },
    WireFrameFields {
        frame: "LogMessage",
        required: &["text", "type"],
        optional: &["truncated"],
    },
    WireFrameFields {
        frame: "DoneErrorField",
        required: &["kind", "message"],
        optional: &[],
    },
    WireFrameFields {
        frame: "DoneMessage",
        required: &["type"],
        optional: &["error", "value"],
    },
    WireFrameFields {
        frame: "ErrorClass",
        required: &["memberNameProperty", "name"],
        optional: &[],
    },
    WireFrameFields {
        frame: "ReplyOk",
        required: &["id", "ok", "type", "value"],
        optional: &[],
    },
    WireFrameFields {
        frame: "ReplyErr",
        required: &["id", "message", "ok", "type"],
        optional: &[],
    },
];

/// Program-visible exception class carried on a namespace declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorClassDescriptor {
    pub name: String,
    pub member_name_property: String,
}

/// One namespace inside a [`BootMessage`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BootNamespace {
    pub global: String,
    pub names: Vec<String>,
    pub error_class: Option<ErrorClassDescriptor>,
}

/// First line the host writes on fd 3. Resource limits plus the namespace list.
#[derive(Clone, Debug, PartialEq)]
pub struct BootMessage {
    pub cpu_seconds: f64,
    pub address_space_bytes: f64,
    pub max_log_bytes: f64,
    pub max_value_bytes: f64,
    pub namespaces: Vec<BootNamespace>,
}

/// Host answer to one call frame.
#[derive(Clone, Debug, PartialEq)]
pub enum ReplyMessage {
    Ok { id: f64, value: CodeJsonValue },
    Err { id: f64, message: String },
}

/// Why a child `done` frame failed. Wall, abort, and substrate death are host-side.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoneErrorKind {
    Exception,
    InvalidOutput,
    OutputLimit,
}

impl DoneErrorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exception => "exception",
            Self::InvalidOutput => "invalid-output",
            Self::OutputLimit => "output-limit",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "exception" => Some(Self::Exception),
            "invalid-output" => Some(Self::InvalidOutput),
            "output-limit" => Some(Self::OutputLimit),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DoneError {
    pub kind: DoneErrorKind,
    pub message: String,
}

/// A rebuilt child-to-host frame. Forged extras are dropped.
#[derive(Clone, Debug, PartialEq)]
pub enum ChildToHost {
    BootAck,
    Call {
        id: f64,
        global: String,
        name: String,
        args: CodeJsonValue,
    },
    Log {
        text: String,
        /// Present only when the child set the literal `true`.
        truncated: bool,
    },
    /// `value` and `error` are both kept when a forgery sends both. Callers must honor `error`
    /// and ignore `value` when it is set. The value is not scanned here; the done handler's
    /// bounded [`check_done_value`] does that.
    Done {
        value: Option<CodeJsonValue>,
        error: Option<DoneError>,
    },
}

impl ChildToHost {
    /// `JSON.stringify` of the rebuilt frame, in the field order the upstream object literal uses.
    pub fn to_json(&self) -> String {
        match self {
            Self::BootAck => r#"{"type":"boot-ack"}"#.to_owned(),
            Self::Log { text, truncated } => {
                let mut out = String::from("{\"type\":\"log\",\"text\":");
                out.push_str(&json::json_string_literal(text));
                if *truncated {
                    out.push_str(",\"truncated\":true");
                }
                out.push('}');
                out
            }
            Self::Call {
                id,
                global,
                name,
                args,
            } => {
                let mut out = format!(
                    "{{\"type\":\"call\",\"id\":{},\"global\":{},\"name\":{},\"args\":",
                    json::js_number_to_string(*id),
                    json::json_string_literal(global),
                    json::json_string_literal(name),
                );
                out.push_str(&json::stringify_json(args));
                out.push('}');
                out
            }
            Self::Done { value, error } => {
                let mut out = String::from("{\"type\":\"done\"");
                if let Some(value) = value {
                    out.push_str(",\"value\":");
                    out.push_str(&json::stringify_json(value));
                }
                if let Some(error) = error {
                    out.push_str(",\"error\":{\"kind\":");
                    out.push_str(&json::json_string_literal(error.kind.as_str()));
                    out.push_str(",\"message\":");
                    out.push_str(&json::json_string_literal(&error.message));
                    out.push('}');
                }
                out.push('}');
                out
            }
        }
    }
}

/// `[dsh-code-runtime-python] log capture truncated at ${maxBytes} bytes`.
pub fn log_truncation_marker(max_bytes: u64) -> String {
    format!("[dsh-code-runtime-python] log capture truncated at {max_bytes} bytes")
}

/// Result of [`check_done_value`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DoneValueCheck {
    Ok {
        bytes: u64,
    },
    /// The compact JSON form exceeds `max_bytes`. This wins over [`Self::NonLossless`].
    OverBudget,
    /// A finite budget fit a non-finite number or a negative zero.
    NonLossless,
}

/// Meter one parsed completion value and its losslessness in one pass.
///
/// Over-budget wins even when the value is also non-lossless, matching `checkDoneValue`. Byte
/// length uses [`encode_json_plain`][json::encode_json_plain]'s number spelling.
pub fn check_done_value(value: &CodeJsonValue, max_bytes: u64) -> DoneValueCheck {
    let non_lossless = has_non_lossless_number(value);
    match json::value_bytes_scalar_up_to(value, max_bytes) {
        None => DoneValueCheck::OverBudget,
        Some(_) if non_lossless => DoneValueCheck::NonLossless,
        Some(bytes) => DoneValueCheck::Ok { bytes },
    }
}

/// Rebuild one parsed fd-3 frame. Junk returns `None` and must be dropped.
pub fn validate_child_frame(raw: &CodeJsonValue) -> Option<ChildToHost> {
    let entries = raw.as_object()?;
    let type_name = entries.iter().find(|(key, _)| key == "type")?.1.as_str()?;
    match type_name {
        "boot-ack" => Some(ChildToHost::BootAck),
        "log" => {
            let text = raw.get("text")?.as_str()?.to_owned();
            let truncated = matches!(raw.get("truncated"), Some(CodeJsonValue::Bool(true)));
            Some(ChildToHost::Log { text, truncated })
        }
        "call" => {
            let id = raw.get("id")?.as_f64()?;
            if !id.is_finite() || is_neg_zero(id) {
                return None;
            }
            let global = raw.get("global")?.as_str()?.to_owned();
            let name = raw.get("name")?.as_str()?.to_owned();
            let args = raw.get("args")?.clone();
            if has_non_lossless_number(&args) {
                return None;
            }
            Some(ChildToHost::Call {
                id,
                global,
                name,
                args,
            })
        }
        "done" => {
            let value = raw.get("value").cloned();
            let Some(error_value) = raw.get("error") else {
                return Some(ChildToHost::Done { value, error: None });
            };
            let error_entries = error_value.as_object()?;
            let message = error_entries
                .iter()
                .find(|(key, _)| key == "message")?
                .1
                .as_str()?
                .to_owned();
            let kind = DoneErrorKind::parse(
                error_entries
                    .iter()
                    .find(|(key, _)| key == "kind")?
                    .1
                    .as_str()?,
            )?;
            Some(ChildToHost::Done {
                value,
                error: Some(DoneError { kind, message }),
            })
        }
        _ => None,
    }
}

/// Serialize a boot frame with JavaScript `JSON.stringify` number spelling.
pub fn boot_message_json(message: &BootMessage) -> String {
    let namespaces = CodeJsonValue::Array(
        message
            .namespaces
            .iter()
            .map(|namespace| {
                let mut fields = vec![
                    (
                        "global".to_owned(),
                        CodeJsonValue::string(&namespace.global),
                    ),
                    (
                        "names".to_owned(),
                        CodeJsonValue::Array(
                            namespace
                                .names
                                .iter()
                                .cloned()
                                .map(CodeJsonValue::String)
                                .collect(),
                        ),
                    ),
                ];
                if let Some(error_class) = &namespace.error_class {
                    fields.push((
                        "errorClass".to_owned(),
                        CodeJsonValue::object(vec![
                            ("name", CodeJsonValue::string(&error_class.name)),
                            (
                                "memberNameProperty",
                                CodeJsonValue::string(&error_class.member_name_property),
                            ),
                        ]),
                    ));
                }
                CodeJsonValue::Object(fields)
            })
            .collect(),
    );
    let value = CodeJsonValue::object(vec![
        ("type", CodeJsonValue::string("boot")),
        ("cpuSeconds", CodeJsonValue::Number(message.cpu_seconds)),
        (
            "addressSpaceBytes",
            CodeJsonValue::Number(message.address_space_bytes),
        ),
        ("maxLogBytes", CodeJsonValue::Number(message.max_log_bytes)),
        (
            "maxValueBytes",
            CodeJsonValue::Number(message.max_value_bytes),
        ),
        ("namespaces", namespaces),
    ]);
    json::stringify_json(&value)
}

/// Serialize a host reply. `ok: true` carries `value`; `ok: false` carries `message`.
pub fn reply_message_json(message: &ReplyMessage) -> String {
    match message {
        ReplyMessage::Ok { id, value } => {
            let rendered = CodeJsonValue::object(vec![
                ("type", CodeJsonValue::string("reply")),
                ("id", CodeJsonValue::Number(*id)),
                ("ok", CodeJsonValue::Bool(true)),
                ("value", value.clone()),
            ]);
            json::stringify_json(&rendered)
        }
        ReplyMessage::Err { id, message } => {
            let rendered = CodeJsonValue::object(vec![
                ("type", CodeJsonValue::string("reply")),
                ("id", CodeJsonValue::Number(*id)),
                ("ok", CodeJsonValue::Bool(false)),
                ("message", CodeJsonValue::string(message)),
            ]);
            json::stringify_json(&rendered)
        }
    }
}
