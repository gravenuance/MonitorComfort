pub mod autostart;
pub mod camera;
pub mod ddc;
pub mod display_events;
pub mod fullscreen;
pub mod idle;
pub mod location;
pub mod tray;

use std::sync::Arc;

use tokio::sync::mpsc;

use crate::platform::{PlatformBackends, TrayController, TrayEvent};

/// Constructs all native Linux platform backends.
pub fn create_backends() -> PlatformBackends {
    PlatformBackends {
        monitors: Arc::new(ddc::LinuxMonitorBackend::new()),
        fullscreen: Arc::new(fullscreen::LinuxFullscreenBackend::new()),
        display_events: Arc::new(display_events::LinuxDisplayEvents::new()),
        camera: Arc::new(camera::LinuxCameraMeter::new()),
        idle: Arc::new(idle::LinuxIdleBackend::new()),
        location: Arc::new(location::LinuxLocationBackend::new()),
        autostart: Arc::new(autostart::LinuxAutostartBackend::new()),
    }
}

/// Starts the native Linux `StatusNotifierItem` (`ksni`) system tray icon.
pub fn start_tray() -> (Arc<dyn TrayController>, mpsc::UnboundedReceiver<TrayEvent>) {
    let (tray, rx) = tray::LinuxTray::start();
    (tray, rx)
}
