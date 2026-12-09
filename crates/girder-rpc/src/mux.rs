//! The upstream-compatible logical Remote stream mux.
//!
//! The legacy event socket carries `ready`/`emit`/`waterfall` frames. The browser Remote client
//! uses the independent stream protocol instead: one WebSocket owns many logical streams, each
//! opened with `open` and terminated with `end` or `error`. This module keeps that carrier separate
//! from the legacy interaction path while the registry grows stream-aware handlers.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use futures::{SinkExt as _, StreamExt as _};
use girder_core::api::extra::{
    ClientMessage, Heartbeat, ServerMessage, StreamFailure, StreamTable, UplinkViolation,
    parse_client_message,
};
use girder_core::api::gateway::{EventStreams, Peer, PeerDirectory};
use girder_core::{EventBus, ForwardDelivery, RemoteCall, RemoteError, RemoteRegistry, StreamOpen};
use tokio::sync::mpsc;

use girder_core::api::gateway::Connection;

/// Upstream's `streamInboxBytes` default (256 KiB), overridable via `GIRDER_STREAM_INBOX_BYTES`.
const STREAM_INBOX_BYTES: u64 = 256 * 1024;
/// Encoded downlink bytes one connection may have queued and unwritten before every logical stream
/// on it pauses reading its source.
///
/// Upstream's `streamOutboxBytes` default (`api/gateway/src/index.ts:150`). The bound is per
/// *connection*, not per stream: upstream keeps one `queuedBytes` on the connection and every
/// stream on it waits on that one number, so a single greedy stream slows its siblings rather than
/// each stream getting its own allowance.
const STREAM_OUTBOX_BYTES: u64 = 1024 * 1024;
/// Upstream's default WebSocket heartbeat interval.
///
/// `Heartbeat` performs the two missed-ping ticks and a verification tick, so a silent peer is
/// closed after roughly three intervals while ordinary Pong/frame activity resets the counter.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

