//! The Node process that runs a program, and the line protocol it uses to call tools.
//!
//! The program does not get a raw `node -e`. A wrapper turns `tools.name(args)` into one stdout line and waits
//! for the answer on stdin. The host is the only side that can see the tool registry, so a program cannot
//! invent a tool by importing one, and it cannot call `run_code` again. Each program also gets a fixed number
//! of those calls; past that the host answers with an error and does not run the tool.

use std::io::ErrorKind;
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::core::tools::{ToolError, ToolRegistry, ToolResult, ToolRunContext};
use crate::llm::ContentBlock;
use crate::ptc::policy::{Decision, ExecRequest, Policy};
use crate::shell::SandboxMode;
use crate::shell::exec::{ExecOptions, launch_argv};

/// Arguments for one nested tool call a program asked the host to run.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PtcDispatchArgs {
    /// Tool the program named.
    pub tool: String,
    /// How many nested calls this program has made, including this one.
    pub call: u32,
}

/// Waterfall logged before a program's nested tool call runs.
pub struct PtcDispatchLog;

impl crate::Waterfall for PtcDispatchLog {
    const NAME: &'static str = "tools/ptc-dispatch-log";
    type Args = PtcDispatchArgs;
    type Out = ();
}

/// How many nested tool calls one program may make.
pub(crate) const MAX_NESTED_CALLS: u32 = 16;

