use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use monitorcomfort_core::ambient::{AmbientReading, CalibrationLevel, CameraDevice};
use monitorcomfort_core::settings::{ComfortSettings, UiState};
use monitorcomfort_core::solar::GeoLocation;
use monitorcomfort_core::storage::StorageLocations;
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, warn};

use crate::controller::ComfortStatus;

/// Maximum serialized JSON line length accepted over IPC (256 KiB).
pub const MAX_IPC_MESSAGE_BYTES: usize = 256 * 1024;

/// Local IPC address: a Windows named pipe or a Linux Unix domain socket path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcEndpoint {
    pub address: String,
}

impl IpcEndpoint {
    pub fn for_storage(paths: &StorageLocations) -> Self {
        #[cfg(windows)]
        {
            let key = paths
                .settings_directory
                .to_string_lossy()
                .to_ascii_lowercase();
            let hash = fnv1a_64(key.as_bytes());
            Self {
                address: format!(r"\\.\pipe\MonitorComfort.{hash:016x}"),
            }
        }

        #[cfg(unix)]
        {
            if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
                let trimmed = runtime_dir.trim();
                if !trimmed.is_empty() {
                    let path = std::path::Path::new(trimmed)
                        .join("monitorcomfort")
                        .join("ipc.sock");
                    return Self {
                        address: path.to_string_lossy().into_owned(),
                    };
                }
            }
            let path = paths.settings_directory.join("ipc.sock");
            Self {
                address: path.to_string_lossy().into_owned(),
            }
        }
    }

    pub fn custom(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
        }
    }
}

#[cfg(windows)]
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Complete daemon state snapshot sent to the `--settings` UI process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSnapshot {
    pub settings: ComfortSettings,
    pub ui_state: UiState,
    pub status: ComfortStatus,
    pub ambient_reading: Option<AmbientReading>,
    pub ambient_error: Option<String>,
    pub is_first_run: bool,
    pub platform_name: String,
}

/// Commands sent by `--settings` or helper invocations to the running daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IpcRequest {
    Ping,
    GetState,
    UpdateSettings {
        settings: ComfortSettings,
    },
    SaveUiState {
        state: UiState,
    },
    SetPaused {
        paused: bool,
    },
    Reapply,
    Restore,
    DetectLocation,
    ListCameras,
    ChooseCamera {
        camera: CameraDevice,
    },
    MeasureLight,
    CalibrateLight {
        level: CalibrationLevel,
        brightness: i32,
    },
    CancelCalibration,
    SetPreviewBrightness {
        brightness: Option<i32>,
    },
    OpenSettings,
    CloseSettings,
}

/// Responses returned by the daemon for each [`IpcRequest`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IpcResponse {
    Pong,
    Ack,
    State {
        snapshot: Box<DaemonSnapshot>,
    },
    LocationDetected {
        location: Option<GeoLocation>,
        message: String,
    },
    Cameras {
        cameras: Vec<CameraDevice>,
    },
    LightMeasured {
        reading: Option<AmbientReading>,
        error: Option<String>,
    },
    CalibrationFinished {
        error: Option<String>,
    },
    Error {
        message: String,
    },
}

/// Asynchronous server-pushed events delivered to connected IPC clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum IpcEvent {
    StatusUpdated { snapshot: Box<DaemonSnapshot> },
    CalibrationProgress { message: String },
    FocusSettings,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpcRequestEnvelope {
    pub id: u64,
    pub request: IpcRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum IpcServerMessage {
    Response { id: u64, response: IpcResponse },
    Event { event: IpcEvent },
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Daemon-side dispatcher for IPC requests.
pub trait IpcHandler: Send + Sync {
    fn handle(
        &self,
        request: IpcRequest,
        direct_events: mpsc::UnboundedSender<IpcEvent>,
    ) -> BoxFuture<'_, IpcResponse>;
}

/// Reads a single newline-delimited UTF-8 line capped at `max_bytes`.
/// Returns `Ok(None)` on clean EOF, or `Err(InvalidData)` if the frame exceeds `max_bytes`.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    let bytes_read = reader.take(limit).read_until(b'\n', &mut buf).await?;
    if bytes_read == 0 {
        return Ok(None);
    }
    if buf.len() > max_bytes || !buf.ends_with(b"\n") {
        if !buf.ends_with(b"\n") && buf.len() <= max_bytes {
            // EOF without trailing newline is still valid JSON if non-empty.
            return String::from_utf8(buf)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e));
        }
        // Drain until newline or EOF so the stream stays framed if kept open, then report error.
        let mut discard = Vec::new();
        while !buf.ends_with(b"\n") {
            discard.clear();
            let n = reader.take(4096).read_until(b'\n', &mut discard).await?;
            if n == 0 || discard.ends_with(b"\n") {
                break;
            }
        }
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("IPC message exceeded {max_bytes} bytes"),
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

async fn write_json_line<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    value: &T,
) -> io::Result<()> {
    let mut payload =
        serde_json::to_vec(value).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    payload.push(b'\n');
    writer.write_all(&payload).await?;
    writer.flush().await
}

