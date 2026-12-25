use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use monitorcomfort_core::monitors::{
    Capabilities, MonitorIdentity, MonitorSupport, MonitorSupportRules, VcpCode,
};
use tracing::{debug, info, warn};
use windows::Win32::Devices::Display::{
    CapabilitiesRequestAndCapabilitiesReply, DestroyPhysicalMonitor, GetCapabilitiesStringLength,
    GetNumberOfPhysicalMonitorsFromHMONITOR, GetPhysicalMonitorsFromHMONITOR,
    GetVCPFeatureAndVCPFeatureReply, PHYSICAL_MONITOR, SetVCPFeature,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HANDLE, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICEW, EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR,
    MONITORINFOEXW,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_BINARY, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::UI::WindowsAndMessaging::EDD_GET_DEVICE_INTERFACE_NAME;
use windows::core::{BOOL, PCWSTR};

use crate::platform::{MonitorBackend, MonitorHandle, MonitorName};

const WRITE_ATTEMPTS: usize = 3;
// MCCS asks hosts to leave at least 50 ms between commands to the same monitor.
const COMMAND_SPACING: Duration = Duration::from_millis(50);

/// One physical monitor reachable over DDC/CI via `dxva2`.
pub struct WindowsMonitorHandle {
    handle: Mutex<HANDLE>,
    id: String,
    name: String,
    device_name: String,
}

// SAFETY: Win32 physical monitor handles are opaque kernel/GDI handles that may be used from any
// thread; every access to the handle is serialized through `self.handle: Mutex<HANDLE>`.
unsafe impl Send for WindowsMonitorHandle {}
// SAFETY: All handle operations lock `self.handle`, preventing concurrent DDC/CI calls on one handle.
unsafe impl Sync for WindowsMonitorHandle {}

impl WindowsMonitorHandle {
    fn new(handle: HANDLE, id: String, name: String, device_name: String) -> Self {
        Self {
            handle: Mutex::new(handle),
            id,
            name,
            device_name,
        }
    }
}

impl MonitorHandle for WindowsMonitorHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn read_capabilities(&self) -> Option<String> {
        let handle = *self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if handle.is_invalid() {
            return None;
        }

        let mut length = 0_u32;
        // SAFETY: `handle` is a valid physical monitor handle protected by `self.handle`.
        if unsafe { GetCapabilitiesStringLength(handle, &raw mut length) } == 0 || length == 0 {
            return None;
        }

        let mut buffer = vec![0_u8; length as usize];
        // SAFETY: `buffer` has `length` writable bytes for `CapabilitiesRequestAndCapabilitiesReply`.
        if unsafe { CapabilitiesRequestAndCapabilitiesReply(handle, &mut buffer) } == 0 {
            return None;
        }

        let end = buffer.iter().position(|&b| b == 0).unwrap_or(buffer.len());
        Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
    }

    fn read_vcp(&self, code: VcpCode) -> Option<i32> {
        let handle = *self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if handle.is_invalid() {
            return None;
        }

        let mut current = 0_u32;
        let mut maximum = 0_u32;
        // SAFETY: `handle` is a live physical monitor handle serialized by `self.handle`.
        let ok = unsafe {
            GetVCPFeatureAndVCPFeatureReply(
                handle,
                code as u8,
                None,
                &raw mut current,
                Some(&raw mut maximum),
            )
        };
        if ok != 0 {
            i32::try_from(current).ok()
        } else {
            None
        }
    }

    fn write_vcp(&self, code: VcpCode, value: i32) -> Result<(), String> {
        let Ok(raw_value) = u32::try_from(value) else {
            return Err(format!("invalid negative VCP value {value}"));
        };
        let handle = *self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if handle.is_invalid() {
            return Err("monitor handle is closed".to_owned());
        }

        let mut last_error = 0_u32;
        for attempt in 0..WRITE_ATTEMPTS {
            if attempt > 0 {
                let factor = u32::try_from(attempt + 1).unwrap_or(2);
                thread::sleep(COMMAND_SPACING * factor);
            }

            // SAFETY: `handle` is a valid physical monitor handle serialized by `self.handle`.
            if unsafe { SetVCPFeature(handle, code as u8, raw_value) } != 0 {
                return Ok(());
            }

            // SAFETY: `GetLastError` reads the calling thread's last Win32 error code.
            last_error = unsafe { GetLastError().0 };
        }

        Err(format!("Win32 error {last_error}"))
    }
}

impl Drop for WindowsMonitorHandle {
    fn drop(&mut self) {
        let mut handle = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !handle.is_invalid() {
            // SAFETY: `handle` was obtained from `GetPhysicalMonitorsFromHMONITOR` and is released once.
            let _ = unsafe { DestroyPhysicalMonitor(*handle) };
            *handle = HANDLE::default();
        }
    }
}

