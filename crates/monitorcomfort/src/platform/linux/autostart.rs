use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::info;

use crate::platform::AutostartBackend;
use crate::platform::linux_protocol::{
    is_linux_dev_build_path, render_autostart_desktop_entry, resolve_xdg_autostart_path,
};

const DESKTOP_FILE_NAME: &str = "monitorcomfort.desktop";

/// Manages the XDG autostart `.desktop` entry (`~/.config/autostart/monitorcomfort.desktop`).
pub struct LinuxAutostartBackend;

impl LinuxAutostartBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LinuxAutostartBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AutostartBackend for LinuxAutostartBackend {
    fn apply(&self, enabled: bool) -> Result<(), String> {
        let desktop_path = autostart_file_path()
            .ok_or_else(|| "could not determine XDG autostart directory".to_owned())?;

        if enabled {
            let exe = env::current_exe()
                .map_err(|err| format!("could not determine executable path: {err}"))?;
            let exe_str = exe.to_string_lossy();
            if is_linux_dev_build_path(&exe_str) {
                info!(
                    path = %exe_str,
                    "Skipping autostart registration for development build"
                );
                return Ok(());
            }

            if let Some(parent) = desktop_path.parent() {
                // `~/.config/autostart` is a shared XDG directory (often symlinked in dotfiles),
                // so avoid tightening its directory mode; the `.desktop` entry itself is 0600.
                fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "could not create autostart directory {}: {err}",
                        parent.display()
                    )
                })?;
            }

            let content = render_autostart_desktop_entry(&exe_str)?;
            write_atomic_private(&desktop_path, content.as_bytes())
                .map_err(|err| format!("could not write {}: {err}", desktop_path.display()))
        } else {
            match fs::remove_file(&desktop_path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!(
                    "could not remove {}: {err}",
                    desktop_path.display()
                )),
            }
        }
    }
}

fn autostart_file_path() -> Option<PathBuf> {
    let xdg = env::var("XDG_CONFIG_HOME").ok();
    let home = env::var("HOME").ok();
    resolve_xdg_autostart_path(xdg.as_deref(), home.as_deref(), DESKTOP_FILE_NAME)
}

fn write_atomic_private(dest: &PathBuf, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    for _ in 0..16 {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let mut temp = dest.as_os_str().to_os_string();
        temp.push(format!(".{pid}.{seq}.tmp"));
        let temp_path = PathBuf::from(temp);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp_path)
        {
            Ok(mut file) => {
                if let Err(err) = file.write_all(bytes).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                if let Err(err) = fs::rename(&temp_path, dest) {
                    let _ = fs::remove_file(&temp_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate temporary autostart file",
    ))
}
