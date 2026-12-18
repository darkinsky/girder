//! Lossless-JSON boundary shared by the code-runtime backends.
//!
//! Upstream `@deepseek-ai/dsh-code-runtime` describes [`CodeJsonValue`] as JSON that survives a
//! host/worker crossing. The Python package's `encodeJsonPlain` / `checkDoneValue` and the worker
//! package's output ledger disagree on one point, and both are implemented here:
//!
//! - [`encode_json_plain`] matches `encodeJsonPlain`: an integral double outside the safe range is
//!   spelled with the exact integer the IEEE value holds (`BigInt(n)`), not `JSON.stringify`'s
//!   rounded spelling.
//! - [`json_value_bytes_up_to`] matches the worker's `jsonValueBytesUpTo`: numbers are metered with
//!   JavaScript `String(n)` / `JSON.stringify`.
//!
//! Walks are iterative. A Rust string cannot hold a lone UTF-16 surrogate, so the lone-surrogate
//! arm of the upstream scanners has no input to fire on; well-formed Unicode matches
//! `JSON.stringify` byte for byte.

use std::fmt::{self, Write};

/// How a number is spelled while walking a JSON value.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NumberStyle {
    /// `encodeJsonPlain` / `scalarJson`.
    Scalar,
    /// `JSON.stringify` / JavaScript `String`.
    JavaScript,
}

/// One JSON value as `JSON.parse` would produce it, including non-lossless numbers.
///
/// Non-finite numbers and negative zero are representable because hostile frames carry them.
/// [`snapshot_code_json`] drops those values; backends must not put them on the wire.
#[derive(Clone, Debug)]
pub enum CodeJsonValue {
    Null,
    Bool(bool),
    /// IEEE number. Negative zero is distinct from zero (`Object.is`).
    Number(f64),
    String(String),
    Array(Vec<CodeJsonValue>),
    /// Own properties in insertion order, which is what `JSON.parse` and `Object.keys` preserve.
    Object(Vec<(String, CodeJsonValue)>),
}

impl PartialEq for CodeJsonValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(left), Self::Bool(right)) => left == right,
            (Self::Number(left), Self::Number(right)) => numbers_equal(*left, *right),
            (Self::String(left), Self::String(right)) => left == right,
            (Self::Array(left), Self::Array(right)) => left == right,
            (Self::Object(left), Self::Object(right)) => left == right,
            _ => false,
        }
    }
}

impl CodeJsonValue {
    pub fn string(text: impl Into<String>) -> Self {
        Self::String(text.into())
    }

    pub fn object(entries: Vec<(impl Into<String>, Self)>) -> Self {
        Self::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        )
    }

    /// `true` when every number is finite and not negative zero.
    pub fn is_lossless(&self) -> bool {
        !has_non_lossless_number(self)
    }

    pub fn as_object(&self) -> Option<&[(String, Self)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_object()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            _ => None,
        }
    }
}

/// Failure while reading one JSON text the way `JSON.parse` would.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonParseError {
    pub message: String,
    pub index: usize,
}

impl fmt::Display for JsonParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "invalid JSON at {}: {}",
            self.index, self.message
        )
    }
}

impl std::error::Error for JsonParseError {}

/// Parse one JSON text with JavaScript `JSON.parse` number rules.
///
/// Integers beyond the safe range become the nearest f64. Negative zero keeps its sign bit.
/// `1e400` becomes infinity. Object key order is the order the keys first appear; a later
/// duplicate replaces the value in place.
pub fn parse_code_json(input: &str) -> Result<CodeJsonValue, JsonParseError> {
    let mut parser = Parser { input, index: 0 };
    parser.skip_ws();
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.index != parser.input.len() {
        return Err(parser.error("trailing data after the JSON value"));
    }
    Ok(value)
}

/// `encodeJsonPlain`: compact JSON, iterative, BigInt-exact for unsafe integral doubles.
pub fn encode_json_plain(value: &CodeJsonValue) -> String {
    write_json(value, NumberStyle::Scalar)
}

/// `JSON.stringify` spelling. Bridge frames and the worker output ledger use this, not
/// [`encode_json_plain`].
pub(crate) fn stringify_json(value: &CodeJsonValue) -> String {
    write_json(value, NumberStyle::JavaScript)
}

/// Meter a completion value the way Python `checkDoneValue` does.
pub fn value_bytes_scalar_up_to(value: &CodeJsonValue, max_bytes: u64) -> Option<u64> {
    count_json(value, NumberStyle::Scalar, max_bytes)
}

