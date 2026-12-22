//! Envd Connect/HTTP client used by the E2B adapters.
//!
//! REST + envd is the allowed transport. Observable Host contracts match the retired
//! `@deepseek-ai/dsh-e2b` SDK surface: files, filesystem RPCs, and `process.Process/*`.

use futures::StreamExt;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{E2BError, Runtime, SandboxInfo};

/// Connect unary-request envelope: 1 flag byte + 4-byte big-endian length + JSON.
#[must_use]
pub fn encode_connect_unary_request(body: &Value) -> Vec<u8> {
    let json = serde_json::to_vec(body).unwrap_or_default();
    let mut out = Vec::with_capacity(5 + json.len());
    out.push(0);
    let len = u32::try_from(json.len()).unwrap_or(0);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&json);
    out
}

/// Parses Connect-framed JSON messages from an envd response body.
#[must_use]
pub fn parse_connect_json_messages(bytes: &[u8]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        offset += 1;
        let len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        offset += 4;
        if offset + len > bytes.len() {
            break;
        }
        let chunk = &bytes[offset..offset + len];
        offset += len;
        if let Ok(value) = serde_json::from_slice::<Value>(chunk) {
            out.push(value);
        }
    }
    if out.is_empty()
        && let Ok(value) = serde_json::from_slice::<Value>(bytes)
    {
        out.push(value);
    }
    out
}

/// One completed envd command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandResult {
    /// Process exit code when published.
    pub exit_code: Option<i32>,
    /// Captured stdout (decoded as UTF-8 lossy when the transport is raw).
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Raw stdout bytes when the caller needs them.
    pub stdout_bytes: Vec<u8>,
}

impl CommandResult {
    /// Whether the process reported success.
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// File metadata returned by envd `Stat` / `ListDir`.
#[derive(Clone, Debug, Default)]
pub struct EntryInfo {
    /// Base name.
    pub name: String,
    /// Absolute remote path.
    pub path: String,
    /// `file`, `dir`, or other.
    pub file_type: String,
    /// Size in bytes.
    pub size: u64,
    /// Unix mode bits.
    pub mode: u32,
    /// RFC3339 modified time when present.
    pub modified_time: Option<String>,
    /// Symlink target when the entry is a link.
    pub symlink_target: Option<String>,
    /// User metadata, including `dsh-version`.
    pub metadata: serde_json::Map<String, Value>,
}

impl EntryInfo {
    /// Parses one envd entry object.
    #[must_use]
    pub fn from_value(value: &Value) -> Self {
        let file_type = value
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| value.get("fileType").and_then(Value::as_str))
            .unwrap_or("")
            .to_ascii_lowercase();
        let metadata = value
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Self {
            name: value
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            path: value
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            file_type,
            size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
            mode: value
                .get("mode")
                .and_then(Value::as_u64)
                .map(|mode| mode as u32)
                .or_else(|| {
                    value
                        .get("permissions")
                        .and_then(Value::as_str)
                        .and_then(|text| u32::from_str_radix(text.trim_start_matches('0'), 8).ok())
                })
                .unwrap_or(0),
            modified_time: value
                .get("modifiedTime")
                .or_else(|| value.get("modified_time"))
                .and_then(|item| {
                    item.as_str()
                        .map(str::to_owned)
                        .or_else(|| item.as_i64().map(|n| n.to_string()))
                }),
            symlink_target: value
                .get("symlinkTarget")
                .or_else(|| value.get("symlink_target"))
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned),
            metadata,
        }
    }

    /// JSON facts used by the `e2b:<sha256>` version token.
    #[must_use]
    pub fn version_facts(&self) -> Value {
        json!([
            self.metadata
                .get("dsh-version")
                .cloned()
                .or_else(|| self.metadata.get("Dsh-Version").cloned())
                .unwrap_or(Value::Null),
            self.path,
            self.file_type,
            self.size,
            self.mode,
            self.modified_time,
            self.symlink_target,
        ])
    }
}

