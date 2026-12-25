use std::env;
use std::fs;

use monitorcomfort_core::context::{FullscreenCandidate, FullscreenRule, PixelRect};
use tracing::debug;
use x11rb::connection::Connection;
use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};

use crate::platform::linux_protocol::{
    DesktopSessionKind, GNOME_WAYLAND_FULLSCREEN_NOTICE, OTHER_WAYLAND_FULLSCREEN_NOTICE,
    detect_desktop_session,
};
use crate::platform::{FullscreenBackend, FullscreenDetection, FullscreenWindow};

/// Linux full-screen detector: uses X11 EWMH + RandR on X11 sessions and reports
/// a clear unavailable notice on GNOME Wayland.
pub struct LinuxFullscreenBackend {
    session: DesktopSessionKind,
}

impl LinuxFullscreenBackend {
    pub fn new() -> Self {
        let session_type = env::var("XDG_SESSION_TYPE").ok();
        let current_desktop = env::var("XDG_CURRENT_DESKTOP").ok();
        let has_display = env::var_os("DISPLAY").is_some();
        let session = detect_desktop_session(
            session_type.as_deref(),
            current_desktop.as_deref(),
            has_display,
        );
        Self { session }
    }
}

impl Default for LinuxFullscreenBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FullscreenBackend for LinuxFullscreenBackend {
    fn detect(&self) -> FullscreenDetection {
        match self.session {
            DesktopSessionKind::GnomeWayland => {
                FullscreenDetection::Unavailable(GNOME_WAYLAND_FULLSCREEN_NOTICE.to_owned())
            }
            DesktopSessionKind::OtherWayland => {
                FullscreenDetection::Unavailable(OTHER_WAYLAND_FULLSCREEN_NOTICE.to_owned())
            }
            DesktopSessionKind::Unknown => FullscreenDetection::None,
            DesktopSessionKind::X11 => detect_x11_fullscreen(),
        }
    }

    fn availability_notice(&self) -> Option<String> {
        match self.session {
            DesktopSessionKind::GnomeWayland => Some(GNOME_WAYLAND_FULLSCREEN_NOTICE.to_owned()),
            DesktopSessionKind::OtherWayland => Some(OTHER_WAYLAND_FULLSCREEN_NOTICE.to_owned()),
            DesktopSessionKind::X11 | DesktopSessionKind::Unknown => None,
        }
    }
}

fn detect_x11_fullscreen() -> FullscreenDetection {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return FullscreenDetection::None;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return FullscreenDetection::None;
    };
    let root = screen.root;

    let Ok(active_atom) = intern_atom(&conn, b"_NET_ACTIVE_WINDOW") else {
        return FullscreenDetection::None;
    };
    let Ok(wm_state_atom) = intern_atom(&conn, b"_NET_WM_STATE") else {
        return FullscreenDetection::None;
    };
    let Ok(fullscreen_atom) = intern_atom(&conn, b"_NET_WM_STATE_FULLSCREEN") else {
        return FullscreenDetection::None;
    };
    let Ok(pid_atom) = intern_atom(&conn, b"_NET_WM_PID") else {
        return FullscreenDetection::None;
    };

    let Some(active_win) = read_window_property(&conn, root, active_atom) else {
        return FullscreenDetection::None;
    };
    if active_win == 0 || active_win == root {
        return FullscreenDetection::None;
    }

    let Some(bounds) = window_root_bounds(&conn, root, active_win) else {
        return FullscreenDetection::None;
    };

    let has_fs_state = read_atom_list_property(&conn, active_win, wm_state_atom)
        .is_some_and(|atoms| atoms.contains(&fullscreen_atom));

    let outputs = query_randr_outputs(&conn, root, screen);
    let (device_name, monitor_rect) = match_output(&outputs, bounds).unwrap_or_else(|| {
        (
            "X11".to_owned(),
            PixelRect::new(
                0,
                0,
                i32::from(screen.width_in_pixels),
                i32::from(screen.height_in_pixels),
            ),
        )
    });

    let window_class = read_wm_class(&conn, active_win).unwrap_or_default();
    let candidate = FullscreenCandidate {
        window: bounds,
        monitor: monitor_rect,
        window_class: window_class.clone(),
        visible: true,
        cloaked: false,
        extended_style: 0,
        on_primary_monitor: false,
        shell_reports_fullscreen: has_fs_state,
    };

    let is_fullscreen = has_fs_state || FullscreenRule::is_fullscreen(&candidate);
    if !is_fullscreen {
        return FullscreenDetection::None;
    }

    let process_name = read_cardinal_property(&conn, active_win, pid_atom)
        .and_then(process_name_from_pid)
        .unwrap_or_default();

    debug!(
        device = %device_name,
        window_class = %window_class,
        process_name = %process_name,
        "Detected X11 full-screen window"
    );

    FullscreenDetection::Active(FullscreenWindow {
        device_name,
        window_class,
        process_name,
        bounds,
    })
}