/// Meter a completion value the way the worker `jsonValueBytesUpTo` does.
pub fn json_value_bytes_up_to(value: &CodeJsonValue, max_bytes: i64) -> Option<u64> {
    let max_bytes = u64::try_from(max_bytes).ok()?;
    count_json(value, NumberStyle::JavaScript, max_bytes)
}

/// `true` when any number is non-finite or negative zero.
pub fn has_non_lossless_number(value: &CodeJsonValue) -> bool {
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        match current {
            CodeJsonValue::Number(number) if is_non_lossless_number(*number) => return true,
            CodeJsonValue::Array(items) => stack.extend(items.iter().rev()),
            CodeJsonValue::Object(entries) => {
                stack.extend(entries.iter().rev().map(|(_, item)| item));
            }
            _ => {}
        }
    }
    false
}

/// Detach a value only when it is lossless JSON. Cycles cannot occur in [`CodeJsonValue`].
pub fn snapshot_code_json(value: &CodeJsonValue) -> Option<CodeJsonValue> {
    if has_non_lossless_number(value) {
        None
    } else {
        Some(value.clone())
    }
}

pub(crate) fn is_non_lossless_number(number: f64) -> bool {
    !number.is_finite() || is_neg_zero(number)
}

pub(crate) fn is_neg_zero(number: f64) -> bool {
    number.to_bits() == (-0.0f64).to_bits()
}

pub(crate) fn numbers_equal(left: f64, right: f64) -> bool {
    left.to_bits() == right.to_bits() || (left.is_nan() && right.is_nan())
}

pub(crate) fn is_safe_integer(number: f64) -> bool {
    const MAX_SAFE: f64 = 9_007_199_254_740_991.0;
    number.is_finite() && is_integer(number) && number.abs() <= MAX_SAFE
}

pub(crate) fn is_integer(number: f64) -> bool {
    if !number.is_finite() {
        return false;
    }
    let truncated = number.trunc();
    truncated.to_bits() == number.to_bits()
}

/// JavaScript `String(number)` / `JSON.stringify` of a finite number, plus the non-finite spellings.
pub(crate) fn js_number_to_string(number: f64) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    if number.is_infinite() {
        return if number.is_sign_positive() {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if number.to_bits() == 0.0f64.to_bits() || is_neg_zero(number) {
        return "0".to_owned();
    }
    let mut buffer = ryu::Buffer::new();
    javascript_number_spelling(buffer.format_finite(number))
}

/// Turn ryu's shortest spelling into ECMAScript `Number::toString`.
///
/// Ryu prints integers as `123.0` and switches to scientific notation past 16 digits. JavaScript
/// keeps the plain integer form through `1e20` (`n <= 21`) and writes a signed exponent `e+`.
fn javascript_number_spelling(printed: &str) -> String {
    let (negative, body) = match printed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, printed),
    };
    let (mut digits, mut exp10) = split_ryu_decimal(body);
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return "0".to_owned();
    }
    if trimmed.len() != digits.len() {
        digits = trimmed.to_owned();
    }
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
        exp10 += 1;
    }
    let k = i32::try_from(digits.len()).unwrap_or(i32::MAX);
    let n = k + exp10;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        for _ in 0..exp10 {
            out.push('0');
        }
    } else if (1..=21).contains(&n) {
        let split = usize::try_from(n).unwrap_or(0);
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    } else if (-5..=0).contains(&n) {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(&digits);
    } else if k == 1 {
        out.push_str(&digits);
        push_js_exponent(&mut out, n - 1);
    } else {
        out.push(digits.chars().next().unwrap_or('0'));
        out.push('.');
        out.push_str(&digits[1..]);
        push_js_exponent(&mut out, n - 1);
    }
    out
}

fn split_ryu_decimal(body: &str) -> (String, i32) {
    let (mantissa, exponent) = match body.split_once('e') {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().unwrap_or(0)),
        None => (body, 0),
    };
    let Some((whole, fraction)) = mantissa.split_once('.') else {
        return (mantissa.to_owned(), exponent);
    };
    let mut digits = String::with_capacity(whole.len() + fraction.len());
    digits.push_str(whole);
    digits.push_str(fraction);
    let exp10 = exponent - i32::try_from(fraction.len()).unwrap_or(0);
    (digits, exp10)
}

fn push_js_exponent(out: &mut String, exponent: i32) {
    out.push('e');
    if exponent >= 0 {
        out.push('+');
    }
    out.push_str(&exponent.to_string());
}

