use chrono::{DateTime, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ambient::{AmbientMapping, AmbientReading};
use crate::colour::ColourTemperature;
use crate::settings::{ComfortSettings, LightColour, LightLevel, RoomLightSettings};
use crate::solar::{GeoLocation, SolarCalculator};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Day,
    Evening,
    Night,
}

/// What fitted the schedule to the room: nothing, the modelled room lights, or a webcam reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AmbientSource {
    Schedule,
    RoomModel,
    Camera,
}

/// What one monitor should show now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorTarget {
    pub monitor_id: String,
    pub brightness: i32,
    pub kelvin: i32,
}

/// The schedule's result before per-monitor adjustments, plus each monitor's target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComfortPlan {
    pub phase: Phase,
    pub source: AmbientSource,
    pub brightness: i32,
    pub kelvin: i32,
    pub targets: Vec<MonitorTarget>,
}

/// How the room-light brightness floor swells and fades across the lit window.
pub struct RoomLightCurve;

impl RoomLightCurve {
    // A fixed soft bell: a third of the floor at the on and off times, the full floor in the middle.
    const EDGE_FACTOR: f64 = 1.0 / 3.0;

    /// The share of the brightness floor at `fraction` of the way from the on time to the off time.
    pub fn factor(fraction: f64) -> f64 {
        let sine = (std::f64::consts::PI * fraction).sin();
        Self::EDGE_FACTOR + ((1.0 - Self::EDGE_FACTOR) * sine * sine)
    }
}

#[derive(Debug, Clone, PartialEq, Error)]
#[error(
    "room warmth argument out of range: schedule={schedule_kelvin}, room={room_kelvin}, daylight={daylight}"
)]
pub struct InvalidRoomWarmthArgs {
    pub schedule_kelvin: i32,
    pub room_kelvin: i32,
    pub daylight: f64,
}

/// Fits the schedule's colour temperature to the room light's. Once the sun is down the two are
/// averaged, and the screens never end up much warmer than the room.
pub struct RoomWarmth;

impl RoomWarmth {
    /// A screen much warmer than the room's light reads as orange; it stays within this of it.
    pub const MAXIMUM_WARMER_THAN_ROOM: i32 = 500;

    /// The room's share of the colour once the sun is well below the horizon.
    pub const DARK_ROOM_SHARE: f64 = 0.5;

    /// Up to this gap between the schedule and the room, the room counts in full.
    pub const FULL_TRUST_GAP: i32 = 1000;

    /// From this gap on, the room's colour is probably misjudged and isn't averaged in.
    pub const NO_TRUST_GAP: i32 = 1500;

    const MIREDS_TIMES_KELVIN: f64 = 1_000_000.0;

    pub fn fit(
        schedule_kelvin: i32,
        room_kelvin: i32,
        daylight: f64,
    ) -> Result<i32, InvalidRoomWarmthArgs> {
        if schedule_kelvin <= 0
            || room_kelvin <= 0
            || !daylight.is_finite()
            || !(0.0..=1.0).contains(&daylight)
        {
            return Err(InvalidRoomWarmthArgs {
                schedule_kelvin,
                room_kelvin,
                daylight,
            });
        }

        let share = Self::DARK_ROOM_SHARE
            * (1.0 - daylight)
            * Self::trust((schedule_kelvin - room_kelvin).abs());
        let mireds = ((1.0 - share) * Self::MIREDS_TIMES_KELVIN / f64::from(schedule_kelvin))
            + (share * Self::MIREDS_TIMES_KELVIN / f64::from(room_kelvin));
        let blended = (Self::MIREDS_TIMES_KELVIN / mireds).round_ties_even() as i32;
        Ok(blended.max(room_kelvin - Self::MAXIMUM_WARMER_THAN_ROOM))
    }

    fn trust(gap: i32) -> f64 {
        (f64::from(Self::NO_TRUST_GAP - gap) / f64::from(Self::NO_TRUST_GAP - Self::FULL_TRUST_GAP))
            .clamp(0.0, 1.0)
    }
}

/// Blends the day, evening and night profiles by sun elevation and bedtime, then fits the
/// result to the room's light (measured by webcam, else modelled), each monitor's offset, and
/// whether something is full-screen.
pub struct ComfortPlanner;

impl ComfortPlanner {
    /// How long the evening-to-night and night-to-morning blends take.
    pub const NIGHT_RAMP_MINUTES: f64 = 45.0;

