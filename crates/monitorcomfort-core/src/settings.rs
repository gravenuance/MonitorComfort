use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, NaiveTime, Utc};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::ambient::{AmbientCalibration, CameraResponse};
use crate::colour::ColourTemperature;
use crate::solar::GeoLocation;
use crate::storage::create_private_dir_all;

mod time_hhmmss {
    use chrono::NaiveTime;
    use serde::{Deserialize, Deserializer, Serializer};

    #[allow(clippy::trivially_copy_pass_by_ref)] // Required by serde's `with` signature.
    pub fn serialize<S>(time: &NaiveTime, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&time.format("%H:%M:%S").to_string())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<NaiveTime, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        NaiveTime::parse_from_str(&text, "%H:%M:%S")
            .or_else(|_| NaiveTime::parse_from_str(&text, "%H:%M:%S%.f"))
            .or_else(|_| NaiveTime::parse_from_str(&text, "%H:%M"))
            .map_err(serde::de::Error::custom)
    }
}

fn default_time(hour: u32, min: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, min, 0).unwrap_or(NaiveTime::MIN)
}

/// Brightness (0–100) and white point (kelvin) for one part of the day.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayProfile {
    pub brightness: i32,
    pub kelvin: i32,
}

impl DisplayProfile {
    pub const fn new(brightness: i32, kelvin: i32) -> Self {
        Self { brightness, kelvin }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LightColour {
    Warm,
    Neutral,
    Daylight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LightLevel {
    Dim,
    Normal,
    Bright,
}

/// Artificial room light that is on between two local times.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomLightSettings {
    pub enabled: bool,
    #[serde(with = "time_hhmmss")]
    pub on_time: NaiveTime,
    #[serde(with = "time_hhmmss")]
    pub off_time: NaiveTime,
    pub curve: bool,
    pub colour: LightColour,
    pub level: LightLevel,
}

impl Default for RoomLightSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            on_time: default_time(16, 0),
            off_time: default_time(23, 0),
            curve: false,
            colour: LightColour::Neutral,
            level: LightLevel::Normal,
        }
    }
}

/// Opt-in webcam light meter; it needs a measured camera response and a calibration to take effect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraLightSettings {
    pub enabled: bool,
    pub interval_minutes: i32,
    pub brightness_per_stop: f64,
    pub camera_id: Option<String>,
    pub response: Option<CameraResponse>,
    pub calibration: Option<AmbientCalibration>,
}

impl Default for CameraLightSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_minutes: 10,
            brightness_per_stop: 10.0,
            camera_id: None,
            response: None,
            calibration: None,
        }
    }
}

impl CameraLightSettings {
    pub fn is_ready(&self) -> bool {
        self.enabled
            && self.response.is_some()
            && self
                .calibration
                .is_some_and(AmbientCalibration::has_any_point)
    }

    /// Uses another camera from now on; the response and calibration are dropped when switching
    /// away from an already-assigned camera.
    #[must_use]
    pub fn with_camera(&self, camera_id: &str) -> Self {
        let Some(existing) = self.camera_id.as_deref() else {
            let mut next = self.clone();
            next.camera_id = Some(camera_id.to_owned());
            return next;
        };

        if existing.eq_ignore_ascii_case(camera_id) {
            return self.clone();
        }

        Self {
            camera_id: Some(camera_id.to_owned()),
            response: None,
            calibration: None,
            ..self.clone()
        }
    }

    /// Records that a reading expected from `expected_id` came from `used_id`, keeping the calibration.
    #[must_use]
    pub fn after_reading_with(&self, expected_id: Option<&str>, used_id: &str) -> Self {
        if same_optional_id(self.camera_id.as_deref(), expected_id) && self.response.is_some() {
            let mut next = self.clone();
            next.camera_id = Some(used_id.to_owned());
            next
        } else {
            self.clone()
        }
    }
}

