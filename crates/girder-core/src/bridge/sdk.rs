//! DeepSeek Harness SDK JSON-RPC methods.
//!
//! `initialize` records the working directory and model route. `session/prompt` and `session/query`
//! enqueue a text prompt and return its id. They do not emit an assistant message. `session/wait`
//! returns when the session has no running turn, which is immediate because this bridge does not
//! start one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Value, json};

use super::jsonrpc::Fault;
use crate::api::remote::canonical_client_time_zone;

struct Session {
    cwd: PathBuf,
    queued: Vec<(String, String)>,
}

/// One SDK runtime.
pub struct Server {
    initialized: AtomicBool,
    shut_down: AtomicBool,
    cwd: Mutex<PathBuf>,
    sessions: Mutex<BTreeMap<String, Session>>,
    messages: AtomicU64,
}

impl Server {
    /// A runtime that still needs `initialize`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            initialized: AtomicBool::new(false),
            shut_down: AtomicBool::new(false),
            cwd: Mutex::new(PathBuf::new()),
            sessions: Mutex::new(BTreeMap::new()),
            messages: AtomicU64::new(1),
        }
    }

    /// Dispatches one SDK method.
    ///
    /// # Errors
    ///
    /// Returns a client-safe message. The SDK transport reports every failure as `-32603`.
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        if self.shut_down.load(Ordering::Relaxed) && method != "shutdown" {
            return Err(Fault::internal("SDK server is shutting down"));
        }
        match method {
            "initialize" => self.initialize(params),
            "session/prompt" => self.prompt(params),
            "session/query" => self.query(params),
            "session/resume" => self.resume(params),
            "session/wait" => self.wait(params),
            "session/working-directory/get" => self.working_directory(params, None),
            "session/working-directory/set" => {
                let path = params.get("path").and_then(Value::as_str).ok_or_else(|| {
                    Fault::internal("working-directory set requires a path string")
                })?;
                self.working_directory(params, Some(path))
            }
            "shutdown" => {
                self.shut_down.store(true, Ordering::Relaxed);
                Ok(json!({}))
            }
            _ => Err(Fault::internal(format!(
                "unknown DeepSeek Harness SDK runtime method: {method}"
            ))),
        }
    }

    fn initialize(&self, params: &Value) -> Result<Value, Fault> {
        if params
            .get("approvalRequests")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(Fault::internal(
                "initialize approvalRequests must be a boolean",
            ));
        }
        if params
            .get("reasoningEffort")
            .is_some_and(|value| value.as_str().is_none_or(str::is_empty))
        {
            return Err(Fault::internal(
                "initialize reasoningEffort must be a non-empty string",
            ));
        }
        if let Some(max_tokens) = params.get("maxTokens")
            && max_tokens.as_u64().is_none_or(|value| value == 0)
        {
            return Err(Fault::internal(
                "initialize maxTokens must be a positive safe integer",
            ));
        }
        let cwd = required_string(params, "cwd")?;
        let cwd = resolve_directory(&cwd)?;
        let _provider = required_string(params, "provider")?;
        let _model = required_string(params, "model")?;
        *self
            .cwd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cwd;
        self.initialized.store(true, Ordering::Relaxed);
        Ok(json!({ "serverInfo": { "name": "deepseek-harness-sdk-runtime", "version": "0.0.1" } }))
    }

    fn prompt(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("timeZone")
            .is_some_and(|value| !value.is_string())
        {
            return Err(Fault::internal("session/prompt timeZone must be a string"));
        }
        admit_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        let session_id = required_string(params, "sessionId")?;
        let text = prompt_text(params.get("contentBlocks"))?;
        let message_id = format!("msg-{}", self.messages.fetch_add(1, Ordering::Relaxed));
        self.enqueue(&session_id, message_id.clone(), text)?;
        Ok(json!({ "messageId": message_id }))
    }

    fn query(&self, params: &Value) -> Result<Value, Fault> {
        if let Some(object) = params.as_object() {
            for key in object.keys() {
                if key != "sessionId" && key != "contentBlocks" && key != "timeZone" {
                    return Err(Fault::internal(
                        "session/query requires a non-empty sessionId and contentBlocks, with an optional timeZone",
                    ));
                }
            }
        }
        if params
            .get("timeZone")
            .is_some_and(|value| !value.is_string())
        {
            return Err(Fault::internal("session/query timeZone must be a string"));
        }
        query_content(params.get("contentBlocks"))?;
        admit_time_zone(params.get("timeZone").and_then(Value::as_str))?;
        let blocks = params
            .get("contentBlocks")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Fault::internal("session/query requires a non-empty contentBlocks array")
            })?;
        if blocks.len() == 1
            && blocks[0].get("type").and_then(Value::as_str) == Some("text")
            && blocks[0]
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| text.trim().starts_with('/'))
        {
            return Err(Fault::internal(
                "native commands are not served by this SDK runtime",
            ));
        }
        let receipt = self.prompt(params)?;
        Ok(json!({ "kind": "prompt", "messageId": receipt["messageId"] }))
    }

    fn resume(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("sessionId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(Fault::internal(
                "session/resume requires a non-empty sessionId string",
            ));
        }
        if let Some(object) = params.as_object()
            && let Some(unknown) = object
                .keys()
                .find(|key| key.as_str() != "sessionId" && key.as_str() != "permissionMode")
        {
            return Err(Fault::internal(format!(
                "unknown session/resume parameter {unknown:?}; expected sessionId and optional permissionMode"
            )));
        }
        let session_id = required_string(params, "sessionId")?;
        if params
            .get("permissionMode")
            .is_some_and(|value| value.as_str().is_none_or(str::is_empty))
        {
            return Err(Fault::internal(
                "session/resume permissionMode must be a non-empty string",
            ));
        }
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sessions.contains_key(&session_id) {
            return Err(Fault::internal(format!(
                "SDK session is already open or opening: {session_id}"
            )));
        }
        Err(Fault::internal(format!(
            "session is not resumable: {session_id}"
        )))
    }

    fn wait(&self, params: &Value) -> Result<Value, Fault> {
        self.ensure_ready()?;
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| Fault::internal("session/wait requires a sessionId string"))?;
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(session) = sessions.get(session_id) else {
            return Err(Fault::internal(format!(
                "unknown SDK session: {session_id}"
            )));
        };
        let _queued = session.queued.len();
        Ok(json!({}))
    }

    fn working_directory(&self, params: &Value, path: Option<&str>) -> Result<Value, Fault> {
        self.ensure_ready()?;
        if params
            .get("sessionId")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(Fault::internal(
                "working-directory requests require a non-empty sessionId",
            ));
        }
        let session_id = required_string(params, "sessionId")?;
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.contains_key(&session_id) {
            let cwd = self
                .cwd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            sessions.insert(
                session_id.clone(),
                Session {
                    cwd,
                    queued: Vec::new(),
                },
            );
        }
        let session = sessions
            .get_mut(&session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        if let Some(path) = path {
            let next = if Path::new(path).is_absolute() {
                PathBuf::from(path)
            } else {
                session.cwd.join(path)
            };
            let next = normalize_path(&next);
            if !next.is_dir() {
                return Err(Fault::internal(format!(
                    "working directory is not a directory: {}",
                    next.display()
                )));
            }
            session.cwd = next;
        }
        Ok(json!({ "cwd": session.cwd.display().to_string() }))
    }

    fn enqueue(&self, session_id: &str, message_id: String, text: String) -> Result<(), Fault> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !sessions.contains_key(session_id) {
            let cwd = self
                .cwd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            sessions.insert(
                session_id.to_owned(),
                Session {
                    cwd,
                    queued: Vec::new(),
                },
            );
        }
        let session = sessions
            .get_mut(session_id)
            .ok_or_else(|| Fault::internal("protocol"))?;
        session.queued.push((message_id, text));
        Ok(())
    }

    fn ensure_ready(&self) -> Result<(), Fault> {
        if self.initialized.load(Ordering::Relaxed) {
            Ok(())
        } else {
            Err(Fault::internal("SDK server is not initialized"))
        }
    }
}