    // Daylight blends in across civil twilight: fully dark below -6°, fully day above +6°.
    const DARK_ELEVATION: f64 = -6.0;
    const DAY_ELEVATION: f64 = 6.0;

    #[allow(clippy::too_many_arguments)]
    pub fn plan<Tz: TimeZone>(
        now_local: &DateTime<Tz>,
        settings: &ComfortSettings,
        location: GeoLocation,
        monitor_ids: &[String],
        fullscreen_monitor_id: Option<&str>,
        ambient: Option<&AmbientReading>,
        preview_brightness: Option<i32>,
    ) -> ComfortPlan {
        let now_utc = now_local.with_timezone(&Utc);
        let daylight = Self::smoothstep(
            Self::DARK_ELEVATION,
            Self::DAY_ELEVATION,
            SolarCalculator::elevation(&now_utc, location),
        );
        let local_time = now_local.time();
        let night_weight = Self::night_weight(local_time, settings.night_start, settings.night_end);

        let (base_brightness, base_kelvin) = Self::schedule_base(settings, daylight, night_weight);
        let (mut brightness, mut kelvin, source) = Self::apply_ambient(
            now_utc,
            local_time,
            settings,
            ambient,
            daylight,
            base_brightness,
            base_kelvin,
        );

        if let Some(preview) = preview_brightness {
            brightness = preview.clamp(0, 100);
        }

        kelvin = ColourTemperature::clamp(kelvin);
        let phase = if daylight >= 0.5 {
            Phase::Day
        } else if night_weight >= 0.5 {
            Phase::Night
        } else {
            Phase::Evening
        };
        let targets = Self::build_targets(
            settings,
            monitor_ids,
            fullscreen_monitor_id,
            brightness,
            kelvin,
        );

        ComfortPlan {
            phase,
            source,
            brightness,
            kelvin,
            targets,
        }
    }

    fn schedule_base(settings: &ComfortSettings, daylight: f64, night_weight: f64) -> (i32, i32) {
        let dark_brightness = Self::lerp(
            f64::from(settings.evening.brightness),
            f64::from(settings.night.brightness),
            night_weight,
        );
        let dark_kelvin = Self::lerp(
            f64::from(settings.evening.kelvin),
            f64::from(settings.night.kelvin),
            night_weight,
        );
        let brightness = Self::lerp(
            dark_brightness,
            f64::from(settings.day.brightness),
            daylight,
        )
        .round_ties_even() as i32;
        let kelvin = Self::lerp(dark_kelvin, f64::from(settings.day.kelvin), daylight)
            .round_ties_even() as i32;
        (brightness, kelvin)
    }

    fn apply_ambient(
        now_utc: DateTime<Utc>,
        local_time: NaiveTime,
        settings: &ComfortSettings,
        ambient: Option<&AmbientReading>,
        daylight: f64,
        mut brightness: i32,
        mut kelvin: i32,
    ) -> (i32, i32, AmbientSource) {
        let camera = &settings.camera_light;
        if camera.is_ready()
            && let Some(reading) = ambient.filter(|r| AmbientMapping::is_fresh(r, now_utc))
            && let Some(calibration) = camera.calibration
        {
            if let Ok(measured_brightness) = AmbientMapping::brightness(
                calibration,
                reading.light_stops,
                camera.brightness_per_stop,
            ) {
                brightness = measured_brightness;
            }
            if let Some(light_kelvin) = AmbientMapping::reliable_kelvin(calibration, reading)
                && let Ok(fitted) = RoomWarmth::fit(
                    ColourTemperature::clamp(kelvin),
                    ColourTemperature::clamp(light_kelvin),
                    daylight,
                )
            {
                kelvin = fitted;
            }
            return (brightness, kelvin, AmbientSource::Camera);
        }

        if settings.room_light.enabled
            && let Some(lit_fraction) = Self::lit_fraction(local_time, &settings.room_light)
        {
            let mut floor = Self::minimum_brightness(settings.room_light.level);
            if settings.room_light.curve {
                floor = (f64::from(floor) * RoomLightCurve::factor(lit_fraction)).round_ties_even()
                    as i32;
            }
            brightness = brightness.max(floor);
            if let Ok(fitted) = RoomWarmth::fit(
                ColourTemperature::clamp(kelvin),
                Self::light_kelvin(settings.room_light.colour),
                daylight,
            ) {
                kelvin = fitted;
            }
            return (brightness, kelvin, AmbientSource::RoomModel);
        }

        (brightness, kelvin, AmbientSource::Schedule)
    }

