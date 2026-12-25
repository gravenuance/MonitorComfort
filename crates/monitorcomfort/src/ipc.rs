use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use monitorcomfort_core::ambient::{AmbientReading, CalibrationLevel, CameraDevice};
use monitorcomfort_core::settings::{ComfortSettings, UiState};
use monitorcomfort_core::solar::GeoLocation;
use monitorcomfort_core::storage::StorageLocations;
use serde::{Deserialize, Serialize};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tracing::{debug, warn};

use crate::controller::ComfortStatus;

/// Maximum serialized JSON line length accepted over IPC (256 KiB).
pub const MAX_IPC_MESSAGE_BYTES: usize = 256 * 1024;
const MAX_IPC_CONNECTIONS: usize = 16;
const MAX_IPC_IN_FLIGHT_PER_CONN: usize = 16;
const IPC_OUTBOUND_QUEUE_CAP: usize = 64;
const IPC_SEND_TIMEOUT: Duration = Duration::from_secs(2);
const SERVER_ERROR_BACKOFF: Duration = Duration::from_millis(50);

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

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
            let mut hasher_input = key.into_bytes();
            if let Some(sid) = win_ipc_security::current_user_sid_bytes() {
                hasher_input.push(0);
                hasher_input.extend_from_slice(&sid);
            }
            let hash = fnv1a_64(&hasher_input);
            Self {
                address: format!(r"\\.\pipe\MonitorComfort.{hash:016x}"),
            }
        }

        #[cfg(unix)]
        {
            let hash = fnv1a_64(paths.settings_directory.to_string_lossy().as_bytes());
            let sock_name = format!("ipc-{hash:016x}.sock");
            if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
                let trimmed = runtime_dir.trim();
                let runtime_path = std::path::Path::new(trimmed);
                if !trimmed.is_empty()
                    && runtime_path.is_absolute()
                    && unix_ipc_security::is_private_user_dir(runtime_path)
                {
                    let path = runtime_path.join("monitorcomfort").join(&sock_name);
                    return Self {
                        address: path.to_string_lossy().into_owned(),
                    };
                }
            }
            let path = paths.settings_directory.join(sock_name);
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

/// Ephemeral session state held by a disconnecting IPC client that the daemon should clean up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionCleanup {
    pub had_preview: bool,
    pub had_calibration: bool,
    pub had_settings_write: bool,
}

/// Daemon-side dispatcher for IPC requests.
pub trait IpcHandler: Send + Sync {
    fn handle(
        &self,
        session_id: u64,
        request: IpcRequest,
        direct_events: mpsc::UnboundedSender<IpcEvent>,
    ) -> BoxFuture<'_, IpcResponse>;

    /// Invoked when an IPC client connection closes (cleanly or unexpectedly).
    fn on_client_disconnected(&self, _session_id: u64, _cleanup: SessionCleanup) {}
}

