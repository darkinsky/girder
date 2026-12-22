//! The Office conversion process.
//!
//! Upstream renders through `@deepseek-ai/libreoffice-kit` and refuses to search the system for
//! LibreOffice. This module does the same: Node is asked to resolve that package, and a missing
//! package or a missing `node` is `unavailable`. A located kit is imported and asked to render,
//! convert, or recalculate. System `soffice` is never consulted. `GIRDER_OFFICE_KIT` may name a
//! module file for tests and local overrides; an incomplete install still refuses rather than
//! falling back to a system converter.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const RESULT_PREFIX: &str = "GIRDER_OFFICE ";
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// Default conversion deadline, matching upstream `timeoutMs`.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
/// Default authorized source cap, matching upstream `maxInputBytes`.
pub const DEFAULT_MAX_INPUT_BYTES: u64 = 50 * 1024 * 1024;
/// Default complete output cap, matching upstream `maxOutputBytes`.
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 100 * 1024 * 1024;

const PNG_SIGNATURE: &[u8] = &[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

/// Why a kit call did not produce a document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineError {
    /// Stable lowercase kit code.
    pub code: &'static str,
    /// What the caller can show.
    pub message: String,
}

/// Limits passed through to LibreOffice Kit.
#[derive(Clone, Debug)]
pub struct KitLimits {
    /// Conversion deadline.
    pub timeout: Duration,
    /// Maximum source bytes.
    pub max_input_bytes: u64,
    /// Maximum complete output bytes.
    pub max_output_bytes: u64,
    /// PDF export image resolution.
    pub max_image_resolution: u32,
    /// Maximum OOXML ZIP entries.
    pub max_archive_entries: u32,
    /// Maximum declared uncompressed OOXML bytes.
    pub max_uncompressed_bytes: u64,
    /// Maximum physical font files indexed by each converter.
    pub max_font_files: u32,
    /// Maximum individual font-file bytes.
    pub max_font_file_bytes: u64,
    /// Maximum original font bytes loaded for a conversion.
    pub max_loaded_font_bytes: u64,
    /// Absolute font roots; omission uses the kit's platform defaults.
    pub font_directories: Option<Vec<String>>,
    /// Ordered font-family preference groups; omission retains the kit defaults.
    pub font_fallbacks: Option<Vec<Vec<String>>>,
}

impl Default for KitLimits {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_input_bytes: DEFAULT_MAX_INPUT_BYTES,
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            max_image_resolution: 192,
            max_archive_entries: 10_000,
            max_uncompressed_bytes: 250 * 1024 * 1024,
            max_font_files: 20_000,
            max_font_file_bytes: 256 * 1024 * 1024,
            max_loaded_font_bytes: 512 * 1024 * 1024,
            font_directories: None,
            font_fallbacks: None,
        }
    }
}

impl KitLimits {
    /// Defaults overlaid with optional font configuration from the environment.
    #[must_use]
    pub fn configured() -> Self {
        let mut limits = Self::default();
        if let Ok(raw) = std::env::var("GIRDER_OFFICE_FONT_DIRECTORIES")
            && let Ok(value) = serde_json::from_str::<Vec<String>>(&raw)
        {
            limits.font_directories = Some(value);
        }
        if let Ok(raw) = std::env::var("GIRDER_OFFICE_FONT_FALLBACKS")
            && let Ok(value) = serde_json::from_str::<Vec<Vec<String>>>(&raw)
        {
            limits.font_fallbacks = Some(value);
        }
        limits
    }
}

/// The kit module this process will import, if one can be resolved.
///
/// `GIRDER_OFFICE_KIT` names a module file and wins over the package lookup. A successful package
/// lookup is reused; a missing kit is not retained, so the next request locates Kit again.
#[must_use]
pub fn locate() -> Option<PathBuf> {
    if let Some(path) = test_kit_override() {
        return path.is_file().then_some(path);
    }
    if let Some(path) = std::env::var_os("GIRDER_OFFICE_KIT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
        return None;
    }
    if let Some(path) = located_kit()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        && path.is_file()
    {
        return Some(path);
    }
    let found = resolve_package();
    if let Some(path) = &found {
        *located_kit()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path.clone());
    }
    found
}

