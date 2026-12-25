use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// One webcam measurement: light in stops on the camera's scale, and the light's colour if known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmbientReading {
    pub at: DateTime<Utc>,
    pub light_stops: f64,
    pub kelvin: Option<i32>,
}

impl AmbientReading {
    pub const fn new(at: DateTime<Utc>, light_stops: f64, kelvin: Option<i32>) -> Self {
        Self {
            at,
            light_stops,
            kelvin,
        }
    }
}

/// A light level and the screen brightness the user found comfortable in it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalibrationPoint {
    pub stops: f64,
    pub brightness: i32,
}

impl CalibrationPoint {
    pub const fn new(stops: f64, brightness: i32) -> Self {
        Self { stops, brightness }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CalibrationLevel {
    Bright,
    Dim,
}

/// The user's comfortable brightness in a bright room and in a dim one. With both, the dimming rate
/// comes from the user's own two choices; with one, a fixed rate per stop is used around it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AmbientCalibration {
    pub bright: Option<CalibrationPoint>,
    pub dim: Option<CalibrationPoint>,
}

impl AmbientCalibration {
    /// Closer than this, the two levels can't give a trustworthy dimming rate.
    pub const MINIMUM_SEPARATION_STOPS: f64 = 0.25;

    pub const fn empty() -> Self {
        Self {
            bright: None,
            dim: None,
        }
    }

    pub const fn new(bright: Option<CalibrationPoint>, dim: Option<CalibrationPoint>) -> Self {
        Self { bright, dim }
    }

    pub const fn has_any_point(self) -> bool {
        self.bright.is_some() || self.dim.is_some()
    }

    /// The brightest calibrated light level, or `None` without a point.
    pub fn brightest_stops(self) -> Option<f64> {
        self.bright.or(self.dim).map(|p| p.stops)
    }

    /// Sets one level's point, or explains why it doesn't fit the other level: the bright room must
    /// be measurably brighter than the dim one, and must not want a dimmer screen.
    pub fn with(
        self,
        level: CalibrationLevel,
        point: CalibrationPoint,
    ) -> Result<Self, &'static str> {
        let (bright, dim) = match level {
            CalibrationLevel::Bright => (Some(point), self.dim),
            CalibrationLevel::Dim => (self.bright, Some(point)),
        };

        if let (Some(b), Some(d)) = (bright, dim) {
            if b.stops - d.stops < Self::MINIMUM_SEPARATION_STOPS {
                return Err("The light barely changed. Dim the room more and try again.");
            }
            if b.brightness < d.brightness {
                return Err("The dim room needs a lower brightness than the bright one.");
            }
        }

        Ok(Self { bright, dim })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the calibration has no point")]
pub struct MissingCalibrationPoint;

pub struct AmbientMapping;

impl AmbientMapping {
    /// Readings older than this fall back to the room-light model.
    pub const MAXIMUM_AGE: Duration = Duration::minutes(30);

    /// Below this many stops under the brightest calibration, the camera mostly sees the screens' own glow.
    pub const COLOUR_RELIABLE_BELOW_REFERENCE: f64 = 3.0;

    // A driver's white balance outside this is a fault or another unit, not a room light's colour.
    const LOWEST_PLAUSIBLE_KELVIN: i32 = 1500;
    const HIGHEST_PLAUSIBLE_KELVIN: i32 = 10000;
    const LOWEST_BRIGHTNESS: f64 = 5.0;
    const HIGHEST_BRIGHTNESS: f64 = 100.0;

    pub fn is_fresh(reading: &AmbientReading, now: DateTime<Utc>) -> bool {
        let age = now - reading.at;
        age >= Duration::zero() && age <= Self::MAXIMUM_AGE
    }

