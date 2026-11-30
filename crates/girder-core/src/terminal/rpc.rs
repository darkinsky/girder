//! The `terminal.*` Remote methods: `list`, `create`, `send`, `read`, and `close`.
//!
//! [`girder_core::TerminalRegistry`] owns the sessions and
//! [`girder_core::register_terminal_tools`] gives a *model* three tools over them. Neither answers
//! a *client*: a browser tab that draws a terminal needs to enumerate what
//! exists, start one with its own dimensions, and close it without a model in the loop. That surface
//! is what this module registers, and it is deliberately a second face over the same registry rather
//! than a wrapper around the tools — a tool result is prose a model reads, and a client that parsed
//! it would be depending on wording that exists to be rephrased.
//!
//! # Why the launcher is a parameter and not a field
//!
//! The crate has no [`Shell`](girder_core::Shell) implementation, so nothing here can start a real
//! process. The host passes its factory, exactly as it does for the tools; a host without one passes
//! [`UnavailableLauncher`](girder_core::UnavailableLauncher) and every `terminal.create` answers with
//! the deployment's own refusal text. That refusal is forwarded verbatim: a client that reads
//! "no `Shell` implementation is wired into this deployment" learns that a wiring step is missing,
//! while a rewritten "internal error" would send it looking for a bug in the request.
//!
//! # Why terminals are not partitioned by peer
//!
//! Upstream scopes terminals per Session and requires an owning agent. This build keeps one process
//! registry, records the creating `sessionId`, and filters `list`, `watch`, and stream ownership
//! checks by that value. The peer is carried on [`RemoteCall`] and deliberately not used here:
//! peer ACLs belong to the host access layer that authenticates it.
//!
//! # Why there is no title, shell, or directory in the listing
//!
//! Upstream's `WebTerminalInfo` carries all three. [`Session`](girder_core::TerminalSession) records
//! none of them: a session knows its id, its size, its status, and its transcript. Reporting a shell
//! path or a working directory would mean this layer inventing the value it was asked for, and a
//! client that displayed a made-up directory would be worse off than one that displayed nothing.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use girder_core::{
    RemoteCall, RemoteError, RemoteRegistry, TerminalError, TerminalLaunch, TerminalLauncher,
    TerminalRegistry, TerminalSession, TerminalSize, TerminalStatus,
};

/// The namespace every method here lives under.
const NAMESPACE: &str = "terminal";

/// The method name of the listing.
const METHOD_LIST: &str = "list";

/// The method name of the allocator.
const METHOD_CREATE: &str = "create";

/// The method name of the input writer.
const METHOD_SEND: &str = "send";

/// The method name of the output reader.
const METHOD_READ: &str = "read";
const METHOD_ATTACH: &str = "attach";
const METHOD_SHELLS: &str = "shells";
const METHOD_ENVIRONMENT: &str = "environment";

/// The method name of the closer.
const METHOD_CLOSE: &str = "close";

/// How long `terminal.read` waits when the client does not say.
///
/// The same default as the `terminal_read` tool, but a separate constant: this file is also compiled
/// on its own by its test, where the tool module is not in scope, and a shared constant would tie the
/// client-facing default to a model-facing one that has no reason to stay equal.
pub const DEFAULT_READ_WAIT_MS: u64 = 500;

/// The longest any `terminal.read` waits.
///
/// A Remote call occupies a response slot. A client that asked for an hour would hold one open for an
/// hour while the user waits for a page that looks frozen, so the request is clamped here where the
/// cost is known and the answer reports the wait that actually happened.
pub const MAX_WAIT_MS: u64 = 30_000;

/// The longest id this build accepts.
///
/// Upstream's bound. An id ends up in logs, URLs, and DOM attributes, so keeping it short and ASCII
/// keeps it copyable between them.
const MAX_ID_LEN: usize = 128;

/// How many ids the allocator tries before giving up.
///
/// A bound rather than an open loop: a registry holding every candidate id must produce an error
/// instead of spinning until the request is abandoned.
const ID_ATTEMPTS: u64 = 1024;

/// The source of generated ids.
///
/// Process-wide for the same reason as the tool's counter: ids only have to be unique within one
/// registry, and a counter that reset per call would mint the same id twice within it.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A nested `terminal.create` request matching upstream `TerminalCreateRequest`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateInnerRequest {
    /// Caller-chosen identity, or a generated one when absent.
    id: Option<String>,
    /// Legacy flat shell name or path.
    shell: Option<String>,
    /// Upstream `shellPath` field.
    #[serde(rename = "shellPath")]
    shell_path: Option<String>,
    /// Directory to start in.
    cwd: Option<String>,
    /// Legacy width in columns.
    columns: Option<u64>,
    /// Upstream `cols` field.
    cols: Option<u64>,
    /// Height in rows.
    rows: Option<u64>,
    /// Transcript bytes to retain.
    max_bytes: Option<u64>,
}