/// Windows DDC/CI monitor backend using `dxva2` and EDID registry lookup.
pub struct WindowsMonitorBackend {
    capabilities: Mutex<HashMap<String, Capabilities>>,
    identities: Mutex<HashMap<String, (String, String)>>,
    names: Mutex<Option<Vec<MonitorName>>>,
}

impl WindowsMonitorBackend {
    pub fn new() -> Self {
        Self {
            capabilities: Mutex::new(HashMap::new()),
            identities: Mutex::new(HashMap::new()),
            names: Mutex::new(None),
        }
    }

    fn scan(&self, mut handles: Option<&mut Vec<Box<dyn MonitorHandle>>>) -> Vec<MonitorName> {
        let mut names = Vec::new();
        for hmonitor in display_monitor_handles() {
            self.add_physical_monitors(hmonitor, &mut names, handles.as_deref_mut());
        }
        *self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(names.clone());
        names
    }

    fn add_physical_monitors(
        &self,
        hmonitor: HMONITOR,
        names: &mut Vec<MonitorName>,
        mut handles: Option<&mut Vec<Box<dyn MonitorHandle>>>,
    ) {
        let Some((device_name, _rect)) = monitor_info(hmonitor) else {
            return;
        };

        let mut count = 0_u32;
        // SAFETY: `hmonitor` was returned by `EnumDisplayMonitors`.
        if unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(hmonitor, &raw mut count) }.is_err()
            || count == 0
        {
            return;
        }

        let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
        if handles.is_some() {
            // SAFETY: `physical` has length `count`, matching `GetNumberOfPhysicalMonitorsFromHMONITOR`.
            if unsafe { GetPhysicalMonitorsFromHMONITOR(hmonitor, &mut physical) }.is_err() {
                return;
            }
        }

        for (index, item) in physical.into_iter().enumerate() {
            let idx_u32 = u32::try_from(index).unwrap_or(u32::MAX);
            let (mut id, name) = self.identify(&device_name, idx_u32);
            if names.iter().any(|m| m.id.eq_ignore_ascii_case(&id)) {
                id = format!("{id}-{}", names.len());
            }

            names.push(MonitorName {
                id: id.clone(),
                name: name.clone(),
            });
            if let Some(out) = handles.as_deref_mut() {
                out.push(Box::new(WindowsMonitorHandle::new(
                    item.hPhysicalMonitor,
                    id,
                    name,
                    device_name.clone(),
                )));
            }
        }
    }

    fn identify(&self, device_name: &str, index: u32) -> (String, String) {
        let wide_device = to_wide_null(device_name);
        let mut display = DISPLAY_DEVICEW {
            cb: u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(0),
            ..Default::default()
        };

        // SAFETY: `wide_device` is NUL-terminated UTF-16 and `display.cb` is initialized.
        let ok = unsafe {
            EnumDisplayDevicesW(
                PCWSTR(wide_device.as_ptr()),
                index,
                &raw mut display,
                EDD_GET_DEVICE_INTERFACE_NAME,
            )
        };
        if ok.as_bool() {
            let path = utf16_z_to_string(&display.DeviceID);
            let key = path.to_ascii_lowercase();
            if let Some(known) = self
                .identities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&key)
                .cloned()
            {
                return known;
            }

            if let Some((hardware_id, instance_id)) =
                MonitorIdentity::parse_device_interface(Some(&path))
            {
                let name = read_edid_name(&hardware_id, &instance_id)
                    .unwrap_or_else(|| hardware_id.clone());
                let entry = (hardware_id, name);
                self.identities
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(key, entry.clone());
                return entry;
            }
        }

        warn!(device_name, "Could not identify monitor; using device name");
        let fallback_id = device_name.trim_start_matches(['\\', '.']).to_owned();
        (fallback_id, device_name.to_owned())
    }

    fn capabilities_of(&self, monitor: &dyn MonitorHandle) -> Capabilities {
        let key = monitor.id().to_ascii_lowercase();
        if let Some(cached) = self
            .capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .cloned()
        {
            return cached;
        }

        let text = monitor.read_capabilities();
        let Some(text) = text else {
            debug!(
                monitor_id = monitor.id(),
                name = monitor.name(),
                "Monitor returned no DDC/CI capabilities; will retry"
            );
            return Capabilities::none();
        };

        info!(
            monitor_id = monitor.id(),
            name = monitor.name(),
            capabilities = %text,
            "Read monitor DDC/CI capabilities"
        );
        let parsed = Capabilities::parse(Some(&text));
        self.capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, parsed.clone());
        parsed
    }
}

