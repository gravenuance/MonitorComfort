use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use monitorcomfort_core::clock::Clock;
use monitorcomfort_core::colour::{ColourTemperature, RgbGains};
use monitorcomfort_core::context::SettledValue;
use monitorcomfort_core::monitors::{
    MonitorIdentity, MonitorLevels, MonitorSupport, MonitorSupportCache, ReplanSchedule, VcpCode,
    WritePolicy,
};
use monitorcomfort_core::planning::{AmbientSource, ComfortPlan, ComfortPlanner, Phase};
use monitorcomfort_core::settings::{
    JsonFileError, MonitorSettings, MonitorSnapshot, OriginalMonitorValues, VersionedJsonFile,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use crate::ambient_service::AmbientLightService;
use crate::platform::{
    DisplayEvent, FullscreenBackend, FullscreenDetection, MonitorBackend, MonitorHandle,
    MonitorName,
};
use crate::settings_service::SettingsService;

const CONTROLLER_TICK: Duration = Duration::from_secs(1);
const FULLSCREEN_SETTLE: Duration = Duration::from_secs(3);
const TOPOLOGY_BACKSTOP: Duration = Duration::from_secs(15);
const NO_PREVIEW: i32 = -1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ControllerState {
    Starting,
    Active,
    Paused,
    NeedsLocation,
    NoMonitors,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DetectedMonitor {
    pub id: String,
    pub name: String,
    pub support: MonitorSupport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComfortStatus {
    pub state: ControllerState,
    pub plan: Option<ComfortPlan>,
    pub monitors: Vec<DetectedMonitor>,
    pub paused_until: Option<DateTime<Utc>>,
    pub fullscreen_notice: Option<String>,
    pub ddc_notice: Option<String>,
}

impl ComfortStatus {
    pub const fn initial() -> Self {
        Self {
            state: ControllerState::Starting,
            plan: None,
            monitors: Vec::new(),
            paused_until: None,
            fullscreen_notice: None,
            ddc_notice: None,
        }
    }
}

/// Formats a concise user-facing summary line shared by the tray tooltip and settings status bar.
pub fn describe_status(status: &ComfortStatus) -> String {
    match status.state {
        ControllerState::Starting => "Starting…".to_owned(),
        ControllerState::Paused => match status.paused_until {
            Some(until) if until == DateTime::<Utc>::MAX_UTC => "Paused".to_owned(),
            Some(until) => {
                let local = until.with_timezone(&Local);
                format!("Paused until {}", local.format("%H:%M"))
            }
            None => "Paused".to_owned(),
        },
        ControllerState::NeedsLocation => "Set your location to start".to_owned(),
        ControllerState::NoMonitors => "No adjustable monitors found".to_owned(),
        ControllerState::Active => match &status.plan {
            Some(plan) => {
                let phase = match plan.phase {
                    Phase::Day => "Day",
                    Phase::Evening => "Evening",
                    Phase::Night => "Night",
                };
                let source = match plan.source {
                    AmbientSource::Schedule => "",
                    AmbientSource::RoomModel => " · room lit",
                    AmbientSource::Camera => " · measured",
                };
                format!("{phase} · {}% · {}K{source}", plan.brightness, plan.kelvin)
            }
            None => "Active".to_owned(),
        },
    }
}

struct LoopState {
    originals: OriginalMonitorValues,
    last_written: HashMap<String, MonitorLevels>,
    cache: MonitorSupportCache,
    schedule: ReplanSchedule,
    fullscreen: SettledValue<Option<String>>,
    topology: Option<String>,
    next_topology_check: Option<DateTime<Utc>>,
    next_plan: Option<DateTime<Utc>>,
}

/// The sole component that talks to physical monitors.
///
/// Watches full-screen state every second, responds to display hotplug and power events,
/// re-plans on a settling schedule after display changes, and persists original monitor
/// values before writing any change.
pub struct ComfortController {
    settings: Arc<SettingsService>,
    monitors: Arc<dyn MonitorBackend>,
    fullscreen_backend: Arc<dyn FullscreenBackend>,
    originals_file: VersionedJsonFile<OriginalMonitorValues>,
    ambient: Arc<AmbientLightService>,
    clock: Arc<dyn Clock>,
    loop_state: tokio::sync::Mutex<LoopState>,
    paused_until: Mutex<Option<DateTime<Utc>>>,
    topology_dirty: AtomicBool,
    display_woke: AtomicBool,
    console_display_on: AtomicBool,
    apply_requested: AtomicBool,
    restore_requested: AtomicBool,
    preview_brightness: AtomicI32,
    status_tx: watch::Sender<ComfortStatus>,
}

impl ComfortController {
    pub fn new(
        settings: Arc<SettingsService>,
        monitors: Arc<dyn MonitorBackend>,
        fullscreen_backend: Arc<dyn FullscreenBackend>,
        originals_file: VersionedJsonFile<OriginalMonitorValues>,
        ambient: Arc<AmbientLightService>,
        clock: Arc<dyn Clock>,
    ) -> Arc<Self> {
        let loaded = originals_file.load();
        if let Some(problem) = &loaded.problem {
            warn!(problem = %problem, "Original monitor values loaded with warning");
        }

        let mut initial = ComfortStatus::initial();
        initial.fullscreen_notice = fullscreen_backend.availability_notice();
        let (status_tx, _) = watch::channel(initial);

        let fullscreen = SettledValue::new(None, FULLSCREEN_SETTLE, Arc::clone(&clock));
        Arc::new(Self {
            settings,
            monitors,
            fullscreen_backend,
            originals_file,
            ambient,
            clock,
            loop_state: tokio::sync::Mutex::new(LoopState {
                originals: loaded.value,
                last_written: HashMap::new(),
                cache: MonitorSupportCache::new(),
                schedule: ReplanSchedule::new(),
                fullscreen,
                topology: None,
                next_topology_check: None,
                next_plan: None,
            }),
            paused_until: Mutex::new(None),
            topology_dirty: AtomicBool::new(false),
            display_woke: AtomicBool::new(false),
            console_display_on: AtomicBool::new(true),
            apply_requested: AtomicBool::new(false),
            restore_requested: AtomicBool::new(false),
            preview_brightness: AtomicI32::new(NO_PREVIEW),
            status_tx,
        })
    }

    pub fn status(&self) -> ComfortStatus {
        self.status_tx.borrow().clone()
    }

    pub fn subscribe_status(&self) -> watch::Receiver<ComfortStatus> {
        self.status_tx.subscribe()
    }

    pub fn is_paused(&self) -> bool {
        self.get_paused_until()
            .is_some_and(|until| self.clock.now_utc() < until)
    }

    pub fn pause_until(&self, until: DateTime<Utc>) {
        self.set_paused_until(Some(until));
        info!(%until, "Paused adjustments");
        self.request_apply();
    }

    pub fn resume(&self) {
        self.set_paused_until(None);
        info!("Resumed adjustments");
        self.request_apply();
    }

    /// Requests restoring every monitor's saved original settings and then pausing indefinitely.
    pub fn restore_originals(&self) {
        self.set_paused_until(Some(DateTime::<Utc>::MAX_UTC));
        self.restore_requested.store(true, Ordering::Release);
    }

    pub fn request_apply(&self) {
        self.apply_requested.store(true, Ordering::Release);
    }

    pub fn set_preview_brightness(&self, brightness: Option<i32>) {
        let value = brightness.map_or(NO_PREVIEW, |b| b.clamp(0, 100));
        self.preview_brightness.store(value, Ordering::Release);
        self.request_apply();
    }

    #[cfg(test)]
    pub fn preview_brightness(&self) -> Option<i32> {
        let raw = self.preview_brightness.load(Ordering::Acquire);
        (raw != NO_PREVIEW).then_some(raw)
    }

    pub fn handle_display_event(&self, event: DisplayEvent) {
        match event {
            DisplayEvent::TopologyMayHaveChanged => {
                self.topology_dirty.store(true, Ordering::Release);
            }
            DisplayEvent::ConsoleDisplayChanged { on } => {
                info!(
                    state = if on { "on" } else { "off" },
                    "Console display state changed"
                );
                self.console_display_on.store(on, Ordering::Release);
                if on {
                    self.display_woke.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Runs one tick of the controller loop (also called directly by deterministic tests).
    pub async fn step_once(&self) {
        if self.restore_requested.swap(false, Ordering::AcqRel) {
            self.restore_now().await;
        }
        if self.console_display_on.load(Ordering::Acquire) {
            self.cycle_once().await;
        }
    }

    /// Writes each monitor's saved original settings back; used both by the loop and `--restore`.
    pub async fn restore_now(&self) {
        let mut state = self.loop_state.lock().await;
        let monitors = self.monitors.enumerate();
        let delay = self.monitors.write_delay();

        for monitor in &monitors {
            let Some(snapshot) = state.originals.find(monitor.id()).cloned() else {
                continue;
            };

            // Gains first: they apply to the user preset, which restoring ColourPreset may leave.
            let writes = [
                (VcpCode::RedGain, snapshot.red_gain),
                (VcpCode::GreenGain, snapshot.green_gain),
                (VcpCode::BlueGain, snapshot.blue_gain),
                (VcpCode::ColourPreset, snapshot.colour_preset),
                (VcpCode::Brightness, snapshot.brightness),
            ];
            for (code, value) in writes {
                if let Some(val) = value {
                    if let Err(err) = monitor.write_vcp(code, val) {
                        warn!(
                            monitor_id = monitor.id(),
                            ?code,
                            error = %err,
                            "Restoring monitor VCP value failed"
                        );
                    } else if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                }
            }
            info!(
                monitor_id = monitor.id(),
                "Restored original monitor settings"
            );
        }

        state.cache.forget_user_presets();
        state.last_written.clear();
        drop(state);
        self.request_apply();
    }

    /// Spawns the 1-second controller loop listening for settings, ambient, and display events.
    pub fn spawn_loop(
        self: &Arc<Self>,
        mut display_events: mpsc::UnboundedReceiver<DisplayEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let controller = Arc::clone(self);
        let mut settings_rx = self.settings.subscribe();
        let mut ambient_rx = self.ambient.subscribe();

        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(CONTROLLER_TICK);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        controller.step_once().await;
                    }
                    event = display_events.recv() => {
                        if let Some(ev) = event {
                            controller.handle_display_event(ev);
                        }
                    }
                    Ok(()) = settings_rx.changed() => {
                        controller.request_apply();
                    }
                    Ok(()) = ambient_rx.changed() => {
                        controller.request_apply();
                    }
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                }
            }
        })
    }

    async fn cycle_once(&self) {
        let mut state = self.loop_state.lock().await;
        let now = self.clock.now_utc();
        let displays_changed = self.check_displays_changed(&mut state, now);

        let detection = self.fullscreen_backend.detect();
        let (fs_device, fs_window, fs_notice) = match detection {
            FullscreenDetection::Active(win) => (Some(win.device_name.clone()), Some(win), None),
            FullscreenDetection::None => {
                (None, None, self.fullscreen_backend.availability_notice())
            }
            FullscreenDetection::Unavailable(reason) => (None, None, Some(reason)),
        };

        let fullscreen_changed = state.fullscreen.observe(fs_device);
        let requested = self.apply_requested.swap(false, Ordering::AcqRel);
        let scheduled = displays_changed || state.next_plan.is_none_or(|next| now >= next);
        if !scheduled && !fullscreen_changed && !requested {
            return;
        }

        if fullscreen_changed {
            if let Some(win) = &fs_window {
                info!(
                    device = %win.device_name,
                    window_class = %win.window_class,
                    process = %win.process_name,
                    ?win.bounds,
                    "Full-screen detected"
                );
            } else {
                info!("Full-screen ended");
            }
        }

        let settling = state.schedule.is_settling();
        self.apply_once(&mut state, now, scheduled, settling, fs_notice)
            .await;

        if scheduled {
            let delay = state.schedule.next_delay();
            let chrono_delay =
                chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::minutes(1));
            state.next_plan = Some(now + chrono_delay);
        }
    }

    fn check_displays_changed(&self, state: &mut LoopState, now: DateTime<Utc>) -> bool {
        let woke = self.display_woke.swap(false, Ordering::AcqRel);
        let dirty = self.topology_dirty.swap(false, Ordering::AcqRel);
        if !woke && !dirty && state.next_topology_check.is_some_and(|next| now < next) {
            return false;
        }

        let backstop =
            chrono::Duration::from_std(TOPOLOGY_BACKSTOP).unwrap_or(chrono::Duration::seconds(15));
        state.next_topology_check = Some(now + backstop);

        let topology = self.monitors.topology();
        let layout_changed = state.topology.as_deref() != Some(topology.as_str());
        if !layout_changed && !woke {
            return false;
        }

        if state.topology.is_some() {
            info!(
                change = if layout_changed { "changed" } else { "woke" },
                %topology,
                "Display topology updated"
            );
        }

        state.topology = Some(topology);
        state.last_written.clear();
        state.cache.topology_changed();
        self.monitors.forget_names();
        state.schedule.displays_changed();
        true
    }

    async fn apply_once(
        &self,
        state: &mut LoopState,
        now: DateTime<Utc>,
        scheduled: bool,
        settling: bool,
        fullscreen_notice: Option<String>,
    ) {
        let settings = self.settings.current();

        if let Some(until) = self.check_or_clear_expired_pause(now) {
            self.publish(ComfortStatus {
                state: ControllerState::Paused,
                plan: None,
                monitors: known_support(&self.monitors.names(), &state.cache),
                paused_until: Some(until),
                fullscreen_notice,
                ddc_notice: self.monitors.access_hint(),
            });
            return;
        }

        let Some(location) = settings.location else {
            self.publish(ComfortStatus {
                state: ControllerState::NeedsLocation,
                plan: None,
                monitors: known_support(&self.monitors.names(), &state.cache),
                paused_until: None,
                fullscreen_notice,
                ddc_notice: self.monitors.access_hint(),
            });
            return;
        };

        let monitors = self.monitors.enumerate();
        let mut detected = Vec::with_capacity(monitors.len());
        let mut adjustable_indices = Vec::new();
        for (idx, monitor) in monitors.iter().enumerate() {
            let support = self.check_support(state, monitor.as_ref(), now, scheduled, settling);
            detected.push(DetectedMonitor {
                id: monitor.id().to_owned(),
                name: monitor.name().to_owned(),
                support,
            });
            if support != MonitorSupport::None {
                adjustable_indices.push(idx);
            }
        }

        if adjustable_indices.is_empty() {
            self.publish(ComfortStatus {
                state: ControllerState::NoMonitors,
                plan: None,
                monitors: detected,
                paused_until: None,
                fullscreen_notice,
                ddc_notice: self.monitors.access_hint(),
            });
            return;
        }

        if let Err(err) = self.capture_originals(state, &monitors, &adjustable_indices, now) {
            error!(error = %err, "Failed saving original monitor settings; skipping writes this cycle");
            return;
        }

        let plan = self.build_plan(state, now, &settings, location, &monitors);
        self.apply_plan_targets(state, &monitors, &plan, &settings, settling)
            .await;
        // Applying colours can show that a monitor ignores them.
        for monitor in &mut detected {
            monitor.support = state.cache.support_of(&monitor.id);
        }

        self.publish(ComfortStatus {
            state: ControllerState::Active,
            plan: Some(plan),
            monitors: detected,
            paused_until: None,
            fullscreen_notice,
            ddc_notice: self.monitors.access_hint(),
        });
    }

    fn build_plan(
        &self,
        state: &LoopState,
        now: DateTime<Utc>,
        settings: &monitorcomfort_core::settings::ComfortSettings,
        location: monitorcomfort_core::solar::GeoLocation,
        monitors: &[Box<dyn MonitorHandle>],
    ) -> ComfortPlan {
        let monitor_ids: Vec<String> = monitors.iter().map(|m| m.id().to_owned()).collect();
        let fullscreen_id = state.fullscreen.current().as_deref().and_then(|fs_dev| {
            monitors
                .iter()
                .find(|m| MonitorIdentity::same_display_device(m.device_name(), fs_dev))
                .map(|m| m.id().to_owned())
        });
        let preview = match self.preview_brightness.load(Ordering::Acquire) {
            v if v >= 0 => Some(v),
            _ => None,
        };
        let ambient_reading = self.ambient.latest();
        let now_local = now.with_timezone(&Local);
        ComfortPlanner::plan(
            &now_local,
            settings,
            location,
            &monitor_ids,
            fullscreen_id.as_deref(),
            ambient_reading.as_ref(),
            preview,
        )
    }

    async fn apply_plan_targets(
        &self,
        state: &mut LoopState,
        monitors: &[Box<dyn MonitorHandle>],
        plan: &ComfortPlan,
        settings: &monitorcomfort_core::settings::ComfortSettings,
        settling: bool,
    ) {
        for target in &plan.targets {
            let Some(monitor) = monitors.iter().find(|m| m.id() == target.monitor_id) else {
                continue;
            };
            let support = state.cache.support_of(monitor.id());
            if support == MonitorSupport::None {
                continue;
            }
            if state.originals.find(monitor.id()).is_none() {
                warn!(
                    monitor_id = monitor.id(),
                    "Leaving monitor alone until its original settings can be read completely"
                );
                continue;
            }

            let monitor_settings = settings.for_monitor(monitor.id());
            self.apply_target(
                state,
                monitor.as_ref(),
                support,
                target.brightness,
                target.kelvin,
                monitor_settings,
                settling,
            )
            .await;
        }
    }

    fn check_support(
        &self,
        state: &mut LoopState,
        monitor: &dyn MonitorHandle,
        now: DateTime<Utc>,
        scheduled: bool,
        settling: bool,
    ) -> MonitorSupport {
        if !state
            .cache
            .needs_check(monitor.id(), now, scheduled, settling)
        {
            return state.cache.support_of(monitor.id());
        }

        let support = self.monitors.support_of(monitor);
        let changed = state
            .cache
            .record(monitor.id(), support, now, settling)
            .unwrap_or(false);

        if support == MonitorSupport::BrightnessOnly
            && !self.monitors.has_capabilities(monitor.id())
        {
            state.cache.invalidate(monitor.id());
        }

        if changed {
            if support == MonitorSupport::None {
                warn!(
                    monitor_id = monitor.id(),
                    name = monitor.name(),
                    "Monitor does not answer DDC/CI; leaving it alone"
                );
            } else {
                info!(
                    monitor_id = monitor.id(),
                    name = monitor.name(),
                    ?support,
                    "Classified monitor DDC/CI support"
                );
            }
        }

        support
    }

    fn capture_originals(
        &self,
        state: &mut LoopState,
        monitors: &[Box<dyn MonitorHandle>],
        adjustable_indices: &[usize],
        now: DateTime<Utc>,
    ) -> Result<(), JsonFileError> {
        let mut updated = state.originals.clone();
        let mut changed = false;

        for &idx in adjustable_indices {
            let monitor = monitors[idx].as_ref();
            if updated.find(monitor.id()).is_some() {
                continue;
            }

            let snapshot = MonitorSnapshot {
                monitor_id: monitor.id().to_owned(),
                name: monitor.name().to_owned(),
                captured_at: now,
                brightness: monitor.read_vcp(VcpCode::Brightness),
                colour_preset: monitor.read_vcp(VcpCode::ColourPreset),
                red_gain: monitor.read_vcp(VcpCode::RedGain),
                green_gain: monitor.read_vcp(VcpCode::GreenGain),
                blue_gain: monitor.read_vcp(VcpCode::BlueGain),
            };
            let complete = snapshot.is_complete();
            let next = updated.with_first_capture(snapshot);
            if next != updated {
                updated = next;
                changed = true;
                if complete {
                    info!(
                        monitor_id = monitor.id(),
                        name = monitor.name(),
                        "Captured original monitor settings"
                    );
                }
            }
        }

        if changed {
            self.originals_file.save(&updated)?;
            state.originals = updated;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_target(
        &self,
        state: &mut LoopState,
        monitor: &dyn MonitorHandle,
        support: MonitorSupport,
        target_brightness: i32,
        target_kelvin: i32,
        monitor_settings: MonitorSettings,
        rewrite_all: bool,
    ) {
        let mut colour = support == MonitorSupport::BrightnessAndColour
            && self.ensure_user_colour_preset(state, monitor).await;

        let key = monitor.id().to_ascii_lowercase();
        let last_written = state.last_written.get(&key).copied();
        let read_back = read_levels(monitor);
        let current = match read_back {
            None => {
                if support == MonitorSupport::BrightnessAndColour {
                    state.cache.invalidate(monitor.id());
                }
                last_written
            }
            Some(actual) => {
                if colour && WritePolicy::gains_changed_externally(last_written, Some(actual)) {
                    if rewrite_all {
                        // A monitor that is still waking up may drop writes; that doesn't count against it.
                        state.cache.set_in_user_preset(monitor.id(), false);
                    } else if state.cache.colours_lost(monitor.id()) {
                        warn!(
                            monitor_id = monitor.id(),
                            name = monitor.name(),
                            "Monitor ignores colour changes; adjusting brightness only"
                        );
                        colour = false;
                    }
                } else if colour && last_written.is_some() {
                    state.cache.colours_held(monitor.id());
                }
                Some(actual)
            }
        };

        let neutral = RgbGains::new(
            monitor_settings.neutral_gain,
            monitor_settings.neutral_gain,
            monitor_settings.neutral_gain,
        );
        let gains = if colour {
            ColourTemperature::gains(target_kelvin, neutral)
        } else {
            current.map_or(neutral, |c| c.gains)
        };

        let mut written = current.unwrap_or_else(|| MonitorLevels::new(target_brightness, gains));
        if rewrite_all {
            debug!(
                monitor_id = monitor.id(),
                "Settling after display change; rewriting every VCP value"
            );
        }

        let writes = WritePolicy::writes(
            if rewrite_all { None } else { current },
            MonitorLevels::new(target_brightness, gains),
        );
        let delay = self.monitors.write_delay();

        for write in writes {
            if write.code != VcpCode::Brightness && !colour {
                continue;
            }

            if let Err(err) = monitor.write_vcp(write.code, write.value) {
                warn!(
                    monitor_id = monitor.id(),
                    code = ?write.code,
                    value = write.value,
                    error = %err,
                    "Monitor rejected VCP write"
                );
                state.cache.invalidate(monitor.id());
                continue;
            }

            debug!(
                monitor_id = monitor.id(),
                code = ?write.code,
                value = write.value,
                "Wrote VCP value"
            );
            match write.code {
                VcpCode::Brightness => written.brightness = write.value,
                VcpCode::RedGain => written.gains.red = write.value,
                VcpCode::GreenGain => written.gains.green = write.value,
                VcpCode::BlueGain => written.gains.blue = write.value,
                VcpCode::ColourPreset => {}
            }

            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }

        state.last_written.insert(key, written);
    }

    async fn ensure_user_colour_preset(
        &self,
        state: &mut LoopState,
        monitor: &dyn MonitorHandle,
    ) -> bool {
        if state.cache.in_user_preset(monitor.id()) {
            return true;
        }
        if monitor.read_vcp(VcpCode::ColourPreset) == Some(WritePolicy::USER_COLOUR_PRESET) {
            state.cache.set_in_user_preset(monitor.id(), true);
            state.cache.colours_held(monitor.id());
            return true;
        }

        if let Err(err) = monitor.write_vcp(VcpCode::ColourPreset, WritePolicy::USER_COLOUR_PRESET)
        {
            warn!(
                monitor_id = monitor.id(),
                error = %err,
                "Monitor refused switch to user colour preset"
            );
            state.cache.invalidate(monitor.id());
            return false;
        }

        let delay = self.monitors.write_delay();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        info!(
            monitor_id = monitor.id(),
            "Switched monitor to user colour preset"
        );
        state.cache.set_in_user_preset(monitor.id(), true);
        true
    }

    fn get_paused_until(&self) -> Option<DateTime<Utc>> {
        *self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn check_or_clear_expired_pause(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut guard = self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match *guard {
            Some(until) if now < until => Some(until),
            Some(_) => {
                *guard = None;
                None
            }
            None => None,
        }
    }

    fn set_paused_until(&self, value: Option<DateTime<Utc>>) {
        *self
            .paused_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = value;
    }

    fn publish(&self, status: ComfortStatus) {
        let prev_state = self.status_tx.borrow().state;
        if prev_state != status.state {
            info!(state = ?status.state, "Controller state changed");
        }
        self.status_tx.send_replace(status);
    }
}

fn known_support(names: &[MonitorName], cache: &MonitorSupportCache) -> Vec<DetectedMonitor> {
    names
        .iter()
        .map(|m| DetectedMonitor {
            id: m.id.clone(),
            name: m.name.clone(),
            support: cache.support_of(&m.id),
        })
        .collect()
}

fn read_levels(monitor: &dyn MonitorHandle) -> Option<MonitorLevels> {
    let brightness = monitor.read_vcp(VcpCode::Brightness)?;
    let red = monitor.read_vcp(VcpCode::RedGain)?;
    let green = monitor.read_vcp(VcpCode::GreenGain)?;
    let blue = monitor.read_vcp(VcpCode::BlueGain)?;
    Some(MonitorLevels::new(
        brightness,
        RgbGains::new(red, green, blue),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use monitorcomfort_core::ambient::CameraDevice;
    use monitorcomfort_core::clock::FakeClock;
    use monitorcomfort_core::context::PixelRect;
    use monitorcomfort_core::settings::SettingsFiles;
    use monitorcomfort_core::solar::GeoLocation;

    use crate::platform::{
        CameraMeterBackend, CameraProbe, CameraSample, CameraSweeps, FullscreenWindow, IdleBackend,
        MeterResult,
    };

    struct SharedMonitorState {
        id: String,
        name: String,
        device_name: String,
        support: MonitorSupport,
        has_caps: bool,
        values: HashMap<VcpCode, i32>,
        writes: Vec<(VcpCode, i32)>,
        /// Accepts colour writes without acting on them, like a picture mode that locks colours.
        colour_locked: bool,
    }

    struct FakeMonitorHandleOwned {
        id: String,
        name: String,
        device_name: String,
        shared: Arc<Mutex<SharedMonitorState>>,
    }

    impl MonitorHandle for FakeMonitorHandleOwned {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn device_name(&self) -> &str {
            &self.device_name
        }
        fn read_vcp(&self, code: VcpCode) -> Option<i32> {
            self.shared.lock().expect("lock").values.get(&code).copied()
        }
        fn write_vcp(&self, code: VcpCode, value: i32) -> Result<(), String> {
            let mut g = self.shared.lock().expect("lock");
            if code == VcpCode::Brightness || !g.colour_locked {
                g.values.insert(code, value);
            }
            g.writes.push((code, value));
            Ok(())
        }
    }

    struct FakeMonitors {
        topology: Mutex<String>,
        list: Mutex<Vec<Arc<Mutex<SharedMonitorState>>>>,
        enumerate_calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeMonitors {
        fn with(monitors: Vec<Arc<Mutex<SharedMonitorState>>>) -> Self {
            Self {
                topology: Mutex::new("topo-1".to_owned()),
                list: Mutex::new(monitors),
                enumerate_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl MonitorBackend for FakeMonitors {
        fn topology(&self) -> String {
            self.topology.lock().expect("lock").clone()
        }

        fn enumerate(&self) -> Vec<Box<dyn MonitorHandle>> {
            self.enumerate_calls.fetch_add(1, Ordering::Relaxed);
            self.list
                .lock()
                .expect("lock")
                .iter()
                .map(|shared| {
                    let g = shared.lock().expect("lock");
                    Box::new(FakeMonitorHandleOwned {
                        id: g.id.clone(),
                        name: g.name.clone(),
                        device_name: g.device_name.clone(),
                        shared: Arc::clone(shared),
                    }) as Box<dyn MonitorHandle>
                })
                .collect()
        }

        fn names(&self) -> Vec<MonitorName> {
            self.list
                .lock()
                .expect("lock")
                .iter()
                .map(|shared| {
                    let g = shared.lock().expect("lock");
                    MonitorName {
                        id: g.id.clone(),
                        name: g.name.clone(),
                    }
                })
                .collect()
        }

        fn forget_names(&self) {}

        fn support_of(&self, monitor: &dyn MonitorHandle) -> MonitorSupport {
            self.list
                .lock()
                .expect("lock")
                .iter()
                .find(|s| s.lock().expect("lock").id == monitor.id())
                .map_or(MonitorSupport::None, |s| s.lock().expect("lock").support)
        }

        fn has_capabilities(&self, monitor_id: &str) -> bool {
            self.list
                .lock()
                .expect("lock")
                .iter()
                .find(|s| s.lock().expect("lock").id == monitor_id)
                .is_some_and(|s| s.lock().expect("lock").has_caps)
        }

        fn write_delay(&self) -> Duration {
            Duration::ZERO
        }
    }

    struct FakeFullscreen(Mutex<FullscreenDetection>);

    impl FullscreenBackend for FakeFullscreen {
        fn detect(&self) -> FullscreenDetection {
            self.0.lock().expect("lock").clone()
        }
    }

    struct NullMeter;
    impl CameraMeterBackend for NullMeter {
        fn list_cameras(&self) -> Vec<CameraDevice> {
            Vec::new()
        }
        fn measure(&self, _: Option<&str>, _: &AtomicBool) -> MeterResult<CameraSample> {
            MeterResult::err("none")
        }
        fn sweep(&self, _: Option<&str>, _: &AtomicBool) -> MeterResult<CameraSweeps> {
            MeterResult::err("none")
        }
        fn probe(&self, _: Option<&str>, _: usize, _: &AtomicBool) -> MeterResult<CameraProbe> {
            MeterResult::err("none")
        }
    }

    struct NullIdle;
    impl IdleBackend for NullIdle {
        fn idle_duration(&self) -> Option<Duration> {
            Some(Duration::ZERO)
        }
    }

    fn make_monitor(
        id: &str,
        dev: &str,
        brightness: i32,
        complete: bool,
    ) -> Arc<Mutex<SharedMonitorState>> {
        let mut values = HashMap::new();
        values.insert(VcpCode::Brightness, brightness);
        if complete {
            values.insert(VcpCode::ColourPreset, 0x05);
            values.insert(VcpCode::RedGain, 100);
            values.insert(VcpCode::GreenGain, 100);
            values.insert(VcpCode::BlueGain, 100);
        } else {
            // Incomplete snapshot: brightness + red gain only, missing other gains/preset.
            values.insert(VcpCode::RedGain, 100);
        }
        Arc::new(Mutex::new(SharedMonitorState {
            id: id.to_owned(),
            name: format!("Monitor {id}"),
            device_name: dev.to_owned(),
            support: MonitorSupport::BrightnessAndColour,
            has_caps: true,
            values,
            writes: Vec::new(),
            colour_locked: false,
        }))
    }

    #[tokio::test]
    async fn needs_location_does_not_open_monitors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = None;
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap(),
        ));
        let mon = make_monitor("DEL1234", r"\\.\DISPLAY1", 80, true);
        let backend = Arc::new(FakeMonitors::with(vec![Arc::clone(&mon)]));
        let fs = Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::None)));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            Arc::clone(&backend) as Arc<dyn MonitorBackend>,
            fs,
            SettingsFiles::originals(dir.path()),
            ambient,
            clock,
        );

        controller.step_once().await;
        assert_eq!(controller.status().state, ControllerState::NeedsLocation);
        assert_eq!(backend.enumerate_calls.load(Ordering::Relaxed), 0);
        assert_eq!(mon.lock().expect("lock").writes, Vec::new());
    }

    #[tokio::test]
    async fn captures_originals_switches_preset_applies_and_restores_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = Some(GeoLocation::new(52.52, 13.405).expect("coords"));
            next.day.brightness = 55;
            next.day.kelvin = 5000;
            next.evening.brightness = 40;
            next.evening.kelvin = 4000;
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap(),
        ));
        let mon = make_monitor("DEL1234", r"\\.\DISPLAY1", 90, true);
        let backend = Arc::new(FakeMonitors::with(vec![Arc::clone(&mon)]));
        let fs = Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::None)));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            backend,
            fs,
            SettingsFiles::originals(dir.path()),
            ambient,
            clock,
        );

        controller.step_once().await;
        assert_eq!(controller.status().state, ControllerState::Active);

        // Originals file persisted before writing.
        let saved = SettingsFiles::originals(dir.path()).load().value;
        let orig = saved.find("DEL1234").expect("saved snapshot");
        assert_eq!(orig.brightness, Some(90));
        assert_eq!(orig.colour_preset, Some(0x05));

        // First write switched to user preset 0x0B.
        let writes = mon.lock().expect("lock").writes.clone();
        assert_eq!(
            writes[0],
            (VcpCode::ColourPreset, WritePolicy::USER_COLOUR_PRESET)
        );

        // Now restore originals and verify gains precede preset and brightness.
        mon.lock().expect("lock").writes.clear();
        controller.restore_originals();
        controller.step_once().await;
        assert_eq!(controller.status().state, ControllerState::Paused);
        let restore_writes = mon.lock().expect("lock").writes.clone();
        assert_eq!(
            restore_writes,
            vec![
                (VcpCode::RedGain, 100),
                (VcpCode::GreenGain, 100),
                (VcpCode::BlueGain, 100),
                (VcpCode::ColourPreset, 0x05),
                (VcpCode::Brightness, 90),
            ]
        );
    }

    /// A controller for one monitor with a warm daytime target of 5000K at 55%.
    fn warm_controller(
        dir: &std::path::Path,
        monitor: &Arc<Mutex<SharedMonitorState>>,
    ) -> (Arc<ComfortController>, Arc<FakeMonitors>, Arc<FakeClock>) {
        let settings = SettingsService::new(SettingsFiles::settings(dir));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = Some(GeoLocation::new(52.52, 13.405).expect("coords"));
            next.day.brightness = 55;
            next.day.kelvin = 5000;
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap(),
        ));
        let backend = Arc::new(FakeMonitors::with(vec![Arc::clone(monitor)]));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            Arc::clone(&backend) as Arc<dyn MonitorBackend>,
            Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::None))),
            SettingsFiles::originals(dir),
            ambient,
            Arc::clone(&clock) as Arc<dyn Clock>,
        );
        (controller, backend, clock)
    }

    async fn step_minutes(controller: &ComfortController, clock: &FakeClock, minutes: usize) {
        for _ in 0..minutes {
            clock.advance(Duration::from_mins(1));
            controller.step_once().await;
        }
    }

    #[tokio::test]
    async fn monitor_ignoring_colour_gets_brightness_only_until_displays_change() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mon = make_monitor("AOC2402", r"\\.\DISPLAY1", 80, true);
        mon.lock().expect("lock").colour_locked = true;
        let (controller, backend, clock) = warm_controller(dir.path(), &mon);

        controller.step_once().await;
        step_minutes(&controller, &clock, 10).await;
        assert_eq!(
            controller.status().monitors[0].support,
            MonitorSupport::BrightnessOnly
        );

        {
            let mut state = mon.lock().expect("lock");
            state.writes.clear();
            state.values.insert(VcpCode::Brightness, 90);
        }
        step_minutes(&controller, &clock, 5).await;
        assert_eq!(
            mon.lock().expect("lock").writes,
            vec![(VcpCode::Brightness, 55)]
        );

        // Reconnecting asks again, so a monitor unlocked in its menu gets its warmth back.
        mon.lock().expect("lock").colour_locked = false;
        *backend.topology.lock().expect("lock") = "topo-2".to_owned();
        step_minutes(&controller, &clock, 1).await;
        assert_eq!(
            mon.lock().expect("lock").values[&VcpCode::ColourPreset],
            WritePolicy::USER_COLOUR_PRESET
        );
    }

    #[tokio::test]
    async fn repeated_restore_and_resume_keeps_colour_support() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mon = make_monitor("DEL1234", r"\\.\DISPLAY1", 80, true);
        let (controller, _, clock) = warm_controller(dir.path(), &mon);

        // Losses don't count until the displays have settled.
        step_minutes(&controller, &clock, 10).await;
        for _ in 0..5 {
            controller.restore_now().await;
            step_minutes(&controller, &clock, 1).await;
        }
        assert_eq!(
            controller.status().monitors[0].support,
            MonitorSupport::BrightnessAndColour
        );
    }

    #[tokio::test]
    async fn monitor_in_its_user_preset_keeps_colour_when_gains_read_back_differently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mon = make_monitor("DEL1234", r"\\.\DISPLAY1", 80, true);
        let (controller, _, clock) = warm_controller(dir.path(), &mon);

        step_minutes(&controller, &clock, 10).await;
        for _ in 0..10 {
            {
                let mut state = mon.lock().expect("lock");
                let rounded = state.values[&VcpCode::BlueGain] + 5;
                state.values.insert(VcpCode::BlueGain, rounded);
            }
            step_minutes(&controller, &clock, 1).await;
        }
        assert_eq!(
            controller.status().monitors[0].support,
            MonitorSupport::BrightnessAndColour
        );
    }

    #[tokio::test]
    async fn colours_changed_by_hand_now_and_then_are_always_taken_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mon = make_monitor("DEL1234", r"\\.\DISPLAY1", 80, true);
        let (controller, _, clock) = warm_controller(dir.path(), &mon);

        step_minutes(&controller, &clock, 10).await;
        for _ in 0..5 {
            {
                let mut state = mon.lock().expect("lock");
                state.values.insert(VcpCode::ColourPreset, 0x05);
                state.values.insert(VcpCode::BlueGain, 100);
            }
            step_minutes(&controller, &clock, 3).await;
            assert_eq!(
                mon.lock().expect("lock").values[&VcpCode::ColourPreset],
                WritePolicy::USER_COLOUR_PRESET
            );
        }
        assert_eq!(
            controller.status().monitors[0].support,
            MonitorSupport::BrightnessAndColour
        );
    }

    #[tokio::test]
    async fn incomplete_snapshot_prevents_writing_to_monitor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = Some(GeoLocation::new(52.52, 13.405).expect("coords"));
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap(),
        ));
        let mon = make_monitor("WAKING1", r"\\.\DISPLAY1", 90, false);
        let backend = Arc::new(FakeMonitors::with(vec![Arc::clone(&mon)]));
        let fs = Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::None)));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            backend,
            fs,
            SettingsFiles::originals(dir.path()),
            ambient,
            clock,
        );

        controller.step_once().await;
        assert_eq!(mon.lock().expect("lock").writes, Vec::new());
    }

    #[tokio::test]
    async fn fullscreen_settles_over_3_seconds_and_dims_other_monitor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = Some(GeoLocation::new(52.52, 13.405).expect("coords"));
            next.day.brightness = 80;
            next.fullscreen.dim_other_monitors = true;
            next.fullscreen.other_monitor_brightness_percent = 25;
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap(),
        ));
        let mon1 = make_monitor("MON1", r"\\.\DISPLAY1", 80, true);
        let mon2 = make_monitor("MON2", r"\\.\DISPLAY2", 80, true);
        let backend = Arc::new(FakeMonitors::with(vec![
            Arc::clone(&mon1),
            Arc::clone(&mon2),
        ]));
        let fs = Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::None)));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            backend,
            Arc::clone(&fs) as Arc<dyn FullscreenBackend>,
            SettingsFiles::originals(dir.path()),
            ambient,
            Arc::clone(&clock) as Arc<dyn Clock>,
        );

        // Initial apply without fullscreen.
        controller.step_once().await;
        assert_eq!(mon2.lock().expect("lock").values[&VcpCode::Brightness], 80);

        // Fullscreen starts on DISPLAY1.
        *fs.0.lock().expect("lock") = FullscreenDetection::Active(FullscreenWindow {
            device_name: r"\\.\DISPLAY1".to_owned(),
            window_class: "GameWindow".to_owned(),
            process_name: "game.exe".to_owned(),
            bounds: PixelRect::new(0, 0, 2560, 1440),
        });
        controller.step_once().await;
        clock.advance(Duration::from_secs(2));
        controller.step_once().await;
        // Still settling after 2 seconds.
        assert_eq!(mon2.lock().expect("lock").values[&VcpCode::Brightness], 80);

        // After 3 seconds total, MON2 dims to 25% of 80 = 20.
        clock.advance(Duration::from_secs(1));
        controller.step_once().await;
        assert_eq!(mon2.lock().expect("lock").values[&VcpCode::Brightness], 20);
        assert_eq!(mon1.lock().expect("lock").values[&VcpCode::Brightness], 80);
    }

    #[tokio::test]
    async fn atomic_pause_expiry_and_linux_connector_alias_matching() {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsService::new(SettingsFiles::settings(dir.path()));
        settings.update(|s| {
            let mut next = s.clone();
            next.location = Some(GeoLocation::new(52.52, 13.405).expect("coords"));
            next.day.brightness = 80;
            next.fullscreen.dim_other_monitors = true;
            next.fullscreen.other_monitor_brightness_percent = 25;
            next
        });
        let clock = Arc::new(FakeClock::new(
            Utc.with_ymd_and_hms(2026, 6, 15, 11, 0, 0).unwrap(),
        ));
        let mon1 = make_monitor("MON1", "HDMI-A-1", 80, true);
        let mon2 = make_monitor("MON2", "DP-1", 80, true);
        let backend = Arc::new(FakeMonitors::with(vec![
            Arc::clone(&mon1),
            Arc::clone(&mon2),
        ]));
        let fs = Arc::new(FakeFullscreen(Mutex::new(FullscreenDetection::Active(
            FullscreenWindow {
                device_name: "HDMI-1".to_owned(),
                window_class: "mpv".to_owned(),
                process_name: "mpv".to_owned(),
                bounds: PixelRect::new(0, 0, 2560, 1440),
            },
        ))));
        let ambient = AmbientLightService::new(
            Arc::clone(&settings),
            Arc::new(NullMeter),
            Arc::new(NullIdle),
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::new(|| false),
        );
        let controller = ComfortController::new(
            settings,
            backend,
            Arc::clone(&fs) as Arc<dyn FullscreenBackend>,
            SettingsFiles::originals(dir.path()),
            ambient,
            Arc::clone(&clock) as Arc<dyn Clock>,
        );

        // X11 RandR "HDMI-1" must match DRM "HDMI-A-1" and dim DP-1 after settle.
        controller.step_once().await;
        clock.advance(Duration::from_secs(3));
        controller.step_once().await;
        assert_eq!(mon2.lock().expect("lock").values[&VcpCode::Brightness], 20);
        assert_eq!(mon1.lock().expect("lock").values[&VcpCode::Brightness], 80);

        // check_or_clear_expired_pause clears expired pause but preserves active future pause.
        let now = clock.now_utc();
        controller.pause_until(now - chrono::Duration::seconds(1));
        assert_eq!(controller.check_or_clear_expired_pause(now), None);
        assert!(!controller.is_paused());

        let future = now + chrono::Duration::minutes(30);
        controller.pause_until(future);
        assert_eq!(controller.check_or_clear_expired_pause(now), Some(future));
        assert!(controller.is_paused());
    }
}
