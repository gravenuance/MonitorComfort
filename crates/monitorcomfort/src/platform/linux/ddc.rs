use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use i2cdev::core::I2CDevice;
use i2cdev::linux::LinuxI2CDevice;
use monitorcomfort_core::monitors::{
    Capabilities, MonitorIdentity, MonitorSupport, MonitorSupportRules, VcpCode,
};
use tracing::{debug, warn};

use crate::platform::linux_protocol::{
    DDC_SLAVE_ADDR, LINUX_I2C_ACCESS_HINT, build_capabilities_request_packet, build_vcp_get_packet,
    build_vcp_set_packet, parse_capabilities_reply, parse_i2c_bus_name, parse_vcp_reply,
};
use crate::platform::{MonitorBackend, MonitorHandle, MonitorName};

const DRM_CLASS_DIR: &str = "/sys/class/drm";
const READ_SETTLE_DELAY: Duration = Duration::from_millis(45);
const WRITE_SETTLE_DELAY: Duration = Duration::from_millis(50);
const RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_ATTEMPTS: usize = 3;
const MAX_CAPABILITIES_BYTES: usize = 4096;

#[derive(Debug, Clone)]
struct ConnectorInfo {
    id: String,
    name: String,
    connector: String,
    i2c_bus: Option<u32>,
}

/// Open Linux `/dev/i2c-*` DDC/CI handle for a single connected monitor.
pub struct LinuxMonitorHandle {
    id: String,
    name: String,
    device_name: String,
    device: Mutex<LinuxI2CDevice>,
}

impl LinuxMonitorHandle {
    fn open(info: &ConnectorInfo) -> Result<Self, io::Error> {
        let bus = info
            .i2c_bus
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no I2C DDC bus"))?;
        let path = format!("/dev/i2c-{bus}");
        let device = LinuxI2CDevice::new(&path, DDC_SLAVE_ADDR).map_err(io::Error::from)?;
        Ok(Self {
            id: info.id.clone(),
            name: info.name.clone(),
            device_name: info.connector.clone(),
            device: Mutex::new(device),
        })
    }

    fn read_vcp_once(&self, code: VcpCode) -> Option<i32> {
        let packet = build_vcp_get_packet(code.as_u8());
        let mut dev = self
            .device
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dev.write(&packet).is_err() {
            return None;
        }
        thread::sleep(READ_SETTLE_DELAY);
        let mut reply = [0_u8; 12];
        if dev.read(&mut reply).is_err() {
            return None;
        }
        parse_vcp_reply(&reply, code.as_u8()).map(|parsed| i32::from(parsed.current_value))
    }

    fn write_vcp_once(&self, code: VcpCode, value: i32) -> Result<(), String> {
        let clamped = u16::try_from(value.clamp(0, i32::from(u16::MAX))).unwrap_or(0);
        let packet = build_vcp_set_packet(code.as_u8(), clamped);
        let mut dev = self
            .device
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dev.write(&packet)
            .map_err(|err| format!("DDC/CI write failed on {}: {err}", self.device_name))?;
        thread::sleep(WRITE_SETTLE_DELAY);
        Ok(())
    }

    fn read_capabilities_fragment(&self, offset: u16) -> Option<Vec<u8>> {
        let packet = build_capabilities_request_packet(offset);
        for attempt in 0..MAX_ATTEMPTS {
            let mut dev = self
                .device
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if dev.write(&packet).is_ok() {
                thread::sleep(READ_SETTLE_DELAY);
                let mut reply = [0_u8; 38];
                if dev.read(&mut reply).is_ok()
                    && let Some(fragment) = parse_capabilities_reply(&reply, offset)
                {
                    return Some(fragment);
                }
            }
            drop(dev);
            if attempt + 1 < MAX_ATTEMPTS {
                thread::sleep(RETRY_DELAY);
            }
        }
        None
    }
}

