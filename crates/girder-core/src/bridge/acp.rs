//! Automation-only Agent Client Protocol methods.
//!
//! The session table is real: create, list, resume, close, and cancel update it. A prompt is admitted
//! with the upstream content rules first. This deployment has no ACP agent runner, so an admitted
//! prompt still refuses instead of inventing a model turn.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

use super::jsonrpc::Fault;

/// The one protocol version this bridge speaks.
pub const PROTOCOL_VERSION: u64 = 1;

const PAGE_SIZE: usize = 100;

struct Record {
    id: String,
    cwd: String,
    created_at: u64,
    active: bool,
}

/// In-process ACP session table.
pub struct Server {
    records: Mutex<BTreeMap<String, Record>>,
    /// How many known sessions have received `session/cancel`. There is no running turn to stop.
    cancelled: AtomicU64,
    clock: AtomicU64,
    page_size: usize,
}

impl Server {
    /// An empty, open bridge.
    #[must_use]
    pub fn new() -> Self {
        Self::with_page_size(PAGE_SIZE)
    }

    fn with_page_size(page_size: usize) -> Self {
        Self {
            records: Mutex::new(BTreeMap::new()),
            cancelled: AtomicU64::new(0),
            clock: AtomicU64::new(1),
            page_size: page_size.max(1),
        }
    }