/// Case-insensitive comparison for optional camera or monitor IDs.
pub fn same_optional_id(left: Option<&str>, right: Option<&str>) -> bool {
    match (left, right) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FullscreenSettings {
    pub dim_other_monitors: bool,
    pub other_monitor_brightness_percent: i32,
}

impl Default for FullscreenSettings {
    fn default() -> Self {
        Self {
            dim_other_monitors: true,
            other_monitor_brightness_percent: 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MonitorSettings {
    pub enabled: bool,
    pub brightness_offset: i32,
    pub neutral_gain: i32,
}

impl Default for MonitorSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            brightness_offset: 0,
            neutral_gain: 50,
        }
    }
}

/// Per-monitor settings keyed case-insensitively and compared by content.
#[derive(Debug, Clone, Default)]
pub struct MonitorSettingsMap {
    // Keyed by lowercase ID for case-insensitive lookup and order-independent equality/hash;
    // value stores the original casing for serialization.
    items: BTreeMap<String, (String, MonitorSettings)>,
}

impl MonitorSettingsMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get(&self, monitor_id: &str) -> Option<&MonitorSettings> {
        self.items
            .get(&monitor_id.to_ascii_lowercase())
            .map(|(_, s)| s)
    }

    pub fn contains_key(&self, monitor_id: &str) -> bool {
        self.items.contains_key(&monitor_id.to_ascii_lowercase())
    }

    pub fn insert(&mut self, monitor_id: impl Into<String>, settings: MonitorSettings) {
        let original = monitor_id.into();
        let key = original.to_ascii_lowercase();
        self.items.insert(key, (original, settings));
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &MonitorSettings)> {
        self.items.values().map(|(id, s)| (id.as_str(), s))
    }
}

impl PartialEq for MonitorSettingsMap {
    fn eq(&self, other: &Self) -> bool {
        if self.items.len() != other.items.len() {
            return false;
        }
        self.items
            .iter()
            .all(|(k, (_, v))| other.items.get(k).is_some_and(|(_, ov)| v == ov))
    }
}

impl Eq for MonitorSettingsMap {}

impl Hash for MonitorSettingsMap {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.items.len().hash(state);
        for (lower_key, (_, settings)) in &self.items {
            lower_key.hash(state);
            settings.hash(state);
        }
    }
}

