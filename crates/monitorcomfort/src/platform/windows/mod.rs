pub mod autostart;
pub mod camera;
pub mod ddc;
pub mod display_events;
pub mod fullscreen;
pub mod idle;
pub mod location;
pub mod tray;

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::warn;
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, WPARAM};
use windows::Win32::System::Registry::{HKEY, REG_VALUE_TYPE, RegQueryValueExW};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
use windows::core::PCWSTR;

use crate::platform::{PlatformBackends, TrayController, TrayEvent};

pub(crate) fn signal_ready(ready: &(Mutex<Option<isize>>, Condvar), hwnd: isize) {
    let (lock, cvar) = ready;
    *lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd);
    cvar.notify_all();
}

pub(crate) fn stop_window_thread(
    hwnd: isize,
    handle: Option<JoinHandle<()>>,
    timeout: Duration,
    label: &str,
) {
    if hwnd != 0 {
        // SAFETY: Posting `WM_CLOSE` is thread-safe and instructs the window thread to exit its pump.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
    if let Some(handle) = handle {
        let start = Instant::now();
        while !handle.is_finished() && start.elapsed() < timeout {
            thread::sleep(Duration::from_millis(20));
        }
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            warn!(thread = label, "Win32 window thread did not stop in time");
        }
    }
}

pub(crate) fn query_reg_value(
    hkey: HKEY,
    name: &str,
    expected_type: REG_VALUE_TYPE,
) -> Option<Vec<u8>> {
    let wide_name = ddc::to_wide_null(name);
    let mut value_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0_u32;

    // SAFETY: First call queries required buffer size with null output pointer.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide_name.as_ptr()),
            None,
            Some(&raw mut value_type),
            None,
            Some(&raw mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || value_type != expected_type || byte_len == 0 || byte_len > 65_536
    {
        return None;
    }

    let mut buffer = vec![0_u8; byte_len as usize];
    // SAFETY: `buffer` has `byte_len` writable bytes.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide_name.as_ptr()),
            None,
            Some(&raw mut value_type),
            Some(buffer.as_mut_ptr()),
            Some(&raw mut byte_len),
        )
    };
    if status != ERROR_SUCCESS || value_type != expected_type {
        return None;
    }
    buffer.truncate(byte_len as usize);
    Some(buffer)
}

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