async fn serve_connection<S>(
    stream: S,
    handler: Arc<dyn IpcHandler>,
    mut broadcast_events: broadcast::Receiver<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<IpcServerMessage>();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if write_json_line(&mut write_half, &msg).await.is_err() {
                break;
            }
        }
    });

    let forward_tx = out_tx.clone();
    let event_task = tokio::spawn(async move {
        loop {
            match broadcast_events.recv().await {
                Ok(event) => {
                    if forward_tx.send(IpcServerMessage::Event { event }).is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    loop {
        let line_result = tokio::select! {
            res = read_bounded_line(&mut reader, MAX_IPC_MESSAGE_BYTES) => res,
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
                continue;
            }
        };

        let line = match line_result {
            Ok(Some(line)) => line,
            Ok(None) => break,
            Err(err) => {
                warn!(error = %err, "Rejected malformed or oversized IPC frame");
                let _ = out_tx.send(IpcServerMessage::Response {
                    id: 0,
                    response: IpcResponse::Error {
                        message: err.to_string(),
                    },
                });
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let envelope: IpcRequestEnvelope = match serde_json::from_str(trimmed) {
            Ok(env) => env,
            Err(err) => {
                debug!(error = %err, "Invalid JSON in IPC request");
                let _ = out_tx.send(IpcServerMessage::Response {
                    id: 0,
                    response: IpcResponse::Error {
                        message: format!("invalid IPC request: {err}"),
                    },
                });
                continue;
            }
        };

        let handler = Arc::clone(&handler);
        let reply_tx = out_tx.clone();
        let id = envelope.id;
        let request = envelope.request;
        tokio::spawn(async move {
            let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<IpcEvent>();
            let event_forward = reply_tx.clone();
            let direct_forwarder = tokio::spawn(async move {
                while let Some(event) = direct_rx.recv().await {
                    if event_forward
                        .send(IpcServerMessage::Event { event })
                        .is_err()
                    {
                        break;
                    }
                }
            });

            let response = handler.handle(request, direct_tx).await;
            let _ = direct_forwarder.await;
            let _ = reply_tx.send(IpcServerMessage::Response { id, response });
        });
    }

    drop(out_tx);
    event_task.abort();
    let _ = writer_task.await;
}

/// Runs the local IPC server until `shutdown` transitions to `true`.
#[cfg(windows)]
pub async fn run_server(
    endpoint: IpcEndpoint,
    handler: Arc<dyn IpcHandler>,
    events: broadcast::Sender<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&endpoint.address)?;

    loop {
        let connected = tokio::select! {
            res = server.connect() => res,
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return Ok(());
                }
                continue;
            }
        };
        connected?;

        let client_pipe = server;
        server = ServerOptions::new()
            .reject_remote_clients(true)
            .create(&endpoint.address)?;

        let conn_handler = Arc::clone(&handler);
        let conn_events = events.subscribe();
        let conn_shutdown = shutdown.clone();
        tokio::spawn(async move {
            serve_connection(client_pipe, conn_handler, conn_events, conn_shutdown).await;
        });
    }
}

/// Runs the local IPC server over a `0600` Unix domain socket until `shutdown` signals `true`.
#[cfg(unix)]
pub async fn run_server(
    endpoint: IpcEndpoint,
    handler: Arc<dyn IpcHandler>,
    events: broadcast::Sender<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tokio::net::UnixListener;

    let path = Path::new(&endpoint.address);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }

    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;

    loop {
        let accepted = tokio::select! {
            res = listener.accept() => res,
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    let _ = std::fs::remove_file(path);
                    return Ok(());
                }
                continue;
            }
        };

        let (stream, _) = accepted?;
        let conn_handler = Arc::clone(&handler);
        let conn_events = events.subscribe();
        let conn_shutdown = shutdown.clone();
        tokio::spawn(async move {
            serve_connection(stream, conn_handler, conn_events, conn_shutdown).await;
        });
    }
}

