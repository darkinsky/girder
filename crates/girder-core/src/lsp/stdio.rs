//! Language servers discovered on `PATH` and spoken to over stdio.
//!
//! Each known server is registered only when its executable exists. A query starts that server
//! under the same workspace confinement as a shell command, so a host that cannot enforce
//! `workspace-write` refuses the query instead of running the server unconfined.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};

use super::{Answer, Location, LspError, Operation, Position, Provider, Range, Registry, Request};
use crate::core::scope::BoxFut;

struct Candidate {
    command: &'static str,
    args: &'static [&'static str],
    extensions: &'static [(&'static str, &'static str)],
}

const CANDIDATES: &[Candidate] = &[
    Candidate {
        command: "rust-analyzer",
        args: &[],
        extensions: &[("rs", "rust")],
    },
    Candidate {
        command: "gopls",
        args: &[],
        extensions: &[("go", "go")],
    },
    Candidate {
        command: "pyright-langserver",
        args: &["--stdio"],
        extensions: &[("py", "python"), ("pyi", "python")],
    },
    Candidate {
        command: "typescript-language-server",
        args: &["--stdio"],
        extensions: &[
            ("ts", "typescript"),
            ("tsx", "typescriptreact"),
            ("js", "javascript"),
            ("jsx", "javascriptreact"),
        ],
    },
    Candidate {
        command: "clangd",
        args: &[],
        extensions: &[
            ("c", "c"),
            ("h", "c"),
            ("cc", "cpp"),
            ("cpp", "cpp"),
            ("hpp", "cpp"),
        ],
    },
];

/// Registers every known language server whose program is on `PATH`.
///
/// When E2B is selected, discovery resolves each candidate on the sandbox `PATH`
/// and registers only servers whose program exists there.
#[must_use]
pub fn discover_registry(workspace: &Path) -> Registry {
    let registry = Registry::new();
    let remote = crate::e2b::host::current_world_blocking().is_some();
    for candidate in CANDIDATES {
        let present = if remote {
            crate::e2b::host::block_on(crate::e2b::tool_io::resolve_executable(candidate.command))
                .is_ok()
        } else {
            crate::shell::exec::has_program(candidate.command)
        };
        if !present {
            continue;
        }
        let provider = Arc::new(StdioServer::new(candidate, workspace));
        let _ = registry.register(provider);
    }
    registry
}

/// The candidate commands, for a test that supplies its own `PATH` check.
#[must_use]
pub fn commands_present(mut present: impl FnMut(&str) -> bool) -> Vec<&'static str> {
    CANDIDATES
        .iter()
        .filter(|candidate| present(candidate.command))
        .map(|candidate| candidate.command)
        .collect()
}

struct PooledClient {
    workspace: PathBuf,
    io: ClientIo,
    next_id: u64,
}

enum ClientIo {
    Local {
        child: Child,
        stdin: tokio::process::ChildStdin,
        stdout: tokio::process::ChildStdout,
    },
    Remote(crate::e2b::lsp_stdio::E2bStdio),
}

impl ClientIo {
    fn exited(&mut self) -> bool {
        match self {
            Self::Local { child, .. } => child.try_wait().ok().flatten().is_some(),
            Self::Remote(remote) => remote.finished(),
        }
    }
}

struct StdioServer {
    command: String,
    args: Vec<String>,
    extensions: Vec<String>,
    languages: Vec<(String, String)>,
    workspace: PathBuf,
    pool: Arc<tokio::sync::Mutex<Option<PooledClient>>>,
}

