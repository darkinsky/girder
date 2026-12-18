//! Flat worker-thread JSON wire from `@deepseek-ai/dsh-code-runtime-worker-thread`.
//!
//! `encodeWorkerJson` / `decodeWorkerJson` carry one lossless value as a pre-order token list so
//! the message port never structured-clones the value's own nesting. Markers are exactly
//! `{kind,length}` or `{kind,keys}`; anything else is rejected.

use crate::code_runtime::json::{
    CodeJsonValue, is_neg_zero, is_non_lossless_number, is_safe_integer,
};

/// Flatten `value` into the worker-thread token list.
pub fn encode_worker_json(value: &CodeJsonValue) -> CodeJsonValue {
    let mut wire = Vec::new();
    let mut pending = vec![value];
    while let Some(current) = pending.pop() {
        match current {
            CodeJsonValue::Null => wire.push(CodeJsonValue::Null),
            CodeJsonValue::Bool(flag) => wire.push(CodeJsonValue::Bool(*flag)),
            CodeJsonValue::Number(number) => wire.push(CodeJsonValue::Number(*number)),
            CodeJsonValue::String(text) => wire.push(CodeJsonValue::String(text.clone())),
            CodeJsonValue::Array(items) => {
                wire.push(CodeJsonValue::object(vec![
                    ("kind", CodeJsonValue::string("array")),
                    ("length", CodeJsonValue::Number(usize_as_f64(items.len()))),
                ]));
                pending.extend(items.iter().rev());
            }
            CodeJsonValue::Object(entries) => {
                let keys = CodeJsonValue::Array(
                    entries
                        .iter()
                        .map(|(key, _)| CodeJsonValue::String(key.clone()))
                        .collect(),
                );
                wire.push(CodeJsonValue::object(vec![
                    ("kind", CodeJsonValue::string("object")),
                    ("keys", keys),
                ]));
                pending.extend(entries.iter().rev().map(|(_, item)| item));
            }
        }
    }
    CodeJsonValue::Array(wire)
}

/// Rebuild a lossless value from an untrusted token list. Malformed input is `None`.
pub fn decode_worker_json(input: &CodeJsonValue) -> Option<CodeJsonValue> {
    let CodeJsonValue::Array(tokens) = input else {
        return None;
    };
    if tokens.is_empty() {
        return None;
    }
    let mut frames: Vec<Frame> = Vec::new();
    let mut root = None;
    for (token_index, token) in tokens.iter().enumerate() {
        let remaining = tokens.len() - token_index - 1;
        let (ready, frame) = match classify_token(token)? {
            Token::Scalar(value) => (Some(value), None),
            Token::Array { length } => {
                if length > remaining {
                    return None;
                }
                if length == 0 {
                    (Some(CodeJsonValue::Array(Vec::new())), None)
                } else {
                    (
                        None,
                        Some(Frame::Array {
                            items: Vec::with_capacity(length),
                            length,
                        }),
                    )
                }
            }
            Token::Object { keys } => {
                if keys.len() > remaining {
                    return None;
                }
                if keys.is_empty() {
                    (Some(CodeJsonValue::Object(Vec::new())), None)
                } else {
                    (
                        None,
                        Some(Frame::Object {
                            items: Vec::with_capacity(keys.len()),
                            keys,
                        }),
                    )
                }
            }
        };
        if let Some(value) = ready {
            if !attach(&mut frames, &mut root, value) {
                return None;
            }
        }
        if let Some(frame) = frame {
            frames.push(frame);
        }
        if !close_finished(&mut frames, &mut root) {
            return None;
        }
    }
    if frames.is_empty() { root } else { None }
}

enum Token {
    Scalar(CodeJsonValue),
    Array { length: usize },
    Object { keys: Vec<String> },
}

enum Frame {
    Array {
        items: Vec<CodeJsonValue>,
        length: usize,
    },
    Object {
        items: Vec<CodeJsonValue>,
        keys: Vec<String>,
    },
}

