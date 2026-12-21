//! Runs a TypeScript program on [`crate::code_runtime::WorkerThreadCodeRuntime`].
//!
//! Nested `tools.name(args)` calls go through the same pipeline as a native call. The loop installs
//! [`crate::core::tools::NestedToolDispatch`] around `run_code`; a call without that pipeline fails
//! closed rather than invoking `tool.execute` directly.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::code_runtime::{
    AbortSignal, CodeBindingNamespace, CodeJsonValue, CodeRunRequest, WorkerThreadCodeRuntime,
    binding_fn, encode_json_plain, parse_code_json,
};
use crate::core::tools::{
    RUN_CODE_NAME, ToolError, ToolExecution, ToolRegistryView, ToolResult, ToolRunContext,
};
use crate::llm::ContentBlock;
use crate::ptc::tools::PtcConfig;
use crate::util::brand::ToolCallId;

/// Runs `code` and returns the JSON the model sees.
pub(crate) async fn run(
    tools: Arc<dyn ToolRegistryView>,
    ctx: &ToolRunContext,
    code: &str,
    timeout_secs: u64,
    config: PtcConfig,
) -> Result<Value, ToolError> {
    let runtime = WorkerThreadCodeRuntime::with_defaults();
    if runtime.language() != "typescript" {
        return Err(failed(
            "PTC mode requires a TypeScript runtime (`language = \"typescript\"`)",
        ));
    }

    let budget = subcall_budget(config.max_sub_calls_per_minute, timeout_secs);
    let calls = Arc::new(AtomicU32::new(0));
    let started = Instant::now();
    let inspect_log = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let parallel = Arc::new(tokio::sync::Semaphore::new(
        usize::try_from(config.max_parallel_sub_calls.max(1)).unwrap_or(1),
    ));

    // Binding callbacks run on a spawned task, which does not inherit `NESTED_TOOL_DISPATCH`.
    // Capture the pipeline here, while `run_code` is still inside the installing scope.
    let pipeline = crate::core::tools::nested_dispatch();
    let mut functions = Vec::new();
    for definition in tools.sdk_definitions(Some(ctx.execution.agent_id.as_str())) {
        let name = definition.name.clone();
        let registry = Arc::clone(&tools);
        let ctx = ctx.clone();
        let calls = Arc::clone(&calls);
        let inspect_log = Arc::clone(&inspect_log);
        let parallel = Arc::clone(&parallel);
        let pipeline = pipeline.clone();
        let tool_name = name.clone();
        functions.push((
            name,
            binding_fn(move |args: CodeJsonValue| {
                let registry = Arc::clone(&registry);
                let ctx = ctx.clone();
                let calls = Arc::clone(&calls);
                let inspect_log = Arc::clone(&inspect_log);
                let parallel = Arc::clone(&parallel);
                let pipeline = pipeline.clone();
                let tool_name = tool_name.clone();
                let arguments = code_to_json(&args);
                async move {
                    let _permit = parallel
                        .acquire()
                        .await
                        .map_err(|_| "the program sub-call pool closed".to_owned())?;
                    nested_call(
                        registry.as_ref(),
                        &ctx,
                        &tool_name,
                        arguments,
                        &calls,
                        budget,
                        started,
                        timeout_secs,
                        &inspect_log,
                        pipeline.as_ref(),
                    )
                    .await
                }
            }),
        ));
    }

    let inspect_for_binding = Arc::clone(&inspect_log);
    let inspect_fn = binding_fn(move |args: CodeJsonValue| {
        let inspect_log = Arc::clone(&inspect_for_binding);
        async move {
            let value = code_to_json(&args);
            inspect_log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(value.clone());
            json_to_code(&value)
        }
    });

    let bindings = vec![
        CodeBindingNamespace {
            global: "tools".to_owned(),
            functions,
            error_class: None,
        },
        CodeBindingNamespace {
            global: "hostInspect".to_owned(),
            functions: vec![("inspect".to_owned(), inspect_fn)],
            error_class: None,
        },
    ];

    let wrapped =
        format!("const inspect = (...values) => hostInspect.inspect({{ values }});\n{code}");
    let mut request = CodeRunRequest::new(wrapped, bindings);
    if ctx.cancel.is_cancelled() {
        request.signal = Some(AbortSignal::aborted("the program was cancelled"));
    } else {
        let signal = AbortSignal::new();
        let cancel = ctx.cancel.clone();
        let abort = signal.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            abort.abort();
        });
        request.signal = Some(signal);
    }

    let timeout = Duration::from_secs(timeout_secs.max(1));
    let outcome = tokio::time::timeout(timeout, runtime.run(request)).await;
    let result = match outcome {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => return Err(failed(error.message)),
        Err(_) => return Err(failed("the program exceeded its time limit")),
    };
    if let Some(error) = result.error {
        return Err(failed(error.message));
    }
    let inspected = inspect_log
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let value = result
        .value
        .as_ref()
        .map(code_to_json)
        .unwrap_or(Value::Null);
    if inspected.is_empty() {
        Ok(value)
    } else {
        Ok(json!({ "value": value, "inspect": inspected, "logs": result.logs }))
    }
}

fn subcall_budget(per_minute: u32, timeout_secs: u64) -> u32 {
    let minutes = timeout_secs.max(1).div_ceil(60);
    per_minute
        .saturating_mul(u32::try_from(minutes).unwrap_or(1))
        .max(1)
}

