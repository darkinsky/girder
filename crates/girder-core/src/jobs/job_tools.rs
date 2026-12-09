//! The job tools: `job_list`, `job_output`, and `job_kill`.
//!
//! Aligned field-for-field with upstream `deepseek-harness/packages/jobs/tool-jobs/src/index.ts`.
//! Note: Upstream has no `job_start` tool; background jobs are launched via `bash`/`pwsh` (`run_in_background: true`)
//! or `workflow` (`run_in_background: true`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::jobs::{Job, JobError, JobId, JobRegistry, spawn_job_owned};
use crate::shell::subprocess::SpawnOptions;

const KIND: &str = "shell";
const MAX_OUTPUT_BYTES: usize = crate::shell::DEFAULT_MAX_BYTES;
/// Default wait timeout in ms (upstream `waitTimeoutMs = 30_000`).
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = 30_000;
/// Maximum wait timeout in ms (upstream `maxWaitTimeoutMs = 600_000`).
pub const MAX_WAIT_TIMEOUT_MS: u64 = 600_000;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const MAX_LABEL_CHARS: usize = 80;
const JOB_TIMEOUT_SECONDS: u64 = 24 * 60 * 60;

static NEXT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Renders a [`Job`] into upstream's `PublicJobSnapshot` JSON object.
#[must_use]
pub fn public_job_snapshot(job: &Job) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("id".to_owned(), json!(job.id.as_str()));
    map.insert("kind".to_owned(), json!(job.kind));
    map.insert("label".to_owned(), json!(job.label));
    map.insert("status".to_owned(), json!(job.status.as_str()));
    if let Some(detail) = job.detail.as_deref() {
        map.insert("detail".to_owned(), json!(detail));
    } else if let Some(code) = job.code {
        map.insert("detail".to_owned(), json!(format!("exit code {code}")));
    }
    map.insert("startedAt".to_owned(), json!(job.started_at));
    if let Some(finished_at) = job.settled_at {
        map.insert("finishedAt".to_owned(), json!(finished_at));
    }
    Value::Object(map)
}

fn job_detail_text(job: &Job) -> Option<String> {
    job.detail
        .clone()
        .or_else(|| job.code.map(|c| format!("exit code {c}")))
}

/// Spawns a shell background job owned by the calling agent (used by `bash` / `pwsh` `run_in_background`).
pub(crate) fn spawn_background_shell_job(
    registry: &Arc<JobRegistry>,
    program: &str,
    program_args: Vec<String>,
    label: &str,
    cwd: Option<&Path>,
    owner: Option<&str>,
) -> Result<JobId, String> {
    let id = next_id().ok_or_else(|| "could not allocate a job id".to_owned())?;
    let mut options = SpawnOptions::new(program, program_args)
        .with_timeout(Duration::from_secs(JOB_TIMEOUT_SECONDS))
        .with_cleared_environment();
    if let Some(dir) = cwd {
        options = options.with_cwd(dir.to_path_buf());
    }
    let inherited: BTreeMap<String, String> = std::env::vars().collect();
    let baseline = crate::util::launch_environment::resolve(&inherited, &BTreeMap::new());
    for (name, value) in baseline.values {
        options = options.with_env(name, value);
    }
    spawn_job_owned(
        Arc::clone(registry),
        &id,
        KIND,
        label_for(label),
        options,
        owner,
    )
    .map(|_handle| id)
    .map_err(|error| format!("cannot start background job: {error}"))
}

