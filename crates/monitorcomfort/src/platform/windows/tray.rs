use std::cell::RefCell;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::sync::mpsc;
use tracing::{error, warn};
use windows::Win32::Foundation::{GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON, ICONINFO,
    MF_ENABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_RIGHTBUTTON, TrackPopupMenu, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONUP,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_USER, WNDCLASSEXW,
};
use windows::core::{BOOL, PCWSTR};

use crate::controller::{ComfortStatus, ControllerState, describe_status};
use crate::icon;
use crate::platform::windows::ddc::to_wide_null;
use crate::platform::{TrayController, TrayEvent};

const TRAY_CLASS_NAME: &str = "MonitorComfort.TrayWindow";
const TRAY_ICON_ID: u32 = 1;
const WM_TRAY_CALLBACK: u32 = WM_USER + 1;
const WM_TRAY_UPDATE: u32 = WM_USER + 2;

const CMD_STATUS: usize = 1001;
const CMD_SETTINGS: usize = 1002;
const CMD_PAUSE: usize = 1003;
const CMD_RESUME: usize = 1004;
const CMD_RESTORE: usize = 1005;
const CMD_QUIT: usize = 1006;

const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct TrayVisualState {
    status_text: String,
    tooltip: String,
    paused: bool,
}

impl Default for TrayVisualState {
    fn default() -> Self {
        Self {
            status_text: "Starting…".to_owned(),
            tooltip: "MonitorComfort".to_owned(),
            paused: false,
        }
    }
}

struct TrayThreadState {
    hwnd: HWND,
    tx: mpsc::UnboundedSender<TrayEvent>,
    shared: Arc<Mutex<TrayVisualState>>,
    active_icon: HICON,
    paused_icon: HICON,
    taskbar_created_msg: u32,
}

impl Drop for TrayThreadState {
    fn drop(&mut self) {
        if !self.active_icon.is_invalid() {
            // SAFETY: `active_icon` was created with `CreateIconIndirect`.
            let _ = unsafe { DestroyIcon(self.active_icon) };
        }
        if !self.paused_icon.is_invalid() {
            // SAFETY: `paused_icon` was created with `CreateIconIndirect`.
            let _ = unsafe { DestroyIcon(self.paused_icon) };
        }
    }
}

thread_local! {
    static CURRENT_TRAY: RefCell<Option<TrayThreadState>> = const { RefCell::new(None) };
}

/// Native Win32 `Shell_NotifyIconW` system tray controller running on its own message-pump thread.
pub struct WindowsTray {
    hwnd: Mutex<isize>,
    shared: Arc<Mutex<TrayVisualState>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WindowsTray {
    pub fn start() -> (Arc<Self>, mpsc::UnboundedReceiver<TrayEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Mutex::new(TrayVisualState::default()));
        let shared_worker = Arc::clone(&shared);
        let ready = Arc::new((Mutex::new(None::<isize>), Condvar::new()));
        let ready_worker = Arc::clone(&ready);

        let thread = thread::Builder::new()
            .name("windows-tray".to_owned())
            .spawn(move || run_tray_thread(tx, shared_worker, &ready_worker));

        let (hwnd, handle) = match thread {
            Ok(handle) => {
                let (lock, cvar) = &*ready;
                let guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let (guard, timeout) = cvar
                    .wait_timeout_while(guard, START_TIMEOUT, |slot| slot.is_none())
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if timeout.timed_out() {
                    warn!("Windows tray window did not initialize within 5s");
                }
                (guard.unwrap_or(0), Some(handle))
            }
            Err(err) => {
                warn!(error = %err, "Could not spawn Windows tray thread");
                (0, None)
            }
        };

        (
            Arc::new(Self {
                hwnd: Mutex::new(hwnd),
                shared,
                thread: Mutex::new(handle),
            }),
            rx,
        )
    }
}