async fn nested_call(
    tools: &dyn ToolRegistryView,
    ctx: &ToolRunContext,
    name: &str,
    arguments: Value,
    calls: &AtomicU32,
    budget: u32,
    _started: Instant,
    _timeout_secs: u64,
    _inspect_log: &std::sync::Mutex<Vec<Value>>,
    pipeline: Option<&crate::core::tools::NestedToolDispatch>,
) -> Result<CodeJsonValue, String> {
    let n = calls.fetch_add(1, Ordering::SeqCst).saturating_add(1);
    if n > budget {
        return Err(format!("the program used more than {budget} tool calls"));
    }
    if name.is_empty() || name == RUN_CODE_NAME {
        return Err("the program named a tool it is not allowed to call".to_owned());
    }
    if tools
        .get_for(ctx.execution.agent_id.as_str(), name)
        .is_none()
    {
        return Err(format!("no tool named `{name}`"));
    }

    let sub_id = format!("{}:ptc:{n}", ctx.execution.call_id.as_str());
    let execution = ToolExecution {
        call_id: ToolCallId::new(sub_id.clone()).unwrap_or_else(|_| ctx.execution.call_id.clone()),
        name: name.to_owned(),
        arguments: arguments.to_string(),
        agent_id: ctx.execution.agent_id.clone(),
    };

    if let Some(session) = &ctx.session {
        let _ = session
            .append(crate::session::SessionEvent::PtcDispatchStart {
                root_call_id: ctx.execution.call_id.clone(),
                parent_call_id: ctx.execution.call_id.clone(),
                sub_call_id: execution.call_id.clone(),
                name: name.to_owned(),
                arguments: arguments.clone(),
            })
            .await;
    }

    let result = if let Some(dispatch) = pipeline {
        dispatch.dispatch(execution.clone()).await?
    } else {
        return Err(
            "nested PTC calls require the shared tool pipeline — start `run_code` from the agent loop"
                .to_owned(),
        );
    };

    if let Some(session) = &ctx.session {
        let logged = if let Some(dispatch) = pipeline {
            dispatch
                .shape_dispatch_log(execution.clone(), result.content.clone(), result.is_error)
                .await
        } else {
            result.content.clone()
        };
        let _ = session
            .append(crate::session::SessionEvent::PtcDispatch {
                root_call_id: ctx.execution.call_id.clone(),
                parent_call_id: ctx.execution.call_id.clone(),
                sub_call_id: execution.call_id.clone(),
                name: name.to_owned(),
                arguments: arguments.clone(),
                is_error: result.is_error,
                content: logged,
            })
            .await;
    }

    if result.is_error {
        let text = result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        return Err(if text.is_empty() {
            "tool failed".to_owned()
        } else {
            text
        });
    }
    json_to_code(&result_value(&result))
}

fn result_value(result: &ToolResult) -> Value {
    let images: Vec<&str> = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image { attachment } => Some(attachment.id()),
            _ => None,
        })
        .collect();
    if !images.is_empty() {
        if let Some(value) = &result.value {
            let canonical = serde_json::to_value(value).unwrap_or(Value::Null);
            if let Some(substituted) = substitute_program_images(&canonical, &images) {
                return substituted;
            }
        }
        let rendered: Vec<Value> = images
            .iter()
            .map(|attachment| program_image(attachment))
            .collect();
        if rendered.len() == 1 {
            return rendered.into_iter().next().unwrap_or(Value::Null);
        }
        return Value::Array(rendered);
    }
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

fn program_image(attachment: &str) -> Value {
    let store = crate::attachment::FileStore::open(crate::attachment::environment_root()).ok();
    let meta = store
        .as_ref()
        .and_then(|store| store.image_meta(attachment));
    let path = store
        .as_ref()
        .and_then(|store| store.image_host_path(attachment))
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    json!({
        "attachmentId": attachment,
        "path": path,
        "width": meta.as_ref().and_then(|meta| meta.width).unwrap_or(0),
        "height": meta.as_ref().and_then(|meta| meta.height).unwrap_or(0),
    })
}

/// Replaces `{ type: "image", attachment }` entries with program Image values.
fn substitute_program_images(value: &Value, images: &[&str]) -> Option<Value> {
    let mut substituted = std::collections::BTreeSet::new();
    let mapped = map_image_entries(value, images, &mut substituted);
    if substituted.len() == images.len() {
        Some(mapped)
    } else {
        None
    }
}

fn map_image_entries(
    value: &Value,
    images: &[&str],
    substituted: &mut std::collections::BTreeSet<String>,
) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| map_image_entries(item, images, substituted))
                .collect(),
        ),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image")
                && let Some(attachment) = map
                    .get("attachment")
                    .and_then(|attachment| attachment.get("attachmentId"))
                    .and_then(Value::as_str)
                && images.contains(&attachment)
            {
                substituted.insert(attachment.to_owned());
                return program_image(attachment);
            }
            let mut next = serde_json::Map::new();
            for (key, item) in map {
                next.insert(key.clone(), map_image_entries(item, images, substituted));
            }
            Value::Object(next)
        }
        other => other.clone(),
    }
}

fn code_to_json(value: &CodeJsonValue) -> Value {
    serde_json::from_str(&encode_json_plain(value)).unwrap_or(Value::Null)
}

fn json_to_code(value: &Value) -> Result<CodeJsonValue, String> {
    parse_code_json(&value.to_string()).map_err(|error| error.to_string())
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::Failed {
        tool: RUN_CODE_NAME.to_owned(),
        message: message.into(),
    }
}