    /// With both points, brightness follows the straight line through them (in stops), continuing
    /// beyond them; with one point, it moves `brightness_per_stop` per stop from it.
    pub fn brightness(
        calibration: AmbientCalibration,
        light_stops: f64,
        brightness_per_stop: f64,
    ) -> Result<i32, MissingCalibrationPoint> {
        let anchor = calibration
            .bright
            .or(calibration.dim)
            .ok_or(MissingCalibrationPoint)?;
        let per_stop = if let (Some(bright), Some(dim)) = (calibration.bright, calibration.dim) {
            f64::from(bright.brightness - dim.brightness) / (bright.stops - dim.stops)
        } else {
            brightness_per_stop
        };

        let brightness = f64::from(anchor.brightness) + (per_stop * (light_stops - anchor.stops));
        Ok(brightness
            .round_ties_even()
            .clamp(Self::LOWEST_BRIGHTNESS, Self::HIGHEST_BRIGHTNESS) as i32)
    }

    /// The light's colour, when the room is bright enough for the camera to judge it and the value is plausible.
    pub fn reliable_kelvin(
        calibration: AmbientCalibration,
        reading: &AmbientReading,
    ) -> Option<i32> {
        let reference = calibration.brightest_stops()?;
        let kelvin = reading.kelvin?;
        if reading.light_stops >= reference - Self::COLOUR_RELIABLE_BELOW_REFERENCE
            && (Self::LOWEST_PLAUSIBLE_KELVIN..=Self::HIGHEST_PLAUSIBLE_KELVIN).contains(&kelvin)
        {
            Some(kelvin)
        } else {
            None
        }
    }
}

/// Steadies automatic readings, so the screens hold still while the room doesn't perceptibly change.
pub struct AmbientSmoothing;

impl AmbientSmoothing {
    /// Changes smaller than this are taken as noise.
    pub const DEADBAND_STOPS: f64 = 0.25;

    /// Changes this large, such as the lights going off, are followed at once.
    pub const JUMP_STOPS: f64 = 1.0;

    /// The most the light's colour moves per reading while the light level drifts.
    pub const MAXIMUM_KELVIN_STEP: i32 = 300;

    pub fn next(held: Option<&AmbientReading>, raw: &AmbientReading) -> AmbientReading {
        let Some(prev) = held.filter(|h| AmbientMapping::is_fresh(h, raw.at)) else {
            return raw.clone();
        };

        let change = raw.light_stops - prev.light_stops;
        let magnitude = change.abs();
        if magnitude < Self::DEADBAND_STOPS {
            AmbientReading {
                at: raw.at,
                light_stops: prev.light_stops,
                kelvin: prev.kelvin,
            }
        } else if magnitude < Self::JUMP_STOPS {
            AmbientReading {
                at: raw.at,
                light_stops: prev.light_stops + (change / 2.0),
                kelvin: Self::step_colour(prev.kelvin, raw.kelvin),
            }
        } else {
            raw.clone()
        }
    }

    fn step_colour(held: Option<i32>, raw: Option<i32>) -> Option<i32> {
        match (held, raw) {
            (Some(from), Some(to)) => Some(
                from + (to - from).clamp(-Self::MAXIMUM_KELVIN_STEP, Self::MAXIMUM_KELVIN_STEP),
            ),
            (_, r) => r,
        }
    }
}

/// A video capture device: stable platform ID and display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraDevice {
    pub id: String,
    pub name: String,
}

impl CameraDevice {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
        }
    }
}

/// A frame size a camera offers natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameSize {
    pub width: i32,
    pub height: i32,
}

impl FrameSize {
    const PREFERRED: Self = Self {
        width: 640,
        height: 480,
    };

    pub const fn new(width: i32, height: i32) -> Self {
        Self { width, height }
    }

    /// 640×480 when offered, as most webcams do; otherwise the smallest positive size.
    pub fn pick(offered: &[Self]) -> Option<Self> {
        let mut smallest: Option<Self> = None;
        for &size in offered {
            if size == Self::PREFERRED {
                return Some(size);
            }
            if size.width > 0 && size.height > 0 {
                let area = i64::from(size.width) * i64::from(size.height);
                if smallest.is_none_or(|s| area < i64::from(s.width) * i64::from(s.height)) {
                    smallest = Some(size);
                }
            }
        }
        smallest
    }
}

/// Outcome of trying to open a single camera candidate.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CameraOpenError {
    #[error("{0}")]
    NotSupported(String),
    #[error("{0}")]
    InUseOrFailed(String),
}

