use chrono::{DateTime, Duration, FixedOffset, NaiveTime, TimeZone, Utc};
use monitorcomfort_core::ambient::{
    AmbientCalibration, AmbientMapping, AmbientReading, AmbientSmoothing, CalibrationLevel,
    CalibrationPoint, CameraChoice, CameraDevice, CameraLimits, CameraOpenError, CameraResponse,
    CameraSetting, ControlRange, FrameSize, GainPoint, LockedMetering,
};
use monitorcomfort_core::planning::{AmbientSource, ComfortPlanner};
use monitorcomfort_core::settings::{
    CameraLightSettings, ComfortSettings, MonitorSettings, RoomLightSettings, SettingsFiles,
};
use monitorcomfort_core::solar::GeoLocation;

const GAMMA: f64 = 1.25;

fn exposure_sweep() -> Vec<(i32, f64)> {
    vec![
        (-9, 0.001),
        (-8, 0.001 * 2_f64.powf(1.25)),
        (-7, 0.001 * 2_f64.powf(2.5)),
        (-6, 0.001 * 2_f64.powf(3.75)),
        (-5, 0.001 * 2_f64.powf(5.0)),
        (-4, 0.001 * 2_f64.powf(6.25)),
        (-3, 0.001 * 2_f64.powf(7.5)),
    ]
}

fn gain_sweep() -> Vec<(i32, f64)> {
    vec![
        (0, 0.02),
        (128, 0.02 * 2_f64.powf(1.25)),
        (255, 0.02 * 2_f64.powf(2.5)),
    ]
}

fn synthetic_response() -> CameraResponse {
    CameraResponse::new(
        GAMMA,
        vec![
            GainPoint::new(0, 0.0),
            GainPoint::new(128, 1.0),
            GainPoint::new(255, 2.0),
        ],
    )
}

fn assert_close(actual: f64, expected: f64, eps: f64) {
    assert!(
        (actual - expected).abs() <= eps,
        "expected {expected}, got {actual}"
    );
}

#[test]
fn camera_response_fit_and_light_stops() {
    let response = CameraResponse::fit(&exposure_sweep(), &gain_sweep()).unwrap();
    assert_close(response.gamma, 1.25, 1e-6);
    assert_close(response.gain_stops(0), 0.0, 1e-6);
    assert_close(response.gain_stops(128), 1.0, 1e-6);
    assert_close(response.gain_stops(255), 2.0, 1e-6);

    let mut with_clipped = exposure_sweep();
    with_clipped.push((-2, 0.9));
    assert_close(
        CameraResponse::fit(&with_clipped, &gain_sweep())
            .unwrap()
            .gamma,
        1.25,
        1e-6,
    );

    assert!(CameraResponse::fit(&[(-5, 0.03), (-4, 0.07)], &gain_sweep()).is_none());
    assert!(CameraResponse::fit(&[(-6, 0.05), (-5, 0.05), (-4, 0.05)], &gain_sweep()).is_none());
    assert!(CameraResponse::fit(&exposure_sweep(), &[(0, 0.02)]).is_none());
    assert!(CameraResponse::fit(&[], &[]).is_none());

    let monotonic = CameraResponse::fit(
        &exposure_sweep(),
        &[(0, 0.02), (64, 0.05), (128, 0.04), (255, 0.1)],
    )
    .unwrap();
    assert!(monotonic.gain_stops(128) >= monotonic.gain_stops(64));

    let resp = synthetic_response();
    assert_close(resp.gain_stops(64), 0.5, 1e-6);
    assert_close(resp.gain_stops(-10), 0.0, 1e-6);
    assert_close(resp.gain_stops(300), 2.0, 1e-6);

    assert_close(resp.light_stops(0.25, -4, 0).unwrap(), 2.4, 1e-6);
    let a = resp.light_stops(0.25, -4, 0).unwrap();
    let b = resp.light_stops(0.25, -5, 128).unwrap();
    assert_close(a, b, 1e-6);

    let dim = resp.light_stops(0.1, -4, 0).unwrap();
    let bright = resp.light_stops(0.1 * 2_f64.powf(GAMMA), -4, 0).unwrap();
    assert_close(bright - dim, 1.0, 1e-6);

    assert!(resp.light_stops(0.0, -4, 0).is_none());
    assert!(resp.light_stops(-0.1, -4, 0).is_none());
    assert!(resp.light_stops(f64::NAN, -4, 0).is_none());
}

