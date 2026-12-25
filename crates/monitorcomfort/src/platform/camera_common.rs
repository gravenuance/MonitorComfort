//! Platform-independent camera metering, sweep, probe, settle, and luma helpers shared by the
//! Windows Media Foundation and Linux V4L2 backends.

use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use monitorcomfort_core::ambient::{
    CameraChoice, CameraDevice, CameraLimits, CameraOpenError, CameraSetting, LockedMetering,
};
use tracing::{debug, info, warn};

use crate::platform::{CameraProbe, CameraProbeStep, CameraSample, CameraSweeps, MeterResult};

const SETTLE_TIMEOUT: Duration = Duration::from_secs(8);
const SETTLED_FOR: Duration = Duration::from_secs(1);
const MINIMUM_SETTLE: Duration = Duration::from_secs(2);
const FRAMES_AFTER_CHANGE: usize = 4;
const FRAMES_AVERAGED: usize = 8;

/// Internal camera error classified for user-facing messages and `CameraChoice` skipping.
#[derive(Debug)]
pub enum CameraError {
    NotSupported(String),
    AccessDenied(String),
    BusyOrFailed(String),
    Cancelled,
}

impl fmt::Display for CameraError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSupported(detail)
            | Self::AccessDenied(detail)
            | Self::BusyOrFailed(detail) => f.write_str(detail),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl CameraError {
    pub fn user_message(&self, access_denied_message: &str) -> String {
        match self {
            Self::NotSupported(_) => "This camera can't be used as a light meter.".to_owned(),
            Self::AccessDenied(_) => access_denied_message.to_owned(),
            Self::BusyOrFailed(_) => "Camera busy or unavailable.".to_owned(),
            Self::Cancelled => "Camera reading cancelled.".to_owned(),
        }
    }
}

/// Minimal hardware primitives implemented by a Windows or Linux open camera stream.
pub trait CameraStreamOps {
    fn limits(&self) -> CameraLimits;
    fn enable_auto(&mut self);
    fn read_controls(&self) -> Result<(i32, i32, Option<i32>), CameraError>;
    fn lock_exposure_gain(&mut self, exposure_log2: i32, gain: i32) -> Result<(), CameraError>;
    fn read_frame(&mut self, cancel: &AtomicBool) -> Result<f64, CameraError>;
}

/// Opens the first usable candidate camera using `CameraChoice::open_first_usable`.
pub fn open_first_usable_session<S, F>(
    all_devices: &[CameraDevice],
    chosen_id: Option<&str>,
    mut open_one: F,
) -> Result<Option<S>, CameraError>
where
    F: FnMut(&CameraDevice) -> Result<S, CameraError>,
{
    let candidates = CameraChoice::candidates(all_devices, chosen_id);
    let mut preserved: Option<CameraError> = None;
    let outcome = CameraChoice::open_first_usable(
        &candidates,
        |candidate| match open_one(candidate) {
            Ok(session) => Ok(session),
            Err(CameraError::NotSupported(reason)) => Err(CameraOpenError::NotSupported(reason)),
            Err(CameraError::BusyOrFailed(reason)) => Err(CameraOpenError::InUseOrFailed(reason)),
            Err(err @ (CameraError::AccessDenied(_) | CameraError::Cancelled)) => {
                let text = err.to_string();
                preserved = Some(err);
                Err(CameraOpenError::InUseOrFailed(text))
            }
        },
        |candidate, reason| {
            info!(
                camera_name = %candidate.name,
                camera_id = %candidate.id,
                reason,
                "Skipping camera without manual exposure/gain"
            );
        },
    );

    match outcome {
        Ok(session) => Ok(session),
        Err(CameraOpenError::NotSupported(reason)) => Err(CameraError::NotSupported(reason)),
        Err(CameraOpenError::InUseOrFailed(reason)) => {
            Err(preserved.unwrap_or(CameraError::BusyOrFailed(reason)))
        }
    }
}

/// Formats open/run results into a user-facing [`MeterResult`].
pub fn finish_camera_action<T>(
    device: CameraDevice,
    action: &str,
    access_denied_message: &str,
    result: Result<T, CameraError>,
) -> MeterResult<T> {
    match result {
        Ok(value) => {
            debug!(camera = %device.name, action, "Camera action complete");
            MeterResult::ok(value, Some(device))
        }
        Err(err) => {
            warn!(camera = %device.name, action, error = %err, "Camera action failed");
            MeterResult::err(err.user_message(access_denied_message))
        }
    }
}

