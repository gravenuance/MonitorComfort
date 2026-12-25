use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{error, warn};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DBT_DEVNODES_CHANGED, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetMessageW, MSG, PBT_POWERSETTINGCHANGE, PostMessageW, PostQuitMessage,
    REGISTER_NOTIFICATION_FLAGS, RegisterClassExW, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLOSE, WM_DESTROY, WM_DEVICECHANGE, WM_DISPLAYCHANGE, WM_POWERBROADCAST, WNDCLASSEXW,
};
use windows::core::{GUID, PCWSTR};

use crate::platform::windows::ddc::to_wide_null;
use crate::platform::{DisplayEvent, DisplayEventBackend};

const CLASS_NAME: &str = "MonitorComfort.DisplayEvents";
const CONSOLE_DISPLAY_OFF: u32 = 0;
// GUID_CONSOLE_DISPLAY_STATE: 0 off, 1 on, 2 dimmed.
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID::from_u128(0x6fe6_9556_704a_47a0_8f24_c28d_936f_da47);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

struct WindowState {
    tx: mpsc::UnboundedSender<DisplayEvent>,
    power_notification: HPOWERNOTIFY,
    console_display_on: bool,
}

thread_local! {
    static CURRENT_WINDOW: RefCell<Option<WindowState>> = const { RefCell::new(None) };
}

struct RunningWindow {
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

/// Hidden top-level Win32 window listening for display, device, and console power broadcasts.
pub struct WindowsDisplayEvents {
    running: Mutex<Option<RunningWindow>>,
}

impl WindowsDisplayEvents {
    pub fn new() -> Self {
        Self {
            running: Mutex::new(None),
        }
    }

    pub fn stop(&self) {
        let running = self
            .running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut state) = running {
            if state.hwnd != 0 {
                // SAFETY: `WM_CLOSE` is safely posted to the window's own thread to exit its pump.
                let _ = unsafe {
                    PostMessageW(
                        Some(HWND(state.hwnd as *mut core::ffi::c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            }
            if let Some(handle) = state.thread.take() {
                let start = std::time::Instant::now();
                while !handle.is_finished() && start.elapsed() < STOP_TIMEOUT {
                    thread::sleep(Duration::from_millis(20));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                } else {
                    warn!("The display event thread did not stop within 5s");
                }
            }
        }
    }
}

impl Default for WindowsDisplayEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for WindowsDisplayEvents {
    fn drop(&mut self) {
        self.stop();
    }
}

impl DisplayEventBackend for WindowsDisplayEvents {
    fn start(&self) -> mpsc::UnboundedReceiver<DisplayEvent> {
        self.stop();
        let (tx, rx) = mpsc::unbounded_channel();
        let ready = Arc::new((Mutex::new(None::<isize>), Condvar::new()));
        let ready_worker = Arc::clone(&ready);

        let thread = thread::Builder::new()
            .name("display-events".to_owned())
            .spawn(move || run_window_thread(tx, &ready_worker));

        match thread {
            Ok(handle) => {
                let (lock, cvar) = &*ready;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (guard, timeout) = cvar
                    .wait_timeout_while(guard, START_TIMEOUT, |slot| slot.is_none())
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let hwnd = guard.unwrap_or(0);
                if timeout.timed_out() {
                    warn!("The display event window did not start within 5s");
                }
                *self
                    .running
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(RunningWindow {
                    hwnd,
                    thread: Some(handle),
                });
            }
            Err(err) => {
                warn!(error = %err, "Could not spawn display event thread");
            }
        }

        rx
    }
}

fn run_window_thread(
    tx: mpsc::UnboundedSender<DisplayEvent>,
    ready: &(Mutex<Option<isize>>, Condvar),
) {
    // SAFETY: `GetModuleHandleW(None)` retrieves the current process module handle.
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let class_wide = to_wide_null(CLASS_NAME);

    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };

    // SAFETY: `wc` is fully initialized with a valid static `window_proc` and NUL-terminated class name.
    let atom = unsafe { RegisterClassExW(&raw const wc) };
    if atom == 0 {
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        let err = unsafe { GetLastError().0 };
        warn!(
            win32_error = err,
            "Could not register display event window class"
        );
        signal_ready(ready, 0);
        return;
    }

    // Must be top-level (parent = None, not HWND_MESSAGE) to receive WM_DISPLAYCHANGE / WM_DEVICECHANGE.
    // SAFETY: `class_wide` is registered above; creating a hidden top-level window on this thread.
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_wide.as_ptr()),
            PCWSTR(class_wide.as_ptr()),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            warn!(error = %err, "Could not create display event window");
            // SAFETY: Unregistering class registered earlier on this thread.
            let _ = unsafe {
                UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(HINSTANCE(instance.0)))
            };
            signal_ready(ready, 0);
            return;
        }
    };

    // SAFETY: `hwnd` is a valid window owned by this thread; flag 0 = DEVICE_NOTIFY_WINDOW_HANDLE.
    let power_notification = match unsafe {
        RegisterPowerSettingNotification(
            windows::Win32::Foundation::HANDLE(hwnd.0),
            &GUID_CONSOLE_DISPLAY_STATE,
            REGISTER_NOTIFICATION_FLAGS(0),
        )
    } {
        Ok(handle) => handle,
        Err(err) => {
            warn!(error = %err, "Could not watch console display power state");
            HPOWERNOTIFY::default()
        }
    };

    CURRENT_WINDOW.with(|slot| {
        *slot.borrow_mut() = Some(WindowState {
            tx,
            power_notification,
            console_display_on: true,
        });
    });

    signal_ready(ready, hwnd.0 as isize);

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message loop for windows created on this thread.
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
        // SAFETY: `msg` was populated by `GetMessageW`.
        let _ = unsafe { DispatchMessageW(&raw const msg) };
    }

    CURRENT_WINDOW.with(|slot| {
        *slot.borrow_mut() = None;
    });
    // SAFETY: All windows of `CLASS_NAME` have been destroyed before unregistering the class.
    let _ = unsafe { UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(HINSTANCE(instance.0))) };
}