impl TrayController for WindowsTray {
    fn update(&self, status: &ComfortStatus) {
        let text = describe_status(status);
        let paused = status.state == ControllerState::Paused;
        {
            let mut guard = self
                .shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.tooltip = format!("MonitorComfort — {text}");
            guard.status_text = text;
            guard.paused = paused;
        }
        let hwnd = *self
            .hwnd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if hwnd != 0 {
            // SAFETY: Posting our private `WM_TRAY_UPDATE` message to the tray window's thread.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(hwnd as *mut core::ffi::c_void)),
                    WM_TRAY_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
    }

    fn shutdown(&self) {
        let hwnd = {
            let mut guard = self
                .hwnd
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let h = *guard;
            *guard = 0;
            h
        };
        if hwnd != 0 {
            // SAFETY: Posting `WM_CLOSE` causes the tray thread to remove the icon and exit its loop.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(hwnd as *mut core::ffi::c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
        if let Some(handle) = self
            .thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let start = std::time::Instant::now();
            while !handle.is_finished() && start.elapsed() < STOP_TIMEOUT {
                thread::sleep(Duration::from_millis(20));
            }
            if handle.is_finished() {
                let _ = handle.join();
            } else {
                warn!("Windows tray thread did not stop within 5s");
            }
        }
    }
}

impl Drop for WindowsTray {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_tray_thread(
    tx: mpsc::UnboundedSender<TrayEvent>,
    shared: Arc<Mutex<TrayVisualState>>,
    ready: &(Mutex<Option<isize>>, Condvar),
) {
    // SAFETY: `GetModuleHandleW(None)` retrieves the current process module handle.
    let instance = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    let class_wide = to_wide_null(TRAY_CLASS_NAME);
    let taskbar_wide = to_wide_null("TaskbarCreated");
    // SAFETY: `taskbar_wide` is NUL-terminated UTF-16.
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(PCWSTR(taskbar_wide.as_ptr())) };

    let wc = WNDCLASSEXW {
        cbSize: u32::try_from(size_of::<WNDCLASSEXW>()).unwrap_or(0),
        lpfnWndProc: Some(tray_window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: PCWSTR(class_wide.as_ptr()),
        ..Default::default()
    };

    // SAFETY: `wc` is initialized with a valid window procedure and class name.
    if unsafe { RegisterClassExW(&raw const wc) } == 0 {
        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
        let err = unsafe { GetLastError().0 };
        warn!(win32_error = err, "Could not register tray window class");
        signal_ready(ready, 0);
        return;
    }

    // Top-level hidden window so Explorer's `TaskbarCreated` and Windows `WM_QUERYENDSESSION` arrive.
    // SAFETY: `class_wide` was registered above.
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
            warn!(error = %err, "Could not create tray window");
            // SAFETY: Unregistering class registered on this thread.
            let _ = unsafe {
                UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(HINSTANCE(instance.0)))
            };
            signal_ready(ready, 0);
            return;
        }
    };

    let active_icon = create_hicon_from_rgba(&icon::render_app_icon(32, false));
    let paused_icon = create_hicon_from_rgba(&icon::render_app_icon(32, true));

    let state = TrayThreadState {
        hwnd,
        tx,
        shared,
        active_icon,
        paused_icon,
        taskbar_created_msg,
    };
    add_or_update_notify_icon(&state, NIM_ADD);

    CURRENT_TRAY.with(|slot| {
        *slot.borrow_mut() = Some(state);
    });
    signal_ready(ready, hwnd.0 as isize);

    let mut msg = MSG::default();
    // SAFETY: Standard Win32 message pump for the tray window.
    while unsafe { GetMessageW(&raw mut msg, None, 0, 0) }.0 > 0 {
        // SAFETY: Translating and dispatching the retrieved message.
        let _ = unsafe { TranslateMessage(&raw const msg) };
        // SAFETY: Dispatching to `tray_window_proc`.
        let _ = unsafe { DispatchMessageW(&raw const msg) };
    }

    CURRENT_TRAY.with(|slot| {
        *slot.borrow_mut() = None;
    });
    // SAFETY: Window destroyed; unregistering class.
    let _ = unsafe { UnregisterClassW(PCWSTR(class_wide.as_ptr()), Some(HINSTANCE(instance.0))) };
}

