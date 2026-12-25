use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, FixedOffset, NaiveTime, TimeZone, Utc};
use monitorcomfort_core::clock::FakeClock;
use monitorcomfort_core::colour::RgbGains;
use monitorcomfort_core::context::{FullscreenCandidate, FullscreenRule, PixelRect, SettledValue};
use monitorcomfort_core::monitors::{
    Capabilities, MonitorIdentity, MonitorLevels, MonitorSupport, MonitorSupportCache,
    MonitorSupportRules, ReplanSchedule, VcpCode, VcpWrite, WritePolicy,
};
use monitorcomfort_core::planning::{AmbientSource, ComfortPlanner, Phase, RoomLightCurve};
use monitorcomfort_core::settings::{
    ComfortSettings, DisplayProfile, FullscreenSettings, LightColour, LightLevel, MonitorSettings,
    MonitorSnapshot, OriginalMonitorValues, RoomLightSettings,
};
use monitorcomfort_core::solar::GeoLocation;

const ACER: &str = "ACR0B70";
const SAMSUNG: &str = "SAM08DA";

const ACER_CAPABILITIES: &str = "(prot(monitor)type(LCD))model(ACER)cmds(01 02 03 07 0C E3 F3)vcp(04 10 12 14(05 06 08 0B) 16 18 1A 59 5A 5B 5C 5D 5E 60(01 11)  9B 9C 9D 9E 9F A0 CC(01 02 03 04 05 06 07 08 09 0a 0c 0d 0e 14 16 1E) D6(01 02 04 05) E0(00 04 05) E1(01 05 06) E2(00 01 02 03 04 09 0C 0D 14 15 16) E3 E4 E5 E7(00 01 02) E8(00 01 02 03 04)) mswhql(1)asset_eep(40)mccs_ver(2.2))";
const SAMSUNG_CAPABILITIES: &str = "(prot(monitor)type(LCD)model(370)mccs_ver(2.0)vcp(04 05 08 10 12 14(03 04 02 07 08 0B) 16 18 1A 60(01 05) 87 B0(01 02) B6 C6 C8 C9 D6(01 04) DC(01 02 03 04 05 06 F0 F1 F2 F9 FA FB) DB(00 04 FD FE) DF E8(00 07 09 0A FE) E9 EB(00 01 09 FD) EC(00 01 02 03 04 06 05) F0(00 01 02 03) F2 F3(00 01 02) F6 F7(00 02 03) )mswhql(1))";

fn stockholm() -> GeoLocation {
    GeoLocation::new(59.3293, 18.0686).unwrap()
}

fn winter() -> FixedOffset {
    FixedOffset::east_opt(3600).unwrap()
}

fn summer() -> FixedOffset {
    FixedOffset::east_opt(7200).unwrap()
}

fn utc(year: i32, month: u32, day: u32, hour: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, 0)
        .unwrap()
}

fn both_monitors() -> Vec<String> {
    vec![ACER.to_owned(), SAMSUNG.to_owned()]
}

fn no_room_light() -> ComfortSettings {
    ComfortSettings {
        location: Some(stockholm()),
        room_light: RoomLightSettings {
            enabled: false,
            ..RoomLightSettings::default()
        },
        ..ComfortSettings::default()
    }
}