/// User-facing message when no matching candidate camera was connected.
pub fn missing_camera_result<T>(chosen_id: Option<&str>) -> MeterResult<T> {
    let message = if chosen_id.is_none() {
        "No camera found."
    } else {
        "The calibrated camera isn't connected."
    };
    MeterResult::err(message)
}

pub fn measure_stream<S: CameraStreamOps>(
    stream: &mut S,
    cancel: &AtomicBool,
) -> Result<CameraSample, CameraError> {
    let (exposure, gain, white_balance) = settle_stream(stream, cancel)?;
    let limits = stream.limits();
    let mut read_error: Option<CameraError> = None;

    let (setting, mean_y) =
        LockedMetering::measure(limits, CameraSetting::new(exposure, gain), |setting| {
            if read_error.is_some() {
                return 0.0;
            }
            if let Err(err) = stream.lock_exposure_gain(setting.exposure_log2, setting.gain) {
                read_error = Some(err);
                return 0.0;
            }
            match mean_linear_y(stream, FRAMES_AVERAGED, cancel) {
                Ok(y) => y,
                Err(err) => {
                    read_error = Some(err);
                    0.0
                }
            }
        });

    if let Some(err) = read_error {
        return Err(err);
    }
    Ok(CameraSample {
        exposure_log2: setting.exposure_log2,
        gain: setting.gain,
        white_balance_kelvin: white_balance,
        mean_linear_y: mean_y,
    })
}

pub fn sweep_stream<S: CameraStreamOps>(
    stream: &mut S,
    cancel: &AtomicBool,
) -> Result<CameraSweeps, CameraError> {
    let (settled_exposure, _, _) = settle_stream(stream, cancel)?;
    let limits = stream.limits();
    let exp_range = limits.exposure;

    let mid_gain = limits.metering_gain();
    let mut exposures = Vec::new();
    let longest = exp_range.max().min(settled_exposure + 2 * exp_range.step());
    let mut exposure = exp_range.snap(settled_exposure - 5 * exp_range.step());
    while exposure <= longest {
        stream.lock_exposure_gain(exposure, mid_gain)?;
        let y = mean_linear_y(stream, FRAMES_AVERAGED / 2, cancel)?;
        exposures.push((exposure, y));
        match exposure.checked_add(exp_range.step()) {
            Some(next) if next > exposure => exposure = next,
            _ => break,
        }
    }

    let gain_exposure = exp_range.snap(settled_exposure - 1);
    let mut gains = Vec::new();
    for gain in limits.gain_ladder(8).unwrap_or_default() {
        stream.lock_exposure_gain(gain_exposure, gain)?;
        let y = mean_linear_y(stream, FRAMES_AVERAGED / 2, cancel)?;
        gains.push((gain, y));
    }

    Ok(CameraSweeps {
        exposure: exposures,
        gain: gains,
    })
}

pub fn probe_stream<S: CameraStreamOps>(
    stream: &mut S,
    frames_per_step: usize,
    cancel: &AtomicBool,
) -> Result<CameraProbe, CameraError> {
    let (exposure, gain, _) = settle_stream(stream, cancel)?;
    let settled_y = read_frames(stream, (frames_per_step / 2).max(1), cancel)?;

    stream.lock_exposure_gain(exposure, gain)?;
    let mut steps = vec![CameraProbeStep {
        exposure_log2: exposure,
        gain,
        frames_y: read_frames(stream, frames_per_step, cancel)?,
    }];

    let limits = stream.limits();
    let gain_exposure = limits.exposure.snap(exposure - 1);
    let mut gains = limits.gain_ladder(4).unwrap_or_default();
    let reversed: Vec<i32> = gains.iter().rev().skip(1).copied().collect();
    gains.extend(reversed);

    for g in gains {
        stream.lock_exposure_gain(gain_exposure, g)?;
        steps.push(CameraProbeStep {
            exposure_log2: gain_exposure,
            gain: g,
            frames_y: read_frames(stream, frames_per_step, cancel)?,
        });
    }

    Ok(CameraProbe {
        settled_exposure_log2: exposure,
        settled_gain: gain,
        settled_frames_y: settled_y,
        steps,
    })
}

fn settle_stream<S: CameraStreamOps>(
    stream: &mut S,
    cancel: &AtomicBool,
) -> Result<(i32, i32, Option<i32>), CameraError> {
    stream.enable_auto();

    let start = Instant::now();
    let mut last: Option<(i32, i32, Option<i32>)> = None;
    let mut stable_since = Duration::ZERO;

    while start.elapsed() < SETTLE_TIMEOUT {
        stream.read_frame(cancel)?;
        let current = stream.read_controls()?;

        if last != Some(current) {
            last = Some(current);
            stable_since = start.elapsed();
        } else if start.elapsed().saturating_sub(stable_since) >= SETTLED_FOR
            && start.elapsed() >= MINIMUM_SETTLE
        {
            break;
        }
    }

    last.ok_or_else(|| CameraError::NotSupported("The camera delivered no frames.".to_owned()))
}

