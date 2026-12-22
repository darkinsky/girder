//! Local control-plane + envd mock for E2B Host tests.
//!
//! No network account is required. Remote POSIX paths are mapped under a temporary root so
//! file tools and bash share one sandbox world.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;

use serde_json::{Value, json};

/// Running mock server.
pub struct MockE2B {
    /// Base URL (`http://127.0.0.1:port`).
    pub url: String,
    root: PathBuf,
    state: Arc<Mutex<MockState>>,
}

struct MockState {
    next_id: u64,
    sandboxes: HashMap<String, SandboxWorld>,
    deleted: Vec<String>,
    last_create: Option<Value>,
    fail_connect: bool,
    fail_chmod: bool,
    sticky_pty: bool,
    delay_create_ms: u64,
    runtime_root_kind: RuntimeRootKind,
}

#[derive(Clone, Copy)]
enum RuntimeRootKind {
    Directory,
    File,
    Symlink,
}

struct SandboxWorld {
    alive: bool,
}

impl MockE2B {
    /// Starts the mock on an ephemeral loopback port.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let root = mock_root(addr.port());
        std::fs::create_dir_all(&root).expect("mock root");
        let state = Arc::new(Mutex::new(MockState {
            next_id: 1,
            sandboxes: HashMap::new(),
            deleted: Vec::new(),
            last_create: None,
            fail_connect: false,
            fail_chmod: false,
            sticky_pty: false,
            delay_create_ms: 0,
            runtime_root_kind: RuntimeRootKind::Directory,
        }));
        let thread_state = Arc::clone(&state);
        let thread_root = root.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&thread_state);
                let root = thread_root.clone();
                thread::spawn(move || {
                    let _ = handle_client(stream, state, root);
                });
            }
        });
        Self {
            url: format!("http://{addr}"),
            root,
            state,
        }
    }

    /// Makes `{cwd}/.dsh-e2b` a regular file on the next setup.
    pub fn reject_runtime_root_file(&self) {
        self.state.lock().expect("lock").runtime_root_kind = RuntimeRootKind::File;
    }

    /// Makes `{cwd}/.dsh-e2b` a symlink on the next setup.
    pub fn reject_runtime_root_symlink(&self) {
        self.state.lock().expect("lock").runtime_root_kind = RuntimeRootKind::Symlink;
    }

    /// Next `process.Process/Connect` fails.
    pub fn fail_next_connect(&self) {
        self.state.lock().expect("lock").fail_connect = true;
    }

    /// Subsequent `chmod` control commands exit non-zero.
    pub fn fail_chmod(&self) {
        self.state.lock().expect("lock").fail_chmod = true;
    }

    /// Ignore PTY kill/signal so cleanup cannot prove the session is gone.
    pub fn stick_pty_cleanup(&self) {
        self.state.lock().expect("lock").sticky_pty = true;
    }

    /// Delay the next create-sandbox response.
    pub fn delay_create(&self, delay_ms: u64) {
        self.state.lock().expect("lock").delay_create_ms = delay_ms;
    }

    /// Last create-sandbox JSON body.
    #[must_use]
    pub fn last_create(&self) -> Option<Value> {
        self.state.lock().expect("lock").last_create.clone()
    }

    /// Whether `id` was deleted.
    #[must_use]
    pub fn was_deleted(&self, id: &str) -> bool {
        self.state
            .lock()
            .expect("lock")
            .deleted
            .iter()
            .any(|item| item == id)
    }

    /// Live sandbox ids.
    #[must_use]
    pub fn live_ids(&self) -> Vec<String> {
        self.state
            .lock()
            .expect("lock")
            .sandboxes
            .iter()
            .filter(|(_, world)| world.alive)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Host path for a remote POSIX path.
    #[must_use]
    pub fn local_path(&self, remote: &str) -> PathBuf {
        map_path(&self.root, remote)
    }
}