/// Unary Connect call.
pub async fn connect_unary(
    runtime: &Runtime,
    info: &SandboxInfo,
    service: &str,
    method: &str,
    body: Value,
) -> Result<Value, E2BError> {
    let url = format!("{}/{service}/{method}", runtime.envd_base(info));
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .json(&body);
    let response = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if status.as_u16() == 404 {
        return Err(E2BError::NotFound(text));
    }
    if !status.is_success() {
        if text.to_ascii_lowercase().contains("not found")
            || text.to_ascii_lowercase().contains("no such file")
        {
            return Err(E2BError::NotFound(text));
        }
        if text.to_ascii_lowercase().contains("permission denied")
            || text
                .to_ascii_lowercase()
                .contains("operation not permitted")
        {
            return Err(E2BError::PermissionDenied(text));
        }
        return Err(E2BError::Protocol(format!(
            "{service}/{method} failed ({status}): {text}"
        )));
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&text).map_err(|error| {
        E2BError::Protocol(format!("{service}/{method} decode: {error}; body={text}"))
    })
}

/// `filesystem.Filesystem/MakeDir`. Returns whether a new directory was created.
pub async fn make_dir(runtime: &Runtime, info: &SandboxInfo, path: &str) -> Result<bool, E2BError> {
    match connect_unary(
        runtime,
        info,
        "filesystem.Filesystem",
        "MakeDir",
        json!({ "path": path }),
    )
    .await
    {
        Ok(value) => Ok(value
            .get("created")
            .and_then(Value::as_bool)
            .unwrap_or(true)),
        Err(error) => Err(error),
    }
}

/// `filesystem.Filesystem/Stat`.
pub async fn stat(
    runtime: &Runtime,
    info: &SandboxInfo,
    path: &str,
) -> Result<EntryInfo, E2BError> {
    let value = connect_unary(
        runtime,
        info,
        "filesystem.Filesystem",
        "Stat",
        json!({ "path": path }),
    )
    .await?;
    let entry = value.get("entry").unwrap_or(&value);
    Ok(EntryInfo::from_value(entry))
}

/// `filesystem.Filesystem/ListDir`.
pub async fn list_dir(
    runtime: &Runtime,
    info: &SandboxInfo,
    path: &str,
) -> Result<Vec<EntryInfo>, E2BError> {
    let value = connect_unary(
        runtime,
        info,
        "filesystem.Filesystem",
        "ListDir",
        json!({ "path": path }),
    )
    .await?;
    let entries = value
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(entries.iter().map(EntryInfo::from_value).collect())
}

/// `filesystem.Filesystem/Remove`.
pub async fn remove(runtime: &Runtime, info: &SandboxInfo, path: &str) -> Result<(), E2BError> {
    connect_unary(
        runtime,
        info,
        "filesystem.Filesystem",
        "Remove",
        json!({ "path": path }),
    )
    .await
    .map(|_| ())
}

/// `filesystem.Filesystem/Move`. No silent `mv` fallback.
pub async fn rename(
    runtime: &Runtime,
    info: &SandboxInfo,
    source: &str,
    destination: &str,
) -> Result<EntryInfo, E2BError> {
    let value = connect_unary(
        runtime,
        info,
        "filesystem.Filesystem",
        "Move",
        json!({ "source": source, "destination": destination }),
    )
    .await?;
    let entry = value.get("entry").unwrap_or(&value);
    let mut parsed = EntryInfo::from_value(entry);
    if parsed.path.is_empty() {
        parsed.path = destination.to_owned();
        parsed.name = destination
            .rsplit('/')
            .next()
            .unwrap_or(destination)
            .to_owned();
    }
    Ok(parsed)
}

