use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use monitorcomfort_core::ambient::{
    AmbientCalibration, AmbientReading, AmbientSmoothing, CalibrationLevel, CalibrationPoint,
    CameraDevice, CameraResponse,
};
use monitorcomfort_core::clock::Clock;
use monitorcomfort_core::settings::same_optional_id;
use tokio::sync::{mpsc, watch};
use tracing::{error, info};

use crate::platform::{CameraMeterBackend, CameraProbe, CameraSample, IdleBackend, MeterResult};
use crate::settings_service::SettingsService;

const POLL_TICK: Duration = Duration::from_mins(1);
// Skip readings when nobody is at the desk so the webcam LED does not blink in an empty room.
const IDLE_LIMIT: Duration = Duration::from_mins(15);

struct AmbientState {
    latest: Option<AmbientReading>,
    last_error: Option<String>,
    last_attempt: Option<DateTime<Utc>>,
}

/// Takes webcam light readings on the configured interval while enabled and calibrated,
/// and handles camera selection and calibration. Readings live in memory only.
pub struct AmbientLightService {
    settings: Arc<SettingsService>,
    meter: Arc<dyn CameraMeterBackend>,
    idle: Arc<dyn IdleBackend>,
    clock: Arc<dyn Clock>,
    is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    state: Mutex<AmbientState>,
    changed_tx: watch::Sender<u64>,
}

impl AmbientLightService {
    pub fn new(
        settings: Arc<SettingsService>,
        meter: Arc<dyn CameraMeterBackend>,
        idle: Arc<dyn IdleBackend>,
        clock: Arc<dyn Clock>,
        is_paused: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Arc<Self> {
        let (changed_tx, _) = watch::channel(0_u64);
        Arc::new(Self {
            settings,
            meter,
            idle,
            clock,
            is_paused,
            state: Mutex::new(AmbientState {
                latest: None,
                last_error: None,
                last_attempt: None,
            }),
            changed_tx,
        })
    }

    pub fn latest(&self) -> Option<AmbientReading> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest
            .clone()
    }

    pub fn last_error(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_error
            .clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed_tx.subscribe()
    }

    pub async fn list_cameras(&self) -> Vec<CameraDevice> {
        let meter = Arc::clone(&self.meter);
        tokio::task::spawn_blocking(move || meter.list_cameras())
            .await
            .unwrap_or_default()
    }