impl Drop for MockE2B {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn mock_root(port: u16) -> PathBuf {
    let candidates = [
        std::env::var("CARGO_TARGET_DIR").ok().map(PathBuf::from),
        Some(PathBuf::from("/data/workspace/github/girder/target")),
        Some(PathBuf::from("target")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if std::fs::create_dir_all(&candidate).is_ok() {
            return candidate.join(format!("girder-e2b-mock-{}-{}", std::process::id(), port));
        }
    }
    PathBuf::from("/data/workspace/github/girder/target").join(format!(
        "girder-e2b-mock-{}-{}",
        std::process::id(),
        port
    ))
}

fn map_path(root: &Path, remote: &str) -> PathBuf {
    let trimmed = remote.trim_start_matches('/');
    if trimmed.is_empty() {
        root.to_path_buf()
    } else {
        root.join(trimmed)
    }
}

fn handle_client(
    mut stream: TcpStream,
    state: Arc<Mutex<MockState>>,
    root: PathBuf,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(header_end) = find_header_end(&buf) {
            let header = String::from_utf8_lossy(&buf[..header_end]).into_owned();
            let content_length = header_content_length(&header);
            let total = header_end + 4 + content_length;
            while buf.len() < total {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[header_end + 4..std::cmp::min(buf.len(), total)].to_vec();
            let (method, path) = request_line(&header);
            if method == "POST" && path.ends_with("/Start") {
                let json_body = decode_connect(&body);
                let pty = json_body.get("pty").is_some();
                let wants_stdin = json_body
                    .get("stdin")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if !pty && !wants_stdin {
                    return write_start_process(&mut stream, &json_body, &state, &root);
                }
            }
            let response = dispatch(&header, &body, &state, &root);
            stream.write_all(&response)?;
            return Ok(());
        }
        if buf.len() > 8 * 1024 * 1024 {
            return Ok(());
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn header_content_length(header: &str) -> usize {
    for line in header.lines() {
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            return value.trim().parse().unwrap_or(0);
        }
    }
    0
}

fn request_line(header: &str) -> (&str, &str) {
    let mut parts = header.lines().next().unwrap_or("").split_whitespace();
    (parts.next().unwrap_or(""), parts.next().unwrap_or(""))
}

fn header_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{}:", name.to_ascii_lowercase());
    for line in header.lines() {
        if line.to_ascii_lowercase().starts_with(&needle) {
            return Some(
                line.split_once(':')
                    .map(|(_, value)| value.trim())
                    .unwrap_or(""),
            );
        }
    }
    None
}

fn dispatch(header: &str, body: &[u8], state: &Arc<Mutex<MockState>>, root: &Path) -> Vec<u8> {
    let (method, path) = request_line(header);
    if method == "POST" && path.starts_with("/v2/sandboxes") {
        return create_sandbox(body, state, root);
    }
    if method == "DELETE" && path.starts_with("/sandboxes/") {
        let id = path.trim_start_matches("/sandboxes/");
        return delete_sandbox(id, state);
    }
    if method == "GET" && (path == "/files" || path.starts_with("/files?")) {
        let remote = query_path(path);
        return read_file(&remote, root);
    }
    if method == "POST" && (path == "/files" || path.starts_with("/files?")) {
        let remote = query_path(path);
        let version = header_value(header, "X-Metadata-dsh-version").map(str::to_owned);
        return write_file(&remote, body, version.as_deref(), root);
    }
    if path.contains("/filesystem.Filesystem/") {
        return filesystem_rpc(path, body, root);
    }
    if path.contains("/process.Process/") {
        return process_rpc(path, header, body, state, root);
    }
    http_response(404, "text/plain", b"not found")
}

fn query_path(path: &str) -> String {
    let raw = path
        .split("path=")
        .nth(1)
        .unwrap_or("")
        .split('&')
        .next()
        .unwrap_or("");
    percent_decode(raw)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = &input[index + 1..index + 3];
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn create_sandbox(body: &[u8], state: &Arc<Mutex<MockState>>, root: &Path) -> Vec<u8> {
    let delay_ms = state.lock().expect("lock").delay_create_ms;
    if delay_ms > 0 {
        thread::sleep(std::time::Duration::from_millis(delay_ms));
    }
    let parsed: Value = serde_json::from_slice(body).unwrap_or(json!({}));
    let mut guard = state.lock().expect("lock");
    let id = format!("sbx-{}", guard.next_id);
    guard.next_id += 1;
    guard.last_create = Some(parsed);
    guard
        .sandboxes
        .insert(id.clone(), SandboxWorld { alive: true });
    let kind = guard.runtime_root_kind;
    drop(guard);
    let _ = std::fs::create_dir_all(map_path(root, "/home"));
    let _ = std::fs::create_dir_all(map_path(root, "/home/user"));
    let cwd = map_path(root, "/home/user/workspace");
    let _ = std::fs::create_dir_all(&cwd);
    let runtime_root = cwd.join(".dsh-e2b");
    match kind {
        RuntimeRootKind::Directory => {
            let _ = std::fs::create_dir_all(&runtime_root);
        }
        RuntimeRootKind::File => {
            let _ = std::fs::write(&runtime_root, b"not-a-dir");
        }
        RuntimeRootKind::Symlink => {
            let target = root.join("symlink-target");
            let _ = std::fs::create_dir_all(&target);
            let _ = std::os::unix::fs::symlink(&target, &runtime_root);
        }
    }
    let payload = json!({
        "sandboxID": id,
        "clientID": "client",
        "templateID": "base",
        "envdVersion": "1",
        "envdAccessToken": "token",
    });
    http_json(200, &payload)
}

fn delete_sandbox(id: &str, state: &Arc<Mutex<MockState>>) -> Vec<u8> {
    let mut guard = state.lock().expect("lock");
    if let Some(world) = guard.sandboxes.get_mut(id) {
        world.alive = false;
        guard.deleted.push(id.to_owned());
        http_response(204, "text/plain", b"")
    } else {
        http_response(404, "text/plain", b"not found")
    }
}

fn read_file(remote: &str, root: &Path) -> Vec<u8> {
    let local = map_path(root, remote);
    match std::fs::read(&local) {
        Ok(bytes) => http_response(200, "application/octet-stream", &bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            http_response(404, "text/plain", b"not found")
        }
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            http_response(403, "text/plain", b"permission denied")
        }
        Err(error) => http_response(500, "text/plain", error.to_string().as_bytes()),
    }
}

fn write_file(remote: &str, body: &[u8], version: Option<&str>, root: &Path) -> Vec<u8> {
    let local = map_path(root, remote);
    if let Some(parent) = local.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if std::fs::write(&local, body).is_err() {
        return http_response(500, "text/plain", b"write failed");
    }
    if let Some(version) = version {
        let meta = local.with_extension("dsh-version");
        let _ = std::fs::write(meta, version);
        let sidecar = PathBuf::from(format!("{}.dsh-version", local.display()));
        let _ = std::fs::write(sidecar, version);
    }
    http_json(200, &json!({ "path": remote }))
}

fn filesystem_rpc(path: &str, body: &[u8], root: &Path) -> Vec<u8> {
    let parsed: Value = serde_json::from_slice(body).unwrap_or(json!({}));
    if path.ends_with("/MakeDir") {
        let remote = parsed.get("path").and_then(Value::as_str).unwrap_or("");
        let local = map_path(root, remote);
        let created = !local.exists();
        let _ = std::fs::create_dir_all(&local);
        return http_json(200, &json!({ "created": created }));
    }
    if path.ends_with("/Stat") {
        let remote = parsed.get("path").and_then(Value::as_str).unwrap_or("");
        return stat_path(remote, root);
    }
    if path.ends_with("/ListDir") {
        let remote = parsed.get("path").and_then(Value::as_str).unwrap_or("");
        return list_path(remote, root);
    }
    if path.ends_with("/Remove") {
        let remote = parsed.get("path").and_then(Value::as_str).unwrap_or("");
        let local = map_path(root, remote);
        let _ = std::fs::remove_dir_all(&local).or_else(|_| std::fs::remove_file(&local));
        return http_json(200, &json!({}));
    }
    if path.ends_with("/Move") {
        let source = parsed.get("source").and_then(Value::as_str).unwrap_or("");
        let destination = parsed
            .get("destination")
            .and_then(Value::as_str)
            .unwrap_or("");
        let from = map_path(root, source);
        let to = map_path(root, destination);
        if let Some(parent) = to.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::rename(&from, &to).is_err() {
            return http_response(500, "text/plain", b"rename failed");
        }
        let from_meta = PathBuf::from(format!("{}.dsh-version", from.display()));
        let to_meta = PathBuf::from(format!("{}.dsh-version", to.display()));
        let _ = std::fs::rename(&from_meta, &to_meta);
        return stat_path(destination, root);
    }
    http_response(404, "text/plain", b"unknown fs rpc")
}

fn stat_path(remote: &str, root: &Path) -> Vec<u8> {
    let local = map_path(root, remote);
    let metadata = match std::fs::symlink_metadata(&local) {
        Ok(metadata) => metadata,
        Err(_) => return http_response(404, "application/json", br#"{"message":"not found"}"#),
    };
    let file_type = if metadata.file_type().is_symlink() {
        "file"
    } else if metadata.is_dir() {
        "dir"
    } else if metadata.is_file() {
        "file"
    } else {
        "other"
    };
    let symlink_target = if metadata.file_type().is_symlink() {
        std::fs::read_link(&local)
            .ok()
            .map(|path| path.to_string_lossy().into_owned())
    } else {
        None
    };
    let version = std::fs::read_to_string(format!("{}.dsh-version", local.display())).ok();
    let mut metadata_map = serde_json::Map::new();
    if let Some(version) = version {
        metadata_map.insert("dsh-version".to_owned(), json!(version));
    }
    let mode = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode()
        }
        #[cfg(not(unix))]
        {
            0o644
        }
    };
    let mut entry = json!({
        "name": local.file_name().and_then(|name| name.to_str()).unwrap_or(""),
        "path": remote,
        "type": file_type,
        "size": metadata.len(),
        "mode": mode,
        "modifiedTime": rfc3339_mtime(&metadata),
        "metadata": metadata_map,
    });
    if let Some(target) = symlink_target {
        entry["symlinkTarget"] = json!(target);
    }
    http_json(200, &entry)
}

fn list_path(remote: &str, root: &Path) -> Vec<u8> {
    let local = map_path(root, remote);
    let mut entries = Vec::new();
    if let Ok(reader) = std::fs::read_dir(&local) {
        for item in reader.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if name.ends_with(".dsh-version") {
                continue;
            }
            let child_remote = format!("{}/{}", remote.trim_end_matches('/'), name);
            let stat = stat_path(&child_remote, root);
            if let Some(body) = http_body(&stat)
                && let Ok(value) = serde_json::from_slice::<Value>(&body)
            {
                entries.push(value);
            }
        }
    }
    http_json(200, &json!({ "entries": entries }))
}

fn process_rpc(
    path: &str,
    header: &str,
    body: &[u8],
    state: &Arc<Mutex<MockState>>,
    root: &Path,
) -> Vec<u8> {
    if path.ends_with("/Start") {
        let json_body = decode_connect(body);
        return start_process(&json_body, state, root);
    }
    let parsed: Value = serde_json::from_slice(body).unwrap_or_else(|_| decode_connect(body));
    if path.ends_with("/Connect") {
        let fail = {
            let mut guard = state.lock().expect("lock");
            let fail = guard.fail_connect;
            guard.fail_connect = false;
            fail
        };
        if fail {
            return http_response(500, "text/plain", b"connect failed");
        }
        let pid = parsed
            .pointer("/process/pid")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if LIVE_STDIO.lock().expect("stdio").contains(&pid) {
            return connect_stdio(pid, root);
        }
        if PTY_CHILD.lock().expect("pty").contains_key(&pid) {
            return connect_pty(pid, root);
        }
        return connect_stream(&json!({ "event": { "end": { "exitCode": 0 } } }));
    }
    if path.ends_with("/SendInput") {
        let pid = parsed
            .pointer("/process/pid")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let data = parsed
            .pointer("/input/pty")
            .or_else(|| parsed.pointer("/input/stdin"))
            .and_then(Value::as_str)
            .unwrap_or("");
        pty_input(pid, data, root);
        return http_json(200, &json!({}));
    }
    if path.ends_with("/SendSignal") {
        let pid = parsed
            .pointer("/process/pid")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if !state.lock().expect("lock").sticky_pty {
            kill_pty(pid);
        }
        return http_json(200, &json!({}));
    }
    if path.ends_with("/CloseStdin") {
        let pid = parsed
            .pointer("/process/pid")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        PTY_STDIN.lock().expect("pty").remove(&pid);
        return http_json(200, &json!({}));
    }
    if path.ends_with("/Update") {
        let _ = header;
        return http_json(200, &json!({}));
    }
    http_response(404, "text/plain", b"unknown process rpc")
}

fn decode_connect(body: &[u8]) -> Value {
    if body.len() >= 5 {
        let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
        if body.len() >= 5 + len {
            return serde_json::from_slice(&body[5..5 + len]).unwrap_or(json!({}));
        }
    }
    serde_json::from_slice(body).unwrap_or(json!({}))
}

fn start_process(body: &Value, state: &Arc<Mutex<MockState>>, root: &Path) -> Vec<u8> {
    let cmd = body
        .pointer("/process/cmd")
        .and_then(Value::as_str)
        .unwrap_or("/bin/bash");
    let args: Vec<String> = body
        .pointer("/process/args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let cwd_remote = body
        .pointer("/process/cwd")
        .and_then(Value::as_str)
        .unwrap_or("/home/user/workspace");
    let pty = body.get("pty").is_some();
    let rewritten_args: Vec<String> = args.iter().map(|arg| rewrite_paths(arg, root)).collect();
    rewrite_environment_files(&rewritten_args, root);
    let local_cwd = map_path(root, cwd_remote);
    let _ = std::fs::create_dir_all(&local_cwd);
    if pty {
        return start_pty(root, &local_cwd);
    }
    let wants_stdin = body.get("stdin").and_then(Value::as_bool).unwrap_or(false);
    if wants_stdin {
        let encoder = cmd.contains("bash")
            && rewritten_args.iter().any(|arg| arg == "-c")
            && rewritten_args
                .iter()
                .any(|arg| arg.contains("dsh_e2b_node") || arg.contains("dsh-e2b-output-complete"));
        return start_live_stdio(root, cmd, &rewritten_args, &local_cwd, encoder);
    }
    if args.first().map(String::as_str) == Some("-l")
        && args.get(1).map(String::as_str) == Some("-c")
        && let Some(command) = args.get(2)
    {
        let guard = state.lock().expect("lock");
        if guard.fail_chmod && command.contains("chmod ") {
            drop(guard);
            return connect_stream_command(1, "", "chmod failed", 1);
        }
        let sticky = guard.sticky_pty;
        drop(guard);
        if let Some(response) = intercept_pty_control(command, sticky) {
            return response;
        }
    }
    let output = std::process::Command::new(cmd)
        .args(&rewritten_args)
        .current_dir(&local_cwd)
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned()),
        )
        .env("HOME", map_path(root, "/home/user"))
        .env("USER", "user")
        .output();
    match output {
        Ok(output) => {
            let stdout = rewrite_transport_stdout(&String::from_utf8_lossy(&output.stdout), root);
            let stderr = rewrite_transport_stdout(&String::from_utf8_lossy(&output.stderr), root);
            let code = output.status.code().unwrap_or(1);
            connect_stream_command(1, &stdout, &stderr, code)
        }
        Err(error) => connect_stream_command(1, "", &error.to_string(), 127),
    }
}

