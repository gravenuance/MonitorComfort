use std::time::Duration;

use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::screensaver;
use zbus::Connection;

use crate::platform::IdleBackend;

const DBUS_TIMEOUT: Duration = Duration::from_secs(2);

/// Reads user idle time on Linux via GNOME Mutter `IdleMonitor`, falling back to
/// `org.freedesktop.ScreenSaver` and X11 `MIT-SCREEN-SAVER`.
pub struct LinuxIdleBackend;

impl LinuxIdleBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LinuxIdleBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl IdleBackend for LinuxIdleBackend {
    fn idle_duration(&self) -> Option<Duration> {
        if let Some(duration) = query_dbus_idle() {
            return Some(duration);
        }
        query_x11_idle()
    }
}

fn query_dbus_idle() -> Option<Duration> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let conn = tokio::time::timeout(DBUS_TIMEOUT, Connection::session())
            .await
            .ok()?
            .ok()?;

        // Prefer GNOME Mutter IdleMonitor (works natively on Ubuntu Wayland and X11).
        if let Ok(Ok(reply)) = tokio::time::timeout(
            DBUS_TIMEOUT,
            conn.call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            ),
        )
        .await
            && let Ok(millis) = reply.body().deserialize::<u64>()
        {
            return Some(Duration::from_millis(millis));
        }

        // Fallback: freedesktop ScreenSaver (returns idle time in seconds).
        if let Ok(Ok(reply)) = tokio::time::timeout(
            DBUS_TIMEOUT,
            conn.call_method(
                Some("org.freedesktop.ScreenSaver"),
                "/org/freedesktop/ScreenSaver",
                Some("org.freedesktop.ScreenSaver"),
                "GetSessionIdleTime",
                &(),
            ),
        )
        .await
            && let Ok(seconds) = reply.body().deserialize::<u32>()
        {
            return Some(Duration::from_secs(u64::from(seconds)));
        }

        None
    })
}

fn query_x11_idle() -> Option<Duration> {
    let (conn, screen_num) = x11rb::connect(None).ok()?;
    let screen = conn.setup().roots.get(screen_num)?;
    let reply = screensaver::query_info(&conn, screen.root)
        .ok()?
        .reply()
        .ok()?;
    Some(Duration::from_millis(u64::from(reply.ms_since_user_input)))
}
