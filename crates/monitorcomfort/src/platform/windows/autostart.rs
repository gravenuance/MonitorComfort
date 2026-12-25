use std::path::Path;

use tracing::{info, warn};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegQueryValueExW,
    RegSetValueExW,
};
use windows::core::PCWSTR;

use crate::platform::AutostartBackend;
use crate::platform::windows::ddc::{to_wide_null, utf16_z_to_string};

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "MonitorComfort";

/// Registers or removes `MonitorComfort` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub struct WindowsAutostartBackend;

impl WindowsAutostartBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for WindowsAutostartBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl AutostartBackend for WindowsAutostartBackend {
    fn apply(&self, enabled: bool) -> Result<(), String> {
        let Ok(exe_path) = std::env::current_exe() else {
            warn!("Could not determine executable path; skipping autostart update");
            return Ok(());
        };
        if is_development_build(&exe_path) {
            info!(
                path = %exe_path.display(),
                "Not changing start-with-Windows from a development build"
            );
            return Ok(());
        }

        let wide_key = to_wide_null(RUN_KEY_PATH);
        let mut hkey = HKEY::default();
        // SAFETY: `wide_key` is NUL-terminated UTF-16 and `hkey` receives the opened/created key.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide_key.as_ptr()),
                Some(0),
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &raw mut hkey,
                None,
            )
        };
        if status != ERROR_SUCCESS {
            let msg = format!("Could not open Run registry key (Win32 error {})", status.0);
            warn!("{msg}");
            return Err(msg);
        }

        let result = apply_to_key(hkey, &exe_path, enabled);
        // SAFETY: `hkey` was opened by `RegCreateKeyExW` above and is closed once here.
        let _ = unsafe { RegCloseKey(hkey) };
        result
    }
}

fn apply_to_key(hkey: HKEY, exe_path: &Path, enabled: bool) -> Result<(), String> {
    let existing = read_string_value(hkey, VALUE_NAME);
    let command = format!("\"{}\"", exe_path.display());

    if enabled {
        if existing
            .as_deref()
            .is_some_and(|cur| cur.eq_ignore_ascii_case(&command))
        {
            return Ok(());
        }
        let wide_name = to_wide_null(VALUE_NAME);
        let wide_cmd = to_wide_null(&command);
        let byte_slice: &[u8] =
            // SAFETY: `wide_cmd` is a contiguous `Vec<u16>` whose byte representation is valid for `REG_SZ`.
            unsafe { std::slice::from_raw_parts(wide_cmd.as_ptr().cast::<u8>(), wide_cmd.len() * 2) };
        // SAFETY: `hkey` is open with `KEY_SET_VALUE` and `wide_name` is NUL-terminated UTF-16.
        let status = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR(wide_name.as_ptr()),
                Some(0),
                REG_SZ,
                Some(byte_slice),
            )
        };
        if status != ERROR_SUCCESS {
            let msg = format!(
                "Could not enable start-with-Windows (Win32 error {})",
                status.0
            );
            warn!("{msg}");
            return Err(msg);
        }
        info!(path = %exe_path.display(), "Start with Windows enabled");
    } else if existing.is_some() {
        let wide_name = to_wide_null(VALUE_NAME);
        // SAFETY: `hkey` is open with `KEY_SET_VALUE` and `wide_name` is NUL-terminated UTF-16.
        let status = unsafe { RegDeleteValueW(hkey, PCWSTR(wide_name.as_ptr())) };
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            let msg = format!(
                "Could not disable start-with-Windows (Win32 error {})",
                status.0
            );
            warn!("{msg}");
            return Err(msg);
        }
        info!("Start with Windows disabled");
    }

    Ok(())
}

fn read_string_value(hkey: HKEY, name: &str) -> Option<String> {
    let wide_name = to_wide_null(name);
    let mut value_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0_u32;

    // SAFETY: Querying size of a `REG_SZ` value on an open key.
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
    if status != ERROR_SUCCESS || value_type != REG_SZ || byte_len == 0 || byte_len > 65_536 {
        return None;
    }

    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0_u16; u16_len];
    let mut actual_bytes = byte_len;
    // SAFETY: `buf` has at least `actual_bytes` writable bytes.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide_name.as_ptr()),
            None,
            Some(&raw mut value_type),
            Some(buf.as_mut_ptr().cast::<u8>()),
            Some(&raw mut actual_bytes),
        )
    };
    if status != ERROR_SUCCESS || value_type != REG_SZ {
        return None;
    }
    Some(utf16_z_to_string(&buf))
}

/// Returns `true` when running from a cargo build directory (`\target\debug\` or `\target\release\`)
/// or a `.NET` `\bin\` directory, so dev runs never overwrite the user's installed Run entry.
pub(crate) fn is_development_build(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.contains(r"\target\debug\")
        || lower.contains(r"\target\release\")
        || lower.contains(r"\bin\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_development_build_paths() {
        assert!(is_development_build(Path::new(
            r"C:\Projects\MonitorComfort\target\debug\MonitorComfort.exe"
        )));
        assert!(is_development_build(Path::new(
            r"C:\Projects\MonitorComfort\target\release\MonitorComfort.exe"
        )));
        assert!(!is_development_build(Path::new(
            r"C:\Tools\MonitorComfort\MonitorComfort.exe"
        )));
        assert!(!is_development_build(Path::new(
            r"C:\Projects\MonitorComfort\publish\MonitorComfort.exe"
        )));
    }
}