/// Connected client to the `MonitorComfort` local IPC server.
pub struct IpcClient {
    request_tx: mpsc::UnboundedSender<(
        IpcRequestEnvelope,
        tokio::sync::oneshot::Sender<IpcResponse>,
    )>,
    events_rx: mpsc::UnboundedReceiver<IpcEvent>,
    next_id: u64,
}

impl IpcClient {
    #[cfg(windows)]
    pub async fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;

        let client = loop {
            match ClientOptions::new().open(&endpoint.address) {
                Ok(client) => break client,
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => return Err(err),
            }
        };
        Ok(Self::from_stream(client))
    }

    #[cfg(unix)]
    pub async fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        let stream = tokio::net::UnixStream::connect(&endpoint.address).await?;
        Ok(Self::from_stream(stream))
    }

    fn from_stream<S>(stream: S) -> Self
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let (read_half, mut write_half) = tokio::io::split(stream);
        let (request_tx, mut request_rx) = mpsc::unbounded_channel::<(
            IpcRequestEnvelope,
            tokio::sync::oneshot::Sender<IpcResponse>,
        )>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<IpcEvent>();

        let pending: Arc<
            std::sync::Mutex<
                std::collections::HashMap<u64, tokio::sync::oneshot::Sender<IpcResponse>>,
            >,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

        let pending_write = Arc::clone(&pending);
        tokio::spawn(async move {
            while let Some((env, responder)) = request_rx.recv().await {
                pending_write
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(env.id, responder);
                if write_json_line(&mut write_half, &env).await.is_err() {
                    if let Some(tx) = pending_write
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&env.id)
                    {
                        let _ = tx.send(IpcResponse::Error {
                            message: "IPC connection closed".to_owned(),
                        });
                    }
                    break;
                }
            }
        });

        let pending_read = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut reader = BufReader::new(read_half);
            while let Ok(Some(line)) = read_bounded_line(&mut reader, MAX_IPC_MESSAGE_BYTES).await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<IpcServerMessage>(trimmed) {
                    Ok(IpcServerMessage::Response { id, response }) => {
                        if let Some(tx) = pending_read
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remove(&id)
                        {
                            let _ = tx.send(response);
                        }
                    }
                    Ok(IpcServerMessage::Event { event }) => {
                        let _ = events_tx.send(event);
                    }
                    Err(err) => {
                        debug!(error = %err, "Ignored invalid server IPC message");
                    }
                }
            }
            // Fail any in-flight requests cleanly on disconnect.
            let drained: Vec<_> = pending_read
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain()
                .collect();
            for (_, tx) in drained {
                let _ = tx.send(IpcResponse::Error {
                    message: "IPC connection closed".to_owned(),
                });
            }
        });

        Self {
            request_tx,
            events_rx,
            next_id: 1,
        }
    }

    pub async fn request(&mut self, request: IpcRequest) -> io::Result<IpcResponse> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send((IpcRequestEnvelope { id, request }, tx))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "IPC client disconnected"))?;
        rx.await.map_err(|_| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "IPC response channel dropped")
        })
    }

    pub async fn next_event(&mut self) -> Option<IpcEvent> {
        self.events_rx.recv().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_TEST_PIPE: AtomicU64 = AtomicU64::new(1);

    fn unique_test_endpoint() -> (IpcEndpoint, Option<tempfile::TempDir>) {
        let n = NEXT_TEST_PIPE.fetch_add(1, Ordering::Relaxed);
        #[cfg(windows)]
        {
            let pid = std::process::id();
            (
                IpcEndpoint::custom(format!(r"\\.\pipe\MonitorComfort.test.{pid}.{n}")),
                None,
            )
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let sock = dir.path().join(format!("ipc-{n}.sock"));
            (
                IpcEndpoint::custom(sock.to_string_lossy().into_owned()),
                Some(dir),
            )
        }
    }

    struct EchoHandler;

    impl IpcHandler for EchoHandler {
        fn handle(
            &self,
            request: IpcRequest,
            direct_events: mpsc::UnboundedSender<IpcEvent>,
        ) -> BoxFuture<'_, IpcResponse> {
            Box::pin(async move {
                match request {
                    IpcRequest::Ping => IpcResponse::Pong,
                    IpcRequest::CalibrateLight { .. } => {
                        let _ = direct_events.send(IpcEvent::CalibrationProgress {
                            message: "Measuring…".to_owned(),
                        });
                        IpcResponse::CalibrationFinished { error: None }
                    }
                    _ => IpcResponse::Ack,
                }
            })
        }
    }

    #[tokio::test]
    async fn ipc_round_trip_concurrent_clients_and_events() {
        let (endpoint, _guard) = unique_test_endpoint();
        let (events_tx, _) = broadcast::channel(16);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let srv_endpoint = endpoint.clone();
        let srv_events = events_tx.clone();
        let server_task = tokio::spawn(async move {
            run_server(srv_endpoint, Arc::new(EchoHandler), srv_events, shutdown_rx)
                .await
                .expect("server ran cleanly");
        });

        // Give the server task a moment to bind the listener.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let mut c1 = IpcClient::connect(&endpoint).await.expect("connect c1");
        let mut c2 = IpcClient::connect(&endpoint).await.expect("connect c2");

        let (r1, r2) = tokio::join!(c1.request(IpcRequest::Ping), c2.request(IpcRequest::Ping));
        assert_eq!(r1.expect("r1"), IpcResponse::Pong);
        assert_eq!(r2.expect("r2"), IpcResponse::Pong);

        // Direct event during request.
        let cal = c1
            .request(IpcRequest::CalibrateLight {
                level: CalibrationLevel::Bright,
                brightness: 70,
            })
            .await
            .expect("cal");
        assert_eq!(cal, IpcResponse::CalibrationFinished { error: None });
        let direct = tokio::time::timeout(Duration::from_secs(2), c1.next_event())
            .await
            .expect("direct event timeout")
            .expect("direct event");
        assert_eq!(
            direct,
            IpcEvent::CalibrationProgress {
                message: "Measuring…".to_owned()
            }
        );

        // Broadcast event reaches other clients.
        let _ = events_tx.send(IpcEvent::FocusSettings);
        let pushed = tokio::time::timeout(Duration::from_secs(2), c2.next_event())
            .await
            .expect("broadcast timeout")
            .expect("broadcast event");
        assert_eq!(pushed, IpcEvent::FocusSettings);

        let _ = shutdown_tx.send(true);
        server_task.await.expect("server joined");
    }

    #[tokio::test]
    async fn ipc_rejects_malformed_and_oversized_messages_without_crashing_server() {
        let (endpoint, _guard) = unique_test_endpoint();
        let (events_tx, _) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let srv_endpoint = endpoint.clone();
        let server_task = tokio::spawn(async move {
            run_server(srv_endpoint, Arc::new(EchoHandler), events_tx, shutdown_rx)
                .await
                .expect("server ran cleanly");
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Connect raw stream and send malformed JSON + oversized frame.
        #[cfg(windows)]
        let mut raw = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&endpoint.address)
            .expect("raw connect");
        #[cfg(unix)]
        let mut raw = tokio::net::UnixStream::connect(&endpoint.address)
            .await
            .expect("raw connect");

        raw.write_all(b"{not valid json}\n")
            .await
            .expect("write bad json");
        let mut reader = BufReader::new(raw);
        let reply = read_bounded_line(&mut reader, MAX_IPC_MESSAGE_BYTES)
            .await
            .expect("read reply")
            .expect("error reply");
        assert!(reply.contains("invalid IPC request"));

        let oversized = vec![b'a'; MAX_IPC_MESSAGE_BYTES + 128];
        let mut raw_writer = reader.into_inner();
        let _ = raw_writer.write_all(&oversized).await;
        let _ = raw_writer.write_all(b"\n").await;
        drop(raw_writer);

        // A healthy client can still talk to the server afterwards.
        let mut healthy = IpcClient::connect(&endpoint)
            .await
            .expect("healthy connect");
        assert_eq!(
            healthy.request(IpcRequest::Ping).await.expect("ping"),
            IpcResponse::Pong
        );

        let _ = shutdown_tx.send(true);
        server_task.await.expect("server joined");
    }
}
