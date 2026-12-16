//! Newline-delimited JSON-RPC 2.0 frames shared by the ACP and SDK bridges.
//!
//! A line with `id` and `method` is a request. A line with `method` and no `id` is a notification.
//! A line that is not JSON, or not an object, is ignored. Invalid parameters become `-32602`.
//! Other handler failures become `-32603`.

use serde_json::{Value, json};

/// A handler failure, with the JSON-RPC code a client branches on.
///
/// `-32602` is an invalid parameter. `-32603` is an internal failure, including every SDK handler
/// error. The SDK transport does not use `-32602`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fault {
    /// JSON-RPC error code.
    pub code: i64,
    /// Client-safe message.
    pub message: String,
}

impl Fault {
    /// An invalid-parameter failure.
    #[must_use]
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            code: -32602,
            message: message.into(),
        }
    }

    /// An internal failure.
    #[must_use]
    pub fn internal(message: impl Into<String>) -> Self {
        Self {
            code: -32603,
            message: message.into(),
        }
    }

    /// A method the server does not implement.
    ///
    /// JSON-RPC `-32601`. The ACP connection uses this for unknown agent methods, the same class
    /// the Agent Client Protocol SDK reports as method-not-found.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self {
            code: -32601,
            message: message.into(),
        }
    }
}

/// One decoded frame.
#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    /// A request the peer expects an answer for.
    Request {
        /// The JSON-RPC id, preserved verbatim.
        id: Value,
        /// Method name.
        method: String,
        /// Parameters object. Arrays and scalars become `{}`.
        params: Value,
    },
    /// A notification. No response is written.
    Notification {
        /// Method name.
        method: String,
        /// Parameters object.
        params: Value,
    },
    /// A response to a request sent by this process.
    Response {
        /// The JSON-RPC id, preserved verbatim.
        id: Value,
        /// The successful result, when present.
        result: Option<Value>,
        /// The error object, when present.
        error: Option<Value>,
    },
    /// A response to a request this process did not send, or a frame with nothing to do.
    Ignore,
}

/// Decodes one line. Blank lines and malformed JSON are [`Frame::Ignore`].
#[must_use]
pub fn decode_line(line: &str) -> Frame {
    let line = line.trim();
    if line.is_empty() {
        return Frame::Ignore;
    }
    let Ok(message) = serde_json::from_str::<Value>(line) else {
        return Frame::Ignore;
    };
    let Some(object) = message.as_object() else {
        return Frame::Ignore;
    };
    let params = object_params(object.get("params"));
    match (
        object.get("id"),
        object.get("method").and_then(Value::as_str),
    ) {
        (Some(id), Some(method)) if id.is_string() || id.is_number() => Frame::Request {
            id: id.clone(),
            method: method.to_owned(),
            params,
        },
        (None, Some(method)) => Frame::Notification {
            method: method.to_owned(),
            params,
        },
        (Some(id), None)
            if (id.is_string() || id.is_number())
                && (object.contains_key("result") || object.contains_key("error")) =>
        {
            Frame::Response {
                id: id.clone(),
                result: object.get("result").cloned(),
                error: object.get("error").cloned(),
            }
        }
        _ => Frame::Ignore,
    }
}

/// Encodes a successful response, including the trailing newline.
#[must_use]
pub fn result_line(id: &Value, result: &Value) -> String {
    format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": id, "result": result })
    )
}

/// Encodes an error response, including the trailing newline.
#[must_use]
pub fn error_line(id: &Value, code: i64, message: &str) -> String {
    format!(
        "{}\n",
        json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
    )
}

/// Answers one line. Notifications are handled and produce no output.
#[allow(
    dead_code,
    reason = "kept as the deterministic single-thread protocol test seam"
)]
pub fn respond_line(
    line: &str,
    mut handle: impl FnMut(&str, &Value) -> Result<Value, Fault>,
) -> Option<String> {
    match decode_line(line) {
        Frame::Request { id, method, params } => Some(match handle(&method, &params) {
            Ok(result) => result_line(&id, &result),
            Err(fault) => error_line(&id, fault.code, &fault.message),
        }),
        Frame::Notification { method, params } => {
            let _ = handle(&method, &params);
            None
        }
        Frame::Response { .. } => None,
        Frame::Ignore => None,
    }
}

/// Reads protocol lines and writes response frames.
///
/// # Errors
///
/// Returns the first I/O error from the reader or the writer.
#[allow(
    dead_code,
    reason = "kept as the deterministic single-thread protocol test seam"
)]
pub fn serve_lines<R, W, F>(input: R, mut output: W, mut handle: F) -> std::io::Result<()>
where
    R: std::io::BufRead,
    W: std::io::Write,
    F: FnMut(&str, &Value) -> Result<Value, Fault>,
{
    for line in input.lines() {
        if let Some(frame) = respond_line(&line?, &mut handle) {
            output.write_all(frame.as_bytes())?;
            output.flush()?;
        }
    }
    Ok(())
}

fn object_params(params: Option<&Value>) -> Value {
    match params {
        Some(value) if value.is_object() => value.clone(),
        _ => json!({}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_round_trips_and_a_bad_line_is_ignored() {
        let line = respond_line(
            r#"{"jsonrpc":"2.0","id":7,"method":"initialize","params":{"cwd":"/tmp"}}"#,
            |method, params| {
                assert_eq!(method, "initialize");
                assert_eq!(params["cwd"], "/tmp");
                Ok(json!({ "ok": true }))
            },
        )
        .expect("response");
        let parsed: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["result"]["ok"], true);
        assert!(respond_line("not-json", |_, _| Ok(Value::Null)).is_none());
        assert!(
            respond_line(
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{}}"#,
                |_, _| Ok(Value::Null)
            )
            .is_none()
        );
        assert!(
            respond_line(
                r#"{"jsonrpc":"2.0","id":null,"method":"initialize"}"#,
                |_, _| { Ok(Value::Null) }
            )
            .is_none()
        );
    }

    #[test]
    fn a_handler_failure_is_an_internal_error() {
        let line = respond_line(r#"{"jsonrpc":"2.0","id":"a","method":"nope"}"#, |_, _| {
            Err(Fault::internal("unknown method: nope"))
        })
        .expect("error");
        let parsed: Value = serde_json::from_str(line.trim()).expect("json");
        assert_eq!(parsed["error"]["code"], -32603);
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("nope")
        );
    }
}
