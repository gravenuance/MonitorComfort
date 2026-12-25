use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use chrono::{Local, NaiveTime, Timelike};
use monitorcomfort_core::ambient::{
    AmbientCalibration, AmbientReading, CalibrationLevel, CameraChoice, CameraDevice,
};
use monitorcomfort_core::colour::ColourTemperature;
use monitorcomfort_core::monitors::MonitorSupport;
use monitorcomfort_core::settings::{
    ComfortSettings, LightColour, LightLevel, SettingsPage, UiState,
};
use monitorcomfort_core::solar::{DayKind, GeoLocation, SolarCalculator};
use monitorcomfort_core::storage::StorageLocations;
use slint::{
    Color, ComponentHandle, Image, Model, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel,
};
use tokio::sync::mpsc;
use tracing::{error, info, warn};

use crate::cli::{EXIT_FAILURE, EXIT_SUCCESS};
use crate::controller::{ComfortStatus, ControllerState, DetectedMonitor, describe_status};
use crate::icon;
use crate::ipc::{
    DaemonSnapshot, IpcClient, IpcEndpoint, IpcEvent, IpcRequest, IpcRequester, IpcResponse,
};

slint::include_modules!();

const IPC_CONNECT_ATTEMPTS: usize = 6;
const IPC_RETRY_DELAY: Duration = Duration::from_millis(100);
const WARMTH_MAX_STEPS: i32 = (ColourTemperature::NEUTRAL - ColourTemperature::MINIMUM) / 100;

enum UiCommand {
    UpdateSettings {
        settings: Box<ComfortSettings>,
        mutates_camera: bool,
        mutates_autostart: bool,
    },
    SavePage(SettingsPage),
    SetPaused(bool),
    DetectLocation,
    ListCameras,
    ChooseCamera(CameraDevice),
    MeasureLight,
    CalibrateLight {
        level: CalibrationLevel,
        brightness: i32,
    },
    CancelCalibration,
    SetPreviewBrightness(Option<i32>),
    CloseAndExit,
}

struct SharedUiState {
    settings: ComfortSettings,
    status: ComfortStatus,
    ambient_reading: Option<AmbientReading>,
    ambient_error: Option<String>,
    cameras: Vec<CameraDevice>,
    previewing: bool,
    camera_busy: bool,
    calibrating: bool,
    camera_mutation_pending: usize,
}

impl Default for SharedUiState {
    fn default() -> Self {
        Self {
            settings: ComfortSettings::default(),
            status: ComfortStatus::initial(),
            ambient_reading: None,
            ambient_error: None,
            cameras: Vec::new(),
            previewing: false,
            camera_busy: false,
            calibrating: false,
            camera_mutation_pending: 0,
        }
    }
}

impl SharedUiState {
    fn from_snapshot(snapshot: &DaemonSnapshot) -> Self {
        Self {
            settings: snapshot.settings.clone(),
            status: snapshot.status.clone(),
            ambient_reading: snapshot.ambient_reading.clone(),
            ambient_error: snapshot.ambient_error.clone(),
            ..Self::default()
        }
    }
}

/// Runs the on-demand Slint `--settings` window connected to the running daemon over local IPC.
pub fn run_settings_window(paths: &StorageLocations) -> i32 {
    if let Err(err) = slint::BackendSelector::new()
        .renderer_name("software".into())
        .select()
    {
        error!(error = %err, "Failed selecting Slint software renderer");
        return EXIT_FAILURE;
    }

    let endpoint = IpcEndpoint::for_storage(paths);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<DaemonSnapshot, String>>(1);

    let window = match SettingsWindow::new() {
        Ok(win) => win,
        Err(err) => {
            error!(error = %err, "Failed creating settings window");
            return EXIT_FAILURE;
        }
    };

    let monitors_model = Rc::new(VecModel::<MonitorRowData>::default());
    let cameras_model = Rc::new(VecModel::<SharedString>::default());
    window.set_monitors(monitors_model.clone().into());
    window.set_camera_names(cameras_model.clone().into());
    window.set_window_icon(build_window_icon());

    let shared = Arc::new(Mutex::new(SharedUiState::default()));

    let worker_weak = window.as_weak();
    let worker_shared = Arc::clone(&shared);
    let worker_thread = thread::Builder::new()
        .name("mc-settings-ipc".to_owned())
        .spawn(move || {
            run_ipc_worker(endpoint, cmd_rx, init_tx, worker_weak, worker_shared);
        });

    let initial_snapshot = match init_rx.recv() {
        Ok(Ok(snapshot)) => snapshot,
        Ok(Err(msg)) => {
            warn!(error = %msg, "MonitorComfort daemon is not reachable for --settings");
            eprintln!("{msg}");
            return EXIT_FAILURE;
        }
        Err(_) => {
            error!("Settings IPC worker exited before providing initial state");
            return EXIT_FAILURE;
        }
    };

    {
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = SharedUiState::from_snapshot(&initial_snapshot);
    }

    apply_initial_snapshot(&window, &monitors_model, &initial_snapshot);
    wire_callbacks(&window, &shared, &monitors_model, &cmd_tx);
    let _ = cmd_tx.send(UiCommand::ListCameras);

    info!("Showing settings window");
    let run_result = window.run();

    let _ = cmd_tx.send(UiCommand::CloseAndExit);
    if let Ok(handle) = worker_thread {
        let _ = handle.join();
    }

    match run_result {
        Ok(()) => EXIT_SUCCESS,
        Err(err) => {
            error!(error = %err, "Settings window event loop failed");
            EXIT_FAILURE
        }
    }
}

fn build_window_icon() -> Image {
    let rgba = icon::render_app_icon(64, false);
    let buffer =
        SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba.pixels, rgba.width, rgba.height);
    Image::from_rgba8(buffer)
}