    /// Dispatches one ACP method.
    ///
    /// # Errors
    ///
    /// Invalid parameters are `-32602`. A missing agent runner is `-32603`.
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        match method {
            "initialize" => Ok(self.initialize()),
            "authenticate" => Ok(json!({})),
            "session/new" => self.new_session(params),
            "session/list" => self.list_sessions(params),
            "session/resume" => self.resume_session(params),
            "session/close" => self.close_session(params),
            "session/set_config_option" | "session/setConfigOption" => self.set_config(params),
            "session/prompt" => self.prompt(params),
            "session/cancel" => {
                self.cancel(params);
                Ok(json!({}))
            }
            _ => Err(Fault::internal(format!("unknown ACP method: {method}"))),
        }
    }

    fn initialize(&self) -> Value {
        json!({
            "protocolVersion": PROTOCOL_VERSION,
            "agentInfo": { "name": "deepseek-harness-acp", "version": "0.0.1" },
            "agentCapabilities": {
                "mcpCapabilities": { "http": false },
                "promptCapabilities": { "image": false, "audio": false, "embeddedContext": false },
                "sessionCapabilities": { "close": {}, "list": {}, "resume": {} }
            },
            "authMethods": []
        })
    }

    fn new_session(&self, params: &Value) -> Result<Value, Fault> {
        let cwd = workspace_cwd(params)?;
        reject_mcp(params)?;
        let id = uuid_v4()?;
        let created_at = self.clock.fetch_add(1, Ordering::Relaxed);
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                id.clone(),
                Record {
                    id: id.clone(),
                    cwd,
                    created_at,
                    active: true,
                },
            );
        Ok(json!({ "sessionId": id, "configOptions": [] }))
    }

    fn list_sessions(&self, params: &Value) -> Result<Value, Fault> {
        let filter = match params.get("cwd") {
            None | Some(Value::Null) => None,
            Some(value) => Some(absolute_cwd(value.as_str())?),
        };
        let cursor = decode_cursor(params.get("cursor"))?;
        let mut entries: Vec<_> = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|record| !record.active)
            .filter(|record| filter.as_ref().is_none_or(|cwd| record.cwd == *cwd))
            .map(|record| (record.created_at, record.id.clone(), record.cwd.clone()))
            .collect();
        entries.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
        let remaining: Vec<_> = entries
            .into_iter()
            .filter(|entry| {
                cursor
                    .as_ref()
                    .is_none_or(|cursor| after_cursor(entry, cursor))
            })
            .collect();
        let page: Vec<_> = remaining.iter().take(self.page_size).cloned().collect();
        let mut body = json!({
            "sessions": page.iter().map(|(_, id, cwd)| json!({
                "sessionId": id,
                "cwd": cwd
            })).collect::<Vec<_>>()
        });
        if remaining.len() > page.len()
            && let Some((created, id, _)) = page.last()
        {
            body["nextCursor"] = json!(encode_cursor(*created, id));
        }
        Ok(body)
    }

    fn resume_session(&self, params: &Value) -> Result<Value, Fault> {
        let cwd = workspace_cwd(params)?;
        reject_mcp(params)?;
        let id = required_id(params, "sessionId")?;
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(&id) else {
            return Err(Fault::invalid(format!("session is not resumable: {id}")));
        };
        if record.active {
            return Err(Fault::invalid(format!("session is already active: {id}")));
        }
        if record.cwd != cwd {
            return Err(Fault::invalid(format!("session cwd does not match: {cwd}")));
        }
        record.active = true;
        Ok(json!({ "configOptions": [] }))
    }

    fn close_session(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get_mut(&id) else {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        };
        if !record.active {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        }
        record.active = false;
        Ok(json!({}))
    }

    fn set_config(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match records.get(&id) {
            Some(record) if record.active => Err(Fault::invalid(
                "ACP config options are not available in this deployment",
            )),
            _ => Err(Fault::invalid(format!("unknown session: {id}"))),
        }
    }

    fn prompt(&self, params: &Value) -> Result<Value, Fault> {
        let id = required_id(params, "sessionId")?;
        let records = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = records.get(&id) else {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        };
        if !record.active {
            return Err(Fault::invalid(format!("unknown session: {id}")));
        }
        // Admission is the whole check. The text is what a runner would queue; dropping it here is
        // the refusal, not a turn that ended.
        let _admitted = admit_prompt(params.get("prompt").unwrap_or(&Value::Null))?;
        let _acks = self.cancelled.load(Ordering::Relaxed);
        Err(Fault::internal(
            "ACP prompt needs an agent runner; this deployment does not run a model turn",
        ))
    }

    fn cancel(&self, params: &Value) {
        let Some(id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        let known = self
            .records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(id);
        if known {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

fn workspace_cwd(params: &Value) -> Result<String, Fault> {
    let cwd = absolute_cwd(params.get("cwd").and_then(Value::as_str))?;
    match params.get("additionalDirectories") {
        None | Some(Value::Null) => Ok(cwd),
        Some(Value::Array(entries)) if entries.is_empty() => Ok(cwd),
        Some(Value::Array(_)) => Err(Fault::invalid("additionalDirectories is not supported")),
        Some(_) => Err(Fault::invalid("additionalDirectories is not supported")),
    }
}

/// Admit one ACP prompt into the single text block a runner would queue.
///
/// Upstream `admitAcpPrompt` for the baseline this bridge can actually check: adjacent text is
/// concatenated, a resource link becomes the bracketed reference, and audio, embedded resources,
/// images, and unknown blocks are invalid parameters. Images stay refused because `initialize`
/// advertises `promptCapabilities.image: false` and no attachment store is mounted. An admitted
/// body that is only whitespace is `empty prompt`.
fn admit_prompt(prompt: &Value) -> Result<String, Fault> {
    let Some(blocks) = prompt.as_array() else {
        return Err(Fault::invalid("prompt must be an array"));
    };
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {}
            Some("resource_link")
                if block.get("name").is_some_and(Value::is_string)
                    && block.get("uri").is_some_and(Value::is_string) => {}
            Some("image") => {
                return Err(Fault::invalid(
                    "inline image prompts were not advertised by this connection",
                ));
            }
            Some("audio") => {
                return Err(Fault::invalid("audio prompt content is not supported"));
            }
            Some("resource") => {
                return Err(Fault::invalid(
                    "embedded resource prompt content is not supported",
                ));
            }
            _ => return Err(Fault::invalid("unsupported ACP prompt content")),
        }
    }
    let mut pending = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => pending.push_str(block["text"].as_str().unwrap_or("")),
            Some("resource_link") => {
                let name = serde_json::to_string(block["name"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                let uri = serde_json::to_string(block["uri"].as_str().unwrap_or(""))
                    .unwrap_or_else(|_| "\"\"".to_owned());
                pending.push_str(&format!("\n[resource_link name={name} uri={uri}]\n"));
            }
            _ => {}
        }
    }
    if pending.trim().is_empty() {
        return Err(Fault::invalid("empty prompt"));
    }
    Ok(pending)
}

fn reject_mcp(params: &Value) -> Result<(), Fault> {
    match params.get("mcpServers") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(entries)) if entries.is_empty() => Ok(()),
        Some(_) => Err(Fault::invalid(
            "MCP servers are not served by this ACP bridge",
        )),
    }
}

fn absolute_cwd(value: Option<&str>) -> Result<String, Fault> {
    let raw = value.unwrap_or("");
    let path = Path::new(raw);
    if raw.is_empty() || !path.is_absolute() {
        return Err(Fault::invalid(format!(
            "cwd must be an absolute path: {raw}"
        )));
    }
    Ok(raw.to_owned())
}