impl Default for Server {
    fn default() -> Self {
        Self::new()
    }
}

fn required_string(params: &Value, name: &str) -> Result<String, Fault> {
    match params.get(name).and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => Err(Fault::internal(format!(
            "{name} must be a non-empty string"
        ))),
    }
}

fn admit_time_zone(value: Option<&str>) -> Result<(), Fault> {
    let Some(value) = value else {
        return Ok(());
    };
    if canonical_client_time_zone(value).is_none() {
        return Err(Fault::internal(format!(
            "timeZone must be UTC or a valid IANA Area/Location name: {value:?}"
        )));
    }
    Ok(())
}

fn resolve_directory(raw: &str) -> Result<PathBuf, Fault> {
    let path = PathBuf::from(raw);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|_| Fault::internal("protocol"))?
            .join(path)
    };
    Ok(normalize_path(&absolute))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn query_content(value: Option<&Value>) -> Result<(), Fault> {
    let Some(blocks) = value.and_then(Value::as_array) else {
        return Err(Fault::internal(
            "session/query requires a non-empty contentBlocks array",
        ));
    };
    if blocks.is_empty() {
        return Err(Fault::internal(
            "session/query requires a non-empty contentBlocks array",
        ));
    }
    let mut saw_content = false;
    for block in blocks {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            return Err(Fault::internal("SDK content blocks require a string type"));
        };
        if kind == "text" {
            let Some(object) = block.as_object() else {
                return Err(Fault::internal(
                    "SDK text blocks require only type and string text",
                ));
            };
            if object.get("text").and_then(Value::as_str).is_none()
                || object.keys().any(|key| key != "type" && key != "text")
            {
                return Err(Fault::internal(
                    "SDK text blocks require only type and string text",
                ));
            }
            if object
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
            {
                saw_content = true;
            }
            continue;
        }
        if kind == "image" && block.get("data").is_some() {
            let mime = block.get("mimeType").and_then(Value::as_str);
            let supported = matches!(
                mime,
                Some("image/png" | "image/jpeg" | "image/webp" | "image/gif")
            );
            let name_ok = block.get("name").is_none_or(|name| name.is_string());
            let keys_ok = block.as_object().is_some_and(|object| {
                object
                    .keys()
                    .all(|key| matches!(key.as_str(), "type" | "data" | "mimeType" | "name"))
            });
            if !block.get("data").is_some_and(Value::is_string)
                || !supported
                || !name_ok
                || !keys_ok
            {
                return Err(Fault::internal(
                    "SDK encoded images require string data, a supported mimeType and an optional string name",
                ));
            }
            saw_content = true;
            continue;
        }
        if kind == "image"
            && block
                .get("attachment")
                .is_none_or(|value| !value.is_object())
        {
            return Err(Fault::internal(
                "SDK image blocks require encoded data or a durable attachment reference",
            ));
        }
        saw_content = true;
    }
    if !saw_content {
        return Err(Fault::internal(
            "session/query requires non-blank text or non-text content",
        ));
    }
    Ok(())
}