impl Serialize for MonitorSettingsMap {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.items.len()))?;
        for (original_id, settings) in self.items.values() {
            map.serialize_entry(original_id, settings)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for MonitorSettingsMap {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct MapVisitor;

        impl<'de> Visitor<'de> for MapVisitor {
            type Value = MonitorSettingsMap;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a map of monitor IDs to monitor settings")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut map = MonitorSettingsMap::new();
                while let Some((key, value)) =
                    access.next_entry::<String, Option<MonitorSettings>>()?
                {
                    map.insert(key, value.unwrap_or_default());
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(MapVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComfortSettings {
    pub schema_version: i32,
    pub location: Option<GeoLocation>,
    #[serde(with = "time_hhmmss")]
    pub night_start: NaiveTime,
    #[serde(with = "time_hhmmss")]
    pub night_end: NaiveTime,
    pub day: DisplayProfile,
    pub evening: DisplayProfile,
    pub night: DisplayProfile,
    pub room_light: RoomLightSettings,
    pub fullscreen: FullscreenSettings,
    pub camera_light: CameraLightSettings,
    pub monitors: MonitorSettingsMap,
    pub start_with_windows: bool,
}

impl Default for ComfortSettings {
    fn default() -> Self {
        Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            location: GeoLocation::new(59.33, 18.07).ok(),
            night_start: default_time(22, 30),
            night_end: default_time(7, 0),
            day: DisplayProfile::new(60, 6500),
            evening: DisplayProfile::new(35, 4500),
            night: DisplayProfile::new(15, 3400),
            room_light: RoomLightSettings::default(),
            fullscreen: FullscreenSettings::default(),
            camera_light: CameraLightSettings::default(),
            monitors: MonitorSettingsMap::new(),
            start_with_windows: true,
        }
    }
}

impl ComfortSettings {
    /// 3: room lights run between an on and an off time instead of sunset and sunrise.
    pub const CURRENT_SCHEMA_VERSION: i32 = 3;

    pub fn for_monitor(&self, monitor_id: &str) -> MonitorSettings {
        self.monitors.get(monitor_id).copied().unwrap_or_default()
    }

    #[must_use]
    pub fn with_monitor(&self, monitor_id: &str, settings: MonitorSettings) -> Self {
        if self.monitors.get(monitor_id) == Some(&settings) {
            return self.clone();
        }
        let mut next = self.clone();
        next.monitors.insert(monitor_id.to_owned(), settings);
        next
    }

    /// Clamps every value into its valid range and lists what had to change.
    pub fn normalize(&self) -> (Self, Vec<String>) {
        const MAX_MONITOR_ENTRIES: usize = 64;
        const MAX_MONITOR_ID_LEN: usize = 256;

        let mut corrections = Vec::new();

        let mut clamp_i32 = |name: &str, value: i32, min: i32, max: i32| -> i32 {
            let clamped = value.clamp(min, max);
            if clamped != value {
                corrections.push(format!(
                    "{name} {value} is outside {min}–{max}; using {clamped}"
                ));
            }
            clamped
        };

        let mut clamp_profile = |name: &str, profile: DisplayProfile| -> DisplayProfile {
            DisplayProfile::new(
                clamp_i32(&format!("{name} brightness"), profile.brightness, 0, 100),
                clamp_i32(
                    &format!("{name} colour temperature"),
                    profile.kelvin,
                    ColourTemperature::MINIMUM,
                    ColourTemperature::NEUTRAL,
                ),
            )
        };

        let day = clamp_profile("Day", self.day);
        let evening = clamp_profile("Evening", self.evening);
        let night = clamp_profile("Night", self.night);

        let mut monitors = MonitorSettingsMap::new();
        let mut dropped_monitors = 0_usize;
        for (id, m) in self.monitors.iter() {
            if monitors.len() >= MAX_MONITOR_ENTRIES || id.len() > MAX_MONITOR_ID_LEN {
                dropped_monitors += 1;
                continue;
            }
            let offset = clamp_i32(
                &format!("{id} brightness offset"),
                m.brightness_offset,
                -50,
                50,
            );
            let neutral = clamp_i32(&format!("{id} neutral gain"), m.neutral_gain, 1, 100);
            monitors.insert(
                id.to_owned(),
                MonitorSettings {
                    enabled: m.enabled,
                    brightness_offset: offset,
                    neutral_gain: neutral,
                },
            );
        }

        let fullscreen = FullscreenSettings {
            dim_other_monitors: self.fullscreen.dim_other_monitors,
            other_monitor_brightness_percent: clamp_i32(
                "Full-screen dim level",
                self.fullscreen.other_monitor_brightness_percent,
                0,
                100,
            ),
        };

        let brightness_per_stop = if self.camera_light.brightness_per_stop.is_finite() {
            self.camera_light.brightness_per_stop.clamp(2.0, 60.0)
        } else {
            10.0
        };
        let camera_light = CameraLightSettings {
            interval_minutes: clamp_i32(
                "Camera interval",
                self.camera_light.interval_minutes,
                5,
                60,
            ),
            brightness_per_stop,
            ..self.camera_light.clone()
        };

        if dropped_monitors > 0 {
            corrections.push(format!(
                "Dropped {dropped_monitors} invalid or excess monitor setting entries"
            ));
        }

        let normalized = Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            location: self.location,
            night_start: self.night_start,
            night_end: self.night_end,
            day,
            evening,
            night,
            room_light: self.room_light.clone(),
            fullscreen,
            camera_light,
            monitors,
            start_with_windows: self.start_with_windows,
        };
        (normalized, corrections)
    }
}

/// A monitor's own settings captured before this app first changed them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorSnapshot {
    pub monitor_id: String,
    pub name: String,
    pub captured_at: DateTime<Utc>,
    pub brightness: Option<i32>,
    pub colour_preset: Option<i32>,
    pub red_gain: Option<i32>,
    pub green_gain: Option<i32>,
    pub blue_gain: Option<i32>,
}

impl MonitorSnapshot {
    /// Whether enough was read to put the monitor back; a monitor still waking answers only some reads.
    pub const fn is_complete(&self) -> bool {
        self.brightness.is_some()
            && matches!(
                (
                    self.colour_preset,
                    self.red_gain,
                    self.green_gain,
                    self.blue_gain
                ),
                (Some(_), Some(_), Some(_), Some(_)) | (None, None, None, None)
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OriginalMonitorValues {
    pub schema_version: i32,
    pub monitors: Vec<MonitorSnapshot>,
}

impl Default for OriginalMonitorValues {
    fn default() -> Self {
        Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            monitors: Vec::new(),
        }
    }
}

impl OriginalMonitorValues {
    pub const CURRENT_SCHEMA_VERSION: i32 = 1;

    pub fn find(&self, monitor_id: &str) -> Option<&MonitorSnapshot> {
        self.monitors
            .iter()
            .find(|m| m.monitor_id.eq_ignore_ascii_case(monitor_id))
    }

    /// Adds a complete snapshot for a monitor not captured before, so the first values are never
    /// overwritten and a partial read is retried rather than kept.
    #[must_use]
    pub fn with_first_capture(&self, snapshot: MonitorSnapshot) -> Self {
        if !snapshot.is_complete() || self.find(&snapshot.monitor_id).is_some() {
            return self.clone();
        }
        let mut next = self.clone();
        next.monitors.push(snapshot);
        next
    }
}

/// The settings window's pages, in navigation order; persisted by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SettingsPage {
    General,
    Profiles,
    Monitors,
    Schedule,
    RoomLights,
    Camera,
    Fullscreen,
}

impl SettingsPage {
    pub const ALL: [Self; 7] = [
        Self::General,
        Self::Profiles,
        Self::Monitors,
        Self::Schedule,
        Self::RoomLights,
        Self::Camera,
        Self::Fullscreen,
    ];

    pub const fn index(self) -> usize {
        match self {
            Self::General => 0,
            Self::Profiles => 1,
            Self::Monitors => 2,
            Self::Schedule => 3,
            Self::RoomLights => 4,
            Self::Camera => 5,
            Self::Fullscreen => 6,
        }
    }

    pub const fn from_index(index: usize) -> Option<Self> {
        match index {
            0 => Some(Self::General),
            1 => Some(Self::Profiles),
            2 => Some(Self::Monitors),
            3 => Some(Self::Schedule),
            4 => Some(Self::RoomLights),
            5 => Some(Self::Camera),
            6 => Some(Self::Fullscreen),
            _ => None,
        }
    }
}

/// Window state that is not a setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UiState {
    pub schema_version: i32,
    pub settings_page: SettingsPage,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            schema_version: Self::CURRENT_SCHEMA_VERSION,
            settings_page: SettingsPage::General,
        }
    }
}

