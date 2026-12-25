use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::thread;

use chrono::{DateTime, NaiveTime};
use monitorcomfort_core::ambient::{AmbientCalibration, CalibrationPoint};
use monitorcomfort_core::settings::{
    CameraLightSettings, ComfortSettings, DisplayProfile, FullscreenSettings, LightColour,
    LightLevel, MonitorSettings, MonitorSettingsMap, MonitorSnapshot, OriginalMonitorValues,
    RoomLightSettings, SettingsFiles, SettingsPage, UiStateStore,
};
use monitorcomfort_core::solar::GeoLocation;
use monitorcomfort_core::storage::StorageLocations;

fn hash_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn settings_equality_is_content_based_and_case_insensitive() {
    let base = ComfortSettings::default().with_monitor(
        "ACR0B70",
        MonitorSettings {
            brightness_offset: 5,
            ..MonitorSettings::default()
        },
    );
    let rebuilt = base.with_monitor(
        "ACR0B70",
        MonitorSettings {
            brightness_offset: 5,
            ..MonitorSettings::default()
        },
    );
    assert_eq!(base, rebuilt);

    let mut upper = MonitorSettingsMap::new();
    upper.insert(
        "SAM08DA",
        MonitorSettings {
            enabled: false,
            ..MonitorSettings::default()
        },
    );
    let mut lower = MonitorSettingsMap::new();
    lower.insert(
        "sam08da",
        MonitorSettings {
            enabled: false,
            ..MonitorSettings::default()
        },
    );
    assert_eq!(upper, lower);
    assert_eq!(hash_of(&upper), hash_of(&lower));

    assert_ne!(
        base,
        base.with_monitor(
            "ACR0B70",
            MonitorSettings {
                brightness_offset: 6,
                ..MonitorSettings::default()
            }
        )
    );
    assert_ne!(
        base,
        base.with_monitor(
            "SAM08DA",
            MonitorSettings {
                brightness_offset: 5,
                ..MonitorSettings::default()
            }
        )
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn settings_file_roundtrip_migrations_backups_and_normalization() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let settings_path = dir.join("settings.json");

    // Missing file returns defaults
    let missing = SettingsFiles::settings(dir).load();
    assert!(!missing.existed);
    assert!(missing.problem.is_none());
    assert_eq!(missing.value.day.brightness, 60);
    assert_eq!(missing.value.location, GeoLocation::new(59.33, 18.07).ok());

    // Round-trip save & load
    let file = SettingsFiles::settings(dir);
    let saved = ComfortSettings {
        location: GeoLocation::new(59.3293, 18.0686).ok(),
        night_start: NaiveTime::from_hms_opt(23, 15, 0).unwrap(),
        night: DisplayProfile::new(10, 3000),
        room_light: RoomLightSettings {
            on_time: NaiveTime::from_hms_opt(17, 30, 0).unwrap(),
            off_time: NaiveTime::from_hms_opt(1, 0, 0).unwrap(),
            curve: true,
            colour: LightColour::Warm,
            ..RoomLightSettings::default()
        },
        ..ComfortSettings::default()
    }
    .with_monitor(
        "SAM08DA",
        MonitorSettings {
            brightness_offset: -20,
            ..MonitorSettings::default()
        },
    );
    file.save(&saved).unwrap();
    let loaded_res = file.load();
    assert!(!loaded_res.migrated);
    assert_eq!(loaded_res.value.location, saved.location);
    assert_eq!(
        loaded_res.value.night_start,
        NaiveTime::from_hms_opt(23, 15, 0).unwrap()
    );
    assert_eq!(loaded_res.value.night, DisplayProfile::new(10, 3000));
    assert_eq!(loaded_res.value.room_light, saved.room_light);
    assert_eq!(
        loaded_res.value.for_monitor("sam08da").brightness_offset,
        -20
    );
    assert!(!dir.join("settings.json.tmp").exists());

    // JSONC comments and trailing commas are tolerated
    fs::write(
        &settings_path,
        r#"{
            // hand-edited comment
            "schemaVersion": 3,
            "day": { "brightness": 75, "kelvin": 6000, /* block comment */ },
        }"#,
    )
    .unwrap();
    let jsonc_loaded = file.load();
    assert!(jsonc_loaded.problem.is_none());
    assert_eq!(jsonc_loaded.value.day, DisplayProfile::new(75, 6000));
    assert_eq!(jsonc_loaded.value.evening, DisplayProfile::new(35, 4500));

    // Legacy camera calibration without cameraId
    fs::write(
        &settings_path,
        r#"{ "schemaVersion": 3, "cameraLight": { "enabled": true, "response": { "gamma": 1.25, "gainCurve": [] }, "calibration": { "bright": { "stops": -1.2, "brightness": 70 } } } }"#,
    )
    .unwrap();
    let legacy_cam = file.load();
    assert!(legacy_cam.problem.is_none());
    assert!(legacy_cam.value.camera_light.camera_id.is_none());
    assert_eq!(
        legacy_cam
            .value
            .camera_light
            .calibration
            .unwrap()
            .bright
            .unwrap()
            .brightness,
        70
    );
    assert!(legacy_cam.value.camera_light.is_ready());

    // Corrupt file falls back and creates .unreadable.bak
    fs::write(&settings_path, "{ not json").unwrap();
    let corrupt = file.load();
    assert!(corrupt.problem.is_some());
    assert_eq!(corrupt.value.day.brightness, 60);
    assert_eq!(
        fs::read_to_string(dir.join("settings.json.unreadable.bak")).unwrap(),
        "{ not json"
    );

    // Newer schema version is refused
    fs::write(
        &settings_path,
        r#"{ "schemaVersion": 99, "day": { "brightness": 5, "kelvin": 6500 } }"#,
    )
    .unwrap();
    let newer = file.load();
    assert!(newer.problem.as_deref().unwrap().contains("newer version"));
    assert_eq!(newer.value.day.brightness, 60);
    assert!(dir.join("settings.json.unreadable.bak").exists());

    // Unversioned v0 file migrates and backs up .v0.bak
    let v0 = r#"{ "day": { "brightness": 70, "kelvin": 6000 } }"#;
    fs::write(&settings_path, v0).unwrap();
    let res_v0 = file.load();
    assert_eq!(res_v0.value.day, DisplayProfile::new(70, 6000));
    assert_eq!(
        res_v0.value.schema_version,
        ComfortSettings::CURRENT_SCHEMA_VERSION
    );
    assert_eq!(
        fs::read_to_string(dir.join("settings.json.v0.bak")).unwrap(),
        v0
    );

    // v1 calibration migration -> v3
    let v1 = r#"{ "schemaVersion": 1, "cameraLight": { "enabled": true, "calibration": { "referenceStops": -0.55, "referenceBrightness": 60 } } }"#;
    fs::write(&settings_path, v1).unwrap();
    let res_v1 = file.load();
    assert!(res_v1.migrated);
    assert_eq!(
        res_v1.value.camera_light.calibration.unwrap().bright,
        Some(CalibrationPoint::new(-0.55, 60))
    );
    assert!(res_v1.value.camera_light.calibration.unwrap().dim.is_none());
    assert_eq!(
        fs::read_to_string(dir.join("settings.json.v1.bak")).unwrap(),
        v1
    );

    // v2 room light AtSunrise -> 07:00
    let v2_sunrise = r#"{ "schemaVersion": 2, "roomLight": { "enabled": true, "onMinutesAfterSunset": 30, "offAt": "AtSunrise", "offTime": "23:00:00", "colour": "Warm", "level": "Bright" } }"#;
    fs::write(&settings_path, v2_sunrise).unwrap();
    let res_v2 = file.load();
    assert!(res_v2.migrated);
    assert_eq!(
        res_v2.value.room_light,
        RoomLightSettings {
            enabled: true,
            on_time: NaiveTime::from_hms_opt(16, 0, 0).unwrap(),
            off_time: NaiveTime::from_hms_opt(7, 0, 0).unwrap(),
            curve: false,
            colour: LightColour::Warm,
            level: LightLevel::Bright,
        }
    );
    assert_eq!(
        fs::read_to_string(dir.join("settings.json.v2.bak")).unwrap(),
        v2_sunrise
    );

    // v2 room light AtTime preserves offTime
    fs::write(
        &settings_path,
        r#"{ "schemaVersion": 2, "roomLight": { "onMinutesAfterSunset": -20, "offAt": "AtTime", "offTime": "22:15:00" } }"#,
    )
    .unwrap();
    let at_time = file.load().value.room_light;
    assert_eq!(
        at_time.off_time,
        NaiveTime::from_hms_opt(22, 15, 0).unwrap()
    );
    assert_eq!(at_time.on_time, NaiveTime::from_hms_opt(16, 0, 0).unwrap());

    // Raw migration checks
    let raw_v2: serde_json::Map<String, serde_json::Value> = serde_json::from_str(
        r#"{ "schemaVersion": 2, "roomLight": { "onMinutesAfterSunset": 45, "offAt": "AtSunrise", "offTime": "23:00:00" } }"#,
    )
    .unwrap();
    let migrated = SettingsFiles::migrate_settings(raw_v2, 2);
    let rl = migrated["roomLight"].as_object().unwrap();
    assert!(!rl.contains_key("onMinutesAfterSunset"));
    assert!(!rl.contains_key("offAt"));
    assert_eq!(rl["onTime"].as_str(), Some("16:00:00"));
    assert_eq!(rl["offTime"].as_str(), Some("07:00:00"));

    // Out-of-range location is rejected on load
    fs::write(
        &settings_path,
        r#"{ "schemaVersion": 1, "location": { "latitude": 200, "longitude": 0 } }"#,
    )
    .unwrap();
    let bad_loc = file.load();
    assert!(
        bad_loc
            .problem
            .as_deref()
            .unwrap()
            .contains("invalid values")
    );
    assert_eq!(bad_loc.value.location, GeoLocation::new(59.33, 18.07).ok());

    // Normalize clamps and reports
    let bad = ComfortSettings {
        day: DisplayProfile::new(150, 9000),
        fullscreen: FullscreenSettings {
            other_monitor_brightness_percent: -5,
            ..FullscreenSettings::default()
        },
        ..ComfortSettings::default()
    };
    let (norm, corrections) = bad.normalize();
    assert_eq!(norm.day, DisplayProfile::new(100, 6500));
    assert_eq!(norm.fullscreen.other_monitor_brightness_percent, 0);
    assert_eq!(corrections.len(), 3);
    assert_eq!(
        ComfortSettings::default().normalize().1,
        Vec::<String>::new()
    );

    // No computed properties in saved JSON
    file.save(&ComfortSettings {
        camera_light: CameraLightSettings {
            enabled: true,
            calibration: Some(AmbientCalibration::new(
                Some(CalibrationPoint::new(2.0, 60)),
                Some(CalibrationPoint::new(-1.0, 20)),
            )),
            ..CameraLightSettings::default()
        },
        ..ComfortSettings::default()
    })
    .unwrap();
    let orig_file = SettingsFiles::originals(dir);
    let snap = MonitorSnapshot {
        monitor_id: "ACR0B70".to_owned(),
        name: "KA242Y".to_owned(),
        captured_at: DateTime::UNIX_EPOCH,
        brightness: Some(60),
        colour_preset: None,
        red_gain: None,
        green_gain: None,
        blue_gain: None,
    };
    let later = MonitorSnapshot {
        brightness: Some(15),
        ..snap.clone()
    };
    let originals = OriginalMonitorValues::default()
        .with_first_capture(snap)
        .with_first_capture(later);
    assert_eq!(originals.monitors.len(), 1);
    assert_eq!(originals.monitors[0].brightness, Some(60));
    orig_file.save(&originals).unwrap();

    let combined = fs::read_to_string(&settings_path).unwrap()
        + &fs::read_to_string(dir.join("original-monitor-settings.json")).unwrap();
    for forbidden in ["isReady", "hasAnyPoint", "brightestStops", "isComplete"] {
        assert!(!combined.contains(forbidden), "unexpected {forbidden}");
    }
}

