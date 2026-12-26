//! Bounded NDJSON async frame reader/writer and multiplexed [`IpcClient`] over
//! any `AsyncRead + AsyncWrite + Unpin` byte stream (local pipe/socket, SSH
//! exec channel, or in-memory duplex stream).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use duthub_core::alerts::AlertItem;
use duthub_proto::dto::HostRuntimeInfoDto;
use duthub_proto::{
    ClientFrame, ErrorCode, IPC_PROTO_VERSION, IpcError, MAX_FRAME_BYTES, Method, ServerEvent,
    ServerFrame, decode_client_frame, decode_server_frame, encode_client_frame,
    encode_server_frame,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};

/// Capacity of the client-side pushed-event broadcast channel.
pub const CLIENT_EVENT_CAPACITY: usize = 4096;

/// Bounded NDJSON frame stream over any async byte transport.
pub struct FrameStream<S> {
    reader: BufReader<tokio::io::ReadHalf<S>>,
    writer: tokio::io::WriteHalf<S>,
    buf: Vec<u8>,
}

impl<S> std::fmt::Debug for FrameStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameStream")
            .field("buffered_bytes", &self.buf.len())
            .finish_non_exhaustive()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> FrameStream<S> {
    /// Wrap a bidirectional async stream into a line-framed NDJSON stream.
    #[must_use]
    pub fn new(stream: S) -> Self {
        let (r, w) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(r),
            writer: w,
            buf: Vec::with_capacity(4096),
        }
    }

    /// Split into independent bounded reader and writer halves.
    #[must_use]
    pub fn split(
        self,
    ) -> (
        FrameReader<tokio::io::ReadHalf<S>>,
        FrameWriter<tokio::io::WriteHalf<S>>,
    ) {
        (
            FrameReader {
                reader: self.reader,
                buf: self.buf,
            },
            FrameWriter {
                writer: self.writer,
            },
        )
    }

    /// Unwrap the raw buffered reader and writer halves for protocol upgrades
    /// without losing bytes already buffered inside [`BufReader`].
    #[must_use]
    pub fn into_parts(self) -> (BufReader<tokio::io::ReadHalf<S>>, tokio::io::WriteHalf<S>) {
        (self.reader, self.writer)
    }

    /// Read one [`ClientFrame`], returning `Ok(None)` on clean EOF.
    pub async fn read_client_frame(&mut self) -> Result<Option<ClientFrame>, IpcError> {
        let Some(line) = read_bounded_line(&mut self.reader, &mut self.buf).await? else {
            return Ok(None);
        };
        decode_client_frame(&line).map(Some)
    }

    /// Write one [`ClientFrame`] and flush.
    pub async fn write_client_frame(&mut self, frame: &ClientFrame) -> Result<(), IpcError> {
        let line = encode_client_frame(frame)?;
        write_line(&mut self.writer, line.as_bytes()).await
    }

    /// Read one [`ServerFrame`], returning `Ok(None)` on clean EOF.
    pub async fn read_server_frame(&mut self) -> Result<Option<ServerFrame>, IpcError> {
        let Some(line) = read_bounded_line(&mut self.reader, &mut self.buf).await? else {
            return Ok(None);
        };
        decode_server_frame(&line).map(Some)
    }

    /// Write one [`ServerFrame`] and flush.
    pub async fn write_server_frame(&mut self, frame: &ServerFrame) -> Result<(), IpcError> {
        let line = encode_server_frame(frame)?;
        write_line(&mut self.writer, line.as_bytes()).await
    }
}

/// Read-half of a split [`FrameStream`].
pub struct FrameReader<R> {
    reader: BufReader<R>,
    buf: Vec<u8>,
}

impl<R> std::fmt::Debug for FrameReader<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameReader").finish_non_exhaustive()
    }
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub async fn read_client_frame(&mut self) -> Result<Option<ClientFrame>, IpcError> {
        let Some(line) = read_bounded_line(&mut self.reader, &mut self.buf).await? else {
            return Ok(None);
        };
        decode_client_frame(&line).map(Some)
    }

    pub async fn read_server_frame(&mut self) -> Result<Option<ServerFrame>, IpcError> {
        let Some(line) = read_bounded_line(&mut self.reader, &mut self.buf).await? else {
            return Ok(None);
        };
        decode_server_frame(&line).map(Some)
    }
}