/// Reads a single newline-delimited UTF-8 line capped at `max_bytes`.
/// Returns `Ok(None)` on clean EOF, or `Err(InvalidData)` immediately if the frame exceeds `max_bytes`.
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
    if buf.len() > max_bytes {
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

struct SessionTracker {
    preview_active: AtomicBool,
    calibrations_active: AtomicUsize,
    wrote_settings: AtomicBool,
}

impl SessionTracker {
    fn new() -> Self {
        Self {
            preview_active: AtomicBool::new(false),
            calibrations_active: AtomicUsize::new(0),
            wrote_settings: AtomicBool::new(false),
        }
    }

    fn note_request(&self, request: &IpcRequest) -> bool {
        match request {
            IpcRequest::SetPreviewBrightness {
                brightness: Some(_),
            } => {
                self.preview_active.store(true, Ordering::Release);
                false
            }
            IpcRequest::SetPreviewBrightness { brightness: None } | IpcRequest::CloseSettings => {
                self.preview_active.store(false, Ordering::Release);
                false
            }
            IpcRequest::UpdateSettings { .. } => {
                self.wrote_settings.store(true, Ordering::Release);
                false
            }
            IpcRequest::CalibrateLight { .. } => {
                self.calibrations_active.fetch_add(1, Ordering::AcqRel);
                true
            }
            _ => false,
        }
    }

    fn finish_calibration(&self) {
        self.calibrations_active.fetch_sub(1, Ordering::AcqRel);
    }

    fn snapshot_cleanup(&self) -> SessionCleanup {
        SessionCleanup {
            had_preview: self.preview_active.load(Ordering::Acquire),
            had_calibration: self.calibrations_active.load(Ordering::Acquire) > 0,
            had_settings_write: self.wrote_settings.load(Ordering::Acquire),
        }
    }
}

fn is_long_running_request(request: &IpcRequest) -> bool {
    matches!(
        request,
        IpcRequest::CalibrateLight { .. }
            | IpcRequest::MeasureLight
            | IpcRequest::DetectLocation
            | IpcRequest::ListCameras
    )
}

async fn send_response_bounded(tx: &mpsc::Sender<IpcServerMessage>, msg: IpcServerMessage) -> bool {
    matches!(
        tokio::time::timeout(IPC_SEND_TIMEOUT, tx.send(msg)).await,
        Ok(Ok(()))
    )
}

fn spawn_long_request_task(
    session_id: u64,
    tasks: &mut tokio::task::JoinSet<()>,
    handler: Arc<dyn IpcHandler>,
    reply_tx: mpsc::Sender<IpcServerMessage>,
    tracker: Arc<SessionTracker>,
    permit: tokio::sync::OwnedSemaphorePermit,
    envelope: IpcRequestEnvelope,
) {
    let is_calibration = tracker.note_request(&envelope.request);
    tasks.spawn(async move {
        let _permit = permit;
        let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<IpcEvent>();
        let event_forward = reply_tx.clone();
        let direct_forwarder = tokio::spawn(async move {
            while let Some(event) = direct_rx.recv().await {
                match event_forward.try_send(IpcServerMessage::Event { event }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });

        let response = handler
            .handle(session_id, envelope.request, direct_tx)
            .await;
        if is_calibration {
            tracker.finish_calibration();
        }
        let _ = direct_forwarder.await;
        let _ = send_response_bounded(
            &reply_tx,
            IpcServerMessage::Response {
                id: envelope.id,
                response,
            },
        )
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_ipc_envelope(
    session_id: u64,
    envelope: IpcRequestEnvelope,
    handler: &Arc<dyn IpcHandler>,
    out_tx: &mpsc::Sender<IpcServerMessage>,
    tracker: &Arc<SessionTracker>,
    in_flight_limit: &Arc<Semaphore>,
    in_flight_tasks: &mut tokio::task::JoinSet<()>,
) -> bool {
    if is_long_running_request(&envelope.request) {
        let Ok(permit) = Arc::clone(in_flight_limit).try_acquire_owned() else {
            return send_response_bounded(
                out_tx,
                IpcServerMessage::Response {
                    id: envelope.id,
                    response: IpcResponse::Error {
                        message: "too many concurrent IPC requests".to_owned(),
                    },
                },
            )
            .await;
        };

        spawn_long_request_task(
            session_id,
            in_flight_tasks,
            Arc::clone(handler),
            out_tx.clone(),
            Arc::clone(tracker),
            permit,
            envelope,
        );
        return true;
    }

    // Fast / state-mutating requests execute strictly in FIFO arrival order so
    // pipelined mutations never reorder and pre-EOF requests finish before cleanup.
    let _ = tracker.note_request(&envelope.request);
    let (direct_tx, mut direct_rx) = mpsc::unbounded_channel::<IpcEvent>();
    let response = handler
        .handle(session_id, envelope.request, direct_tx)
        .await;
    while let Ok(event) = direct_rx.try_recv() {
        let _ = out_tx.try_send(IpcServerMessage::Event { event });
    }
    send_response_bounded(
        out_tx,
        IpcServerMessage::Response {
            id: envelope.id,
            response,
        },
    )
    .await
}

async fn serve_connection<S>(
    stream: S,
    handler: Arc<dyn IpcHandler>,
    mut broadcast_events: broadcast::Receiver<IpcEvent>,
    mut shutdown: watch::Receiver<bool>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let (out_tx, mut out_rx) = mpsc::channel::<IpcServerMessage>(IPC_OUTBOUND_QUEUE_CAP);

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
                Ok(event) => match forward_tx.try_send(IpcServerMessage::Event { event }) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let in_flight_limit = Arc::new(Semaphore::new(MAX_IPC_IN_FLIGHT_PER_CONN));
    let mut in_flight_tasks = tokio::task::JoinSet::new();
    let tracker = Arc::new(SessionTracker::new());

    loop {
        while in_flight_tasks.try_join_next().is_some() {}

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
                let _ = out_tx.try_send(IpcServerMessage::Response {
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
                debug!(error = %err, "Invalid JSON in IPC request; closing connection");
                let _ = send_response_bounded(
                    &out_tx,
                    IpcServerMessage::Response {
                        id: 0,
                        response: IpcResponse::Error {
                            message: format!("invalid IPC request: {err}"),
                        },
                    },
                )
                .await;
                break;
            }
        };

        if !dispatch_ipc_envelope(
            session_id,
            envelope,
            &handler,
            &out_tx,
            &tracker,
            &in_flight_limit,
            &mut in_flight_tasks,
        )
        .await
        {
            break;
        }
    }

    // Abort and drain any in-flight long-running tasks before disconnect cleanup so no
    // spawned task can start or mutate state after `on_client_disconnected` runs.
    in_flight_tasks.abort_all();
    while in_flight_tasks.join_next().await.is_some() {}

    handler.on_client_disconnected(session_id, tracker.snapshot_cleanup());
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
    let mut server = win_ipc_security::create_owner_only_pipe(&endpoint.address, true)?;
    let conn_limit = Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS));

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
        if let Err(err) = connected {
            warn!(error = %err, "IPC named pipe connect error; retrying");
            tokio::time::sleep(SERVER_ERROR_BACKOFF).await;
            continue;
        }

        let client_pipe = server;
        match win_ipc_security::create_owner_only_pipe(&endpoint.address, false) {
            Ok(next) => server = next,
            Err(err) => {
                warn!(error = %err, "Failed creating next IPC pipe instance; retrying");
                drop(client_pipe);
                tokio::time::sleep(SERVER_ERROR_BACKOFF).await;
                server = win_ipc_security::create_owner_only_pipe(&endpoint.address, false)?;
                continue;
            }
        }

        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            warn!("IPC connection limit reached; rejecting connection");
            drop(client_pipe);
            continue;
        };

        let conn_handler = Arc::clone(&handler);
        let conn_events = events.subscribe();
        let conn_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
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
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::path::Path;
    use tokio::net::UnixListener;

    let path = Path::new(&endpoint.address);
    if let Some(parent) = path.parent() {
        unix_ipc_security::create_verified_private_dir(parent)?;
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_socket() {
            std::fs::remove_file(path)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to overwrite non-socket path {}", path.display()),
            ));
        }
    }

    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let expected_uid = unix_ipc_security::current_euid();
    let conn_limit = Arc::new(Semaphore::new(MAX_IPC_CONNECTIONS));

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

        let (stream, _) = match accepted {
            Ok(pair) => pair,
            Err(err) => {
                warn!(error = %err, "IPC Unix socket accept error; retrying");
                tokio::time::sleep(SERVER_ERROR_BACKOFF).await;
                continue;
            }
        };

        match stream.peer_cred() {
            Ok(cred) if cred.uid() == expected_uid => {}
            Ok(cred) => {
                warn!(
                    peer_uid = cred.uid(),
                    expected_uid, "Rejected IPC client from different user"
                );
                continue;
            }
            Err(err) => {
                warn!(error = %err, "Could not verify IPC peer credentials; rejecting");
                continue;
            }
        }

        let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
            warn!("IPC connection limit reached; rejecting connection");
            continue;
        };

        let conn_handler = Arc::clone(&handler);
        let conn_events = events.subscribe();
        let conn_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            serve_connection(stream, conn_handler, conn_events, conn_shutdown).await;
        });
    }
}