fn write_start_process(
    stream: &mut TcpStream,
    body: &Value,
    state: &Arc<Mutex<MockState>>,
    root: &Path,
) -> std::io::Result<()> {
    let cmd = body
        .pointer("/process/cmd")
        .and_then(Value::as_str)
        .unwrap_or("/bin/bash");
    let args: Vec<String> = body
        .pointer("/process/args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let cwd_remote = body
        .pointer("/process/cwd")
        .and_then(Value::as_str)
        .unwrap_or("/home/user/workspace");
    let rewritten_args: Vec<String> = args.iter().map(|arg| rewrite_paths(arg, root)).collect();
    rewrite_environment_files(&rewritten_args, root);
    let local_cwd = map_path(root, cwd_remote);
    let _ = std::fs::create_dir_all(&local_cwd);
    if args.first().map(String::as_str) == Some("-l")
        && args.get(1).map(String::as_str) == Some("-c")
        && let Some(command) = args.get(2)
    {
        let guard = state.lock().expect("lock");
        if guard.fail_chmod && command.contains("chmod ") {
            drop(guard);
            stream.write_all(&connect_stream_command(1, "", "chmod failed", 1))?;
            return Ok(());
        }
        let sticky = guard.sticky_pty;
        drop(guard);
        if let Some(response) = intercept_pty_control(command, sticky) {
            stream.write_all(&response)?;
            return Ok(());
        }
    }
    let mut child = match std::process::Command::new(cmd)
        .args(&rewritten_args)
        .current_dir(&local_cwd)
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned()),
        )
        .env("HOME", map_path(root, "/home/user"))
        .env("USER", "user")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            stream.write_all(&connect_stream_command(1, "", &error.to_string(), 127))?;
            return Ok(());
        }
    };
    let pid = i64::from(child.id());
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/connect+json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    )?;
    write_chunked_frame(stream, &json!({ "event": { "start": { "pid": pid } } }))?;
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    let mut open_pipes = 0usize;
    if let Some(stdout) = child.stdout.take() {
        pump_start_pipe(stdout, true, tx.clone());
        open_pipes += 1;
    }
    if let Some(stderr) = child.stderr.take() {
        pump_start_pipe(stderr, false, tx.clone());
        open_pipes += 1;
    }
    drop(tx);
    let mut stdout_raw = String::new();
    let mut stderr_raw = String::new();
    let mut stdout_emitted = 0usize;
    let mut stderr_emitted = 0usize;
    let mut exit_code = None;
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(20)) {
            Ok((is_stdout, bytes)) => {
                if is_stdout {
                    stdout_raw.push_str(&String::from_utf8_lossy(&bytes));
                } else {
                    stderr_raw.push_str(&String::from_utf8_lossy(&bytes));
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                open_pipes = 0;
            }
        }
        if exit_code.is_none()
            && let Ok(Some(status)) = child.try_wait()
        {
            exit_code = Some(status.code().unwrap_or(1));
        }
        let exited = exit_code.is_some() && open_pipes == 0;
        stdout_emitted =
            emit_live_channel(stream, "stdout", &stdout_raw, stdout_emitted, exited, root)?;
        stderr_emitted =
            emit_live_channel(stream, "stderr", &stderr_raw, stderr_emitted, exited, root)?;
        if exited {
            break;
        }
    }
    let code = exit_code.unwrap_or(1);
    write_chunked_frame(stream, &json!({ "event": { "end": { "exitCode": code } } }))?;
    stream.write_all(b"0\r\n\r\n")?;
    stream.flush()?;
    let _ = child.wait();
    Ok(())
}

