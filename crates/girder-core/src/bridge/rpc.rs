//! Remote `acp.*` and `sdk.*`, and the stdio commands that speak the same handlers.
//!
//! Each registration owns its own session table. A test registry and `girder serve` do not share
//! sessions, and neither shares them with `girder acp` or `girder sdk`.

use std::io::BufReader;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};

use super::acp::Server as AcpServer;
use super::jsonrpc::{Fault, serve_lines};
use super::sdk::Server as SdkServer;

const ACP_METHODS: &[(&str, &str)] = &[
    ("initialize", "initialize"),
    ("authenticate", "authenticate"),
    ("newSession", "session/new"),
    ("listSessions", "session/list"),
    ("resumeSession", "session/resume"),
    ("closeSession", "session/close"),
    ("setSessionConfigOption", "session/setConfigOption"),
    ("prompt", "session/prompt"),
    ("cancel", "session/cancel"),
];

const SDK_METHODS: &[(&str, &str)] = &[
    ("initialize", "initialize"),
    ("prompt", "session/prompt"),
    ("query", "session/query"),
    ("resume", "session/resume"),
    ("wait", "session/wait"),
    ("workingDirectoryGet", "session/working-directory/get"),
    ("workingDirectorySet", "session/working-directory/set"),
    ("shutdown", "shutdown"),
];

/// Registers the ACP and SDK methods.
pub fn register_bridge_methods(registry: &mut RemoteRegistry) {
    register_table(registry, "acp", ACP_METHODS, Arc::new(AcpServer::new()));
    register_table(registry, "sdk", SDK_METHODS, Arc::new(SdkServer::new()));
}

/// Serves ACP on stdio. Stdout receives protocol frames only.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_acp_stdio() -> std::io::Result<()> {
    serve_protocol(AcpServer::new())
}

/// Serves ACP on stdio, running each admitted prompt on `provider`.
///
/// Stdout receives protocol frames only. A provider that cannot be built stays on
/// [`serve_acp_stdio`], which refuses the prompt instead of inventing a turn.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_acp_stdio_with_provider(
    provider: Arc<dyn crate::LlmProvider>,
    model: impl Into<String>,
) -> std::io::Result<()> {
    serve_protocol(AcpServer::with_provider(provider, model))
}

/// Serves the SDK runtime on stdio. Stdout receives protocol frames only.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio() -> std::io::Result<()> {
    serve_protocol(SdkServer::new())
}

fn register_table(
    registry: &mut RemoteRegistry,
    namespace: &str,
    methods: &'static [(&str, &str)],
    server: Arc<dyn Protocol>,
) {
    for (wire, protocol) in methods {
        let server = Arc::clone(&server);
        let wire_name = (*wire).to_owned();
        let namespace_name = namespace.to_owned();
        registry.register(namespace, wire, move |call: RemoteCall| {
            let server = Arc::clone(&server);
            let namespace = namespace_name.clone();
            let method = wire_name.clone();
            Box::pin(async move {
                server
                    .dispatch(protocol, &arguments(&call.args))
                    .map_err(|fault| {
                        if fault.code == -32602 {
                            RemoteError::InvalidArguments {
                                namespace,
                                method,
                                message: fault.message,
                            }
                        } else {
                            RemoteError::Failed(fault.message)
                        }
                    })
            })
        });
    }
}

fn serve_protocol(server: impl Protocol) -> std::io::Result<()> {
    let input = BufReader::new(std::io::stdin());
    let output = std::io::stdout();
    serve_lines(input, output, move |method, params| {
        server.dispatch(method, params)
    })
}

fn arguments(args: &Value) -> Value {
    args.get("0")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| {
            if args.is_object() {
                args.clone()
            } else {
                json!({})
            }
        })
}

trait Protocol: Send + Sync {
    fn dispatch(&self, method: &str, params: &Value) -> Result<Value, Fault>;
}

impl Protocol for AcpServer {
    fn dispatch(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        self.handle(method, params)
    }
}

impl Protocol for SdkServer {
    fn dispatch(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        self.handle(method, params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn remote_methods_share_the_stdio_handlers() {
        let mut registry = RemoteRegistry::new();
        register_bridge_methods(&mut registry);
        let created = registry
            .dispatch(
                "acp",
                "newSession",
                RemoteCall {
                    args: json!({ "0": { "cwd": "/tmp" } }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("new");
        let session_id = created["sessionId"].as_str().expect("id").to_owned();
        let prompt = registry
            .dispatch(
                "acp",
                "prompt",
                RemoteCall {
                    args: json!({
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": "hello" }]
                    }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect_err("prompt");
        assert!(prompt.to_string().contains("agent runner"));
        let invalid = registry
            .dispatch(
                "acp",
                "newSession",
                RemoteCall {
                    args: json!({ "cwd": "relative" }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect_err("relative");
        assert_eq!(invalid.code(), "INVALID_ARGUMENTS");

        let ready = registry
            .dispatch(
                "sdk",
                "initialize",
                RemoteCall {
                    args: json!({ "cwd": "/tmp", "provider": "deepseek", "model": "test" }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("sdk");
        assert_eq!(ready["serverInfo"]["name"], "deepseek-harness-sdk-runtime");
        let receipt = registry
            .dispatch(
                "sdk",
                "prompt",
                RemoteCall {
                    args: json!({
                        "sessionId": "s1",
                        "contentBlocks": [{ "type": "text", "text": "hello" }]
                    }),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("receipt");
        assert!(
            receipt["messageId"]
                .as_str()
                .unwrap_or("")
                .starts_with("msg-")
        );
        registry
            .dispatch(
                "sdk",
                "shutdown",
                RemoteCall {
                    args: json!({}),
                    peer: "test".to_owned(),
                },
            )
            .await
            .expect("shutdown");
        assert!(
            registry
                .dispatch(
                    "sdk",
                    "wait",
                    RemoteCall {
                        args: json!({ "sessionId": "s1" }),
                        peer: "test".to_owned(),
                    },
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn stdio_ignores_a_bad_line_and_answers_initialize() {
        let server = AcpServer::new();
        let input = BufReader::new(
            b"not-json\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n"
                .as_slice(),
        );
        let mut output = Vec::new();
        serve_lines(input, &mut output, |method, params| {
            server.handle(method, params)
        })
        .expect("io");
        let text = String::from_utf8(output).expect("utf8");
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("deepseek-harness-acp"));
        assert!(text.contains("\"protocolVersion\":1"));
        let server = AcpServer::new();
        let input = BufReader::new(
            br#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"relative"}}"#
                .as_slice(),
        );
        let mut output = Vec::new();
        serve_lines(input, &mut output, |method, params| {
            server.handle(method, params)
        })
        .expect("io");
        let parsed: Value =
            serde_json::from_str(std::str::from_utf8(&output).expect("utf8").trim()).expect("json");
        assert_eq!(parsed["error"]["code"], -32602);
        assert!(
            parsed["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("absolute path")
        );
    }
}