impl UiState {
    pub const CURRENT_SCHEMA_VERSION: i32 = 1;
}

/// The loaded value plus a short message when the file was unusable or had to be migrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadResult<T> {
    pub value: T,
    pub problem: Option<String>,
    pub existed: bool,
    pub migrated: bool,
}

#[derive(Debug, Error)]
pub enum JsonFileError {
    #[error("failed to serialize JSON: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("I/O error writing {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

type MigrateFn = fn(Map<String, Value>, i32) -> Map<String, Value>;

/// A JSON file with a `schemaVersion` field: migrated as a raw JSON tree before binding,
/// backed up before migration, and written atomically.
pub struct VersionedJsonFile<T> {
    path: PathBuf,
    current_version: i32,
    create_default: fn() -> T,
    migrate: MigrateFn,
}

impl<T> VersionedJsonFile<T>
where
    T: Serialize + DeserializeOwned,
{
    const VERSION_FIELD: &'static str = "schemaVersion";

    pub fn new(
        path: impl Into<PathBuf>,
        current_version: i32,
        create_default: fn() -> T,
        migrate: Option<MigrateFn>,
    ) -> Self {
        Self {
            path: path.into(),
            current_version: current_version.max(1),
            create_default,
            migrate: migrate.unwrap_or(|root, _| root),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> LoadResult<T> {
        if !self.path.exists() {
            return LoadResult {
                value: (self.create_default)(),
                problem: None,
                existed: false,
                migrated: false,
            };
        }

        let text = match fs::read_to_string(&self.path) {
            Ok(t) => t,
            Err(err) => {
                return LoadResult {
                    value: (self.create_default)(),
                    problem: Some(format!("Could not read {}: {err}", self.path.display())),
                    existed: true,
                    migrated: false,
                };
            }
        };

        let cleaned = strip_jsonc(&text);
        let parsed: Value = match serde_json::from_str(&cleaned) {
            Ok(v) => v,
            Err(err) => return self.unusable(&format!("is not valid JSON ({err})")),
        };

        let Value::Object(mut root) = parsed else {
            return self.unusable("is not a JSON object");
        };

        let version = root
            .get(Self::VERSION_FIELD)
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);

        if version > self.current_version {
            return self.unusable(&format!(
                "was written by a newer version (schema {version})"
            ));
        }

        let mut problem = None;
        let migrated = version < self.current_version;
        if migrated {
            self.copy_aside(&format!(".v{version}.bak"));
            root = (self.migrate)(root, version);
            root.insert(
                Self::VERSION_FIELD.to_owned(),
                Value::from(self.current_version),
            );
            problem = Some(format!(
                "Upgraded {} from schema {version}",
                self.file_name()
            ));
        }

        let Ok(Value::Object(default_value)) = serde_json::to_value((self.create_default)()) else {
            return self.unusable("default value could not be serialized");
        };

        let mut merged = default_value;
        merge_into(&mut merged, root);

        match serde_json::from_value::<T>(Value::Object(merged)) {
            Ok(value) => LoadResult {
                value,
                problem,
                existed: true,
                migrated,
            },
            Err(err) => self.unusable(&format!("has invalid values ({err})")),
        }
    }

    /// Writes to a unique temporary file, then swaps it in, so a crash never leaves half a file.
    pub fn save(&self, value: &T) -> Result<(), JsonFileError> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            create_private_dir_all(parent).map_err(|source| JsonFileError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let serialized = serde_json::to_string_pretty(value)?;
        let temp_path = write_unique_private_temp(&self.path, serialized.as_bytes())?;
        if let Err(source) = fs::rename(&temp_path, &self.path) {
            let _ = fs::remove_file(&temp_path);
            return Err(JsonFileError::Io {
                path: self.path.clone(),
                source,
            });
        }
        Ok(())
    }

    fn unusable(&self, reason: &str) -> LoadResult<T> {
        self.copy_aside(".unreadable.bak");
        LoadResult {
            value: (self.create_default)(),
            problem: Some(format!(
                "{} {reason}; kept a copy and using defaults",
                self.file_name()
            )),
            existed: true,
            migrated: false,
        }
    }

    fn copy_aside(&self, suffix: &str) {
        let Ok(bytes) = fs::read(&self.path) else {
            return;
        };
        let mut dest = self.path.as_os_str().to_os_string();
        dest.push(suffix);
        let dest_path = PathBuf::from(dest);
        if let Ok(temp_path) = write_unique_private_temp(&dest_path, &bytes)
            && fs::rename(&temp_path, &dest_path).is_err()
        {
            let _ = fs::remove_file(&temp_path);
        }
    }

    fn file_name(&self) -> String {
        self.path
            .file_name()
            .and_then(|n| n.to_str())
            .map_or_else(|| self.path.display().to_string(), str::to_owned)
    }
}

fn write_unique_private_temp(target: &Path, bytes: &[u8]) -> Result<PathBuf, JsonFileError> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

    let pid = std::process::id();
    for _ in 0..32 {
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let mut temp = target.as_os_str().to_os_string();
        temp.push(format!(".{pid}.{seq}.tmp"));
        let temp_path = PathBuf::from(temp);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }

        match opts.open(&temp_path) {
            Ok(mut file) => {
                if let Err(source) = file.write_all(bytes).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = fs::remove_file(&temp_path);
                    return Err(JsonFileError::Io {
                        path: temp_path,
                        source,
                    });
                }
                return Ok(temp_path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(JsonFileError::Io {
                    path: temp_path,
                    source,
                });
            }
        }
    }