    /// Selects `camera` for future readings; switching cameras clears existing calibration.
    pub fn choose_camera(&self, camera: &CameraDevice) {
        let before = self.settings.current().camera_light;
        let after = before.with_camera(&camera.id);
        if after == before {
            return;
        }

        let camera_id = camera.id.clone();
        self.settings.update(|s| {
            let mut next = s.clone();
            next.camera_light = s.camera_light.with_camera(&camera_id);
            next
        });
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.latest = None;
            guard.last_error = None;
        }
        info!(camera_name = %camera.name, camera_id = %camera.id, "Light meter camera changed; calibration cleared");
        self.notify_changed();
    }

    /// Takes an immediate reading and acts on it without steady-state smoothing.
    pub async fn measure_now(&self, cancel: Arc<AtomicBool>) -> Option<AmbientReading> {
        self.measure_internal(false, cancel).await
    }

    pub async fn probe(
        &self,
        frames_per_step: usize,
        cancel: Arc<AtomicBool>,
    ) -> MeterResult<CameraProbe> {
        let camera_id = self.settings.current().camera_light.camera_id;
        let meter = Arc::clone(&self.meter);
        tokio::task::spawn_blocking(move || {
            meter.probe(camera_id.as_deref(), frames_per_step, &cancel)
        })
        .await
        .unwrap_or_else(|_| MeterResult::err("Camera probe task failed."))
    }

    /// Fits the camera response on first calibration, then records the current room light
    /// for `level` paired with `comfortable_brightness`.
    pub async fn calibrate(
        &self,
        level: CalibrationLevel,
        comfortable_brightness: i32,
        progress: Option<mpsc::UnboundedSender<String>>,
        cancel: Arc<AtomicBool>,
    ) -> Result<(), String> {
        let current_camera = self.settings.current().camera_light;
        let start_camera_id = current_camera.camera_id.clone();
        let (response, camera_id, existing) = self
            .ensure_camera_response(
                current_camera.response,
                start_camera_id.clone(),
                current_camera.calibration,
                progress.as_ref(),
                &cancel,
            )
            .await?;

        send_progress(progress.as_ref(), "Measuring the room light…");
        let meter = Arc::clone(&self.meter);
        let measure_cam = camera_id.clone();
        let measure_cancel = Arc::clone(&cancel);
        let measured = tokio::task::spawn_blocking(move || {
            meter.measure(measure_cam.as_deref(), &measure_cancel)
        })
        .await
        .map_err(|_| "Camera reading task failed.".to_owned())?;

        if cancel.load(Ordering::Relaxed) {
            return Err("Calibration cancelled.".to_owned());
        }

        let Some(sample) = measured.value else {
            return Err(measured
                .error
                .unwrap_or_else(|| "Could not read room light.".to_owned()));
        };

        let Some(light_stops) =
            response.light_stops(sample.mean_linear_y, sample.exposure_log2, sample.gain)
        else {
            return Err("Too dark to measure.".to_owned());
        };

        let calibration = existing
            .with(
                level,
                CalibrationPoint::new(light_stops, comfortable_brightness),
            )
            .map_err(|err| {
                info!(
                    ?level,
                    stops = light_stops,
                    brightness = comfortable_brightness,
                    reason = err,
                    "Rejected calibration point"
                );
                err.to_owned()
            })?;

        let now_camera_id = self.settings.current().camera_light.camera_id;
        if !same_optional_id(now_camera_id.as_deref(), start_camera_id.as_deref()) {
            info!(
                ?level,
                "Discarded calibration because camera changed while running"
            );
            return Err("The camera changed. Calibrate again.".to_owned());
        }

        let final_camera_id = measured.camera.as_ref().map(|c| c.id.clone()).or(camera_id);
        let final_camera_name = measured
            .camera
            .as_ref()
            .map_or("camera", |c| c.name.as_str());

        let _ = self.record(&sample, &response, false);
        self.settings.update(|s| {
            let mut next = s.clone();
            next.camera_light.enabled = true;
            next.camera_light.camera_id.clone_from(&final_camera_id);
            next.camera_light.response = Some(response.clone());
            next.camera_light.calibration = Some(calibration);
            next
        });
        info!(
            ?level,
            camera = final_camera_name,
            ?calibration,
            "Calibrated light meter"
        );
        self.notify_changed();
        Ok(())
    }

    async fn ensure_camera_response(
        &self,
        existing_response: Option<CameraResponse>,
        mut camera_id: Option<String>,
        existing_calibration: Option<AmbientCalibration>,
        progress: Option<&mpsc::UnboundedSender<String>>,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(CameraResponse, Option<String>, AmbientCalibration), String> {
        if let Some(response) = existing_response {
            return Ok((
                response,
                camera_id,
                existing_calibration.unwrap_or_else(AmbientCalibration::empty),
            ));
        }

        send_progress(progress, "Measuring the camera…");
        let meter = Arc::clone(&self.meter);
        let sweep_cam = camera_id.clone();
        let sweep_cancel = Arc::clone(cancel);
        let sweep =
            tokio::task::spawn_blocking(move || meter.sweep(sweep_cam.as_deref(), &sweep_cancel))
                .await
                .map_err(|_| "Camera sweep task failed.".to_owned())?;

        if cancel.load(Ordering::Relaxed) {
            return Err("Calibration cancelled.".to_owned());
        }

        let Some(sweeps) = sweep.value else {
            return Err(sweep
                .error
                .unwrap_or_else(|| "Could not measure the camera.".to_owned()));
        };

        if let Some(cam) = &sweep.camera {
            camera_id = Some(cam.id.clone());
        }

        let fitted = CameraResponse::fit(&sweeps.exposure, &sweeps.gain);
        info!(?fitted, "Fitted camera response from sweep");
        let response =
            fitted.ok_or_else(|| "Couldn't measure the camera. Try with more light.".to_owned())?;
        Ok((response, camera_id, AmbientCalibration::empty()))
    }

    /// Runs one scheduled check; exposed for deterministic unit testing with a fake clock.
    pub async fn run_tick(&self, cancel: &Arc<AtomicBool>) {
        let camera = self.settings.current().camera_light;
        if !camera.is_ready() || (self.is_paused)() || self.user_is_idle() {
            return;
        }

        let now = self.clock.now_utc();
        let last_attempt = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_attempt;
        let interval = chrono::Duration::minutes(i64::from(camera.interval_minutes));
        let due = last_attempt.is_none_or(|prev| now - prev >= interval);
        if due {
            let _ = self.measure_internal(true, Arc::clone(cancel)).await;
        }
    }

    /// Spawns the periodic background polling loop until `shutdown` signals `true`.
    pub fn spawn_loop(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let cancel = Arc::new(AtomicBool::new(false));
            let mut interval = tokio::time::interval(POLL_TICK);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        service.run_tick(&cancel).await;
                    }
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            cancel.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
        })
    }

    async fn measure_internal(
        &self,
        steady: bool,
        cancel: Arc<AtomicBool>,
    ) -> Option<AmbientReading> {
        let now = self.clock.now_utc();
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_attempt = Some(now);

        let camera = self.settings.current().camera_light;
        let Some(response) = camera.response else {
            self.set_error("Calibrate the camera first.");
            return None;
        };

        let meter = Arc::clone(&self.meter);
        let stored_id = camera.camera_id.clone();
        let req_id = stored_id.clone();
        let result =
            match tokio::task::spawn_blocking(move || meter.measure(req_id.as_deref(), &cancel))
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    error!(error = %err, "Light reading worker panicked");
                    self.set_error("Light reading failed.");
                    return None;
                }
            };

        let Some(sample) = result.value else {
            self.set_error(
                result
                    .error
                    .as_deref()
                    .unwrap_or("Camera reading unavailable."),
            );
            return None;
        };

        self.remember_camera(stored_id.as_deref(), result.camera.as_ref());
        self.record(&sample, &response, steady)
    }

    fn remember_camera(&self, stored_id: Option<&str>, used: Option<&CameraDevice>) {
        let Some(used) = used else {
            return;
        };
        if same_optional_id(stored_id, Some(&used.id)) {
            return;
        }

        let stored_owned = stored_id.map(str::to_owned);
        let used_id = used.id.clone();
        self.settings.update(|s| {
            let mut next = s.clone();
            next.camera_light = s
                .camera_light
                .after_reading_with(stored_owned.as_deref(), &used_id);
            next
        });
        info!(camera_name = %used.name, camera_id = %used.id, "Remembered light meter camera");
        self.notify_changed();
    }

    fn record(
        &self,
        sample: &CameraSample,
        response: &CameraResponse,
        steady: bool,
    ) -> Option<AmbientReading> {
        let stops = response.light_stops(sample.mean_linear_y, sample.exposure_log2, sample.gain);
        info!(
            exposure_log2 = sample.exposure_log2,
            gain = sample.gain,
            white_balance_kelvin = ?sample.white_balance_kelvin,
            mean_linear_y = sample.mean_linear_y,
            stops = ?stops,
            "Light reading taken"
        );
        let Some(stops_value) = stops else {
            self.set_error("Too dark to measure.");
            return None;
        };

        let reading = AmbientReading::new(
            self.clock.now_utc(),
            stops_value,
            sample.white_balance_kelvin,
        );
        let acted = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.last_error = None;
            let next = if steady {
                AmbientSmoothing::next(guard.latest.as_ref(), &reading)
            } else {
                reading.clone()
            };
            guard.latest = Some(next.clone());
            next
        };

        if (acted.light_stops - reading.light_stops).abs() > f64::EPSILON {
            info!(
                acted_stops = acted.light_stops,
                "Acting on smoothed light level to keep screens steady"
            );
        }
        self.notify_changed();
        Some(reading)
    }

    fn user_is_idle(&self) -> bool {
        self.idle
            .idle_duration()
            .is_some_and(|idle| idle >= IDLE_LIMIT)
    }

    fn set_error(&self, message: &str) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .last_error = Some(message.to_owned());
    }

    fn notify_changed(&self) {
        let next = self.changed_tx.borrow().wrapping_add(1);
        self.changed_tx.send_replace(next);
    }
}