fn run_ipc_worker(
    endpoint: IpcEndpoint,
    mut cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
    init_tx: std::sync::mpsc::SyncSender<Result<DaemonSnapshot, String>>,
    window_weak: slint::Weak<SettingsWindow>,
    shared: Arc<Mutex<SharedUiState>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = init_tx.send(Err(format!("Could not start IPC runtime: {err}")));
            return;
        }
    };

    runtime.block_on(async move {
        let Some(client) = connect_with_retry(&endpoint).await else {
            let _ = init_tx.send(Err(
                "MonitorComfort is not running. Start MonitorComfort first.".to_owned(),
            ));
            return;
        };

        let (requester, mut events_rx) = client.split();

        let initial = match requester.request(IpcRequest::GetState).await {
            Ok(IpcResponse::State { snapshot }) => *snapshot,
            Ok(other) => {
                let _ = init_tx.send(Err(format!(
                    "Unexpected daemon response while opening settings: {other:?}"
                )));
                return;
            }
            Err(err) => {
                let _ = init_tx.send(Err(format!(
                    "Could not read state from MonitorComfort daemon: {err}"
                )));
                return;
            }
        };

        let mut authoritative_autostart = initial.settings.start_with_windows;
        if init_tx.send(Ok(initial)).is_err() {
            return;
        }

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    if matches!(cmd, UiCommand::CloseAndExit) {
                        let is_calibrating = shared
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .calibrating;
                        if is_calibrating {
                            let _ = tokio::time::timeout(
                                Duration::from_millis(250),
                                requester.request(IpcRequest::CancelCalibration),
                            )
                            .await;
                        }
                        let _ = tokio::time::timeout(
                            Duration::from_millis(500),
                            requester.request(IpcRequest::CloseSettings),
                        )
                        .await;
                        break;
                    }
                    dispatch_ui_command(
                        &requester,
                        cmd,
                        &window_weak,
                        &shared,
                        &mut authoritative_autostart,
                    )
                    .await;
                }
                event = events_rx.recv() => {
                    let Some(event) = event else {
                        info!("Daemon IPC connection closed; closing settings window");
                        let weak = window_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(win) = weak.upgrade() {
                                let _ = win.hide();
                            }
                        });
                        break;
                    };
                    handle_daemon_event(event, &window_weak, &shared);
                }
            }
        }
    });
}

async fn connect_with_retry(endpoint: &IpcEndpoint) -> Option<IpcClient> {
    for attempt in 0..IPC_CONNECT_ATTEMPTS {
        match IpcClient::connect(endpoint).await {
            Ok(client) => return Some(client),
            Err(_) if attempt + 1 < IPC_CONNECT_ATTEMPTS => {
                tokio::time::sleep(IPC_RETRY_DELAY).await;
            }
            Err(_) => return None,
        }
    }
    None
}

async fn dispatch_ui_command(
    requester: &IpcRequester,
    cmd: UiCommand,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
    authoritative_autostart: &mut bool,
) {
    match cmd {
        UiCommand::UpdateSettings {
            settings,
            mutates_camera,
            mutates_autostart,
        } => {
            handle_update_settings_cmd(
                requester,
                *settings,
                mutates_camera,
                mutates_autostart,
                window_weak,
                shared,
                authoritative_autostart,
            )
            .await;
        }
        UiCommand::SavePage(page) => {
            let _ = requester
                .request(IpcRequest::SaveUiState {
                    state: UiState {
                        schema_version: UiState::CURRENT_SCHEMA_VERSION,
                        settings_page: page,
                    },
                })
                .await;
        }
        UiCommand::SetPaused(paused) => {
            let _ = requester.request(IpcRequest::SetPaused { paused }).await;
        }
        UiCommand::DetectLocation => {
            let req = requester.clone();
            let weak = window_weak.clone();
            let shared_ref = Arc::clone(shared);
            tokio::spawn(async move {
                handle_detect_location_cmd(&req, &weak, &shared_ref).await;
            });
        }
        UiCommand::ListCameras => {
            let req = requester.clone();
            let weak = window_weak.clone();
            let shared_ref = Arc::clone(shared);
            tokio::spawn(async move {
                handle_list_cameras_cmd(&req, &weak, &shared_ref).await;
            });
        }
        UiCommand::ChooseCamera(camera) => {
            let _ = requester.request(IpcRequest::ChooseCamera { camera }).await;
            let shared_ref = Arc::clone(shared);
            let _ = slint::invoke_from_event_loop(move || {
                let mut guard = shared_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.camera_mutation_pending = guard.camera_mutation_pending.saturating_sub(1);
            });
        }
        UiCommand::MeasureLight => {
            let req = requester.clone();
            let weak = window_weak.clone();
            let shared_ref = Arc::clone(shared);
            tokio::spawn(async move {
                handle_measure_light_cmd(&req, &weak, &shared_ref).await;
            });
        }
        UiCommand::CalibrateLight { level, brightness } => {
            let req = requester.clone();
            let weak = window_weak.clone();
            let shared_ref = Arc::clone(shared);
            tokio::spawn(async move {
                handle_calibrate_light_cmd(&req, level, brightness, &weak, &shared_ref).await;
            });
        }
        UiCommand::CancelCalibration => {
            let _ = requester.request(IpcRequest::CancelCalibration).await;
        }
        UiCommand::SetPreviewBrightness(brightness) => {
            let _ = requester
                .request(IpcRequest::SetPreviewBrightness { brightness })
                .await;
        }
        UiCommand::CloseAndExit => {}
    }
}