#[test]
fn ui_state_store_persistence_and_error_recovery() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let state_path = dir.join("ui-state.json");

    let warnings = std::cell::RefCell::new(Vec::new());
    {
        let mut store = UiStateStore::new(SettingsFiles::ui_state_file(dir), |w| {
            warnings.borrow_mut().push(w);
        });
        assert_eq!(store.settings_page(), SettingsPage::General);
        assert_eq!(warnings.borrow().len(), 0);
        assert!(!state_path.exists());

        store.remember_settings_page(SettingsPage::General);
        assert!(!state_path.exists());

        store.remember_settings_page(SettingsPage::RoomLights);
    }
    assert_eq!(warnings.borrow().len(), 0);
    assert!(
        fs::read_to_string(&state_path)
            .unwrap()
            .contains("\"settingsPage\": \"RoomLights\"")
    );
    assert!(!dir.join("ui-state.json.tmp").exists());
    assert!(!dir.join("settings.json").exists());

    let reloaded = UiStateStore::new(SettingsFiles::ui_state_file(dir), |_| {});
    assert_eq!(reloaded.settings_page(), SettingsPage::RoomLights);

    // Unknown page name falls back and backs up
    fs::write(
        &state_path,
        r#"{ "schemaVersion": 1, "settingsPage": "Gamepad" }"#,
    )
    .unwrap();
    let mut w_unknown = Vec::new();
    let store_unknown = UiStateStore::new(SettingsFiles::ui_state_file(dir), |w| w_unknown.push(w));
    assert_eq!(store_unknown.settings_page(), SettingsPage::General);
    assert_eq!(w_unknown.len(), 1);
    assert!(dir.join("ui-state.json.unreadable.bak").exists());

    // Out-of-range page number falls back
    fs::write(&state_path, r#"{ "schemaVersion": 1, "settingsPage": 99 }"#).unwrap();
    let mut w_num = Vec::new();
    let store_num = UiStateStore::new(SettingsFiles::ui_state_file(dir), |w| w_num.push(w));
    assert_eq!(store_num.settings_page(), SettingsPage::General);
    assert_eq!(w_num.len(), 1);

    // Newer schema falls back
    fs::write(
        &state_path,
        r#"{ "schemaVersion": 2, "settingsPage": "Camera" }"#,
    )
    .unwrap();
    let mut w_newer = Vec::new();
    let store_newer = UiStateStore::new(SettingsFiles::ui_state_file(dir), |w| w_newer.push(w));
    assert_eq!(store_newer.settings_page(), SettingsPage::General);
    assert_eq!(w_newer.len(), 1);

    // Write failure warns and still updates in-memory state
    fs::remove_file(&state_path).unwrap();
    let mut w_fail = Vec::new();
    let mut store_fail = UiStateStore::new(SettingsFiles::ui_state_file(dir), |w| w_fail.push(w));
    fs::create_dir(&state_path).unwrap();
    store_fail.remember_settings_page(SettingsPage::Monitors);
    assert_eq!(store_fail.settings_page(), SettingsPage::Monitors);
    assert_eq!(w_fail.len(), 1);
}

