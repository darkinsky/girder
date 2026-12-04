//! The Office conversion process.
//!
//! Upstream renders through `@deepseek-ai/libreoffice-kit` and refuses to search the system for
//! LibreOffice. This module does the same: Node is asked to resolve that package, and a missing
//! package or a missing `node` is `no_renderer`. A located kit is imported and asked to render,
//! convert, or recalculate. The model never gets an empty file in place of that refusal.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::Value;

const RESULT_PREFIX: &str = "GIRDER_OFFICE ";
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const RUN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OUTPUT_BYTES: u64 = 32 * 1024 * 1024;

/// Why a kit call did not produce a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError {
    /// Stable code. `no_renderer` means the kit itself is absent.
    pub code: &'static str,
    /// What the caller can show.
    pub message: String,
}

/// The kit module this process will import, if one can be resolved.
///
/// `GIRDER_OFFICE_KIT` names a module file and wins over the package lookup. The package lookup
/// is remembered for the process: a missing kit stays missing until restart, which is the same
/// lifetime as the render generation.
#[must_use]
pub fn locate() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("GIRDER_OFFICE_KIT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    static PACKAGE: OnceLock<Option<PathBuf>> = OnceLock::new();
    PACKAGE.get_or_init(resolve_package).clone()
}

/// Runs one kit operation and returns the JSON line the worker printed.
///
/// # Errors
///
/// [`EngineError`] when Node is missing, the worker times out, or the kit reports a failure.
pub fn run(module: &Path, request: &Value) -> Result<Value, EngineError> {
    let script = r#"
import { pathToFileURL } from 'node:url';
import { readFileSync, mkdirSync } from 'node:fs';
const modulePath = process.env.GIRDER_OFFICE_MODULE;
const request = JSON.parse(readFileSync(0, 'utf8'));
let loaded;
try {
  loaded = await import(pathToFileURL(modulePath).href);
} catch (error) {
  console.log('GIRDER_OFFICE ' + JSON.stringify({ ok: false, code: 'no_renderer', message: error instanceof Error ? error.message : String(error) }));
  process.exit(0);
}
if (typeof loaded.createConverter !== 'function') {
  console.log('GIRDER_OFFICE ' + JSON.stringify({ ok: false, code: 'no_renderer', message: 'the kit module does not export createConverter' }));
  process.exit(0);
}
const converter = await loaded.createConverter({});
const emit = (payload) => console.log('GIRDER_OFFICE ' + JSON.stringify(payload));
try {
  if (request.operation === 'images') {
    mkdirSync(request.outputDir, { recursive: true });
    const result = await converter.renderImages({
      inputPath: request.input,
      outputDir: request.outputDir,
      ...(request.pages ? { pages: request.pages } : {}),
      ...(request.sheet ? { sheet: request.sheet } : {}),
      ...(request.range ? { range: request.range } : {}),
      ...(request.dpi ? { dpi: request.dpi } : {}),
      maxPages: 20,
      maxPixels: 8388608,
      maxDimension: 8192,
    });
    const images = (result.images ?? []).map((image) => ({
      path: image.path,
      width: image.width,
      height: image.height,
      page: image.page,
      sheet: image.sheet,
      range: image.range,
      bytes: image.byteLength,
    }));
    emit({ ok: true, operation: 'render', pageCount: result.pageCount, dpi: result.dpi ?? request.dpi ?? 144, missingFonts: result.missingFonts ?? [], images });
  } else if (request.operation === 'pdf') {
    const result = await converter.render({ inputPath: request.input, outputPath: request.output });
    emit({ ok: true, operation: 'pdf', output: request.output, missingFonts: result.missingFonts ?? [] });
  } else if (request.operation === 'convert') {
    const result = await converter.convert({ inputPath: request.input, outputPath: request.output, ...(request.sheet ? { sheet: request.sheet } : {}) });
    emit({ ok: true, operation: 'convert', output: request.output, pageCount: result.pageCount, missingFonts: result.missingFonts ?? [] });
  } else if (request.operation === 'recalculate') {
    const result = await converter.recalculate({ inputPath: request.input, outputPath: request.output });
    emit({ ok: true, operation: 'recalculate', output: request.output, pageCount: result.pageCount, missingFonts: result.missingFonts ?? [] });
  } else {
    emit({ ok: false, code: 'invalid-request', message: 'unknown office operation' });
  }
} catch (error) {
  const code = error && typeof error === 'object' && 'code' in error ? String(error.code) : 'failed';
  emit({ ok: false, code, message: error instanceof Error ? error.message : String(error) });
}
"#;
    let mut command = Command::new("node");
    command
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .env("GIRDER_OFFICE_MODULE", module)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(missing("node is not installed"));
        }
        Err(error) => {
            return Err(EngineError {
                code: "failed",
                message: error.to_string(),
            });
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(request.to_string().as_bytes());
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let started = Instant::now();
    let status = loop {
        if started.elapsed() > RUN_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(EngineError {
                code: "timeout",
                message: "the Office kit exceeded its time limit".to_owned(),
            });
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => {
                return Err(EngineError {
                    code: "failed",
                    message: error.to_string(),
                });
            }
        }
    };
    let mut out = String::new();
    if let Some(mut pipe) = stdout {
        let _ = pipe.read_to_string(&mut out);
    }
    let mut err = String::new();
    if let Some(mut pipe) = stderr {
        let _ = pipe.read_to_string(&mut err);
    }
    let line = out
        .lines()
        .rev()
        .find(|line| line.starts_with(RESULT_PREFIX))
        .map(|line| line.trim_start_matches(RESULT_PREFIX));
    let Some(line) = line else {
        let detail = if err.trim().is_empty() {
            format!("the Office kit exited {status} without a result")
        } else {
            err.trim().to_owned()
        };
        return Err(EngineError {
            code: "failed",
            message: detail,
        });
    };
    let value: Value = serde_json::from_str(line).map_err(|error| EngineError {
        code: "invalid-output",
        message: error.to_string(),
    })?;
    if value.get("ok").and_then(Value::as_bool) == Some(true) {
        return Ok(value);
    }
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("failed");
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("LibreOffice conversion failed.")
        .to_owned();
    if code == "no_renderer" || code == "unavailable" {
        return Err(missing(&message));
    }
    Err(EngineError {
        code: leak_code(code),
        message,
    })
}