async fn handle_update_settings_cmd(
    requester: &IpcRequester,
    mut settings: ComfortSettings,
    mutates_camera: bool,
    mutates_autostart: bool,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
    authoritative_autostart: &mut bool,
) {
    if !mutates_autostart {
        settings.start_with_windows = *authoritative_autostart;
    }
    let attempted_autostart = settings.start_with_windows;
    let response = requester
        .request(IpcRequest::UpdateSettings { settings })
        .await;
    let weak = window_weak.clone();
    let shared_ref = Arc::clone(shared);
    match response {
        Ok(IpcResponse::Ack) => {
            if mutates_autostart {
                *authoritative_autostart = attempted_autostart;
            }
            let _ = slint::invoke_from_event_loop(move || {
                if mutates_camera {
                    let mut guard = shared_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.camera_mutation_pending = guard.camera_mutation_pending.saturating_sub(1);
                }
                if mutates_autostart && let Some(win) = weak.upgrade() {
                    win.set_general_notice(SharedString::new());
                }
            });
        }
        Ok(IpcResponse::Error { message }) => {
            if let Ok(IpcResponse::State { snapshot }) =
                requester.request(IpcRequest::GetState).await
            {
                *authoritative_autostart = snapshot.settings.start_with_windows;
            }
            let reverted_autostart = *authoritative_autostart;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                {
                    let mut guard = shared_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if mutates_camera {
                        guard.camera_mutation_pending =
                            guard.camera_mutation_pending.saturating_sub(1);
                    }
                    guard.settings.start_with_windows = reverted_autostart;
                }
                win.set_start_with_windows(reverted_autostart);
                win.set_general_notice(message.into());
            });
        }
        _ => {
            if mutates_camera {
                let _ = slint::invoke_from_event_loop(move || {
                    let mut guard = shared_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.camera_mutation_pending = guard.camera_mutation_pending.saturating_sub(1);
                });
            }
        }
    }
}

async fn handle_detect_location_cmd(
    requester: &IpcRequester,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
) {
    let response = requester.request(IpcRequest::DetectLocation).await;
    let weak = window_weak.clone();
    let shared_ref = Arc::clone(shared);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        win.set_location_busy(false);
        match response {
            Ok(IpcResponse::LocationDetected { location, message }) => {
                if let Some(loc) = location {
                    {
                        let mut guard = shared_ref
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.settings.location = Some(loc);
                    }
                    win.set_latitude_text(format!("{:.2}", loc.latitude()).into());
                    win.set_longitude_text(format!("{:.2}", loc.longitude()).into());
                    win.set_location_message(SharedString::new());
                    win.set_sun_times(describe_sun_times(Some(loc)).into());
                } else {
                    win.set_location_message(message.into());
                }
            }
            Ok(IpcResponse::Error { message }) => {
                win.set_location_message(message.into());
            }
            Err(err) => {
                win.set_location_message(format!("Location lookup failed: {err}").into());
            }
            _ => {}
        }
    });
}

async fn handle_list_cameras_cmd(
    requester: &IpcRequester,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
) {
    if let Ok(IpcResponse::Cameras { cameras }) = requester.request(IpcRequest::ListCameras).await {
        let weak = window_weak.clone();
        let shared_ref = Arc::clone(shared);
        let _ = slint::invoke_from_event_loop(move || {
            let Some(win) = weak.upgrade() else {
                return;
            };
            let (names, selected_idx, has_choice) = {
                let mut guard = shared_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.cameras = cameras;
                let id = guard.settings.camera_light.camera_id.clone();
                let (selected_idx, has_choice) =
                    camera_selection_state(&guard.cameras, id.as_deref());
                let names: Vec<SharedString> = guard
                    .cameras
                    .iter()
                    .map(|c| SharedString::from(c.name.as_str()))
                    .collect();
                (names, selected_idx, has_choice)
            };
            let model = Rc::new(VecModel::from(names));
            win.set_camera_names(model.into());
            win.set_selected_camera_index(selected_idx);
            win.set_has_camera_choice(has_choice);
        });
    }
}

async fn handle_measure_light_cmd(
    requester: &IpcRequester,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
) {
    let response = requester.request(IpcRequest::MeasureLight).await;
    let weak = window_weak.clone();
    let shared_ref = Arc::clone(shared);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        let status_line = {
            let mut guard = shared_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.camera_busy = false;
            match response {
                Ok(IpcResponse::LightMeasured { reading, error }) => {
                    if reading.is_some() {
                        guard.ambient_reading = reading;
                    }
                    guard.ambient_error = error;
                }
                Err(err) => {
                    guard.ambient_error = Some(format!("Measurement failed: {err}"));
                }
                _ => {}
            }
            describe_camera(
                &guard.settings.camera_light,
                guard.ambient_reading.as_ref(),
                guard.ambient_error.as_deref(),
            )
        };
        win.set_camera_busy(false);
        win.set_camera_status(status_line.into());
    });
}

struct CameraUiSnapshot {
    calibration_summary: String,
    camera_status: String,
    selected_idx: i32,
    has_choice: bool,
    camera_enabled: bool,
    camera_busy: bool,
}

impl SharedUiState {
    fn camera_ui(&self, status_override: Option<String>) -> CameraUiSnapshot {
        let calibration_summary = describe_calibration(self.settings.camera_light.calibration);
        let camera_status = status_override.unwrap_or_else(|| {
            describe_camera(
                &self.settings.camera_light,
                self.ambient_reading.as_ref(),
                self.ambient_error.as_deref(),
            )
        });
        let (selected_idx, has_choice) = camera_selection_state(
            &self.cameras,
            self.settings.camera_light.camera_id.as_deref(),
        );
        CameraUiSnapshot {
            calibration_summary,
            camera_status,
            selected_idx,
            has_choice,
            camera_enabled: self.settings.camera_light.enabled,
            camera_busy: self.camera_busy,
        }
    }
}

fn apply_camera_ui(win: &SettingsWindow, cam_ui: &CameraUiSnapshot, update_status: bool) {
    win.set_camera_enabled(cam_ui.camera_enabled);
    win.set_calibration_summary(cam_ui.calibration_summary.as_str().into());
    win.set_selected_camera_index(cam_ui.selected_idx);
    win.set_has_camera_choice(cam_ui.has_choice);
    if update_status {
        win.set_camera_status(cam_ui.camera_status.as_str().into());
    }
}