fn located_kit() -> &'static Mutex<Option<PathBuf>> {
    static SLOT: std::sync::OnceLock<Mutex<Option<PathBuf>>> = std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Runs one kit operation and returns the JSON line the worker printed.
///
/// # Errors
///
/// [`EngineError`] when Node is missing, the worker times out, the caller cancelled, or the kit
/// reports a failure.
pub fn run(module: &Path, request: &Value) -> Result<Value, EngineError> {
    run_with_cancel(module, request, &KitLimits::default(), None)
}

/// [`run`] with explicit limits and cancellation.
///
/// # Errors
///
/// [`EngineError`] when Node is missing, the worker times out, the caller cancelled, or the kit
/// reports a failure.
pub fn run_with_cancel(
    module: &Path,
    request: &Value,
    limits: &KitLimits,
    cancel: Option<&CancellationToken>,
) -> Result<Value, EngineError> {
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(cancelled());
    }
    let script = worker_script();
    let mut command = Command::new("node");
    command
        .arg("--input-type=module")
        .arg("-e")
        .arg(script)
        .env("GIRDER_OFFICE_MODULE", module)
        .env("GIRDER_OFFICE_LIMITS", limits_json(limits).to_string())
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
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(cancelled());
        }
        if started.elapsed() > limits.timeout {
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
    if code == "no_renderer"
        || code == "unavailable"
        || code == "MODULE_NOT_FOUND"
        || message.contains("incomplete")
    {
        return Err(missing(&message));
    }
    Err(EngineError {
        code: leak_code(code),
        message,
    })
}

/// A private directory the kit can fill. The caller deletes it after reading outputs.
#[must_use]
pub fn scratch_dir() -> PathBuf {
    static TICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "girder-office-{}-{}-{}",
        std::process::id(),
        crate::now_millis(),
        TICK.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    let _ = builder.create(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir
}

/// Writes a kit source file with owner-only permissions.
///
/// # Errors
///
/// [`EngineError`] when the file cannot be created.
pub fn write_scratch_source(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|error| EngineError {
        code: "failed",
        message: error.to_string(),
    })?;
    file.write_all(bytes).map_err(|error| EngineError {
        code: "failed",
        message: error.to_string(),
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(
            |error| EngineError {
                code: "failed",
                message: error.to_string(),
            },
        )?;
    }
    Ok(())
}

/// Reads an authorized source with a hard cap of `max_bytes + 1`.
///
/// A size that stays over the cap is `input-too-large`. A version or identity change is
/// `source-changed`. The extra sentinel byte keeps a file that grows during the read from
/// loading unbounded bytes.
///
/// # Errors
///
/// [`EngineError`] with `source-changed` or `input-too-large`.
pub fn read_authorized_bytes(
    path: &Path,
    expected_version: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), EngineError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| source_changed())?;
    if metadata.file_type().is_symlink()
        || !metadata.is_file()
        || source_version(&metadata) != expected_version
    {
        return Err(source_changed());
    }
    if metadata.len() > max_bytes {
        return Err(input_too_large());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| source_changed())?;
    let mut bytes = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|_| source_changed())?;
    let after = std::fs::symlink_metadata(path).map_err(|_| source_changed())?;
    if after.file_type().is_symlink()
        || !after.is_file()
        || source_version(&after) != expected_version
    {
        return Err(source_changed());
    }
    if bytes.len() as u64 > max_bytes {
        return Err(input_too_large());
    }
    Ok((bytes, expected_version.to_owned()))
}

fn source_changed() -> EngineError {
    EngineError {
        code: "source-changed",
        message: "The source changed.".to_owned(),
    }
}

fn input_too_large() -> EngineError {
    EngineError {
        code: "input-too-large",
        message: "The source exceeds the reserved byte capacity.".to_owned(),
    }
}

fn source_version(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!("{}:{modified}", metadata.len())
}