fn pump_start_pipe<R: Read + Send + 'static>(
    mut reader: R,
    is_stdout: bool,
    tx: mpsc::Sender<(bool, Vec<u8>)>,
) {
    thread::spawn(move || {
        let mut buf = [0_u8; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send((is_stdout, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn emit_live_channel(
    stream: &mut TcpStream,
    channel: &str,
    raw: &str,
    emitted: usize,
    exited: bool,
    root: &Path,
) -> std::io::Result<usize> {
    let available = if exited {
        raw
    } else if let Some(end) = raw.rfind('\n') {
        &raw[..=end]
    } else {
        ""
    };
    let rewritten = rewrite_transport_stdout(available, root);
    if rewritten.len() > emitted {
        let chunk = &rewritten.as_bytes()[emitted..];
        write_chunked_frame(
            stream,
            &json!({ "event": { "data": { channel: encode_base64_line(chunk) } } }),
        )?;
        Ok(rewritten.len())
    } else {
        Ok(emitted)
    }
}

fn write_chunked_frame(stream: &mut TcpStream, value: &Value) -> std::io::Result<()> {
    let mut body = Vec::new();
    push_frame(&mut body, value);
    write!(stream, "{:x}\r\n", body.len())?;
    stream.write_all(&body)?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

fn start_live_stdio(root: &Path, cmd: &str, args: &[String], cwd: &Path, encoder: bool) -> Vec<u8> {
    rewrite_environment_files(args, root);
    let pid = PTY_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = root.join("stdio");
    let _ = std::fs::create_dir_all(&dir);
    let stdout_log = dir.join(format!("{pid}.out"));
    let stderr_log = dir.join(format!("{pid}.err"));
    let _ = std::fs::write(&stdout_log, b"");
    let _ = std::fs::write(&stderr_log, b"");
    PTY_LOG.lock().expect("pty").insert(pid, stdout_log.clone());
    STDIO_ERR_LOG
        .lock()
        .expect("stdio")
        .insert(pid, stderr_log.clone());
    LIVE_STDIO.lock().expect("stdio").insert(pid);
    if encoder {
        LIVE_ENCODER.lock().expect("encoder").insert(pid);
    }
    let child = std::process::Command::new(cmd)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env(
            "PATH",
            std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned()),
        )
        .env("HOME", map_path(root, "/home/user"))
        .env("USER", "user")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    if let Ok(mut child) = child {
        let mut pumps = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            pumps.push(pump_stdio_log(stdout, stdout_log));
        }
        if let Some(stderr) = child.stderr.take() {
            pumps.push(pump_stdio_log(stderr, stderr_log));
        }
        STDIO_PUMPS.lock().expect("stdio").insert(pid, pumps);
        if let Some(stdin) = child.stdin.take() {
            PTY_STDIN.lock().expect("pty").insert(pid, stdin);
        }
        PTY_CHILD.lock().expect("pty").insert(pid, child);
    }
    connect_stream_stdio(pid)
}

fn pump_stdio_log<R: Read + Send + 'static>(mut reader: R, log: PathBuf) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut buf = [0_u8; 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = std::fs::OpenOptions::new()
                        .append(true)
                        .open(&log)
                        .and_then(|mut file| file.write_all(&buf[..n]));
                }
            }
        }
    })
}