/// Cloneable request handle for multiplexing concurrent RPCs over one [`IpcClient`] connection.
#[derive(Clone)]
pub struct IpcRequester {
    request_tx: mpsc::UnboundedSender<(
        IpcRequestEnvelope,
        tokio::sync::oneshot::Sender<IpcResponse>,
    )>,
    next_id: Arc<AtomicU64>,
}

impl IpcRequester {
    pub async fn request(&self, request: IpcRequest) -> io::Result<IpcResponse> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).max(1);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.request_tx
            .send((IpcRequestEnvelope { id, request }, tx))
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "IPC client disconnected"))?;
        rx.await.map_err(|_| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "IPC response channel dropped")
        })
    }
}

/// Connected client to the `MonitorComfort` local IPC server.
pub struct IpcClient {
    requester: IpcRequester,
    events_rx: mpsc::UnboundedReceiver<IpcEvent>,
}

impl IpcClient {
    #[cfg(windows)]
    pub async fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use tokio::net::windows::named_pipe::ClientOptions;

        const ERROR_PIPE_BUSY: i32 = 231;
        const MAX_PIPE_BUSY_RETRIES: usize = 200;

        let mut retries = 0;
        let client = loop {
            match ClientOptions::new().open(&endpoint.address) {
                Ok(client) => break client,
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && retries < MAX_PIPE_BUSY_RETRIES =>
                {
                    retries += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "IPC pipe remained busy",
                    ));
                }
                Err(err) => return Err(err),
            }
        };
        win_ipc_security::verify_pipe_server_owner(client.as_raw_handle())?;
        Ok(Self::from_stream(client))
    }

    #[cfg(unix)]
    pub async fn connect(endpoint: &IpcEndpoint) -> io::Result<Self> {
        let stream = tokio::net::UnixStream::connect(&endpoint.address).await?;
        let expected_uid = unix_ipc_security::current_euid();
        let cred = stream.peer_cred()?;
        if cred.uid() != expected_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "IPC server belongs to a different user",
            ));
        }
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

        let pending_read = Arc::clone(&pending);
        let read_task = tokio::spawn(async move {
            let mut reader = BufReader::new(read_half);
            loop {
                match read_bounded_line(&mut reader, MAX_IPC_MESSAGE_BYTES).await {
                    Ok(Some(line)) => {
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
                    Ok(None) => break,
                    Err(err) => {
                        warn!(error = %err, "IPC client read error; closing connection");
                        break;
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
            let _ = write_half.shutdown().await;
            read_task.abort();
        });

        Self {
            requester: IpcRequester {
                request_tx,
                next_id: Arc::new(AtomicU64::new(1)),
            },
            events_rx,
        }
    }

    pub fn split(self) -> (IpcRequester, mpsc::UnboundedReceiver<IpcEvent>) {
        (self.requester, self.events_rx)
    }

    pub async fn request(&self, request: IpcRequest) -> io::Result<IpcResponse> {
        self.requester.request(request).await
    }

    pub async fn next_event(&mut self) -> Option<IpcEvent> {
        self.events_rx.recv().await
    }
}

#[cfg(windows)]
mod win_ipc_security {
    use std::ffi::c_void;
    use std::io;
    use std::mem::size_of;

    use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, CreateWellKnownSid, EqualSid, GetLengthSid,
        GetTokenInformation, InitializeAcl, InitializeSecurityDescriptor, PSID,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl, TOKEN_QUERY,
        TOKEN_USER, TokenUser, WinLocalSystemSid,
    };
    use windows::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    const GENERIC_ALL_MASK: u32 = 0x1000_0000;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;

    pub fn current_user_sid_bytes() -> Option<Vec<u8>> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the current process.
        process_user_sid_bytes(unsafe { GetCurrentProcess() }).ok()
    }

    fn process_user_sid_bytes(process: HANDLE) -> io::Result<Vec<u8>> {
        let mut token = HANDLE::default();
        // SAFETY: `process` is a valid process handle with query access.
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;

        let result = (|| {
            let mut needed = 0_u32;
            // SAFETY: Probing required buffer size for `TokenUser`.
            let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &raw mut needed) };
            if needed == 0 || needed > 65_536 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "could not determine token user size",
                ));
            }
            let word_count = (needed as usize).div_ceil(size_of::<u64>());
            let mut buf = vec![0_u64; word_count];
            // SAFETY: `buf` is 8-byte aligned and holds at least `needed` bytes.
            unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    Some(buf.as_mut_ptr().cast()),
                    needed,
                    &raw mut needed,
                )
            }
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;

            // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TOKEN_USER` at `buf`.
            let token_user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
            let sid = token_user.User.Sid;
            if sid.0.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "token user SID was null",
                ));
            }
            // SAFETY: `sid` is a valid SID owned by `buf`.
            let sid_len = unsafe { GetLengthSid(sid) } as usize;
            if sid_len == 0 || sid_len > 256 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "invalid SID length",
                ));
            }
            // SAFETY: `sid.0` points to `sid_len` readable bytes inside `buf`.
            let bytes = unsafe { std::slice::from_raw_parts(sid.0.cast::<u8>(), sid_len) };
            Ok(bytes.to_vec())
        })();

        // SAFETY: `token` was opened by `OpenProcessToken`.
        let _ = unsafe { CloseHandle(token) };
        result
    }

    pub fn create_owner_only_pipe(address: &str, first: bool) -> io::Result<NamedPipeServer> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the current process.
        let mut user_sid_bytes = process_user_sid_bytes(unsafe { GetCurrentProcess() })?;
        let mut system_sid_bytes = vec![0_u8; 68];
        let mut system_sid_len = u32::try_from(system_sid_bytes.len()).unwrap_or(68);
        // SAFETY: Creating the well-known `SYSTEM` SID inside `system_sid_bytes`.
        unsafe {
            CreateWellKnownSid(
                WinLocalSystemSid,
                None,
                Some(PSID(system_sid_bytes.as_mut_ptr().cast())),
                &raw mut system_sid_len,
            )
        }
        .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;

        let acl_size = size_of::<ACL>() + 64 + user_sid_bytes.len() + (system_sid_len as usize);
        let mut acl_words = vec![0_u32; acl_size.div_ceil(size_of::<u32>())];
        let acl_bytes = u32::try_from(acl_words.len() * size_of::<u32>()).unwrap_or(u32::MAX);
        let acl_ptr = acl_words.as_mut_ptr().cast::<ACL>();

        // SAFETY: `acl_words` is 4-byte aligned and sized for both ACEs.
        unsafe {
            InitializeAcl(acl_ptr, acl_bytes, ACL_REVISION)
                .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
            AddAccessAllowedAce(
                acl_ptr,
                ACL_REVISION,
                GENERIC_ALL_MASK,
                PSID(user_sid_bytes.as_mut_ptr().cast()),
            )
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
            AddAccessAllowedAce(
                acl_ptr,
                ACL_REVISION,
                GENERIC_ALL_MASK,
                PSID(system_sid_bytes.as_mut_ptr().cast()),
            )
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
        }

        let mut sd = SECURITY_DESCRIPTOR::default();
        // SAFETY: Initializing an absolute security descriptor referencing `acl_ptr` (which outlives `create_with_security_attributes_raw`).
        unsafe {
            InitializeSecurityDescriptor(
                windows::Win32::Security::PSECURITY_DESCRIPTOR((&raw mut sd).cast()),
                SECURITY_DESCRIPTOR_REVISION,
            )
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
            SetSecurityDescriptorDacl(
                windows::Win32::Security::PSECURITY_DESCRIPTOR((&raw mut sd).cast()),
                true,
                Some(acl_ptr),
                false,
            )
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;
        }

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(24),
            lpSecurityDescriptor: (&raw mut sd).cast(),
            bInheritHandle: false.into(),
        };

        let mut opts = ServerOptions::new();
        opts.reject_remote_clients(true);
        if first {
            opts.first_pipe_instance(true);
        }
        // SAFETY: `sa`, `sd`, and `acl_words` remain alive and valid for the duration of `CreateNamedPipeW`.
        unsafe { opts.create_with_security_attributes_raw(address, (&raw mut sa).cast()) }
    }

    pub fn verify_pipe_server_owner(raw_handle: *mut c_void) -> io::Result<()> {
        let mut server_pid = 0_u32;
        // SAFETY: `raw_handle` is an open named-pipe client handle.
        unsafe { GetNamedPipeServerProcessId(HANDLE(raw_handle), &raw mut server_pid) }
            .map_err(|err| io::Error::new(io::ErrorKind::PermissionDenied, err.to_string()))?;

        // SAFETY: Opening the pipe server process with minimal query rights to inspect its owner SID.
        let proc_handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, server_pid) }.map_err(
                |err| {
                    io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("could not verify IPC server owner: {err}"),
                    )
                },
            )?;
        let owner_sid_res = process_user_sid_bytes(proc_handle);
        // SAFETY: `proc_handle` was opened by `OpenProcess`.
        let _ = unsafe { CloseHandle(proc_handle) };
        let mut owner_sid = owner_sid_res?;
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle valid for the current process.
        let mut my_sid = process_user_sid_bytes(unsafe { GetCurrentProcess() })?;

        // SAFETY: Both SID buffers are valid SIDs obtained from `GetTokenInformation`.
        let same = unsafe {
            EqualSid(
                PSID(owner_sid.as_mut_ptr().cast()),
                PSID(my_sid.as_mut_ptr().cast()),
            )
        }
        .is_ok();
        if !same {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "IPC pipe server belongs to a different user",
            ));
        }
        Ok(())
    }
}

