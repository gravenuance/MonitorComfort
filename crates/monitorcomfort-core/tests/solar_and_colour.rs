use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use monitorcomfort_core::colour::{ColourTemperature, RgbGains};
use monitorcomfort_core::planning::RoomWarmth;
use monitorcomfort_core::solar::{
    DayKind, GeoLocation, LocationLookup, LocationLookupError, SolarCalculator,
};

fn stockholm() -> GeoLocation {
    GeoLocation::new(59.3293, 18.0686).unwrap()
}

fn athens() -> GeoLocation {
    GeoLocation::new(37.9838, 23.7275).unwrap()
}

fn tromso() -> GeoLocation {
    GeoLocation::new(69.6492, 18.9553).unwrap()
}

fn assert_within_minutes(
    day: NaiveDate,
    expected_utc: &str,
    actual: DateTime<Utc>,
    tolerance: f64,
) {
    let time = NaiveTime::parse_from_str(expected_utc, "%H:%M").unwrap();
    let expected = DateTime::<Utc>::from_naive_utc_and_offset(day.and_time(time), Utc);
    let diff = (actual - expected).num_milliseconds().abs() as f64 / 60_000.0;
    assert!(
        diff <= tolerance,
        "expected {expected} UTC, got {actual} UTC (diff {diff:.2} min)"
    );
}

#[test]
fn solar_events_match_published_almanac_times() {
    let cases = [
        (59.3293, 18.0686, "2026-06-21", "01:31", "20:08"),
        (59.3293, 18.0686, "2026-12-21", "07:44", "13:48"),
        (37.9838, 23.7275, "2026-06-21", "03:02", "17:51"),
    ];
    for (lat, lon, date_str, rise, set) in cases {
        let day = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").unwrap();
        let events = SolarCalculator::events(day, GeoLocation::new(lat, lon).unwrap());
        assert_eq!(events.kind, DayKind::Normal);
        assert_within_minutes(day, rise, events.sunrise.unwrap(), 3.0);
        assert_within_minutes(day, set, events.sunset.unwrap(), 3.0);
    }
}

#[test]
fn solar_events_report_polar_day_and_night() {
    let summer = SolarCalculator::events(NaiveDate::from_ymd_opt(2026, 6, 21).unwrap(), tromso());
    assert_eq!(summer.kind, DayKind::PolarDay);
    assert!(summer.sunrise.is_none());
    assert!(summer.sunset.is_none());

    let winter = SolarCalculator::events(NaiveDate::from_ymd_opt(2026, 12, 21).unwrap(), tromso());
    assert_eq!(winter.kind, DayKind::PolarNight);
    assert!(winter.sunrise.is_none());
    assert!(winter.sunset.is_none());
}

#[test]
fn solar_elevation_midsummer_and_midwinter_stockholm() {
    let noon = Utc.with_ymd_and_hms(2026, 6, 21, 10, 49, 0).unwrap();
    let summer_elev = SolarCalculator::elevation(&noon, stockholm());
    assert!((53.8..=54.4).contains(&summer_elev), "got {summer_elev}");

    let midnight = Utc.with_ymd_and_hms(2026, 12, 21, 22, 49, 0).unwrap();
    let winter_elev = SolarCalculator::elevation(&midnight, stockholm());
    assert!((-54.4..=-53.8).contains(&winter_elev), "got {winter_elev}");
}

#[test]
fn solar_elevation_ignores_timezone_offset() {
    let utc = Utc.with_ymd_and_hms(2026, 3, 20, 12, 0, 0).unwrap();
    let offset = FixedOffset::east_opt(2 * 3600).unwrap();
    let athens_local = utc.with_timezone(&offset);
    let diff = (SolarCalculator::elevation(&utc, athens())
        - SolarCalculator::elevation(&athens_local, athens()))
    .abs();
    assert!(diff < 1e-9);
}

#[test]
fn geo_location_rejects_out_of_range_and_non_finite_coordinates() {
    assert!(GeoLocation::new(91.0, 0.0).is_err());
    assert!(GeoLocation::new(-91.0, 0.0).is_err());
    assert!(GeoLocation::new(0.0, -181.0).is_err());
    assert!(GeoLocation::new(0.0, 181.0).is_err());
    assert!(GeoLocation::new(f64::NAN, 0.0).is_err());
    assert!(GeoLocation::new(0.0, f64::INFINITY).is_err());
    assert!(GeoLocation::new(-90.0, 180.0).is_ok());
}