/// `GET /files?path=`
pub async fn read_file(
    runtime: &Runtime,
    info: &SandboxInfo,
    path: &str,
) -> Result<Vec<u8>, E2BError> {
    let url = format!("{}/files", runtime.envd_base(info));
    let request = runtime.http().get(&url).query(&[("path", path)]);
    let response = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    let status = response.status();
    if status.as_u16() == 404 {
        return Err(E2BError::NotFound(path.to_owned()));
    }
    if status.as_u16() == 403 {
        return Err(E2BError::PermissionDenied(path.to_owned()));
    }
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        if text.to_ascii_lowercase().contains("permission denied") {
            return Err(E2BError::PermissionDenied(text));
        }
        return Err(E2BError::Protocol(format!(
            "read failed ({status}): {text}"
        )));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| E2BError::Transport(error.to_string()))
}

/// Streams `GET /files?path=` and visits each chunk. Returning `false` from `visit` drops the rest.
pub async fn read_file_stream<F>(
    runtime: &Runtime,
    info: &SandboxInfo,
    path: &str,
    cancel: Option<&CancellationToken>,
    mut visit: F,
) -> Result<(), E2BError>
where
    F: FnMut(&[u8]) -> Result<bool, E2BError>,
{
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Err(E2BError::Protocol("FS_ABORTED".to_owned()));
    }
    let url = format!("{}/files", runtime.envd_base(info));
    let request = runtime.http().get(&url).query(&[("path", path)]);
    let response = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    let status = response.status();
    if status.as_u16() == 404 {
        return Err(E2BError::NotFound(path.to_owned()));
    }
    if status.as_u16() == 403 {
        return Err(E2BError::PermissionDenied(path.to_owned()));
    }
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        if text.to_ascii_lowercase().contains("permission denied") {
            return Err(E2BError::PermissionDenied(text));
        }
        return Err(E2BError::Protocol(format!(
            "read failed ({status}): {text}"
        )));
    }
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(E2BError::Protocol("FS_ABORTED".to_owned()));
        }
        let chunk = chunk.map_err(|error| E2BError::Transport(error.to_string()))?;
        if !visit(&chunk)? {
            break;
        }
    }
    Ok(())
}

/// `POST /files?path=` with optional `dsh-version` metadata.
pub async fn write_file(
    runtime: &Runtime,
    info: &SandboxInfo,
    path: &str,
    content: &[u8],
    version_id: Option<&str>,
) -> Result<(), E2BError> {
    let url = format!("{}/files", runtime.envd_base(info));
    let mut request = runtime
        .http()
        .post(&url)
        .query(&[("path", path)])
        .header("Content-Type", "application/octet-stream");
    if let Some(version) = version_id {
        request = request.header("X-Metadata-dsh-version", version);
    }
    let response = runtime
        .envd_headers(request.body(content.to_vec()), info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if response.status().as_u16() == 403 {
        return Err(E2BError::PermissionDenied(path.to_owned()));
    }
    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        return Err(E2BError::Protocol(format!(
            "write failed ({status}): {text}"
        )));
    }
    Ok(())
}

/// Runs `/bin/bash -l -c` with the isolated control HOME.
pub async fn run_control(
    runtime: &Runtime,
    info: &SandboxInfo,
    command: &str,
    extra_envs: &[(String, String)],
) -> Result<CommandResult, E2BError> {
    let mut envs = super::e2b_control_envs(&[]);
    for (key, value) in extra_envs {
        if key != "HOME" {
            envs.insert(key.clone(), value.clone());
        }
    }
    start_process(
        runtime,
        info,
        "/bin/bash",
        &["-l".to_owned(), "-c".to_owned(), command.to_owned()],
        &envs,
        None,
        false,
        None,
    )
    .await
}