fn join_stdio_pumps(pid: i64) {
    if let Some(pumps) = STDIO_PUMPS.lock().expect("stdio").remove(&pid) {
        for pump in pumps {
            let _ = pump.join();
        }
    }
}

fn stdio_chunk(
    raw: &str,
    encoder: bool,
    exited: bool,
    rewritten_offset: usize,
    root: &Path,
) -> (Vec<u8>, usize, usize) {
    let available = if encoder && !exited {
        if let Some(end) = raw.rfind('\n') {
            &raw[..=end]
        } else {
            ""
        }
    } else {
        raw
    };
    let rewritten = if encoder {
        rewrite_transport_stdout(available, root)
    } else {
        rewrite_output(available, root)
    };
    let chunk = if rewritten_offset < rewritten.len() {
        rewritten.as_bytes()[rewritten_offset..].to_vec()
    } else {
        Vec::new()
    };
    (chunk, rewritten.len(), available.len())
}

fn connect_stdio(pid: i64, root: &Path) -> Vec<u8> {
    let stdout_log = PTY_LOG
        .lock()
        .expect("pty")
        .get(&pid)
        .cloned()
        .unwrap_or_else(|| root.join("stdio").join(format!("{pid}.out")));
    let stderr_log = STDIO_ERR_LOG
        .lock()
        .expect("stdio")
        .get(&pid)
        .cloned()
        .unwrap_or_else(|| root.join("stdio").join(format!("{pid}.err")));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    let mut stdout_raw;
    let mut stderr_raw;
    let mut exited;
    loop {
        stdout_raw = std::fs::read(&stdout_log).unwrap_or_default();
        stderr_raw = std::fs::read(&stderr_log).unwrap_or_default();
        exited = PTY_CHILD
            .lock()
            .expect("pty")
            .get_mut(&pid)
            .and_then(|child| child.try_wait().ok().flatten())
            .is_some();
        let stdout_seen = *STDIO_OUT_RAW.lock().expect("stdio").get(&pid).unwrap_or(&0);
        let stderr_seen = *STDIO_ERR_RAW.lock().expect("stdio").get(&pid).unwrap_or(&0);
        if stdout_raw.len() > stdout_seen
            || stderr_raw.len() > stderr_seen
            || exited
            || std::time::Instant::now() >= deadline
        {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    if exited {
        join_stdio_pumps(pid);
        stdout_raw = std::fs::read(&stdout_log).unwrap_or_default();
        stderr_raw = std::fs::read(&stderr_log).unwrap_or_default();
    }
    let encoder = LIVE_ENCODER.lock().expect("encoder").contains(&pid);
    let stdout_text = String::from_utf8_lossy(&stdout_raw);
    let stderr_text = String::from_utf8_lossy(&stderr_raw);
    let stdout_offset = *PTY_SENT.lock().expect("pty").get(&pid).unwrap_or(&0);
    let stderr_offset = *STDIO_ERR_SENT
        .lock()
        .expect("stdio")
        .get(&pid)
        .unwrap_or(&0);
    let (stdout_fresh, stdout_rewritten, stdout_available) =
        stdio_chunk(&stdout_text, encoder, exited, stdout_offset, root);
    let (stderr_fresh, stderr_rewritten, stderr_available) =
        stdio_chunk(&stderr_text, encoder, exited, stderr_offset, root);
    PTY_SENT.lock().expect("pty").insert(pid, stdout_rewritten);
    STDIO_ERR_SENT
        .lock()
        .expect("stdio")
        .insert(pid, stderr_rewritten);
    STDIO_OUT_RAW
        .lock()
        .expect("stdio")
        .insert(pid, stdout_available);
    STDIO_ERR_RAW
        .lock()
        .expect("stdio")
        .insert(pid, stderr_available);
    let mut body = Vec::new();
    if !stdout_fresh.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "stdout": encode_base64_line(&stdout_fresh) } } }),
        );
    }
    if !stderr_fresh.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "stderr": encode_base64_line(&stderr_fresh) } } }),
        );
    }
    let status = PTY_CHILD
        .lock()
        .expect("pty")
        .get_mut(&pid)
        .and_then(|child| child.try_wait().ok().flatten());
    if let Some(status) = status {
        push_frame(
            &mut body,
            &json!({ "event": { "end": { "exitCode": status.code().unwrap_or(1) } } }),
        );
    }
    http_response(200, "application/connect+json", &body)
}