/// Which camera the light meter uses.
pub struct CameraChoice;

impl CameraChoice {
    /// The cameras to try, in order. With `chosen_id` set it is only that camera (or the one
    /// connected camera of the same model on another USB port).
    pub fn candidates(cameras: &[CameraDevice], chosen_id: Option<&str>) -> Vec<CameraDevice> {
        let Some(chosen) = chosen_id else {
            return cameras.to_vec();
        };

        if let Some(exact) = cameras.iter().find(|c| c.id.eq_ignore_ascii_case(chosen)) {
            return vec![exact.clone()];
        }

        let Some(model) = Self::model_key(chosen) else {
            return Vec::new();
        };
        let same_model: Vec<CameraDevice> = cameras
            .iter()
            .filter(|c| Self::model_key(&c.id).is_some_and(|m| m.eq_ignore_ascii_case(&model)))
            .cloned()
            .collect();
        if same_model.len() == 1 {
            same_model
        } else {
            Vec::new()
        }
    }

    // A symbolic link reads \\?\usb#vid_046d&pid_0892&mi_00#<instance>#{interface}; the first two parts name the model.
    fn model_key(id: &str) -> Option<String> {
        let mut parts = id.split('#');
        let first = parts.next()?;
        let second = parts.next()?;
        let _third = parts.next()?;
        if second.is_empty() {
            None
        } else {
            Some(format!("{first}#{second}"))
        }
    }

    /// Opens the first candidate that can meter, skipping ones without the controls.
    pub fn open_first_usable<T, F, S>(
        candidates: &[CameraDevice],
        mut open: F,
        mut skipped: S,
    ) -> Result<Option<T>, CameraOpenError>
    where
        F: FnMut(&CameraDevice) -> Result<T, CameraOpenError>,
        S: FnMut(&CameraDevice, &str),
    {
        let mut last_unsupported: Option<CameraOpenError> = None;
        for camera in candidates {
            match open(camera) {
                Ok(handle) => return Ok(Some(handle)),
                Err(CameraOpenError::NotSupported(reason)) => {
                    skipped(camera, &reason);
                    last_unsupported = Some(CameraOpenError::NotSupported(reason));
                }
                Err(other) => return Err(other),
            }
        }

        if let Some(err) = last_unsupported {
            return Err(err);
        }
        Ok(None)
    }
}

/// A gain setting and how many stops (doublings of light) it adds over the lowest gain.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GainPoint {
    pub gain: i32,
    pub stops: f64,
}

impl GainPoint {
    pub const fn new(gain: i32, stops: f64) -> Self {
        Self { gain, stops }
    }
}

/// How a webcam's picture brightness responds to exposure and gain, measured once per camera.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CameraResponse {
    pub gamma: f64,
    pub gain_curve: Vec<GainPoint>,
}

impl CameraResponse {
    const DARKEST_USABLE: f64 = 0.002;
    const BRIGHTEST_USABLE: f64 = 0.6;
    const MINIMUM_EXPOSURE_POINTS: usize = 3;
    const MINIMUM_GAMMA: f64 = 0.5;
    const MAXIMUM_GAMMA: f64 = 3.0;

    pub fn new(gamma: f64, gain_curve: Vec<GainPoint>) -> Self {
        Self { gamma, gain_curve }
    }

    /// The scene's light in stops on this camera's scale. `None` when the picture is black.
    pub fn light_stops(&self, mean_linear_y: f64, exposure_log2: i32, gain: i32) -> Option<f64> {
        if mean_linear_y > 0.0 && mean_linear_y.is_finite() {
            Some(
                (mean_linear_y.log2() / self.gamma)
                    - f64::from(exposure_log2)
                    - self.gain_stops(gain),
            )
        } else {
            None
        }
    }

    /// Stops added by a gain setting, interpolated between measured points and held at the ends.
    pub fn gain_stops(&self, gain: i32) -> f64 {
        let Some(first) = self.gain_curve.first() else {
            return 0.0;
        };
        if gain <= first.gain {
            return first.stops;
        }
        for window in self.gain_curve.windows(2) {
            let lower = window[0];
            let upper = window[1];
            if gain <= upper.gain {
                let span = upper.gain - lower.gain;
                if span == 0 {
                    return upper.stops;
                }
                let fraction = f64::from(gain - lower.gain) / f64::from(span);
                return lower.stops + ((upper.stops - lower.stops) * fraction);
            }
        }
        self.gain_curve.last().map_or(0.0, |p| p.stops)
    }