async fn handle_calibrate_light_cmd(
    requester: &IpcRequester,
    level: CalibrationLevel,
    brightness: i32,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
) {
    let response = requester
        .request(IpcRequest::CalibrateLight { level, brightness })
        .await;
    let _ = requester
        .request(IpcRequest::SetPreviewBrightness { brightness: None })
        .await;
    let latest_state = requester.request(IpcRequest::GetState).await.ok();

    let weak = window_weak.clone();
    let shared_ref = Arc::clone(shared);
    let _ = slint::invoke_from_event_loop(move || {
        let Some(win) = weak.upgrade() else {
            return;
        };
        let error_msg = match response {
            Ok(IpcResponse::CalibrationFinished { error }) => error,
            Ok(IpcResponse::Error { message }) => Some(message),
            Err(err) => Some(format!("Calibration failed: {err}")),
            _ => None,
        };
        let cam_ui = {
            let mut guard = shared_ref
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.camera_busy = false;
            guard.calibrating = false;
            guard.previewing = false;
            if let Some(IpcResponse::State { snapshot }) = latest_state {
                guard.settings = snapshot.settings;
                guard.status = snapshot.status;
                guard.ambient_reading = snapshot.ambient_reading;
                guard.ambient_error = snapshot.ambient_error;
            }
            guard.camera_ui(error_msg)
        };
        win.set_camera_busy(false);
        win.set_calibrating(false);
        win.set_camera_enabled(cam_ui.camera_enabled);
        apply_camera_ui(&win, &cam_ui, true);
    });
}

fn handle_daemon_event(
    event: IpcEvent,
    window_weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
) {
    match event {
        IpcEvent::StatusUpdated { snapshot } => {
            let weak = window_weak.clone();
            let shared_ref = Arc::clone(shared);
            let _ = slint::invoke_from_event_loop(move || {
                let Some(win) = weak.upgrade() else {
                    return;
                };
                let (cam_ui, settings_copy) = {
                    let mut guard = shared_ref
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    guard.status.clone_from(&snapshot.status);
                    guard.ambient_reading.clone_from(&snapshot.ambient_reading);
                    guard.ambient_error.clone_from(&snapshot.ambient_error);
                    if guard.camera_mutation_pending == 0 {
                        guard
                            .settings
                            .camera_light
                            .clone_from(&snapshot.settings.camera_light);
                    }
                    (guard.camera_ui(None), guard.settings.clone())
                };

                apply_status_to_window(&win, &snapshot.status);
                sync_monitor_model(&win, &snapshot.status.monitors, &settings_copy);
                apply_camera_ui(&win, &cam_ui, !cam_ui.camera_busy);
            });
        }
        IpcEvent::CalibrationProgress { message } => {
            let weak = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = weak.upgrade() {
                    win.set_camera_status(message.into());
                }
            });
        }
        IpcEvent::FocusSettings => {
            let weak = window_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(win) = weak.upgrade() {
                    let _ = win.show();
                }
            });
        }
    }
}

fn apply_initial_snapshot(
    window: &SettingsWindow,
    monitors_model: &Rc<VecModel<MonitorRowData>>,
    snapshot: &DaemonSnapshot,
) {
    let settings = &snapshot.settings;
    let autostart_label = if snapshot.platform_name.eq_ignore_ascii_case("Windows") {
        "Start with Windows"
    } else {
        "Start on sign-in"
    };
    window.set_autostart_label(autostart_label.into());
    window.set_selected_page(snapshot.ui_state.settings_page.index() as i32);
    window.set_start_with_windows(settings.start_with_windows);

    // Profiles
    window.set_day_brightness(settings.day.brightness);
    window.set_day_warmth_step(kelvin_to_warmth_step(settings.day.kelvin));
    window.set_day_kelvin(settings.day.kelvin);
    window.set_day_swatch(kelvin_to_slint_color(settings.day.kelvin));

    window.set_evening_brightness(settings.evening.brightness);
    window.set_evening_warmth_step(kelvin_to_warmth_step(settings.evening.kelvin));
    window.set_evening_kelvin(settings.evening.kelvin);
    window.set_evening_swatch(kelvin_to_slint_color(settings.evening.kelvin));

    window.set_night_brightness(settings.night.brightness);
    window.set_night_warmth_step(kelvin_to_warmth_step(settings.night.kelvin));
    window.set_night_kelvin(settings.night.kelvin);
    window.set_night_swatch(kelvin_to_slint_color(settings.night.kelvin));

    // Schedule
    if let Some(loc) = settings.location {
        window.set_latitude_text(format!("{:.2}", loc.latitude()).into());
        window.set_longitude_text(format!("{:.2}", loc.longitude()).into());
    }
    window.set_sun_times(describe_sun_times(settings.location).into());
    window.set_night_start_text(format_time_hhmm(settings.night_start).into());
    window.set_night_end_text(format_time_hhmm(settings.night_end).into());

    // Room lights
    window.set_room_light_enabled(settings.room_light.enabled);
    window.set_lights_on_text(format_time_hhmm(settings.room_light.on_time).into());
    window.set_lights_off_text(format_time_hhmm(settings.room_light.off_time).into());
    window.set_light_curve(settings.room_light.curve);
    window.set_light_colour_index(light_colour_to_index(settings.room_light.colour));
    window.set_light_level_index(light_level_to_index(settings.room_light.level));

    // Camera
    window.set_camera_enabled(settings.camera_light.enabled);
    window.set_calibration_summary(describe_calibration(settings.camera_light.calibration).into());
    window.set_camera_status(
        describe_camera(
            &settings.camera_light,
            snapshot.ambient_reading.as_ref(),
            snapshot.ambient_error.as_deref(),
        )
        .into(),
    );
    let comfortable = settings
        .camera_light
        .calibration
        .and_then(|c| c.bright.map(|p| p.brightness))
        .unwrap_or(settings.day.brightness)
        .clamp(5, 100);
    window.set_comfortable_brightness(comfortable);

    // Full-screen
    window.set_dim_other_monitors(settings.fullscreen.dim_other_monitors);
    window.set_other_monitor_percent(settings.fullscreen.other_monitor_brightness_percent);

    apply_status_to_window(window, &snapshot.status);
    sync_monitor_vec_model(monitors_model, &snapshot.status.monitors, settings);
}