impl MonitorHandle for LinuxMonitorHandle {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn device_name(&self) -> &str {
        &self.device_name
    }

    fn read_vcp(&self, code: VcpCode) -> Option<i32> {
        for attempt in 0..MAX_ATTEMPTS {
            if let Some(value) = self.read_vcp_once(code) {
                return Some(value);
            }
            if attempt + 1 < MAX_ATTEMPTS {
                thread::sleep(RETRY_DELAY);
            }
        }
        None
    }

    fn write_vcp(&self, code: VcpCode, value: i32) -> Result<(), String> {
        let mut last_err = String::new();
        for attempt in 0..MAX_ATTEMPTS {
            match self.write_vcp_once(code, value) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    last_err = err;
                    if attempt + 1 < MAX_ATTEMPTS {
                        thread::sleep(RETRY_DELAY);
                    }
                }
            }
        }
        Err(last_err)
    }

    fn read_capabilities(&self) -> Option<String> {
        let mut assembled = Vec::new();
        let mut offset = 0_u16;

        while assembled.len() < MAX_CAPABILITIES_BYTES {
            let fragment = self.read_capabilities_fragment(offset)?;
            if fragment.is_empty() {
                break;
            }
            assembled.extend_from_slice(&fragment);
            let next_offset = usize::from(offset).saturating_add(fragment.len());
            let Ok(next_u16) = u16::try_from(next_offset) else {
                break;
            };
            offset = next_u16;
        }

        if assembled.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&assembled).into_owned())
        }
    }
}

/// Linux DRM sysfs + `/dev/i2c-*` DDC/CI monitor backend.
pub struct LinuxMonitorBackend {
    cached_names: Mutex<Option<Vec<MonitorName>>>,
    capabilities_known: Mutex<HashMap<String, bool>>,
    permission_denied: AtomicBool,
}

impl LinuxMonitorBackend {
    pub fn new() -> Self {
        Self {
            cached_names: Mutex::new(None),
            capabilities_known: Mutex::new(HashMap::new()),
            permission_denied: AtomicBool::new(false),
        }
    }
}

impl Default for LinuxMonitorBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MonitorBackend for LinuxMonitorBackend {
    fn topology(&self) -> String {
        let connectors = scan_connected_connectors();
        connectors
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>()
            .join("|")
    }

    fn enumerate(&self) -> Vec<Box<dyn MonitorHandle>> {
        let connectors = scan_connected_connectors();
        let mut handles: Vec<Box<dyn MonitorHandle>> = Vec::new();
        let mut saw_denied = false;

        for info in &connectors {
            if info.i2c_bus.is_none() {
                debug!(connector = %info.connector, "Connected DRM output has no I2C DDC bus");
                continue;
            }
            match LinuxMonitorHandle::open(info) {
                Ok(handle) => handles.push(Box::new(handle)),
                Err(err) => {
                    if err.kind() == io::ErrorKind::PermissionDenied {
                        saw_denied = true;
                        warn!(
                            connector = %info.connector,
                            bus = ?info.i2c_bus,
                            "Permission denied opening I2C device for DDC/CI"
                        );
                    } else {
                        debug!(
                            connector = %info.connector,
                            bus = ?info.i2c_bus,
                            error = %err,
                            "Could not open I2C device for monitor"
                        );
                    }
                }
            }
        }

        self.permission_denied.store(saw_denied, Ordering::Relaxed);
        handles
    }

    fn names(&self) -> Vec<MonitorName> {
        let mut cache = self
            .cached_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(existing) = cache.as_ref() {
            return existing.clone();
        }
        let discovered: Vec<MonitorName> = scan_connected_connectors()
            .into_iter()
            .map(|c| MonitorName {
                id: c.id,
                name: c.name,
            })
            .collect();
        *cache = Some(discovered.clone());
        discovered
    }