fn signal_ready(ready: &(Mutex<Option<isize>>, Condvar), hwnd: isize) {
    let (lock, cvar) = ready;
    *lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd);
    cvar.notify_all();
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = std::panic::catch_unwind(|| try_handle_message(hwnd, msg, wparam, lparam));
    match handled {
        Ok(Some(res)) => res,
        Ok(None) => {
            // SAFETY: Delegating unhandled messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        Err(_) => {
            error!(message = msg, "Panic inside display event window procedure");
            // SAFETY: Delegating to `DefWindowProcW` rather than unwinding across FFI.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn try_handle_message(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    CURRENT_WINDOW.with(|slot| {
        let mut guard = slot.borrow_mut();
        let state = guard.as_mut()?;

        match msg {
            WM_DISPLAYCHANGE => {
                let _ = state.tx.send(DisplayEvent::TopologyMayHaveChanged);
                None
            }
            WM_DEVICECHANGE if wparam.0 == DBT_DEVNODES_CHANGED as usize => {
                let _ = state.tx.send(DisplayEvent::TopologyMayHaveChanged);
                None
            }
            WM_POWERBROADCAST if wparam.0 == PBT_POWERSETTINGCHANGE as usize => {
                handle_power_setting(state, lparam);
                Some(LRESULT(1))
            }
            WM_CLOSE => {
                // SAFETY: `hwnd` is owned by this thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                if !state.power_notification.is_invalid() {
                    // SAFETY: `power_notification` was returned by `RegisterPowerSettingNotification`.
                    let _ = unsafe { UnregisterPowerSettingNotification(state.power_notification) };
                    state.power_notification = HPOWERNOTIFY::default();
                }
                // SAFETY: Terminates this thread's `GetMessageW` loop.
                unsafe { PostQuitMessage(0) };
                Some(LRESULT(0))
            }
            _ => None,
        }
    })
}

fn handle_power_setting(state: &mut WindowState, lparam: LPARAM) {
    if lparam.0 == 0 {
        return;
    }
    // SAFETY: For `PBT_POWERSETTINGCHANGE`, Windows passes a valid `*const POWERBROADCAST_SETTING`.
    let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
    if setting.PowerSetting != GUID_CONSOLE_DISPLAY_STATE
        || setting.DataLength < u32::try_from(size_of::<u32>()).unwrap_or(4)
    {
        return;
    }
    // SAFETY: `DataLength >= 4` guarantees 4 readable bytes starting at `setting.Data`.
    let data = unsafe { std::ptr::read_unaligned(setting.Data.as_ptr().cast::<u32>()) };
    let on = data != CONSOLE_DISPLAY_OFF;
    if on != state.console_display_on {
        state.console_display_on = on;
        let _ = state.tx.send(DisplayEvent::ConsoleDisplayChanged { on });
    }
}