fn apply_status_to_window(window: &SettingsWindow, status: &ComfortStatus) {
    window.set_status_text(describe_status(status).into());
    window.set_is_paused(status.state == ControllerState::Paused);
    window.set_status_active(status.state == ControllerState::Active);
    window.set_status_attention(matches!(
        status.state,
        ControllerState::NeedsLocation | ControllerState::NoMonitors
    ));
    window.set_ddc_notice(status.ddc_notice.as_deref().unwrap_or_default().into());
    window.set_fullscreen_notice(
        status
            .fullscreen_notice
            .as_deref()
            .unwrap_or_default()
            .into(),
    );
}

fn sync_monitor_model(
    window: &SettingsWindow,
    detected: &[DetectedMonitor],
    settings: &ComfortSettings,
) {
    let model = window.get_monitors();
    if let Some(vec_model) = model.as_any().downcast_ref::<VecModel<MonitorRowData>>() {
        sync_monitor_vec_model(vec_model, detected, settings);
    }
}

fn sync_monitor_vec_model(
    vec_model: &VecModel<MonitorRowData>,
    detected: &[DetectedMonitor],
    settings: &ComfortSettings,
) {
    // Update existing rows in place so Slint keeps widget state; append or remove only diffs.
    let mut existing_ids: Vec<String> = (0..vec_model.row_count())
        .filter_map(|i| vec_model.row_data(i).map(|r| r.id.to_string()))
        .collect();

    for idx in (0..existing_ids.len()).rev() {
        if !detected
            .iter()
            .any(|d| d.id.eq_ignore_ascii_case(&existing_ids[idx]))
        {
            vec_model.remove(idx);
            existing_ids.remove(idx);
        }
    }

    for monitor in detected {
        let mon_settings = settings.for_monitor(&monitor.id);
        let row = MonitorRowData {
            id: monitor.id.as_str().into(),
            name: monitor.name.as_str().into(),
            support_text: support_text(monitor.support).into(),
            is_adjustable: monitor.support != MonitorSupport::None,
            enabled: mon_settings.enabled,
            brightness_offset: mon_settings.brightness_offset,
            offset_text: format_offset(mon_settings.brightness_offset).into(),
        };

        if let Some(pos) = existing_ids
            .iter()
            .position(|id| id.eq_ignore_ascii_case(&monitor.id))
        {
            vec_model.set_row_data(pos, row);
        } else {
            vec_model.push(row);
            existing_ids.push(monitor.id.clone());
        }
    }
}

