use std::time::Duration;

use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

use crate::platform::IdleBackend;

/// Reads user input idle duration via `GetLastInputInfo`.
pub struct WindowsIdleBackend;

impl WindowsIdleBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for WindowsIdleBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleBackend for WindowsIdleBackend {
    fn idle_duration(&self) -> Option<Duration> {
        let mut info = LASTINPUTINFO {
            cbSize: u32::try_from(size_of::<LASTINPUTINFO>()).unwrap_or(8),
            dwTime: 0,
        };
        // SAFETY: `info.cbSize` is initialized to `size_of::<LASTINPUTINFO>()`.
        if unsafe { GetLastInputInfo(&raw mut info) }.as_bool() {
            // SAFETY: `GetTickCount` returns the 32-bit system uptime in milliseconds, matching `dwTime`.
            let now = unsafe { GetTickCount() };
            let elapsed_ms = now.wrapping_sub(info.dwTime);
            Some(Duration::from_millis(u64::from(elapsed_ms)))
        } else {
            None
        }
    }
}
