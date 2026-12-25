use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use monitorcomfort_core::ambient::CalibrationLevel;
use monitorcomfort_core::clock::{Clock, SystemClock};
use monitorcomfort_core::settings::{SettingsFiles, UiState, UiStateStore};
use monitorcomfort_core::solar::LocationLookup;
use monitorcomfort_core::storage::StorageLocations;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{error, info, warn};

use crate::ambient_service::AmbientLightService;
use crate::cli::{EXIT_FAILURE, EXIT_SUCCESS};
use crate::controller::ComfortController;
use crate::ipc::{
    self, BoxFuture, DaemonSnapshot, IpcEndpoint, IpcEvent, IpcHandler, IpcRequest, IpcResponse,
};
use crate::platform::{
    AutostartBackend, DisplayEventBackend, LocationBackend, PlatformBackends, TrayEvent,
};
use crate::settings_service::SettingsService;

const PAUSE_DURATION: chrono::Duration = chrono::Duration::hours(1);
const PROBE_FRAMES_PER_STEP: usize = 30;

type UiStateWarn = fn(String);

/// Composes the core services, platform backends, and IPC/tray lifecycle for the daemon and CLI commands.
pub struct DaemonHost {
    paths: StorageLocations,
    settings: Arc<SettingsService>,
    ui_state: Mutex<UiStateStore<UiStateWarn>>,
    ambient: Arc<AmbientLightService>,
    controller: Arc<ComfortController>,
    location: Arc<dyn LocationBackend>,
    autostart: Arc<dyn AutostartBackend>,
    display_events: Arc<dyn DisplayEventBackend>,
    clock: Arc<dyn Clock>,
    events_tx: broadcast::Sender<IpcEvent>,
    settings_child: Mutex<Option<Child>>,
    calibration_cancel: Mutex<Option<(u64, Arc<AtomicBool>)>>,
}

#[allow(clippy::needless_pass_by_value)] // Matches `UiStateStore`'s `FnMut(String)` callback signature.
fn log_ui_state_warning(message: String) {
    warn!(problem = %message, "UI state warning");
}

impl DaemonHost {
    pub fn new(paths: StorageLocations, backends: PlatformBackends) -> Arc<Self> {
        Self::with_clock(paths, backends, Arc::new(SystemClock))
    }

    pub fn with_clock(
        paths: StorageLocations,
        backends: PlatformBackends,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        let settings = SettingsService::new(SettingsFiles::settings(&paths.settings_directory));
        let ui_state_store = UiStateStore::new(
            SettingsFiles::ui_state_file(&paths.settings_directory),
            log_ui_state_warning as UiStateWarn,
        );
        let originals_file = SettingsFiles::originals(&paths.settings_directory);

        let controller_ref: Arc<OnceLock<Weak<ComfortController>>> = Arc::new(OnceLock::new());
        let paused_ref = Arc::clone(&controller_ref);
        let is_paused = Arc::new(move || {
            paused_ref
                .get()
                .and_then(Weak::upgrade)
                .is_some_and(|ctrl| ctrl.is_paused())
        });

        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            backends.camera,
            backends.idle,
            Arc::clone(&clock),
            is_paused,
        );

        let controller = ComfortController::new(
            Arc::clone(&settings),
            backends.monitors,
            backends.fullscreen,
            originals_file,
            Arc::clone(&ambient),
            Arc::clone(&clock),
        );
        let _ = controller_ref.set(Arc::downgrade(&controller));

        let (events_tx, _) = broadcast::channel(32);

