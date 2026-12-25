use monitorcomfort_core::context::{FullscreenCandidate, FullscreenRule, PixelRect};
use windows::Win32::Foundation::{CloseHandle, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, MONITORINFOF_PRIMARY,
};
use windows::core::PWSTR;

use crate::platform::windows::ddc::utf16_z_to_string;
use crate::platform::{FullscreenBackend, FullscreenDetection, FullscreenWindow};

/// Windows foreground full-screen detector matching `FullscreenRule`.
pub struct WindowsFullscreenBackend {
    own_pid: u32,
}

impl WindowsFullscreenBackend {
    pub fn new() -> Self {
        Self {
            own_pid: std::process::id(),
        }
    }
}

impl Default for WindowsFullscreenBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FullscreenBackend for WindowsFullscreenBackend {
    fn detect(&self) -> FullscreenDetection {
        // SAFETY: `GetForegroundWindow` takes no pointers and returns null when none exists.
        let hwnd = unsafe { GetForegroundWindow() };
        // SAFETY: `IsIconic` safely inspects the window handle.
        if hwnd.0.is_null() || unsafe { IsIconic(hwnd) }.as_bool() {
            return FullscreenDetection::None;
        }

        let mut pid = 0_u32;
        // SAFETY: `pid` is a valid out-pointer for `GetWindowThreadProcessId`.
        let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&raw mut pid)) };
        if thread_id == 0 || pid == self.own_pid {
            return FullscreenDetection::None;
        }

        // SAFETY: `MonitorFromWindow` returns null if the window is not on any monitor.
        let hmonitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
        if hmonitor.0.is_null() {
            return FullscreenDetection::None;
        }

        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
        let mut rect = RECT::default();
        // SAFETY: `info` has `cbSize` set and `rect` is writable.
        let got_info = unsafe { GetMonitorInfoW(hmonitor, (&raw mut info).cast()) }.as_bool();
        // SAFETY: `rect` is a valid writable `RECT`.
        let got_rect = unsafe { GetWindowRect(hwnd, &raw mut rect) }.is_ok();
        if !got_info || !got_rect {
            return FullscreenDetection::None;
        }

        let mut class_buf = [0_u16; 256];
        // SAFETY: `class_buf` has 256 writable UTF-16 elements.
        let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
        let class_len = usize::try_from(class_len.max(0)).unwrap_or(0);
        let window_class = String::from_utf16_lossy(&class_buf[..class_len]);

        let mut cloaked = 0_i32;
        // SAFETY: `cloaked` is an `i32` matching `DWMWA_CLOAKED` (`4` bytes).
        let is_cloaked = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                u32::try_from(size_of::<i32>()).unwrap_or(4),
            )
        }
        .is_ok()
            && cloaked != 0;

        // SAFETY: `IsWindowVisible` and `GetWindowLongPtrW` are read-only window queries.
        let is_visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        // SAFETY: `GetWindowLongPtrW` reads the window's extended style flags.
        let extended_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as i32;

        let bounds = PixelRect::new(rect.left, rect.top, rect.right, rect.bottom);
        let monitor_bounds = PixelRect::new(
            info.monitorInfo.rcMonitor.left,
            info.monitorInfo.rcMonitor.top,
            info.monitorInfo.rcMonitor.right,
            info.monitorInfo.rcMonitor.bottom,
        );
        let candidate = FullscreenCandidate {
            window: bounds,
            monitor: monitor_bounds,
            window_class: window_class.clone(),
            visible: is_visible,
            cloaked: is_cloaked,
            extended_style,
            on_primary_monitor: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            shell_reports_fullscreen: shell_reports_fullscreen(),
        };

        if FullscreenRule::is_fullscreen(&candidate) {
            FullscreenDetection::Active(FullscreenWindow {
                device_name: utf16_z_to_string(&info.szDevice),
                window_class,
                process_name: process_name(pid),
                bounds,
            })
        } else {
            FullscreenDetection::None
        }
    }
}

fn shell_reports_fullscreen() -> bool {
    // SAFETY: `SHQueryUserNotificationState` writes the shell notification state enum.
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| {
        state == QUNS_BUSY
            || state == QUNS_RUNNING_D3D_FULL_SCREEN
            || state == QUNS_PRESENTATION_MODE
    })
}

fn process_name(pid: u32) -> String {
    // SAFETY: `OpenProcess` with `PROCESS_QUERY_LIMITED_INFORMATION` is read-only.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return format!("pid {pid}");
    };

    let mut buf = [0_u16; 512];
    let mut len = u32::try_from(buf.len()).unwrap_or(512);
    // SAFETY: `handle` is open and `buf` has `len` writable UTF-16 code units.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &raw mut len,
        )
    }
    .is_ok();
    // SAFETY: `handle` was opened by `OpenProcess` above and is closed once here.
    let _ = unsafe { CloseHandle(handle) };

    if !ok || len == 0 {
        return format!("pid {pid}");
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    std::path::Path::new(&path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map_or_else(|| format!("pid {pid}"), ToOwned::to_owned)
}