/// Starts a process and waits for the Start stream to finish.
pub async fn start_process(
    runtime: &Runtime,
    info: &SandboxInfo,
    cmd: &str,
    args: &[String],
    envs: &std::collections::HashMap<String, String>,
    cwd: Option<&str>,
    pty: bool,
    pty_size: Option<(u16, u16)>,
) -> Result<CommandResult, E2BError> {
    let env_map: serde_json::Map<String, Value> = envs
        .iter()
        .map(|(key, value)| (key.clone(), Value::String(value.clone())))
        .collect();
    let mut process = json!({
        "cmd": cmd,
        "args": args,
        "envs": env_map,
    });
    if let Some(cwd) = cwd {
        process["cwd"] = json!(cwd);
    }
    let mut body = json!({ "process": process });
    if pty {
        let (cols, rows) = pty_size.unwrap_or((80, 24));
        body["pty"] = json!({ "size": { "cols": cols, "rows": rows } });
    }
    let url = format!("{}/process.Process/Start", runtime.envd_base(info));
    let request = runtime
        .http()
        .post(&url)
        .header("Content-Type", "application/connect+json")
        .header("Connect-Protocol-Version", "1")
        .body(encode_connect_unary_request(&body));
    let response = runtime
        .envd_headers(request, info)
        .send()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| E2BError::Transport(error.to_string()))?;
    if !status.is_success() {
        return Err(E2BError::Protocol(format!(
            "process.Process/Start failed ({status}): {}",
            String::from_utf8_lossy(&bytes)
        )));
    }
    parse_process_stream(&bytes)
}

/// Parses a finished Start/Connect stream into a command result.
pub fn parse_process_stream(bytes: &[u8]) -> Result<CommandResult, E2BError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;
    for value in parse_connect_json_messages(bytes) {
        append_stream_bytes(&mut stdout, &value, "stdout");
        append_stream_bytes(&mut stderr, &value, "stderr");
        append_stream_bytes(&mut stdout, &value, "pty");
        if let Some(code) = extract_exit_code(&value) {
            exit_code = Some(code);
        }
    }
    if exit_code.is_none() && stdout.is_empty() && stderr.is_empty() && !bytes.is_empty() {
        let events = parse_connect_json_messages(bytes);
        if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
            append_stream_bytes(&mut stdout, &value, "stdout");
            append_stream_bytes(&mut stderr, &value, "stderr");
            exit_code = extract_exit_code(&value);
        } else if events.is_empty() {
            return Err(E2BError::Protocol(format!(
                "unrecognised process stream: {}",
                String::from_utf8_lossy(bytes)
            )));
        }
    }
    Ok(CommandResult {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        stdout_bytes: stdout,
    })
}

fn append_stream_bytes(out: &mut Vec<u8>, value: &Value, channel: &str) {
    let pointers = [
        format!("/event/data/{channel}"),
        format!("/event/{channel}"),
        format!("/{channel}"),
    ];
    for pointer in pointers {
        if let Some(text) = value.pointer(&pointer).and_then(Value::as_str) {
            out.extend_from_slice(&decode_connect_payload(text));
        }
    }
}

/// Decode a Connect JSON `bytes` field.
///
/// Protobuf JSON maps `bytes` to standard base64. Some local mocks still emit raw UTF-8; payloads
/// that are not canonical base64 stay as UTF-8 so a trailing newline cannot be mistaken for framing.
#[must_use]
pub fn decode_connect_payload(text: &str) -> Vec<u8> {
    if text.is_empty() {
        return Vec::new();
    }
    if let Some(bytes) = crate::e2b::decode_base64(text)
        && crate::e2b::encode_base64(&bytes) == text
    {
        return bytes;
    }
    text.as_bytes().to_vec()
}

fn extract_exit_code(value: &Value) -> Option<i32> {
    value
        .pointer("/event/end/exitCode")
        .or_else(|| value.pointer("/event/end/exit_code"))
        .or_else(|| value.pointer("/end/exitCode"))
        .or_else(|| value.get("exitCode"))
        .and_then(Value::as_i64)
        .map(|code| code as i32)
}

/// Extracts a pid from Start stream events.
#[must_use]
pub fn extract_pid(events: &[Value]) -> Option<i64> {
    for value in events {
        if let Some(pid) = value.get("pid").and_then(Value::as_i64) {
            return Some(pid);
        }
        if let Some(pid) = value
            .pointer("/event/start/pid")
            .and_then(Value::as_i64)
            .or_else(|| value.pointer("/process/pid").and_then(Value::as_i64))
        {
            return Some(pid);
        }
    }
    None
}
