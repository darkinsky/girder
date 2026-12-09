//! The `workflow` tool: starting an orchestration workflow script aligned with upstream
//! `deepseek-harness/packages/workflow/tool-workflow`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use girder_core::{
    RunId, ToolDefinition, ToolRegistry, ToolResult, ToolRunContext, WorkflowRegistry, WorkflowRun,
    WorkflowStartRequest, WorkflowStatus,
};

const MAX_PREVIEW_CHARS: usize = 400;
static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Builds the upstream `workflow` tool over `registry`.
#[must_use]
pub fn workflow_tool(registry: Arc<WorkflowRegistry>) -> ToolDefinition {
    ToolDefinition::new(
        "workflow",
        "Runs an orchestration workflow script with declared metadata and optional arguments, \
         either in the foreground (blocking until completion) or in the background.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "script": {
                    "type": "string",
                    "description": "The workflow script to execute."
                },
                "meta": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Workflow name."
                        },
                        "description": {
                            "type": "string",
                            "description": "Short summary of what the workflow does."
                        },
                        "whenToUse": {
                            "type": "string",
                            "description": "Guidance for when this workflow applies."
                        },
                        "phases": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Ordered phase names."
                        }
                    },
                    "required": ["name", "description"]
                },
                "args": {
                    "type": "object",
                    "description": "Arguments passed to the workflow script."
                },
                "run_in_background": {
                    "type": "boolean",
                    "description": "Run the workflow in the background and return a job handle."
                }
            },
            "required": ["script", "meta"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let registry = Arc::clone(&registry);
            Box::pin(async move { Ok(run(&args, &registry, &ctx).await) })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Execute)
}

/// Compatibility alias for callers constructing the workflow tool.
#[must_use]
pub fn workflow_run_tool(registry: Arc<WorkflowRegistry>) -> ToolDefinition {
    workflow_tool(registry)
}

/// Registers the `workflow` tool against `tools`.
pub fn register_workflow_tools(tools: &ToolRegistry, registry: Arc<WorkflowRegistry>) {
    tools.register(workflow_tool(registry));
}

async fn run(args: &Value, registry: &Arc<WorkflowRegistry>, ctx: &ToolRunContext) -> ToolResult {
    let script = match string_arg(args, "script") {
        Ok(value) => value,
        Err(message) => return ToolResult::error(message),
    };
    let Some(meta) = args.get("meta").and_then(Value::as_object) else {
        return ToolResult::error("`meta` object with `name` and `description` is required");
    };
    let name = meta
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let description = meta
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(name), Some(_description)) = (name, description) else {
        return ToolResult::error("`meta.name` and `meta.description` are required and non-blank");
    };

    let Some(mut request) = WorkflowStartRequest::new(script, name) else {
        return ToolResult::error("`script` and `meta.name` must both be non-blank");
    };
    match parse_args(args) {
        Ok(values) => {
            for (k, v) in values {
                request = request.with_argument(k, v);
            }
        }
        Err(message) => return ToolResult::error(message),
    }

    let Some(id) = next_run_id() else {
        return ToolResult::error("could not allocate a workflow run id");
    };
    if ctx.cancel.is_cancelled() {
        return ToolResult::error("cancelled before the run started");
    }

    let run_in_background = args
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let key = id.to_string();

    let child_id = format!("{key}:orchestrator");
    let seq = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    if run_in_background {
        if let Some(bus) = crate::session::event_bus() {
            bus.emit::<crate::workflow::WorkflowRunStart>(json!({
                "runId": key,
                "name": name,
            }));
            emit_agent_start(bus, &key, seq, name, &child_id);
        }
        let reg = Arc::clone(registry);
        let bg_id = id.clone();
        let bg_key = key.clone();
        let bg_child = child_id.clone();
        let bg_seq = seq;
        tokio::spawn(async move {
            let stop = match reg.start(bg_id, request, now_millis()).await {
                Ok(_) => "completed",
                Err(_) => "failed",
            };
            if let Some(bus) = crate::session::event_bus() {
                emit_agent_end(bus, &bg_key, bg_seq, &bg_child, stop);
                bus.emit::<crate::workflow::WorkflowRunEnd>(json!({
                    "runId": bg_key,
                    "stopReason": stop,
                }));
            }
        });
        let value = json!({
            "kind": "background",
            "runId": key,
            "name": name,
        });
        return ToolResult::with_value(
            format!("started workflow `{name}` in background (run `{key}`)"),
            value,
        );
    }

    if let Some(bus) = crate::session::event_bus() {
        bus.emit::<crate::workflow::WorkflowRunStart>(json!({
            "runId": key,
            "name": name,
        }));
        emit_agent_start(bus, &key, seq, name, &child_id);
    }
    let started = registry.start(id, request, now_millis());
    tokio::pin!(started);
    tokio::select! {
        outcome = &mut started => match outcome {
            Ok(record) => {
                if let Some(bus) = crate::session::event_bus() {
                    emit_agent_end(bus, &record.id.to_string(), seq, &child_id, "completed");
                    bus.emit::<crate::workflow::WorkflowRunEnd>(json!({
                        "runId": record.id.to_string(),
                        "stopReason": "completed",
                    }));
                }
                let text = render(&record);
                let value = json!({
                    "kind": "foreground",
                    "runId": record.id.to_string(),
                    "name": record.title,
                    "status": record.status.as_str(),
                    "result": record.result,
                });
                ToolResult::with_value(text, value)
            }
            Err(error) => {
                if let Some(bus) = crate::session::event_bus() {
                    emit_agent_end(bus, &key, seq, &child_id, "failed");
                    bus.emit::<crate::workflow::WorkflowRunEnd>(json!({
                        "runId": key,
                        "stopReason": "failed",
                    }));
                }
                match registry.get(&key) {
                    Some(record) => ToolResult::error(format!("{error}\n{}", render(&record))),
                    None => ToolResult::error(error.to_string()),
                }
            }
        },
        () = ctx.cancel.cancelled() => {
            if let Some(bus) = crate::session::event_bus() {
                emit_agent_end(bus, &key, seq, &child_id, "cancelled");
                bus.emit::<crate::workflow::WorkflowRunEnd>(json!({
                    "runId": key,
                    "stopReason": "cancelled",
                }));
            }
            record_cancellation(registry, &key)
        },
    }
}