/// Builds the `job_list` tool.
#[must_use]
pub fn job_list_tool(jobs: Arc<JobRegistry>) -> ToolDefinition {
    ToolDefinition::new(
        "job_list",
        "Lists background jobs owned by this agent and their statuses",
        json!({ "type": "object", "properties": {} }),
        Arc::new(move |_args: Value, ctx: ToolRunContext| {
            let jobs = Arc::clone(&jobs);
            Box::pin(async move { Ok(list(&jobs, &ctx)) })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

/// Builds the `job_output` tool.
#[must_use]
pub fn job_output_tool(jobs: Arc<JobRegistry>) -> ToolDefinition {
    ToolDefinition::new(
        "job_output",
        "Reads unread output from a background job, optionally waiting for new output or completion",
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "The background job id" },
                "wait": {
                    "type": "boolean",
                    "description": "Wait for new output or job completion before returning (default false)"
                },
                "timeout_ms": {
                    "type": "number",
                    "description": "Maximum milliseconds to wait when `wait` is true (default 30000, max 600000)"
                }
            },
            "required": ["job_id"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let jobs = Arc::clone(&jobs);
            Box::pin(async move { output(&args, &jobs, &ctx).await })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

/// Builds the `job_kill` tool.
#[must_use]
pub fn job_kill_tool(jobs: Arc<JobRegistry>) -> ToolDefinition {
    ToolDefinition::new(
        "job_kill",
        "Requests cancellation of a background job",
        json!({
            "type": "object",
            "properties": {
                "job_id": { "type": "string", "description": "The background job id to stop" },
                "reason": { "type": "string", "description": "Optional reason for stopping the job" }
            },
            "required": ["job_id"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let jobs = Arc::clone(&jobs);
            Box::pin(async move { Ok(kill(&args, &jobs, &ctx)) })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Execute)
}

fn list(registry: &JobRegistry, ctx: &ToolRunContext) -> ToolResult {
    let caller = ctx.execution.agent_id.as_str();
    let mut snapshots = Vec::new();
    let mut lines = Vec::new();
    for id in registry.ids() {
        let Ok(job) = registry.get(&id) else {
            continue;
        };
        if !job.visible_to(Some(caller)) {
            continue;
        }
        lines.push(format!(
            "{} [{}] {} — {}",
            job.id,
            job.kind,
            job.status.as_str(),
            job.label
        ));
        snapshots.push(public_job_snapshot(&job));
    }
    if snapshots.is_empty() {
        return ToolResult::with_value("(no background jobs)", json!([]));
    }
    ToolResult::with_value(lines.join("\n"), Value::Array(snapshots))
}

fn kill(args: &Value, registry: &JobRegistry, ctx: &ToolRunContext) -> ToolResult {
    let Some(id) = job_id_arg(args) else {
        return ToolResult::error("`job_id` is required");
    };
    let reason = args.get("reason").and_then(Value::as_str);

    let caller = ctx.execution.agent_id.as_str();
    match registry.get(&id) {
        Ok(job) if !job.visible_to(Some(caller)) => {
            return ToolResult::error(format!("job `{id}` not found"));
        }
        Err(error) => return ToolResult::error(format!("cannot stop `{id}`: {error}")),
        Ok(_) => {}
    }

    match registry.request_stop_with_reason(&id, reason) {
        Ok(job) => {
            let snapshot = public_job_snapshot(&job);
            ToolResult::with_value(
                format!("requested cancellation of job {}", job.id),
                json!({
                    "outcome": "cancellation-requested",
                    "job": snapshot,
                }),
            )
        }
        Err(JobError::AlreadySettled { id, .. }) => {
            let Ok(job) = registry.get(&id) else {
                return ToolResult::error(format!("job `{id}` not found"));
            };
            let snapshot = public_job_snapshot(&job);
            let status_part = match job_detail_text(&job) {
                Some(detail) => format!("[status: {}, {detail}]", job.status.as_str()),
                None => format!("[status: {}]", job.status.as_str()),
            };
            ToolResult::with_value(
                format!("job {} had already finished {status_part}", job.id),
                json!({
                    "outcome": "already-finished",
                    "job": snapshot,
                }),
            )
        }
        Err(error) => ToolResult::error(format!("cannot stop `{id}`: {error}")),
    }
}

fn parse_timeout_ms(args: &Value) -> Result<u64, String> {
    let Some(raw) = args.get("timeout_ms") else {
        return Ok(DEFAULT_WAIT_TIMEOUT_MS);
    };
    if raw.is_null() {
        return Ok(DEFAULT_WAIT_TIMEOUT_MS);
    }
    let val = if let Some(n) = raw.as_u64() {
        n
    } else if let Some(f) = raw.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return Err("`timeout_ms` must be a finite positive number".to_owned());
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        {
            f.round() as u64
        }
    } else {
        return Err("`timeout_ms` must be a finite positive number".to_owned());
    };
    if val == 0 {
        return Err("`timeout_ms` must be a finite positive number".to_owned());
    }
    Ok(val.min(MAX_WAIT_TIMEOUT_MS))
}

async fn output(
    args: &Value,
    registry: &JobRegistry,
    ctx: &ToolRunContext,
) -> Result<ToolResult, crate::core::tools::ToolError> {
    let Some(id) = job_id_arg(args) else {
        return Ok(ToolResult::error("`job_id` is required"));
    };
    let wait = match args.get("wait") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(v)) => *v,
        Some(_) => return Ok(ToolResult::error("`wait` must be a boolean")),
    };
    let timeout_ms = match parse_timeout_ms(args) {
        Ok(ms) => ms,
        Err(error) => return Ok(ToolResult::error(error)),
    };

    let caller = ctx.execution.agent_id.as_str();
    let job = match registry.get(&id) {
        Ok(job) => {
            if !job.visible_to(Some(caller)) {
                return Ok(ToolResult::error(format!("job `{id}` not found")));
            }
            job
        }
        Err(error) => return Ok(ToolResult::error(error.to_string())),
    };

    if wait && !job.is_settled() {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let current = match registry.get(&id) {
                Ok(j) => j,
                Err(error) => return Ok(ToolResult::error(error.to_string())),
            };
            let has_unread = current.output.end_offset() > current.read_cursor;
            if current.is_settled() || has_unread {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            tokio::select! {
                () = ctx.cancel.cancelled() => break,
                () = tokio::time::sleep(remaining.min(POLL_INTERVAL)) => {}
            }
        }
    }

    let (snapshot_job, text, _truncated) = match registry.consume_output(&id, MAX_OUTPUT_BYTES) {
        Ok(res) => res,
        Err(error) => return Ok(ToolResult::error(error.to_string())),
    };

    let status_line = match job_detail_text(&snapshot_job) {
        Some(detail) => format!("[status: {}, {detail}]", snapshot_job.status.as_str()),
        None => format!("[status: {}]", snapshot_job.status.as_str()),
    };
    let rendered = if text.is_empty() {
        format!("(no new output)\n{status_line}")
    } else {
        let mut out = text.clone();
        if !out.ends_with('\n') {
            out.push('\n');
        }
        let _ = write!(out, "{status_line}");
        out
    };

    let value = json!({
        "text": text,
        "job": public_job_snapshot(&snapshot_job),
    });
    Ok(ToolResult::with_value(rendered, value))
}

fn job_id_arg(args: &Value) -> Option<String> {
    args.get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn label_for(command: &str) -> String {
    let first_line = command.lines().next().unwrap_or(command).trim();
    if first_line.chars().count() <= MAX_LABEL_CHARS {
        return first_line.to_owned();
    }
    let truncated: String = first_line
        .chars()
        .take(MAX_LABEL_CHARS.saturating_sub(3))
        .collect();
    format!("{truncated}...")
}

fn next_id() -> Option<JobId> {
    let sequence = NEXT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    JobId::new(format!("job-{}-{nanos}-{sequence}", std::process::id()))
}

/// Registers every upstream job tool (`job_list`, `job_output`, `job_kill`) against one registry.
pub fn register_job_tools(tools: &crate::core::tools::ToolRegistry, jobs: Arc<JobRegistry>) {
    tools.register(job_list_tool(Arc::clone(&jobs)));
    tools.register(job_output_tool(Arc::clone(&jobs)));
    tools.register(job_kill_tool(jobs));
}
