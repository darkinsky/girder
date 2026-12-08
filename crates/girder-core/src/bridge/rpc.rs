//! Remote `acp.*` and `sdk.*`, and the stdio commands that speak the same handlers.
//!
//! Each registration owns its own session table. A test registry and `girder serve` do not share
//! sessions, and neither shares them with `girder acp` or `girder sdk`.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::sync::{Arc, mpsc};
use std::thread;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteError, RemoteRegistry};

use super::acp::Server as AcpServer;
use super::jsonrpc::{Fault, Frame, decode_line, error_line, result_line};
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
    serve_concurrent_protocol(Arc::new(AcpServer::new()))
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
    serve_concurrent_protocol(Arc::new(AcpServer::with_provider(provider, model)))
}

/// Serves ACP on stdio and stores sessions under `root`.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_acp_stdio_persistent(root: impl Into<std::path::PathBuf>) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(AcpServer::new().persist_under(root)))
}

/// Serves ACP on stdio with a provider and a durable session directory.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_acp_stdio_with_provider_persistent(
    provider: Arc<dyn crate::LlmProvider>,
    model: impl Into<String>,
    root: impl Into<std::path::PathBuf>,
) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(
        AcpServer::with_provider(provider, model).persist_under(root),
    ))
}

/// Serves the SDK runtime on stdio. Stdout receives protocol frames only.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio() -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(sdk_server()))
}

/// Serves the SDK runtime on stdio and runs admitted prompts on `provider`.
///
/// Stdout receives protocol frames only. A missing provider stays on [`serve_sdk_stdio`], which
/// queues the prompt and does not invent a turn.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio_with_provider(
    provider: Arc<dyn crate::LlmProvider>,
    model: impl Into<String>,
) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(sdk_server_with(provider, model)))
}

/// Serves the SDK runtime on stdio and stores sessions in `catalog`.
///
/// A missing provider still only queues. Resume reads the sessions this catalog already has and
/// accepts the builtin permission presets.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio_persistent(catalog: Arc<dyn crate::SessionCatalog>) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(sdk_server().persist(catalog)))
}

/// Serves the persistent SDK runtime with a content-addressed image store.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio_persistent_with_attachments(
    catalog: Arc<dyn crate::SessionCatalog>,
    attachments: Arc<crate::attachment::FileStore>,
) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(
        sdk_server().attachments(attachments).persist(catalog),
    ))
}

/// Serves the SDK runtime on stdio, runs prompts on `provider`, stores sessions in `catalog`, and
/// accepts the builtin permission presets.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio_with_provider_persistent(
    provider: Arc<dyn crate::LlmProvider>,
    model: impl Into<String>,
    catalog: Arc<dyn crate::SessionCatalog>,
) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(sdk_server_with(provider, model).persist(catalog)))
}

/// Serves the provider-backed persistent SDK runtime with a content-addressed image store.
///
/// # Errors
///
/// Returns the first read or write error.
pub fn serve_sdk_stdio_with_provider_persistent_and_attachments(
    provider: Arc<dyn crate::LlmProvider>,
    model: impl Into<String>,
    catalog: Arc<dyn crate::SessionCatalog>,
    attachments: Arc<crate::attachment::FileStore>,
) -> std::io::Result<()> {
    serve_concurrent_protocol(Arc::new(
        sdk_server_with(provider, model)
            .attachments(attachments)
            .persist(catalog),
    ))
}

fn sdk_server() -> SdkServer {
    SdkServer::new()
        .compaction(crate::CompactionPolicy::default())
        .with_permission_presets(crate::credentials::permission_presets_rpc::default_catalogue())
}