        Arc::new(Self {
            paths,
            settings,
            ui_state: Mutex::new(ui_state_store),
            ambient,
            controller,
            location: backends.location,
            autostart: backends.autostart,
            display_events: backends.display_events,
            clock,
            events_tx,
            settings_child: Mutex::new(None),
            calibration_cancel: Mutex::new(None),
        })
    }

    pub fn snapshot(&self) -> DaemonSnapshot {
        let page = self
            .ui_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .settings_page();
        DaemonSnapshot {
            settings: self.settings.current(),
            ui_state: UiState {
                schema_version: UiState::CURRENT_SCHEMA_VERSION,
                settings_page: page,
            },
            status: self.controller.status(),
            ambient_reading: self.ambient.latest(),
            ambient_error: self.ambient.last_error(),
            is_first_run: self.settings.is_first_run(),
            platform_name: self.location.platform_name().to_owned(),
        }
    }

    /// Brings an existing `--settings` window to the front or spawns a new one.
    pub fn open_or_focus_settings(&self) {
        let mut child_guard = self
            .settings_child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    let _ = self.events_tx.send(IpcEvent::FocusSettings);
                    return;
                }
                Ok(Some(_)) | Err(_) => {
                    *child_guard = None;
                }
            }
        }

        let Ok(exe) = std::env::current_exe() else {
            warn!("Could not determine current executable to launch --settings");
            return;
        };

        match Command::new(&exe)
            .arg("--settings")
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(child) => {
                *child_guard = Some(child);
            }
            Err(err) => {
                warn!(path = %exe.display(), error = %err, "Could not launch settings window");
            }
        }
    }

    /// Runs the resident daemon, system tray, and local IPC server until Quit or OS shutdown.
    pub async fn run_daemon(self: Arc<Self>) -> i32 {
        if let Err(err) = self
            .autostart
            .apply(self.settings.current().start_with_windows)
        {
            warn!(error = %err, "Failed applying autostart preference on startup");
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (tray, mut tray_rx) = crate::platform::start_tray();
        let display_rx = self.display_events.start();

        let saver_task = self.settings.spawn_saver(shutdown_rx.clone());
        let ambient_task = self.ambient.spawn_loop(shutdown_rx.clone());
        let controller_task = self.controller.spawn_loop(display_rx, shutdown_rx.clone());

        let endpoint = IpcEndpoint::for_storage(&self.paths);
        let ipc_handler: Arc<dyn IpcHandler> = self.clone();
        let ipc_events = self.events_tx.clone();
        let ipc_shutdown = shutdown_rx.clone();
        let ipc_task = tokio::spawn(async move {
            if let Err(err) = ipc::run_server(endpoint, ipc_handler, ipc_events, ipc_shutdown).await
            {
                error!(error = %err, "Local IPC server stopped with error");
            }
        });

        let status_host = Arc::clone(&self);
        let status_tray = Arc::clone(&tray);
        let mut status_shutdown = shutdown_rx.clone();
        let status_task = tokio::spawn(async move {
            let mut status_rx = status_host.controller.subscribe_status();
            let mut settings_rx = status_host.settings.subscribe();
            let mut ambient_rx = status_host.ambient.subscribe();

            loop {
                let publish = tokio::select! {
                    Ok(()) = status_rx.changed() => true,
                    Ok(()) = settings_rx.changed() => true,
                    Ok(()) = ambient_rx.changed() => true,
                    _ = status_shutdown.changed() => {
                        if *status_shutdown.borrow() {
                            break;
                        }
                        false
                    }
                };
                if publish {
                    let snapshot = status_host.snapshot();
                    status_tray.update(&snapshot.status);
                    let _ = status_host.events_tx.send(IpcEvent::StatusUpdated {
                        snapshot: Box::new(snapshot),
                    });
                }
            }
        });

        if self.settings.is_first_run() {
            self.open_or_focus_settings();
        }

        loop {
            tokio::select! {
                event = tray_rx.recv() => {
                    match event {
                        Some(TrayEvent::OpenSettings) => self.open_or_focus_settings(),
                        Some(TrayEvent::PauseOneHour) => {
                            let until = self.clock.now_utc() + PAUSE_DURATION;
                            self.controller.pause_until(until);
                        }
                        Some(TrayEvent::Resume) => self.controller.resume(),
                        Some(TrayEvent::RestoreOriginals) => self.controller.restore_originals(),
                        Some(TrayEvent::Quit) | None => {
                            info!("Tray requested shutdown");
                            break;
                        }
                    }
                }
                () = shutdown_signal() => {
                    info!("Received shutdown signal");
                    break;
                }
            }
        }

        self.cancel_active_calibration();
        shutdown_tx.send_replace(true);
        tray.shutdown();
        self.settings.flush();

        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            let _ = tokio::join!(
                saver_task,
                ambient_task,
                controller_task,
                ipc_task,
                status_task
            );
        })
        .await;

        EXIT_SUCCESS
    }

    pub async fn run_restore(&self) -> i32 {
        info!("Restoring original monitor settings on request");
        self.controller.restore_now().await;
        EXIT_SUCCESS
    }

    pub async fn run_measure_light(&self) -> i32 {
        let cancel = Arc::new(AtomicBool::new(false));
        let reading = self.ambient.measure_now(cancel).await;
        let last_error = self.ambient.last_error();
        info!(?reading, ?last_error, "Measure light finished");
        if let Some(reading) = reading {
            let kelvin = reading
                .kelvin
                .map_or_else(|| "n/a".to_owned(), |k| format!("{k}K"));
            println!(
                "Ambient light: {:.2} stops (colour: {kelvin})",
                reading.light_stops
            );
            EXIT_SUCCESS
        } else {
            eprintln!(
                "Measure light failed: {}",
                last_error.unwrap_or_else(|| "unknown error".to_owned())
            );
            EXIT_FAILURE
        }
    }

    pub async fn run_probe_light(&self) -> i32 {
        let cancel = Arc::new(AtomicBool::new(false));
        let result = self.ambient.probe(PROBE_FRAMES_PER_STEP, cancel).await;
        let Some(probe) = result.value else {
            let msg = result.error.unwrap_or_else(|| "probe failed".to_owned());
            error!(error = %msg, "Probe light failed");
            eprintln!("Probe light failed: {msg}");
            return EXIT_FAILURE;
        };

        let settled = format_frames(&probe.settled_frames_y);
        info!(
            exposure = probe.settled_exposure_log2,
            gain = probe.settled_gain,
            frames = %settled,
            "Probe light: automatic exposure settled"
        );
        println!(
            "Auto exposure: 2^{} s, gain {}; frames: {settled}",
            probe.settled_exposure_log2, probe.settled_gain
        );
        for step in &probe.steps {
            let frames = format_frames(&step.frames_y);
            info!(
                exposure = step.exposure_log2,
                gain = step.gain,
                frames = %frames,
                "Probe light: locked step"
            );
            println!(
                "Locked: 2^{} s, gain {}; frames: {frames}",
                step.exposure_log2, step.gain
            );
        }
        EXIT_SUCCESS
    }

    pub async fn run_calibrate_light(&self, brightness: i32, level: CalibrationLevel) -> i32 {
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = self
            .ambient
            .calibrate(level, brightness, None, cancel)
            .await;
        self.settings.flush();
        match outcome {
            Ok(()) => {
                info!(?level, brightness, "Calibrate light completed");
                println!("Calibrated {level:?} room at {brightness}% brightness.");
                EXIT_SUCCESS
            }
            Err(err) => {
                error!(?level, brightness, error = %err, "Calibrate light failed");
                eprintln!("Calibrate light failed: {err}");
                EXIT_FAILURE
            }
        }
    }

    fn cancel_active_calibration(&self) {
        if let Some((_, flag)) = self
            .calibration_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn cancel_calibration_for_session(&self, session_id: u64) {
        if let Some((owner, flag)) = self
            .calibration_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            && *owner == session_id
        {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl IpcHandler for DaemonHost {
    fn handle(
        &self,
        session_id: u64,
        request: IpcRequest,
        direct_events: mpsc::UnboundedSender<IpcEvent>,
    ) -> BoxFuture<'_, IpcResponse> {
        Box::pin(async move {
            match request {
                IpcRequest::Ping => IpcResponse::Pong,
                IpcRequest::GetState => IpcResponse::State {
                    snapshot: Box::new(self.snapshot()),
                },
                IpcRequest::UpdateSettings { settings } => {
                    let prev_autostart = self.settings.current().start_with_windows;
                    let next_autostart = settings.start_with_windows;
                    self.settings.update(|_| settings);
                    if prev_autostart != next_autostart
                        && let Err(err) = self.autostart.apply(next_autostart)
                    {
                        warn!(error = %err, "Failed applying autostart preference");
                        self.settings.update(|s| {
                            let mut reverted = s.clone();
                            reverted.start_with_windows = prev_autostart;
                            reverted
                        });
                        return IpcResponse::Error {
                            message: format!("Could not update sign-in startup: {err}"),
                        };
                    }
                    IpcResponse::Ack
                }
                IpcRequest::SaveUiState { state } => {
                    self.ui_state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remember_settings_page(state.settings_page);
                    IpcResponse::Ack
                }
                IpcRequest::SetPaused { paused } => {
                    if paused {
                        self.controller
                            .pause_until(self.clock.now_utc() + PAUSE_DURATION);
                    } else {
                        self.controller.resume();
                    }
                    IpcResponse::Ack
                }
                IpcRequest::Reapply => {
                    self.controller.request_apply();
                    IpcResponse::Ack
                }
                IpcRequest::Restore => {
                    self.controller.restore_originals();
                    IpcResponse::Ack
                }
                IpcRequest::DetectLocation => self.handle_detect_location().await,
                IpcRequest::ListCameras => {
                    let cameras = self.ambient.list_cameras().await;
                    IpcResponse::Cameras { cameras }
                }
                IpcRequest::ChooseCamera { camera } => {
                    self.ambient.choose_camera(&camera);
                    IpcResponse::Ack
                }
                IpcRequest::MeasureLight => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    let reading = self.ambient.measure_now(cancel).await;
                    let error = if reading.is_none() {
                        self.ambient.last_error()
                    } else {
                        None
                    };
                    IpcResponse::LightMeasured { reading, error }
                }
                IpcRequest::CalibrateLight { level, brightness } => {
                    self.handle_calibrate_light(session_id, level, brightness, direct_events)
                        .await
                }
                IpcRequest::CancelCalibration => {
                    self.cancel_active_calibration();
                    IpcResponse::Ack
                }
                IpcRequest::SetPreviewBrightness { brightness } => {
                    self.controller.set_preview_brightness(brightness);
                    IpcResponse::Ack
                }
                IpcRequest::OpenSettings => {
                    self.open_or_focus_settings();
                    IpcResponse::Ack
                }
                IpcRequest::CloseSettings => {
                    self.controller.set_preview_brightness(None);
                    self.settings.flush();
                    IpcResponse::Ack
                }
            }
        })
    }

    fn on_client_disconnected(&self, session_id: u64, cleanup: crate::ipc::SessionCleanup) {
        if cleanup.had_preview {
            self.controller.set_preview_brightness(None);
        }
        if cleanup.had_calibration {
            self.cancel_calibration_for_session(session_id);
        }
        if cleanup.had_settings_write {
            self.settings.flush();
        }
    }
}

impl DaemonHost {
    async fn handle_detect_location(&self) -> IpcResponse {
        let backend = Arc::clone(&self.location);
        let platform = backend.platform_name();
        let raw = tokio::task::spawn_blocking(move || backend.detect_location())
            .await
            .unwrap_or(Err(monitorcomfort_core::solar::LocationLookupError::Failed));

        match LocationLookup::interpret(&raw, platform) {
            Ok(res) => {
                if let Some(loc) = res.location {
                    self.settings.update(|s| {
                        let mut next = s.clone();
                        next.location = Some(loc);
                        next
                    });
                    IpcResponse::LocationDetected {
                        location: Some(loc),
                        message: format!(
                            "Location set to {:.2}°, {:.2}°",
                            loc.latitude(),
                            loc.longitude()
                        ),
                    }
                } else {
                    IpcResponse::LocationDetected {
                        location: None,
                        message: res
                            .error
                            .unwrap_or_else(|| "Location could not be determined.".to_owned()),
                    }
                }
            }
            Err(_) => IpcResponse::LocationDetected {
                location: None,
                message: "Location lookup cancelled.".to_owned(),
            },
        }
    }

    async fn handle_calibrate_light(
        &self,
        session_id: u64,
        level: CalibrationLevel,
        brightness: i32,
        direct_events: mpsc::UnboundedSender<IpcEvent>,
    ) -> IpcResponse {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut slot = self
                .calibration_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((_, prev)) = slot.replace((session_id, Arc::clone(&cancel))) {
                prev.store(true, Ordering::Relaxed);
            }
        }

        let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<String>();
        let forwarder = tokio::spawn(async move {
            while let Some(message) = prog_rx.recv().await {
                if direct_events
                    .send(IpcEvent::CalibrationProgress { message })
                    .is_err()
                {
                    break;
                }
            }
        });

        let result = self
            .ambient
            .calibrate(level, brightness, Some(prog_tx), Arc::clone(&cancel))
            .await;
        let _ = forwarder.await;

        {
            let mut slot = self
                .calibration_cancel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if slot
                .as_ref()
                .is_some_and(|(_, cur)| Arc::ptr_eq(cur, &cancel))
            {
                *slot = None;
            }
        }

        IpcResponse::CalibrationFinished {
            error: result.err(),
        }
    }
}