#[test]
fn storage_locations_resolve_and_create_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let roaming = tmp.path().join("roaming");
    let local = tmp.path().join("local");
    let cache = tmp.path().join("cache");
    let default_logs = local.join("MonitorComfort").join("logs");

    let unset = StorageLocations::resolve(&roaming, &local, None);
    assert_eq!(unset.log_directory, default_logs);
    assert!(unset.warning.is_none());

    for empty in ["", "   "] {
        let loc = StorageLocations::resolve(&roaming, &local, Some(empty));
        assert_eq!(loc.log_directory, default_logs);
        assert!(loc.warning.is_none());
    }

    let cache_str = cache.to_str().unwrap();
    let overridden = StorageLocations::resolve(&roaming, &local, Some(cache_str));
    assert_eq!(overridden.log_directory, cache.join("logs"));
    assert_eq!(overridden.default_log_directory, default_logs);
    assert!(overridden.warning.is_none());
    assert_eq!(
        overridden.settings_directory,
        roaming.join("MonitorComfort")
    );
    assert_eq!(
        overridden.instance_lock_file,
        roaming.join("MonitorComfort").join("instance.lock")
    );

    for rel in ["cache/mc", "cache", "./cache"] {
        let loc = StorageLocations::resolve(&roaming, &local, Some(rel));
        assert_eq!(loc.log_directory, default_logs);
        let warn = loc.warning.as_deref().unwrap();
        assert!(warn.contains(StorageLocations::CACHE_DIR_VARIABLE));
        assert!(warn.contains(rel));
    }

    #[cfg(windows)]
    for win_rel in [r"\cache", "D:cache"] {
        let loc = StorageLocations::resolve(&roaming, &local, Some(win_rel));
        assert_eq!(loc.log_directory, default_logs);
        assert!(loc.warning.is_some());
    }

    let created = overridden.create_directories().unwrap();
    assert!(roaming.join("MonitorComfort").is_dir());
    assert!(cache.join("logs").is_dir());
    assert!(!local.join("MonitorComfort").exists());
    assert!(created.warning.is_none());

    // Blocked override falls back to default logs
    let tmp2 = tempfile::tempdir().unwrap();
    let blocker = tmp2.path().join("blocker");
    fs::write(&blocker, "not a folder").unwrap();
    let local2 = tmp2.path().join("local");
    let fallback = StorageLocations::resolve(
        tmp2.path().join("roaming"),
        &local2,
        Some(blocker.to_str().unwrap()),
    )
    .create_directories()
    .unwrap();
    let expected_default2 = local2.join("MonitorComfort").join("logs");
    assert_eq!(fallback.log_directory, expected_default2);
    assert!(expected_default2.is_dir());
    assert!(
        fallback
            .warning
            .as_deref()
            .unwrap()
            .contains("cannot be created")
    );
}

