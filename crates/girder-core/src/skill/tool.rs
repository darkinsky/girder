//! The `skill` tool aligned with upstream `deepseek-harness/packages/skill/tool-skill`.

use std::fmt::Write as _;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolDefinition, ToolResult, ToolRunContext};
use crate::skill::{Definition, Registry, SkillError};

/// Builds the `skill` tool over a registry.
#[must_use]
pub fn skill_tool(registry: Arc<Registry>) -> ToolDefinition {
    ToolDefinition::new(
        "skill",
        "Loads a skill by name and returns its instructions.",
        json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact name of the skill to load."
                }
            },
            "required": ["name"]
        }),
        Arc::new(move |args: Value, ctx: ToolRunContext| {
            let registry = Arc::clone(&registry);
            let workspace = ctx.workspace;
            Box::pin(async move { Ok(run(&args, &registry, workspace.as_deref()).await) })
        }),
    )
    .concurrency_safe()
    .with_call_kind(crate::core::presentation::CallKind::Read)
}

async fn run(args: &Value, registry: &Registry, workspace: Option<&std::path::Path>) -> ToolResult {
    let Some(name) = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    else {
        return ToolResult::error("`name` is required");
    };

    let scoped;
    let effective = match workspace {
        Some(ws) => {
            let ws = crate::e2b::host::execution_cwd(ws);
            let root = crate::skill::skill_final::project_root_async(&ws).await;
            let roots = crate::skill::catalog::skill_roots(
                &root,
                &crate::skill::catalog::SkillHomes::default(),
            );
            let project_roots: Vec<_> = roots
                .into_iter()
                .filter(|r| matches!(r.source, "project-dsh" | "project-agents"))
                .collect();
            let project = crate::skill::catalog::load_skill_registry_async(project_roots).await;
            let combined = Registry::new();
            let mut layer = 1000u32;
            if let Ok(entries) = project.catalog().await {
                if !entries.is_empty() {
                    let mut p = crate::skill::Static::new("project", layer);
                    for entry in entries {
                        if let Ok(def) = project.load(&entry.name).await {
                            p.add(def);
                        }
                    }
                    let _ = combined.register(Arc::new(p));
                    layer = layer.saturating_sub(1);
                }
            }
            if let Ok(entries) = registry.catalog().await {
                for entry in entries {
                    if let Ok(def) = registry.load(&entry.name).await {
                        let provider_name = def.summary.provider.clone();
                        let mut p = crate::skill::Static::new(
                            format!("{provider_name}-{}", entry.name),
                            layer.min(def.summary.layer),
                        );
                        p.add(def);
                        let _ = combined.register(Arc::new(p));
                    }
                }
            }
            scoped = combined;
            &scoped
        }
        None => registry,
    };

    load(name, effective).await
}

async fn load(name: &str, registry: &Registry) -> ToolResult {
    match registry.load(name).await {
        Ok(definition) => {
            if !definition.summary.model_invocable {
                return ToolResult::error(format!(
                    "skill `{name}` is not model-invocable and cannot be loaded by the model"
                ));
            }
            let rendered = render(&definition);
            let value = json!({
                "name": definition.summary.name,
                "provider": definition.summary.provider,
                "content": definition.body,
            });
            ToolResult::with_value(rendered, value)
        }
        Err(SkillError::Unknown { .. }) => {
            let known = registry.catalog().await.map_or_else(
                |_| String::new(),
                |entries| {
                    entries
                        .into_iter()
                        .filter(|entry| entry.model_invocable)
                        .map(|entry| entry.name)
                        .collect::<Vec<String>>()
                        .join(", ")
                },
            );
            if known.is_empty() {
                ToolResult::error(format!(
                    "no skill is named `{name}`, and no skills are available"
                ))
            } else {
                ToolResult::error(format!(
                    "no skill is named `{name}`; the available skills are: {known}"
                ))
            }
        }
        Err(error) => ToolResult::error(format!("cannot load the skill `{name}`: {error}")),
    }
}

#[must_use]
fn render(definition: &Definition) -> String {
    let mut out = format!(
        "# {}\n{}\n\n",
        definition.summary.name, definition.summary.description
    );
    if definition.files.is_empty() {
        out.push_str("This skill ships no files.\n\n");
    } else {
        let _ = writeln!(out, "Files ({}):", definition.files.len());
        for (path, contents) in &definition.files {
            let _ = writeln!(out, "- {path} ({} bytes)", contents.len());
        }
        out.push('\n');
    }
    out.push_str(&definition.body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}