    fn forget_names(&self) {
        *self
            .cached_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn support_of(&self, monitor: &dyn MonitorHandle) -> MonitorSupport {
        let answers_brightness = monitor.read_vcp(VcpCode::Brightness).is_some();
        if !answers_brightness {
            return MonitorSupport::None;
        }
        let raw_caps = monitor.read_capabilities();
        let has_caps = raw_caps.as_deref().is_some_and(|s| !s.is_empty());
        self.capabilities_known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(monitor.id().to_ascii_lowercase(), has_caps);
        let parsed = Capabilities::parse(raw_caps.as_deref());
        MonitorSupportRules::classify(&parsed, true)
    }

    fn has_capabilities(&self, monitor_id: &str) -> bool {
        self.capabilities_known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&monitor_id.to_ascii_lowercase())
            .copied()
            .unwrap_or(false)
    }

    fn write_delay(&self) -> Duration {
        WRITE_SETTLE_DELAY
    }

    fn access_hint(&self) -> Option<String> {
        if self.permission_denied.load(Ordering::Relaxed) {
            Some(LINUX_I2C_ACCESS_HINT.to_owned())
        } else {
            None
        }
    }
}

fn scan_connected_connectors() -> Vec<ConnectorInfo> {
    let Ok(entries) = fs::read_dir(DRM_CLASS_DIR) else {
        return Vec::new();
    };

    let mut connectors = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !name_str.starts_with("card") || !name_str.contains('-') {
            continue;
        }

        let dir = entry.path();
        let Ok(status) = fs::read_to_string(dir.join("status")) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }

        let connector = name_str
            .split_once('-')
            .map_or_else(|| name_str.to_owned(), |(_, rest)| rest.to_owned());
        let edid = fs::read(dir.join("edid")).ok();
        let edid_name = edid.as_deref().and_then(MonitorIdentity::name_from_edid);
        let hw_id = edid
            .as_deref()
            .and_then(MonitorIdentity::hardware_id_from_edid);

        let id = match hw_id {
            Some(pnp) => format!("drm:{connector}:{pnp}"),
            None => format!("drm:{connector}"),
        };
        let display_name = edid_name.unwrap_or_else(|| connector.clone());
        let i2c_bus = resolve_connector_i2c_bus(&dir);

        connectors.push(ConnectorInfo {
            id,
            name: display_name,
            connector,
            i2c_bus,
        });
    }

    connectors.sort_by(|a, b| a.id.cmp(&b.id));
    connectors
}

fn resolve_connector_i2c_bus(connector_dir: &Path) -> Option<u32> {
    // Most DRM drivers expose `<connector>/ddc` as a symlink to `../../i2c-N`.
    let ddc_link = connector_dir.join("ddc");
    if let Ok(target) = fs::read_link(&ddc_link)
        && let Some(bus) = bus_from_path(&target)
    {
        return Some(bus);
    }
    if let Ok(canonical) = fs::canonicalize(&ddc_link)
        && let Some(bus) = bus_from_path(&canonical)
    {
        return Some(bus);
    }

    // Some DisplayPort MST / AMD / Intel drivers expose `i2c-N` directly under the connector directory
    // or inside `drm_dp_aux*/i2c-N`.
    if let Ok(entries) = fs::read_dir(connector_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(bus) = name.to_str().and_then(parse_i2c_bus_name) {
                return Some(bus);
            }
            if name.to_str().is_some_and(|s| s.starts_with("drm_dp_aux"))
                && let Ok(sub_entries) = fs::read_dir(entry.path())
            {
                for sub in sub_entries.flatten() {
                    if let Some(bus) = sub.file_name().to_str().and_then(parse_i2c_bus_name) {
                        return Some(bus);
                    }
                }
            }
        }
    }

    None
}

fn bus_from_path(path: &Path) -> Option<u32> {
    let pb: PathBuf = path.to_path_buf();
    pb.file_name()?.to_str().and_then(parse_i2c_bus_name)
}
