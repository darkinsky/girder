//! The `todo_write` tool: a task list the model maintains and a person can read.
//!
//! Aligned with upstream `deepseek-harness/packages/todo/tool-todo`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::util::atomic_write::{Mode, write_text_atomic};

/// Where one todo stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Not started.
    Pending,
    /// Being worked on now.
    InProgress,
    /// Done.
    Completed,
}

impl Status {
    /// The character between the brackets of a rendered line.
    #[must_use]
    pub fn marker(self) -> char {
        match self {
            Self::Pending => ' ',
            Self::InProgress => '>',
            Self::Completed => 'x',
        }
    }
}

/// One item in the list.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Todo {
    /// The step, as the model worded it (trimmed).
    pub content: String,
    /// Where it stands.
    pub status: Status,
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Document {
    #[serde(default)]
    todos: Vec<Todo>,
}

/// Reads the list at `path`.
#[must_use]
pub fn read_todos(path: &Path) -> Vec<Todo> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Document>(&text).map_or_else(|_| Vec::new(), |document| document.todos)
}

/// Renders the list as a checklist summary.
#[must_use]
pub fn summarize(todos: &[Todo]) -> String {
    let completed = todos
        .iter()
        .filter(|todo| todo.status == Status::Completed)
        .count();
    let mut out = format!("{completed}/{} completed", todos.len());
    for todo in todos {
        let _ = write!(out, "\n- [{}] {}", todo.status.marker(), todo.content);
    }
    out
}

/// Builds the `todo_write` tool, storing the list at `path` (default: at most one `in_progress`).
#[must_use]
pub fn todo_tool(path: PathBuf) -> ToolDefinition {
    todo_tool_with_options(path, false)
}

/// Builds the `todo_write` tool with configurable `allow_parallel_in_progress`.
#[must_use]
pub fn todo_tool_with_options(path: PathBuf, allow_parallel_in_progress: bool) -> ToolDefinition {
    ToolDefinition::new(
        "todo_write",
        "Records and updates a task list to plan multi-step work and show progress; skip it for \
         trivial single-step tasks. Add one todo per concrete step before you start. While work \
         remains, keep at most one todo `in_progress` unless parallel work is enabled, and mark \
         each todo `completed` as soon as it is done.",
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "content": { "type": "string" },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        }),
        Arc::new(move |args: serde_json::Value, ctx: ToolRunContext| {
            let path = match ctx.workspace.as_deref() {
                Some(ws)
                    if path.file_name().and_then(|name| name.to_str())
                        == Some(".girder-todos.json") =>
                {
                    ws.join(".girder-todos.json")
                }
                _ => path.clone(),
            };
            Box::pin(async move {
                let persist_sidecar = crate::e2b::host::current_world_blocking().is_none();
                let (result, written) =
                    record(&args, &path, allow_parallel_in_progress, persist_sidecar);
                if let (Some(todos), Some(session)) = (written, ctx.session.as_ref()) {
                    let _ = session
                        .append(crate::session::SessionEvent::TodoWrite { todos })
                        .await;
                }
                Ok(result)
            })
        }),
    )
    .with_call_kind(crate::core::presentation::CallKind::Other)
}

fn record(
    args: &serde_json::Value,
    path: &Path,
    allow_parallel_in_progress: bool,
    persist_sidecar: bool,
) -> (ToolResult, Option<Vec<Todo>>) {
    let Some(raw) = args.get("todos") else {
        return (ToolResult::error("`todos` is required"), None);
    };
    let Some(items) = raw.as_array() else {
        return (ToolResult::error("`todos` must be an array"), None);
    };

    let mut todos = Vec::with_capacity(items.len());
    let mut seen = HashSet::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let position = index + 1;

        let Some(raw_content) = item.get("content").and_then(serde_json::Value::as_str) else {
            return (
                ToolResult::error(format!("todo {position} has no `content` string")),
                None,
            );
        };
        let content = raw_content.trim();
        if content.is_empty() {
            return (
                ToolResult::error(format!(
                    "todo {position} has empty `content`; every todo needs a concrete step"
                )),
                None,
            );
        }
        if !seen.insert(content.to_owned()) {
            return (
                ToolResult::error(format!(
                    "todo {position} duplicates an earlier todo `{content}`"
                )),
                None,
            );
        }

        let Some(name) = item.get("status").and_then(serde_json::Value::as_str) else {
            return (
                ToolResult::error(format!("todo {position} has no `status` string")),
                None,
            );
        };
        let Some(status) = status_from_name(name) else {
            return (
                ToolResult::error(format!(
                    "todo {position} has status `{name}`, which is not `pending`, `in_progress`, or `completed`"
                )),
                None,
            );
        };

        todos.push(Todo {
            content: content.to_owned(),
            status,
        });
    }

    let pending = todos
        .iter()
        .filter(|todo| todo.status == Status::Pending)
        .count();
    let in_progress = todos
        .iter()
        .filter(|todo| todo.status == Status::InProgress)
        .count();
    let completed = todos
        .iter()
        .filter(|todo| todo.status == Status::Completed)
        .count();

    if !allow_parallel_in_progress && in_progress > 1 {
        return (
            ToolResult::error(format!(
                "the list has {in_progress} todos `in_progress`; keep at most one, because a list with two \
                 active steps is usually a list that was not kept up to date"
            )),
            None,
        );
    }

    let document = Document { todos };
    let text = match serde_json::to_string_pretty(&document) {
        Ok(text) => text,
        Err(error) => {
            return (
                ToolResult::error(format!("cannot encode the list: {error}")),
                None,
            );
        }
    };
    if persist_sidecar && let Err(error) = write_text_atomic(path, &text, Mode::PRIVATE) {
        return (
            ToolResult::error(format!("cannot write `{}`: {error}", path.display())),
            None,
        );
    }

    let summary = format!(
        "Updated todo list: {pending} pending, {in_progress} in progress, {completed} completed."
    );
    let value = json!({
        "todos": document.todos,
        "counts": {
            "pending": pending,
            "inProgress": in_progress,
            "completed": completed,
        }
    });
    (ToolResult::with_value(summary, value), Some(document.todos))
}

fn status_from_name(name: &str) -> Option<Status> {
    match name {
        "pending" => Some(Status::Pending),
        "in_progress" => Some(Status::InProgress),
        "completed" => Some(Status::Completed),
        _ => None,
    }
}
