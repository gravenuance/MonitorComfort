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

pub fn create_backends() -> PlatformBackends {
    PlatformBackends {
        monitors: Arc::new(ddc::WindowsMonitorBackend::new()),
        fullscreen: Arc::new(fullscreen::WindowsFullscreenBackend::new()),
        display_events: Arc::new(display_events::WindowsDisplayEvents::new()),
        camera: Arc::new(camera::WindowsCameraMeter::new()),
        idle: Arc::new(idle::WindowsIdleBackend::new()),
        location: Arc::new(location::WindowsLocationBackend::new()),
        autostart: Arc::new(autostart::WindowsAutostartBackend::new()),
    }
}

pub fn start_tray() -> (Arc<dyn TrayController>, mpsc::UnboundedReceiver<TrayEvent>) {
    let (tray, rx) = tray::WindowsTray::start();
    (tray, rx)
}