fn configured_stream_inbox_bytes() -> u64 {
    std::env::var("GIRDER_STREAM_INBOX_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(STREAM_INBOX_BYTES)
}

fn configured_stream_outbox_bytes() -> u64 {
    std::env::var("GIRDER_STREAM_OUTBOX_BYTES")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(STREAM_OUTBOX_BYTES)
}

fn configured_heartbeat_interval() -> Duration {
    std::env::var("GIRDER_HEARTBEAT_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&v| v > 0)
        .map(Duration::from_millis)
        .unwrap_or(HEARTBEAT_INTERVAL)
}

enum Outbound {
    Frame(ServerMessage),
    Ping,
    Pong(Vec<u8>),
    Close { code: u16, reason: &'static str },
}

/// One downlink message after encoding, carrying what it costs against the outbox bound.
///
/// Encoding moves ahead of the writer because the bound is denominated in encoded bytes: a queue of
/// `ServerMessage` values cannot say what it is holding. Upstream does the same thing for the same
/// reason -- `JSON.stringify` first, then `queuedBytes += Buffer.byteLength(text)`
/// (`api/gateway/src/stream-server.ts:354-366`).
enum Wire {
    /// A text frame and its encoded length. Only these count against the bound.
    Text {
        text: String,
        bytes: u64,
    },
    Ping,
    Pong(Vec<u8>),
    Close {
        code: u16,
        reason: &'static str,
    },
}

/// The downlink side of one connection: a frame queue plus the byte bound that pauses producers.
///
/// # Why the wait lives inside `send` rather than at the call sites
///
/// Upstream pauses in its stream pump, once per produced item
/// (`stream-server.ts:291-301`). Doing that here as an explicit call after each send would mean
/// every present and future `Item` send site has to remember it, and the one that forgets is a
/// stream that ignores the bound -- a bug with no local symptom. So `send` waits by itself, and
/// only for `Item` frames: terminal frames (`End`, `Error`) and control frames must go out even
/// when the connection is over its bound, which is upstream's `sendFailure` behaviour
/// (`stream-server.ts:328-337`).
///
/// # Why the check is after the enqueue
///
/// `send` queues the frame, then waits for the backlog to come back under the bound. Checking
/// first would make the bound a hard ceiling and deadlock on any single frame larger than it;
/// checking after lets each stream exceed the bound by exactly one frame and always make progress,
/// which is what upstream's `while (queuedBytes > bound)` after `send()` does.
#[derive(Clone)]
struct Outbox {
    tx: mpsc::Sender<Wire>,
    /// Encoded bytes queued and not yet written.
    queued: Arc<std::sync::atomic::AtomicU64>,
    /// Woken every time the writer finishes a frame, and once more when it stops for good.
    drained: Arc<tokio::sync::Notify>,
    bound: u64,
    /// The stream whose cancellation releases a producer waiting on the backlog.
    ///
    /// `None` for the connection's own control frames, which never wait.
    cancel: Option<tokio_util::sync::CancellationToken>,
}

impl Outbox {
    fn new(bound: u64, capacity: usize) -> (Self, mpsc::Receiver<Wire>) {
        let (tx, rx) = mpsc::channel::<Wire>(capacity);
        (
            Self {
                tx,
                queued: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                drained: Arc::new(tokio::sync::Notify::new()),
                bound,
                cancel: None,
            },
            rx,
        )
    }

    /// The same outbox, with a token that releases this stream's producer when it is cancelled.
    fn with_cancel(&self, cancel: tokio_util::sync::CancellationToken) -> Self {
        Self {
            cancel: Some(cancel),
            ..self.clone()
        }
    }

    /// Queues one message, and for an `Item` waits until the connection is back under its bound.
    ///
    /// `Err` means the connection is gone, matching what `mpsc::Sender::send` reported before.
    async fn send(&self, message: Outbound) -> Result<(), ()> {
        let (wire, bytes, item) = match message {
            Outbound::Frame(frame) => {
                let item = matches!(frame, ServerMessage::Item { .. });
                let text = frame.encode();
                let bytes = text.len() as u64;
                (Wire::Text { text, bytes }, bytes, item)
            }
            Outbound::Ping => (Wire::Ping, 0, false),
            Outbound::Pong(payload) => (Wire::Pong(payload), 0, false),
            Outbound::Close { code, reason } => (Wire::Close { code, reason }, 0, false),
        };
        // Charged before the enqueue so a frame is never in the queue uncounted; refunded below if
        // it never got there, because the writer only discounts what it actually wrote.
        if bytes > 0 {
            self.queued
                .fetch_add(bytes, std::sync::atomic::Ordering::SeqCst);
        }
        if self.tx.send(wire).await.is_err() {
            if bytes > 0 {
                self.queued
                    .fetch_sub(bytes, std::sync::atomic::Ordering::SeqCst);
            }
            return Err(());
        }
        if item {
            self.wait_within_bound().await;
        }
        Ok(())
    }

    /// Waits until the queued bytes are back within the bound, the connection ends, or this stream
    /// is cancelled.
    async fn wait_within_bound(&self) {
        loop {
            let drained = self.drained.notified();
            tokio::pin!(drained);
            // Registered *before* the load, and `enable` is what actually registers it: a bare
            // `notified()` future does not subscribe until it is first polled, so a writer that
            // drained between the load and the await would notify nobody and park this producer
            // for a wake-up that already happened.
            drained.as_mut().enable();
            if self.queued.load(std::sync::atomic::Ordering::SeqCst) <= self.bound
                || self.tx.is_closed()
            {
                return;
            }
            // `closed()` is raced rather than only tested above: the writer stopping is the one
            // event that guarantees nothing will ever discount these bytes, and a producer that
            // only woke on `drained` would wait for a notification that is no longer coming.
            match self.cancel.as_ref() {
                Some(cancel) => {
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = self.tx.closed() => return,
                        () = drained => {}
                    }
                }
                None => {
                    tokio::select! {
                        () = self.tx.closed() => return,
                        () = drained => {}
                    }
                }
            }
        }
    }
}

enum Done {
    Stream(String),
}

struct Running {
    task: tokio::task::JoinHandle<()>,
    cancel: tokio_util::sync::CancellationToken,
}

/// One waterfall waiting for a client answer.
///
/// `client_id` is the generation that currently holds it. `None` means the last generation
/// disconnected before answering, so the next answering `$events` stream can deliver the same frame.
pub(crate) struct PendingEvent {
    client_id: Option<String>,
    frame: serde_json::Value,
}

pub(crate) type PendingEvents = Arc<Mutex<BTreeMap<String, PendingEvent>>>;

/// Downlink slots for `$events` cancel frames, keyed by the generation that holds the waterfall.
///
/// A result can arrive on the HTTP RPC of a different connection from the socket that is streaming
/// `$events`, so the slot lives with the pending table rather than inside one WebSocket task.
pub(crate) type EventCancels =
    Arc<Mutex<BTreeMap<String, mpsc::UnboundedSender<serde_json::Value>>>>;

/// Pushes `{ type: "cancel", eventId }` to the generation that was holding the waterfall.
pub(crate) fn publish_event_cancel(cancels: &EventCancels, client_id: &str, event_id: &str) {
    let slots = cancels.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(slot) = slots.get(client_id) {
        let _ = slot.send(serde_json::json!({
            "type": "cancel",
            "eventId": event_id,
        }));
    }
}

/// Serves one browser-compatible Remote stream connection.
///
/// The registry currently exposes unary handlers, so an `open` dispatches one handler and maps its
/// value to a one-item logical stream. The carrier is already stream-shaped: adding true async
/// iterators later changes only the opener, not framing, cancellation, heartbeat, or backpressure.
pub async fn serve(
    socket: WebSocket,
    bus: Arc<EventBus>,
    watch: Arc<Vec<&'static str>>,
    remote: Option<Arc<RemoteRegistry>>,
    connection: Option<Connection>,
    pending: PendingEvents,
    event_cancels: EventCancels,
    event_streams: Arc<EventStreams>,
    shutdown: tokio_util::sync::CancellationToken,
) {
    let peer = connection
        .as_ref()
        .map(|connection| connection.peer().clone());
    let directory = connection.as_ref().map(Connection::directory);
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = Outbox::new(configured_stream_outbox_bytes(), 256);
    let writer_queued = Arc::clone(&out_tx.queued);
    let writer_drained = Arc::clone(&out_tx.drained);
    let mut writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let (wire, bytes) = match message {
                Wire::Text { text, bytes } => (Message::Text(text.into()), bytes),
                Wire::Ping => (Message::Ping(Vec::new().into()), 0),
                Wire::Pong(payload) => (Message::Pong(payload.into()), 0),
                Wire::Close { code, reason } => (
                    Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })),
                    0,
                ),
            };
            let close = matches!(wire, Message::Close(_));
            let failed = sink.send(wire).await.is_err();
            // Discounted after the write resolves, not after the enqueue: the bound is about bytes
            // the connection is still holding, so a slow socket keeps them charged.
            if bytes > 0 {
                writer_queued.fetch_sub(bytes, std::sync::atomic::Ordering::SeqCst);
                writer_drained.notify_waiters();
            }
            if failed || close {
                break;
            }
        }
        // Nothing will drain the backlog again, so anything still waiting on it is released rather
        // than left parked on a connection that has stopped writing.
        writer_queued.store(0, std::sync::atomic::Ordering::SeqCst);
        writer_drained.notify_waiters();
    });

    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<Done>();
    let mut table = StreamTable::new(configured_stream_inbox_bytes());
    let mut tasks: BTreeMap<String, Running> = BTreeMap::new();
    let mut heartbeat = Heartbeat::new();
    let peer_disposed = async {
        match peer.as_ref() {
            Some(peer) => peer.disposed_notify().notified().await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(peer_disposed);
    let mut ticker = tokio::time::interval(configured_heartbeat_interval());
    ticker.tick().await;

    'connection: loop {
        tokio::select! {
            message = stream.next() => {
                if peer_gone(peer.as_ref()) {
                    let _ = out_tx.send(Outbound::Close {
                        code: 1001,
                        reason: "peer left",
                    }).await;
                    break;
                }
                let Some(message) = message else { break };
                let Ok(message) = message else { break };
                match message {
                    Message::Text(text) => {
                        let text = text.as_str();
                        heartbeat.alive();
                        let parsed = match parse_client_message(text) {
                            Ok(message) => message,
                            Err(_) => {
                                let _ = out_tx.send(Outbound::Close {
                                    code: 1008,
                                    reason: "invalid Remote stream request",
                                }).await;
                                break;
                            }
                        };
                        if !receive(
                            &mut table,
                            &mut tasks,
                            &out_tx,
                            &done_tx,
                            parsed,
                            remote.as_ref(),
                            peer.as_ref(),
                            &bus,
                            &watch,
                            &pending,
                            &event_cancels,
                            &event_streams,
                            directory.as_ref(),
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Message::Binary(_) => {
                        let _ = out_tx.send(Outbound::Close {
                            code: 1003,
                            reason: "text messages required",
                        }).await;
                        break;
                    }
                    Message::Pong(_) => heartbeat.alive(),
                    Message::Ping(payload) => {
                        heartbeat.alive();
                        let _ = out_tx.send(Outbound::Pong(payload.to_vec())).await;
                    }
                    Message::Close(_) => break,
                }
            }
            _ = shutdown.cancelled() => {
                break 'connection;
            }
            _ = &mut peer_disposed => {
                let _ = out_tx
                    .send(Outbound::Close {
                        code: 1001,
                        reason: "peer left",
                    })
                    .await;
                break 'connection;
            }
            done = done_rx.recv() => {
                if let Some(Done::Stream(stream_id)) = done {
                    tasks.remove(&stream_id);
                    if let Some(completion) = table.finish(&stream_id, false) {
                        if let Some(violation) = remote_violation(&completion.reason) {
                            let _ = out_tx.send(Outbound::Frame(ServerMessage::Error {
                                stream_id,
                                error: violation.to_failure(),
                            })).await;
                        }
                    }
                }
            }
            _ = ticker.tick() => {
                if peer_gone(peer.as_ref()) {
                    let _ = out_tx.send(Outbound::Close {
                        code: 1001,
                        reason: "peer left",
                    }).await;
                    break 'connection;
                }
                match heartbeat.tick() {
                    girder_core::api::extra::Tick::Ping => {
                        if out_tx.send(Outbound::Ping).await.is_err() {
                            break 'connection;
                        }
                    }
                    girder_core::api::extra::Tick::Verify => {
                        tokio::task::yield_now().await;
                        if heartbeat.verify() {
                            let _ = out_tx.send(Outbound::Close {
                                code: 1001,
                                reason: "Remote stream heartbeat timeout",
                            }).await;
                            break 'connection;
                        }
                        heartbeat.alive();
                    }
                }
            }
        }
    }

    for (_, running) in tasks {
        running.cancel.cancel();
        running.task.abort();
    }
    table.shutdown();
    if let Some(peer) = peer.as_ref() {
        event_streams.revoke(peer.id());
    }
    if let Some(connection) = connection {
        connection.release();
    }
    drop(out_tx);
    if tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer)
        .await
        .is_err()
    {
        writer.abort();
    }
}

async fn receive(
    table: &mut StreamTable,
    tasks: &mut BTreeMap<String, Running>,
    out_tx: &Outbox,
    done_tx: &mpsc::UnboundedSender<Done>,
    message: ClientMessage,
    remote: Option<&Arc<RemoteRegistry>>,
    peer: Option<&Peer>,
    bus: &Arc<EventBus>,
    watch: &[&'static str],
    pending: &PendingEvents,
    event_cancels: &EventCancels,
    event_streams: &Arc<EventStreams>,
    directory: Option<&PeerDirectory>,
) -> bool {
    let stream_id = message.stream_id().to_owned();
    if matches!(message, ClientMessage::Open { .. }) {
        if table.receive(&message, 0) == girder_core::api::extra::Reception::Duplicate {
            let _ = out_tx
                .send(Outbound::Close {
                    code: 1008,
                    reason: "duplicate Remote stream id",
                })
                .await;
            return false;
        }
        let ClientMessage::Open {
            endpoint, payload, ..
        } = message
        else {
            unreachable!("the open branch established this shape");
        };
        if endpoint == "$events" {
            if peer.is_some_and(|peer| peer.require_interactions("$events").is_err()) {
                send_failure(
                    out_tx,
                    &stream_id,
                    "gateway/interactions-forbidden",
                    "Remote event interactions are unavailable",
                    "$events",
                )
                .await;
                let _ = done_tx.send(Done::Stream(stream_id));
                return true;
            }
            if payload != serde_json::json!({"args": {}}) {
                send_failure(
                    out_tx,
                    &stream_id,
                    "gateway/arguments-invalid",
                    "Remote event stream expects args: {}",
                    "$events",
                )
                .await;
                let _ = done_tx.send(Done::Stream(stream_id));
                return true;
            }
            let selected = event_names(watch);
            let mut observed = bus.observe(Some(selected));
            let client_id = match peer {
                Some(peer) => match event_streams.open(peer, "$events", &payload) {
                    Ok(opened) => opened.client_id,
                    Err(error) => {
                        send_failure(
                            out_tx,
                            &stream_id,
                            error.code(),
                            &error.to_string(),
                            "$events",
                        )
                        .await;
                        let _ = table.finish(&stream_id, false);
                        return true;
                    }
                },
                None => next_event_client_id(),
            };
            let wire_stream_id = stream_id.clone();
            let event_streams_for_task = Arc::clone(event_streams);
            let owner = peer.is_none_or(|peer| peer.principal().is_owner());
            let peer_for_task = peer.cloned();
            let directory_for_task = directory.cloned();
            // One real token, shared between the outbox and the `Running` entry: the previous
            // placeholder was never observed by anything, so a cancel could only reach this stream
            // by aborting the task -- including when it was parked on the connection backlog.
            let cancel = tokio_util::sync::CancellationToken::new();
            let out_tx = out_tx.with_cancel(cancel.clone());
            let done_tx = done_tx.clone();
            let pending = Arc::clone(pending);
            let (cancel_tx, mut cancel_rx) = mpsc::unbounded_channel();
            event_cancels
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(client_id.clone(), cancel_tx);
            let event_cancels = Arc::clone(event_cancels);
            let task = tokio::spawn(async move {
                let _detach = DetachClient {
                    pending: Arc::clone(&pending),
                    client_id: client_id.clone(),
                };
                let _release_cancel = ReleaseCancel {
                    cancels: event_cancels,
                    client_id: client_id.clone(),
                };
                let ready = serde_json::json!({
                    "type": "ready",
                    "clientId": client_id,
                    "host": {
                        "home": std::env::var("HOME").unwrap_or_default(),
                    },
                });
                if out_tx
                    .send(Outbound::Frame(ServerMessage::Item {
                        stream_id: wire_stream_id.clone(),
                        value: Some(ready),
                    }))
                    .await
                    .is_err()
                {
                    return;
                }
                if owner {
                    for frame in replay_detached(&pending, &client_id) {
                        if out_tx
                            .send(Outbound::Frame(ServerMessage::Item {
                                stream_id: wire_stream_id.clone(),
                                value: Some(frame),
                            }))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                }
                let mut sequence = 0_u64;
                let mut cancels_open = true;
                loop {
                    tokio::select! {
                        frame = cancel_rx.recv(), if cancels_open => {
                            match frame {
                                Some(value) => {
                                    if out_tx
                                        .send(Outbound::Frame(ServerMessage::Item {
                                            stream_id: wire_stream_id.clone(),
                                            value: Some(value),
                                        }))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                                None => cancels_open = false,
                            }
                        }
                        event = observed.recv() => {
                            let Some(event) = event else { break };
                            let Some(value) = forward_event(
                                &pending,
                                &client_id,
                                &mut sequence,
                                &event,
                                owner,
                                peer_for_task.as_ref(),
                                directory_for_task.as_ref(),
                            ) else {
                                continue;
                            };
                            if out_tx
                                .send(Outbound::Frame(ServerMessage::Item {
                                    stream_id: wire_stream_id.clone(),
                                    value: Some(value),
                                }))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                event_streams_for_task.close(&client_id);
                let _ = done_tx.send(Done::Stream(wire_stream_id));
            });
            tasks.insert(stream_id, Running { task, cancel });
            return true;
        }
        if endpoint == "$events/result" {
            if let Some(peer) = peer {
                let client_id = payload
                    .get("args")
                    .and_then(|args| args.get("clientId"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if let Err(error) = event_streams.assert_answers(peer, client_id, "$events/result")
                {
                    send_failure(
                        out_tx,
                        &stream_id,
                        error.code(),
                        &error.to_string(),
                        "$events/result",
                    )
                    .await;
                    let _ = table.finish(&stream_id, false);
                    return true;
                }
            }
            match settle_result(pending, &payload) {
                Ok(cancel) => {
                    if let Some((client_id, event_id)) = cancel {
                        publish_event_cancel(event_cancels, &client_id, &event_id);
                    }
                    let _ = out_tx
                        .send(Outbound::Frame(ServerMessage::Item {
                            stream_id: stream_id.clone(),
                            value: Some(serde_json::Value::Null),
                        }))
                        .await;
                    let _ = out_tx
                        .send(Outbound::Frame(ServerMessage::End {
                            stream_id: stream_id.clone(),
                        }))
                        .await;
                }
                Err(message) => {
                    send_failure(
                        out_tx,
                        &stream_id,
                        "gateway/protocol",
                        &message,
                        "$events/result",
                    )
                    .await;
                }
            }
            let _ = table.finish(&stream_id, false);
            return true;
        }
        let Some(remote) = remote.cloned() else {
            send_failure(
                out_tx,
                &stream_id,
                "gateway/service-unavailable",
                "Remote registry is unavailable",
                &endpoint,
            )
            .await;
            let _ = done_tx.send(Done::Stream(stream_id));
            return true;
        };
        let Some((namespace, method)) = endpoint.split_once('/') else {
            send_failure(
                out_tx,
                &stream_id,
                "gateway/ambiguous-endpoint",
                "Remote endpoint must be namespace/method",
                &endpoint,
            )
            .await;
            let _ = done_tx.send(Done::Stream(stream_id));
            return true;
        };
        let namespace = namespace.to_owned();
        let method = method.to_owned();
        let stream_id_for_task = stream_id.clone();
        let out_tx = out_tx.clone();
        let done_tx = done_tx.clone();
        let args = match strict_business_args(&payload) {
            Ok(args) => args,
            Err(message) => {
                send_failure(
                    &out_tx,
                    &stream_id,
                    "gateway/arguments-invalid",
                    message,
                    &endpoint,
                )
                .await;
                let _ = table.finish(&stream_id, false);
                return true;
            }
        };
        let call = match peer {
            Some(peer) => match girder_core::api::gateway::admitted_call_for(peer, &endpoint, args)
            {
                Ok(call) => call,
                Err(error) => {
                    send_failure(
                        &out_tx,
                        &stream_id,
                        error.code(),
                        &error.to_string(),
                        &endpoint,
                    )
                    .await;
                    let _ = table.finish(&stream_id, false);
                    return true;
                }
            },
            None => RemoteCall {
                args,
                peer: String::new(),
            },
        };
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = if remote.is_streaming(&namespace, &method) {
            let Some(uplink) = table.inbox(&stream_id) else {
                send_failure(
                    &out_tx,
                    &stream_id,
                    "gateway/method-unavailable",
                    "Remote stream inbox is unavailable",
                    &endpoint,
                )
                .await;
                let _ = done_tx.send(Done::Stream(stream_id));
                return true;
            };
            match remote.stream_method(&namespace, &method, &call) {
                Ok(handler) => {
                    let cancel_for_open = cancel.clone();
                    // Bound to this stream's token so a cancel releases it from the connection
                    // backlog at once, rather than leaving it parked until the socket drains --
                    // upstream races the drain against the abort signal for the same reason
                    // (`stream-server.ts:339-352`).
                    let out_tx = out_tx.with_cancel(cancel.clone());
                    tokio::spawn(async move {
                        let window = girder_core::api::extra::UplinkWindow::for_stream(
                            &stream_id_for_task,
                            uplink.max_bytes(),
                        );
                        let (open, mut items) =
                            StreamOpen::with_window(call, uplink, cancel_for_open.clone(), window);
                        let producer = handler(open);
                        tokio::pin!(producer);
                        loop {
                            tokio::select! {
                                () = cancel_for_open.cancelled() => {
                                    return;
                                }
                                () = &mut producer => {
                                    // Drain any items queued right before the producer returned so
                                    // short streams (e.g. baseline-only or immediate status frames)
                                    // never lose their final frames to select! scheduling.
                                    while let Ok(item) = items.try_recv() {
                                        match item {
                                            Ok(value) => {
                                                if out_tx
                                                    .send(Outbound::Frame(ServerMessage::Item {
                                                        stream_id: stream_id_for_task.clone(),
                                                        value: Some(value),
                                                    }))
                                                    .await
                                                    .is_err()
                                                {
                                                    let _ = done_tx.send(Done::Stream(stream_id_for_task));
                                                    return;
                                                }
                                            }
                                            Err(error) => {
                                                send_remote_error(
                                                    &out_tx,
                                                    &stream_id_for_task,
                                                    error,
                                                    &namespace,
                                                    &method,
                                                )
                                                .await;
                                                let _ = done_tx.send(Done::Stream(stream_id_for_task));
                                                return;
                                            }
                                        }
                                    }
                                    let _ = out_tx
                                        .send(Outbound::Frame(ServerMessage::End {
                                            stream_id: stream_id_for_task.clone(),
                                        }))
                                        .await;
                                    break;
                                }
                                item = items.recv() => {
                                    match item {
                                        Some(Ok(value)) => {
                                            if out_tx
                                                .send(Outbound::Frame(ServerMessage::Item {
                                                    stream_id: stream_id_for_task.clone(),
                                                    value: Some(value),
                                                }))
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                        Some(Err(error)) => {
                                            send_remote_error(
                                                &out_tx,
                                                &stream_id_for_task,
                                                error,
                                                &namespace,
                                                &method,
                                            )
                                            .await;
                                            let _ = done_tx.send(Done::Stream(stream_id_for_task));
                                            return;
                                        }
                                        None => {
                                            let _ = out_tx
                                                .send(Outbound::Frame(ServerMessage::End {
                                                    stream_id: stream_id_for_task.clone(),
                                                }))
                                                .await;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let _ = done_tx.send(Done::Stream(stream_id_for_task));
                    })
                }
                Err(error) => {
                    send_remote_error(&out_tx, &stream_id, error, &namespace, &method).await;
                    let _ = done_tx.send(Done::Stream(stream_id));
                    return true;
                }
            }
        } else {
            tokio::spawn(async move {
                match remote.dispatch_rpc(&namespace, &method, call).await {
                    Ok(maybe) => {
                        let _ = out_tx
                            .send(Outbound::Frame(ServerMessage::Item {
                                stream_id: stream_id_for_task.clone(),
                                value: maybe.map(|r| r.value),
                            }))
                            .await;
                        let _ = out_tx
                            .send(Outbound::Frame(ServerMessage::End {
                                stream_id: stream_id_for_task.clone(),
                            }))
                            .await;
                    }
                    Err(error) => {
                        send_remote_error(&out_tx, &stream_id_for_task, error, &namespace, &method)
                            .await;
                    }
                }
                let _ = done_tx.send(Done::Stream(stream_id_for_task));
            })
        };
        tasks.insert(stream_id, Running { task, cancel });
        return true;
    }

    let reception = table.receive(
        &message,
        serde_json::to_string(&message_to_value(&message)).map_or(0, |text| text.len() as u64),
    );
    if matches!(message, ClientMessage::Cancel { .. }) {
        if let Some(running) = tasks.remove(&stream_id) {
            running.cancel.cancel();
            running.task.abort();
        }
        let _ = table.finish(&stream_id, false);
        return true;
    }
    let violation = table.abort_reason(&stream_id).and_then(|reason| {
        if let girder_core::api::extra::AbortReason::Remote(violation) = reason {
            Some(violation.to_failure())
        } else {
            None
        }
    });
    if let Some(error) = violation {
        if let Some(running) = tasks.remove(&stream_id) {
            running.cancel.cancel();
            running.task.abort();
        }
        let _ = out_tx
            .send(Outbound::Frame(ServerMessage::Error {
                stream_id: stream_id.clone(),
                error,
            }))
            .await;
        let _ = table.finish(&stream_id, false);
        return true;
    }
    match reception {
        girder_core::api::extra::Reception::Routed
        | girder_core::api::extra::Reception::Dropped => true,
        girder_core::api::extra::Reception::Duplicate
        | girder_core::api::extra::Reception::Opened => true,
    }
}

/// The method arguments inside a Gateway Remote payload.
///
/// The browser sends `{ args: { ...fields } }` and the host reads the inner object. A payload that
/// is already the argument object stays as it is, so an older caller that opened a stream with the
/// fields at the top level still reaches the method.
pub(crate) fn business_args(payload: serde_json::Value) -> serde_json::Value {
    let Some(object) = payload.as_object() else {
        return payload;
    };
    if object.len() == 1
        && let Some(args) = object.get("args").filter(|value| value.is_object())
    {
        return args.clone();
    }
    payload
}

fn strict_business_args(payload: &serde_json::Value) -> Result<serde_json::Value, &'static str> {
    let Some(object) = payload.as_object() else {
        return Err("Remote stream payload must contain exactly one args object");
    };
    if object.contains_key("args") {
        if object.len() != 1 {
            return Err("Remote stream payload must contain exactly one args object");
        }
        return object
            .get("args")
            .filter(|value| value.is_object())
            .cloned()
            .ok_or("Remote stream payload must contain exactly one args object");
    }
    Ok(payload.clone())
}

fn event_names(watch: &[&'static str]) -> Vec<&'static str> {
    let allowlisted = girder_core::forwarded_event_names();
    let selected: Vec<&'static str> = allowlisted
        .iter()
        .copied()
        .filter(|name| watch.contains(name))
        .collect();
    selected
}

fn forward_event(
    pending: &PendingEvents,
    client_id: &str,
    sequence: &mut u64,
    event: &girder_core::ObservedEvent,
    owner: bool,
    peer: Option<&Peer>,
    directory: Option<&PeerDirectory>,
) -> Option<serde_json::Value> {
    let entry = girder_core::forwarded_event(event.name)?;
    let args = match &event.args {
        serde_json::Value::Array(items) => items.clone(),
        serde_json::Value::Null => Vec::new(),
        other => vec![other.clone()],
    };
    girder_core::validate_args(event.name, &args).ok()?;
    let resources = girder_core::resources_of(event.name, &args).ok()?;
    let restricted = resources.iter().any(|resource| !resource.is_global());
    if !owner
        && restricted
        && (peer.is_none()
            || directory.is_none_or(|directory| {
                !directory.allows_resources(peer.expect("checked above"), event.name, &resources)
            }))
    {
        return None;
    }
    match entry.delivery() {
        ForwardDelivery::Emit => Some(serde_json::json!({
            "type": "emit",
            "event": event.name,
            "args": args,
        })),
        ForwardDelivery::Waterfall => {
            let request = args.first()?;
            let agent = request.get(girder_core::AGENT_FIELD)?.as_str()?;
            let projected = girder_core::project_request(event.name, agent, request).ok()?;
            *sequence = sequence.saturating_add(1);
            let event_id = format!("{client_id}-{sequence}");
            let frame = serde_json::json!({
                "type": "waterfall",
                "event": event.name,
                "eventId": event_id,
                "agentId": projected.agent_id(),
                "request": projected.request(),
            });
            pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(
                    event_id,
                    PendingEvent {
                        client_id: Some(client_id.to_owned()),
                        frame: frame.clone(),
                    },
                );
            Some(frame)
        }
    }
}

pub(crate) fn settle_result(
    pending: &PendingEvents,
    payload: &serde_json::Value,
) -> Result<Option<(String, String)>, String> {
    let args = payload
        .get("args")
        .ok_or_else(|| "Remote event result requires args".to_owned())?;
    let client_id = args
        .get("clientId")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Remote event result requires clientId".to_owned())?;
    let event_id = args
        .get("eventId")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Remote event result requires eventId".to_owned())?;
    let kind = args
        .get("outcome")
        .and_then(|outcome| outcome.get("kind"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "Remote event result requires an outcome".to_owned())?;
    if !matches!(kind, "next" | "result" | "rejected") {
        return Err("Remote event result outcome is not recognised".to_owned());
    }
    let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
    let Some(record) = pending.get(event_id) else {
        // Settlement and reconnect can race. A result for an event that already
        // finished is an idempotent success.
        return Ok(None);
    };
    if record.client_id.as_deref() != Some(client_id) {
        // The frame now belongs to a newer generation. The old result must not
        // remove it or fail the call.
        return Ok(None);
    }
    let frame = pending.remove(event_id).map(|record| record.frame);
    if let Some(call_id) = frame
        .as_ref()
        .and_then(|frame| frame.get("request"))
        .and_then(|request| request.get("wait"))
        .and_then(|wait| wait.get("callId"))
        .and_then(serde_json::Value::as_str)
    {
        let value = if kind == "result" {
            args.get("outcome")
                .and_then(|outcome| outcome.get("value"))
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        };
        let _ = girder_core::complete_user_question(call_id, value);
    } else if frame
        .as_ref()
        .and_then(|frame| frame.get("event"))
        .and_then(serde_json::Value::as_str)
        == Some("approval/request")
    {
        if let Some(call_id) = frame
            .as_ref()
            .and_then(|frame| frame.get("request"))
            .and_then(|request| request.get("callId"))
            .and_then(serde_json::Value::as_str)
        {
            let outcome = match kind {
                "result" => args
                    .get("outcome")
                    .and_then(|outcome| outcome.get("value"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("rejected")
                    .to_owned(),
                "next" => "next".to_owned(),
                "rejected" => {
                    if let Some(error) = args.get("outcome").and_then(|o| o.get("error")) {
                        let name = error
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("Error");
                        let code = error
                            .get("code")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let message = error
                            .get("message")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let details = error.get("details");
                        let mut summary = format!("rejected:{name}");
                        if !code.is_empty() {
                            summary.push(':');
                            summary.push_str(code);
                        }
                        if !message.is_empty() {
                            summary.push_str(": ");
                            summary.push_str(message);
                        }
                        if let Some(details) = details {
                            summary.push_str(" | details=");
                            summary.push_str(&details.to_string());
                        }
                        summary
                    } else {
                        "rejected".to_owned()
                    }
                }
                _ => "rejected".to_owned(),
            };
            let _ = girder_core::complete_approval(call_id, &outcome);
        }
    }
    Ok(Some((client_id.to_owned(), event_id.to_owned())))
}

struct ReleaseCancel {
    cancels: EventCancels,
    client_id: String,
}

impl Drop for ReleaseCancel {
    fn drop(&mut self) {
        self.cancels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.client_id);
    }
}

fn peer_gone(peer: Option<&Peer>) -> bool {
    peer.is_some_and(|peer| !peer.is_live())
}

fn next_event_client_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "events-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

struct DetachClient {
    pending: PendingEvents,
    client_id: String,
}

impl Drop for DetachClient {
    fn drop(&mut self) {
        detach_client(&self.pending, &self.client_id);
    }
}

fn detach_client(pending: &PendingEvents, client_id: &str) {
    for record in pending
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values_mut()
    {
        if record.client_id.as_deref() == Some(client_id) {
            record.client_id = None;
        }
    }
}

fn replay_detached(pending: &PendingEvents, client_id: &str) -> Vec<serde_json::Value> {
    let mut frames = Vec::new();
    for record in pending
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .values_mut()
    {
        if record.client_id.is_none() {
            record.client_id = Some(client_id.to_owned());
            frames.push(record.frame.clone());
        }
    }
    frames
}

fn message_to_value(message: &ClientMessage) -> serde_json::Value {
    match message {
        ClientMessage::Item { stream_id, value } => {
            let mut map = serde_json::Map::new();
            map.insert(
                "type".to_owned(),
                serde_json::Value::String("item".to_owned()),
            );
            map.insert(
                "streamId".to_owned(),
                serde_json::Value::String(stream_id.clone()),
            );
            if let Some(value) = value {
                map.insert("value".to_owned(), value.clone());
            }
            serde_json::Value::Object(map)
        }
        ClientMessage::End { stream_id } => {
            serde_json::json!({"type": "end", "streamId": stream_id})
        }
        ClientMessage::Cancel { stream_id } => {
            serde_json::json!({"type": "cancel", "streamId": stream_id})
        }
        ClientMessage::Open { .. } => serde_json::Value::Null,
    }
}

async fn send_failure(out_tx: &Outbox, stream_id: &str, code: &str, message: &str, endpoint: &str) {
    let mut details = serde_json::Map::new();
    details.insert(
        "endpoint".to_owned(),
        serde_json::Value::String(endpoint.to_owned()),
    );
    let _ = out_tx
        .send(Outbound::Frame(ServerMessage::Error {
            stream_id: stream_id.to_owned(),
            error: StreamFailure::new(code, message, details),
        }))
        .await;
}

async fn send_remote_error(
    out_tx: &Outbox,
    stream_id: &str,
    error: RemoteError,
    namespace: &str,
    method: &str,
) {
    let mut details = serde_json::Map::new();
    details.insert(
        "endpoint".to_owned(),
        serde_json::Value::String(format!("{namespace}/{method}")),
    );
    let _ = out_tx
        .send(Outbound::Frame(ServerMessage::Error {
            stream_id: stream_id.to_owned(),
            error: StreamFailure::new(error.wire_code(), error.to_string(), details),
        }))
        .await;
}

fn remote_violation(reason: &girder_core::api::extra::AbortReason) -> Option<&UplinkViolation> {
    match reason {
        girder_core::api::extra::AbortReason::Remote(violation) => Some(violation),
        girder_core::api::extra::AbortReason::NotAborted
        | girder_core::api::extra::AbortReason::Local => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Outbound, Outbox, PendingEvent, PendingEvents, STREAM_OUTBOX_BYTES, ServerMessage, Wire,
        detach_client, replay_detached, settle_result,
    };

    /// An `Item` frame whose encoded size is at least `bytes`.
    fn item_of(bytes: usize) -> Outbound {
        Outbound::Frame(ServerMessage::Item {
            stream_id: "s1".to_owned(),
            value: Some(serde_json::Value::String("x".repeat(bytes))),
        })
    }

    /// Drains one frame the way the real writer does: take it off the queue, discount its bytes,
    /// then wake whoever is waiting on the backlog.
    ///
    /// Awaits the frame rather than polling for it: the producer runs on its own task, so a
    /// `try_recv` here races the spawn and fails on an empty queue that is about to be filled.
    async fn drain_one(outbox: &Outbox, rx: &mut tokio::sync::mpsc::Receiver<Wire>) {
        let wire = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("a frame was queued")
            .expect("the queue is open");
        if let Wire::Text { bytes, .. } = wire {
            outbox
                .queued
                .fetch_sub(bytes, std::sync::atomic::Ordering::SeqCst);
        }
        outbox.drained.notify_waiters();
    }

    /// Starts a send on its own task, because a send that is over the bound does not return until
    /// something drains -- awaiting it inline would hang the test rather than observe the pause.
    fn send_on_task(outbox: &Outbox, message: Outbound) -> tokio::task::JoinHandle<Result<(), ()>> {
        let outbox = outbox.clone();
        tokio::spawn(async move { outbox.send(message).await })
    }

    /// Lets a spawned send reach its parking point and reports whether it is still there.
    ///
    /// Asserting *not finished* is the safe direction under load: a slow machine can only make a
    /// task less likely to have completed, so this cannot produce a false pass.
    async fn still_waiting(handle: &tokio::task::JoinHandle<Result<(), ()>>) -> bool {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        !handle.is_finished()
    }

    #[tokio::test]
    async fn an_item_that_fits_the_bound_does_not_wait() {
        // The ordinary case, and the one a wrong comparison would break: a connection with room
        // must not pay a round trip through the writer before its producer may continue.
        let (outbox, mut rx) = Outbox::new(STREAM_OUTBOX_BYTES, 8);

        tokio::time::timeout(std::time::Duration::from_secs(1), outbox.send(item_of(16)))
            .await
            .expect("a frame within the bound returns without waiting")
            .expect("queued");

        assert!(
            matches!(rx.try_recv(), Ok(Wire::Text { .. })),
            "the frame reached the writer queue"
        );
    }

    #[tokio::test]
    async fn a_producer_over_the_bound_waits_until_the_writer_drains() {
        // The whole point of the bound: once the connection is holding more than it may, the
        // producer stops reading its source instead of queueing more.
        let (outbox, mut rx) = Outbox::new(64, 8);

        let first = send_on_task(&outbox, item_of(256));
        assert!(
            still_waiting(&first).await,
            "a frame that put the connection over its bound must park its producer"
        );

        drain_one(&outbox, &mut rx).await;

        tokio::time::timeout(std::time::Duration::from_secs(1), first)
            .await
            .expect("the drained backlog released the producer")
            .expect("the task did not panic")
            .expect("the send succeeded");
    }

    #[tokio::test]
    async fn a_terminal_frame_goes_out_while_the_connection_is_over_its_bound() {
        // Upstream's `sendFailure` never waits: a stream that failed has to be able to say so, and
        // a backlogged connection is exactly when it matters. An `End` or `Error` parked behind
        // the bound would strand the client waiting for a terminator that cannot come.
        let (outbox, _rx) = Outbox::new(1, 8);
        let parked = send_on_task(&outbox, item_of(512));
        assert!(
            still_waiting(&parked).await,
            "the fixture is only meaningful while the connection is actually over its bound"
        );

        for terminal in [
            Outbound::Frame(ServerMessage::End {
                stream_id: "s1".to_owned(),
            }),
            Outbound::Close {
                code: 1011,
                reason: "done",
            },
            Outbound::Ping,
        ] {
            tokio::time::timeout(std::time::Duration::from_millis(500), outbox.send(terminal))
                .await
                .expect("a non-item frame never waits on the backlog")
                .expect("queued");
        }
    }

    #[tokio::test]
    async fn a_cancelled_stream_leaves_the_backlog_at_once() {
        // Without this a cancelled stream stays parked until the socket drains, so cancelling is
        // only as fast as the slowest reader on the connection.
        let (outbox, _rx) = Outbox::new(1, 8);
        let cancel = tokio_util::sync::CancellationToken::new();
        let outbox = outbox.with_cancel(cancel.clone());

        let waiting = send_on_task(&outbox, item_of(512));
        assert!(
            still_waiting(&waiting).await,
            "the producer must be parked before cancelling proves anything"
        );

        cancel.cancel();

        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("cancelling released the producer")
            .expect("the task did not panic")
            .expect("the frame had already been queued, so the send itself succeeded");
    }

    #[tokio::test]
    async fn a_closed_connection_releases_a_waiting_producer() {
        // The writer stops on a socket error and nothing will ever discount those bytes again. A
        // producer still waiting on them would be a task that never finishes and never reports.
        let (outbox, rx) = Outbox::new(1, 8);
        let waiting = send_on_task(&outbox, item_of(512));
        assert!(
            still_waiting(&waiting).await,
            "the producer must be parked before closing proves anything"
        );

        drop(rx);

        tokio::time::timeout(std::time::Duration::from_secs(1), waiting)
            .await
            .expect("the closed connection released the producer")
            .expect("the task did not panic")
            .expect("the frame had already been queued, so the send itself succeeded");
    }

    #[tokio::test]
    async fn a_single_frame_larger_than_the_bound_is_not_a_permanent_stall() {
        // The reason the bound is checked after the enqueue rather than before it. Checking first
        // would refuse or park this frame on a bound it can never satisfy; checking after lets it
        // through and simply pauses until the writer has taken it.
        let (outbox, mut rx) = Outbox::new(8, 8);

        let oversized = send_on_task(&outbox, item_of(1024));
        drain_one(&outbox, &mut rx).await;

        tokio::time::timeout(std::time::Duration::from_secs(1), oversized)
            .await
            .expect("an oversized frame makes progress once the writer takes it")
            .expect("the task did not panic")
            .expect("queued");

        assert_eq!(
            outbox.queued.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the writer discounted exactly what was charged"
        );
    }

    #[tokio::test]
    async fn a_send_to_a_closed_connection_refunds_its_bytes() {
        // A frame that never reached the queue is a frame the writer will never discount, so
        // charging it would raise the floor of the counter permanently and eventually pause every
        // stream on a connection that is not actually backlogged.
        let (outbox, rx) = Outbox::new(STREAM_OUTBOX_BYTES, 8);
        drop(rx);

        outbox
            .send(item_of(512))
            .await
            .expect_err("the connection is gone");

        assert_eq!(
            outbox.queued.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the refund leaves the counter where it started"
        );
    }

    #[test]
    fn the_outbox_bound_is_upstreams_default() {
        // `api/gateway/src/index.ts:150`. A deployment reading upstream's documentation gets the
        // behaviour it describes only if the number matches.
        assert_eq!(STREAM_OUTBOX_BYTES, 1_048_576);
    }

    fn pending_with(id: &str, client_id: Option<&str>) -> (String, PendingEvent) {
        let frame = serde_json::json!({
            "type": "waterfall",
            "event": "approval/request",
            "eventId": id,
            "agentId": "agent-1",
            "request": {"prompt": "ship?"},
        });
        (
            id.to_owned(),
            PendingEvent {
                client_id: client_id.map(str::to_owned),
                frame,
            },
        )
    }

    #[test]
    fn a_disconnected_generation_releases_its_waterfall_for_the_next_one() {
        let (first_id, first) = pending_with("events-1-1", Some("events-1"));
        let (other_id, other) = pending_with("events-2-1", Some("events-2"));
        let pending: PendingEvents =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::from([
                (first_id, first),
                (other_id, other),
            ])));

        detach_client(&pending, "events-1");
        let replayed = replay_detached(&pending, "events-3");
        settle_result(
            &pending,
            &serde_json::json!({
                "args": {
                    "clientId": "events-1",
                    "eventId": "events-1-1",
                    "outcome": {"kind": "next"},
                }
            }),
        )
        .expect("a superseded generation is ignored");
        assert!(
            pending
                .lock()
                .expect("pending lock")
                .contains_key("events-1-1"),
            "the old result must leave the replayed waterfall in place"
        );

        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0]["eventId"], "events-1-1");
        settle_result(
            &pending,
            &serde_json::json!({
                "args": {
                    "clientId": "events-3",
                    "eventId": "events-1-1",
                    "outcome": {"kind": "next"},
                }
            }),
        )
        .expect("the new generation answers the replayed waterfall")
        .expect("settling the current generation cancels that waterfall");
        let remaining = pending.lock().expect("pending lock");
        assert!(!remaining.contains_key("events-1-1"));
        assert!(remaining.contains_key("events-2-1"));
    }

    #[test]
    fn a_result_delivers_the_answer_to_the_waiting_question() {
        let (id, mut event) = pending_with("events-4-1", Some("events-4"));
        event.frame["request"] = serde_json::json!({
            "questions": [{"id": "q1", "question": "Continue?"}],
            "wait": {"callId": "call-question"},
        });
        let pending: PendingEvents = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::BTreeMap::from([(id, event)]),
        ));
        let receiver = girder_core::wait_user_question("call-question");
        settle_result(
            &pending,
            &serde_json::json!({
                "args": {
                    "clientId": "events-4",
                    "eventId": "events-4-1",
                    "outcome": {"kind": "result", "value": {"answers": [{"id": "q1", "selected": ["Yes"]}]}}
                }
            }),
        )
        .expect("the owner settles the question");
        let answer = receiver
            .blocking_recv()
            .expect("the tool receives the answer");
        assert_eq!(answer["answers"][0]["selected"][0], "Yes");
    }
}