fn intern_atom<C: Connection>(conn: &C, name: &[u8]) -> Result<Atom, ()> {
    let reply = conn
        .intern_atom(false, name)
        .map_err(|_| ())?
        .reply()
        .map_err(|_| ())?;
    Ok(reply.atom)
}

fn read_window_property<C: Connection>(conn: &C, win: Window, property: Atom) -> Option<Window> {
    let reply = conn
        .get_property(false, win, property, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply.value32()?.next()
}

fn read_atom_list_property<C: Connection>(
    conn: &C,
    win: Window,
    property: Atom,
) -> Option<Vec<Atom>> {
    let reply = conn
        .get_property(false, win, property, AtomEnum::ATOM, 0, 32)
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value32()?.collect())
}

fn read_cardinal_property<C: Connection>(conn: &C, win: Window, property: Atom) -> Option<u32> {
    let reply = conn
        .get_property(false, win, property, AtomEnum::CARDINAL, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply.value32()?.next()
}

fn read_wm_class<C: Connection>(conn: &C, win: Window) -> Option<String> {
    let reply = conn
        .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)
        .ok()?
        .reply()
        .ok()?;
    if reply.value.is_empty() {
        return None;
    }
    let parts: Vec<&str> = reply
        .value
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok())
        .collect();
    parts.last().or(parts.first()).map(|s| (*s).to_owned())
}

fn window_root_bounds<C: Connection>(conn: &C, root: Window, win: Window) -> Option<PixelRect> {
    let geom = conn.get_geometry(win).ok()?.reply().ok()?;
    let translated = conn
        .translate_coordinates(win, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let left = i32::from(translated.dst_x);
    let top = i32::from(translated.dst_y);
    let width = i32::from(geom.width);
    let height = i32::from(geom.height);
    Some(PixelRect::new(left, top, left + width, top + height))
}

fn query_randr_outputs<C: Connection>(
    conn: &C,
    root: Window,
    screen: &x11rb::protocol::xproto::Screen,
) -> Vec<(String, PixelRect)> {
    let Ok(res_cookie) = conn.randr_get_screen_resources_current(root) else {
        return Vec::new();
    };
    let Ok(res) = res_cookie.reply() else {
        return Vec::new();
    };

    let mut outputs = Vec::new();
    for output in res.outputs {
        let Ok(info_cookie) = conn.randr_get_output_info(output, res.config_timestamp) else {
            continue;
        };
        let Ok(info) = info_cookie.reply() else {
            continue;
        };
        if info.crtc == 0 {
            continue;
        }
        let Ok(crtc_cookie) = conn.randr_get_crtc_info(info.crtc, res.config_timestamp) else {
            continue;
        };
        let Ok(crtc) = crtc_cookie.reply() else {
            continue;
        };
        let name = String::from_utf8_lossy(&info.name).into_owned();
        let left = i32::from(crtc.x);
        let top = i32::from(crtc.y);
        let rect = PixelRect::new(
            left,
            top,
            left + i32::from(crtc.width),
            top + i32::from(crtc.height),
        );
        outputs.push((name, rect));
    }

    if outputs.is_empty() {
        outputs.push((
            "X11".to_owned(),
            PixelRect::new(
                0,
                0,
                i32::from(screen.width_in_pixels),
                i32::from(screen.height_in_pixels),
            ),
        ));
    }

    outputs
}

fn match_output(outputs: &[(String, PixelRect)], window: PixelRect) -> Option<(String, PixelRect)> {
    let cx = i64::from(window.left) + i64::from(window.right);
    let cy = i64::from(window.top) + i64::from(window.bottom);
    let center_x = (cx / 2) as i32;
    let center_y = (cy / 2) as i32;

    outputs
        .iter()
        .find(|(_, rect)| {
            center_x >= rect.left
                && center_x < rect.right
                && center_y >= rect.top
                && center_y < rect.bottom
        })
        .or_else(|| outputs.first())
        .cloned()
}

fn process_name_from_pid(pid: u32) -> Option<String> {
    let comm = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = comm.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}