fn prompt_text(blocks: Option<&Value>) -> Result<String, Fault> {
    let Some(blocks) = blocks.and_then(Value::as_array) else {
        return Err(Fault::internal("contentBlocks must be an array"));
    };
    if blocks.is_empty() {
        return Err(Fault::internal("contentBlocks must not be empty"));
    }
    let mut text = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                text.push_str(block.get("text").and_then(Value::as_str).unwrap_or(""));
            }
            Some("image") => {
                return Err(Fault::internal(
                    "SDK image prompt requires an attachment store",
                ));
            }
            _ => return Err(Fault::internal("unsupported content block")),
        }
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_then_prompt_returns_a_receipt_without_an_assistant_message() {
        let server = Server::new();
        assert!(server.handle("session/prompt", &json!({})).is_err());
        let ready = server
            .handle(
                "initialize",
                &json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
            )
            .expect("init");
        assert_eq!(ready["serverInfo"]["name"], "deepseek-harness-sdk-runtime");
        let receipt = server
            .handle(
                "session/prompt",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "hello" }] }),
            )
            .expect("prompt");
        assert!(
            receipt["messageId"]
                .as_str()
                .unwrap_or("")
                .starts_with("msg-")
        );
        assert!(!receipt.to_string().contains("assistant"));
        let queued = server
            .sessions
            .lock()
            .expect("sessions")
            .get("s1")
            .expect("session")
            .queued
            .len();
        assert_eq!(queued, 1);
        let query = server
            .handle(
                "session/query",
                &json!({ "sessionId": "s1", "contentBlocks": [{ "type": "text", "text": "/help" }] }),
            )
            .expect_err("command");
        assert!(query.message.contains("native commands"));
        assert_eq!(query.code, -32603);
        let zone = server
            .handle(
                "session/prompt",
                &json!({
                    "sessionId": "s1",
                    "contentBlocks": [{ "type": "text", "text": "zoned" }],
                    "timeZone": "Not/A_Real_Zone"
                }),
            )
            .expect_err("zone");
        assert!(zone.message.contains("Area/Location"));
        let resume = server
            .handle(
                "session/resume",
                &json!({ "sessionId": "missing", "extra": true }),
            )
            .expect_err("resume");
        assert!(resume.message.contains("unknown session/resume parameter"));
        server
            .handle("session/wait", &json!({ "sessionId": "s1" }))
            .expect("idle");
        let cwd = server
            .handle(
                "session/working-directory/get",
                &json!({ "sessionId": "fresh" }),
            )
            .expect("cwd");
        assert_eq!(cwd["cwd"], "/tmp");
        assert!(
            server
                .handle(
                    "session/working-directory/set",
                    &json!({ "sessionId": "fresh", "path": "/no/such/girder-sdk-dir" }),
                )
                .is_err()
        );
        assert!(
            server
                .handle("session/resume", &json!({ "sessionId": "missing" }))
                .is_err()
        );
        server.handle("shutdown", &json!({})).expect("shutdown");
        assert!(
            server
                .handle("session/wait", &json!({ "sessionId": "s1" }))
                .is_err()
        );
    }
}