    /// Fits the response from an exposure sweep at fixed gain and a gain sweep at fixed exposure.
    pub fn fit(exposure_sweep: &[(i32, f64)], gain_sweep: &[(i32, f64)]) -> Option<Self> {
        let usable: Vec<(f64, f64)> = exposure_sweep
            .iter()
            .copied()
            .filter(|&(_, mean_y)| {
                mean_y.is_finite()
                    && (Self::DARKEST_USABLE..=Self::BRIGHTEST_USABLE).contains(&mean_y)
            })
            .map(|(exp, mean_y)| (f64::from(exp), mean_y.log2()))
            .collect();

        if usable.len() < Self::MINIMUM_EXPOSURE_POINTS {
            return None;
        }

        let count = usable.len() as f64;
        let mean_x = usable.iter().map(|&(x, _)| x).sum::<f64>() / count;
        let mean_log = usable.iter().map(|&(_, y)| y).sum::<f64>() / count;
        let covariance: f64 = usable
            .iter()
            .map(|&(x, y)| (x - mean_x) * (y - mean_log))
            .sum();
        let variance: f64 = usable.iter().map(|&(x, _)| (x - mean_x).powi(2)).sum();
        if variance == 0.0 {
            return None;
        }
        let gamma = covariance / variance;
        if !gamma.is_finite() || !(Self::MINIMUM_GAMMA..=Self::MAXIMUM_GAMMA).contains(&gamma) {
            return None;
        }

        if gain_sweep.is_empty() {
            return Some(Self::new(gamma, Vec::new()));
        }

        let mut gains: Vec<(i32, f64)> = gain_sweep
            .iter()
            .copied()
            .filter(|&(_, mean_y)| mean_y > 0.0 && mean_y.is_finite())
            .collect();
        gains.sort_by_key(|&(gain, _)| gain);
        if gains.len() < 2 {
            return None;
        }

        let base_log = gains[0].1.log2();
        let mut curve = Vec::with_capacity(gains.len());
        let mut highest = 0.0_f64;
        for (gain, mean_y) in gains {
            highest = highest.max((mean_y.log2() - base_log) / gamma);
            curve.push(GainPoint::new(gain, highest));
        }

        Some(Self::new(gamma, curve))
    }
}

/// A manual camera setting: exposure in log2 seconds and a gain value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraSetting {
    pub exposure_log2: i32,
    pub gain: i32,
}