#[allow(clippy::too_many_lines)] // Wires all 7 settings pages' callbacks in one cohesive registration block.
fn wire_callbacks(
    window: &SettingsWindow,
    shared: &Arc<Mutex<SharedUiState>>,
    monitors_model: &Rc<VecModel<MonitorRowData>>,
    cmd_tx: &mpsc::UnboundedSender<UiCommand>,
) {
    // Close (Escape)
    {
        let weak = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_close_requested(move || {
            let _ = tx.send(UiCommand::SetPreviewBrightness(None));
            if let Some(win) = weak.upgrade() {
                let _ = win.hide();
            }
        });
    }

    // Pause / Resume
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_toggle_pause(move || {
            let paused = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .status
                .state
                == ControllerState::Paused;
            let _ = tx.send(UiCommand::SetPaused(!paused));
        });
    }

    // Page selection persistence
    {
        let tx = cmd_tx.clone();
        window.on_page_selected(move |index| {
            if let Ok(idx) = usize::try_from(index)
                && let Some(page) = SettingsPage::from_index(idx)
            {
                let _ = tx.send(UiCommand::SavePage(page));
            }
        });
    }

    // General: Start with Windows / sign-in
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_start_with_windows_toggled(move |enabled| {
            let next = {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.settings.start_with_windows = enabled;
                guard.settings.clone()
            };
            let _ = tx.send(UiCommand::UpdateSettings {
                settings: Box::new(next),
                mutates_camera: false,
                mutates_autostart: true,
            });
        });
    }

    // Profiles: brightness
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_profile_brightness_changed(move |which, value| {
            let clamped = value.clamp(0, 100);
            push_settings(&shared, &tx, |s| match which {
                0 => s.day.brightness = clamped,
                1 => s.evening.brightness = clamped,
                2 => s.night.brightness = clamped,
                _ => {}
            });
        });
    }

    // Profiles: warmth
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_profile_warmth_changed(move |which, step| {
            let kelvin = warmth_step_to_kelvin(step);
            let swatch = kelvin_to_slint_color(kelvin);
            if let Some(win) = weak.upgrade() {
                match which {
                    0 => {
                        win.set_day_kelvin(kelvin);
                        win.set_day_swatch(swatch);
                    }
                    1 => {
                        win.set_evening_kelvin(kelvin);
                        win.set_evening_swatch(swatch);
                    }
                    2 => {
                        win.set_night_kelvin(kelvin);
                        win.set_night_swatch(swatch);
                    }
                    _ => {}
                }
            }
            push_settings(&shared, &tx, |s| match which {
                0 => s.day.kelvin = kelvin,
                1 => s.evening.kelvin = kelvin,
                2 => s.night.kelvin = kelvin,
                _ => {}
            });
        });
    }

    // Monitors: enabled
    {
        let model = Rc::clone(monitors_model);
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_monitor_enabled_changed(move |index, enabled| {
            let Ok(idx) = usize::try_from(index) else {
                return;
            };
            let Some(mut row) = model.row_data(idx) else {
                return;
            };
            row.enabled = enabled;
            let id = row.id.to_string();
            model.set_row_data(idx, row);
            push_settings(&shared, &tx, |s| {
                let mut m = s.for_monitor(&id);
                m.enabled = enabled;
                *s = s.with_monitor(&id, m);
            });
        });
    }

    // Monitors: brightness offset
    {
        let model = Rc::clone(monitors_model);
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_monitor_offset_changed(move |index, offset| {
            let Ok(idx) = usize::try_from(index) else {
                return;
            };
            let Some(mut row) = model.row_data(idx) else {
                return;
            };
            let clamped = offset.clamp(-50, 50);
            row.brightness_offset = clamped;
            row.offset_text = format_offset(clamped).into();
            let id = row.id.to_string();
            model.set_row_data(idx, row);
            push_settings(&shared, &tx, |s| {
                let mut m = s.for_monitor(&id);
                m.brightness_offset = clamped;
                *s = s.with_monitor(&id, m);
            });
        });
    }

    // Schedule: Use my location
    {
        let weak = window.as_weak();
        let tx = cmd_tx.clone();
        window.on_use_my_location(move || {
            if let Some(win) = weak.upgrade() {
                win.set_location_busy(true);
                win.set_location_message("Finding your location…".into());
            }
            let _ = tx.send(UiCommand::DetectLocation);
        });
    }

    // Schedule: Latitude / Longitude text edits
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_coordinates_edited(move |lat_text, lon_text| {
            if let Some(loc) = parse_coordinates(&lat_text, &lon_text) {
                if let Some(win) = weak.upgrade() {
                    win.set_location_message(SharedString::new());
                    win.set_sun_times(describe_sun_times(Some(loc)).into());
                }
                push_settings(&shared, &tx, |s| s.location = Some(loc));
            } else if (!lat_text.trim().is_empty() || !lon_text.trim().is_empty())
                && let Some(win) = weak.upgrade()
            {
                win.set_location_message(
                    "Enter latitude (−90 to 90) and longitude (−180 to 180).".into(),
                );
            }
        });
    }

    // Schedule & Room lights: HH:MM time text edits
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_time_edited(move |field, text| {
            let Some(time) = parse_time_hhmm(&text) else {
                if let Some(win) = weak.upgrade() {
                    let hint = "Enter time as HH:MM (00:00–23:59).";
                    if field <= 1 {
                        win.set_schedule_time_hint(hint.into());
                    } else {
                        win.set_room_light_time_hint(hint.into());
                    }
                }
                return;
            };
            if let Some(win) = weak.upgrade() {
                if field <= 1 {
                    win.set_schedule_time_hint(SharedString::new());
                } else {
                    win.set_room_light_time_hint(SharedString::new());
                }
            }
            push_settings(&shared, &tx, |s| match field {
                0 => s.night_start = time,
                1 => s.night_end = time,
                2 => s.room_light.on_time = time,
                3 => s.room_light.off_time = time,
                _ => {}
            });
        });
    }

    // Schedule & Room lights: ±5 minute step buttons
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_time_stepped(move |field, delta_minutes| {
            let mut next_time = None;
            push_settings(&shared, &tx, |s| {
                let target = match field {
                    0 => &mut s.night_start,
                    1 => &mut s.night_end,
                    2 => &mut s.room_light.on_time,
                    3 => &mut s.room_light.off_time,
                    _ => return,
                };
                *target = step_time_minutes(*target, delta_minutes);
                next_time = Some(*target);
            });
            if let (Some(win), Some(t)) = (weak.upgrade(), next_time) {
                let formatted: SharedString = format_time_hhmm(t).into();
                match field {
                    0 => {
                        win.set_night_start_text(formatted);
                        win.set_schedule_time_hint(SharedString::new());
                    }
                    1 => {
                        win.set_night_end_text(formatted);
                        win.set_schedule_time_hint(SharedString::new());
                    }
                    2 => {
                        win.set_lights_on_text(formatted);
                        win.set_room_light_time_hint(SharedString::new());
                    }
                    3 => {
                        win.set_lights_off_text(formatted);
                        win.set_room_light_time_hint(SharedString::new());
                    }
                    _ => {}
                }
            }
        });
    }

    // Room lights
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_room_light_enabled_toggled(move |enabled| {
            push_settings(&shared, &tx, |s| s.room_light.enabled = enabled);
        });
    }
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_light_curve_toggled(move |curve| {
            push_settings(&shared, &tx, |s| s.room_light.curve = curve);
        });
    }
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_light_colour_changed(move |index| {
            let colour = index_to_light_colour(index);
            push_settings(&shared, &tx, |s| s.room_light.colour = colour);
        });
    }
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_light_level_changed(move |index| {
            let level = index_to_light_level(index);
            push_settings(&shared, &tx, |s| s.room_light.level = level);
        });
    }

    // Camera
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_camera_enabled_toggled(move |enabled| {
            let updated = {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.camera_mutation_pending = guard.camera_mutation_pending.saturating_add(1);
                guard.settings.camera_light.enabled = enabled;
                guard.settings.clone()
            };
            let _ = tx.send(UiCommand::UpdateSettings {
                settings: Box::new(updated),
                mutates_camera: true,
                mutates_autostart: false,
            });
        });
    }
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_camera_selected(move |index| {
            let Ok(idx) = usize::try_from(index) else {
                return;
            };
            let chosen = {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(cam) = guard.cameras.get(idx).cloned() else {
                    return;
                };
                guard.camera_mutation_pending = guard.camera_mutation_pending.saturating_add(1);
                guard.settings.camera_light = guard.settings.camera_light.with_camera(&cam.id);
                (cam, guard.camera_ui(None))
            };
            if let Some(win) = weak.upgrade() {
                apply_camera_ui(&win, &chosen.1, true);
            }
            let _ = tx.send(UiCommand::ChooseCamera(chosen.0));
        });
    }
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_comfortable_brightness_changed(move |brightness| {
            let clamped = brightness.clamp(5, 100);
            {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.previewing = true;
            }
            let _ = tx.send(UiCommand::SetPreviewBrightness(Some(clamped)));
        });
    }
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_calibrate_bright(move || {
            start_calibration(CalibrationLevel::Bright, &weak, &shared, &tx);
        });
    }
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_calibrate_dim(move || {
            start_calibration(CalibrationLevel::Dim, &weak, &shared, &tx);
        });
    }
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_measure_now(move || {
            {
                let mut guard = shared
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.camera_busy = true;
            }
            if let Some(win) = weak.upgrade() {
                win.set_camera_busy(true);
                win.set_camera_status("Measuring…".into());
            }
            let _ = tx.send(UiCommand::MeasureLight);
        });
    }
    {
        let tx = cmd_tx.clone();
        window.on_cancel_calibration(move || {
            let _ = tx.send(UiCommand::CancelCalibration);
        });
    }

    // Full-screen
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_dim_other_monitors_toggled(move |dim| {
            push_settings(&shared, &tx, |s| s.fullscreen.dim_other_monitors = dim);
        });
    }
    {
        let shared = Arc::clone(shared);
        let tx = cmd_tx.clone();
        window.on_other_monitor_percent_changed(move |percent| {
            let clamped = percent.clamp(0, 100);
            push_settings(&shared, &tx, |s| {
                s.fullscreen.other_monitor_brightness_percent = clamped;
            });
        });
    }
}

