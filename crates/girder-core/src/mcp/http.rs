//! Streamable HTTP transport for an MCP server.
//!
//! A request is one JSON-RPC document posted to the server URL. A JSON body is the reply. A
//! `text/event-stream` body contributes the JSON object carried by its `data:` lines. The
//! `Mcp-Session-Id` header, when the server sends one, is returned on later requests.
//!
//! The transport speaks the same initialize, `tools/list`, and `tools/call` sequence as the stdio
//! subprocess. It does not invent a result when the peer answers with an error or with a body that
//! is not a JSON-RPC reply.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::BoxFut;
use crate::mcp::{CallResult, Catalogue, McpError, Transport};

/// An MCP server reached by HTTP POST.
pub struct Http {
    name: String,
    url: String,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
    session: Arc<Mutex<Option<String>>>,
    next_id: Arc<AtomicU64>,
}

impl Http {
    /// Describes a server without connecting to it.
    ///
    /// # Errors
    ///
    /// Returns [`McpError::Transport`] when the URL is not `http` or `https`, or when a header
    /// name or value cannot be sent as an HTTP header.
    pub fn new(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
    ) -> Result<Self, McpError> {
        Self::with_timeout(name, url, headers, None)
    }

    /// Same as [`Http::new`] with a limit on each request.
    ///
    /// A connector restart uses this so a URL that never answers does not hold the account
    /// operation open. `None` leaves the client without a timeout.
    ///
    /// # Errors
    ///
    /// Same conditions as [`Http::new`].
    pub fn with_timeout(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
        timeout: Option<std::time::Duration>,
    ) -> Result<Self, McpError> {
        let name = name.into();
        let url = url.into();
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return Err(McpError::Transport {
                name,
                reason: "the MCP HTTP URL must use http or https".to_owned(),
            });
        }
        for (header, value) in &headers {
            if header.is_empty()
                || header
                    .bytes()
                    .any(|byte| byte.is_ascii_whitespace() || byte == b':' || !byte.is_ascii())
                || value.bytes().any(|byte| byte == b'\r' || byte == b'\n')
            {
                return Err(McpError::Transport {
                    name,
                    reason: format!("the HTTP header `{header}` is not usable"),
                });
            }
        }
        let mut builder =
            reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(3));
        if let Some(timeout) = timeout {
            builder = builder.timeout(timeout);
        }
        let client = builder.build().map_err(|error| McpError::Transport {
            name: name.clone(),
            reason: format!("the HTTP client could not be built: {error}"),
        })?;
        Ok(Self {
            name,
            url,
            headers,
            client,
            session: Arc::new(Mutex::new(None)),
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    /// The endpoint this transport posts to.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    async fn post(&self, body: Value) -> Result<Value, McpError> {
        let mut request = self
            .client
            .post(&self.url)
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json");
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        if let Some(session) = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            request = request.header("mcp-session-id", session);
        }
        let response = request
            .json(&body)
            .send()
            .await
            .map_err(|error| McpError::Transport {
                name: self.name.clone(),
                reason: format!("the HTTP request failed: {error}"),
            })?;
        if let Some(session) = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
        {
            *self
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session.to_owned());
        }
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let text = response.text().await.map_err(|error| McpError::Transport {
            name: self.name.clone(),
            reason: format!("the HTTP body could not be read: {error}"),
        })?;
        if status.as_u16() == 202 || text.trim().is_empty() {
            return Ok(Value::Null);
        }
        if !status.is_success() {
            return Err(McpError::Transport {
                name: self.name.clone(),
                reason: format!("the HTTP server returned {status}: {text}"),
            });
        }
        parse_http_body(&text, &content_type).map_err(|reason| McpError::Transport {
            name: self.name.clone(),
            reason,
        })
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let reply = self
            .post(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await?;
        match crate::mcp::client::parse_response(&reply) {
            Ok(crate::mcp::client::McpResponse::Success { result, .. }) => Ok(result),
            Ok(crate::mcp::client::McpResponse::Failure { error, .. }) => {
                Err(McpError::ToolFailed {
                    name: method.to_owned(),
                    message: error.message,
                })
            }
            Err(error) => Err(McpError::Transport {
                name: self.name.clone(),
                reason: format!("the reply to `{method}` could not be read: {error}"),
            }),
        }
    }
}

/// Reads one JSON-RPC reply from an HTTP body.
///
/// A stream body may carry several events. The last event that is a JSON object is the reply,
/// because a server may emit a progress event before the result.
pub fn parse_http_body(body: &str, content_type: &str) -> Result<Value, String> {
    let streamed = content_type.contains("text/event-stream")
        || body.lines().any(|line| line.starts_with("data:"));
    if !streamed {
        return serde_json::from_str(body)
            .map_err(|error| format!("the HTTP body is not JSON: {error}"));
    }
    let mut last = None;
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let parsed = serde_json::from_str::<Value>(data)
            .map_err(|error| format!("an event-stream data line is not JSON: {error}"))?;
        if parsed.is_object() {
            last = Some(parsed);
        }
    }
    last.ok_or_else(|| "the event stream did not contain a JSON-RPC reply".to_owned())
}