fn start_pty(root: &Path, cwd: &Path) -> Vec<u8> {
    let pid = PTY_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = root.join("ptys");
    let _ = std::fs::create_dir_all(&dir);
    let log = dir.join(format!("{pid}.out"));
    let _ = std::fs::write(&log, b"");
    PTY_LOG.lock().expect("pty").insert(pid, log.clone());
    let child = std::process::Command::new("/bin/bash")
        .arg("-l")
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn();
    if let Ok(mut child) = child {
        let stdout = child.stdout.take();
        let log_clone = log.clone();
        thread::spawn(move || {
            if let Some(mut stdout) = stdout {
                let mut buf = [0_u8; 1024];
                loop {
                    match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = std::fs::OpenOptions::new()
                                .append(true)
                                .open(&log_clone)
                                .and_then(|mut file| file.write_all(&buf[..n]));
                        }
                    }
                }
            }
        });
        if let Some(stderr) = child.stderr.take() {
            let log_err = log.clone();
            thread::spawn(move || {
                let mut stderr = stderr;
                let mut buf = [0_u8; 1024];
                loop {
                    match stderr.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let _ = std::fs::OpenOptions::new()
                                .append(true)
                                .open(&log_err)
                                .and_then(|mut file| file.write_all(&buf[..n]));
                        }
                    }
                }
            });
        }
        if let Some(stdin) = child.stdin.take() {
            PTY_STDIN.lock().expect("pty").insert(pid, stdin);
        }
        PTY_CHILD.lock().expect("pty").insert(pid, child);
    }
    connect_stream_pty(pid, "")
}

fn connect_pty(pid: i64, root: &Path) -> Vec<u8> {
    let log = PTY_LOG
        .lock()
        .expect("pty")
        .get(&pid)
        .cloned()
        .unwrap_or_else(|| root.join("ptys").join(format!("{pid}.out")));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    let mut last;
    loop {
        last = std::fs::read_to_string(&log).unwrap_or_default();
        let exited = PTY_CHILD
            .lock()
            .expect("pty")
            .get_mut(&pid)
            .and_then(|child| child.try_wait().ok().flatten())
            .is_some();
        if last.contains("dsh-e2b-bootstrap:") || exited || std::time::Instant::now() >= deadline {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(20));
    }
    let output = rewrite_output(&last, root);
    let mut sent = PTY_SENT.lock().expect("pty");
    let offset = *sent.get(&pid).unwrap_or(&0);
    let fresh = if offset < output.len() {
        output.as_bytes()[offset..].to_vec()
    } else {
        Vec::new()
    };
    sent.insert(pid, output.len());
    drop(sent);
    let mut body = Vec::new();
    if !fresh.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "pty": encode_base64_line(&fresh) } } }),
        );
    }
    let exited = PTY_CHILD
        .lock()
        .expect("pty")
        .get_mut(&pid)
        .and_then(|child| child.try_wait().ok().flatten())
        .is_some();
    if exited {
        push_frame(&mut body, &json!({ "event": { "end": { "exitCode": 0 } } }));
    }
    http_response(200, "application/connect+json", &body)
}