fn required_id(params: &Value, name: &str) -> Result<String, Fault> {
    match params.get(name).and_then(Value::as_str) {
        Some(id)
            if !id.is_empty()
                && id.len() <= 128
                && id.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) =>
        {
            Ok(id.to_owned())
        }
        _ => Err(Fault::invalid(format!("{name} must be a non-empty string"))),
    }
}

fn decode_cursor(value: Option<&Value>) -> Result<Option<(u64, String)>, Fault> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(text) = value.as_str() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if text.is_empty()
        || !text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(bytes) = b64url_decode(text) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let Ok(decoded) = serde_json::from_slice::<Value>(&bytes) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let Some(pair) = decoded.as_array() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if pair.len() != 2 {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(created) = pair[0].as_u64() else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    if created > 9_007_199_254_740_991 {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    let Some(id) = pair[1].as_str().filter(|id| !id.is_empty()) else {
        return Err(Fault::invalid("session/list cursor is invalid"));
    };
    let canonical = encode_cursor(created, id);
    if canonical != text {
        return Err(Fault::invalid("session/list cursor is invalid"));
    }
    Ok(Some((created, id.to_owned())))
}

fn encode_cursor(created: u64, id: &str) -> String {
    let payload = serde_json::to_vec(&json!([created, id])).unwrap_or_default();
    b64url_encode(&payload)
}

fn after_cursor(entry: &(u64, String, String), cursor: &(u64, String)) -> bool {
    entry.0 < cursor.0 || (entry.0 == cursor.0 && entry.1.as_str() > cursor.1.as_str())
}

fn b64url_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let packed = ((bytes[index] as u32) << 16)
            | ((bytes[index + 1] as u32) << 8)
            | (bytes[index + 2] as u32);
        out.push(TABLE[((packed >> 18) & 63) as usize] as char);
        out.push(TABLE[((packed >> 12) & 63) as usize] as char);
        out.push(TABLE[((packed >> 6) & 63) as usize] as char);
        out.push(TABLE[(packed & 63) as usize] as char);
        index += 3;
    }
    if index < bytes.len() {
        let first = bytes[index] as u32;
        let second = if index + 1 < bytes.len() {
            bytes[index + 1] as u32
        } else {
            0
        };
        let packed = (first << 16) | (second << 8);
        out.push(TABLE[((packed >> 18) & 63) as usize] as char);
        out.push(TABLE[((packed >> 12) & 63) as usize] as char);
        if index + 1 < bytes.len() {
            out.push(TABLE[((packed >> 6) & 63) as usize] as char);
        }
    }
    out
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() % 4 == 1 {
        return None;
    }
    let mut values = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        values.push(value);
    }
    let mut out = Vec::new();
    let mut index = 0;
    while index + 4 <= values.len() {
        let packed = ((values[index] as u32) << 18)
            | ((values[index + 1] as u32) << 12)
            | ((values[index + 2] as u32) << 6)
            | (values[index + 3] as u32);
        out.push((packed >> 16) as u8);
        out.push((packed >> 8) as u8);
        out.push(packed as u8);
        index += 4;
    }
    let rest = values.len() - index;
    if rest == 2 {
        let packed = ((values[index] as u32) << 18) | ((values[index + 1] as u32) << 12);
        out.push((packed >> 16) as u8);
    } else if rest == 3 {
        let packed = ((values[index] as u32) << 18)
            | ((values[index + 1] as u32) << 12)
            | ((values[index + 2] as u32) << 6);
        out.push((packed >> 16) as u8);
        out.push((packed >> 8) as u8);
    }
    Some(out)
}