fn classify_token(token: &CodeJsonValue) -> Option<Token> {
    match token {
        CodeJsonValue::Null => Some(Token::Scalar(CodeJsonValue::Null)),
        CodeJsonValue::Bool(flag) => Some(Token::Scalar(CodeJsonValue::Bool(*flag))),
        CodeJsonValue::String(text) => Some(Token::Scalar(CodeJsonValue::String(text.clone()))),
        CodeJsonValue::Number(number) => {
            if is_non_lossless_number(*number) {
                None
            } else {
                Some(Token::Scalar(CodeJsonValue::Number(*number)))
            }
        }
        CodeJsonValue::Array(_) => None,
        CodeJsonValue::Object(entries) => container_token(entries),
    }
}

fn container_token(entries: &[(String, CodeJsonValue)]) -> Option<Token> {
    if entries.len() != 2 {
        return None;
    }
    let kind = object_get(entries, "kind")?.as_str()?;
    match kind {
        "array" => {
            let length = object_get(entries, "length")?.as_f64()?;
            let length = length_usize(length)?;
            if !has_only_keys(entries, &["kind", "length"]) {
                return None;
            }
            Some(Token::Array { length })
        }
        "object" => {
            let keys_value = object_get(entries, "keys")?;
            let CodeJsonValue::Array(keys) = keys_value else {
                return None;
            };
            if !has_only_keys(entries, &["kind", "keys"]) {
                return None;
            }
            let mut names = Vec::with_capacity(keys.len());
            let mut seen = Vec::with_capacity(keys.len());
            for key in keys {
                let CodeJsonValue::String(name) = key else {
                    return None;
                };
                if seen.iter().any(|existing: &String| existing == name) {
                    return None;
                }
                seen.push(name.clone());
                names.push(name.clone());
            }
            Some(Token::Object { keys: names })
        }
        _ => None,
    }
}

fn has_only_keys(entries: &[(String, CodeJsonValue)], expected: &[&str]) -> bool {
    entries.len() == expected.len()
        && expected
            .iter()
            .all(|key| entries.iter().any(|(name, _)| name == key))
}

fn object_get<'a>(entries: &'a [(String, CodeJsonValue)], key: &str) -> Option<&'a CodeJsonValue> {
    entries
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn length_usize(number: f64) -> Option<usize> {
    if is_neg_zero(number) {
        return Some(0);
    }
    if !is_safe_integer(number) || number < 0.0 {
        return None;
    }
    usize::try_from(nonneg_safe_u64(number)).ok()
}

fn usize_as_f64(len: usize) -> f64 {
    match u32::try_from(len) {
        Ok(len) => f64::from(len),
        Err(_) => {
            #[allow(
                clippy::cast_precision_loss,
                reason = "only array lengths past 2^32 reach this cast, and decode rejects an unsafe integer length"
            )]
            {
                len as f64
            }
        }
    }
}

fn nonneg_safe_u64(number: f64) -> u64 {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "caller proved a non-negative safe integer, which is exact in u64"
    )]
    {
        number as u64
    }
}

fn attach(frames: &mut [Frame], root: &mut Option<CodeJsonValue>, value: CodeJsonValue) -> bool {
    let Some(parent) = frames.last_mut() else {
        if root.is_some() {
            return false;
        }
        *root = Some(value);
        return true;
    };
    match parent {
        Frame::Array { items, length } => {
            if items.len() >= *length {
                return false;
            }
            items.push(value);
            true
        }
        Frame::Object { items, keys } => {
            if items.len() >= keys.len() {
                return false;
            }
            items.push(value);
            true
        }
    }
}

fn close_finished(frames: &mut Vec<Frame>, root: &mut Option<CodeJsonValue>) -> bool {
    loop {
        let finished = match frames.last() {
            Some(Frame::Array { items, length }) => items.len() == *length,
            Some(Frame::Object { items, keys }) => items.len() == keys.len(),
            None => return true,
        };
        if !finished {
            return true;
        }
        let frame = frames.pop().expect("finished frame");
        let value = match frame {
            Frame::Array { items, .. } => CodeJsonValue::Array(items),
            Frame::Object { items, keys } => {
                CodeJsonValue::Object(keys.into_iter().zip(items).collect())
            }
        };
        if !attach(frames, root, value) {
            return false;
        }
    }
}