impl StdioServer {
    fn new(candidate: &Candidate, workspace: &Path) -> Self {
        Self {
            command: candidate.command.to_owned(),
            args: candidate.args.iter().map(|arg| (*arg).to_owned()).collect(),
            extensions: candidate
                .extensions
                .iter()
                .map(|(extension, _)| (*extension).to_owned())
                .collect(),
            languages: candidate
                .extensions
                .iter()
                .map(|(extension, language)| ((*extension).to_owned(), (*language).to_owned()))
                .collect(),
            workspace: workspace.to_path_buf(),
            pool: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    fn language(&self, path: &Path) -> &str {
        let extension = path.extension().and_then(|extension| extension.to_str());
        self.languages
            .iter()
            .find(|(served, _)| {
                extension.is_some_and(|extension| served.eq_ignore_ascii_case(extension))
            })
            .map(|(_, language)| language.as_str())
            .unwrap_or("plaintext")
    }
}

impl Provider for StdioServer {
    fn name(&self) -> &str {
        &self.command
    }

    fn extensions(&self) -> &[String] {
        &self.extensions
    }

    fn query(&self, request: Request) -> BoxFut<Result<Answer, LspError>> {
        let command = self.command.clone();
        let args = self.args.clone();
        let language = self.language(&request.path).to_owned();
        let workspace = if request.workspace_root.as_os_str().is_empty() {
            self.workspace.clone()
        } else {
            request.workspace_root.clone()
        };
        let pool = Arc::clone(&self.pool);
        Box::pin(async move {
            query_stdio_pooled(&pool, &command, &args, &workspace, &language, &request).await
        })
    }
}

async fn spawn_initialized_client(
    command: &str,
    args: &[String],
    workspace: &Path,
) -> Result<PooledClient, String> {
    let mut options = crate::shell::exec::ExecOptions::default();
    options.cwd = Some(workspace.to_path_buf());
    options.workspace = Some(workspace.to_path_buf());
    options.confine = Some(crate::shell::SandboxMode::WorkspaceWrite);
    let (program, launch_args) =
        crate::shell::exec::launch_argv(command, args, &options).map_err(|e| e.to_string())?;
    let mut io = if let Some(world) = crate::e2b::host::current_world_blocking() {
        let resolved = world
            .mount
            .subprocess
            .resolve_executable(command, None)
            .await
            .unwrap_or_else(|_| command.to_owned());
        let mut argv = vec![resolved];
        argv.extend(args.iter().cloned());
        let remote = crate::e2b::lsp_stdio::E2bStdio::spawn(
            Arc::clone(&world.mount.runtime),
            &argv,
            world.mount.runtime.cwd(),
        )
        .await
        .map_err(|error| error.to_string())?;
        ClientIo::Remote(remote)
    } else {
        let mut child = Command::new(program)
            .args(launch_args)
            .current_dir(workspace)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "the language server has no stdin".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "the language server has no stdout".to_owned())?;
        ClientIo::Local {
            child,
            stdin,
            stdout,
        }
    };
    let root = file_uri(workspace);
    write_message(
        &mut io,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": std::process::id(),
                "rootUri": root,
                "capabilities": {},
                "workspaceFolders": [{"uri": root, "name": "workspace"}]
            }
        }),
    )
    .await?;
    let _ = read_response(&mut io, 1).await?;
    write_message(
        &mut io,
        &json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
    )
    .await?;
    Ok(PooledClient {
        workspace: workspace.to_path_buf(),
        io,
        next_id: 2,
    })
}

async fn exchange_pooled(
    client: &mut PooledClient,
    language: &str,
    request: &Request,
) -> Result<Answer, String> {
    let path_uri = file_uri(&request.path);
    let text = if let Some(world) = crate::e2b::host::current_world_blocking() {
        world
            .mount
            .fs
            .read_text_path(&request.path.to_string_lossy())
            .await
            .unwrap_or_default()
    } else {
        std::fs::read_to_string(&request.path).unwrap_or_default()
    };
    let req_id = client.next_id;
    client.next_id += 1;
    write_message(
        &mut client.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": path_uri,
                    "languageId": language,
                    "version": req_id,
                    "text": text
                }
            }
        }),
    )
    .await?;
    write_message(
        &mut client.io,
        &json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": request.operation.method(),
            "params": {
                "textDocument": {"uri": path_uri},
                "position": {"line": request.position.line, "character": request.position.character},
                "context": {"includeDeclaration": true}
            }
        }),
    )
    .await?;
    let response = read_response(&mut client.io, req_id).await?;
    let _ = write_message(
        &mut client.io,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": {
                "textDocument": {"uri": path_uri}
            }
        }),
    )
    .await;
    Ok(decode_answer(request.operation, &response))
}

async fn query_stdio_pooled(
    pool: &tokio::sync::Mutex<Option<PooledClient>>,
    command: &str,
    args: &[String],
    workspace: &Path,
    language: &str,
    request: &Request,
) -> Result<Answer, LspError> {
    let name = command.to_owned();
    let mut guard = pool.lock().await;
    let needs_spawn = match guard.as_mut() {
        Some(client) if client.workspace == workspace => client.io.exited(),
        _ => true,
    };
    if needs_spawn {
        *guard = None;
        let client = tokio::time::timeout(
            Duration::from_secs(20),
            spawn_initialized_client(command, args, workspace),
        )
        .await
        .map_err(|_| LspError::Protocol {
            name: name.clone(),
            reason: "the language server did not initialize within 20s".to_owned(),
        })?
        .map_err(|reason| LspError::Protocol {
            name: name.clone(),
            reason,
        })?;
        *guard = Some(client);
    }
    let client = guard.as_mut().expect("client just initialized");
    let result = tokio::time::timeout(
        Duration::from_secs(20),
        exchange_pooled(client, language, request),
    )
    .await;
    match result {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(reason)) => {
            // Drop broken connection so the next query spawns a fresh server.
            *guard = None;
            Err(LspError::Protocol { name, reason })
        }
        Err(_) => {
            *guard = None;
            Err(LspError::Protocol {
                name,
                reason: "the language server did not answer within 20s".to_owned(),
            })
        }
    }
}