#[test]
fn ambient_mapping_brightness_freshness_and_colour() {
    let cal = AmbientCalibration::new(Some(CalibrationPoint::new(2.4, 45)), None);
    for (stops, expected) in [(2.4, 45), (3.4, 55), (0.4, 25), (-10.0, 5), (20.0, 100)] {
        assert_eq!(
            AmbientMapping::brightness(cal, stops, 10.0).unwrap(),
            expected
        );
    }
    assert!(AmbientMapping::brightness(AmbientCalibration::empty(), 0.0, 10.0).is_err());

    let at = Utc.with_ymd_and_hms(2026, 10, 7, 12, 0, 0).unwrap();
    let reading = AmbientReading::new(at, 2.0, Some(4000));
    assert!(AmbientMapping::is_fresh(
        &reading,
        at + Duration::minutes(30)
    ));
    assert!(!AmbientMapping::is_fresh(
        &reading,
        at + Duration::minutes(31)
    ));
    assert!(!AmbientMapping::is_fresh(
        &reading,
        at - Duration::minutes(1)
    ));

    assert_eq!(
        AmbientMapping::reliable_kelvin(
            cal,
            &AmbientReading::new(DateTime::UNIX_EPOCH, -0.6, Some(4000))
        ),
        Some(4000)
    );
    assert_eq!(
        AmbientMapping::reliable_kelvin(
            cal,
            &AmbientReading::new(DateTime::UNIX_EPOCH, -0.7, Some(4000))
        ),
        None
    );

    for bad_kelvin in [0, 1400, 12000] {
        assert_eq!(
            AmbientMapping::reliable_kelvin(
                cal,
                &AmbientReading::new(DateTime::UNIX_EPOCH, 2.4, Some(bad_kelvin))
            ),
            None
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn ambient_planning_and_persistence() {
    let stockholm = GeoLocation::new(59.3293, 18.0686).unwrap();
    let winter = FixedOffset::east_opt(3600).unwrap();
    let night_utc = Utc.with_ymd_and_hms(2026, 12, 21, 22, 30, 0).unwrap();
    let night_local = night_utc.with_timezone(&winter);
    let monitors = vec!["ACR0B70".to_owned(), "SAM08DA".to_owned()];

    let calibrated = ComfortSettings {
        location: Some(stockholm),
        room_light: RoomLightSettings {
            off_time: NaiveTime::from_hms_opt(2, 0, 0).unwrap(),
            ..RoomLightSettings::default()
        },
        camera_light: CameraLightSettings {
            enabled: true,
            response: Some(synthetic_response()),
            calibration: Some(AmbientCalibration::new(
                Some(CalibrationPoint::new(2.4, 45)),
                None,
            )),
            ..CameraLightSettings::default()
        },
        ..ComfortSettings::default()
    };

    let fresh = AmbientReading::new(night_utc - Duration::minutes(5), 3.4, Some(4100));
    let plan = ComfortPlanner::plan(
        &night_local,
        &calibrated,
        stockholm,
        &monitors,
        None,
        Some(&fresh),
        None,
    );
    assert_eq!(plan.source, AmbientSource::Camera);
    assert_eq!(plan.brightness, 55);
    assert_eq!(plan.kelvin, 3717);

    let warm = AmbientReading::new(night_utc - Duration::minutes(5), 3.4, Some(2900));
    assert_eq!(
        ComfortPlanner::plan(
            &night_local,
            &calibrated,
            stockholm,
            &monitors,
            None,
            Some(&warm),
            None
        )
        .kelvin,
        3130
    );

    let noon = Utc
        .with_ymd_and_hms(2026, 6, 21, 11, 0, 0)
        .unwrap()
        .with_timezone(&winter);
    let midday_plan = ComfortPlanner::plan(
        &noon,
        &calibrated,
        stockholm,
        &monitors,
        None,
        Some(&AmbientReading::new(
            noon.with_timezone(&Utc) - Duration::minutes(5),
            3.4,
            Some(3000),
        )),
        None,
    );
    assert_eq!(midday_plan.source, AmbientSource::Camera);
    assert_eq!(midday_plan.kelvin, 6500);

    let dark_reading = AmbientReading::new(night_utc - Duration::minutes(5), -1.6, Some(6000));
    let dark_plan = ComfortPlanner::plan(
        &night_local,
        &calibrated,
        stockholm,
        &monitors,
        None,
        Some(&dark_reading),
        None,
    );
    assert_eq!(dark_plan.brightness, 5);
    assert_eq!(dark_plan.kelvin, 3400);

    let stale = AmbientReading::new(night_utc - Duration::minutes(31), 3.4, Some(4100));
    let stale_plan = ComfortPlanner::plan(
        &night_local,
        &calibrated,
        stockholm,
        &monitors,
        None,
        Some(&stale),
        None,
    );
    assert_eq!(stale_plan.source, AmbientSource::RoomModel);
    assert_eq!(stale_plan.brightness, 40);

    let mut uncalibrated = calibrated.clone();
    uncalibrated.camera_light.calibration = None;
    let mut disabled = calibrated.clone();
    disabled.camera_light.enabled = false;
    assert_eq!(
        ComfortPlanner::plan(
            &night_local,
            &uncalibrated,
            stockholm,
            &monitors,
            None,
            Some(&fresh),
            None
        )
        .source,
        AmbientSource::RoomModel
    );
    assert_eq!(
        ComfortPlanner::plan(
            &night_local,
            &disabled,
            stockholm,
            &monitors,
            None,
            Some(&fresh),
            None
        )
        .source,
        AmbientSource::RoomModel
    );

    let with_offset = calibrated.with_monitor(
        "SAM08DA",
        MonitorSettings {
            brightness_offset: -10,
            ..MonitorSettings::default()
        },
    );
    let preview = ComfortPlanner::plan(
        &night_local,
        &with_offset,
        stockholm,
        &monitors,
        None,
        Some(&fresh),
        Some(70),
    );
    assert_eq!(preview.targets[0].brightness, 70);
    assert_eq!(preview.targets[1].brightness, 60);
    assert_eq!(preview.kelvin, 3717);

    let fs_plan = ComfortPlanner::plan(
        &night_local,
        &calibrated,
        stockholm,
        &monitors,
        Some("ACR0B70"),
        Some(&fresh),
        None,
    );
    assert_eq!(fs_plan.targets[0].brightness, 55);
    assert_eq!(fs_plan.targets[1].brightness, 11);

    let tmp = tempfile::tempdir().unwrap();
    let file = SettingsFiles::settings(tmp.path());
    file.save(&calibrated).unwrap();
    let loaded = file.load().value.camera_light;
    assert!(loaded.is_ready());
    assert_eq!(
        loaded.calibration,
        Some(AmbientCalibration::new(
            Some(CalibrationPoint::new(2.4, 45)),
            None
        ))
    );
    assert_close(loaded.response.as_ref().unwrap().gamma, 1.25, 1e-6);
    assert_eq!(
        loaded.response.as_ref().unwrap().gain_curve,
        synthetic_response().gain_curve
    );
}

#[test]
fn ambient_smoothing_deadband_moderate_jump_and_drift() {
    let start = Utc.with_ymd_and_hms(2026, 10, 14, 19, 0, 0).unwrap();
    let at = |min: i64, stops: f64, kelvin: Option<i32>| {
        AmbientReading::new(start + Duration::minutes(min), stops, kelvin)
    };

    assert_eq!(
        AmbientSmoothing::next(None, &at(0, -1.5, Some(3300))),
        at(0, -1.5, Some(3300))
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.50, Some(3300))), &at(10, -1.70, Some(3100))),
        at(10, -1.50, Some(3300))
    );

    let moderate =
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(10, -2.1, Some(3100)));
    assert_close(moderate.light_stops, -1.8, 1e-6);
    assert_eq!(moderate.kelvin, Some(3100));

    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(10, -2.1, Some(4200))).kelvin,
        Some(3600)
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(10, -2.1, Some(2500))).kelvin,
        Some(3000)
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, None)), &at(10, -2.1, Some(4200))).kelvin,
        Some(4200)
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(10, -2.1, None)).kelvin,
        None
    );

    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(10, -6.5, Some(3300))),
        at(10, -6.5, Some(3300))
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3000))), &at(10, 0.5, Some(5000))),
        at(10, 0.5, Some(5000))
    );
    assert_eq!(
        AmbientSmoothing::next(Some(&at(0, -1.5, Some(3300))), &at(31, -1.6, Some(3300))),
        at(31, -1.6, Some(3300))
    );

    let mut held: Option<AmbientReading> = None;
    for (i, stops) in [-1.50, -1.62, -1.45, -1.66, -1.52, -1.40, -1.58]
        .iter()
        .enumerate()
    {
        held = Some(AmbientSmoothing::next(
            held.as_ref(),
            &at((i as i64) * 10, *stops, Some(3300)),
        ));
    }
    assert_close(held.unwrap().light_stops, -1.50, 1e-6);

    let mut drifting: Option<AmbientReading> = None;
    for i in 0..=8 {
        drifting = Some(AmbientSmoothing::next(
            drifting.as_ref(),
            &at(i * 10, -1.0 - (0.15 * (i as f64)), Some(3300)),
        ));
    }
    let final_stops = drifting.unwrap().light_stops;
    assert!(
        (-2.2 - AmbientSmoothing::DEADBAND_STOPS..=-2.2 + AmbientSmoothing::DEADBAND_STOPS)
            .contains(&final_stops)
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn camera_choice_and_frame_size_selection() {
    let virtual_cam = CameraDevice::new(r"\\?\root#camera#0000", "OBS Virtual Camera");
    let c920 = CameraDevice::new(r"\\?\usb#vid_046d&pid_082d#abc", "HD Pro Webcam C920");
    let laptop = CameraDevice::new(r"\\?\usb#vid_0bda&pid_5634#def", "Integrated Camera");
    let all = vec![virtual_cam.clone(), c920.clone(), laptop.clone()];

    assert_eq!(CameraChoice::candidates(&all, None), all);
    assert_eq!(
        CameraChoice::candidates(&all, Some(&c920.id.to_uppercase())),
        vec![c920.clone()]
    );
    assert_eq!(
        CameraChoice::candidates(&[virtual_cam.clone(), laptop.clone()], Some(&c920.id)),
        Vec::<CameraDevice>::new()
    );

    let other_port = CameraDevice::new(r"\\?\usb#vid_046d&pid_082d#xyz", c920.name.clone());
    assert_eq!(
        CameraChoice::candidates(
            &[virtual_cam.clone(), other_port.clone(), laptop.clone()],
            Some(&c920.id)
        ),
        vec![other_port]
    );

    let first = CameraDevice::new(r"\\?\usb#vid_046d&pid_082d#one", c920.name.clone());
    let second = CameraDevice::new(r"\\?\usb#vid_046d&pid_082d#two", c920.name.clone());
    assert_eq!(
        CameraChoice::candidates(&[first, second], Some(&c920.id)),
        Vec::<CameraDevice>::new()
    );
    assert_eq!(
        CameraChoice::candidates(std::slice::from_ref(&c920), Some("HD Pro Webcam")),
        Vec::<CameraDevice>::new()
    );

    let mut skipped = Vec::new();
    let opened = CameraChoice::open_first_usable(
        &all,
        |c| {
            if c == &virtual_cam {
                Err(CameraOpenError::NotSupported("no exposure".to_owned()))
            } else {
                Ok(c.name.clone())
            }
        },
        |c, _| skipped.push(c.clone()),
    )
    .unwrap();
    assert_eq!(opened, Some(c920.name.clone()));
    assert_eq!(skipped, vec![virtual_cam.clone()]);

    let mut tried = Vec::new();
    let err = CameraChoice::open_first_usable::<String, _, _>(
        &[c920.clone(), laptop.clone()],
        |c| {
            tried.push(c.clone());
            Err(CameraOpenError::InUseOrFailed("in use".to_owned()))
        },
        |_, _| {},
    )
    .unwrap_err();
    assert_eq!(err, CameraOpenError::InUseOrFailed("in use".to_owned()));
    assert_eq!(tried, vec![c920.clone()]);

    let unsupported = CameraChoice::open_first_usable::<String, _, _>(
        &[virtual_cam.clone(), laptop.clone()],
        |c| Err(CameraOpenError::NotSupported(c.name.clone())),
        |_, _| {},
    )
    .unwrap_err();
    assert_eq!(
        unsupported,
        CameraOpenError::NotSupported(laptop.name.clone())
    );
    assert_eq!(
        CameraChoice::open_first_usable::<String, _, _>(&[], |c| Ok(c.name.clone()), |_, _| {})
            .unwrap(),
        None
    );

    assert_eq!(
        FrameSize::pick(&[
            FrameSize::new(1920, 1080),
            FrameSize::new(320, 240),
            FrameSize::new(640, 480)
        ]),
        Some(FrameSize::new(640, 480))
    );
    assert_eq!(
        FrameSize::pick(&[
            FrameSize::new(1920, 1080),
            FrameSize::new(0, 0),
            FrameSize::new(424, 240),
            FrameSize::new(1280, 720)
        ]),
        Some(FrameSize::new(424, 240))
    );
    assert_eq!(FrameSize::pick(&[]), None);
    assert_eq!(FrameSize::pick(&[FrameSize::new(0, 0)]), None);

    let calibrated = |id: Option<&str>| CameraLightSettings {
        enabled: true,
        camera_id: id.map(str::to_owned),
        response: Some(synthetic_response()),
        calibration: Some(
            AmbientCalibration::empty()
                .with(CalibrationLevel::Bright, CalibrationPoint::new(-1.2, 70))
                .unwrap(),
        ),
        ..CameraLightSettings::default()
    };

    let switched = calibrated(Some(&c920.id)).with_camera(&laptop.id);
    assert_eq!(switched.camera_id.as_deref(), Some(laptop.id.as_str()));
    assert!(switched.response.is_none());
    assert!(switched.calibration.is_none());
    assert!(switched.enabled);

    let kept = calibrated(Some(&c920.id)).with_camera(&c920.id.to_uppercase());
    assert!(kept.calibration.is_some());

    let adopted = calibrated(None).with_camera(&c920.id);
    assert_eq!(adopted.camera_id.as_deref(), Some(c920.id.as_str()));
    assert!(adopted.calibration.is_some());

    let assigned = calibrated(None).after_reading_with(None, &c920.id);
    assert_eq!(assigned.camera_id.as_deref(), Some(c920.id.as_str()));

    let moved = calibrated(Some(&c920.id))
        .after_reading_with(Some(&c920.id), r"\\?\usb#vid_046d&pid_082d#xyz");
    assert_eq!(
        moved.camera_id.as_deref(),
        Some(r"\\?\usb#vid_046d&pid_082d#xyz")
    );

    let untouched = calibrated(Some(&laptop.id)).after_reading_with(Some(&c920.id), &c920.id);
    assert_eq!(untouched.camera_id.as_deref(), Some(laptop.id.as_str()));

    assert!(
        CameraLightSettings::default()
            .after_reading_with(None, &c920.id)
            .camera_id
            .is_none()
    );

    let sweep_no_gain = vec![
        (-8, 0.001 * 2_f64.powf(1.25)),
        (-7, 0.001 * 2_f64.powf(2.5)),
        (-6, 0.001 * 2_f64.powf(3.75)),
    ];
    let resp_no_gain = CameraResponse::fit(&sweep_no_gain, &[]).unwrap();
    assert_close(resp_no_gain.gamma, 1.25, 1e-6);
    assert_eq!(resp_no_gain.gain_curve, Vec::<GainPoint>::new());
    assert_close(resp_no_gain.gain_stops(0), 0.0, 1e-6);
}

#[test]
#[allow(clippy::too_many_lines)]
fn locked_metering_and_control_ranges() {
    let limits = CameraLimits::new(
        ControlRange::new(-11, -2, 1).unwrap(),
        Some(ControlRange::new(0, 255, 1).unwrap()),
    );
    let response = CameraResponse::new(
        GAMMA,
        vec![
            GainPoint::new(0, 0.0),
            GainPoint::new(63, 1.6),
            GainPoint::new(126, 2.35),
            GainPoint::new(189, 2.85),
            GainPoint::new(255, 3.15),
        ],
    );

    let fake_read = |scene_stops: f64, locked: &mut Vec<CameraSetting>, setting: CameraSetting| {
        locked.push(setting);
        let gain_stops = if setting.gain == 0 {
            -0.7
        } else {
            response.gain_stops(setting.gain)
        };
        2_f64
            .powf(GAMMA * (scene_stops + f64::from(setting.exposure_log2) + gain_stops))
            .min(1.0)
    };

    for reported_gain in [0, 255] {
        let mut locked = Vec::new();
        let (setting, mean_y) =
            LockedMetering::measure(limits, CameraSetting::new(-3, reported_gain), |s| {
                fake_read(-3.0, &mut locked, s)
            });
        let stops = response
            .light_stops(mean_y, setting.exposure_log2, setting.gain)
            .unwrap();
        assert_close(stops, -3.0, 1e-6);
        assert_eq!(setting, CameraSetting::new(-3, 63));
        assert_eq!(locked, vec![CameraSetting::new(-3, 63)]);
    }

    let mut locked_bright = Vec::new();
    let (bright_setting, bright_y) =
        LockedMetering::measure(limits, CameraSetting::new(-3, 0), |s| {
            fake_read(2.0, &mut locked_bright, s)
        });
    assert_eq!(bright_setting, CameraSetting::new(-6, 63));
    assert_close(
        response
            .light_stops(bright_y, bright_setting.exposure_log2, bright_setting.gain)
            .unwrap(),
        2.0,
        1e-6,
    );

    let mut locked_dark = Vec::new();
    let (dark_setting, dark_y) =
        LockedMetering::measure(limits, CameraSetting::new(-3, 255), |s| {
            fake_read(-5.3, &mut locked_dark, s)
        });
    assert_eq!(dark_setting, CameraSetting::new(-2, 189));
    assert_eq!(
        locked_dark,
        vec![
            CameraSetting::new(-3, 63),
            CameraSetting::new(-2, 63),
            CameraSetting::new(-2, 126),
            CameraSetting::new(-2, 189),
        ]
    );
    assert_close(
        response
            .light_stops(dark_y, dark_setting.exposure_log2, dark_setting.gain)
            .unwrap(),
        -5.3,
        1e-6,
    );

    let mut sink = Vec::new();
    assert_eq!(
        LockedMetering::measure(limits, CameraSetting::new(-3, 0), |s| {
            fake_read(-12.0, &mut sink, s)
        })
        .0,
        CameraSetting::new(-2, 255)
    );
    assert_eq!(
        LockedMetering::measure(limits, CameraSetting::new(-3, 0), |s| {
            fake_read(12.0, &mut sink, s)
        })
        .0,
        CameraSetting::new(-11, 63)
    );

    let mut out_of_range = Vec::new();
    LockedMetering::measure(limits, CameraSetting::new(5, 0), |s| {
        fake_read(0.0, &mut out_of_range, s)
    });
    assert_eq!(out_of_range[0], CameraSetting::new(-2, 63));

    let stepped = CameraLimits::new(
        ControlRange::new(-12, -2, 2).unwrap(),
        Some(ControlRange::new(0, 255, 10).unwrap()),
    );
    let mut stepped_log = Vec::new();
    let (stepped_final, _) = LockedMetering::measure(stepped, CameraSetting::new(-7, 0), |s| {
        fake_read(-12.0, &mut stepped_log, s)
    });
    assert_eq!(
        stepped_log,
        vec![
            CameraSetting::new(-6, 60),
            CameraSetting::new(-4, 60),
            CameraSetting::new(-2, 60),
            CameraSetting::new(-2, 120),
            CameraSetting::new(-2, 180),
            CameraSetting::new(-2, 240),
            CameraSetting::new(-2, 250),
        ]
    );
    assert_eq!(stepped_final, CameraSetting::new(-2, 250));

    let exposure_only = CameraLimits::new(ControlRange::new(-11, -2, 1).unwrap(), None);
    let mut exp_only_log = Vec::new();
    let (exp_only_final, _) =
        LockedMetering::measure(exposure_only, CameraSetting::new(-4, 37), |s| {
            fake_read(-12.0, &mut exp_only_log, s)
        });
    assert_eq!(exp_only_final, CameraSetting::new(-2, 0));
    assert_eq!(
        exp_only_log,
        vec![
            CameraSetting::new(-4, 0),
            CameraSetting::new(-3, 0),
            CameraSetting::new(-2, 0),
        ]
    );

    assert_eq!(limits.metering_gain(), 63);
    assert_eq!(stepped.metering_gain(), 60);
    assert_eq!(
        CameraLimits::new(
            limits.exposure,
            Some(ControlRange::new(16, 208, 16).unwrap())
        )
        .metering_gain(),
        64
    );
    assert_eq!(exposure_only.metering_gain(), 0);

    assert_eq!(
        limits.gain_ladder(8).unwrap(),
        vec![0, 31, 62, 93, 124, 155, 186, 217, 248, 255]
    );
    assert_eq!(
        limits.gain_ladder(4).unwrap(),
        vec![0, 63, 126, 189, 252, 255]
    );
    assert_eq!(stepped.gain_ladder(4).unwrap(), vec![0, 60, 130, 190, 250]);
    assert_eq!(exposure_only.gain_ladder(8).unwrap(), Vec::<i32>::new());
    assert!(limits.gain_ladder(0).is_err());

    let range = ControlRange::new(-12, -2, 2).unwrap();
    for (input, expected) in [
        (-13, -12),
        (-12, -12),
        (-11, -10),
        (-9, -8),
        (-3, -2),
        (5, -2),
    ] {
        assert_eq!(range.snap(input), expected);
    }
    let off_grid = ControlRange::new(0, 255, 10).unwrap();
    assert_eq!(off_grid.snap(255), 250);
    assert_eq!(off_grid.snap(254), 250);
    assert_eq!(ControlRange::new(0, 10, 0).unwrap().step(), 1);
    assert!(ControlRange::new(5, 4, 1).is_err());
}

#[test]
fn two_level_calibration_rules() {
    let both = AmbientCalibration::new(
        Some(CalibrationPoint::new(2.0, 60)),
        Some(CalibrationPoint::new(-1.0, 20)),
    );
    for (stops, expected) in [(2.0, 60), (-1.0, 20), (0.5, 40), (2.75, 70), (-2.5, 5)] {
        assert_eq!(
            AmbientMapping::brightness(both, stops, 10.0).unwrap(),
            expected
        );
    }

    let dim_only = AmbientCalibration::new(None, Some(CalibrationPoint::new(-1.0, 20)));
    assert_eq!(AmbientMapping::brightness(dim_only, 0.0, 10.0).unwrap(), 30);

    let updated = both
        .with(CalibrationLevel::Dim, CalibrationPoint::new(-2.0, 15))
        .unwrap();
    assert_eq!(updated.bright, Some(CalibrationPoint::new(2.0, 60)));
    assert_eq!(updated.dim, Some(CalibrationPoint::new(-2.0, 15)));

    assert_eq!(
        both.with(CalibrationLevel::Dim, CalibrationPoint::new(1.8, 20)),
        Err("The light barely changed. Dim the room more and try again.")
    );
    assert_eq!(
        both.with(CalibrationLevel::Dim, CalibrationPoint::new(-1.0, 70)),
        Err("The dim room needs a lower brightness than the bright one.")
    );
    assert!(
        both.with(CalibrationLevel::Dim, CalibrationPoint::new(3.0, 20))
            .is_err()
    );
    assert!(
        AmbientCalibration::empty()
            .with(CalibrationLevel::Dim, CalibrationPoint::new(-1.0, 20))
            .is_ok()
    );
    assert!(
        AmbientCalibration::empty()
            .with(CalibrationLevel::Bright, CalibrationPoint::new(2.0, 60))
            .is_ok()
    );

    assert_eq!(
        AmbientMapping::reliable_kelvin(
            both,
            &AmbientReading::new(DateTime::UNIX_EPOCH, -1.0, Some(4000))
        ),
        Some(4000)
    );
    assert_eq!(
        AmbientMapping::reliable_kelvin(
            both,
            &AmbientReading::new(DateTime::UNIX_EPOCH, -1.1, Some(4000))
        ),
        None
    );
}