/// The arguments of `terminal.create`.
///
/// Accepts both upstream `{ agentId, request: { id, cols, rows, shellPath } }` and flat
/// `{ id, sessionId, shell, cwd, columns, rows }`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CreateRequest {
    /// Upstream session owner (`agentId`).
    #[serde(rename = "agentId")]
    agent_id: Option<String>,
    /// Session that owns this terminal (`sessionId`).
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
    /// Upstream nested request payload.
    request: Option<CreateInnerRequest>,
    /// Legacy flat fields when `request` is absent.
    #[serde(flatten)]
    flat: CreateInnerRequest,
}

/// The arguments of `terminal.send`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct SendRequest {
    /// Target terminal.
    id: String,
    /// Text to type.
    input: String,
    /// Whether to press Enter after it. Defaults to true.
    submit: Option<bool>,
}

/// The arguments of `terminal.read`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ReadRequest {
    /// Target terminal.
    id: String,
    /// How long to wait for output, before clamping.
    wait_ms: Option<u64>,
    /// Whether to answer with the whole retained transcript.
    full: Option<bool>,
}

/// The arguments of `terminal.close`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CloseRequest {
    /// Target terminal.
    id: String,
}

/// Extracts the owning session id from `agentId` (upstream) or `sessionId`.
fn session_owner(args: &Value) -> Option<&str> {
    args.get("agentId")
        .or_else(|| args.get("sessionId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Registers the `terminal.*` methods over one registry and one launcher.
///
/// A free function taking the registry, like the other `register_*` functions: the host decides which
/// capabilities exist, and a module that registered itself would make that decision for it. The
/// registry is shared rather than copied because a terminal created through one method must be
/// visible to the next call — a per-call copy would hand every client its own empty world.
pub fn register_terminal_methods(
    registry: &mut RemoteRegistry,
    terminals: &Arc<TerminalRegistry>,
    launcher: &Arc<dyn TerminalLauncher>,
) {
    register_terminal_methods_with_sessions(registry, terminals, launcher, None, None);
}

/// Registers the `terminal.*` methods with Session workspace lookup for `cwd`.
pub fn register_terminal_methods_with_sessions(
    registry: &mut RemoteRegistry,
    terminals: &Arc<TerminalRegistry>,
    launcher: &Arc<dyn TerminalLauncher>,
    sessions: Option<Arc<dyn crate::api::remote::SessionCatalog>>,
    fallback_cwd: Option<PathBuf>,
) {
    let listed = Arc::clone(terminals);
    registry.register(NAMESPACE, METHOD_LIST, move |call: RemoteCall| {
        let terminals = Arc::clone(&listed);
        Box::pin(async move { Ok(list(&terminals, &call.args)) })
    });

    let created_terminals = Arc::clone(terminals);
    let created_launcher = Arc::clone(launcher);
    let created_sessions = sessions.clone();
    let created_fallback = fallback_cwd.clone();
    registry.register(NAMESPACE, METHOD_CREATE, move |call: RemoteCall| {
        let terminals = Arc::clone(&created_terminals);
        let launcher = Arc::clone(&created_launcher);
        let sessions = created_sessions.clone();
        let fallback = created_fallback.clone();
        Box::pin(async move {
            create(
                &terminals,
                launcher.as_ref(),
                sessions.as_deref(),
                fallback.as_deref(),
                &call.args,
            )
            .await
        })
    });

    let send_terminals = Arc::clone(terminals);
    registry.register(NAMESPACE, METHOD_SEND, move |call: RemoteCall| {
        let terminals = Arc::clone(&send_terminals);
        Box::pin(async move { send(&terminals, &call.args).await })
    });

    let read_terminals = Arc::clone(terminals);
    registry.register(NAMESPACE, METHOD_READ, move |call: RemoteCall| {
        let terminals = Arc::clone(&read_terminals);
        Box::pin(async move { read(&terminals, &call.args).await })
    });

    let close_terminals = Arc::clone(terminals);
    registry.register(NAMESPACE, METHOD_CLOSE, move |call: RemoteCall| {
        let terminals = Arc::clone(&close_terminals);
        Box::pin(async move { close(&terminals, &call.args).await })
    });

    registry.register(NAMESPACE, METHOD_SHELLS, move |_call: RemoteCall| {
        Box::pin(async move { Ok(crate::terminal::rpc_extra::shells_array()) })
    });

    let env_sessions = sessions;
    let env_fallback = fallback_cwd;
    registry.register(NAMESPACE, METHOD_ENVIRONMENT, move |call: RemoteCall| {
        let sessions = env_sessions.clone();
        let fallback = env_fallback.clone();
        Box::pin(async move {
            crate::terminal::rpc_extra::environment_for(
                sessions.as_deref(),
                fallback.as_deref(),
                &call.args,
            )
        })
    });

    let attached = Arc::clone(terminals);
    registry.register_stream(NAMESPACE, METHOD_ATTACH, move |open| {
        let terminals = Arc::clone(&attached);
        Box::pin(async move { attach_stream(open, terminals).await })
    });

    let watched = Arc::clone(terminals);
    registry.register_stream(NAMESPACE, "watch", move |open| {
        let terminals = Arc::clone(&watched);
        Box::pin(async move {
            let Some(session_id) = session_owner(&open.call.args).map(str::to_owned) else {
                let _ = open.fail(invalid("watch", "`sessionId` is required"));
                return;
            };
            // The registry is process-wide, while each terminal records its owning Session. The
            // stream exposes only that Session's roster.
            let mut last = serde_json::Value::Null;
            let mut uplink_open = true;
            loop {
                let snapshot = watch_snapshot(&terminals, &session_id);
                if snapshot != last {
                    if !open.push(snapshot.clone()) {
                        return;
                    }
                    last = snapshot;
                }
                let notified = terminals.notified();
                if watch_snapshot(&terminals, &session_id) != last {
                    continue;
                }
                tokio::select! {
                    () = open.cancel.cancelled() => return,
                    incoming = open.uplink.recv(), if uplink_open => {
                        match incoming {
                            Ok(Some(_)) => {}
                            Ok(None) => uplink_open = false,
                            Err(_) => return,
                        }
                    }
                    () = notified => {}
                }
            }
        })
    });
    registry.declare(
        NAMESPACE,
        "watch",
        crate::guard::access::Declaration::read("terminal"),
    );
}

fn watch_snapshot(terminals: &TerminalRegistry, session_id: &str) -> serde_json::Value {
    let items: Vec<serde_json::Value> = terminals
        .ids()
        .into_iter()
        .filter_map(|id| terminals.get(&id))
        .filter(|session| session.owner_session_id().as_deref() == Some(session_id))
        .map(|session| info(&session))
        .collect();
    serde_json::Value::Array(items)
}

/// Streams a terminal snapshot, output, and input acknowledgements.
async fn attach_stream(open: girder_core::StreamOpen, terminals: Arc<TerminalRegistry>) {
    let Some(terminal_id) = open.call.args.get("id").and_then(Value::as_str) else {
        let _ = open.fail(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: METHOD_ATTACH.to_owned(),
            message: "`id` is required".to_owned(),
        });
        return;
    };
    let Some(session) = terminals.get(terminal_id) else {
        let _ = open.fail(RemoteError::Failed(format!(
            "terminal/unavailable: no terminal `{terminal_id}` is known to this deployment"
        )));
        return;
    };
    if let Some(owner) = session_owner(&open.call.args)
        && session.owner_session_id().as_deref() != Some(owner)
    {
        let _ = open.fail(RemoteError::Failed(format!(
            "terminal/unavailable: terminal `{terminal_id}` is not owned by session `{owner}`"
        )));
        return;
    }

    let info_value = info(&session);
    if !open.push(json!({
        "type": "snapshot",
        "sequence": 0,
        "screen": session.transcript(),
        "info": info_value,
        "writable": session.status().is_running(),
        "inputWindow": {
            "maxBytes": crate::terminal::rpc_extra::MAX_INPUT_BYTES,
            "frameOverheadBytes": 42,
        },
    })) {
        return;
    }

    let mut sequence = 0_u64;
    let mut saw_exit = false;
    let mut uplink_open = true;
    loop {
        if terminals.get(terminal_id).is_none() {
            return;
        }
        let notified = terminals.notified();
        let started = std::time::Instant::now();
        let exited = saw_exit;
        tokio::select! {
            () = open.cancel.cancelled() => return,
            () = notified => {
                if terminals.get(terminal_id).is_none() {
                    return;
                }
            }
            incoming = open.uplink.recv(), if uplink_open => {
                let value = match incoming {
                    Ok(Some(value)) => value,
                    Ok(None) => {
                        uplink_open = false;
                        continue;
                    }
                    Err(_) => return,
                };
                let kind = value.get("type").and_then(Value::as_str);
                let command_seq = value.get("sequence").and_then(Value::as_u64);
                match (kind, command_seq) {
                    (Some("write"), Some(command_seq)) => {
                        let Some(data) = value.get("data").and_then(Value::as_str) else {
                            let _ = open.fail(RemoteError::InvalidArguments {
                                namespace: NAMESPACE.to_owned(),
                                method: METHOD_ATTACH.to_owned(),
                                message: "`write.data` is required".to_owned(),
                            });
                            return;
                        };
                        if data.len() > crate::terminal::rpc_extra::MAX_INPUT_BYTES {
                            let _ = open.fail(RemoteError::InvalidArguments {
                                namespace: NAMESPACE.to_owned(),
                                method: METHOD_ATTACH.to_owned(),
                                message: "Terminal input exceeds the configured limit".to_owned(),
                            });
                            return;
                        }
                        if value.get("typed").and_then(Value::as_bool) == Some(true)
                            && session.origin() == "agent"
                            && session.control() == "agent"
                        {
                            session.set_control("user");
                            if !open.push(json!({
                                "type": "state",
                                "info": info(&session),
                                "writable": session.status().is_running(),
                            })) {
                                return;
                            }
                            terminals.poke();
                        }
                        let refusal = session.send(data).await.err().map(|_| "not-running");
                        if !open.push(match refusal {
                            Some(reason) => json!({
                                "type": "ack",
                                "sequence": command_seq,
                                "refusal": reason,
                            }),
                            None => json!({
                                "type": "ack",
                                "sequence": command_seq,
                            }),
                        }) {
                            return;
                        }
                    }
                    (Some("resize"), Some(command_seq)) => {
                        let columns = value.get("cols").and_then(Value::as_u64);
                        let rows = value.get("rows").and_then(Value::as_u64);
                        let Some(size) = resize_size(columns, rows) else {
                            let _ = open.fail(RemoteError::InvalidArguments {
                                namespace: NAMESPACE.to_owned(),
                                method: METHOD_ATTACH.to_owned(),
                                message: "terminal dimensions exceed the configured limits".to_owned(),
                            });
                            return;
                        };
                        if session.resize(size).await.is_err() {
                            if !open.push(json!({
                                "type": "ack",
                                "sequence": command_seq,
                                "refusal": "not-running",
                            })) {
                                return;
                            }
                        } else {
                            terminals.poke();
                            if !open.push(json!({
                                "type": "state",
                                "info": info(&session),
                                "writable": session.status().is_running(),
                            })) || !open.push(json!({
                                "type": "ack",
                                "sequence": command_seq,
                            })) {
                                return;
                            }
                        }
                    }
                    _ => {
                        let _ = open.fail(RemoteError::InvalidArguments {
                            namespace: NAMESPACE.to_owned(),
                            method: METHOD_ATTACH.to_owned(),
                            message: "input must be a write or resize command with a sequence".to_owned(),
                        });
                        return;
                    }
                }
            }
            output = async {
                if exited {
                    std::future::pending().await
                } else {
                    // A live pty answers when bytes arrive or the slave closes. The bound only
                    // covers a shell that never closes its output; it is not a poll interval.
                    session.read(Duration::from_secs(60 * 60)).await
                }
            } => {
                match output {
                    Ok(Some(data)) => {
                        sequence = sequence.saturating_add(1);
                        if !open.push(json!({
                            "type": "output",
                            "sequence": sequence,
                            "data": data,
                        })) {
                            return;
                        }
                    }
                    Ok(None) if !session.status().is_running() => {
                        saw_exit = true;
                        terminals.poke();
                        if !open.push(json!({
                            "type": "state",
                            "info": info(&session),
                            "writable": false,
                        })) {
                            return;
                        }
                    }
                    Ok(None) => {
                        // A shell that ignores the wait returns before any byte could arrive.
                        // Sleeping here is what keeps that shell from spinning. A pty that waited
                        // out the bound just loops and waits again.
                        if started.elapsed() < Duration::from_millis(20) {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                    Err(_) => {
                        saw_exit = true;
                        terminals.poke();
                        if !open.push(json!({
                            "type": "state",
                            "info": info(&session),
                            "writable": false,
                        })) {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Answers with every session the registry holds, in id order, matching `WebTerminalInfo[]`.
fn list(terminals: &TerminalRegistry, args: &Value) -> Value {
    let owner_id = session_owner(args);
    let items: Vec<Value> = terminals
        .ids()
        .into_iter()
        .filter_map(|id| terminals.get(&id))
        .filter(|session| {
            owner_id.is_none_or(|owner| session.owner_session_id().as_deref() == Some(owner))
        })
        .map(|session| info(&session))
        .collect();
    Value::Array(items)
}

/// Starts a terminal, or returns the one already holding the requested id.
///
/// Idempotent on an existing id because a client that retried after a dropped response would
/// otherwise get a second shell for one tab, and the second would be the one nobody closes. Upstream
/// makes the same choice; the client-generated id is what makes it expressible.
async fn create(
    terminals: &TerminalRegistry,
    launcher: &dyn TerminalLauncher,
    sessions: Option<&dyn crate::api::remote::SessionCatalog>,
    fallback_cwd: Option<&std::path::Path>,
    args: &Value,
) -> Result<Value, RemoteError> {
    let outer: CreateRequest = parse(args, METHOD_CREATE)?;
    let owner_id = outer
        .agent_id
        .filter(|value| !value.is_empty())
        .or_else(|| outer.session_id.filter(|value| !value.is_empty()));
    let inner = outer.request.unwrap_or(outer.flat);

    let id = match inner.id {
        Some(id) => validate_id(&id)?,
        // Generated only when the client did not name one. Upstream requires the id because it is
        // what makes retries safe; accepting an omitted id keeps a client that does not need that
        // safety from having to invent names.
        None => next_free_id(terminals).ok_or_else(|| {
            RemoteError::Failed("could not allocate a terminal id; the registry is full".to_owned())
        })?,
    };

    if let Some(existing) = terminals.get(&id) {
        return Ok(info(&existing));
    }

    let size = size(inner.cols.or(inner.columns), inner.rows)?;
    let max_bytes = max_bytes(inner.max_bytes);
    let mut spec = TerminalLaunch::new(id.clone()).ok_or_else(|| {
        // `validate_id` already refused a blank id, so this is unreachable; it is still an error path
        // rather than an unwrap, because a later change to either check must not become a panic.
        RemoteError::Failed(format!("`{id}` is not a usable terminal id"))
    })?;
    spec = spec.with_size(size).with_max_bytes(max_bytes);

    let requested_shell = inner.shell_path.or(inner.shell);
    let shell_meta = if let Some(ref shell_path) = requested_shell {
        spec = spec.with_shell(shell_path.clone());
        let name = std::path::Path::new(shell_path)
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("sh")
            .to_owned();
        crate::terminal::ShellMetadata {
            path: shell_path.clone(),
            args: Vec::new(),
            name,
        }
    } else if let Some(first) = crate::terminal::rpc_extra::discover_shells(
        &std::env::var("SHELL")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "sh".to_owned()),
        &["zsh", "bash", "fish", "pwsh", "powershell", "cmd"],
    )
    .into_iter()
    .next()
    {
        crate::terminal::ShellMetadata {
            path: first.path.to_string_lossy().into_owned(),
            args: Vec::new(),
            name: first.name,
        }
    } else {
        crate::terminal::ShellMetadata::default()
    };

    let resolved_cwd = if let Some(cwd) = inner.cwd {
        spec = spec.in_directory(PathBuf::from(&cwd));
        cwd
    } else {
        let mut owner_args = serde_json::Map::new();
        if let Some(ref owner) = owner_id {
            owner_args.insert("agentId".to_owned(), Value::String(owner.clone()));
        }
        let dir = crate::terminal::rpc_extra::resolve_session_cwd(
            sessions,
            fallback_cwd,
            &Value::Object(owner_args),
        )?;
        if sessions.is_some() || fallback_cwd.is_some() {
            spec = spec.in_directory(PathBuf::from(&dir));
        }
        dir
    };

    let shell = match launcher.launch(spec).await {
        Ok(shell) => shell,
        // The launcher's reason is the deployment's own words. Repeating them verbatim is the only
        // way the person who wired it can see what was refused.
        Err(reason) => {
            return Err(RemoteError::Failed(format!(
                "cannot start terminal `{id}`: {reason}"
            )));
        }
    };

    let session = Arc::new(TerminalSession::new(id.clone(), shell, size, max_bytes));
    session.set_owner_session_id(owner_id.as_deref());
    session.set_launch_metadata(shell_meta, resolved_cwd, "user", "user", None);
    if terminals.add(Arc::clone(&session)).is_err() {
        // The shell is already running and the registry refused the session, so nothing else holds a
        // handle that could stop it. Closing here is the last chance before a leak.
        let _ = session.close().await;
        return Err(RemoteError::Failed(format!(
            "terminal `{id}` was created by another call while this one was starting"
        )));
    }
    Ok(info(&session))
}

/// Writes input to a terminal.
///
/// Pressing Enter is the default for the same reason as in the tool: a client typing a command almost
/// always means to run it, and a forgotten newline reads as a shell that ignored the input.
async fn send(terminals: &TerminalRegistry, args: &Value) -> Result<Value, RemoteError> {
    let request: SendRequest = parse(args, METHOD_SEND)?;
    let session = lookup(terminals, &request.id)?;

    let mut payload = request.input;
    if request.submit.unwrap_or(true) && !payload.ends_with('\n') {
        payload.push('\n');
    }
    session
        .send(&payload)
        .await
        .map_err(|error| failure(&error))?;

    Ok(json!({ "id": request.id, "bytes": payload.len() }))
}

/// Returns what a terminal printed, optionally with the whole retained transcript.
async fn read(terminals: &TerminalRegistry, args: &Value) -> Result<Value, RemoteError> {
    let request: ReadRequest = parse(args, METHOD_READ)?;
    let session = lookup(terminals, &request.id)?;
    let waited = request
        .wait_ms
        .unwrap_or(DEFAULT_READ_WAIT_MS)
        .min(MAX_WAIT_MS);

    let chunk = session
        .read(Duration::from_millis(waited))
        .await
        .map_err(|error| failure(&error))?;
    // An empty chunk and no chunk are the same fact to a client: nothing printable arrived. The
    // `received` flag states which answer this is, so an empty string never has to be interpreted.
    let data = chunk.unwrap_or_default();
    let status = session.status();

    let mut value = json!({
        "id": session.id(),
        "state": status.as_str(),
        "data": data,
        "received": !data.is_empty(),
        "waitedMs": waited,
    });
    if request.full.unwrap_or(false) {
        value["transcript"] = json!(session.transcript());
        value["omittedBytes"] = json!(session.omitted().count().unwrap_or(0));
    }
    Ok(value)
}

/// Ends a terminal and releases its id.
async fn close(terminals: &TerminalRegistry, args: &Value) -> Result<Value, RemoteError> {
    let request: CloseRequest = parse(args, METHOD_CLOSE)?;
    let Some(session) = terminals.get(&request.id) else {
        return Ok(json!({ "id": request.id, "closed": false }));
    };
    if let Some(owner) = session_owner(args)
        && session.owner_session_id().as_deref() != Some(owner)
    {
        return Err(RemoteError::Failed(format!(
            "terminal `{}` is not owned by session `{owner}`",
            request.id
        )));
    }
    match terminals.remove(&request.id).await {
        Ok(()) => Ok(json!({ "id": request.id, "closed": true })),
        // Another caller's close won the race, so the state the caller asked for is already true.
        // Re-adding here would resurrect a terminal somebody else ended.
        Err(TerminalError::Unknown { .. }) => Ok(json!({ "id": request.id, "closed": false })),
        // A shell that failed to stop is still a live process. It goes back into the registry so the
        // caller can retry, and the failure is reported rather than being lost with the removal.
        Err(error) => {
            let _ = terminals.add(session);
            Err(failure(&error))
        }
    }
}

/// The wire projection of one session, matching upstream `WebTerminalInfo`.
fn info(session: &TerminalSession) -> Value {
    let status = session.status();
    let size = session.size();
    let shell = session.shell_metadata();
    let title = session.title().unwrap_or_else(|| shell.name.clone());
    let (state, exit_code, error_reason) = match status {
        TerminalStatus::Running => ("running", Value::Null, None),
        TerminalStatus::Exited { code } => ("exited", json!(code), None),
        TerminalStatus::Stopped => ("exited", Value::Null, None),
        TerminalStatus::Failed { reason } => ("failed", Value::Null, Some(reason)),
    };
    let mut info = json!({
        "id": session.id(),
        "title": title,
        "shell": {
            "path": shell.path,
            "args": shell.args,
            "name": shell.name,
        },
        "cwd": session.cwd(),
        "cols": size.columns,
        "rows": size.rows,
        "state": state,
        "exitCode": exit_code,
        "origin": session.origin(),
        "control": session.control(),
        "omittedBytes": session.omitted().count().unwrap_or(0),
    });
    if let Some(reason) = error_reason {
        info["error"] = json!(reason);
    }
    if let Some(mode) = session.sandbox_mode() {
        info["sandboxMode"] = json!(mode);
    }
    info
}

/// Resolves an id to a session, naming the id in the failure.
///
/// `RemoteError::Failed` rather than a dedicated code: this build's error channel has no details
/// field, so the message is the only place the id can travel, and a client that shows the message has
/// then shown which terminal was missing.
fn lookup(terminals: &TerminalRegistry, id: &str) -> Result<Arc<TerminalSession>, RemoteError> {
    terminals.get(id).ok_or_else(|| {
        RemoteError::Failed(TerminalError::Unknown { id: id.to_owned() }.to_string())
    })
}

/// Turns a terminal failure into a Remote failure without losing its wording.
///
/// Taken by reference so the caller keeps ownership of the variant it matched on; every caller here
/// has already inspected the error to decide whether it is an answer or a failure.
fn failure(error: &TerminalError) -> RemoteError {
    RemoteError::Failed(error.to_string())
}

/// Parses a method's arguments, naming the method when it fails.
///
/// A `null` body is read as an empty object: a client that sends no arguments at all sends `null`, and
/// rejecting that would make the all-defaults form of `create` unusable from a generated client.
fn parse<T: for<'de> Deserialize<'de>>(args: &Value, method: &str) -> Result<T, RemoteError> {
    let args = if args.is_null() {
        Value::Object(serde_json::Map::new())
    } else {
        args.clone()
    };
    serde_json::from_value(args).map_err(|error| RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: error.to_string(),
    })
}

/// Validates a caller-supplied id and returns it unchanged.
///
/// The charset is ASCII rather than upstream's Unicode `\w`: an id is copied between a log line, a URL
/// and a DOM attribute, and a Unicode id that survives all three is a harder promise than it looks.
/// Whitespace is refused rather than trimmed — a trimmed id is a different id, and the client's next
/// `close` with the original string would then fail on a terminal it just created.
fn validate_id(id: &str) -> Result<String, RemoteError> {
    let acceptable = !id.is_empty()
        && id.len() <= MAX_ID_LEN
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !acceptable {
        return Err(invalid(
            METHOD_CREATE,
            "`id` must be 1-128 characters of ASCII letters, digits, `_`, or `-`",
        ));
    }
    Ok(id.to_owned())
}

/// The widest window `terminal.create` / `terminal.attach` will apply.
const MAX_COLUMNS: u64 = crate::terminal::rpc_extra::MAX_COLS as u64;

/// The tallest window `terminal.create` / `terminal.attach` will apply.
const MAX_ROWS: u64 = crate::terminal::rpc_extra::MAX_ROWS as u64;

/// A resize the attachment may apply.
///
/// Columns start at 2 and rows at 1, matching the host check in upstream's terminal attachment.
/// A missing or fractional number is not a size.
fn resize_size(columns: Option<u64>, rows: Option<u64>) -> Option<TerminalSize> {
    let columns = columns.filter(|columns| (2..=MAX_COLUMNS).contains(columns))?;
    let rows = rows.filter(|rows| (1..=MAX_ROWS).contains(rows))?;
    let columns = u16::try_from(columns).ok()?;
    let rows = u16::try_from(rows).ok()?;
    TerminalSize::new(columns, rows)
}

fn size(columns: Option<u64>, rows: Option<u64>) -> Result<TerminalSize, RemoteError> {
    let headless = TerminalSize::headless();
    let columns = dimension(columns, headless.columns, 2, MAX_COLUMNS, "columns")?;
    let rows = dimension(rows, headless.rows, 1, MAX_ROWS, "rows")?;
    TerminalSize::new(columns, rows).ok_or_else(|| {
        invalid(
            METHOD_CREATE,
            "`columns` and `rows` must both be at least 1",
        )
    })
}

/// Validates one dimension against upstream bounds (`2..=500` cols, `1..=200` rows).
fn dimension(
    value: Option<u64>,
    default: u16,
    min: u64,
    max: u64,
    field: &str,
) -> Result<u16, RemoteError> {
    match value {
        None => Ok(default),
        Some(raw) if (min..=max).contains(&raw) => u16::try_from(raw).map_err(|_| {
            invalid(
                METHOD_CREATE,
                &format!("`{field}` must be an integer between {min} and {max}"),
            )
        }),
        Some(_) => Err(invalid(
            METHOD_CREATE,
            &format!("`{field}` must be an integer between {min} and {max}"),
        )),
    }
}

/// How much transcript the new session retains.
///
/// A bound wider than the address space means "unlimited", so clamping is a faithful reading of the
/// request rather than a silent truncation.
fn max_bytes(requested: Option<u64>) -> usize {
    match requested {
        None => girder_core::DEFAULT_TRANSCRIPT_BYTES,
        Some(bytes) => usize::try_from(bytes).unwrap_or(usize::MAX),
    }
}

/// Allocates an id no session in `terminals` holds.
fn next_free_id(terminals: &TerminalRegistry) -> Option<String> {
    for _ in 0..ID_ATTEMPTS {
        let candidate = format!("terminal-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed));
        if terminals.get(&candidate).is_none() {
            return Some(candidate);
        }
    }
    None
}

/// Builds an invalid-arguments failure naming the method.
fn invalid(method: &str, message: &str) -> RemoteError {
    RemoteError::InvalidArguments {
        namespace: NAMESPACE.to_owned(),
        method: method.to_owned(),
        message: message.to_owned(),
    }
}

/// Registers `terminal.rename`.
///
/// Upstream validates the title in the controller -- trimmed, one to 120 characters -- and refuses
/// outside that range. The bounds are reproduced here rather than in [`crate::terminal::Session`],
/// because the session stores whatever it is given: a validation that lived in the store would have
/// to be repeated by every other caller.
pub fn register_terminal_rename_method(
    registry: &mut RemoteRegistry,
    terminals: &std::sync::Arc<crate::terminal::Registry>,
) {
    let terminals = std::sync::Arc::clone(terminals);
    registry.register(NAMESPACE, "rename", move |call: RemoteCall| {
        let terminals = std::sync::Arc::clone(&terminals);
        Box::pin(async move {
            let id = call
                .args
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "rename".to_owned(),
                    message: "`id` is required".to_owned(),
                })?;
            let title = call
                .args
                .get("title")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "rename".to_owned(),
                    message: "`title` is required".to_owned(),
                })?;
            // Upstream's `terminalTitle`: trimmed, one to 120 characters. A blank title is refused
            // rather than stored, because clearing a name is a different request from setting one.
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 120 {
                return Err(RemoteError::InvalidArguments {
                    namespace: NAMESPACE.to_owned(),
                    method: "rename".to_owned(),
                    message: "a terminal title must contain 1-120 characters".to_owned(),
                });
            }
            let Some(session) = terminals.get(id) else {
                return Err(RemoteError::Failed(format!(
                    "terminal/unavailable: no terminal `{id}` is known to this deployment"
                )));
            };
            if let Some(owner) = session_owner(&call.args)
                && session.owner_session_id().as_deref() != Some(owner)
            {
                return Err(RemoteError::Failed(format!(
                    "terminal/unavailable: terminal `{id}` is not owned by session `{owner}`"
                )));
            }
            session.rename(Some(trimmed));
            terminals.poke();
            Ok(serde_json::json!({ "id": id, "title": trimmed }))
        })
    });
}

/// Registers `terminal.retain`, which keeps output where a restarted process can find it.
pub fn register_terminal_retain_method(
    registry: &mut RemoteRegistry,
    store: std::sync::Arc<crate::terminal::persist::Store>,
    terminals: &std::sync::Arc<TerminalRegistry>,
) {
    let terminals = std::sync::Arc::clone(terminals);
    registry.register_stream(NAMESPACE, "retain", move |open| {
        let store = std::sync::Arc::clone(&store);
        let terminals = std::sync::Arc::clone(&terminals);
        Box::pin(async move { retain_stream(open, store, terminals).await })
    });
    registry.declare(
        NAMESPACE,
        "retain",
        crate::guard::access::Declaration::read("terminal"),
    );
}

/// Persists any available transcript and keeps the physical window hold open.
async fn retain_stream(
    open: girder_core::StreamOpen,
    store: std::sync::Arc<crate::terminal::persist::Store>,
    terminals: std::sync::Arc<TerminalRegistry>,
) {
    let parsed = match crate::terminal::retain_rpc::parse_args(&open.call.args) {
        Ok(parsed) => parsed,
        Err(detail) => {
            let _ = open.fail(RemoteError::InvalidArguments {
                namespace: NAMESPACE.to_owned(),
                method: "retain".to_owned(),
                message: detail,
            });
            return;
        }
    };
    let Some(session) = terminals.get(&parsed.id) else {
        let _ = open.fail(RemoteError::Failed(format!(
            "terminal/unavailable: no terminal `{}` is known to this deployment",
            parsed.id
        )));
        return;
    };
    if let Some(owner) = session_owner(&open.call.args)
        && session.owner_session_id().as_deref() != Some(owner)
    {
        let _ = open.fail(RemoteError::Failed(format!(
            "terminal/unavailable: terminal `{}` is not owned by session `{owner}`",
            parsed.id
        )));
        return;
    }
    let transcript = session.transcript();
    if !transcript.is_empty()
        && let Err(detail) = crate::terminal::retain_rpc::execute(&store, &parsed, &transcript)
    {
        let _ = open.fail(RemoteError::InvalidArguments {
            namespace: NAMESPACE.to_owned(),
            method: "retain".to_owned(),
            message: detail,
        });
        return;
    }
    if !open.push(serde_json::json!({ "type": "retained" })) {
        return;
    }
    let mut uplink_open = true;
    loop {
        let notified = terminals.notified();
        if terminals.get(&parsed.id).is_none() {
            return;
        }
        tokio::select! {
            () = open.cancel.cancelled() => return,
            () = notified => {}
            incoming = open.uplink.recv(), if uplink_open => {
                match incoming {
                    Ok(Some(_)) => {}
                    Ok(None) => uplink_open = false,
                    Err(_) => return,
                }
            }
        }
    }
}