    fn build_targets(
        settings: &ComfortSettings,
        monitor_ids: &[String],
        fullscreen_monitor_id: Option<&str>,
        brightness: i32,
        kelvin: i32,
    ) -> Vec<MonitorTarget> {
        let dim_others = fullscreen_monitor_id.is_some() && settings.fullscreen.dim_other_monitors;
        let mut targets = Vec::with_capacity(monitor_ids.len());
        for id in monitor_ids {
            let monitor = settings.for_monitor(id);
            if !monitor.enabled {
                continue;
            }
            let mut monitor_brightness = (brightness + monitor.brightness_offset).clamp(0, 100);
            if dim_others && fullscreen_monitor_id.is_none_or(|fs| !id.eq_ignore_ascii_case(fs)) {
                monitor_brightness = (f64::from(monitor_brightness)
                    * f64::from(settings.fullscreen.other_monitor_brightness_percent)
                    / 100.0)
                    .round_ties_even() as i32;
            }
            targets.push(MonitorTarget {
                monitor_id: id.clone(),
                brightness: monitor_brightness,
                kelvin,
            });
        }
        targets
    }

    /// 0 outside the night window, 1 inside it, ramping over 45 minutes after each boundary.
    pub fn night_weight(now: NaiveTime, night_start: NaiveTime, night_end: NaiveTime) -> f64 {
        const MINUTES_PER_DAY: f64 = 24.0 * 60.0;
        let ramp = Self::NIGHT_RAMP_MINUTES;
        let since_start = Self::wrap(
            Self::minutes_of_day(now) - Self::minutes_of_day(night_start),
            MINUTES_PER_DAY,
        );
        let night_length = Self::wrap(
            Self::minutes_of_day(night_end) - Self::minutes_of_day(night_start),
            MINUTES_PER_DAY,
        );

        if since_start < night_length {
            return (since_start / ramp).min(1.0);
        }

        let since_end = since_start - night_length;
        let weight_at_end = (night_length / ramp).min(1.0);
        if since_end < ramp {
            weight_at_end * (1.0 - (since_end / ramp))
        } else {
            0.0
        }
    }

    /// Whether modelled room lights are on: from `on_time` up to, not including, `off_time`, in local time.
    pub fn is_room_lit<Tz: TimeZone>(
        now_local: &DateTime<Tz>,
        room_light: &RoomLightSettings,
    ) -> bool {
        Self::lit_fraction(now_local.time(), room_light).is_some()
    }

    /// How far through the lit window `local_time` is, 0 at `on_time` up to just under 1 at `off_time`.
    pub fn lit_fraction(local_time: NaiveTime, room_light: &RoomLightSettings) -> Option<f64> {
        const MINUTES_PER_DAY: f64 = 24.0 * 60.0;
        let since_on = Self::wrap(
            Self::minutes_of_day(local_time) - Self::minutes_of_day(room_light.on_time),
            MINUTES_PER_DAY,
        );
        let length = Self::wrap(
            Self::minutes_of_day(room_light.off_time) - Self::minutes_of_day(room_light.on_time),
            MINUTES_PER_DAY,
        );
        (since_on < length).then(|| since_on / length)
    }

    pub const fn minimum_brightness(level: LightLevel) -> i32 {
        match level {
            LightLevel::Dim => 25,
            LightLevel::Normal => 40,
            LightLevel::Bright => 55,
        }
    }

    pub const fn light_kelvin(colour: LightColour) -> i32 {
        match colour {
            LightColour::Warm => 2700,
            LightColour::Neutral => 4000,
            LightColour::Daylight => 6500,
        }
    }

    fn minutes_of_day(time: NaiveTime) -> f64 {
        f64::from(time.num_seconds_from_midnight()) / 60.0
            + f64::from(time.nanosecond()) / 60_000_000_000.0
    }

    fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
        let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
        t * t * (3.0 - (2.0 * t))
    }

    fn lerp(from: f64, to: f64, weight: f64) -> f64 {
        from + ((to - from) * weight)
    }

    fn wrap(value: f64, period: f64) -> f64 {
        let result = value % period;
        if result < 0.0 {
            result + period
        } else {
            result
        }
    }
}