fn mean_linear_y<S: CameraStreamOps>(
    stream: &mut S,
    frames: usize,
    cancel: &AtomicBool,
) -> Result<f64, CameraError> {
    for _ in 0..FRAMES_AFTER_CHANGE {
        stream.read_frame(cancel)?;
    }
    let mut total = 0.0;
    for _ in 0..frames {
        total += stream.read_frame(cancel)?;
    }
    Ok(total / frames.max(1) as f64)
}

fn read_frames<S: CameraStreamOps>(
    stream: &mut S,
    count: usize,
    cancel: &AtomicBool,
) -> Result<Vec<f64>, CameraError> {
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(stream.read_frame(cancel)?);
    }
    Ok(out)
}

static LINEAR_FROM_SRGB: OnceLock<[f64; 256]> = OnceLock::new();

pub fn linear_table() -> &'static [f64; 256] {
    LINEAR_FROM_SRGB.get_or_init(|| {
        let mut table = [0.0_f64; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let c = f64::from(u8::try_from(i).unwrap_or(0)) / 255.0;
            *slot = if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            };
        }
        table
    })
}

/// Computes mean linear luma from a packed `YUYV` (4:2:2) buffer (`[Y0, U, Y1, V, ...]`), subsampled by 4 pixels.
pub fn mean_yuyv_linear_luma(bytes: &[u8]) -> f64 {
    let table = linear_table();
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    let mut i = 0_usize;
    while i + 1 < bytes.len() {
        sum += table[usize::from(bytes[i])];
        count += 1;
        i += 8;
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// Computes mean Rec. 709 linear luminance for packed 3- or 4-byte RGB/BGR/BGRX buffers, subsampled by 4 pixels.
pub fn mean_packed_rgb_linear_luma(
    bytes: &[u8],
    step_bytes: usize,
    r_offset: usize,
    b_offset: usize,
) -> f64 {
    let table = linear_table();
    let mut sum = 0.0_f64;
    let mut count = 0_usize;
    let mut i = 0_usize;
    while i + 2 < bytes.len() {
        let r = table[usize::from(bytes[i + r_offset])];
        let g = table[usize::from(bytes[i + 1])];
        let b = table[usize::from(bytes[i + b_offset])];
        sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
        count += 1;
        i += step_bytes;
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

/// Mean Rec. 709 linear luminance from an `RGB24` buffer (`[R, G, B, ...]`), subsampled by 4 pixels.
pub fn mean_rgb24_linear_luma(bytes: &[u8]) -> f64 {
    mean_packed_rgb_linear_luma(bytes, 12, 0, 2)
}

/// Mean Rec. 709 linear luminance from a `BGR24` buffer (`[B, G, R, ...]`), subsampled by 4 pixels.
pub fn mean_bgr24_linear_luma(bytes: &[u8]) -> f64 {
    mean_packed_rgb_linear_luma(bytes, 12, 2, 0)
}

/// Mean Rec. 709 linear luminance from a `BGRX`/`RGB32` buffer (`[B, G, R, X, ...]`), subsampled by 4 pixels.
pub fn mean_bgrx_linear_luma(bytes: &[u8]) -> f64 {
    mean_packed_rgb_linear_luma(bytes, 16, 2, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_luma_matches_rec709_endpoints_across_formats() {
        assert_eq!(mean_yuyv_linear_luma(&[]), 0.0);
        let white_yuyv = [255, 128, 255, 128, 255, 128, 255, 128];
        assert!((mean_yuyv_linear_luma(&white_yuyv) - 1.0).abs() < 1e-6);

        let black_bgrx = vec![0_u8; 32];
        assert!(mean_bgrx_linear_luma(&black_bgrx).abs() < 1e-12);
        let white_bgrx = vec![255_u8; 32];
        assert!((mean_bgrx_linear_luma(&white_bgrx) - 1.0).abs() < 1e-9);

        let red_rgb = [255, 0, 0];
        assert!((mean_rgb24_linear_luma(&red_rgb) - 0.2126).abs() < 1e-6);
        let blue_bgr = [255, 0, 0];
        assert!((mean_bgr24_linear_luma(&blue_bgr) - 0.0722).abs() < 1e-6);
    }
}