#[test]
fn location_lookup_maps_platform_errors_and_preserves_cancellation() {
    let loc = GeoLocation::new(59.33, 18.07).unwrap();
    let ok = LocationLookup::interpret(&Ok(loc), "Windows").unwrap();
    assert_eq!(ok.location, Some(loc));
    assert!(ok.error.is_none());

    let disabled =
        LocationLookup::interpret(&Err(LocationLookupError::ServiceDisabled), "Windows").unwrap();
    assert!(disabled.location.is_none());
    assert_eq!(
        disabled.error.as_deref(),
        Some("The Windows location service is turned off.")
    );

    let denied = LocationLookup::interpret(&Err(LocationLookupError::Denied), "Windows").unwrap();
    assert_eq!(
        denied.error.as_deref(),
        Some("Location is off in Windows privacy settings.")
    );

    let timeout =
        LocationLookup::interpret(&Err(LocationLookupError::TimedOut), "Windows").unwrap();
    assert_eq!(
        timeout.error.as_deref(),
        Some("Windows couldn't find your location in time.")
    );

    let failed = LocationLookup::interpret(&Err(LocationLookupError::Failed), "Windows").unwrap();
    assert_eq!(
        failed.error.as_deref(),
        Some("Windows couldn't find your location.")
    );

    let cancelled = LocationLookup::interpret(&Err(LocationLookupError::Cancelled), "Windows");
    assert_eq!(cancelled, Err(LocationLookupError::Cancelled));
}

#[test]
fn colour_temperature_gains_and_clamping() {
    let neutral = RgbGains::new(50, 50, 50);
    assert_eq!(ColourTemperature::gains(6500, neutral), neutral);
    assert_eq!(
        ColourTemperature::gains(3000, neutral),
        RgbGains::new(50, 36, 21)
    );
    assert_eq!(
        ColourTemperature::gains(3250, neutral),
        RgbGains::new(50, 37, 24)
    );
    assert_eq!(ColourTemperature::gains(9300, neutral), neutral);
    assert_eq!(
        ColourTemperature::gains(1000, neutral),
        RgbGains::new(50, 27, 4)
    );
    assert_eq!(
        ColourTemperature::gains(3000, RgbGains::new(80, 80, 80)),
        RgbGains::new(80, 58, 34)
    );
    assert_eq!(ColourTemperature::srgb_swatch(6500), (255, 255, 255));
}

#[test]
fn room_warmth_blending_guard_and_validation() {
    assert_eq!(RoomWarmth::fit(6500, 3000, 1.0).unwrap(), 6500);
    assert_eq!(RoomWarmth::fit(5500, 6500, 1.0).unwrap(), 6000);
    assert_eq!(RoomWarmth::fit(3400, 2700, 0.0).unwrap(), 3010);
    assert_eq!(RoomWarmth::fit(3400, 4000, 0.0).unwrap(), 3676);
    assert_eq!(RoomWarmth::fit(3400, 2700, 0.5).unwrap(), 3193);
    assert_eq!(RoomWarmth::fit(4000, 2750, 0.0).unwrap(), 3592);
    assert_eq!(RoomWarmth::fit(4500, 2700, 0.0).unwrap(), 4500);

    let smooth_diff =
        RoomWarmth::fit(4000, 2510, 0.0).unwrap() - RoomWarmth::fit(4000, 2490, 0.0).unwrap();
    assert!((-30..=30).contains(&smooth_diff));

    assert_eq!(RoomWarmth::fit(3000, 4400, 0.0).unwrap(), 3900);
    assert_eq!(RoomWarmth::fit(3000, 5000, 0.0).unwrap(), 4500);

    assert!(RoomWarmth::fit(0, 3000, 0.5).is_err());
    assert!(RoomWarmth::fit(3000, 0, 0.5).is_err());
    assert!(RoomWarmth::fit(3000, 3000, -0.1).is_err());
    assert!(RoomWarmth::fit(3000, 3000, 1.1).is_err());
    assert!(RoomWarmth::fit(3000, 3000, f64::NAN).is_err());
}