/// Deletes a scratch directory created by [`scratch_dir`].
pub fn clean_scratch(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

/// Reads a kit output file, refusing anything larger than the render budget.
///
/// # Errors
///
/// [`EngineError`] when the file is missing, unreadable, not a regular file, or over the budget.
pub fn read_output(path: &Path) -> Result<Vec<u8>, EngineError> {
    read_output_limited(path, DEFAULT_MAX_OUTPUT_BYTES)
}

/// [`read_output`] with an explicit byte cap.
///
/// # Errors
///
/// [`EngineError`] when the file is missing, unreadable, not a regular file, or over the budget.
pub fn read_output_limited(path: &Path, limit: u64) -> Result<Vec<u8>, EngineError> {
    let entry = std::fs::symlink_metadata(path).map_err(|_| EngineError {
        code: "invalid-output",
        message: "the converter output could not be read".to_owned(),
    })?;
    if !entry.file_type().is_file() {
        return Err(EngineError {
            code: "invalid-output",
            message: "The converter output is not a regular file.".to_owned(),
        });
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path).map_err(|_| EngineError {
        code: "invalid-output",
        message: "the converter output could not be read".to_owned(),
    })?;
    let info = file.metadata().map_err(|_| EngineError {
        code: "invalid-output",
        message: "the converter output could not be read".to_owned(),
    })?;
    if !info.is_file() {
        return Err(EngineError {
            code: "invalid-output",
            message: "The converter output is not a regular file.".to_owned(),
        });
    }
    if info.len() > limit {
        return Err(EngineError {
            code: "output-too-large",
            message: format!(
                "the converter output is {} bytes, above the {limit}-byte limit",
                info.len()
            ),
        });
    }
    let mut bytes = vec![0u8; usize::try_from(info.len()).unwrap_or(0).saturating_add(1)];
    let mut length = 0usize;
    while length < bytes.len() {
        match file.read(&mut bytes[length..]) {
            Ok(0) => break,
            Ok(read) => length += read,
            Err(_) => {
                return Err(EngineError {
                    code: "invalid-output",
                    message: "the converter output could not be read".to_owned(),
                });
            }
        }
    }
    if length as u64 > limit {
        return Err(EngineError {
            code: "output-too-large",
            message: "The converter output exceeds its byte limit.".to_owned(),
        });
    }
    if length as u64 != info.len() {
        return Err(EngineError {
            code: "invalid-output",
            message: "The converter output changed while it was read.".to_owned(),
        });
    }
    bytes.truncate(length);
    Ok(bytes)
}

/// Reads a complete PDF, refusing truncated or non-PDF output.
///
/// # Errors
///
/// [`EngineError`] when the file is not a complete PDF or exceeds `limit`.
pub fn read_pdf(path: &Path, limit: u64) -> Result<Vec<u8>, EngineError> {
    let pdf = read_output_limited(path, limit)?;
    if !is_complete_pdf(&pdf) {
        return Err(EngineError {
            code: "invalid-output",
            message: "The converter did not produce a complete PDF.".to_owned(),
        });
    }
    Ok(pdf)
}

/// Reads a PNG, refusing a non-PNG payload.
///
/// # Errors
///
/// [`EngineError`] when the file is not a PNG or exceeds `limit`.
pub fn read_png(path: &Path, limit: u64) -> Result<Vec<u8>, EngineError> {
    let png = read_output_limited(path, limit)?;
    if !png.starts_with(PNG_SIGNATURE) {
        return Err(EngineError {
            code: "invalid-output",
            message: "The converter did not produce a PNG image.".to_owned(),
        });
    }
    Ok(png)
}

/// Whether `path` stays inside `directory`.
#[must_use]
pub fn within_directory(directory: &Path, path: &Path) -> bool {
    let Ok(root) = directory.canonicalize() else {
        return false;
    };
    let Ok(candidate) = path.canonicalize() else {
        return false;
    };
    candidate.starts_with(&root)
}

/// `%PDF-x.y` header and a trailing `%%EOF`.
#[must_use]
pub fn is_complete_pdf(bytes: &[u8]) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    let header = std::str::from_utf8(&bytes[..8]).unwrap_or("");
    let complete_header = header.as_bytes().starts_with(b"%PDF-")
        && header.as_bytes()[5].is_ascii_digit()
        && header.as_bytes()[6] == b'.'
        && header.as_bytes()[7].is_ascii_digit();
    if !complete_header {
        return false;
    }
    let tail = if bytes.len() > 1024 {
        &bytes[bytes.len() - 1024..]
    } else {
        bytes
    };
    std::str::from_utf8(tail)
        .unwrap_or("")
        .trim_end()
        .ends_with("%%EOF")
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

fn limits_json(limits: &KitLimits) -> Value {
    let mut value = json!({
        "timeoutMs": limits.timeout.as_millis() as u64,
        "maxInputBytes": limits.max_input_bytes,
        "maxOutputBytes": limits.max_output_bytes,
        "maxImageResolution": limits.max_image_resolution,
        "maxArchiveEntries": limits.max_archive_entries,
        "maxUncompressedBytes": limits.max_uncompressed_bytes,
        "maxFontFiles": limits.max_font_files,
        "maxFontFileBytes": limits.max_font_file_bytes,
        "maxLoadedFontBytes": limits.max_loaded_font_bytes,
    });
    if let Some(directories) = &limits.font_directories {
        value["fontDirectories"] = json!(directories);
    }
    if let Some(fallbacks) = &limits.font_fallbacks {
        value["fontFallbacks"] = json!(fallbacks);
    }
    value
}

fn worker_script() -> &'static str {
    r#"
import { pathToFileURL } from 'node:url';
import { readFileSync, mkdirSync, lstatSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';
const modulePath = process.env.GIRDER_OFFICE_MODULE;
const request = JSON.parse(readFileSync(0, 'utf8'));
const limits = JSON.parse(process.env.GIRDER_OFFICE_LIMITS || '{}');
function unpackedPath(path) {
  return path.replace(/\.asar(?=[\\/]|$)/, '.asar.unpacked');
}
function createEnginePackageResolver(kitEntry) {
  const fromKit = createRequire(kitEntry);
  return (name) => {
    let manifest;
    try {
      manifest = fromKit.resolve(`${name}/package.json`);
    } catch (error) {
      if (error instanceof Error && 'code' in error && error.code === 'MODULE_NOT_FOUND') {
        const installed = (fromKit.resolve.paths(name) ?? []).some((directory) =>
          lstatSync(join(directory, name), { throwIfNoEntry: false }) !== undefined,
        );
        if (installed) {
          throw new Error(`Installed LibreOfficeKit package is incomplete: ${name}. Reinstall the package.`, { cause: error });
        }
      }
      throw error;
    }
    return name === '@deepseek-ai/libreoffice-kit-wasm' ? manifest : unpackedPath(manifest);
  };
}
let loaded;
try {
  loaded = await import(pathToFileURL(modulePath).href);
} catch (error) {
  console.log('GIRDER_OFFICE ' + JSON.stringify({ ok: false, code: 'unavailable', message: error instanceof Error ? error.message : String(error) }));
  process.exit(0);
}
if (typeof loaded.createConverter !== 'function') {
  console.log('GIRDER_OFFICE ' + JSON.stringify({ ok: false, code: 'unavailable', message: 'the kit module does not export createConverter' }));
  process.exit(0);
}
const converterOptions = {
  timeoutMs: limits.timeoutMs,
  maxInputBytes: limits.maxInputBytes,
  maxOutputBytes: limits.maxOutputBytes,
  maxImageResolution: limits.maxImageResolution,
  maxArchiveEntries: limits.maxArchiveEntries,
  maxUncompressedBytes: limits.maxUncompressedBytes,
  maxFontFiles: limits.maxFontFiles,
  maxFontFileBytes: limits.maxFontFileBytes,
  maxLoadedFontBytes: limits.maxLoadedFontBytes,
  resolveEnginePackage: createEnginePackageResolver(modulePath),
};
if (Array.isArray(limits.fontDirectories)) converterOptions.fontDirectories = limits.fontDirectories;
if (Array.isArray(limits.fontFallbacks)) converterOptions.fontFallbacks = limits.fontFallbacks;
const emit = (payload) => console.log('GIRDER_OFFICE ' + JSON.stringify(payload));
let converter;
try {
  converter = await loaded.createConverter(converterOptions);
} catch (error) {
  const code = error && typeof error === 'object' && 'code' in error ? String(error.code) : 'unavailable';
  emit({ ok: false, code, message: error instanceof Error ? error.message : String(error) });
  process.exit(0);
}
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
      maxPages: request.maxImages ?? 20,
      maxPixels: request.maxPixels ?? 8388608,
      maxDimension: request.maxDimension ?? 8192,
    });
    const images = (result.images ?? []).map((image) => ({
      path: image.path,
      width: image.width,
      height: image.height,
      page: image.page,
      sheet: image.sheet,
      range: image.range,
      bytes: image.byteLength,
      index: image.index,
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
"#
}

fn test_kit_slot() -> &'static std::sync::Mutex<Option<PathBuf>> {
    static SLOT: std::sync::OnceLock<std::sync::Mutex<Option<PathBuf>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| std::sync::Mutex::new(None))
}