fn start_calibration(
    level: CalibrationLevel,
    weak: &slint::Weak<SettingsWindow>,
    shared: &Arc<Mutex<SharedUiState>>,
    tx: &mpsc::UnboundedSender<UiCommand>,
) {
    let Some(win) = weak.upgrade() else {
        return;
    };
    let brightness = win.get_comfortable_brightness().clamp(5, 100);
    {
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.camera_busy = true;
        guard.calibrating = true;
    }
    win.set_camera_busy(true);
    win.set_calibrating(true);
    win.set_camera_status("Starting calibration…".into());
    let _ = tx.send(UiCommand::CalibrateLight { level, brightness });
}

fn push_settings(
    shared: &Arc<Mutex<SharedUiState>>,
    tx: &mpsc::UnboundedSender<UiCommand>,
    mutate: impl FnOnce(&mut ComfortSettings),
) {
    let next = {
        let mut guard = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mutate(&mut guard.settings);
        guard.settings.clone()
    };
    let _ = tx.send(UiCommand::UpdateSettings {
        settings: Box::new(next),
        mutates_camera: false,
        mutates_autostart: false,
    });
}

pub(crate) fn kelvin_to_warmth_step(kelvin: i32) -> i32 {
    let clamped = ColourTemperature::clamp(kelvin);
    ((ColourTemperature::NEUTRAL - clamped) / 100).clamp(0, WARMTH_MAX_STEPS)
}

pub(crate) fn warmth_step_to_kelvin(step: i32) -> i32 {
    ColourTemperature::clamp(ColourTemperature::NEUTRAL - (step.clamp(0, WARMTH_MAX_STEPS) * 100))
}

pub(crate) fn kelvin_to_slint_color(kelvin: i32) -> Color {
    let (r, g, b) = ColourTemperature::srgb_swatch(kelvin);
    Color::from_rgb_u8(r, g, b)
}

pub(crate) fn support_text(support: MonitorSupport) -> &'static str {
    match support {
        MonitorSupport::BrightnessAndColour => "Brightness and colour",
        MonitorSupport::BrightnessOnly => "Brightness only",
        MonitorSupport::None => "DDC/CI not answering; turn it on in the monitor's menu",
        MonitorSupport::Unknown => "Not checked yet",
    }
}

pub(crate) fn format_offset(offset: i32) -> String {
    match offset.cmp(&0) {
        std::cmp::Ordering::Greater => format!("+{offset}"),
        std::cmp::Ordering::Less => format!("{offset}"),
        std::cmp::Ordering::Equal => "0".to_owned(),
    }
}

pub(crate) fn format_time_hhmm(time: NaiveTime) -> String {
    format!("{:02}:{:02}", time.hour(), time.minute())
}

pub(crate) fn parse_time_hhmm(input: &str) -> Option<NaiveTime> {
    let trimmed = input.trim();
    NaiveTime::parse_from_str(trimmed, "%H:%M")
        .or_else(|_| NaiveTime::parse_from_str(trimmed, "%H:%M:%S"))
        .ok()
}

pub(crate) fn step_time_minutes(time: NaiveTime, delta_minutes: i32) -> NaiveTime {
    let total = i32::try_from(time.hour() * 60 + time.minute()).unwrap_or(0);
    let wrapped = (total + delta_minutes).rem_euclid(24 * 60);
    let hour = (wrapped / 60) as u32;
    let minute = (wrapped % 60) as u32;
    NaiveTime::from_hms_opt(hour, minute, 0).unwrap_or(time)
}

pub(crate) fn parse_coordinates(lat_str: &str, lon_str: &str) -> Option<GeoLocation> {
    let lat: f64 = lat_str.trim().replace(',', ".").parse().ok()?;
    let lon: f64 = lon_str.trim().replace(',', ".").parse().ok()?;
    GeoLocation::new(lat, lon).ok()
}

pub(crate) fn describe_sun_times(location: Option<GeoLocation>) -> String {
    let Some(loc) = location else {
        return String::new();
    };
    let today = Local::now().date_naive();
    let events = SolarCalculator::events(today, loc);
    match events.kind {
        DayKind::Normal => match (events.sunrise, events.sunset) {
            (Some(rise), Some(set)) => {
                let rise_local = rise.with_timezone(&Local);
                let set_local = set.with_timezone(&Local);
                format!(
                    "Sunrise {} · Sunset {}",
                    rise_local.format("%H:%M"),
                    set_local.format("%H:%M")
                )
            }
            _ => String::new(),
        },
        DayKind::PolarDay => "The sun stays up today".to_owned(),
        DayKind::PolarNight => "The sun stays down today".to_owned(),
    }
}

pub(crate) fn describe_calibration(calibration: Option<AmbientCalibration>) -> String {
    match calibration.map(|c| (c.bright, c.dim)) {
        None | Some((None, None)) => "Not calibrated yet".to_owned(),
        Some((Some(bright), None)) => {
            format!("Bright room {}% · dim room not set", bright.brightness)
        }
        Some((None, Some(dim))) => {
            format!("Bright room not set · dim room {}%", dim.brightness)
        }
        Some((Some(bright), Some(dim))) => {
            format!(
                "Bright room {}% · dim room {}%",
                bright.brightness, dim.brightness
            )
        }
    }
}