    Err(JsonFileError::Io {
        path: target.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate unique temporary file",
        ),
    })
}

fn merge_into(target: &mut Map<String, Value>, source: Map<String, Value>) {
    for (name, value) in source {
        match (value, target.get_mut(&name)) {
            (Value::Object(source_child), Some(Value::Object(target_child))) => {
                merge_into(target_child, source_child);
            }
            (other, _) => {
                target.insert(name, other);
            }
        }
    }
}

/// Strips `//` line comments, `/* ... */` block comments, and trailing commas outside JSON strings.
fn strip_jsonc(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut no_comments = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escape = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            no_comments.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            no_comments.push(b);
            i += 1;
            continue;
        }

        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i + 1] == b'*' {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    // Leave a stray marker so serde_json reports invalid JSON on unterminated comment.
                    no_comments.extend_from_slice(b"/*");
                    break;
                }
                continue;
            }
        }

        no_comments.push(b);
        i += 1;
    }

    // Second pass: remove trailing commas before `}` or `]` outside strings.
    let mut out = Vec::with_capacity(no_comments.len());
    let mut j = 0;
    in_string = false;
    escape = false;
    while j < no_comments.len() {
        let b = no_comments[j];
        if in_string {
            out.push(b);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            j += 1;
            continue;
        }

        if b == b'"' {
            in_string = true;
            out.push(b);
            j += 1;
            continue;
        }

        if b == b',' {
            let mut look = j + 1;
            while look < no_comments.len() && no_comments[look].is_ascii_whitespace() {
                look += 1;
            }
            if look < no_comments.len() && matches!(no_comments[look], b'}' | b']') {
                j += 1;
                continue;
            }
        }

        out.push(b);
        j += 1;
    }

    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

