//! Model-facing Office tools.
//!
//! The upstream tools delegate to the shared Office Kit. Girder already exposes the matching
//! `officeKit` RPC surface, but this build has no conversion engine or attachment service. The
//! tools are still registered with their real names and schemas; every otherwise valid call
//! returns a coded refusal instead of claiming that an empty file was produced.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::core::tools::{ToolBody, ToolDefinition, ToolRegistry, ToolResult};

const OFFICE_EXTENSIONS: &[&str] = &[
    "doc", "docx", "odt", "xls", "xlsx", "ods", "ppt", "pptx", "odp", "pdf",
];

/// Registers the three stable upstream Office tools.
pub fn register_office_tools(tools: &ToolRegistry) {
    tools.register(office_render());
    tools.register(office_convert());
    tools.register(office_recalculate());
}

fn office_render() -> ToolDefinition {
    office_tool(
        "office_render",
        "Render document pages, slides, or worksheet areas as images you can view. This deployment has no Office rendering engine, so valid calls return a no_renderer refusal.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, odp, or pdf; not modified."
                },
                "pages": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "description": "Distinct one-based pages or slides; omit for all. Spreadsheets use sheet and range instead."
                },
                "sheet": {"type": "string", "description": "Exact worksheet name; omit to render every visible sheet."},
                "range": {"type": "string", "description": "A1 range, such as A1:H40; requires sheet. Omit for the used area."},
                "dpi": {"type": "integer", "description": "Resolution from 24 to 600; default 144."}
            }
        }),
        false,
    )
}

fn office_convert() -> ToolDefinition {
    office_tool(
        "office_convert",
        "Convert a document to another format. This deployment has no Office conversion engine, so valid calls return a no_renderer refusal.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input", "format"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to doc, docx, odt, xls, xlsx, ods, ppt, pptx, or odp; not modified."
                },
                "format": {
                    "type": "string",
                    "description": "Output format selected for the input document family."
                },
                "sheet": {"type": "string", "description": "Exact worksheet name for CSV output."}
            }
        }),
        false,
    )
}

fn office_recalculate() -> ToolDefinition {
    office_tool(
        "office_recalculate",
        "Recalculate spreadsheet formulas. This deployment has no Office calculation engine, so valid calls return a no_renderer refusal.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input", "format"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to an xls, xlsx, or ods workbook; not modified."
                },
                "format": {"type": "string", "description": "Output workbook format."}
            }
        }),
        false,
    )
}

fn office_tool(
    name: &'static str,
    description: &'static str,
    parameters: Value,
    concurrency_safe: bool,
) -> ToolDefinition {
    let execute: ToolBody = Arc::new(move |args: Value, _context| {
        Box::pin(async move {
            let input = required_string(&args, "input").map_err(|message| {
                crate::core::tools::ToolError::InvalidArguments {
                    tool: name.to_owned(),
                    message,
                }
            })?;
            if !is_office_path(input) {
                return Ok(ToolResult::error(format!(
                    "invalid arguments for `{name}`: `input` must name an Office document ({})",
                    OFFICE_EXTENSIONS.join(", ")
                )));
            }
            if name != "office_render" {
                required_string(&args, "format").map_err(|message| {
                    crate::core::tools::ToolError::InvalidArguments {
                        tool: name.to_owned(),
                        message,
                    }
                })?;
            }
            Ok(ToolResult::error(format!(
                "{name} refused: code=no_renderer; this deployment has no Office conversion engine. Install or configure an Office Kit service; do not substitute system soffice, npx, or another converter."
            )))
        })
    });
    let tool = ToolDefinition::new(name, description, parameters, execute);
    if concurrency_safe {
        tool.concurrency_safe()
    } else {
        tool
    }
}

fn required_string<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    let Some(value) = args.get(key).and_then(Value::as_str) else {
        return Err(format!("`{key}` is required and must be a string"));
    };
    if value.trim().is_empty() {
        return Err(format!("`{key}` must not be empty"));
    }
    Ok(value)
}

fn is_office_path(path: &str) -> bool {
    let extension = path.rsplit_once('.').map_or("", |(_, extension)| extension);
    OFFICE_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::tools::ToolRunContext;

    #[test]
    fn registers_the_three_upstream_names() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        assert_eq!(
            tools.names(),
            vec![
                "office_convert".to_owned(),
                "office_recalculate".to_owned(),
                "office_render".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn valid_render_refuses_without_faking_output() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let tool = tools.get("office_render").expect("render tool");
        let result = (tool.execute)(json!({"input": "report.docx"}), ToolRunContext::default())
            .await
            .expect("tool body");
        assert!(result.is_error);
        let crate::llm::ContentBlock::Text { text } = &result.content[0] else {
            panic!("office refusal should be text");
        };
        assert!(text.contains("code=no_renderer"));
    }

    #[tokio::test]
    async fn missing_input_is_rejected_before_renderer_refusal() {
        let tools = ToolRegistry::new();
        register_office_tools(&tools);
        let tool = tools.get("office_convert").expect("convert tool");
        let error = (tool.execute)(json!({}), ToolRunContext::default())
            .await
            .expect_err("missing input");
        assert!(error.to_string().contains("`input` is required"));
    }
}