fn test_kit_override() -> Option<PathBuf> {
    test_kit_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Overrides kit lookup for tests. `None` restores environment and package lookup.
pub fn set_test_kit(path: Option<PathBuf>) {
    *test_kit_slot()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = path;
}

fn missing(message: &str) -> EngineError {
    EngineError {
        code: "unavailable",
        message: message.to_owned(),
    }
}

fn cancelled() -> EngineError {
    EngineError {
        code: "failed",
        message: "Office conversion cancelled".to_owned(),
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
        "unavailable" => "unavailable",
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
    let path = file_url_to_path(out.trim())?;
    if incomplete_install(&path) {
        return None;
    }
    Some(path)
}

fn incomplete_install(entry: &Path) -> bool {
    let Some(package_dir) = entry
        .ancestors()
        .find(|path| path.ends_with("libreoffice-kit"))
    else {
        return false;
    };
    if !package_dir.exists() {
        return false;
    }
    let manifest = package_dir.join("package.json");
    !manifest.is_file()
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
    fn pdf_requires_header_and_eof() {
        assert!(is_complete_pdf(b"%PDF-1.4\n%%EOF\n"));
        assert!(!is_complete_pdf(b"%PDF-1.4\n"));
        assert!(!is_complete_pdf(b"%PDF-\n%%EOF\n"));
        assert!(!is_complete_pdf(b"not a pdf"));
    }

    fn require_node() {
        assert!(
            std::process::Command::new("node")
                .arg("--version")
                .output()
                .is_ok(),
            "node is required for Office kit tests"
        );
    }

    #[test]
    fn a_kit_that_renders_a_page_is_a_real_result() {
        require_node();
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
      writeFileSync(path, Buffer.from([0x89,0x50,0x4e,0x47,0x0d,0x0a,0x1a,0x0a]));
      return { images: [{ index: 0, path, width: 2, height: 3, page: 1, byteLength: 8 }], pageCount: 4, dpi: 144, missingFonts: [] };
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
        clean_scratch(&dir);
    }

    #[test]
    fn a_module_without_a_converter_is_unavailable() {
        require_node();
        let dir = scratch_dir();
        let module = dir.join("empty.mjs");
        std::fs::write(&module, "export const kit = 1;\n").expect("module");
        let error = run(&module, &json!({ "operation": "pdf" })).expect_err("missing converter");
        assert_eq!(error.code, "unavailable");
        clean_scratch(&dir);
    }

    #[test]
    fn output_symlink_is_refused() {
        let dir = scratch_dir();
        let target = dir.join("real.pdf");
        std::fs::write(&target, b"%PDF-1.4\n%%EOF\n").expect("pdf");
        let link = dir.join("linked.pdf");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let error = read_pdf(&link, DEFAULT_MAX_OUTPUT_BYTES).expect_err("symlink");
        assert_eq!(error.code, "invalid-output");
        clean_scratch(&dir);
    }

    #[test]
    fn non_png_output_is_refused() {
        let dir = scratch_dir();
        let path = dir.join("page.png");
        std::fs::write(&path, b"not a png").expect("png");
        let error = read_png(&path, DEFAULT_MAX_OUTPUT_BYTES).expect_err("non-png");
        assert_eq!(error.code, "invalid-output");
        clean_scratch(&dir);
    }

    #[test]
    fn incomplete_pdf_output_is_refused() {
        let dir = scratch_dir();
        let path = dir.join("out.pdf");
        std::fs::write(&path, b"%PDF-1.4\n").expect("pdf");
        let error = read_pdf(&path, DEFAULT_MAX_OUTPUT_BYTES).expect_err("incomplete");
        assert_eq!(error.code, "invalid-output");
        clean_scratch(&dir);
    }

    #[test]
    fn incomplete_kit_does_not_call_system_soffice() {
        require_node();
        let dir = scratch_dir();
        let module = dir.join("kit.mjs");
        std::fs::write(
            &module,
            r#"
export async function createConverter(options) {
  options.resolveEnginePackage('@deepseek-ai/libreoffice-kit-linux-x64');
  return { async render() { return { missingFonts: [] }; } };
}
"#,
        )
        .expect("kit");
        let engine = dir
            .join("node_modules")
            .join("@deepseek-ai")
            .join("libreoffice-kit-linux-x64");
        std::fs::create_dir_all(&engine).expect("incomplete engine");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let marker = dir.join("soffice-called");
        let soffice = bin.join("soffice");
        std::fs::write(
            &soffice,
            format!("#!/bin/sh\necho called > '{}'\n", marker.display()),
        )
        .expect("soffice");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&soffice).expect("meta").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&soffice, permissions).expect("chmod");
        }
        let error = run(
            &module,
            &json!({ "operation": "pdf", "input": "a.docx", "output": dir.join("out.pdf") }),
        )
        .expect_err("incomplete");
        assert_eq!(error.code, "unavailable");
        assert!(
            !marker.exists(),
            "incomplete kit must not fall back to soffice"
        );
        clean_scratch(&dir);
    }

    #[test]
    fn missing_engine_package_stays_module_not_found() {
        require_node();
        let dir = scratch_dir();
        let module = dir.join("kit.mjs");
        std::fs::write(
            &module,
            r#"
export async function createConverter(options) {
  try {
    options.resolveEnginePackage('@deepseek-ai/libreoffice-kit-linux-x64');
  } catch (error) {
    const code = error && typeof error === 'object' && 'code' in error ? String(error.code) : '';
    throw Object.assign(new Error(code + ':' + (error instanceof Error ? error.message : String(error))), { code: code || 'failed' });
  }
  return { async render() { return { missingFonts: [] }; } };
}
"#,
        )
        .expect("kit");
        let error = run(&module, &json!({ "operation": "pdf" })).expect_err("missing engine");
        assert_eq!(error.code, "unavailable");
        assert!(
            error.message.contains("MODULE_NOT_FOUND") || error.message.contains("Cannot find"),
            "{}",
            error.message
        );
        clean_scratch(&dir);
    }

    #[test]
    fn scratch_dir_and_source_are_owner_only() {
        let dir = scratch_dir();
        let source = dir.join("source.docx");
        write_scratch_source(&source, b"docx").expect("source");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).expect("dir").permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(&source)
                .expect("file")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }
        clean_scratch(&dir);
    }

    #[test]
    fn bounded_read_classifies_oversize_and_growth() {
        let dir = scratch_dir();
        let path = dir.join("source.docx");
        std::fs::write(&path, b"abcd").expect("source");
        let version = source_version(&std::fs::symlink_metadata(&path).expect("stat"));
        let oversize = read_authorized_bytes(&path, &version, 3).expect_err("oversize");
        assert_eq!(oversize.code, "input-too-large");
        std::fs::write(&path, b"abcdef").expect("grow");
        let grown = read_authorized_bytes(&path, &version, 3).expect_err("grown");
        assert_eq!(grown.code, "source-changed");
        clean_scratch(&dir);
    }
}