fn sdk_server_with(provider: Arc<dyn crate::LlmProvider>, model: impl Into<String>) -> SdkServer {
    SdkServer::with_provider(provider, model)
        .compaction(crate::CompactionPolicy::default())
        .with_permission_presets(crate::credentials::permission_presets_rpc::default_catalogue())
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

/// Serves a protocol whose requests may contain a long-running prompt.
///
/// Notifications are dispatched while request workers are running, so an ACP
/// `session/cancel` can reach the owning session before its prompt returns.
/// Responses are flushed as soon as each worker finishes and may therefore
/// arrive out of request order, as permitted by JSON-RPC.
fn serve_concurrent_protocol(server: Arc<dyn Protocol>) -> std::io::Result<()> {
    let input = BufReader::new(std::io::stdin());
    let output = BufWriter::new(std::io::stdout());
    serve_concurrent_lines(input, output, server)
}

fn serve_concurrent_lines<R, W>(
    input: R,
    output: W,
    server: Arc<dyn Protocol>,
) -> std::io::Result<()>
where
    R: BufRead,
    W: Write + Send + 'static,
{
    let (responses, received) = mpsc::channel::<String>();
    server.set_notification_sink(responses.clone());
    let writer = thread::Builder::new()
        .name("jsonrpc-writer".to_owned())
        .spawn(move || {
            let mut output = output;
            for response in received {
                output.write_all(response.as_bytes())?;
                output.flush()?;
            }
            output.flush()
        })?;

    let mut workers = Vec::new();
    let mut input_error = None;
    for line in input.lines() {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                input_error = Some(error);
                break;
            }
        };
        match decode_line(&line) {
            Frame::Request { id, method, params } => {
                let server = Arc::clone(&server);
                let responses = responses.clone();
                workers.push(
                    thread::Builder::new()
                        .name("jsonrpc-request".to_owned())
                        .spawn(move || {
                            let response = match server.dispatch(&method, &params) {
                                Ok(result) => result_line(&id, &result),
                                Err(fault) => error_line(&id, fault.code, &fault.message),
                            };
                            let _ = responses.send(response);
                        })?,
                );
            }
            Frame::Notification { method, params } => {
                let _ = server.dispatch(&method, &params);
            }
            Frame::Response { id, result, error } => {
                server.resolve_response(&id, result.as_ref(), error.as_ref());
            }
            Frame::Ignore => {}
        }
    }

    drop(responses);
    for worker in workers {
        let _ = worker.join();
    }
    writer
        .join()
        .map_err(|_| std::io::Error::other("JSON-RPC writer thread panicked"))??;
    input_error.map_or(Ok(()), Err)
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

    fn set_notification_sink(&self, _: mpsc::Sender<String>) {}

    fn resolve_response(&self, _: &Value, _: Option<&Value>, _: Option<&Value>) {}
}

impl Protocol for AcpServer {
    fn dispatch(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        self.handle(method, params)
    }

    fn set_notification_sink(&self, sink: mpsc::Sender<String>) {
        self.attach_notification_sink(sink);
    }

    fn resolve_response(&self, id: &Value, result: Option<&Value>, error: Option<&Value>) {
        self.resolve_permission(id, result, error);
    }
}

impl Protocol for SdkServer {
    fn dispatch(&self, method: &str, params: &Value) -> Result<Value, Fault> {
        self.handle(method, params)
    }

    fn set_notification_sink(&self, sink: mpsc::Sender<String>) {
        self.attach_notification_sink(sink);
    }

    fn resolve_response(&self, id: &Value, result: Option<&Value>, error: Option<&Value>) {
        self.resolve_response(id, result, error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::jsonrpc::serve_lines;
    use std::io::Cursor;

    struct SharedOutput(Arc<std::sync::Mutex<Vec<u8>>>);

    impl Write for SharedOutput {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct CancellationProbe {
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Protocol for CancellationProbe {
        fn dispatch(&self, method: &str, _: &Value) -> Result<Value, Fault> {
            match method {
                "prompt" => {
                    while !self.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                    Ok(json!({ "stopReason": "cancelled" }))
                }
                "cancel" => {
                    self.cancelled
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(Value::Null)
                }
                _ => Err(Fault::internal("unexpected method")),
            }
        }
    }

    #[test]
    fn concurrent_stdio_dispatch_allows_cancel_while_prompt_is_running() {
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let input = Cursor::new(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompt\"}\n\
{\"jsonrpc\":\"2.0\",\"method\":\"cancel\"}\n"
                .as_slice(),
        );
        serve_concurrent_lines(
            input,
            SharedOutput(Arc::clone(&output)),
            Arc::new(CancellationProbe {
                cancelled: Arc::clone(&cancelled),
            }),
        )
        .expect("stdio");
        let text = String::from_utf8(output.lock().expect("output").clone()).expect("utf8");
        let response: Value = serde_json::from_str(text.trim()).expect("response");
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["stopReason"], "cancelled");
    }

    #[test]
    fn sdk_stdio_round_trips_initialize_and_prompt_through_the_real_server() {
        let server = SdkServer::new();
        let input = Cursor::new(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"cwd\":\"/tmp\",\"provider\":\"deepseek\",\"model\":\"test\"}}\n\
{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"session/prompt\",\"params\":{\"sessionId\":\"stdio\",\"contentBlocks\":[{\"type\":\"text\",\"text\":\"hello\"}]}}\n"
                .as_slice(),
        );
        let mut output = Vec::new();
        serve_lines(input, &mut output, |method, params| {
            server.handle(method, params)
        })
        .expect("stdio");
        let responses: Vec<Value> = String::from_utf8(output)
            .expect("utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("response"))
            .collect();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            "deepseek-harness-sdk-runtime"
        );
        assert_eq!(responses[1]["id"], 2);
        assert!(
            responses[1]["result"]["messageId"]
                .as_str()
                .is_some_and(|id| id.starts_with("msg-")),
            "{responses:?}"
        );
    }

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