fn intercept_pty_control(command: &str, sticky: bool) -> Option<Vec<u8>> {
    if let Some(pid) = command
        .strip_prefix("ps -o sid= -p ")
        .and_then(|rest| rest.trim().parse::<i64>().ok())
        && PTY_CHILD.lock().expect("pty").contains_key(&pid)
    {
        return Some(connect_stream_command(1, &format!("{pid}\n"), "", 0));
    }
    if let Some(pid) = command
        .strip_prefix("ps -o tpgid= -p ")
        .and_then(|rest| rest.trim().parse::<i64>().ok())
        && PTY_CHILD.lock().expect("pty").contains_key(&pid)
    {
        return Some(connect_stream_command(1, &format!("{pid}\n"), "", 0));
    }
    if command.contains("ps -eo sid=,pgid=,stat=") {
        let pids: Vec<i64> = PTY_CHILD.lock().expect("pty").keys().copied().collect();
        let stdout = pids
            .iter()
            .map(|pid| pid.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return Some(connect_stream_command(1, &stdout, "", 0));
    }
    if command.starts_with("kill -") {
        let pids: Vec<i64> = PTY_CHILD.lock().expect("pty").keys().copied().collect();
        let mut hit = false;
        for pid in pids {
            if command.contains(&format!("-{pid}")) || command.contains(&format!(" {pid}")) {
                if !sticky {
                    kill_pty(pid);
                }
                hit = true;
            }
        }
        if hit {
            return Some(connect_stream_command(1, "", "", 0));
        }
    }
    None
}

fn kill_pty(pid: i64) {
    if let Some(mut child) = PTY_CHILD.lock().expect("pty").remove(&pid) {
        let _ = child.kill();
        let _ = child.wait();
    }
    PTY_STDIN.lock().expect("pty").remove(&pid);
    LIVE_STDIO.lock().expect("stdio").remove(&pid);
    LIVE_ENCODER.lock().expect("encoder").remove(&pid);
    join_stdio_pumps(pid);
}

fn pty_input(pid: i64, data: &str, root: &Path) {
    if let Some(stdin) = PTY_STDIN.lock().expect("pty").get_mut(&pid) {
        let mut rewritten = rewrite_paths(data, root);
        if rewritten.ends_with('\r') {
            rewritten.pop();
            rewritten.push('\n');
        }
        let _ = stdin.write_all(rewritten.as_bytes());
        let _ = stdin.flush();
    }
}

static PTY_STDIN: LazyLock<Mutex<HashMap<i64, std::process::ChildStdin>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PTY_CHILD: LazyLock<Mutex<HashMap<i64, std::process::Child>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PTY_LOG: LazyLock<Mutex<HashMap<i64, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static LIVE_STDIO: LazyLock<Mutex<std::collections::HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
static LIVE_ENCODER: LazyLock<Mutex<std::collections::HashSet<i64>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
static STDIO_ERR_LOG: LazyLock<Mutex<HashMap<i64, PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static STDIO_PUMPS: LazyLock<Mutex<HashMap<i64, Vec<thread::JoinHandle<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static STDIO_OUT_RAW: LazyLock<Mutex<HashMap<i64, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static STDIO_ERR_RAW: LazyLock<Mutex<HashMap<i64, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static STDIO_ERR_SENT: LazyLock<Mutex<HashMap<i64, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PTY_SENT: LazyLock<Mutex<HashMap<i64, usize>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PTY_NEXT: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(5000);

fn local_home(root: &Path) -> String {
    let base = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    format!("{}/home/user", base.to_string_lossy())
}

fn rewrite_paths(value: &str, root: &Path) -> String {
    let mut out = value.to_owned();
    for remote in ["/home/user", "/home", "/etc", "/tmp"] {
        out = rewrite_remote_prefix(&out, root, remote);
    }
    out
}

fn rewrite_remote_prefix(value: &str, root: &Path, remote: &str) -> String {
    let local = map_path(root, remote);
    let local = local
        .canonicalize()
        .unwrap_or(local)
        .to_string_lossy()
        .into_owned();
    let raw_root = root.to_string_lossy();
    let canonical_root = root
        .canonicalize()
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find(remote) {
        let before = &rest[..index];
        let after = &rest[index + remote.len()..];
        out.push_str(before);
        if !remote_path_boundary(before, after)
            || before.ends_with(&canonical_root)
            || before.ends_with(raw_root.as_ref())
        {
            out.push_str(remote);
        } else {
            out.push_str(&local);
        }
        rest = &rest[index + remote.len()..];
    }
    out.push_str(rest);
    out
}

fn remote_path_boundary(before: &str, after: &str) -> bool {
    let before_ok = before
        .chars()
        .next_back()
        .is_none_or(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-' && ch != '.');
    let after_ok = after.chars().next().is_none_or(|ch| {
        ch == '/' || (!ch.is_ascii_alphanumeric() && ch != '_' && ch != '-' && ch != '.')
    });
    before_ok && after_ok
}

fn rewrite_environment_files(args: &[String], root: &Path) {
    let mut seen = std::collections::HashSet::new();
    for arg in args {
        for token in arg.split(|ch: char| ch.is_whitespace() || ch == '\'' || ch == '"') {
            if token.ends_with("/environment") && seen.insert(token.to_owned()) {
                let path = Path::new(token);
                if let Ok(text) = std::fs::read_to_string(path) {
                    let rewritten = rewrite_paths(&text, root);
                    if rewritten != text {
                        let _ = std::fs::write(path, rewritten);
                    }
                }
            }
        }
    }
}

fn rewrite_output(value: &str, root: &Path) -> String {
    let mut out = value.replace(&local_home(root), "/home/user");
    let raw = format!("{}/home/user", root.to_string_lossy());
    out = out.replace(&raw, "/home/user");
    for remote in ["/home", "/etc", "/tmp"] {
        let local = map_path(root, remote);
        let local = local
            .canonicalize()
            .unwrap_or(local)
            .to_string_lossy()
            .into_owned();
        out = out.replace(&local, remote);
        let raw = format!("{}{remote}", root.to_string_lossy());
        out = out.replace(&raw, remote);
    }
    out
}

fn rewrite_transport_stdout(value: &str, root: &Path) -> String {
    const COMPLETE: &str = "!dsh-e2b-output-complete!";
    let ends_nl = value.ends_with('\n');
    let trimmed = value.trim_end_matches('\n');
    if trimmed.is_empty() {
        return value.to_owned();
    }
    let mut lines: Vec<&str> = trimmed.split('\n').collect();
    let complete = lines.last().copied() == Some(COMPLETE);
    if complete {
        lines.pop();
    }
    if !lines.is_empty() && lines.iter().all(|line| looks_like_base64(line)) {
        let rewritten: Vec<String> = lines
            .iter()
            .map(|line| rewrite_base64_line(line, root))
            .collect();
        let mut out = rewritten.join("\n");
        if complete {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(COMPLETE);
        }
        if ends_nl {
            out.push('\n');
        }
        return out;
    }
    rewrite_output(value, root)
}

fn looks_like_base64(line: &str) -> bool {
    !line.is_empty()
        && line.len() % 4 == 0
        && line.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'+' || byte == b'/' || byte == b'='
        })
}