/// A private directory the kit can fill. The caller keeps the files it wants to report.
#[must_use]
pub fn scratch_dir() -> PathBuf {
    static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "girder-office-{}-{}-{}",
        std::process::id(),
        crate::now_millis(),
        TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Reads a kit output file, refusing anything larger than the render budget.
///
/// # Errors
///
/// [`EngineError`] when the file is missing, unreadable, or over the budget.
pub fn read_output(path: &Path) -> Result<Vec<u8>, EngineError> {
    let meta = std::fs::metadata(path).map_err(|_| EngineError {
        code: "invalid-output",
        message: "the converter output could not be read".to_owned(),
    })?;
    if meta.len() > MAX_OUTPUT_BYTES {
        return Err(EngineError {
            code: "output-too-large",
            message: format!(
                "the converter output is {} bytes, above the {MAX_OUTPUT_BYTES}-byte limit",
                meta.len()
            ),
        });
    }
    std::fs::read(path).map_err(|_| EngineError {
        code: "invalid-output",
        message: "the converter output could not be read".to_owned(),
    })
}

/// Encodes bytes as standard base64 so a JSON method can carry a PDF.
#[must_use]
pub fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index + 3 <= bytes.len() {
        let chunk = u32::from(bytes[index]) << 16
            | u32::from(bytes[index + 1]) << 8
            | u32::from(bytes[index + 2]);
        out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        out.push(TABLE[(chunk & 0x3f) as usize] as char);
        index += 3;
    }
    if index < bytes.len() {
        let remain = bytes.len() - index;
        let chunk = if remain == 1 {
            u32::from(bytes[index]) << 16
        } else {
            u32::from(bytes[index]) << 16 | u32::from(bytes[index + 1]) << 8
        };
        out.push(TABLE[((chunk >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((chunk >> 12) & 0x3f) as usize] as char);
        if remain == 1 {
            out.push('=');
        } else {
            out.push(TABLE[((chunk >> 6) & 0x3f) as usize] as char);
        }
        out.push('=');
    }
    out
}

fn missing(message: &str) -> EngineError {
    EngineError {
        code: "no_renderer",
        message: message.to_owned(),
    }
}

fn leak_code(code: &str) -> &'static str {
    match code {
        "input-too-large" => "input-too-large",
        "output-too-large" => "output-too-large",
        "invalid-document" => "invalid-document",
        "unsupported-format" => "unsupported-format",
        "invalid-request" => "invalid-request",
        "invalid-output" => "invalid-output",
        "timeout" => "timeout",
        "source-changed" => "source-changed",
        "busy" => "busy",
        _ => "failed",
    }
}

fn resolve_package() -> Option<PathBuf> {
    let script = r#"
try {
  const entry = import.meta.resolve('@deepseek-ai/libreoffice-kit');
  process.stdout.write(String(entry));
} catch {
  process.exit(2);
}
"#;
    let mut command = Command::new("node");
    command
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn().ok()?;
    let started = Instant::now();
    let status = loop {
        if started.elapsed() > PROBE_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => return None,
        }
    };
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    child.stdout.as_mut()?.read_to_string(&mut out).ok()?;
    file_url_to_path(out.trim())
}

fn file_url_to_path(entry: &str) -> Option<PathBuf> {
    let rest = entry.strip_prefix("file://")?;
    let path = urlencoding_decode(rest);
    let path = PathBuf::from(path);
    path.is_file().then_some(path)
}

fn urlencoding_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn base64_rounds_three_and_a_remainder() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }

    #[test]
    fn a_kit_that_renders_a_page_is_a_real_result() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = scratch_dir();
        let module = dir.join("kit.mjs");
        std::fs::write(
            &module,
            r#"
export async function createConverter() {
  return {
    async renderImages({ outputDir }) {
      const { writeFileSync } = await import('node:fs');
      const path = outputDir + '/page-1.png';
      writeFileSync(path, Buffer.from('png'));
      return { images: [{ index: 0, path, width: 2, height: 3, page: 1, byteLength: 3 }], pageCount: 4, dpi: 144, missingFonts: [] };
    },
  };
}
"#,
        )
        .expect("kit");
        let output = dir.join("images");
        let value = run(
            &module,
            &json!({
                "operation": "images",
                "input": "report.docx",
                "outputDir": output,
            }),
        )
        .expect("render");
        assert_eq!(value["ok"], true);
        assert_eq!(value["pageCount"], 4);
        assert_eq!(value["images"][0]["width"], 2);
        assert!(output.join("page-1.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_module_without_a_converter_is_no_renderer() {
        if std::process::Command::new("node")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = scratch_dir();
        let module = dir.join("empty.mjs");
        std::fs::write(&module, "export const kit = 1;\n").expect("module");
        let error = run(&module, &json!({ "operation": "pdf" })).expect_err("missing converter");
        assert_eq!(error.code, "no_renderer");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