fn signal_ready(ready: &(Mutex<Option<isize>>, Condvar), hwnd: isize) {
    let (lock, cvar) = ready;
    *lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd);
    cvar.notify_all();
}

unsafe extern "system" fn tray_window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let handled = std::panic::catch_unwind(|| try_handle_tray_message(hwnd, msg, wparam, lparam));
    match handled {
        Ok(Some(res)) => res,
        Ok(None) => {
            // SAFETY: Delegating unhandled messages to `DefWindowProcW`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        Err(_) => {
            error!(message = msg, "Panic inside tray window procedure");
            // SAFETY: Avoiding unwinding across FFI boundary.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

fn try_handle_tray_message(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> Option<LRESULT> {
    CURRENT_TRAY.with(|slot| {
        let guard = slot.borrow();
        let state = guard.as_ref()?;

        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            add_or_update_notify_icon(state, NIM_ADD);
            return Some(LRESULT(0));
        }

        match msg {
            WM_TRAY_UPDATE => {
                add_or_update_notify_icon(state, NIM_MODIFY);
                Some(LRESULT(0))
            }
            WM_TRAY_CALLBACK => {
                let mouse_msg = u32::try_from(lparam.0 & 0xFFFF).unwrap_or(0);
                match mouse_msg {
                    WM_LBUTTONUP => {
                        let _ = state.tx.send(TrayEvent::OpenSettings);
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        show_context_menu(state);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_COMMAND => {
                let cmd = wparam.0 & 0xFFFF;
                match cmd {
                    CMD_SETTINGS => {
                        let _ = state.tx.send(TrayEvent::OpenSettings);
                    }
                    CMD_PAUSE => {
                        let _ = state.tx.send(TrayEvent::PauseOneHour);
                    }
                    CMD_RESUME => {
                        let _ = state.tx.send(TrayEvent::Resume);
                    }
                    CMD_RESTORE => {
                        let _ = state.tx.send(TrayEvent::RestoreOriginals);
                    }
                    CMD_QUIT => {
                        let _ = state.tx.send(TrayEvent::Quit);
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_QUERYENDSESSION => Some(LRESULT(1)),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    let _ = state.tx.send(TrayEvent::Quit);
                }
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                delete_notify_icon(hwnd);
                // SAFETY: `hwnd` belongs to this thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                Some(LRESULT(0))
            }
            WM_DESTROY => {
                delete_notify_icon(hwnd);
                // SAFETY: Ends the tray message loop cleanly.
                unsafe { PostQuitMessage(0) };
                Some(LRESULT(0))
            }
            _ => None,
        }
    })
}

fn add_or_update_notify_icon(
    state: &TrayThreadState,
    action: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE,
) {
    let visual = state
        .shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    let mut data = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: state.hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: if visual.paused {
            state.paused_icon
        } else {
            state.active_icon
        },
        ..Default::default()
    };

    let tip_wide = to_wide_null(&visual.tooltip);
    let copy_len = tip_wide.len().min(data.szTip.len());
    data.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);
    if let Some(last) = data.szTip.last_mut() {
        *last = 0;
    }

    // SAFETY: `data` has `cbSize` set and valid `hWnd` and `hIcon`.
    let ok = unsafe { Shell_NotifyIconW(action, &raw const data) }.as_bool();
    if !ok && action == NIM_MODIFY {
        // Icon may have been dropped after an Explorer restart; try re-adding.
        // SAFETY: Re-adding tray icon with valid `NOTIFYICONDATAW`.
        let _ = unsafe { Shell_NotifyIconW(NIM_ADD, &raw const data) };
    }
}

fn delete_notify_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: u32::try_from(size_of::<NOTIFYICONDATAW>()).unwrap_or(0),
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    // SAFETY: Removing the icon registered for `hwnd` and `TRAY_ICON_ID`.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &raw const data) };
}

fn show_context_menu(state: &TrayThreadState) {
    let visual = state
        .shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();

    // SAFETY: Creating a popup menu owned by this thread and destroyed below.
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };

    append_menu_item(menu, CMD_STATUS, &visual.status_text, false);
    // SAFETY: Appending a visual separator.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
    append_menu_item(menu, CMD_SETTINGS, "Settings", true);
    append_menu_item(menu, CMD_PAUSE, "Pause for 1 hour", !visual.paused);
    append_menu_item(menu, CMD_RESUME, "Resume", visual.paused);
    append_menu_item(menu, CMD_RESTORE, "Restore original monitor settings", true);
    // SAFETY: Appending a visual separator.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
    append_menu_item(menu, CMD_QUIT, "Quit", true);

    let mut pt = POINT::default();
    // SAFETY: Retrieving cursor coordinates for menu placement.
    let _ = unsafe { GetCursorPos(&raw mut pt) };
    // Per MSDN, the owner window must be foreground before `TrackPopupMenu` so clicking outside dismisses it.
    // SAFETY: Bringing the hidden tray window to foreground for popup menu dismissal semantics.
    let _ = unsafe { SetForegroundWindow(state.hwnd) };
    // SAFETY: Showing the popup menu synchronously; selected command posts `WM_COMMAND`.
    let _ = unsafe {
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            Some(0),
            state.hwnd,
            None,
        )
    };
    // SAFETY: Destroying the temporary popup menu.
    let _ = unsafe { DestroyMenu(menu) };
}

fn append_menu_item(
    menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
    id: usize,
    label: &str,
    enabled: bool,
) {
    let wide = to_wide_null(label);
    let flags = MF_STRING | if enabled { MF_ENABLED } else { MF_GRAYED };
    // SAFETY: `wide` is NUL-terminated UTF-16 and `menu` is a live `HMENU`.
    let _ = unsafe { AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr())) };
}