pub(crate) fn describe_camera(
    camera: &monitorcomfort_core::settings::CameraLightSettings,
    latest: Option<&AmbientReading>,
    last_error: Option<&str>,
) -> String {
    if !camera
        .calibration
        .is_some_and(AmbientCalibration::has_any_point)
    {
        return String::new();
    }
    if let Some(err) = last_error {
        return err.to_owned();
    }
    let Some(reading) = latest else {
        return if camera.enabled {
            "First reading within a minute".to_owned()
        } else {
            String::new()
        };
    };
    let at = reading.at.with_timezone(&Local);
    if let Some(kelvin) = reading.kelvin {
        format!("Last reading {} · {kelvin}K light", at.format("%H:%M"))
    } else {
        format!("Last reading {}", at.format("%H:%M"))
    }
}

pub(crate) fn camera_selection_state(
    cameras: &[CameraDevice],
    chosen_id: Option<&str>,
) -> (i32, bool) {
    let selected_idx = chosen_id
        .and_then(|id| {
            let candidates = CameraChoice::candidates(cameras, Some(id));
            let first = candidates.first()?;
            cameras
                .iter()
                .position(|c| c.id.eq_ignore_ascii_case(&first.id))
                .map(|i| i as i32)
        })
        .unwrap_or(-1);
    let has_choice =
        cameras.len() > 1 || (cameras.len() == 1 && chosen_id.is_some() && selected_idx < 0);
    (selected_idx, has_choice)
}

const fn light_colour_to_index(colour: LightColour) -> i32 {
    match colour {
        LightColour::Warm => 0,
        LightColour::Neutral => 1,
        LightColour::Daylight => 2,
    }
}

const fn index_to_light_colour(index: i32) -> LightColour {
    match index {
        0 => LightColour::Warm,
        2 => LightColour::Daylight,
        _ => LightColour::Neutral,
    }
}

const fn light_level_to_index(level: LightLevel) -> i32 {
    match level {
        LightLevel::Dim => 0,
        LightLevel::Normal => 1,
        LightLevel::Bright => 2,
    }
}

const fn index_to_light_level(index: i32) -> LightLevel {
    match index {
        0 => LightLevel::Dim,
        2 => LightLevel::Bright,
        _ => LightLevel::Normal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monitorcomfort_core::ambient::CalibrationPoint;
    use monitorcomfort_core::settings::CameraLightSettings;

    #[test]
    fn warmth_steps_reverse_kelvin_round_trip() {
        assert_eq!(kelvin_to_warmth_step(6500), 0);
        assert_eq!(kelvin_to_warmth_step(2000), 45);
        assert_eq!(warmth_step_to_kelvin(0), 6500);
        assert_eq!(warmth_step_to_kelvin(20), 4500);
        assert_eq!(warmth_step_to_kelvin(45), 2000);
    }

    #[test]
    fn time_parsing_and_wrapping_step_work_across_midnight() {
        let t = parse_time_hhmm("23:55").expect("valid time");
        assert_eq!(format_time_hhmm(step_time_minutes(t, 10)), "00:05");
        assert_eq!(format_time_hhmm(step_time_minutes(t, -60)), "22:55");
        assert!(parse_time_hhmm("25:00").is_none());
        assert!(parse_time_hhmm("not a time").is_none());
    }

    #[test]
    fn coordinates_parsing_handles_commas_and_rejects_out_of_range() {
        let loc = parse_coordinates("59,33", "18,07").expect("valid coords");
        assert!((loc.latitude() - 59.33).abs() < 1e-6);
        assert!((loc.longitude() - 18.07).abs() < 1e-6);
        assert!(parse_coordinates("91.0", "0.0").is_none());
        assert!(parse_coordinates("0.0", "181.0").is_none());
    }

    #[test]
    fn calibration_and_camera_descriptions_match_expected_copy() {
        assert_eq!(describe_calibration(None), "Not calibrated yet");
        let bright = CalibrationPoint::new(5.0, 75);
        let dim = CalibrationPoint::new(1.0, 20);
        assert_eq!(
            describe_calibration(Some(AmbientCalibration::new(Some(bright), None))),
            "Bright room 75% · dim room not set"
        );
        assert_eq!(
            describe_calibration(Some(AmbientCalibration::new(Some(bright), Some(dim)))),
            "Bright room 75% · dim room 20%"
        );

        let settings = CameraLightSettings {
            enabled: true,
            calibration: Some(AmbientCalibration::new(Some(bright), Some(dim))),
            ..CameraLightSettings::default()
        };
        assert_eq!(
            describe_camera(&settings, None, None),
            "First reading within a minute"
        );
        assert_eq!(
            describe_camera(&settings, None, Some("Camera busy")),
            "Camera busy"
        );
        let reading = AmbientReading::new(Utc::now(), 4.2, Some(4200));
        assert!(describe_camera(&settings, Some(&reading), None).contains("4200K light"));
    }

    #[test]
    fn camera_choice_hides_single_matching_camera_and_shows_mismatch_or_multiple() {
        let cams = vec![CameraDevice::new("usb#1", "Built-in")];
        assert_eq!(camera_selection_state(&cams, Some("usb#1")), (0, false));
        assert_eq!(camera_selection_state(&cams, Some("usb#2")), (-1, true));

        let two = vec![
            CameraDevice::new("usb#1", "Built-in"),
            CameraDevice::new("usb#2", "Logitech"),
        ];
        assert_eq!(camera_selection_state(&two, Some("usb#2")), (1, true));
    }

    #[test]
    fn format_offset_and_swatch_produce_expected_output() {
        assert_eq!(format_offset(0), "0");
        assert_eq!(format_offset(12), "+12");
        assert_eq!(format_offset(-8), "-8");
        let neutral = kelvin_to_slint_color(6500);
        assert_eq!(
            (neutral.red(), neutral.green(), neutral.blue()),
            (255, 255, 255)
        );
        let warm = kelvin_to_slint_color(2000);
        assert!(warm.red() > warm.blue());
    }
}