#[cfg(unix)]
mod unix_ipc_security {
    use std::io;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::Path;

    pub fn current_euid() -> u32 {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: `geteuid` is thread-safe and has no preconditions.
            unsafe { libc::geteuid() }
        }
        #[cfg(not(target_os = "linux"))]
        {
            std::fs::metadata("/proc/self").map_or(u32::MAX, |m| m.uid())
        }
    }

    #[allow(clippy::verbose_bit_mask)] // Octal permission mask is clearer than `trailing_zeros() >= 6`.
    pub fn is_private_user_dir(path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        meta.file_type().is_dir() && meta.uid() == current_euid() && (meta.mode() & 0o077) == 0
    }

    pub fn create_verified_private_dir(path: &Path) -> io::Result<()> {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if !meta.file_type().is_dir() || meta.uid() != current_euid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "IPC directory {} is not a real directory owned by current user",
                        path.display()
                    ),
                ));
            }
        } else {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(path)?;
        }

        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_dir() || meta.uid() != current_euid() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "IPC directory {} is not a real directory owned by current user",
                    path.display()
                ),
            ));
        }

        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        if !is_private_user_dir(path) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "IPC directory {} is not a private 0700 directory owned by current user",
                    path.display()
                ),
            ));
        }
        Ok(())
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
            _session_id: u64,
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
        let healthy = IpcClient::connect(&endpoint)
            .await
            .expect("healthy connect");
        assert_eq!(
            healthy.request(IpcRequest::Ping).await.expect("ping"),
            IpcResponse::Pong
        );

        let _ = shutdown_tx.send(true);
        server_task.await.expect("server joined");
    }

    struct SlowCalHandler {
        cancelled: Arc<AtomicBool>,
        cleanup_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<SessionCleanup>>>,
    }

    impl IpcHandler for SlowCalHandler {
        fn handle(
            &self,
            _session_id: u64,
            request: IpcRequest,
            direct_events: mpsc::UnboundedSender<IpcEvent>,
        ) -> BoxFuture<'_, IpcResponse> {
            Box::pin(async move {
                match request {
                    IpcRequest::CalibrateLight { .. } => {
                        let _ = direct_events.send(IpcEvent::CalibrationProgress {
                            message: "Step 1".to_owned(),
                        });
                        for _ in 0..100 {
                            if self.cancelled.load(Ordering::Acquire) {
                                return IpcResponse::CalibrationFinished {
                                    error: Some("Calibration cancelled.".to_owned()),
                                };
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                        IpcResponse::CalibrationFinished { error: None }
                    }
                    IpcRequest::CancelCalibration => {
                        self.cancelled.store(true, Ordering::Release);
                        IpcResponse::Ack
                    }
                    _ => IpcResponse::Ack,
                }
            })
        }

        fn on_client_disconnected(&self, _session_id: u64, cleanup: SessionCleanup) {
            if let Ok(mut guard) = self.cleanup_tx.try_lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(cleanup);
            }
        }
    }

    #[tokio::test]
    async fn ipc_multiplexes_cancel_during_long_calibration_and_reports_disconnect_cleanup() {
        let (endpoint, _guard) = unique_test_endpoint();
        let (events_tx, _) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (cleanup_tx, cleanup_rx) = tokio::sync::oneshot::channel();
        let handler = Arc::new(SlowCalHandler {
            cancelled: Arc::new(AtomicBool::new(false)),
            cleanup_tx: tokio::sync::Mutex::new(Some(cleanup_tx)),
        });

        let srv_endpoint = endpoint.clone();
        let server_task = tokio::spawn(async move {
            run_server(srv_endpoint, handler, events_tx, shutdown_rx)
                .await
                .expect("server ran cleanly");
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        let client = IpcClient::connect(&endpoint).await.expect("connect");
        let (requester, mut events_rx) = client.split();

        assert_eq!(
            requester
                .request(IpcRequest::SetPreviewBrightness {
                    brightness: Some(42)
                })
                .await
                .expect("preview"),
            IpcResponse::Ack
        );

        let cal_req = requester.clone();
        let cal_task = tokio::spawn(async move {
            cal_req
                .request(IpcRequest::CalibrateLight {
                    level: CalibrationLevel::Bright,
                    brightness: 42,
                })
                .await
        });

        let progress = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
            .await
            .expect("progress timeout")
            .expect("progress event");
        assert_eq!(
            progress,
            IpcEvent::CalibrationProgress {
                message: "Step 1".to_owned()
            }
        );

        // Cancel must succeed concurrently while CalibrateLight is still running.
        assert_eq!(
            requester
                .request(IpcRequest::CancelCalibration)
                .await
                .expect("cancel"),
            IpcResponse::Ack
        );
        let cal_resp = cal_task.await.expect("join").expect("cal resp");
        assert_eq!(
            cal_resp,
            IpcResponse::CalibrationFinished {
                error: Some("Calibration cancelled.".to_owned())
            }
        );

        // Dropping the client without CloseSettings must report had_preview=true.
        drop(requester);
        drop(events_rx);
        let cleanup = tokio::time::timeout(Duration::from_secs(2), cleanup_rx)
            .await
            .expect("cleanup timeout")
            .expect("cleanup value");
        assert!(cleanup.had_preview);

        let _ = shutdown_tx.send(true);
        server_task.await.expect("server joined");
    }

    struct OrderRecordingHandler {
        events: std::sync::Mutex<Vec<String>>,
        done_tx: tokio::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl IpcHandler for OrderRecordingHandler {
        fn handle(
            &self,
            _session_id: u64,
            request: IpcRequest,
            _direct_events: mpsc::UnboundedSender<IpcEvent>,
        ) -> BoxFuture<'_, IpcResponse> {
            Box::pin(async move {
                if let IpcRequest::SetPreviewBrightness { brightness } = request {
                    self.events
                        .lock()
                        .unwrap()
                        .push(format!("preview:{brightness:?}"));
                }
                IpcResponse::Ack
            })
        }

        fn on_client_disconnected(&self, _session_id: u64, cleanup: SessionCleanup) {
            self.events
                .lock()
                .unwrap()
                .push(format!("disconnect:{}", cleanup.had_preview));
            if let Ok(mut guard) = self.done_tx.try_lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(());
            }
        }
    }

    #[tokio::test]
    async fn ipc_fast_requests_execute_in_order_before_eof_disconnect_cleanup() {
        let (endpoint, _guard) = unique_test_endpoint();
        let (events_tx, _) = broadcast::channel(8);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let handler = Arc::new(OrderRecordingHandler {
            events: std::sync::Mutex::new(Vec::new()),
            done_tx: tokio::sync::Mutex::new(Some(done_tx)),
        });

        let srv_endpoint = endpoint.clone();
        let srv_handler = Arc::clone(&handler);
        let server_task = tokio::spawn(async move {
            run_server(srv_endpoint, srv_handler, events_tx, shutdown_rx)
                .await
                .expect("server ran cleanly");
        });
        tokio::time::sleep(Duration::from_millis(30)).await;

        #[cfg(windows)]
        let mut raw = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&endpoint.address)
            .expect("raw connect");
        #[cfg(unix)]
        let mut raw = tokio::net::UnixStream::connect(&endpoint.address)
            .await
            .expect("raw connect");

        // Pipeline two preview updates and immediately close (EOF) without waiting for replies.
        let line1 = serde_json::to_string(&IpcRequestEnvelope {
            id: 1,
            request: IpcRequest::SetPreviewBrightness {
                brightness: Some(50),
            },
        })
        .unwrap();
        let line2 = serde_json::to_string(&IpcRequestEnvelope {
            id: 2,
            request: IpcRequest::SetPreviewBrightness {
                brightness: Some(75),
            },
        })
        .unwrap();
        raw.write_all(format!("{line1}\n{line2}\n").as_bytes())
            .await
            .expect("write pipelined");
        let _ = raw.shutdown().await;
        drop(raw);

        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("disconnect timeout")
            .expect("disconnect signal");

        assert_eq!(
            *handler.events.lock().unwrap(),
            vec![
                "preview:Some(50)".to_owned(),
                "preview:Some(75)".to_owned(),
                "disconnect:true".to_owned(),
            ]
        );

        let _ = shutdown_tx.send(true);
        server_task.await.expect("server joined");
    }
}