/// `scalarJson`: exact integer digits for an unsafe integral double, otherwise [`js_number_to_string`].
pub(crate) fn scalar_json_number(number: f64) -> String {
    if number.is_finite() && is_integer(number) && !is_safe_integer(number) {
        format_f64_integer(number)
    } else {
        js_number_to_string(number)
    }
}

pub(crate) fn format_number(number: f64, style: NumberStyle) -> String {
    match style {
        NumberStyle::Scalar => scalar_json_number(number),
        NumberStyle::JavaScript => js_number_to_string(number),
    }
}

/// Exact decimal of an integral f64, including the sign. This is `BigInt(n).toString()`.
pub(crate) fn format_f64_integer(number: f64) -> String {
    if !number.is_finite() || !is_integer(number) || is_neg_zero(number) || number.to_bits() == 0 {
        return "0".to_owned();
    }
    let negative = number.is_sign_negative();
    let bits = number.abs().to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    if exponent == 0 {
        return "0".to_owned();
    }
    let fraction = bits & 0x000f_ffff_ffff_ffff;
    let mantissa = fraction | (1_u64 << 52);
    let shift = exponent - 1023 - 52;
    let mut digits = BigDec::from_u64(mantissa);
    if shift > 0 {
        let Ok(steps) = u32::try_from(shift) else {
            return "0".to_owned();
        };
        digits.mul_pow2(steps);
    } else if shift < 0 {
        let Ok(steps) = u32::try_from(-shift) else {
            return "0".to_owned();
        };
        digits.div_pow2(steps);
    }
    let text = digits.to_decimal();
    if negative { format!("-{text}") } else { text }
}

/// Quoted JSON string. Matches `JSON.stringify` for well-formed Rust strings.
pub(crate) fn json_string_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    push_json_string_contents(&mut out, text);
    out.push('"');
    out
}

/// Exact UTF-8 size of one JSON string, including quotes, or `None` once `max_bytes` is crossed.
pub fn json_string_bytes_up_to(text: &str, max_bytes: i64) -> Option<u64> {
    if max_bytes < 2 {
        return None;
    }
    let mut bytes = 2_i64;
    for ch in text.chars() {
        bytes += json_char_cost(ch);
        if bytes > max_bytes {
            return None;
        }
    }
    u64::try_from(bytes).ok()
}

/// Longest code-point prefix whose quoted JSON form fits in `max_bytes`.
pub fn truncate_json_string_bytes(text: &str, max_bytes: i64) -> String {
    if max_bytes < 2 {
        return String::new();
    }
    let mut bytes = 2_i64;
    let mut end = 0_usize;
    for ch in text.chars() {
        let cost = json_char_cost(ch);
        if bytes + cost > max_bytes {
            break;
        }
        bytes += cost;
        end += ch.len_utf8();
    }
    text[..end].to_owned()
}

fn json_char_cost(ch: char) -> i64 {
    match ch {
        '"' | '\\' | '\u{0008}' | '\u{0009}' | '\u{000a}' | '\u{000c}' | '\u{000d}' => 2,
        control if (control as u32) < 0x20 => 6,
        other => i64::from(u32::try_from(other.len_utf8()).unwrap_or(0)),
    }
}

fn push_json_string_contents(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{0009}' => out.push_str("\\t"),
            '\u{000a}' => out.push_str("\\n"),
            '\u{000c}' => out.push_str("\\f"),
            '\u{000d}' => out.push_str("\\r"),
            control if (control as u32) < 0x20 => {
                out.push_str("\\u00");
                push_hex_byte(out, control as u8);
            }
            other => out.push(other),
        }
    }
}

fn push_hex_byte(out: &mut String, byte: u8) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push(char::from(HEX[usize::from(byte >> 4)]));
    out.push(char::from(HEX[usize::from(byte & 0x0f)]));
}

fn write_json(value: &CodeJsonValue, style: NumberStyle) -> String {
    let mut out = String::new();
    let mut walk = WalkOut {
        buf: Some(&mut out),
        used: 0,
        max: u64::MAX,
    };
    let _ = walk_json(value, style, &mut walk);
    out
}

fn count_json(value: &CodeJsonValue, style: NumberStyle, max_bytes: u64) -> Option<u64> {
    let mut walk = WalkOut {
        buf: None,
        used: 0,
        max: max_bytes,
    };
    if walk_json(value, style, &mut walk) {
        Some(walk.used)
    } else {
        None
    }
}