async fn write_message(io: &mut ClientIo, message: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(message).map_err(|error| error.to_string())?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    match io {
        ClientIo::Local { stdin, .. } => {
            stdin
                .write_all(header.as_bytes())
                .await
                .map_err(|error| error.to_string())?;
            stdin
                .write_all(&body)
                .await
                .map_err(|error| error.to_string())?;
        }
        ClientIo::Remote(remote) => {
            remote.write_all(header.as_bytes()).await?;
            remote.write_all(&body).await?;
        }
    }
    Ok(())
}

async fn read_response(io: &mut ClientIo, id: u64) -> Result<Value, String> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        match next_frame(&mut buffer, id)? {
            Frame::NeedMore => {}
            Frame::Response(result) => return Ok(result),
            Frame::ServerRequest(request_id) => {
                write_message(
                    io,
                    &json!({"jsonrpc": "2.0", "id": request_id, "result": null}),
                )
                .await?;
                continue;
            }
            Frame::Ignore => continue,
        }
        let read = match io {
            ClientIo::Local { stdout, .. } => stdout
                .read(&mut chunk)
                .await
                .map_err(|error| error.to_string())?,
            ClientIo::Remote(remote) => remote.read(&mut chunk).await?,
        };
        if read == 0 {
            return Err("the language server closed stdout".to_owned());
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

enum Frame {
    NeedMore,
    Response(Value),
    ServerRequest(Value),
    Ignore,
}

fn next_frame(buffer: &mut Vec<u8>, id: u64) -> Result<Frame, String> {
    let Some(header_end) = find_header_end(buffer) else {
        return Ok(Frame::NeedMore);
    };
    let header = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let length = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .ok_or_else(|| "a language-server frame has no Content-Length".to_owned())?;
    let body_start = header_end + 4;
    if buffer.len() < body_start + length {
        return Ok(Frame::NeedMore);
    }
    let body = buffer[body_start..body_start + length].to_vec();
    buffer.drain(..body_start + length);
    let message: Value = serde_json::from_slice(&body).map_err(|error| error.to_string())?;
    if message.get("method").is_some()
        && let Some(request_id) = message.get("id").cloned()
    {
        return Ok(Frame::ServerRequest(request_id));
    }
    if message.get("id").and_then(Value::as_u64) == Some(id) {
        if let Some(error) = message.get("error") {
            return Err(error.to_string());
        }
        return Ok(Frame::Response(
            message.get("result").cloned().unwrap_or(Value::Null),
        ));
    }
    Ok(Frame::Ignore)
}

fn take_message(buffer: &mut Vec<u8>, id: u64) -> Result<Option<Value>, String> {
    match next_frame(buffer, id)? {
        Frame::Response(result) => Ok(Some(result)),
        Frame::NeedMore | Frame::ServerRequest(_) | Frame::Ignore => Ok(None),
    }
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn decode_answer(operation: Operation, result: &Value) -> Answer {
    if result.is_null() {
        return Answer::Nothing;
    }
    if operation == Operation::Hover {
        let text = hover_text(result);
        return if text.trim().is_empty() {
            Answer::Nothing
        } else {
            Answer::Text(text)
        };
    }
    let locations = locations_of(result);
    if locations.is_empty() {
        Answer::Nothing
    } else {
        Answer::Locations(locations)
    }
}

fn hover_text(result: &Value) -> String {
    let contents = result.get("contents").unwrap_or(result);
    match contents {
        Value::String(text) => text.clone(),
        Value::Object(object) => object
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Object(object) => object
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn locations_of(result: &Value) -> Vec<Location> {
    match result {
        Value::Array(items) => items.iter().filter_map(location_of).collect(),
        Value::Object(_) => location_of(result).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn location_of(value: &Value) -> Option<Location> {
    let uri = value
        .get("uri")
        .or_else(|| value.get("targetUri"))
        .and_then(Value::as_str)?;
    let range = value.get("range").or_else(|| value.get("targetRange"))?;
    Some(Location {
        path: path_from_uri(uri),
        range: Range::new(position_of(&range["start"]), position_of(&range["end"])),
    })
}

fn position_of(value: &Value) -> Position {
    Position::new(
        u32::try_from(value.get("line").and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0),
        u32::try_from(value.get("character").and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0),
    )
}

fn path_from_uri(uri: &str) -> PathBuf {
    let rest = uri.strip_prefix("file://").unwrap_or(uri);
    PathBuf::from(rest)
}

fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.display().to_string().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(char::from(byte));
            }
            _ => uri.push_str(&format!("%{byte:02X}")),
        }
    }
    uri
}

/// Splits one stdio buffer the same way a live server exchange does.
#[must_use]
pub fn decode_result_frame(bytes: &[u8], id: u64) -> Option<Value> {
    let mut buffer = bytes.to_vec();
    take_message(&mut buffer, id).ok().flatten()
}