fn uuid_v4() -> Result<String, Fault> {
    let mut bytes = [0_u8; 16];
    let mut file = std::fs::File::open("/dev/urandom").map_err(|_| Fault::internal("protocol"))?;
    file.read_exact(&mut bytes)
        .map_err(|_| Fault::internal("protocol"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_advertises_only_the_session_controls_this_build_runs() {
        let server = Server::new();
        let response = server.handle("initialize", &json!({})).expect("init");
        assert_eq!(response["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(response["agentInfo"]["name"], "deepseek-harness-acp");
        assert_eq!(
            response["agentCapabilities"]["mcpCapabilities"]["http"],
            false
        );
        assert_eq!(
            response["agentCapabilities"]["promptCapabilities"]["image"],
            false
        );
        assert!(response["authMethods"].as_array().unwrap().is_empty());
    }

    #[test]
    fn sessions_can_be_created_listed_closed_and_resumed() {
        let server = Server::new();
        let created = server
            .handle("session/new", &json!({ "cwd": "/tmp" }))
            .expect("new");
        let id = created["sessionId"].as_str().expect("id").to_owned();
        assert!(created["configOptions"].as_array().unwrap().is_empty());
        assert!(
            server
                .handle("session/new", &json!({ "cwd": "relative" }))
                .is_err()
        );
        server
            .handle("session/close", &json!({ "sessionId": id }))
            .expect("close");
        let listed = server.handle("session/list", &json!({})).expect("list");
        assert_eq!(listed["sessions"][0]["sessionId"], id);
        let resumed = server
            .handle("session/resume", &json!({ "sessionId": id, "cwd": "/tmp" }))
            .expect("resume");
        assert!(resumed["configOptions"].as_array().unwrap().is_empty());
        let prompt = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": "hello" }] }),
            )
            .expect_err("prompt");
        assert!(prompt.message.contains("agent runner"));
        assert_eq!(prompt.code, -32603);
        let audio = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "audio", "data": "AQ==" }] }),
            )
            .expect_err("audio");
        assert_eq!(audio.code, -32602);
        assert!(audio.message.contains("audio prompt"));
        let empty = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": id, "prompt": [{ "type": "text", "text": " \n " }] }),
            )
            .expect_err("empty");
        assert_eq!(empty.code, -32602);
        assert_eq!(empty.message, "empty prompt");
        server
            .handle("session/cancel", &json!({ "sessionId": id }))
            .expect("cancel");
        assert_eq!(server.cancelled.load(Ordering::Relaxed), 1);
        let hidden = server
            .handle("session/list", &json!({}))
            .expect("active hidden");
        assert!(hidden["sessions"].as_array().expect("sessions").is_empty());
        assert!(
            server
                .handle(
                    "session/new",
                    &json!({ "cwd": "/tmp", "mcpServers": [{ "type": "http" }] }),
                )
                .is_err()
        );
        assert!(
            server
                .handle("session/list", &json!({ "cursor": "not a cursor" }))
                .is_err()
        );
    }

    #[test]
    fn admits_text_and_resource_links_before_refusing_to_run_a_turn() {
        let admitted = admit_prompt(&json!([
            { "type": "text", "text": "before" },
            { "type": "resource_link", "name": "Guide", "uri": "https://example.test/guide" },
            { "type": "text", "text": "after" }
        ]))
        .expect("admit");
        assert_eq!(
            admitted,
            "before\n[resource_link name=\"Guide\" uri=\"https://example.test/guide\"]\nafter"
        );
        let quoted = admit_prompt(&json!([
            { "type": "resource_link", "name": "a\"b", "uri": "file:///tmp/a b" }
        ]))
        .expect("quoted");
        assert_eq!(
            quoted,
            "\n[resource_link name=\"a\\\"b\" uri=\"file:///tmp/a b\"]\n"
        );
        for (prompt, message) in [
            (
                json!([{ "type": "image", "data": "AQ==", "mimeType": "image/png" }]),
                "not advertised",
            ),
            (
                json!([{ "type": "resource", "resource": { "text": "a" } }]),
                "embedded resource",
            ),
            (
                json!([{ "type": "thought", "text": "hidden" }]),
                "unsupported",
            ),
            (json!("hello"), "prompt must be an array"),
        ] {
            let error = admit_prompt(&prompt).expect_err("rejected");
            assert_eq!(error.code, -32602);
            assert!(
                error.message.contains(message),
                "{} does not contain {message}",
                error.message
            );
        }
    }

    #[test]
    fn a_closed_session_page_uses_an_opaque_cursor() {
        let server = Server::with_page_size(1);
        let mut ids = Vec::new();
        for _ in 0..2 {
            let created = server
                .handle("session/new", &json!({ "cwd": "/tmp", "mcpServers": [] }))
                .expect("new");
            let id = created["sessionId"].as_str().expect("id").to_owned();
            server
                .handle("session/close", &json!({ "sessionId": id }))
                .expect("close");
            ids.push(id);
        }
        let first = server.handle("session/list", &json!({})).expect("first");
        assert_eq!(first["sessions"].as_array().expect("page").len(), 1);
        assert!(first["sessions"][0].get("createdAt").is_none());
        let cursor = first["nextCursor"].as_str().expect("cursor").to_owned();
        let second = server
            .handle("session/list", &json!({ "cursor": cursor }))
            .expect("second");
        assert!(second.get("nextCursor").is_none());
        let seen = [
            first["sessions"][0]["sessionId"].as_str().expect("id"),
            second["sessions"][0]["sessionId"].as_str().expect("id"),
        ];
        assert!(ids.iter().any(|id| id == seen[0]));
        assert!(ids.iter().any(|id| id == seen[1]));
        assert_ne!(seen[0], seen[1]);
    }
}
