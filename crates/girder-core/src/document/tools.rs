//! Model-facing Office tools.
//!
//! The upstream tools delegate to the shared Office Kit. Girder does the same with
//! `@deepseek-ai/libreoffice-kit`: a missing kit returns `code=no_renderer`, and a located kit
//! returns the rendered images or the temporary output file. System LibreOffice is not a substitute.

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
        "Render document pages, slides, or worksheet areas as images you can view. Uses @deepseek-ai/libreoffice-kit when it is installed; otherwise a valid call returns code=no_renderer.",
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
        true,
    )
}

fn office_convert() -> ToolDefinition {
    office_tool(
        "office_convert",
        "Convert a document to another format. Uses @deepseek-ai/libreoffice-kit when it is installed; otherwise a valid call returns code=no_renderer. Copy the temporary file into the workspace with the shell.",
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
                    "enum": ["pdf", "docx", "odt", "txt", "xlsx", "ods", "csv", "pptx", "odp"],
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
        "Recalculate spreadsheet formulas. Uses @deepseek-ai/libreoffice-kit when it is installed; otherwise a valid call returns code=no_renderer. Copy the temporary workbook into the workspace with the shell.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["input", "format"],
            "properties": {
                "input": {
                    "type": "string",
                    "description": "Path to an xls, xlsx, or ods workbook; not modified."
                },
                "format": {
                    "type": "string",
                    "enum": ["xlsx", "ods"],
                    "description": "Output workbook format."
                }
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
    let execute: ToolBody = Arc::new(move |args: Value, context| {
        Box::pin(async move {
            let input =
                required_string(&args, "input").map_err(|message| invalid(name, message))?;
            check_arguments(name, input, &args)?;
            let Some(module) = crate::document::office_engine::locate() else {
                return Ok(no_renderer(name));
            };
            let source = resolve_input(input, &context);
            if !source.is_file() {
                return Ok(ToolResult::error(format!(
                    "{name} refused: code=invalid-document; cannot read \"{input}\": not a regular file"
                )));
            }
            let outcome =
                tokio::task::spawn_blocking(move || dispatch(name, &source, &args, &module))
                    .await
                    .unwrap_or_else(|_| {
                        Err(crate::document::office_engine::EngineError {
                            code: "failed",
                            message: "the Office kit task was cancelled".to_owned(),
                        })
                    });
            Ok(match outcome {
                Ok(result) => result,
                Err(error) if error.code == "no_renderer" => no_renderer(name),
                Err(error) => ToolResult::error(format!(
                    "{name} refused: code={}; {}",
                    error.code, error.message
                )),
            })
        })
    });
    let tool = ToolDefinition::new(name, description, parameters, execute)
        .with_call_kind(crate::core::presentation::CallKind::Edit);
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

fn invalid(tool: &str, message: String) -> crate::core::tools::ToolError {
    crate::core::tools::ToolError::InvalidArguments {
        tool: tool.to_owned(),
        message,
    }
}

fn no_renderer(name: &str) -> ToolResult {
    ToolResult::error(format!(
        "{name} refused: code=no_renderer; this deployment has no Office conversion engine. Install or configure an Office Kit service; do not substitute system soffice, npx, or another converter."
    ))
}

fn check_arguments(
    name: &'static str,
    input: &str,
    args: &Value,
) -> Result<(), crate::core::tools::ToolError> {
    if !is_office_path(input) {
        return Err(invalid(
            name,
            format!(
                "`input` must name an Office document ({})",
                OFFICE_EXTENSIONS.join(", ")
            ),
        ));
    }
    let extension = input
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    let family = match extension.as_str() {
        "doc" | "docx" | "odt" => "text",
        "xls" | "xlsx" | "ods" => "spreadsheet",
        "ppt" | "pptx" | "odp" => "presentation",
        "pdf" => "pdf",
        _ => "other",
    };
    if name == "office_render" {
        if family == "spreadsheet" && args.get("pages").is_some() {
            return Err(invalid(
                name,
                "pages does not apply to spreadsheets; select sheet and range instead".to_owned(),
            ));
        }
        if let Some(pages_val) = args.get("pages") {
            let Some(pages) = pages_val.as_array() else {
                return Err(invalid(
                    name,
                    "pages must be an array of positive integers".to_owned(),
                ));
            };
            if pages.is_empty() {
                return Err(invalid(name, "pages must not be empty".to_owned()));
            }
            let mut seen = std::collections::HashSet::with_capacity(pages.len());
            for page in pages {
                let Some(n) = page.as_i64() else {
                    return Err(invalid(
                        name,
                        "every page must be a positive integer".to_owned(),
                    ));
                };
                if n < 1 {
                    return Err(invalid(name, "every page must be >= 1".to_owned()));
                }
                if !seen.insert(n) {
                    return Err(invalid(name, format!("duplicate page number {n} in pages")));
                }
            }
        }
        if let Some(sheet_val) = args.get("sheet") {
            let Some(sheet) = sheet_val.as_str() else {
                return Err(invalid(name, "sheet must be a string".to_owned()));
            };
            if sheet.trim().is_empty() {
                return Err(invalid(name, "sheet must not be blank".to_owned()));
            }
        }
        if family != "spreadsheet" && args.get("sheet").is_some() {
            return Err(invalid(
                name,
                "sheet applies only to spreadsheets".to_owned(),
            ));
        }
        if args.get("range").is_some() && args.get("sheet").is_none() {
            return Err(invalid(name, "range requires sheet".to_owned()));
        }
        if let Some(dpi) = args.get("dpi") {
            let dpi = dpi.as_i64().unwrap_or(0);
            if !(24..=600).contains(&dpi) {
                return Err(invalid(
                    name,
                    "dpi must be an integer from 24 to 600".to_owned(),
                ));
            }
        }
        return Ok(());
    }
    let format = required_string(args, "format").map_err(|message| invalid(name, message))?;
    if name == "office_recalculate" {
        if family != "spreadsheet" {
            return Err(invalid(
                name,
                format!(
                    "cannot recalculate \"{input}\": recalculate accepts xls, xlsx, or ods workbooks"
                ),
            ));
        }
        if format != "xlsx" && format != "ods" {
            return Err(invalid(name, "format must be xlsx or ods".to_owned()));
        }
        return Ok(());
    }
    if family == "pdf" {
        return Err(invalid(
            name,
            format!(
                "cannot convert \"{input}\": convert accepts doc, docx, odt, xls, xlsx, ods, ppt, pptx, or odp files"
            ),
        ));
    }
    let accepted: &[&str] = match family {
        "text" => &["pdf", "docx", "odt", "txt"],
        "spreadsheet" => &["pdf", "xlsx", "ods", "csv"],
        "presentation" => &["pdf", "pptx", "odp"],
        _ => &[],
    };
    if !accepted.contains(&format) {
        return Err(invalid(
            name,
            format!(
                "cannot convert \"{input}\" to {format}: this file converts to {}",
                accepted.join(", ")
            ),
        ));
    }
    if args.get("sheet").is_some() && format != "csv" {
        return Err(invalid(
            name,
            "sheet applies only to CSV conversion".to_owned(),
        ));
    }
    Ok(())
}

fn resolve_input(input: &str, context: &crate::core::tools::ToolRunContext) -> std::path::PathBuf {
    let path = std::path::Path::new(input);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(cwd) = &context.cwd {
        return cwd.join(path);
    }
    if let Some(workspace) = &context.workspace {
        return workspace.join(path);
    }
    path.to_path_buf()
}

fn dispatch(
    name: &str,
    source: &std::path::Path,
    args: &Value,
    module: &std::path::Path,
) -> Result<ToolResult, crate::document::office_engine::EngineError> {
    let scratch = crate::document::office_engine::scratch_dir();
    let input = source.display().to_string();
    let value = if name == "office_render" {
        let mut request = serde_json::json!({
            "operation": "images",
            "input": input,
            "outputDir": scratch.join("images"),
        });
        if let Some(pages) = args.get("pages") {
            request["pages"] = pages.clone();
        }
        if let Some(sheet) = args.get("sheet") {
            request["sheet"] = sheet.clone();
        }
        if let Some(range) = args.get("range") {
            request["range"] = range.clone();
        }
        if let Some(dpi) = args.get("dpi") {
            request["dpi"] = dpi.clone();
        }
        crate::document::office_engine::run(module, &request)?
    } else {
        let format = args.get("format").and_then(Value::as_str).unwrap_or("pdf");
        let output = scratch.join(format!("output.{format}"));
        let mut request = serde_json::json!({
            "operation": if name == "office_recalculate" { "recalculate" } else { "convert" },
            "input": input,
            "output": output,
        });
        if let Some(sheet) = args.get("sheet") {
            request["sheet"] = sheet.clone();
        }
        let rendered = crate::document::office_engine::run(module, &request)?;
        crate::document::office_engine::read_output(&output)?;
        rendered
    };
    Ok(present(name, &input, &value))
}

fn present(name: &str, input: &str, value: &Value) -> ToolResult {
    let missing = value
        .get("missingFonts")
        .and_then(Value::as_array)
        .map(|fonts| {
            fonts
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let fonts = if missing.is_empty() {
        String::new()
    } else {
        format!("\nFonts not installed and substituted: {missing}.")
    };
    let text = if name == "office_render" {
        let images = value
            .get("images")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let count = images.len();
        let page_count = value.get("pageCount").and_then(Value::as_u64).unwrap_or(0);
        let dpi = value.get("dpi").and_then(Value::as_u64).unwrap_or(144);
        let mut lines = vec![format!(
            "Rendered {count} image{} of {input} ({page_count} in the document) at {dpi} DPI.{fonts}",
            if count == 1 { "" } else { "s" }
        )];
        for image in images {
            let width = image.get("width").and_then(Value::as_u64).unwrap_or(0);
            let height = image.get("height").and_then(Value::as_u64).unwrap_or(0);
            let place = if let Some(page) = image.get("page").and_then(Value::as_u64) {
                format!("Page {page}")
            } else if let Some(sheet) = image.get("sheet").and_then(Value::as_str) {
                format!("Sheet \"{sheet}\"")
            } else {
                "Image".to_owned()
            };
            let path = image.get("path").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("{place}: {width}x{height} px ({path})"));
        }
        lines.join("\n")
    } else {
        let verb = if name == "office_recalculate" {
            "Recalculated"
        } else {
            "Converted"
        };
        let format = value
            .get("output")
            .and_then(Value::as_str)
            .and_then(|path| path.rsplit_once('.').map(|(_, extension)| extension))
            .unwrap_or("");
        let file = value.get("output").and_then(Value::as_str).unwrap_or("");
        let bytes = std::fs::metadata(file).map(|meta| meta.len()).unwrap_or(0);
        let pages = value
            .get("pageCount")
            .and_then(Value::as_u64)
            .map(|count| format!(", {count} page{}", if count == 1 { "" } else { "s" }))
            .unwrap_or_default();
        format!(
            "{verb} {input} to {format} ({bytes} bytes{pages}): {file}\nCopy this temporary file to its destination with the shell now; it may be deleted after a retention period or to free space, and is deleted when this conversation ends.{fonts}"
        )
    };
    ToolResult {
        content: vec![crate::llm::ContentBlock::Text { text }],
        value: Some(crate::core::tools::ToolValue::Json(value.clone())),
        is_error: false,
    }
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
        let crate::llm::ContentBlock::Text { text } = &result.content[0] else {
            panic!("office result should be text");
        };
        if crate::document::office_engine::locate().is_none() {
            assert!(result.is_error);
            assert!(text.contains("code=no_renderer"));
        } else {
            assert!(result.is_error || text.contains("Rendered "));
        }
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