/// Write-half of a split [`FrameStream`].
pub struct FrameWriter<W> {
    writer: W,
}

impl<W> std::fmt::Debug for FrameWriter<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameWriter").finish_non_exhaustive()
    }
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub async fn write_client_frame(&mut self, frame: &ClientFrame) -> Result<(), IpcError> {
        let line = encode_client_frame(frame)?;
        write_line(&mut self.writer, line.as_bytes()).await
    }

    pub async fn write_server_frame(&mut self, frame: &ServerFrame) -> Result<(), IpcError> {
        let line = encode_server_frame(frame)?;
        write_line(&mut self.writer, line.as_bytes()).await
    }
}

async fn write_line<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<(), IpcError> {
    writer
        .write_all(bytes)
        .await
        .map_err(|err| IpcError::new(ErrorCode::Io, format!("IPC write failed: {err}")))?;
    writer
        .flush()
        .await
        .map_err(|err| IpcError::new(ErrorCode::Io, format!("IPC flush failed: {err}")))
}

pub async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    buf: &mut Vec<u8>,
) -> Result<Option<String>, IpcError> {
    buf.clear();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|err| IpcError::new(ErrorCode::Io, format!("IPC read failed: {err}")))?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some((line, _)) = available.split_once(|&b| b == b'\n') {
            let take = line.len() + 1;
            if buf.len() + take > MAX_FRAME_BYTES {
                return Err(IpcError::frame_too_large(buf.len() + take));
            }
            buf.extend_from_slice(line);
            buf.push(b'\n');
            reader.consume(take);
            break;
        }
        let len = available.len();
        if buf.len() + len > MAX_FRAME_BYTES {
            return Err(IpcError::frame_too_large(buf.len() + len));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
    String::from_utf8(std::mem::take(buf))
        .map(Some)
        .map_err(|err| IpcError::invalid_params(format!("frame is not valid UTF-8: {err}")))
}