fn rewrite_base64_line(line: &str, root: &Path) -> String {
    let Some(bytes) = decode_base64_line(line) else {
        return line.to_owned();
    };
    let text = String::from_utf8_lossy(&bytes);
    let rewritten = rewrite_output(&text, root);
    encode_base64_line(rewritten.as_bytes())
}

fn decode_base64_line(input: &str) -> Option<Vec<u8>> {
    fn value(byte: u8) -> Option<u8> {
        match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in bytes.chunks_exact(4) {
        let (b0, b1) = (value(chunk[0])?, value(chunk[1])?);
        let b2 = if chunk[2] == b'=' {
            None
        } else {
            Some(value(chunk[2])?)
        };
        let b3 = if chunk[3] == b'=' {
            None
        } else {
            Some(value(chunk[3])?)
        };
        out.push((b0 << 2) | (b1 >> 4));
        if let Some(b2) = b2 {
            out.push((b1 << 4) | (b2 >> 2));
            if let Some(b3) = b3 {
                out.push((b2 << 6) | b3);
            }
        }
    }
    Some(out)
}

fn encode_base64_line(input: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut index = 0;
    while index < input.len() {
        let b0 = input[index];
        let b1 = input.get(index + 1).copied();
        let b2 = input.get(index + 2).copied();
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1.unwrap_or(0) >> 4)) as usize] as char);
        if b1.is_some() {
            out.push(
                TABLE[(((b1.unwrap_or(0) & 0x0f) << 2) | (b2.unwrap_or(0) >> 6)) as usize] as char,
            );
        } else {
            out.push('=');
        }
        if b2.is_some() {
            out.push(TABLE[(b2.unwrap_or(0) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        index += 3;
    }
    out
}

fn connect_stream_command(pid: i64, stdout: &str, stderr: &str, code: i32) -> Vec<u8> {
    let mut body = Vec::new();
    push_frame(&mut body, &json!({ "event": { "start": { "pid": pid } } }));
    if !stdout.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "stdout": encode_base64_line(stdout.as_bytes()) } } }),
        );
    }
    if !stderr.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "stderr": encode_base64_line(stderr.as_bytes()) } } }),
        );
    }
    push_frame(
        &mut body,
        &json!({ "event": { "end": { "exitCode": code } } }),
    );
    http_response(200, "application/connect+json", &body)
}

fn connect_stream_pty(pid: i64, output: &str) -> Vec<u8> {
    let mut body = Vec::new();
    push_frame(&mut body, &json!({ "event": { "start": { "pid": pid } } }));
    if !output.is_empty() {
        push_frame(
            &mut body,
            &json!({ "event": { "data": { "pty": encode_base64_line(output.as_bytes()) } } }),
        );
    }
    http_response(200, "application/connect+json", &body)
}

fn connect_stream_stdio(pid: i64) -> Vec<u8> {
    let mut body = Vec::new();
    push_frame(&mut body, &json!({ "event": { "start": { "pid": pid } } }));
    http_response(200, "application/connect+json", &body)
}

fn connect_stream(value: &Value) -> Vec<u8> {
    let mut body = Vec::new();
    push_frame(&mut body, value);
    http_response(200, "application/connect+json", &body)
}

fn push_frame(out: &mut Vec<u8>, value: &Value) {
    let json = serde_json::to_vec(value).unwrap_or_default();
    out.push(0);
    out.extend_from_slice(&(json.len() as u32).to_be_bytes());
    out.extend_from_slice(&json);
}

fn http_json(status: u16, value: &Value) -> Vec<u8> {
    http_response(status, "application/json", value.to_string().as_bytes())
}

fn http_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn http_body(response: &[u8]) -> Option<Vec<u8>> {
    let end = find_header_end(response)?;
    Some(response[end + 4..].to_vec())
}

fn rfc3339_mtime(metadata: &std::fs::Metadata) -> String {
    let duration = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .unwrap_or_default();
    let secs = duration.as_secs();
    let nanos = duration.subsec_nanos();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = tod / 3_600;
    let minute = (tod % 3_600) / 60;
    let second = tod % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{nanos:09}Z")
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    (year as i32, month as u32, day as u32)
}