#[test]
fn concurrent_reads_of_settings_file_never_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let dir: PathBuf = tmp.path().to_path_buf();
    let file = SettingsFiles::settings(&dir);
    file.save(&ComfortSettings::default()).unwrap();

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let d = dir.clone();
            thread::spawn(move || {
                let f = SettingsFiles::settings(&d);
                for _ in 0..20 {
                    let res = f.load();
                    assert!(res.problem.is_none());
                    assert_eq!(res.value.day.brightness, 60);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn partial_monitor_settings_entries_keep_defaults_and_excess_entries_are_capped() {
    let tmp = tempfile::tempdir().unwrap();
    let file = SettingsFiles::settings(tmp.path());
    fs::write(
        tmp.path().join("settings.json"),
        r#"{ "schemaVersion": 3, "monitors": { "ACR0B70": { "brightnessOffset": 5 } } }"#,
    )
    .unwrap();

    let loaded = file.load();
    assert!(loaded.problem.is_none(), "unexpected {:?}", loaded.problem);
    assert_eq!(
        loaded.value.for_monitor("ACR0B70"),
        MonitorSettings {
            enabled: true,
            brightness_offset: 5,
            neutral_gain: 50,
        }
    );

    let mut huge = ComfortSettings::default();
    for i in 0..80 {
        huge = huge.with_monitor(&format!("MON{i:03}"), MonitorSettings::default());
    }
    huge = huge.with_monitor(&"X".repeat(300), MonitorSettings::default());
    let (normalized, corrections) = huge.normalize();
    assert!(normalized.monitors.len() <= 64);
    assert!(
        corrections
            .iter()
            .any(|msg| msg.contains("excess monitor setting"))
    );
}