/// Handshake metadata captured when [`IpcClient::connect_stream`] succeeds.
#[derive(Debug, Clone)]
pub struct ClientHandshake {
    pub daemon: String,
    pub epoch: u64,
    pub proto: u32,
    pub revision: u64,
    pub features: Vec<String>,
    pub host: Option<HostRuntimeInfoDto>,
    pub pending_alerts: Vec<AlertItem>,
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, IpcError>>>>>;

/// Multiplexed asynchronous RPC + event client connected to a `duthubd` stream.
pub struct IpcClient {
    handshake: ClientHandshake,
    next_id: AtomicU64,
    out_tx: mpsc::Sender<ClientFrame>,
    pending: PendingMap,
    events_tx: broadcast::Sender<ServerEvent>,
    closed: Arc<AtomicBool>,
}

impl std::fmt::Debug for IpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcClient")
            .field("daemon", &self.handshake.daemon)
            .field("epoch", &self.handshake.epoch)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl IpcClient {
    /// Perform the `hello` handshake over `stream` and start background I/O pumps.
    pub async fn connect_stream<S>(
        stream: S,
        client_name: impl Into<String>,
        token: impl Into<String>,
        locale: impl Into<String>,
    ) -> Result<Self, IpcError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mut framed = FrameStream::new(stream);
        framed
            .write_client_frame(&ClientFrame::Hello {
                v: IPC_PROTO_VERSION,
                client: client_name.into(),
                token: token.into(),
                locale: locale.into(),
                features: vec!["media_v1".into()],
            })
            .await?;

        let reply = framed
            .read_server_frame()
            .await?
            .ok_or_else(|| IpcError::new(ErrorCode::Io, "daemon closed connection during hello"))?;

        let handshake = match reply {
            ServerFrame::Hello {
                daemon,
                epoch,
                proto,
                revision,
                features,
                host,
                pending_alerts,
                ..
            } => ClientHandshake {
                daemon,
                epoch,
                proto,
                revision,
                features,
                host,
                pending_alerts,
            },
            ServerFrame::Response {
                error: Some(err), ..
            } => return Err(err),
            other => {
                return Err(IpcError::invalid_params(format!(
                    "unexpected frame during handshake: {other:?}"
                )));
            }
        };

        let (mut reader, mut writer) = framed.split();
        let (out_tx, mut out_rx) = mpsc::channel::<ClientFrame>(256);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, _) = broadcast::channel(CLIENT_EVENT_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));

        let writer_closed = closed.clone();
        tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if writer.write_client_frame(&frame).await.is_err() {
                    break;
                }
            }
            writer_closed.store(true, Ordering::Release);
        });

        let reader_pending = pending.clone();
        let reader_events = events_tx.clone();
        let reader_closed = closed.clone();
        tokio::spawn(async move {
            loop {
                match reader.read_server_frame().await {
                    Ok(Some(ServerFrame::Response {
                        id,
                        ok,
                        result,
                        error,
                        ..
                    })) => {
                        let tx = reader_pending.lock().await.remove(&id);
                        if let Some(tx) = tx {
                            let payload = if ok {
                                Ok(result.unwrap_or(Value::Null))
                            } else {
                                Err(error.unwrap_or_else(|| {
                                    IpcError::new(
                                        ErrorCode::Internal,
                                        "daemon returned error without detail",
                                    )
                                }))
                            };
                            let _ = tx.send(payload);
                        }
                    }
                    Ok(Some(ServerFrame::Pong { id, epoch, .. })) => {
                        let tx = reader_pending.lock().await.remove(&id);
                        if let Some(tx) = tx {
                            let _ = tx.send(Ok(serde_json::json!({ "epoch": epoch })));
                        }
                    }
                    Ok(Some(ServerFrame::Event { event, .. })) => {
                        let _ = reader_events.send(event);
                    }
                    Ok(Some(ServerFrame::Hello { .. } | _)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
            reader_closed.store(true, Ordering::Release);
            let mut map = reader_pending.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(IpcError::new(
                    ErrorCode::Io,
                    "IPC connection closed before response arrived",
                )));
            }
        });

        Ok(Self {
            handshake,
            next_id: AtomicU64::new(1),
            out_tx,
            pending,
            events_tx,
            closed,
        })
    }

    #[must_use]
    pub const fn handshake(&self) -> &ClientHandshake {
        &self.handshake
    }

    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.handshake.epoch
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.events_tx.subscribe()
    }

    /// Invoke one RPC method on the daemon and await its correlated reply.
    pub async fn call(&self, method: Method, params: Value) -> Result<Value, IpcError> {
        if self.is_closed() {
            return Err(IpcError::new(ErrorCode::Io, "IPC connection is closed"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let frame = ClientFrame::Request {
            v: IPC_PROTO_VERSION,
            id,
            method,
            params,
        };
        if self.out_tx.send(frame).await.is_err() {
            self.pending.lock().await.remove(&id);
            return Err(IpcError::new(ErrorCode::Io, "IPC writer task stopped"));
        }
        rx.await
            .map_err(|_| IpcError::new(ErrorCode::Io, "IPC response channel dropped"))?
    }

    /// Send a lightweight keepalive ping and return the daemon's `epoch`.
    pub async fn ping(&self) -> Result<u64, IpcError> {
        if self.is_closed() {
            return Err(IpcError::new(ErrorCode::Io, "IPC connection is closed"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if self
            .out_tx
            .send(ClientFrame::Ping {
                v: IPC_PROTO_VERSION,
                id,
            })
            .await
            .is_err()
        {
            self.pending.lock().await.remove(&id);
            return Err(IpcError::new(ErrorCode::Io, "IPC writer task stopped"));
        }
        let value = rx
            .await
            .map_err(|_| IpcError::new(ErrorCode::Io, "IPC ping channel dropped"))??;
        value
            .get("epoch")
            .and_then(Value::as_u64)
            .ok_or_else(|| IpcError::invalid_params("pong missing epoch"))
    }
}
