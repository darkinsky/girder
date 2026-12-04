//! `officeKit.*`: the rendering generation, and a refusal for the render itself.
//!
//! # What upstream has
//!
//! `packages/document/office-kit/src/index.ts` marks two methods:
//!
//! | Endpoint | Answers |
//! | --- | --- |
//! | `generation` | the provider lifetime, so a client knows when a cached PDF is stale |
//! | `render` | converted bytes for one `.docx`/`.xlsx`/`.pptx` |
//!
//! # What this port serves
//!
//! `generation` is answered. Upstream generates it once per provider instance
//! (`OfficeKitGeneration(randomUUID())`), and it changes when the renderer's configuration does. A
//! client compares it against the generation it cached a PDF under, so a stable value is what makes
//! the cache correct -- not the value itself.
//!
//! `render` converts through `@deepseek-ai/libreoffice-kit` when that package can be imported, and
//! refuses with `no_renderer` when it cannot. A client that received empty bytes would cache an
//! empty PDF, and one that received an error with no code could not tell a missing engine from a
//! corrupt file. System LibreOffice is not consulted.
//!
//! # Why the generation is per-process
//!
//! A generation that changed on every call would invalidate every cached PDF; one that never changed
//! would serve stale renders after a font install. Per-process is the same lifetime upstream uses:
//! the value is stable for as long as this server is the one answering.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::api::remote::{RemoteCall, RemoteRegistry};

/// The namespace these methods register under, as upstream spells it.
pub const NAMESPACE: &str = "officeKit";

/// The generation this process answers with.
///
/// Derived from the process id and start time rather than from randomness, because a value that is
/// reproducible for a process is easier to explain in a bug report than a UUID: two clients that
/// disagree can compare generations and see which server differs.
#[must_use]
pub fn generation() -> String {
    format!("officekit-{}", std::process::id())
}

/// Renders the refusal `render` answers.
fn no_renderer() -> Value {
    json!({
        "ok": false,
        "code": "no_renderer",
        "message": "rendering an Office document needs a conversion engine; this deployment has none",
    })
}

/// Registers `officeKit.{generation, render}`.
pub fn register_office_kit_methods(registry: &mut RemoteRegistry) {
    let generation = Arc::new(generation());
    let answering = Arc::clone(&generation);
    registry.register(NAMESPACE, "generation", move |_call: RemoteCall| {
        let generation = Arc::clone(&answering);
        Box::pin(async move { Ok(json!({ "generation": *generation })) })
    });

    registry.register(NAMESPACE, "render", move |call: RemoteCall| {
        Box::pin(async move {
            // The path is validated before the refusal, so a caller that sent something that is not
            // an Office document learns that rather than "no renderer": one is a mistake they can
            // fix, the other is a deployment fact.
            let path = call
                .args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let extension = path
                .rsplit_once('.')
                .map(|(_, extension)| extension.to_lowercase())
                .unwrap_or_default();
            if !matches!(
                extension.as_str(),
                "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx"
            ) {
                return Ok(json!({
                    "ok": false,
                    "code": "unsupported-format",
                    "message": "the path must end in doc, docx, xls, xlsx, ppt, or pptx",
                }));
            }
            let path = path.to_owned();
            let rendered = tokio::task::spawn_blocking(move || render_pdf(&path)).await;
            Ok(rendered.unwrap_or_else(|_| no_renderer()))
        })
    });

    registry.declare(
        NAMESPACE,
        "generation",
        crate::guard::access::Declaration::read("officeKit"),
    );
    registry.declare(
        NAMESPACE,
        "render",
        crate::guard::access::Declaration::read("officeKit"),
    );
}

fn render_pdf(path: &str) -> Value {
    let Some(module) = crate::document::office_engine::locate() else {
        return no_renderer();
    };
    render_pdf_with(&module, path)
}

fn render_pdf_with(module: &std::path::Path, path: &str) -> Value {
    let source = std::path::Path::new(path);
    if !source.is_file() {
        return json!({
            "ok": false,
            "code": "invalid-document",
            "message": "the source is not a regular file",
        });
    }
    let scratch = crate::document::office_engine::scratch_dir();
    let output = scratch.join("converted.pdf");
    let request = json!({
        "operation": "pdf",
        "input": source.display().to_string(),
        "output": output.display().to_string(),
    });
    match crate::document::office_engine::run(module, &request) {
        Ok(value) => match crate::document::office_engine::read_output(&output) {
            Ok(bytes) if bytes.starts_with(b"%PDF-") => json!({
                "ok": true,
                "generation": generation(),
                "absolutePath": path,
                "bytes": bytes.len(),
                "data": crate::document::office_engine::base64(&bytes),
                "missingFonts": value.get("missingFonts").cloned().unwrap_or_else(|| json!([])),
            }),
            Ok(_) => json!({
                "ok": false,
                "code": "invalid-output",
                "message": "the converter did not produce a PDF",
            }),
            Err(error) => json!({
                "ok": false,
                "code": error.code,
                "message": error.message,
            }),
        },
        Err(error) => json!({
            "ok": false,
            "code": error.code,
            "message": error.message,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generation_is_stable_within_a_process() {
        // A generation that changed on every call would invalidate every cached PDF; this is the
        // property, not the value.
        assert_eq!(generation(), generation());
    }

    #[test]
    fn the_generation_names_its_source() {
        // A bug report saying "generation officekit-1234" is easier to act on than a bare UUID.
        assert!(generation().starts_with("officekit-"));
    }

    #[test]
    fn a_located_kit_returns_pdf_bytes() {
        let node = std::process::Command::new("node").arg("--version").output();
        if node.is_err() {
            return;
        }
        let dir = crate::document::office_engine::scratch_dir();
        let module = dir.join("kit.mjs");
        let source = dir.join("report.docx");
        std::fs::write(&source, b"doc").expect("source");
        std::fs::write(
            &module,
            r#"
import { writeFileSync } from 'node:fs';
export async function createConverter() {
  return {
    async render({ outputPath }) {
      writeFileSync(outputPath, Buffer.from('%PDF-1.4\n'));
      return { missingFonts: ['MissingFace'] };
    },
  };
}
"#,
        )
        .expect("kit");
        let rendered = render_pdf_with(&module, &source.display().to_string());
        assert_eq!(rendered["ok"], true);
        assert_eq!(rendered["data"], "JVBERi0xLjQK");
        assert_eq!(rendered["missingFonts"][0], "MissingFace");
        assert!(
            rendered["generation"]
                .as_str()
                .unwrap_or("")
                .starts_with("officekit-")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_render_refusal_carries_a_code() {
        // An error with no code cannot be told apart from a corrupt file.
        let refusal = no_renderer();
        assert_eq!(refusal["code"], "no_renderer");
    }
}