impl CameraSetting {
    pub const fn new(exposure_log2: i32, gain: i32) -> Self {
        Self {
            exposure_log2,
            gain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid control range: min {min} exceeds max {max}")]
pub struct InvalidControlRange {
    pub min: i32,
    pub max: i32,
}

/// A manual camera control's range as the driver reports it; values off its step grid may be rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlRange {
    min: i32,
    max: i32,
    step: i32,
}

impl ControlRange {
    pub fn new(min: i32, max: i32, step: i32) -> Result<Self, InvalidControlRange> {
        if max < min {
            return Err(InvalidControlRange { min, max });
        }
        Ok(Self {
            min,
            max,
            // Some drivers report a step of 0 for a continuous control.
            step: step.max(1),
        })
    }

    pub const fn min(self) -> i32 {
        self.min
    }

    pub const fn max(self) -> i32 {
        self.max
    }

    pub const fn step(self) -> i32 {
        self.step
    }

    /// The nearest value on the step grid from `min`, within the range.
    pub fn snap(self, value: i32) -> i32 {
        let clamped = value.clamp(self.min, self.max);
        // Rust's `f64::round` rounds midpoint away from zero, matching C#'s MidpointRounding.AwayFromZero.
        let steps =
            ((f64::from(clamped) - f64::from(self.min)) / f64::from(self.step)).round() as i64;
        let snapped = i64::from(self.min) + (steps * i64::from(self.step));
        let final_val = if snapped > i64::from(self.max) {
            snapped - i64::from(self.step)
        } else {
            snapped
        };
        final_val as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("divisions must be at least 1, got {0}")]
pub struct InvalidDivisions(pub i32);

/// The camera's manual exposure and gain controls; a camera without a manual gain has `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraLimits {
    pub exposure: ControlRange,
    pub gain: Option<ControlRange>,
}

impl CameraLimits {
    pub const fn new(exposure: ControlRange, gain: Option<ControlRange>) -> Self {
        Self { exposure, gain }
    }

    /// The gain the response's exposure sweep is measured at, so readings there depend least on the gain curve.
    pub fn metering_gain(self) -> i32 {
        self.gain
            .map_or(0, |g| g.snap(g.min() + ((g.max() - g.min()) / 4)))
    }

    /// How far metering raises the gain at a time: a quarter of the range, or one step if that is more.
    pub fn gain_increment(self) -> i32 {
        self.gain.map_or(0, |g| Self::spacing(g, 4))
    }

    /// Gains from the lowest to the highest, about a `divisions`-th of the range apart and on the step grid.
    pub fn gain_ladder(self, divisions: i32) -> Result<Vec<i32>, InvalidDivisions> {
        if divisions < 1 {
            return Err(InvalidDivisions(divisions));
        }
        let Some(gain) = self.gain else {
            return Ok(Vec::new());
        };

        let spacing = Self::spacing(gain, divisions);
        let mut gains = Vec::new();
        let mut value = gain.min();
        loop {
            let snapped = gain.snap(value);
            if gains.last().is_none_or(|&last| snapped > last) {
                gains.push(snapped);
            }
            if value == gain.max() {
                return Ok(gains);
            }
            value = value.saturating_add(spacing).min(gain.max());
        }
    }

    fn spacing(gain: ControlRange, divisions: i32) -> i32 {
        gain.step().max((gain.max() - gain.min()) / divisions)
    }
}

pub struct LockedMetering;

impl LockedMetering {
    /// Below this the picture is close to the sensor's black level and reads too dark.
    pub const DARKEST_Y: f64 = 0.02;

    /// Above this the brightest parts of the room start to clip.
    pub const BRIGHTEST_Y: f64 = 0.15;

    const MAXIMUM_STEPS: usize = 16;

    /// Locks the metering gain and steps exposure, then gain only once exposure is at its longest,
    /// until the picture is in the well-measured range or the limits are reached.
    pub fn measure<F>(
        limits: CameraLimits,
        reported: CameraSetting,
        mut lock_and_read: F,
    ) -> (CameraSetting, f64)
    where
        F: FnMut(CameraSetting) -> f64,
    {
        let mut setting = CameraSetting::new(
            limits.exposure.snap(reported.exposure_log2),
            limits.metering_gain(),
        );
        let mut mean_y = lock_and_read(setting);
        for _ in 1..Self::MAXIMUM_STEPS {
            let Some(next) = Self::next(limits, setting, mean_y) else {
                break;
            };
            setting = next;
            mean_y = lock_and_read(setting);
        }
        (setting, mean_y)
    }

    fn next(limits: CameraLimits, setting: CameraSetting, mean_y: f64) -> Option<CameraSetting> {
        let exposure = limits.exposure;
        if mean_y > Self::BRIGHTEST_Y {
            let shorter = exposure.snap(setting.exposure_log2.saturating_sub(exposure.step()));
            return (shorter < setting.exposure_log2)
                .then_some(CameraSetting::new(shorter, setting.gain));
        }

        if mean_y >= Self::DARKEST_Y {
            return None;
        }

        let longer = exposure.snap(setting.exposure_log2.saturating_add(exposure.step()));
        if longer > setting.exposure_log2 {
            return Some(CameraSetting::new(longer, setting.gain));
        }

        let gain = limits.gain?;
        let higher = gain.snap(
            setting
                .gain
                .saturating_add(limits.gain_increment())
                .min(gain.max()),
        );
        (higher > setting.gain).then_some(CameraSetting::new(setting.exposure_log2, higher))
    }
}