/// The app's persisted files under one settings directory.
pub struct SettingsFiles;

impl SettingsFiles {
    pub fn settings(directory: impl AsRef<Path>) -> VersionedJsonFile<ComfortSettings> {
        VersionedJsonFile::new(
            directory.as_ref().join("settings.json"),
            ComfortSettings::CURRENT_SCHEMA_VERSION,
            ComfortSettings::default,
            Some(Self::migrate_settings),
        )
    }

    /// Raw-JSON upgrades, applied in order from the file's version.
    pub fn migrate_settings(mut root: Map<String, Value>, from_version: i32) -> Map<String, Value> {
        // 1 -> 2: a single calibration point {referenceStops, referenceBrightness} becomes the bright point.
        if from_version < 2
            && let Some(Value::Object(camera_light)) = root.get_mut("cameraLight")
            && let Some(Value::Object(calibration)) = camera_light.get("calibration")
            && let (Some(stops), Some(brightness)) = (
                calibration.get("referenceStops").cloned(),
                calibration.get("referenceBrightness").cloned(),
            )
        {
            let mut bright = Map::new();
            bright.insert("stops".to_owned(), stops);
            bright.insert("brightness".to_owned(), brightness);
            let mut next_cal = Map::new();
            next_cal.insert("bright".to_owned(), Value::Object(bright));
            camera_light.insert("calibration".to_owned(), Value::Object(next_cal));
        }

        // 2 -> 3: sunset/sunrise switching becomes fixed times; "off at sunrise" becomes 07:00.
        if from_version < 3
            && let Some(Value::Object(room_light)) = root.get_mut("roomLight")
        {
            let off_at = room_light.get("offAt");
            if off_at.is_none_or(Self::is_sunrise_rule) {
                room_light.insert("offTime".to_owned(), Value::String("07:00:00".to_owned()));
            }
            room_light.remove("offAt");
            room_light.remove("onMinutesAfterSunset");
            room_light
                .entry("onTime".to_owned())
                .or_insert_with(|| Value::String("16:00:00".to_owned()));
        }

        root
    }

    // Enums are written as names, but a hand-edited file may hold the number (AtSunrise is 0).
    fn is_sunrise_rule(off_at: &Value) -> bool {
        match off_at {
            Value::Null => true,
            Value::String(name) => name.eq_ignore_ascii_case("AtSunrise"),
            Value::Number(num) => num.as_i64() == Some(0),
            _ => false,
        }
    }

    pub fn ui_state_file(directory: impl AsRef<Path>) -> VersionedJsonFile<UiState> {
        VersionedJsonFile::new(
            directory.as_ref().join("ui-state.json"),
            UiState::CURRENT_SCHEMA_VERSION,
            UiState::default,
            None,
        )
    }

    pub fn originals(directory: impl AsRef<Path>) -> VersionedJsonFile<OriginalMonitorValues> {
        VersionedJsonFile::new(
            directory.as_ref().join("original-monitor-settings.json"),
            OriginalMonitorValues::CURRENT_SCHEMA_VERSION,
            OriginalMonitorValues::default,
            None,
        )
    }
}

/// The remembered [`UiState`], written at once when it changes.
pub struct UiStateStore<W> {
    file: VersionedJsonFile<UiState>,
    warn: W,
    state: UiState,
}

impl<W: FnMut(String)> UiStateStore<W> {
    pub fn new(file: VersionedJsonFile<UiState>, mut warn: W) -> Self {
        let loaded = file.load();
        if let Some(problem) = loaded.problem {
            warn(problem);
        }
        Self {
            file,
            warn,
            state: loaded.value,
        }
    }

    pub const fn settings_page(&self) -> SettingsPage {
        self.state.settings_page
    }

    pub fn remember_settings_page(&mut self, page: SettingsPage) {
        if page == self.state.settings_page {
            return;
        }
        self.state.settings_page = page;
        if let Err(err) = self.file.save(&self.state) {
            (self.warn)(format!(
                "Could not save {}: {err}",
                self.file.path().display()
            ));
        }
    }
}