fn catalogue_from_list(result: &Value, name: &str) -> Result<Catalogue, McpError> {
    let listed = crate::mcp::client::parse_tools(result).map_err(|error| McpError::Transport {
        name: name.to_owned(),
        reason: format!("tools/list could not be read: {error}"),
    })?;
    let tools = listed
        .into_iter()
        .map(|tool| {
            (
                tool.name.clone(),
                crate::mcp::Tool {
                    name: tool.name,
                    description: tool.description,
                    input_schema: tool.input_schema,
                },
            )
        })
        .collect();
    Ok(Catalogue {
        tools,
        resources: Vec::new(),
    })
}

impl Transport for Http {
    fn start(&self) -> BoxFut<Result<Catalogue, McpError>> {
        let transport = self_clone(self);
        Box::pin(async move {
            let id = transport.next_id.fetch_add(1, Ordering::Relaxed);
            let reply = transport
                .post(crate::mcp::client::initialize_request(id))
                .await?;
            if reply.get("result").is_none() {
                return Err(McpError::Transport {
                    name: transport.name.clone(),
                    reason: format!("initialize answered without a result: {reply}"),
                });
            }
            let _ = transport
                .post(serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/initialized"
                }))
                .await;
            let listed = transport.rpc("tools/list", serde_json::json!({})).await?;
            catalogue_from_list(&listed, &transport.name)
        })
    }

    fn call(&self, tool: &str, arguments: Value) -> BoxFut<Result<CallResult, McpError>> {
        let transport = self_clone(self);
        let tool = tool.to_owned();
        Box::pin(async move {
            let result = transport
                .rpc(
                    "tools/call",
                    serde_json::json!({ "name": tool, "arguments": arguments }),
                )
                .await?;
            if result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Err(McpError::ToolFailed {
                    name: tool,
                    message: result.get("content").map_or_else(
                        || "the server reported an error".to_owned(),
                        ToString::to_string,
                    ),
                });
            }
            Ok(CallResult {
                content: result
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                is_error: false,
            })
        })
    }

    fn request(&self, method: &str, params: Value) -> BoxFut<Result<Value, McpError>> {
        let transport = self_clone(self);
        let method = method.to_owned();
        Box::pin(async move { transport.rpc(&method, params).await })
    }

    fn stop(&self) -> BoxFut<Result<(), McpError>> {
        let client = self.client.clone();
        let url = self.url.clone();
        let session = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let slot = Arc::clone(&self.session);
        Box::pin(async move {
            if let Some(session) = session {
                let _ = client
                    .delete(&url)
                    .header("mcp-session-id", session)
                    .send()
                    .await;
            }
            *slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            Ok(())
        })
    }
}

fn self_clone(source: &Http) -> Http {
    Http {
        name: source.name.clone(),
        url: source.url.clone(),
        headers: source.headers.clone(),
        client: source.client.clone(),
        session: Arc::clone(&source.session),
        next_id: Arc::clone(&source.next_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_stream_reply_keeps_the_last_json_object() {
        let body = "event: message\ndata: {\"progress\":1}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n";
        let parsed = parse_http_body(body, "text/event-stream").expect("parsed");
        assert_eq!(parsed["result"]["ok"], true);
    }

    #[tokio::test]
    async fn a_local_http_server_is_initialized_and_called() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let body = read_http_body(&mut stream);
                let response = if body.contains("notifications/initialized") {
                    "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else if body.contains("tools/list") {
                    reply(
                        200,
                        "application/json",
                        None,
                        r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo","description":"Echo","inputSchema":{"type":"object"}}]}}"#,
                    )
                } else if body.contains("\"method\":\"initialize\"")
                    || body.contains("\"method\": \"initialize\"")
                {
                    reply(
                        200,
                        "application/json",
                        Some("session-1"),
                        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}"#,
                    )
                } else {
                    reply(
                        200,
                        "text/event-stream",
                        None,
                        "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"pong\"}]}}\n",
                    )
                };
                use std::io::Write as _;
                let _ = stream.write_all(response.as_bytes());
            }
        });

        let transport = Http::new("remote", format!("http://{address}/mcp"), BTreeMap::new())
            .expect("transport");
        let catalogue = transport.start().await.expect("start");
        assert!(catalogue.tool("echo").is_some());
        let called = transport
            .call("echo", serde_json::json!({}))
            .await
            .expect("call");
        assert_eq!(called.content[0]["text"], "pong");
    }

    fn reply(status: u16, content_type: &str, session: Option<&str>, body: &str) -> String {
        let session = session
            .map(|value| format!("Mcp-Session-Id: {value}\r\n"))
            .unwrap_or_default();
        format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\n{session}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn read_http_body(stream: &mut std::net::TcpStream) -> String {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    bytes.extend_from_slice(&buffer[..count]);
                    if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                        let header_end = bytes
                            .windows(4)
                            .position(|window| window == b"\r\n\r\n")
                            .unwrap_or(bytes.len());
                        let header = String::from_utf8_lossy(&bytes[..header_end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(str::trim)
                                    .and_then(|value| value.parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        let body_start = header_end + 4;
                        while bytes.len() < body_start + length {
                            match stream.read(&mut buffer) {
                                Ok(0) | Err(_) => break,
                                Ok(count) => bytes.extend_from_slice(&buffer[..count]),
                            }
                        }
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }
}