/// Runs `request` and returns the JSON the model sees.
pub(crate) async fn run(
    tools: &ToolRegistry,
    ctx: &ToolRunContext,
    request: &ExecRequest,
) -> Result<Value, ToolError> {
    let workspace = ctx
        .workspace
        .clone()
        .or_else(|| ctx.cwd.clone())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let limits = match javascript_policy().check(request, &workspace) {
        Decision::Allow(limits) => limits,
        Decision::Refuse(reason) => return Err(failed(reason)),
    };

    let mode = ctx.session_sandbox.unwrap_or(SandboxMode::WorkspaceWrite);
    let mut options = ExecOptions::default().with_baseline_environment();
    options.cwd = Some(workspace.clone());
    options.workspace = Some(workspace);
    options.timeout = std::time::Duration::from_secs(limits.timeout_secs);
    options.confine = Some(mode);

    let token = protocol_token();
    let script = wrapper(&token, &request.code);
    let memory = limits.memory_mb.min(u64::from(u32::MAX));
    let node_args = [
        format!("--max-old-space-size={memory}"),
        "-e".to_owned(),
        script,
    ];
    let (program, args) =
        launch_argv("node", &node_args, &options).map_err(|error| failed(error.to_string()))?;

    let mut child = spawn_node(&program, &args, &options)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| failed("the runtime started without a stdin pipe"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| failed("the runtime started without a stdout pipe"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| failed("the runtime started without a stderr pipe"))?;
    let stderr_task = tokio::spawn(collect_stderr(stderr));

    let mut lines = BufReader::new(stdout).lines();
    let mut calls = 0_u32;
    let deadline = tokio::time::sleep(options.timeout);
    tokio::pin!(deadline);
    let outcome = loop {
        let line = tokio::select! {
            () = ctx.cancel.cancelled() => {
                let _ = child.kill().await;
                return Err(failed("the program was cancelled"));
            }
            () = &mut deadline => {
                let _ = child.kill().await;
                return Err(failed("the program exceeded its time limit"));
            }
            next = lines.next_line() => next,
        };
        let line = match line {
            Ok(Some(line)) => line,
            Ok(None) => break None,
            Err(error) => return Err(failed(error.to_string())),
        };
        let Some(rest) = line.strip_prefix(&token) else {
            continue;
        };
        if let Some(payload) = rest.strip_prefix("CALL ") {
            calls += 1;
            let reply = answer_call(tools, ctx, payload, calls).await;
            let rendered = serde_json::to_string(&reply).unwrap_or_else(|_| "{}".to_owned());
            let frame = format!("{token}RESULT {rendered}\n");
            if stdin.write_all(frame.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                let _ = child.kill().await;
                break None;
            }
        } else if let Some(payload) = rest.strip_prefix("DONE ") {
            break Some(payload.to_owned());
        }
    };
    drop(stdin);
    let _ = child.wait().await;
    let stderr = stderr_task.await.unwrap_or_default();
    let Some(payload) = outcome else {
        return Err(failed(if stderr.trim().is_empty() {
            "the program exited without a result".to_owned()
        } else {
            stderr.trim().to_owned()
        }));
    };
    serde_json::from_str(&payload).map_err(|error| failed(error.to_string()))
}

async fn answer_call(
    tools: &ToolRegistry,
    ctx: &ToolRunContext,
    payload: &str,
    calls: u32,
) -> Value {
    let parsed: Value = match serde_json::from_str(payload) {
        Ok(value) => value,
        Err(error) => return json!({"ok": false, "error": error.to_string()}),
    };
    let id = parsed.get("id").cloned().unwrap_or(Value::Null);
    if calls > MAX_NESTED_CALLS {
        return json!({
            "id": id,
            "ok": false,
            "error": format!("the program used more than {MAX_NESTED_CALLS} tool calls"),
        });
    }
    let name = parsed.get("name").and_then(Value::as_str).unwrap_or("");
    let arguments = parsed
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    if name.is_empty() || name == "run_code" {
        return json!({
            "id": id,
            "ok": false,
            "error": "the program named a tool it is not allowed to call",
        });
    }
    let Some(tool) = tools.get(name) else {
        return json!({"id": id, "ok": false, "error": format!("no tool named `{name}`")});
    };
    if let Some(bus) = crate::session::event_bus() {
        bus.waterfall_scoped::<PtcDispatchLog, _>(
            crate::core::events::agent_scope(ctx.execution.agent_id.as_str()),
            PtcDispatchArgs {
                tool: name.to_owned(),
                call: calls,
            },
            |_args| Box::pin(async {}),
        )
        .await;
    }
    match (tool.execute)(arguments, ctx.clone()).await {
        Ok(result) => json!({"id": id, "ok": !result.is_error, "result": result_value(&result)}),
        Err(error) => json!({"id": id, "ok": false, "error": error.to_string()}),
    }
}

fn result_value(result: &ToolResult) -> Value {
    if let Some(value) = &result.value {
        return serde_json::to_value(value).unwrap_or(Value::Null);
    }
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Value::String(text)
}

fn javascript_policy() -> Policy {
    Policy {
        languages: vec!["javascript".to_owned(), "js".to_owned(), "node".to_owned()],
        default_memory_mb: 256,
        default_timeout_secs: 120,
        max_code_bytes: 256 * 1024,
    }
}

fn spawn_node(
    program: &str,
    args: &[String],
    options: &ExecOptions,
) -> Result<tokio::process::Child, ToolError> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(cwd) = &options.cwd {
        command.current_dir(cwd);
    }
    if options.clear_environment {
        command.env_clear();
    }
    for (name, value) in &options.environment {
        command.env(name, value);
    }
    command.spawn().map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            failed("node is not installed, so there is no runtime to execute the program in")
        } else {
            failed(error.to_string())
        }
    })
}

async fn collect_stderr(stderr: tokio::process::ChildStderr) -> String {
    let mut collected = String::new();
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if collected.len() < 8 * 1024 {
            collected.push_str(&line);
            collected.push('\n');
        }
    }
    collected
}

fn wrapper(token: &str, code: &str) -> String {
    let token = serde_json::to_string(token).unwrap_or_else(|_| "\"\"".to_owned());
    let source = serde_json::to_string(code).unwrap_or_else(|_| "\"\"".to_owned());
    include_str!("worker_prelude.js")
        .replacen("__GIRDER_TOKEN__", &token, 1)
        .replacen("__GIRDER_SOURCE__", &source, 1)
}

fn protocol_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("__GIRDER_PTC_{}_{nanos:x}__", std::process::id())
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed {
        tool: "run_code".to_owned(),
        message: message.into(),
    }
}
