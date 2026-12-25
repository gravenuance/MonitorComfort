use std::env;
use std::fs;
use std::path::PathBuf;

use tracing::info;

use crate::platform::AutostartBackend;
use crate::platform::linux_protocol::{is_linux_dev_build_path, render_autostart_desktop_entry};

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

        if !enabled {
            match fs::remove_file(&desktop_path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(format!(
                    "could not remove {}: {err}",
                    desktop_path.display()
                )),
            }
        } else {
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
                fs::create_dir_all(parent).map_err(|err| {
                    format!(
                        "could not create autostart directory {}: {err}",
                        parent.display()
                    )
                })?;
            }

            let content = render_autostart_desktop_entry(&exe_str);
            fs::write(&desktop_path, content)
                .map_err(|err| format!("could not write {}: {err}", desktop_path.display()))
        }
    }
}

fn autostart_file_path() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("autostart").join(DESKTOP_FILE_NAME));
    }
    let home = env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("autostart")
            .join(DESKTOP_FILE_NAME),
    )
}