fn format_frames(values: &[f64]) -> String {
    values
        .iter()
        .map(|v| format!("{v:.4}"))
        .collect::<Vec<_>>()
        .join(" ")
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = async {
                if let Some(stream) = sigterm.as_mut() {
                    let _ = stream.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    use chrono::{TimeZone, Utc};
    use monitorcomfort_core::ambient::CameraDevice;
    use monitorcomfort_core::clock::FakeClock;
    use monitorcomfort_core::monitors::MonitorSupport;
    use monitorcomfort_core::solar::{GeoLocation, LocationLookupError};

    use crate::platform::{
        CameraMeterBackend, CameraProbe, CameraSample, CameraSweeps, DisplayEvent,
        FullscreenBackend, FullscreenDetection, IdleBackend, MeterResult, MonitorBackend,
        MonitorHandle, MonitorName,
    };

    struct StubMonitors;
    impl MonitorBackend for StubMonitors {
        fn topology(&self) -> String {
            "stub".to_owned()
        }
        fn enumerate(&self) -> Vec<Box<dyn MonitorHandle>> {
            Vec::new()
        }
        fn names(&self) -> Vec<MonitorName> {
            Vec::new()
        }
        fn forget_names(&self) {}
        fn support_of(&self, _: &dyn MonitorHandle) -> MonitorSupport {
            MonitorSupport::None
        }
        fn has_capabilities(&self, _: &str) -> bool {
            false
        }
    }

    struct StubFullscreen;
    impl FullscreenBackend for StubFullscreen {
        fn detect(&self) -> FullscreenDetection {
            FullscreenDetection::None
        }
    }

    struct StubEvents;
    impl DisplayEventBackend for StubEvents {
        fn start(&self) -> mpsc::UnboundedReceiver<DisplayEvent> {
            let (_tx, rx) = mpsc::unbounded_channel();
            rx
        }
    }

    struct StubCamera;
    impl CameraMeterBackend for StubCamera {
        fn list_cameras(&self) -> Vec<CameraDevice> {
            vec![CameraDevice::new("cam-1", "Stub Cam")]
        }
        fn measure(&self, _: Option<&str>, _: &AtomicBool) -> MeterResult<CameraSample> {
            MeterResult::err("no camera")
        }
        fn sweep(&self, _: Option<&str>, _: &AtomicBool) -> MeterResult<CameraSweeps> {
            MeterResult::err("no camera")
        }
        fn probe(&self, _: Option<&str>, _: usize, _: &AtomicBool) -> MeterResult<CameraProbe> {
            MeterResult::err("no camera")
        }
    }

    struct StubIdle;
    impl IdleBackend for StubIdle {
        fn idle_duration(&self) -> Option<Duration> {
            Some(Duration::from_secs(0))
        }
    }

    struct StubLocation(GeoLocation);
    impl LocationBackend for StubLocation {
        fn platform_name(&self) -> &'static str {
            "TestOS"
        }
        fn detect_location(&self) -> Result<GeoLocation, LocationLookupError> {
            Ok(self.0)
        }
    }

    struct CountingAutostart(AtomicUsize);
    impl AutostartBackend for CountingAutostart {
        fn apply(&self, _: bool) -> Result<(), String> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[tokio::test]
    async fn daemon_ipc_handler_round_trips_state_settings_pause_and_location() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = StorageLocations {
            settings_directory: dir.path().join("settings"),
            log_directory: dir.path().join("logs"),
            default_log_directory: dir.path().join("logs"),
            instance_lock_file: dir.path().join("settings").join("instance.lock"),
            warning: None,
        };
        let autostart = Arc::new(CountingAutostart(AtomicUsize::new(0)));
        let backends = PlatformBackends {
            monitors: Arc::new(StubMonitors),
            fullscreen: Arc::new(StubFullscreen),
            display_events: Arc::new(StubEvents),
            camera: Arc::new(StubCamera),
            idle: Arc::new(StubIdle),
            location: Arc::new(StubLocation(GeoLocation::new(48.14, 11.58).unwrap())),
            autostart: Arc::clone(&autostart) as Arc<dyn AutostartBackend>,
        };
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap(),
        ));
        let host = DaemonHost::with_clock(paths, backends, clock);

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        assert_eq!(
            host.handle(1, IpcRequest::Ping, ev_tx.clone()).await,
            IpcResponse::Pong
        );

        // DetectLocation updates settings to Munich.
        let loc_resp = host
            .handle(1, IpcRequest::DetectLocation, ev_tx.clone())
            .await;
        match loc_resp {
            IpcResponse::LocationDetected { location, .. } => {
                assert_eq!(location, Some(GeoLocation::new(48.14, 11.58).unwrap()));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        // Toggle start_with_windows via UpdateSettings triggers autostart backend.
        let mut updated = host.snapshot().settings;
        updated.start_with_windows = !updated.start_with_windows;
        assert_eq!(
            host.handle(
                1,
                IpcRequest::UpdateSettings { settings: updated },
                ev_tx.clone()
            )
            .await,
            IpcResponse::Ack
        );
        assert_eq!(autostart.0.load(Ordering::Relaxed), 1);

        // Pause and resume.
        assert_eq!(
            host.handle(1, IpcRequest::SetPaused { paused: true }, ev_tx.clone())
                .await,
            IpcResponse::Ack
        );
        assert!(host.controller.is_paused());
        assert_eq!(
            host.handle(1, IpcRequest::SetPaused { paused: false }, ev_tx)
                .await,
            IpcResponse::Ack
        );
        assert!(!host.controller.is_paused());
    }

    #[tokio::test]
    async fn daemon_reverts_autostart_on_error_and_clears_preview_on_disconnect() {
        struct FailingAutostart;
        impl AutostartBackend for FailingAutostart {
            fn apply(&self, _: bool) -> Result<(), String> {
                Err("access denied".to_owned())
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let paths = StorageLocations {
            settings_directory: dir.path().join("settings"),
            log_directory: dir.path().join("logs"),
            default_log_directory: dir.path().join("logs"),
            instance_lock_file: dir.path().join("settings").join("instance.lock"),
            warning: None,
        };
        let backends = PlatformBackends {
            monitors: Arc::new(StubMonitors),
            fullscreen: Arc::new(StubFullscreen),
            display_events: Arc::new(StubEvents),
            camera: Arc::new(StubCamera),
            idle: Arc::new(StubIdle),
            location: Arc::new(StubLocation(GeoLocation::new(48.14, 11.58).unwrap())),
            autostart: Arc::new(FailingAutostart),
        };
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap(),
        ));
        let host = DaemonHost::with_clock(paths, backends, clock);

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let original = host.snapshot().settings.start_with_windows;
        let mut updated = host.snapshot().settings;
        updated.start_with_windows = !original;

        let resp = host
            .handle(
                1,
                IpcRequest::UpdateSettings { settings: updated },
                ev_tx.clone(),
            )
            .await;
        assert!(matches!(resp, IpcResponse::Error { .. }));
        assert_eq!(host.snapshot().settings.start_with_windows, original);

        // Set preview and then simulate an unclean client disconnect -> preview must clear
        // and settings must flush to disk.
        assert_eq!(
            host.handle(
                1,
                IpcRequest::SetPreviewBrightness {
                    brightness: Some(33)
                },
                ev_tx,
            )
            .await,
            IpcResponse::Ack
        );
        assert_eq!(host.controller.preview_brightness(), Some(33));

        // Active calibration owned by session 2 must NOT be cancelled when session 1 disconnects.
        let session2_cancel = Arc::new(AtomicBool::new(false));
        *host
            .calibration_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((2, Arc::clone(&session2_cancel)));

        host.on_client_disconnected(
            1,
            crate::ipc::SessionCleanup {
                had_preview: true,
                had_calibration: true,
                had_settings_write: true,
            },
        );
        assert_eq!(host.controller.preview_brightness(), None);
        assert!(
            !session2_cancel.load(Ordering::Acquire),
            "disconnecting session 1 must not cancel session 2's calibration"
        );
        assert!(
            dir.path().join("settings").join("settings.json").exists(),
            "disconnect cleanup must flush pending settings writes"
        );

        // Disconnecting session 2 itself must cancel session 2's calibration.
        host.on_client_disconnected(
            2,
            crate::ipc::SessionCleanup {
                had_preview: false,
                had_calibration: true,
                had_settings_write: false,
            },
        );
        assert!(session2_cancel.load(Ordering::Acquire));
    }
}