impl Default for WindowsMonitorBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorBackend for WindowsMonitorBackend {
    fn topology(&self) -> String {
        let mut out = String::new();
        for hmonitor in display_monitor_handles() {
            let Some((device_name, rect)) = monitor_info(hmonitor) else {
                continue;
            };
            let _ = write!(
                out,
                "{device_name} {},{},{},{}",
                rect.left, rect.top, rect.right, rect.bottom
            );
            let wide_device = to_wide_null(&device_name);
            let mut index = 0_u32;
            loop {
                let mut display = DISPLAY_DEVICEW {
                    cb: u32::try_from(size_of::<DISPLAY_DEVICEW>()).unwrap_or(0),
                    ..Default::default()
                };
                // SAFETY: `wide_device` is NUL-terminated UTF-16 and `display.cb` is set.
                let ok = unsafe {
                    EnumDisplayDevicesW(
                        PCWSTR(wide_device.as_ptr()),
                        index,
                        &raw mut display,
                        EDD_GET_DEVICE_INTERFACE_NAME,
                    )
                };
                if !ok.as_bool() {
                    break;
                }
                out.push(' ');
                out.push_str(&utf16_z_to_string(&display.DeviceID));
                index = index.saturating_add(1);
            }
            out.push(';');
        }
        out
    }

    fn enumerate(&self) -> Vec<Box<dyn MonitorHandle>> {
        let mut handles = Vec::new();
        self.scan(Some(&mut handles));
        handles
    }

    fn names(&self) -> Vec<MonitorName> {
        if let Some(cached) = self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return cached;
        }
        self.scan(None)
    }

    fn forget_names(&self) {
        *self
            .names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.identities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn support_of(&self, monitor: &dyn MonitorHandle) -> MonitorSupport {
        if monitor.read_vcp(VcpCode::Brightness).is_none() {
            return MonitorSupport::None;
        }
        let caps = self.capabilities_of(monitor);
        MonitorSupportRules::classify(&caps, true)
    }

    fn has_capabilities(&self, monitor_id: &str) -> bool {
        self.capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&monitor_id.to_ascii_lowercase())
    }

    fn write_delay(&self) -> Duration {
        COMMAND_SPACING
    }
}

fn display_monitor_handles() -> Vec<HMONITOR> {
    unsafe extern "system" fn collect(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        // SAFETY: `data.0` is a valid mutable pointer to the `Vec<HMONITOR>` allocated on the
        // stack of `display_monitor_handles` for the synchronous duration of `EnumDisplayMonitors`.
        let list = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        list.push(hmonitor);
        BOOL(1)
    }

    let mut handles = Vec::new();
    let ptr = (&raw mut handles) as isize;
    // SAFETY: `collect` only pushes to `handles` synchronously before `EnumDisplayMonitors` returns.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(collect), LPARAM(ptr)) };
    handles
}

fn monitor_info(hmonitor: HMONITOR) -> Option<(String, RECT)> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = u32::try_from(size_of::<MONITORINFOEXW>()).unwrap_or(0);
    // SAFETY: `MONITORINFOEXW` starts with `MONITORINFO` and `cbSize` is set to its full size.
    let ok = unsafe { GetMonitorInfoW(hmonitor, (&raw mut info).cast()) };
    if !ok.as_bool() {
        return None;
    }
    Some((
        utf16_z_to_string(&info.szDevice),
        info.monitorInfo.rcMonitor,
    ))
}

fn read_edid_name(hardware_id: &str, instance_id: &str) -> Option<String> {
    let subkey = format!(
        r"SYSTEM\CurrentControlSet\Enum\DISPLAY\{hardware_id}\{instance_id}\Device Parameters"
    );
    let wide_subkey = to_wide_null(&subkey);
    let mut hkey = HKEY::default();
    // SAFETY: `wide_subkey` is NUL-terminated UTF-16; `hkey` receives the opened handle.
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(wide_subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &raw mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }

    let result =
        query_binary_value(hkey, "EDID").and_then(|edid| MonitorIdentity::name_from_edid(&edid));
    // SAFETY: `hkey` was opened by `RegOpenKeyExW` above and is closed once here.
    let _ = unsafe { RegCloseKey(hkey) };
    result
}

fn query_binary_value(hkey: HKEY, name: &str) -> Option<Vec<u8>> {
    let wide_name = to_wide_null(name);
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
    if status != ERROR_SUCCESS || value_type != REG_BINARY || byte_len == 0 || byte_len > 65_536 {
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
    if status != ERROR_SUCCESS || value_type != REG_BINARY {
        return None;
    }
    buffer.truncate(byte_len as usize);
    Some(buffer)
}

pub(crate) fn to_wide_null(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub(crate) fn utf16_z_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}
