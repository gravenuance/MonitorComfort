pub mod camera_common;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod linux_protocol;
#[cfg(windows)]
pub mod windows;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use monitorcomfort_core::ambient::CameraDevice;
use monitorcomfort_core::context::PixelRect;
use monitorcomfort_core::monitors::{MonitorSupport, VcpCode};
use monitorcomfort_core::solar::{GeoLocation, LocationLookupError};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::controller::ComfortStatus;

/// Stable monitor identifier and display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorName {
    pub id: String,
    pub name: String,
}

/// An open handle to one physical monitor supporting DDC/CI reads and writes.
pub trait MonitorHandle: Send + Sync {
    fn id(&self) -> &str;
    fn name(&self) -> &str;
    fn device_name(&self) -> &str;
    fn read_vcp(&self, code: VcpCode) -> Option<i32>;
    fn write_vcp(&self, code: VcpCode, value: i32) -> Result<(), String>;

    /// Reads the raw DDC/CI capability string if supported by this monitor handle.
    fn read_capabilities(&self) -> Option<String> {
        None
    }
}

/// Platform backend for enumerating monitors and probing DDC/CI capabilities.
pub trait MonitorBackend: Send + Sync {
    /// A concise fingerprint of the current connected display topology.
    fn topology(&self) -> String;

    /// Opens handles to all currently connected monitors.
    fn enumerate(&self) -> Vec<Box<dyn MonitorHandle>>;

    /// Cached or lightweight monitor names when monitors shouldn't be opened for DDC/CI.
    fn names(&self) -> Vec<MonitorName>;

    /// Drops cached monitor names after a topology change.
    fn forget_names(&self);

    /// Classifies DDC/CI support for one monitor.
    fn support_of(&self, monitor: &dyn MonitorHandle) -> MonitorSupport;

    /// Whether the capabilities string was successfully read for `monitor_id`.
    fn has_capabilities(&self, monitor_id: &str) -> bool;

    /// Inter-write settling delay required by DDC/CI hardware (default 40 ms).
    fn write_delay(&self) -> Duration {
        Duration::from_millis(40)
    }

    /// Optional platform-specific guidance when DDC/CI access is denied (e.g. Linux `i2c` group).
    fn access_hint(&self) -> Option<String> {
        None
    }
}

/// Details of the currently active full-screen window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullscreenWindow {
    pub device_name: String,
    pub window_class: String,
    pub process_name: String,
    pub bounds: PixelRect,
}

/// Outcome of probing for a full-screen window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FullscreenDetection {
    Active(FullscreenWindow),
    None,
    Unavailable(String),
}

/// Platform backend for detecting full-screen windows.
pub trait FullscreenBackend: Send + Sync {
    fn detect(&self) -> FullscreenDetection;

    /// Static notice shown in settings when full-screen detection is unavailable on this desktop.
    fn availability_notice(&self) -> Option<String> {
        None
    }
}

/// Display hotplug or power events delivered from the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayEvent {
    TopologyMayHaveChanged,
    ConsoleDisplayChanged { on: bool },
}

/// Platform backend that listens for display layout and power state changes.
pub trait DisplayEventBackend: Send + Sync {
    fn start(&self) -> mpsc::UnboundedReceiver<DisplayEvent>;
}

/// Locked exposure/gain sample and linear luma from the webcam light meter.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraSample {
    pub exposure_log2: i32,
    pub gain: i32,
    pub white_balance_kelvin: Option<i32>,
    pub mean_linear_y: f64,
}

/// Picture brightness across exposure and gain sweeps of an unchanging scene.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraSweeps {
    pub exposure: Vec<(i32, f64)>,
    pub gain: Vec<(i32, f64)>,
}

/// Per-frame picture brightness after one locked exposure/gain step.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraProbeStep {
    pub exposure_log2: i32,
    pub gain: i32,
    pub frames_y: Vec<f64>,
}

/// Diagnostic probe output showing auto-exposure settlement and locked steps.
#[derive(Debug, Clone, PartialEq)]
pub struct CameraProbe {
    pub settled_exposure_log2: i32,
    pub settled_gain: i32,
    pub settled_frames_y: Vec<f64>,
    pub steps: Vec<CameraProbeStep>,
}

/// Camera operation result, paired with the camera that produced it or an actionable error message.
#[derive(Debug, Clone, PartialEq)]
pub struct MeterResult<T> {
    pub value: Option<T>,
    pub error: Option<String>,
    pub camera: Option<CameraDevice>,
}

impl<T> MeterResult<T> {
    pub fn ok(value: T, camera: Option<CameraDevice>) -> Self {
        Self {
            value: Some(value),
            error: None,
            camera,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            value: None,
            error: Some(error.into()),
            camera: None,
        }
    }
}

/// Platform backend for webcam light metering.
pub trait CameraMeterBackend: Send + Sync {
    fn list_cameras(&self) -> Vec<CameraDevice>;
    fn measure(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSample>;
    fn sweep(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSweeps>;
    fn probe(
        &self,
        camera_id: Option<&str>,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> MeterResult<CameraProbe>;
}

/// Platform backend for reading user idle time.
pub trait IdleBackend: Send + Sync {
    fn idle_duration(&self) -> Option<Duration>;
}

/// Platform backend for one-shot OS geolocation lookup.
pub trait LocationBackend: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn detect_location(&self) -> Result<GeoLocation, LocationLookupError>;
}

/// Platform backend for toggling autostart on sign-in.
pub trait AutostartBackend: Send + Sync {
    fn apply(&self, enabled: bool) -> Result<(), String>;
}

/// Events emitted by the native system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    OpenSettings,
    PauseOneHour,
    Resume,
    RestoreOriginals,
    Quit,
}

/// Handle for updating or shutting down the native system tray icon.
pub trait TrayController: Send + Sync {
    fn update(&self, status: &ComfortStatus);
    fn shutdown(&self);
}

/// Complete bundle of platform-specific hardware and OS integrations.
pub struct PlatformBackends {
    pub monitors: Arc<dyn MonitorBackend>,
    pub fullscreen: Arc<dyn FullscreenBackend>,
    pub display_events: Arc<dyn DisplayEventBackend>,
    pub camera: Arc<dyn CameraMeterBackend>,
    pub idle: Arc<dyn IdleBackend>,
    pub location: Arc<dyn LocationBackend>,
    pub autostart: Arc<dyn AutostartBackend>,
}

/// Creates the native platform backend bundle for the current OS.
pub fn create_backends() -> PlatformBackends {
    #[cfg(windows)]
    {
        windows::create_backends()
    }
    #[cfg(target_os = "linux")]
    {
        linux::create_backends()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        compile_error!("MonitorComfort supports Windows and Linux");
    }
}

/// Starts the native system tray icon for the current OS.
pub fn start_tray() -> (Arc<dyn TrayController>, mpsc::UnboundedReceiver<TrayEvent>) {
    #[cfg(windows)]
    {
        windows::start_tray()
    }
    #[cfg(target_os = "linux")]
    {
        linux::start_tray()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        compile_error!("MonitorComfort supports Windows and Linux");
    }
}