fn neutral_room_light() -> ComfortSettings {
    ComfortSettings {
        room_light: RoomLightSettings {
            enabled: true,
            on_time: NaiveTime::from_hms_opt(16, 0, 0).unwrap(),
            off_time: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
            colour: LightColour::Neutral,
            level: LightLevel::Normal,
            ..RoomLightSettings::default()
        },
        ..no_room_light()
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn comfort_planner_profiles_ramps_room_light_curve_offsets_and_fullscreen() {
    let monitors = both_monitors();

    let day_plan = ComfortPlanner::plan(
        &utc(2026, 6, 21, 11, 0).with_timezone(&summer()),
        &no_room_light(),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(day_plan.phase, Phase::Day);
    assert_eq!(day_plan.brightness, 60);
    assert_eq!(day_plan.kelvin, 6500);

    let evening_plan = ComfortPlanner::plan(
        &utc(2026, 12, 21, 16, 0).with_timezone(&winter()),
        &no_room_light(),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(evening_plan.phase, Phase::Evening);
    assert_eq!(evening_plan.brightness, 35);
    assert_eq!(evening_plan.kelvin, 4500);

    let night_plan = ComfortPlanner::plan(
        &utc(2026, 12, 21, 22, 30).with_timezone(&winter()),
        &no_room_light(),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(night_plan.phase, Phase::Night);
    assert_eq!(night_plan.source, AmbientSource::Schedule);
    assert_eq!(night_plan.brightness, 15);
    assert_eq!(night_plan.kelvin, 3400);

    let ramp_plan = ComfortPlanner::plan(
        &utc(2026, 12, 21, 22, 0).with_timezone(&winter()),
        &no_room_light(),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(ramp_plan.brightness, 22);
    assert_eq!(ramp_plan.kelvin, 3767);

    let lit_night = ComfortPlanner::plan(
        &utc(2026, 12, 21, 22, 30).with_timezone(&winter()),
        &neutral_room_light(),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(lit_night.source, AmbientSource::RoomModel);
    assert_eq!(lit_night.brightness, 40);
    assert_eq!(lit_night.kelvin, 3676);

    let mut warm_settings = neutral_room_light();
    warm_settings.room_light.colour = LightColour::Warm;
    assert_eq!(
        ComfortPlanner::plan(
            &utc(2026, 12, 21, 22, 30).with_timezone(&winter()),
            &warm_settings,
            stockholm(),
            &monitors,
            None,
            None,
            None,
        )
        .kelvin,
        3010
    );

    let mut warm_dim = warm_settings.clone();
    warm_dim.room_light.level = LightLevel::Dim;
    let eve_warm = ComfortPlanner::plan(
        &utc(2026, 12, 21, 16, 0).with_timezone(&winter()),
        &warm_dim,
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(eve_warm.brightness, 35);
    assert_eq!(eve_warm.kelvin, 4500);

    let fs_plan = ComfortPlanner::plan(
        &utc(2026, 12, 21, 16, 0).with_timezone(&winter()),
        &no_room_light(),
        stockholm(),
        &monitors,
        Some(ACER),
        None,
        None,
    );
    assert_eq!(fs_plan.targets[0].brightness, 35);
    assert_eq!(fs_plan.targets[1].brightness, 7);
    assert_eq!(fs_plan.targets[1].kelvin, 4500);

    let no_fs_dim = ComfortSettings {
        fullscreen: FullscreenSettings {
            dim_other_monitors: false,
            ..FullscreenSettings::default()
        },
        ..no_room_light()
    };
    let fs_off = ComfortPlanner::plan(
        &utc(2026, 12, 21, 16, 0).with_timezone(&winter()),
        &no_fs_dim,
        stockholm(),
        &monitors,
        Some(ACER),
        None,
        None,
    );
    assert_eq!(fs_off.targets[1].brightness, 35);

    let with_offsets = no_room_light()
        .with_monitor(
            SAMSUNG,
            MonitorSettings {
                brightness_offset: -10,
                ..MonitorSettings::default()
            },
        )
        .with_monitor(
            ACER,
            MonitorSettings {
                brightness_offset: 50,
                ..MonitorSettings::default()
            },
        );
    let offset_plan = ComfortPlanner::plan(
        &utc(2026, 6, 21, 11, 0).with_timezone(&summer()),
        &with_offsets,
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(offset_plan.targets[0].brightness, 100);
    assert_eq!(offset_plan.targets[1].brightness, 50);

    let disabled_sam = no_room_light().with_monitor(
        SAMSUNG,
        MonitorSettings {
            enabled: false,
            ..MonitorSettings::default()
        },
    );
    let filtered = ComfortPlanner::plan(
        &utc(2026, 6, 21, 11, 0).with_timezone(&summer()),
        &disabled_sam,
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(filtered.targets.len(), 1);
    assert_eq!(filtered.targets[0].monitor_id, ACER);

    // Night weight ramp checks
    let night_start = NaiveTime::from_hms_opt(22, 30, 0).unwrap();
    let night_end = NaiveTime::from_hms_opt(7, 0, 0).unwrap();
    for (time_str, expected) in [
        ("12:00", 0.0),
        ("22:30", 0.0),
        ("23:00", 0.6667),
        ("02:00", 1.0),
        ("07:00", 1.0),
        ("07:15", 0.6667),
        ("08:00", 0.0),
    ] {
        let t = NaiveTime::parse_from_str(time_str, "%H:%M").unwrap();
        let w = ComfortPlanner::night_weight(t, night_start, night_end);
        assert!((w - expected).abs() < 1e-3, "at {time_str}: got {w}");
    }

    // Default room light window 16:00-23:00 local
    let default_lights = RoomLightSettings::default();
    for (h, m, expected) in [
        (14, 59, false),
        (15, 0, true),
        (21, 59, true),
        (22, 0, false),
        (5, 0, false),
    ] {
        assert_eq!(
            ComfortPlanner::is_room_lit(
                &utc(2026, 12, 21, h, m).with_timezone(&winter()),
                &default_lights
            ),
            expected
        );
    }

    // Midnight-crossing room light window 22:00-02:00 local
    let midnight_lights = RoomLightSettings {
        on_time: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
        off_time: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
        ..RoomLightSettings::default()
    };
    for (h, m, expected) in [
        (20, 59, false),
        (21, 0, true),
        (22, 0, true),
        (23, 30, true),
        (0, 59, true),
        (1, 0, false),
        (11, 0, false),
    ] {
        assert_eq!(
            ComfortPlanner::is_room_lit(
                &utc(2026, 12, 21, h, m).with_timezone(&winter()),
                &midnight_lights
            ),
            expected
        );
    }

    // Equal on/off times never lit
    let never_lit = RoomLightSettings {
        on_time: NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
        off_time: NaiveTime::from_hms_opt(20, 0, 0).unwrap(),
        ..RoomLightSettings::default()
    };
    for (h, m) in [(0, 0), (11, 0), (19, 0)] {
        assert!(!ComfortPlanner::is_room_lit(
            &utc(2026, 12, 21, h, m).with_timezone(&winter()),
            &never_lit
        ));
    }

    assert!(ComfortPlanner::is_room_lit(
        &utc(2026, 6, 21, 14, 0).with_timezone(&summer()),
        &default_lights
    ));

    // Room light curve bell
    for (frac, expected) in [
        (0.0, 0.3333),
        (0.25, 0.6667),
        (0.5, 1.0),
        (0.75, 0.6667),
        (1.0, 0.3333),
    ] {
        assert!((RoomLightCurve::factor(frac) - expected).abs() < 1e-4);
    }

    let curved_settings = |curve: bool, level: LightLevel| ComfortSettings {
        evening: DisplayProfile::new(5, 4500),
        room_light: RoomLightSettings {
            enabled: true,
            on_time: NaiveTime::from_hms_opt(18, 0, 0).unwrap(),
            off_time: NaiveTime::from_hms_opt(22, 0, 0).unwrap(),
            curve,
            colour: LightColour::Neutral,
            level,
        },
        ..no_room_light()
    };
    for (h, m, level, expected) in [
        (17, 0, LightLevel::Normal, 13),
        (17, 30, LightLevel::Normal, 17),
        (18, 0, LightLevel::Normal, 27),
        (19, 0, LightLevel::Normal, 40),
        (20, 0, LightLevel::Normal, 27),
        (20, 30, LightLevel::Normal, 17),
        (17, 0, LightLevel::Dim, 8),
        (17, 0, LightLevel::Bright, 18),
    ] {
        let p = ComfortPlanner::plan(
            &utc(2026, 12, 21, h, m).with_timezone(&winter()),
            &curved_settings(true, level),
            stockholm(),
            &monitors,
            None,
            None,
            None,
        );
        assert_eq!(p.brightness, expected);
    }

    let flat = ComfortPlanner::plan(
        &utc(2026, 12, 21, 17, 0).with_timezone(&winter()),
        &curved_settings(false, LightLevel::Normal),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    let curved = ComfortPlanner::plan(
        &utc(2026, 12, 21, 17, 0).with_timezone(&winter()),
        &curved_settings(true, LightLevel::Normal),
        stockholm(),
        &monitors,
        None,
        None,
        None,
    );
    assert_eq!(flat.brightness, 40);
    assert_eq!(flat.kelvin, curved.kelvin);
    assert_eq!(curved.source, AmbientSource::RoomModel);

    // Huge monitor list edge case
    let many_monitors: Vec<String> = (0..100).map(|i| format!("MON{i:04}")).collect();
    let huge_plan = ComfortPlanner::plan(
        &utc(2026, 6, 21, 11, 0).with_timezone(&summer()),
        &no_room_light(),
        stockholm(),
        &many_monitors,
        Some("MON0050"),
        None,
        None,
    );
    assert_eq!(huge_plan.targets.len(), 100);
    assert_eq!(huge_plan.targets[50].brightness, 60);
    assert_eq!(huge_plan.targets[0].brightness, 12);
}

#[test]
#[allow(clippy::too_many_lines)]
fn monitor_probe_cache_backoff_and_presets() {
    let start = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();

    for (failed, mins) in [
        (1, 1),
        (2, 2),
        (3, 4),
        (4, 8),
        (5, 16),
        (6, 30),
        (7, 30),
        (500, 30),
    ] {
        assert_eq!(
            ReplanSchedule::unanswered_delay(failed).unwrap(),
            Duration::from_secs(mins * 60)
        );
    }
    assert!(ReplanSchedule::unanswered_delay(0).is_err());

    let mut cache = MonitorSupportCache::new();
    assert_eq!(cache.support_of(ACER), MonitorSupport::Unknown);
    assert!(cache.needs_check(ACER, start, false, false));

    cache
        .record(ACER, MonitorSupport::BrightnessAndColour, start, false)
        .unwrap();
    assert!(!cache.needs_check(ACER, start + chrono::Duration::minutes(1), true, false));
    assert!(!cache.needs_check(ACER, start + chrono::Duration::minutes(1), false, true));
    assert_eq!(cache.support_of(ACER), MonitorSupport::BrightnessAndColour);

    cache.invalidate(ACER);
    assert!(cache.needs_check(ACER, start, false, false));
    assert_eq!(cache.support_of(ACER), MonitorSupport::BrightnessAndColour);

    cache
        .record(ACER, MonitorSupport::BrightnessAndColour, start, false)
        .unwrap();
    cache
        .record("SAM0001", MonitorSupport::BrightnessOnly, start, false)
        .unwrap();
    cache.topology_changed();
    assert!(cache.needs_check(ACER, start, false, false));
    assert!(cache.needs_check("SAM0001", start, false, false));

    let mut cache2 = MonitorSupportCache::new();
    cache2
        .record(ACER, MonitorSupport::None, start, false)
        .unwrap();
    assert!(!cache2.needs_check(ACER, start + chrono::Duration::hours(1), false, false));
    assert!(!cache2.needs_check(ACER, start + chrono::Duration::hours(1), false, true));

    let mut backoff_cache = MonitorSupportCache::new();
    let mut now = start;
    for expected in [1_i64, 2, 4, 8, 16, 30, 30] {
        backoff_cache
            .record(ACER, MonitorSupport::None, now, false)
            .unwrap();
        assert!(!backoff_cache.needs_check(
            ACER,
            now + chrono::Duration::minutes(expected) - chrono::Duration::seconds(1),
            true,
            false
        ));
        assert!(backoff_cache.needs_check(
            ACER,
            now + chrono::Duration::minutes(expected),
            true,
            false
        ));
        now += chrono::Duration::minutes(expected);
    }

    let mut settling_cache = MonitorSupportCache::new();
    for plan in 0..6 {
        let t = start + chrono::Duration::seconds(plan);
        assert!(settling_cache.needs_check(ACER, t, true, true));
        settling_cache
            .record(ACER, MonitorSupport::None, t, true)
            .unwrap();
    }
    let after = start + chrono::Duration::seconds(100);
    assert!(settling_cache.needs_check(ACER, after, true, false));
    settling_cache
        .record(ACER, MonitorSupport::None, after, false)
        .unwrap();
    assert!(!settling_cache.needs_check(ACER, after + chrono::Duration::seconds(59), true, false));
    assert!(settling_cache.needs_check(ACER, after + chrono::Duration::seconds(60), true, false));

    let mut record_cache = MonitorSupportCache::new();
    let results = [
        record_cache
            .record(ACER, MonitorSupport::BrightnessOnly, start, false)
            .unwrap(),
        record_cache
            .record(ACER, MonitorSupport::BrightnessOnly, start, false)
            .unwrap(),
        record_cache
            .record(ACER, MonitorSupport::None, start, false)
            .unwrap(),
        record_cache
            .record(ACER, MonitorSupport::None, start, false)
            .unwrap(),
    ];
    assert_eq!(results, [true, false, true, false]);
    assert!(
        record_cache
            .record(ACER, MonitorSupport::Unknown, start, false)
            .is_err()
    );

    let mut preset_cache = MonitorSupportCache::new();
    preset_cache
        .record(ACER, MonitorSupport::BrightnessAndColour, start, false)
        .unwrap();
    assert_eq!(
        preset_cache.support_of("acr0b70"),
        MonitorSupport::BrightnessAndColour
    );
    assert!(!preset_cache.in_user_preset(ACER));
    preset_cache.set_in_user_preset(ACER, true);
    assert!(preset_cache.in_user_preset("acr0b70"));
    preset_cache.invalidate(ACER);
    assert!(!preset_cache.in_user_preset(ACER));
    preset_cache.set_in_user_preset(ACER, true);
    preset_cache.topology_changed();
    assert!(!preset_cache.in_user_preset(ACER));
    preset_cache.set_in_user_preset(ACER, true);
    preset_cache.set_in_user_preset("SAM0001", true);
    preset_cache.forget_user_presets();
    assert!(!preset_cache.in_user_preset(ACER));
    assert!(!preset_cache.in_user_preset("SAM0001"));

    let written = MonitorLevels::new(40, RgbGains::new(50, 41, 33));
    assert!(WritePolicy::gains_changed_externally(
        Some(written),
        Some(MonitorLevels::new(40, RgbGains::new(52, 41, 33)))
    ));
    assert!(WritePolicy::gains_changed_externally(
        Some(written),
        Some(MonitorLevels::new(40, RgbGains::new(50, 41, 31)))
    ));
    assert!(!WritePolicy::gains_changed_externally(
        Some(written),
        Some(MonitorLevels::new(40, RgbGains::new(51, 40, 34)))
    ));
    assert!(!WritePolicy::gains_changed_externally(
        Some(written),
        Some(MonitorLevels::new(80, RgbGains::new(50, 41, 33)))
    ));
    assert!(!WritePolicy::gains_changed_externally(None, Some(written)));
    assert!(!WritePolicy::gains_changed_externally(Some(written), None));
}

#[test]
#[allow(clippy::too_many_lines)]
fn monitor_rules_capabilities_edid_fullscreen_settled_and_replan() {
    let target = MonitorLevels::new(40, RgbGains::new(50, 41, 33));
    assert_eq!(
        WritePolicy::writes(None, target),
        vec![
            VcpWrite::new(VcpCode::Brightness, 40),
            VcpWrite::new(VcpCode::RedGain, 50),
            VcpWrite::new(VcpCode::GreenGain, 41),
            VcpWrite::new(VcpCode::BlueGain, 33),
        ]
    );
    assert_eq!(
        WritePolicy::writes(
            Some(target),
            MonitorLevels::new(41, RgbGains::new(50, 39, 32))
        ),
        vec![VcpWrite::new(VcpCode::GreenGain, 39)]
    );

    let acer_caps = Capabilities::parse(Some(ACER_CAPABILITIES));
    let sam_caps = Capabilities::parse(Some(SAMSUNG_CAPABILITIES));
    assert!(acer_caps.supports_value(VcpCode::ColourPreset, 0x0B));
    assert!(!acer_caps.supports_value(VcpCode::ColourPreset, 0x04));
    assert!(sam_caps.supports_value(VcpCode::ColourPreset, 0x0B));
    assert!(sam_caps.supports_value(VcpCode::ColourPreset, 0x04));
    for caps in [&acer_caps, &sam_caps] {
        assert!(caps.supports(VcpCode::Brightness));
        assert!(caps.supports(VcpCode::RedGain));
        assert!(caps.supports(VcpCode::GreenGain));
        assert!(caps.supports(VcpCode::BlueGain));
        assert_eq!(
            MonitorSupportRules::classify(caps, true),
            MonitorSupport::BrightnessAndColour
        );
        assert_eq!(
            MonitorSupportRules::classify(caps, false),
            MonitorSupport::None
        );
    }

    assert!(!Capabilities::parse(None).supports(VcpCode::Brightness));
    assert!(!Capabilities::parse(Some("")).supports(VcpCode::Brightness));
    assert!(!Capabilities::parse(Some("(prot(monitor)type(LCD))")).supports(VcpCode::Brightness));
    assert_eq!(
        MonitorSupportRules::classify(
            &Capabilities::parse(Some("vcp(10 12 14(05 06) 16 18 1A)")),
            true
        ),
        MonitorSupport::BrightnessOnly
    );
    assert_eq!(
        MonitorSupportRules::classify(&Capabilities::none(), true),
        MonitorSupport::BrightnessOnly
    );

    // EDID monitor name + PnP hardware ID (ACR0B70)
    let mut edid = [0_u8; 128];
    // Manufacturer "ACR": A=1, C=3, R=18 -> (1<<10)|(3<<5)|18 = 0x0472
    edid[8] = 0x04;
    edid[9] = 0x72;
    // Product 0x0B70 little-endian
    edid[10] = 0x70;
    edid[11] = 0x0B;
    let desc = [
        0, 0, 0, 0xFC, 0, b'K', b'A', b'2', b'4', b'2', b'Y', b' ', b'E', b'\n', b' ', b' ', b' ',
        b' ',
    ];
    edid[72..90].copy_from_slice(&desc);
    assert_eq!(
        MonitorIdentity::name_from_edid(&edid).as_deref(),
        Some("KA242Y E")
    );
    assert_eq!(
        MonitorIdentity::hardware_id_from_edid(&edid).as_deref(),
        Some("ACR0B70")
    );
    assert_eq!(MonitorIdentity::name_from_edid(&[0_u8; 128]), None);
    assert_eq!(MonitorIdentity::name_from_edid(&[0_u8; 60]), None);
    assert_eq!(MonitorIdentity::hardware_id_from_edid(&[0_u8; 8]), None);

    assert_eq!(
        MonitorIdentity::parse_device_interface(Some(
            r"\\?\DISPLAY#ACR0B70#5&27c96da4&0&UID28928#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}"
        )),
        Some(("ACR0B70".to_owned(), "5&27c96da4&0&UID28928".to_owned()))
    );
    assert_eq!(MonitorIdentity::parse_device_interface(None), None);
    assert_eq!(MonitorIdentity::parse_device_interface(Some("")), None);
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some(r"\\.\DISPLAY1")),
        None
    );

    // Fullscreen rules & StartupRobustnessTests
    let primary = PixelRect::new(0, 0, 1920, 1080);
    let secondary = PixelRect::new(1920, 0, 3840, 1080);
    assert!(FullscreenRule::covers(
        secondary,
        secondary,
        "UnityWndClass"
    ));
    assert!(FullscreenRule::covers(
        PixelRect::new(1912, -8, 3848, 1088),
        secondary,
        "Chrome_WidgetWin_1"
    ));
    assert!(!FullscreenRule::covers(
        PixelRect::new(0, 0, 1920, 1032),
        primary,
        "Chrome_WidgetWin_1"
    ));
    assert!(!FullscreenRule::covers(primary, primary, "Progman"));
    assert!(!FullscreenRule::covers(primary, primary, "WorkerW"));

    let game = |monitor: PixelRect, on_primary: bool, shell_reports: bool| FullscreenCandidate {
        window: monitor,
        monitor,
        window_class: "UnityWndClass".to_owned(),
        visible: true,
        cloaked: false,
        extended_style: 0,
        on_primary_monitor: on_primary,
        shell_reports_fullscreen: shell_reports,
    };
    assert!(FullscreenRule::is_fullscreen(&game(primary, true, true)));
    assert!(!FullscreenRule::is_fullscreen(&game(primary, true, false)));
    assert!(FullscreenRule::is_fullscreen(&game(
        secondary, false, false
    )));

    for cls in [
        "Windows.UI.Core.CoreWindow",
        "XamlExplorerHostIslandWindow",
        "MultitaskingViewFrame",
        "ForegroundStaging",
    ] {
        let mut c = game(secondary, false, false);
        c.window_class = cls.to_owned();
        assert!(!FullscreenRule::is_fullscreen(&c));
    }
    for style in [0x80, 0x0800_0000, 0x20] {
        let mut c = game(secondary, false, false);
        c.extended_style = style;
        assert!(!FullscreenRule::is_fullscreen(&c));
    }
    let mut hidden = game(secondary, false, false);
    hidden.visible = false;
    assert!(!FullscreenRule::is_fullscreen(&hidden));
    let mut cloaked = game(secondary, false, false);
    cloaked.cloaked = true;
    assert!(!FullscreenRule::is_fullscreen(&cloaked));

    // SettledValue
    let clock = Arc::new(FakeClock::new(DateTime::UNIX_EPOCH));
    let mut settled = SettledValue::new(None::<String>, Duration::from_secs(3), clock.clone());
    assert!(!settled.observe(Some(ACER.to_owned())));
    clock.advance(Duration::from_secs(2));
    assert!(!settled.observe(Some(ACER.to_owned())));
    assert_eq!(settled.current(), &None);
    clock.advance(Duration::from_secs(1));
    assert!(settled.observe(Some(ACER.to_owned())));
    assert_eq!(settled.current().as_deref(), Some(ACER));

    assert!(!settled.observe(None));
    clock.advance(Duration::from_secs(2));
    assert!(!settled.observe(Some(ACER.to_owned())));
    clock.advance(Duration::from_secs(5));
    assert!(!settled.observe(Some(ACER.to_owned())));
    assert_eq!(settled.current().as_deref(), Some(ACER));

    // ReplanSchedule
    let mut sched = ReplanSchedule::new();
    assert!(!sched.is_settling());
    assert_eq!(sched.next_delay(), Duration::from_secs(60));
    sched.displays_changed();
    let mut settling = Vec::new();
    let mut delays = Vec::new();
    for _ in 0..7 {
        settling.push(sched.is_settling());
        delays.push(sched.next_delay().as_secs());
    }
    assert_eq!(settling, vec![true, true, true, true, true, true, false]);
    assert_eq!(delays, vec![2, 3, 5, 10, 20, 60, 60]);

    sched.displays_changed();
    sched.next_delay();
    sched.next_delay();
    sched.displays_changed();
    assert_eq!(sched.next_delay(), Duration::from_secs(2));

    // Snapshot completeness
    let partial_no_brightness = MonitorSnapshot {
        monitor_id: ACER.to_owned(),
        name: "KA242Y".to_owned(),
        captured_at: DateTime::UNIX_EPOCH,
        brightness: None,
        colour_preset: Some(5),
        red_gain: None,
        green_gain: None,
        blue_gain: None,
    };
    assert!(!partial_no_brightness.is_complete());
    assert_eq!(
        OriginalMonitorValues::default()
            .with_first_capture(partial_no_brightness)
            .monitors,
        Vec::<MonitorSnapshot>::new()
    );

    let partial_colour = MonitorSnapshot {
        monitor_id: ACER.to_owned(),
        name: "KA242Y".to_owned(),
        captured_at: DateTime::UNIX_EPOCH,
        brightness: Some(60),
        colour_preset: Some(5),
        red_gain: Some(50),
        green_gain: None,
        blue_gain: None,
    };
    assert!(!partial_colour.is_complete());

    let full = MonitorSnapshot {
        monitor_id: ACER.to_owned(),
        name: "KA242Y".to_owned(),
        captured_at: DateTime::UNIX_EPOCH,
        brightness: Some(60),
        colour_preset: Some(5),
        red_gain: Some(50),
        green_gain: Some(50),
        blue_gain: Some(50),
    };
    let brightness_only = MonitorSnapshot {
        monitor_id: "DEL0001".to_owned(),
        name: "Basic".to_owned(),
        captured_at: DateTime::UNIX_EPOCH,
        brightness: Some(70),
        colour_preset: None,
        red_gain: None,
        green_gain: None,
        blue_gain: None,
    };
    assert!(full.is_complete());
    assert!(brightness_only.is_complete());
}

#[test]
fn device_interface_rejects_traversal_and_matches_linux_connector_aliases() {
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some(
            r"\\?\DISPLAY#ACR0B70#5&27c96da4&0&UID28928#{e6f07b5f}"
        )),
        Some(("ACR0B70".to_owned(), "5&27c96da4&0&UID28928".to_owned()))
    );
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some(r"\\?\DISPLAY#..\EVIL#1234#{g}")),
        None
    );
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some(r"\\?\DISPLAY#A\B#1234#{g}")),
        None
    );
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some("\\\\?\\DISPLAY#A/B#1234#{g}")),
        None
    );
    assert_eq!(
        MonitorIdentity::parse_device_interface(Some("\\\\?\\DISPLAY#ACR\n0#1234#{g}")),
        None
    );
    let long = format!("\\\\?\\DISPLAY#{}#1234#{{g}}", "A".repeat(200));
    assert_eq!(MonitorIdentity::parse_device_interface(Some(&long)), None);

    assert!(MonitorIdentity::same_display_device("HDMI-A-1", "HDMI-1"));
    assert!(MonitorIdentity::same_display_device("HDMI-1", "HDMI-A-1"));
    assert!(MonitorIdentity::same_display_device(
        "DisplayPort-0",
        "DP-0"
    ));
    assert!(MonitorIdentity::same_display_device(
        r"\\.\DISPLAY1",
        r"\\.\display1"
    ));
    assert!(!MonitorIdentity::same_display_device("HDMI-A-1", "HDMI-2"));
}