fn send_progress(tx: Option<&mpsc::UnboundedSender<String>>, message: &str) {
    if let Some(sender) = tx {
        let _ = sender.send(message.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monitorcomfort_core::clock::FakeClock;
    use monitorcomfort_core::settings::SettingsFiles;
    use std::sync::atomic::AtomicUsize;

    use crate::platform::CameraSweeps;

    struct FakeMeter {
        camera: CameraDevice,
        measure_calls: AtomicUsize,
        next_sample: Mutex<CameraSample>,
    }

    impl FakeMeter {
        fn new(sample: CameraSample) -> Self {
            Self {
                camera: CameraDevice::new("cam-1", "Test Webcam"),
                measure_calls: AtomicUsize::new(0),
                next_sample: Mutex::new(sample),
            }
        }
    }

    impl CameraMeterBackend for FakeMeter {
        fn list_cameras(&self) -> Vec<CameraDevice> {
            vec![self.camera.clone()]
        }

        fn measure(
            &self,
            _camera_id: Option<&str>,
            _cancel: &AtomicBool,
        ) -> MeterResult<CameraSample> {
            self.measure_calls.fetch_add(1, Ordering::Relaxed);
            MeterResult::ok(
                self.next_sample.lock().expect("lock").clone(),
                Some(self.camera.clone()),
            )
        }

        fn sweep(
            &self,
            _camera_id: Option<&str>,
            _cancel: &AtomicBool,
        ) -> MeterResult<CameraSweeps> {
            MeterResult::ok(
                CameraSweeps {
                    exposure: vec![(-7, 0.0625), (-6, 0.125), (-5, 0.25), (-4, 0.5)],
                    gain: vec![(0, 0.125), (32, 0.25), (64, 0.5)],
                },
                Some(self.camera.clone()),
            )
        }

        fn probe(
            &self,
            _camera_id: Option<&str>,
            _frames_per_step: usize,
            _cancel: &AtomicBool,
        ) -> MeterResult<CameraProbe> {
            MeterResult::err("not used")
        }
    }

    struct FakeIdle(Mutex<Option<Duration>>);

    impl IdleBackend for FakeIdle {
        fn idle_duration(&self) -> Option<Duration> {
            *self.0.lock().expect("idle lock")
        }
    }

    #[tokio::test]
    async fn calibrate_fits_response_and_enables_camera_light() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap(),
        ));
        let meter = Arc::new(FakeMeter::new(CameraSample {
            exposure_log2: -5,
            gain: 0,
            white_balance_kelvin: Some(4500),
            mean_linear_y: 0.25,
        }));
        let idle = Arc::new(FakeIdle(Mutex::new(Some(Duration::from_secs(5)))));
        let svc = AmbientLightService::new(
            Arc::clone(&settings),
            meter,
            idle,
            clock,
            Arc::new(|| false),
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        svc.calibrate(
            CalibrationLevel::Bright,
            75,
            Some(tx),
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("calibration should succeed");

        assert!(rx.try_recv().is_ok());
        let cam = settings.current().camera_light;
        assert!(cam.enabled);
        assert!(cam.is_ready());
        assert_eq!(cam.camera_id.as_deref(), Some("cam-1"));
        assert!(svc.latest().is_some());
    }

    #[tokio::test]
    async fn run_tick_skips_when_idle_or_paused_and_smooths_steady_reads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap(),
        ));
        let meter = Arc::new(FakeMeter::new(CameraSample {
            exposure_log2: -5,
            gain: 0,
            white_balance_kelvin: Some(5000),
            mean_linear_y: 0.25,
        }));
        let idle = Arc::new(FakeIdle(Mutex::new(Some(Duration::from_mins(20)))));
        let paused = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::clone(&paused);
        let svc = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::clone(&meter) as Arc<dyn CameraMeterBackend>,
            Arc::clone(&idle) as Arc<dyn IdleBackend>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(move || paused_flag.load(Ordering::Relaxed)),
        );

        svc.calibrate(
            CalibrationLevel::Bright,
            75,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("calibrate");
        let calls_after_cal = meter.measure_calls.load(Ordering::Relaxed);

        // User idle >= 15 min -> skip.
        clock.advance(Duration::from_mins(15));
        let cancel = Arc::new(AtomicBool::new(false));
        svc.run_tick(&cancel).await;
        assert_eq!(meter.measure_calls.load(Ordering::Relaxed), calls_after_cal);

        // Active user but paused -> skip.
        *idle.0.lock().expect("lock") = Some(Duration::from_secs(10));
        paused.store(true, Ordering::Relaxed);
        svc.run_tick(&cancel).await;
        assert_eq!(meter.measure_calls.load(Ordering::Relaxed), calls_after_cal);

        // Active user and unpaused -> measures.
        paused.store(false, Ordering::Relaxed);
        svc.run_tick(&cancel).await;
        assert_eq!(
            meter.measure_calls.load(Ordering::Relaxed),
            calls_after_cal + 1
        );
    }

    #[tokio::test]
    async fn rejected_calibration_does_not_overwrite_latest_reading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap(),
        ));
        let meter = Arc::new(FakeMeter::new(CameraSample {
            exposure_log2: -5,
            gain: 0,
            white_balance_kelvin: Some(5000),
            mean_linear_y: 0.25,
        }));
        let idle = Arc::new(FakeIdle(Mutex::new(Some(Duration::from_secs(10)))));
        let svc = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::clone(&meter) as Arc<dyn CameraMeterBackend>,
            Arc::clone(&idle) as Arc<dyn IdleBackend>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );

        // First calibrate Bright point successfully.
        svc.calibrate(
            CalibrationLevel::Bright,
            75,
            None,
            Arc::new(AtomicBool::new(false)),
        )
        .await
        .expect("bright calibration");
        let recorded_after_bright = svc.latest().expect("latest reading");

        // Now try to calibrate Dim at the exact same room brightness -> must be rejected
        // AND must not update `latest` timestamp/value.
        clock.advance(Duration::from_mins(5));
        let err = svc
            .calibrate(
                CalibrationLevel::Dim,
                25,
                None,
                Arc::new(AtomicBool::new(false)),
            )
            .await
            .expect_err("same-light dim point should be rejected");
        assert_ne!(err, "");
        assert_eq!(svc.latest(), Some(recorded_after_bright));
    }
}