fn create_hicon_from_rgba(image: &icon::RgbaImage) -> HICON {
    let width = i32::try_from(image.width).unwrap_or(32);
    let height = i32::try_from(image.height).unwrap_or(32);
    let bgra = image.to_bgra8();

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
            biWidth: width,
            // Negative height creates a top-down DIB matching `RgbaImage` row order.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr = std::ptr::null_mut();
    // SAFETY: Creating a 32-bit top-down DIB section to receive the BGRA pixel buffer.
    let Ok(color_bmp) = (unsafe {
        CreateDIBSection(
            None,
            &raw const bmi,
            DIB_RGB_COLORS,
            &raw mut bits_ptr,
            None,
            0,
        )
    }) else {
        return HICON::default();
    };
    if bits_ptr.is_null() {
        // SAFETY: Releasing DIB section on unexpected null pixel pointer.
        let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
        return HICON::default();
    }

    // SAFETY: `bits_ptr` points to `width * height * 4` writable bytes allocated by `CreateDIBSection`.
    unsafe {
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), bits_ptr.cast::<u8>(), bgra.len());
    }

    // Monochrome mask bitmap (all zeroes -> alpha channel from `color_bmp` controls transparency).
    // SAFETY: Creating a 1-bpp mask bitmap of matching dimensions.
    let mask_bmp = unsafe { CreateBitmap(width, height, 1, 1, None) };
    let icon_info = ICONINFO {
        fIcon: BOOL(1),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };

    // SAFETY: Creating an `HICON` from the color and mask bitmaps.
    let hicon = unsafe { CreateIconIndirect(&raw const icon_info) }.unwrap_or_default();
    // SAFETY: `CreateIconIndirect` copies both bitmaps, so we free the temporary GDI objects now.
    let _ = unsafe { DeleteObject(HGDIOBJ(color_bmp.0)) };
    // SAFETY: Freeing the temporary monochrome mask bitmap.
    let _ = unsafe { DeleteObject(HGDIOBJ(mask_bmp.0)) };
    hicon
}
