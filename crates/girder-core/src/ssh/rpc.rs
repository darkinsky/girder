//! Length-prefixed JSON RPC peer matching DSH `packages/ssh/ssh/src/protocol.ts`.
//!
//! Wire version [`SSH_PROTOCOL_VERSION`]. Frames are `request` / `result` / `error` / `cancel`.
//! Heartbeat, close, `process.terminate`, and `fs.streamClose` have reserved pending capacity.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Wire version shared with the remote helper.
pub const SSH_PROTOCOL_VERSION: u32 = 3;

/// Maximum ordinary pending requests (DSH default).
pub const SSH_MAX_PENDING: usize = 128;

/// Default max JSON payload bytes per frame.
pub const SSH_MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// One RPC frame on the wire.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Frame {
    /// Client → helper operation.
    Request {
        /// Correlation id.
        id: String,
        /// Method name (`hello`, `heartbeat`, `process.prepare`, …).
        method: String,
        /// JSON params.
        params: serde_json::Value,
    },
    /// Successful reply.
    Result {
        /// Correlation id.
        id: String,
        /// Result payload.
        value: serde_json::Value,
    },
    /// Failed reply.
    Error {
        /// Correlation id.
        id: String,
        /// Structured error.
        error: RpcErrorBody,
    },
    /// Cancel an in-flight request (no rollback of completed remote mutations).
    Cancel {
        /// Correlation id.
        id: String,
    },
}

/// Structured remote error body.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcErrorBody {
    /// Error name.
    pub name: String,
    /// Human message.
    pub message: String,
    /// Optional typed code (filesystem / sandbox).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

/// Why the peer failed.
#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// No capacity for another ordinary request.
    #[error("SSH helper pending request limit reached")]
    PendingLimit,

    /// Frame too large or malformed.
    #[error("SSH helper frame error: {0}")]
    Frame(String),

    /// Remote returned an error frame.
    #[error("SSH remote operation failed: {0}")]
    Remote(String),

    /// Transport closed mid-operation.
    #[error("SSH connection lost; remote operation outcome and cleanup are unknown")]
    Disconnected,

    /// Local cancellation.
    #[error("SSH operation cancelled; a completed remote mutation is not rolled back")]
    Cancelled,

    /// Administrative deadline exceeded.
    #[error("SSH helper request timed out")]
    Timeout,
}