fn emit_agent_start(
    bus: &crate::EventBus,
    run_id: &str,
    seq: u64,
    label: &str,
    child_id: &str,
) {
    bus.emit::<crate::workflow::WorkflowAgentStart>(json!({
        "runId": run_id,
        "seq": seq,
        "label": label,
        "childId": child_id,
    }));
}

fn emit_agent_end(
    bus: &crate::EventBus,
    run_id: &str,
    seq: u64,
    child_id: &str,
    outcome: &str,
) {
    bus.emit::<crate::workflow::WorkflowAgentEnd>(json!({
        "runId": run_id,
        "seq": seq,
        "childId": child_id,
        "outcome": outcome,
    }));
}

fn record_cancellation(registry: &Arc<WorkflowRegistry>, key: &str) -> ToolResult {
    match registry.cancel(key) {
        Ok(status) => ToolResult::error(format!(
            "cancelled workflow run `{key}` ({}); the script is not interruptible mid-step, so an engine that \
             spawned its own work may still be running it",
            status.as_str()
        )),
        Err(error) => match registry.get(key) {
            Some(record) => ToolResult::text(format!(
                "{}\n(the caller cancelled as the run finished; this is how it ended)",
                render(&record)
            )),
            None => ToolResult::error(format!(
                "cancelled workflow run `{key}`, which is no longer recorded: {error}"
            )),
        },
    }
}

#[must_use]
fn render(record: &WorkflowRun) -> String {
    let mut out = format!(
        "run `{}`: {} ({})\nstarted at {} ms since the epoch; {} phase(s), {}/{} agent(s) finished",
        record.id,
        status_line(&record.status),
        record.title,
        record.started_at,
        record.phases.len(),
        record.finished_agents(),
        record.agents.len()
    );
    for phase in &record.phases {
        match phase.ended_at {
            Some(ended) => {
                let _ = write!(
                    out,
                    "\n- phase `{}` {} -> {}",
                    phase.name, phase.started_at, ended
                );
            }
            None => {
                let _ = write!(
                    out,
                    "\n- phase `{}` from {} (running)",
                    phase.name, phase.started_at
                );
            }
        }
    }
    for agent in record.agents.values() {
        let _ = write!(out, "\n- agent `{}`", agent.label);
        match agent.finished_at {
            Some(at) => {
                let _ = write!(out, " finished at {at}");
            }
            None => out.push_str(" still running"),
        }
        if let Some(result) = &agent.result {
            let _ = write!(out, "; result {}", preview(&result.to_string()));
        }
        if let Some(output) = &agent.output {
            let _ = write!(out, "; output {}", preview(output));
        }
    }
    match &record.result {
        Some(result) => {
            let _ = write!(out, "\nresult: {}", pretty_json(result));
        }
        None => out.push_str("\nresult: (none)"),
    }
    out
}

#[must_use]
fn status_line(status: &WorkflowStatus) -> String {
    match status {
        WorkflowStatus::Failed { reason } => format!("failed: {reason}"),
        other => other.as_str().to_owned(),
    }
}

#[must_use]
fn preview(text: &str) -> String {
    let mut out = String::new();
    let mut truncated = false;
    let mut after_space = false;
    for (count, ch) in text.chars().enumerate() {
        if count >= MAX_PREVIEW_CHARS {
            truncated = true;
            break;
        }
        if ch.is_whitespace() {
            if !after_space {
                out.push(' ');
                after_space = true;
            }
        } else {
            out.push(ch);
            after_space = false;
        }
    }
    if truncated {
        out.push('\u{2026}');
    }
    out
}

#[must_use]
fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn parse_args(args: &Value) -> Result<BTreeMap<String, String>, String> {
    let Some(raw) = args.get("args") else {
        return Ok(BTreeMap::new());
    };
    if raw.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(map) = raw.as_object() else {
        return Err("`args` must be an object".to_owned());
    };
    let mut values = BTreeMap::new();
    for (name, value) in map {
        let encoded = match value {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        values.insert(name.clone(), encoded);
    }
    Ok(values)
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    match args.get(key) {
        None => Err(format!("`{key}` is required")),
        Some(value) => value
            .as_str()
            .ok_or_else(|| format!("`{key}` must be a string")),
    }
}

fn next_run_id() -> Option<RunId> {
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    RunId::new(format!(
        "workflow-{}-{}-{sequence}",
        std::process::id(),
        now_millis()
    ))
}

#[must_use]
fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}