struct WalkOut<'a> {
    buf: Option<&'a mut String>,
    used: u64,
    max: u64,
}

impl WalkOut<'_> {
    fn push(&mut self, text: &str) -> bool {
        let len = text.len() as u64;
        let next = self.used.saturating_add(len);
        if next > self.max {
            return false;
        }
        self.used = next;
        if let Some(buf) = &mut self.buf {
            buf.push_str(text);
        }
        true
    }

    fn push_string(&mut self, text: &str) -> bool {
        if self.buf.is_some() {
            let literal = json_string_literal(text);
            self.push(&literal)
        } else {
            let remaining = i64::try_from(self.max - self.used).unwrap_or(i64::MAX);
            match json_string_bytes_up_to(text, remaining) {
                Some(size) => {
                    self.used += size;
                    true
                }
                None => false,
            }
        }
    }
}

fn walk_json(value: &CodeJsonValue, style: NumberStyle, out: &mut WalkOut<'_>) -> bool {
    enum Task<'a> {
        Value(&'a CodeJsonValue),
        Literal(&'static str),
        Owned(String),
    }
    let mut tasks = vec![Task::Value(value)];
    while let Some(task) = tasks.pop() {
        let continued = match task {
            Task::Literal(text) => out.push(text),
            Task::Owned(text) => out.push(&text),
            Task::Value(CodeJsonValue::Null) => out.push("null"),
            Task::Value(CodeJsonValue::Bool(true)) => out.push("true"),
            Task::Value(CodeJsonValue::Bool(false)) => out.push("false"),
            Task::Value(CodeJsonValue::Number(number)) => {
                let rendered = format_number(*number, style);
                out.push(&rendered)
            }
            Task::Value(CodeJsonValue::String(text)) => out.push_string(text),
            Task::Value(CodeJsonValue::Array(items)) => {
                if out.push("[") {
                    tasks.push(Task::Literal("]"));
                    for (index, item) in items.iter().enumerate().rev() {
                        if index + 1 != items.len() {
                            tasks.push(Task::Literal(","));
                        }
                        tasks.push(Task::Value(item));
                    }
                    true
                } else {
                    false
                }
            }
            Task::Value(CodeJsonValue::Object(entries)) => {
                if out.push("{") {
                    tasks.push(Task::Literal("}"));
                    for (index, (key, item)) in entries.iter().enumerate().rev() {
                        if index + 1 != entries.len() {
                            tasks.push(Task::Literal(","));
                        }
                        tasks.push(Task::Value(item));
                        let mut rendered = json_string_literal(key);
                        rendered.push(':');
                        tasks.push(Task::Owned(rendered));
                    }
                    true
                } else {
                    false
                }
            }
        };
        if !continued {
            return false;
        }
    }
    true
}

/// `value` is a base-1e9 limb, so it is below `1_000_000_000`.
fn u32_from_bounded(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

struct BigDec {
    /// Little-endian base `1_000_000_000`.
    limbs: Vec<u32>,
}

impl BigDec {
    fn from_u64(mut value: u64) -> Self {
        let mut limbs = Vec::new();
        if value == 0 {
            limbs.push(0);
        }
        while value > 0 {
            limbs.push((value % 1_000_000_000) as u32);
            value /= 1_000_000_000;
        }
        Self { limbs }
    }

    fn mul_pow2(&mut self, mut shift: u32) {
        while shift > 0 {
            let chunk = shift.min(16);
            self.mul_small(1_u32 << chunk);
            shift -= chunk;
        }
    }

    fn mul_small(&mut self, factor: u32) {
        let mut carry = 0_u64;
        for limb in &mut self.limbs {
            let product = u64::from(*limb) * u64::from(factor) + carry;
            *limb = u32_from_bounded(product % 1_000_000_000);
            carry = product / 1_000_000_000;
        }
        while carry > 0 {
            self.limbs.push(u32_from_bounded(carry % 1_000_000_000));
            carry /= 1_000_000_000;
        }
    }

    fn div_pow2(&mut self, shift: u32) {
        for _ in 0..shift {
            let mut remainder = 0_u64;
            for limb in self.limbs.iter_mut().rev() {
                let current = remainder * 1_000_000_000 + u64::from(*limb);
                *limb = u32_from_bounded(current / 2);
                remainder = current % 2;
            }
            debug_assert_eq!(remainder, 0, "integral f64 shifted into a fraction");
            while self.limbs.last() == Some(&0) && self.limbs.len() > 1 {
                self.limbs.pop();
            }
        }
    }

    fn to_decimal(&self) -> String {
        if self.limbs.is_empty() {
            return "0".to_owned();
        }
        let mut out = String::new();
        let mut limbs = self.limbs.iter().rev();
        if let Some(first) = limbs.next() {
            out.push_str(&first.to_string());
        }
        for limb in limbs {
            let _ = write!(out, "{limb:09}");
        }
        out
    }
}

struct Parser<'a> {
    input: &'a str,
    index: usize,
}

impl<'a> Parser<'a> {
    fn error(&self, message: impl Into<String>) -> JsonParseError {
        JsonParseError {
            message: message.into(),
            index: self.index,
        }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.index..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.index += ch.len_utf8();
        Some(ch)
    }

    fn skip_ws(&mut self) {
        while let Some(ch) = self.peek() {
            if matches!(ch, ' ' | '\t' | '\n' | '\r') {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self) -> Result<CodeJsonValue, JsonParseError> {
        self.skip_ws();
        match self.peek() {
            Some('n') => self.consume_literal("null", CodeJsonValue::Null),
            Some('t') => self.consume_literal("true", CodeJsonValue::Bool(true)),
            Some('f') => self.consume_literal("false", CodeJsonValue::Bool(false)),
            Some('"') => Ok(CodeJsonValue::String(self.parse_string()?)),
            Some('[') => self.parse_array(),
            Some('{') => self.parse_object(),
            Some('-' | '0'..='9') => self.parse_number(),
            Some(_) => Err(self.error("JSON value expected")),
            None => Err(self.error("unexpected end of JSON")),
        }
    }

    fn consume_literal(
        &mut self,
        literal: &str,
        value: CodeJsonValue,
    ) -> Result<CodeJsonValue, JsonParseError> {
        if self.rest().starts_with(literal) {
            self.index += literal.len();
            Ok(value)
        } else {
            Err(self.error(format!("expected {literal}")))
        }
    }

    fn parse_array(&mut self) -> Result<CodeJsonValue, JsonParseError> {
        self.bump();
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(']') {
            self.bump();
            return Ok(CodeJsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.bump() {
                Some(',') => {}
                Some(']') => return Ok(CodeJsonValue::Array(items)),
                _ => return Err(self.error("expected ',' or ']'")),
            }
        }
    }

    fn parse_object(&mut self) -> Result<CodeJsonValue, JsonParseError> {
        self.bump();
        self.skip_ws();
        let mut entries = Vec::new();
        if self.peek() == Some('}') {
            self.bump();
            return Ok(CodeJsonValue::Object(entries));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some('"') {
                return Err(self.error("object key must be a string"));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bump() != Some(':') {
                return Err(self.error("expected ':' after object key"));
            }
            let value = self.parse_value()?;
            if let Some((_, slot)) = entries.iter_mut().find(|(name, _)| name == &key) {
                *slot = value;
            } else {
                entries.push((key, value));
            }
            self.skip_ws();
            match self.bump() {
                Some(',') => {}
                Some('}') => return Ok(CodeJsonValue::Object(entries)),
                _ => return Err(self.error("expected ',' or '}'")),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, JsonParseError> {
        self.bump();
        let mut out = String::new();
        loop {
            match self.bump() {
                Some('"') => return Ok(out),
                Some('\\') => out.push(self.parse_escape()?),
                Some(ch) if (ch as u32) < 0x20 => {
                    return Err(self.error("unescaped control character in string"));
                }
                Some(ch) => out.push(ch),
                None => return Err(self.error("unterminated string")),
            }
        }
    }

    fn parse_escape(&mut self) -> Result<char, JsonParseError> {
        match self.bump() {
            Some('"') => Ok('"'),
            Some('\\') => Ok('\\'),
            Some('/') => Ok('/'),
            Some('b') => Ok('\u{0008}'),
            Some('f') => Ok('\u{000c}'),
            Some('n') => Ok('\n'),
            Some('r') => Ok('\r'),
            Some('t') => Ok('\t'),
            Some('u') => self.parse_unicode_escape(),
            _ => Err(self.error("invalid string escape")),
        }
    }

    fn parse_unicode_escape(&mut self) -> Result<char, JsonParseError> {
        let unit = self.read_hex4()?;
        if (0xD800..=0xDBFF).contains(&unit) {
            let mark = self.index;
            if self.rest().starts_with("\\u") {
                self.index += 2;
                let low = self.read_hex4()?;
                if (0xDC00..=0xDFFF).contains(&low) {
                    let scalar = 0x10000 + (((unit - 0xD800) << 10) | (low - 0xDC00));
                    return char::from_u32(scalar)
                        .ok_or_else(|| self.error("invalid surrogate pair"));
                }
            }
            self.index = mark;
            return Err(self.error("lone UTF-16 surrogate cannot be represented in a Rust string"));
        }
        if (0xDC00..=0xDFFF).contains(&unit) {
            return Err(self.error("lone UTF-16 surrogate cannot be represented in a Rust string"));
        }
        char::from_u32(unit).ok_or_else(|| self.error("invalid unicode escape"))
    }

    fn read_hex4(&mut self) -> Result<u32, JsonParseError> {
        let start = self.index;
        if self.rest().len() < 4 {
            return Err(self.error("short unicode escape"));
        }
        let hex = &self.rest()[..4];
        self.index += 4;
        u32::from_str_radix(hex, 16).map_err(|_| JsonParseError {
            message: "invalid unicode escape".to_owned(),
            index: start,
        })
    }

    fn parse_number(&mut self) -> Result<CodeJsonValue, JsonParseError> {
        let start = self.index;
        if self.peek() == Some('-') {
            self.bump();
        }
        match self.bump() {
            Some('0') => {}
            Some('1'..='9') => {
                while matches!(self.peek(), Some('0'..='9')) {
                    self.bump();
                }
            }
            _ => return Err(self.error("invalid number")),
        }
        if self.peek() == Some('.') {
            self.bump();
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(self.error("digit required after decimal point"));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.bump();
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.bump();
            if matches!(self.peek(), Some('+' | '-')) {
                self.bump();
            }
            if !matches!(self.peek(), Some('0'..='9')) {
                return Err(self.error("digit required in exponent"));
            }
            while matches!(self.peek(), Some('0'..='9')) {
                self.bump();
            }
        }
        let literal = &self.input[start..self.index];
        let parsed: f64 = literal.parse().map_err(|_| JsonParseError {
            message: format!("number `{literal}` is not a floating-point value"),
            index: start,
        })?;
        let number = if parsed == 0.0 && literal.starts_with('-') {
            -0.0
        } else if parsed == 0.0 {
            0.0
        } else {
            parsed
        };
        Ok(CodeJsonValue::Number(number))
    }
}

/// Whether a raw JSON line contains an integer token that does not round-trip through f64.
///
/// Mirrors `hasUnsafeIntegerToken`: string literals are skipped, and only plain integer tokens
/// (no fraction, no exponent) are tested. A token whose f64 parse is infinite, or whose exact
/// decimal disagrees with `BigInt(Number(token))`, is unsafe. `2**53` is beyond the safe range
/// but exact, so it is not unsafe.
pub fn has_unsafe_integer_token(line: &str) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let mut index = 0_usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '"' {
            index += 1;
            while index < chars.len() {
                if chars[index] == '\\' {
                    index += 2;
                } else if chars[index] == '"' {
                    break;
                } else {
                    index += 1;
                }
            }
            index += 1;
            continue;
        }
        if ch == '-' || ch.is_ascii_digit() {
            let start = index;
            index += 1;
            while index < chars.len() {
                let next = chars[index];
                if next.is_ascii_digit()
                    || next == '.'
                    || next == 'e'
                    || next == 'E'
                    || next == '+'
                    || next == '-'
                {
                    index += 1;
                } else {
                    break;
                }
            }
            let token: String = chars[start..index].iter().collect();
            if is_plain_integer_token(&token) && integer_token_is_unsafe(&token) {
                return true;
            }
            continue;
        }
        index += 1;
    }
    false
}

fn is_plain_integer_token(token: &str) -> bool {
    let digits = token.strip_prefix('-').unwrap_or(token);
    !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
}

fn integer_token_is_unsafe(token: &str) -> bool {
    let parsed: f64 = match token.parse() {
        Ok(value) => value,
        Err(_) => return true,
    };
    if !parsed.is_finite() {
        return true;
    }
    if is_safe_integer(parsed) {
        return false;
    }
    canonical_integer_token(token) != format_f64_integer(parsed)
}

fn canonical_integer_token(token: &str) -> String {
    let (negative, digits) = token
        .strip_prefix('-')
        .map_or((false, token), |rest| (true, rest));
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    if negative && digits != "0" {
        format!("-{digits}")
    } else {
        digits.to_owned()
    }
}