/// Classifies methods that reserve dedicated pending slots.
fn request_class(method: &str) -> &'static str {
    match method {
        "heartbeat" | "close" | "process.terminate" | "fs.streamClose" => "management",
        _ => "ordinary",
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_request_id() -> String {
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("girder-ssh-{n}")
}

/// Encodes one frame as `u32 BE length` + UTF-8 JSON.
#[must_use]
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, RpcError> {
    let body = serde_json::to_vec(frame).map_err(|e| RpcError::Frame(e.to_string()))?;
    if body.is_empty() || body.len() > SSH_MAX_FRAME_BYTES {
        return Err(RpcError::Frame(format!(
            "invalid frame length {}",
            body.len()
        )));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

/// Decodes the JSON body of one frame (without the length header).
pub fn decode_frame_body(body: &[u8]) -> Result<Frame, RpcError> {
    serde_json::from_slice(body).map_err(|e| RpcError::Frame(e.to_string()))
}

type PendingMap = HashMap<String, oneshot::Sender<Result<serde_json::Value, RpcError>>>;

/// Client-side peer over a bidirectional byte stream.
pub struct SshRpcPeer {
    writer: Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>,
    pending: Arc<Mutex<PendingMap>>,
    max_pending: usize,
    max_frame_bytes: usize,
    failure: Arc<Mutex<Option<RpcError>>>,
    cancel: CancellationToken,
    reader_task: tokio::task::JoinHandle<()>,
}

impl SshRpcPeer {
    /// Spawns a reader loop on `input` and writes on `output`.
    pub fn start<R, W>(input: R, output: W, max_frame_bytes: usize, max_pending: usize) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let failure = Arc::new(Mutex::new(None));
        let cancel = CancellationToken::new();
        let writer = Arc::new(Mutex::new(
            Box::new(output) as Box<dyn AsyncWrite + Send + Unpin>
        ));

        let pending_r = Arc::clone(&pending);
        let failure_r = Arc::clone(&failure);
        let cancel_r = cancel.clone();
        let reader_task = tokio::spawn(async move {
            if let Err(error) = read_loop(
                input,
                Arc::clone(&pending_r),
                max_frame_bytes,
                cancel_r.clone(),
            )
            .await
            {
                let mut guard = failure_r.lock().await;
                if guard.is_none() {
                    *guard = Some(error.clone());
                }
                fail_all(&pending_r, error).await;
                cancel_r.cancel();
            }
        });

        Self {
            writer,
            pending,
            max_pending,
            max_frame_bytes,
            failure,
            cancel,
            reader_task,
        }
    }

    /// Sends one request and waits for a validated JSON value.
    pub async fn request(
        &self,
        method: &str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, RpcError> {
        {
            let fail = self.failure.lock().await;
            if let Some(error) = fail.as_ref() {
                return Err(error.clone());
            }
        }
        let kind = request_class(method);
        {
            let pending = self.pending.lock().await;
            let ordinary = pending.len();
            if kind == "ordinary" && ordinary >= self.max_pending {
                return Err(RpcError::PendingLimit);
            }
        }
        let id = next_request_id();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().await;
            pending.insert(id.clone(), tx);
        }
        let frame = Frame::Request {
            id: id.clone(),
            method: method.to_owned(),
            params,
        };
        let bytes = encode_frame(&frame)?;
        if bytes.len() - 4 > self.max_frame_bytes {
            self.pending.lock().await.remove(&id);
            return Err(RpcError::Frame("frame exceeds maxFrameBytes".to_owned()));
        }
        {
            let mut writer = self.writer.lock().await;
            if let Err(error) = writer.write_all(&bytes).await {
                self.pending.lock().await.remove(&id);
                return Err(RpcError::Frame(error.to_string()));
            }
            let _ = writer.flush().await;
        }

        tokio::select! {
            () = self.cancel.cancelled() => {
                self.pending.lock().await.remove(&id);
                Err(RpcError::Disconnected)
            }
            () = tokio::time::sleep(timeout) => {
                let _ = self.send_cancel(&id).await;
                self.pending.lock().await.remove(&id);
                Err(RpcError::Timeout)
            }
            result = rx => {
                match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(RpcError::Disconnected),
                }
            }
        }
    }

    async fn send_cancel(&self, id: &str) -> Result<(), RpcError> {
        let bytes = encode_frame(&Frame::Cancel { id: id.to_owned() })?;
        let mut writer = self.writer.lock().await;
        writer
            .write_all(&bytes)
            .await
            .map_err(|e| RpcError::Frame(e.to_string()))?;
        let _ = writer.flush().await;
        Ok(())
    }

    /// Closes the peer and fails all pending requests.
    pub async fn close(&self, error: RpcError) {
        {
            let mut fail = self.failure.lock().await;
            if fail.is_none() {
                *fail = Some(error.clone());
            }
        }
        fail_all(&self.pending, error).await;
        self.cancel.cancel();
        self.reader_task.abort();
    }

    /// Whether the peer has already failed.
    pub async fn is_failed(&self) -> bool {
        self.failure.lock().await.is_some()
    }
}

async fn fail_all(pending: &Arc<Mutex<PendingMap>>, error: RpcError) {
    let mut guard = pending.lock().await;
    for (_, tx) in guard.drain() {
        let _ = tx.send(Err(error.clone()));
    }
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut input: R,
    pending: Arc<Mutex<PendingMap>>,
    max_frame_bytes: usize,
    cancel: CancellationToken,
) -> Result<(), RpcError> {
    loop {
        if cancel.is_cancelled() {
            return Err(RpcError::Disconnected);
        }
        let mut header = [0u8; 4];
        input
            .read_exact(&mut header)
            .await
            .map_err(|_| RpcError::Disconnected)?;
        let size = u32::from_be_bytes(header) as usize;
        if size == 0 || size > max_frame_bytes {
            return Err(RpcError::Frame(format!("invalid frame length {size}")));
        }
        let mut body = vec![0u8; size];
        input
            .read_exact(&mut body)
            .await
            .map_err(|_| RpcError::Disconnected)?;
        let frame = decode_frame_body(&body)?;
        match frame {
            Frame::Result { id, value } => {
                if let Some(tx) = pending.lock().await.remove(&id) {
                    let _ = tx.send(Ok(value));
                }
            }
            Frame::Error { id, error } => {
                if let Some(tx) = pending.lock().await.remove(&id) {
                    let _ = tx.send(Err(RpcError::Remote(format!(
                        "{}: {}",
                        error.name, error.message
                    ))));
                }
            }
            Frame::Request { .. } | Frame::Cancel { .. } => {
                // Client peer ignores inbound requests/cancels (helper is the server).
            }
        }
    }
}

/// In-memory duplex for unit tests: a channel-backed writer that feeds a reader.
pub fn memory_pair() -> (MemoryReader, MemoryWriter) {
    let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();
    (
        MemoryReader {
            rx,
            buf: Vec::new(),
        },
        MemoryWriter { tx },
    )
}

/// Test reader half.
pub struct MemoryReader {
    rx: mpsc::UnboundedReceiver<Vec<u8>>,
    buf: Vec<u8>,
}

/// Test writer half.
pub struct MemoryWriter {
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl AsyncRead for MemoryReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        loop {
            if !self.buf.is_empty() {
                let n = buf.remaining().min(self.buf.len());
                buf.put_slice(&self.buf[..n]);
                self.buf.drain(..n);
                return std::task::Poll::Ready(Ok(()));
            }
            match self.rx.poll_recv(cx) {
                std::task::Poll::Ready(Some(chunk)) => {
                    self.buf = chunk;
                }
                std::task::Poll::Ready(None) => {
                    return std::task::Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "closed",
                    )));
                }
                std::task::Poll::Pending => return std::task::Poll::Pending,
            }
        }
    }
}

impl AsyncWrite for MemoryWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<Result<usize, std::io::Error>> {
        self.tx
            .send(buf.to_vec())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "closed"))?;
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), std::io::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let frame = Frame::Request {
            id: "1".into(),
            method: "heartbeat".into(),
            params: serde_json::json!({}),
        };
        let bytes = encode_frame(&frame).unwrap();
        let size = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
        let decoded = decode_frame_body(&bytes[4..4 + size]).unwrap();
        assert_eq!(decoded, frame);
    }

    #[tokio::test]
    async fn peer_ignores_unsolicited_result() {
        let (client_r, mut server_w) = memory_pair();
        let (_server_r, client_w) = memory_pair();
        let peer = SshRpcPeer::start(client_r, client_w, 4096, 8);
        let frame = Frame::Result {
            id: "missing".into(),
            value: serde_json::json!(null),
        };
        let bytes = encode_frame(&frame).unwrap();
        use tokio::io::AsyncWriteExt;
        server_w.write_all(&bytes).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!peer.is_failed().await);
        assert!(RpcError::PendingLimit.to_string().contains("pending"));
    }
}
