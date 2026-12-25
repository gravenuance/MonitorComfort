use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use monitorcomfort_core::ambient::{
    CameraChoice, CameraDevice, CameraLimits, CameraSetting, ControlRange, FrameSize,
    LockedMetering,
};
use tracing::{debug, info, warn};
use windows::Win32::Media::DirectShow::{
    CameraControl_Exposure, CameraControl_Flags_Auto, CameraControl_Flags_Manual, IAMCameraControl,
    IAMVideoProcAmp, VideoProcAmp_Flags_Auto, VideoProcAmp_Flags_Manual, VideoProcAmp_Gain,
    VideoProcAmp_WhiteBalance,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_VERSION, MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{GUID, Interface};

use crate::platform::{
    CameraMeterBackend, CameraProbe, CameraProbeStep, CameraSample, CameraSweeps, MeterResult,
};

const SETTLE_TIMEOUT: Duration = Duration::from_secs(8);
const SETTLED_FOR: Duration = Duration::from_secs(1);
const MINIMUM_SETTLE: Duration = Duration::from_secs(2);
const FRAMES_AFTER_CHANGE: usize = 4;
const FRAMES_AVERAGED: usize = 8;
const MAXIMUM_EMPTY_READS: usize = 200;
const PIXEL_STRIDE_BYTES: usize = 16;
const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;

static LINEAR_FROM_SRGB: OnceLock<[f64; 256]> = OnceLock::new();

fn linear_table() -> &'static [f64; 256] {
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

/// Internal camera error classified for user-facing messages and `CameraChoice` skipping.
#[derive(Debug)]
enum CameraError {
    NotSupported(String),
    AccessDenied(String),
    BusyOrFailed(String),
    Cancelled,
}

impl std::fmt::Display for CameraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSupported(detail)
            | Self::AccessDenied(detail)
            | Self::BusyOrFailed(detail) => f.write_str(detail),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

impl CameraError {
    fn from_win(action: &str, err: &windows::core::Error) -> Self {
        if err.code().0 == E_ACCESSDENIED {
            Self::AccessDenied(format!("{action}: {}", err.message()))
        } else {
            Self::BusyOrFailed(format!(
                "{action}: 0x{:08X} {}",
                err.code().0,
                err.message()
            ))
        }
    }

    fn user_message(&self) -> String {
        match self {
            Self::NotSupported(_) => "This camera can't be used as a light meter.".to_owned(),
            Self::AccessDenied(_) => "Camera access is off in Windows privacy settings.".to_owned(),
            Self::BusyOrFailed(_) => "Camera busy or unavailable.".to_owned(),
            Self::Cancelled => "Camera reading cancelled.".to_owned(),
        }
    }
}

/// Serialized Windows Media Foundation webcam light meter.
pub struct WindowsCameraMeter {
    gate: Mutex<()>,
    mf_started: AtomicBool,
}

impl WindowsCameraMeter {
    pub fn new() -> Self {
        Self {
            gate: Mutex::new(()),
            mf_started: AtomicBool::new(false),
        }
    }

    fn ensure_started(&self) -> Result<(), CameraError> {
        if self.mf_started.load(Ordering::Acquire) {
            return Ok(());
        }
        // SAFETY: `MFStartup` initializes Media Foundation once per process.
        unsafe { MFStartup(MF_VERSION, 0) }
            .map_err(|err| CameraError::from_win("start Media Foundation", &err))?;
        self.mf_started.store(true, Ordering::Release);
        Ok(())
    }

    fn run_with_session<T, F>(
        &self,
        camera_id: Option<&str>,
        action: &str,
        work: F,
    ) -> MeterResult<T>
    where
        F: FnOnce(&CameraSession) -> Result<T, CameraError>,
    {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _com = ComGuard::init();

        if let Err(err) = self.ensure_started() {
            warn!(action, error = %err, "Could not start Media Foundation");
            return MeterResult::err(err.user_message());
        }

        let session = match CameraSession::open(camera_id) {
            Ok(Some(session)) => session,
            Ok(None) => {
                let message = if camera_id.is_none() {
                    "No camera found."
                } else {
                    "The calibrated camera isn't connected."
                };
                return MeterResult::err(message);
            }
            Err(err) => {
                warn!(action, error = %err, "Could not open camera");
                return MeterResult::err(err.user_message());
            }
        };

        let device = session.device.clone();
        match work(&session) {
            Ok(value) => {
                debug!(camera = %device.name, action, "Camera action complete");
                MeterResult::ok(value, Some(device))
            }
            Err(err) => {
                warn!(camera = %device.name, action, error = %err, "Camera action failed");
                MeterResult::err(err.user_message())
            }
        }
    }
}

impl Default for WindowsCameraMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraMeterBackend for WindowsCameraMeter {
    fn list_cameras(&self) -> Vec<CameraDevice> {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _com = ComGuard::init();

        if let Err(err) = self.ensure_started() {
            warn!(error = %err, "Could not start Media Foundation to list cameras");
            return Vec::new();
        }

        match enumerate_devices() {
            Ok(activates) => activates.iter().map(describe_activate).collect(),
            Err(err) => {
                warn!(error = %err, "Could not list cameras");
                Vec::new()
            }
        }
    }

    fn measure(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSample> {
        self.run_with_session(camera_id, "measure", |session| session.measure(cancel))
    }

    fn sweep(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSweeps> {
        self.run_with_session(camera_id, "measure response of", |session| {
            session.sweep(cancel)
        })
    }

    fn probe(
        &self,
        camera_id: Option<&str>,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> MeterResult<CameraProbe> {
        self.run_with_session(camera_id, "probe", |session| {
            session.probe(frames_per_step, cancel)
        })
    }
}

struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn init() -> Self {
        // SAFETY: Initializes MTA COM on the current worker thread; balanced in `Drop`.
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { initialized }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: Matches successful `CoInitializeEx` on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// One open webcam session that always restores exposure, gain, and white balance on `Drop`.
struct CameraSession {
    activate: IMFActivate,
    _source: IMFMediaSource,
    camera: IAMCameraControl,
    picture: Option<IAMVideoProcAmp>,
    reader: IMFSourceReader,
    device: CameraDevice,
    limits: CameraLimits,
    saved_exposure: (i32, i32),
    saved_gain: Option<(i32, i32)>,
    saved_white_balance: Option<(i32, i32)>,
}

impl CameraSession {
    fn open(chosen_id: Option<&str>) -> Result<Option<Self>, CameraError> {
        let activates = enumerate_devices()?;
        let devices: Vec<(CameraDevice, IMFActivate)> = activates
            .into_iter()
            .map(|act| (describe_activate(&act), act))
            .collect();
        let all_devices: Vec<CameraDevice> = devices.iter().map(|(d, _)| d.clone()).collect();
        let candidates = CameraChoice::candidates(&all_devices, chosen_id);

        let mut last_error: Option<CameraError> = None;
        for candidate in candidates {
            let Some((_, activate)) = devices.iter().find(|(d, _)| d.id == candidate.id) else {
                continue;
            };
            match Self::open_activate(activate.clone(), candidate.clone()) {
                Ok(session) => return Ok(Some(session)),
                Err(CameraError::NotSupported(reason)) => {
                    info!(
                        camera_name = %candidate.name,
                        camera_id = %candidate.id,
                        reason = %reason,
                        "Skipping camera without manual exposure/gain"
                    );
                    last_error = Some(CameraError::NotSupported(reason));
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(err) = last_error {
            // Every candidate existed, but none supported manual metering.
            if chosen_id.is_some() {
                return Err(err);
            }
            return Err(err);
        }
        Ok(None)
    }

    fn open_activate(activate: IMFActivate, device: CameraDevice) -> Result<Self, CameraError> {
        // SAFETY: Activating `IMFMediaSource` from an enumerated `IMFActivate`.
        let source: IMFMediaSource = unsafe { activate.ActivateObject() }
            .map_err(|err| CameraError::from_win("activate camera", &err))?;

        // Check manual exposure BEFORE creating the source reader, so virtual cameras that reject
        // stream opening or lack manual exposure get cleanly skipped as `NotSupported`.
        let Ok(camera) = source.cast::<IAMCameraControl>() else {
            shutdown_activate(&activate);
            return Err(CameraError::NotSupported(
                "The camera has no camera controls.".to_owned(),
            ));
        };

        let Some(exposure_range) = manual_camera_range(&camera, CameraControl_Exposure.0) else {
            shutdown_activate(&activate);
            return Err(CameraError::NotSupported(
                "The camera has no manual exposure.".to_owned(),
            ));
        };
        let Some(saved_exposure) = get_camera_control(&camera, CameraControl_Exposure.0) else {
            shutdown_activate(&activate);
            return Err(CameraError::NotSupported(
                "The camera has no exposure control.".to_owned(),
            ));
        };

        let picture: Option<IAMVideoProcAmp> = source.cast().ok();
        let gain_range = picture
            .as_ref()
            .and_then(|p| manual_proc_range(p, VideoProcAmp_Gain.0));
        if gain_range.is_none()
            && picture
                .as_ref()
                .is_some_and(|p| has_auto_only_proc(p, VideoProcAmp_Gain.0))
        {
            shutdown_activate(&activate);
            return Err(CameraError::NotSupported(
                "The camera's gain can't be set by hand.".to_owned(),
            ));
        }

        let saved_gain = match (&picture, gain_range) {
            (Some(p), Some(_)) => get_proc_control(p, VideoProcAmp_Gain.0),
            _ => None,
        };
        let limits = CameraLimits::new(exposure_range, saved_gain.and(gain_range));
        let saved_white_balance = picture
            .as_ref()
            .and_then(|p| get_proc_control(p, VideoProcAmp_WhiteBalance.0));

        let reader = match create_rgb32_reader(&source) {
            Ok(reader) => reader,
            Err(err) => {
                shutdown_activate(&activate);
                return Err(err);
            }
        };

        Ok(Self {
            activate,
            _source: source,
            camera,
            picture,
            reader,
            device,
            limits,
            saved_exposure,
            saved_gain,
            saved_white_balance,
        })
    }

    fn measure(&self, cancel: &AtomicBool) -> Result<CameraSample, CameraError> {
        let (exposure, gain, white_balance) = self.settle(cancel)?;
        let mut read_error: Option<CameraError> = None;

        let (setting, mean_y) =
            LockedMetering::measure(self.limits, CameraSetting::new(exposure, gain), |setting| {
                if read_error.is_some() {
                    return 0.0;
                }
                if let Err(err) = self.lock_exposure_gain(setting.exposure_log2, setting.gain) {
                    read_error = Some(err);
                    return 0.0;
                }
                match self.mean_linear_y(FRAMES_AVERAGED, cancel) {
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

    fn sweep(&self, cancel: &AtomicBool) -> Result<CameraSweeps, CameraError> {
        let (settled_exposure, _, _) = self.settle(cancel)?;
        let exp_range = self.limits.exposure;

        let mid_gain = self.limits.metering_gain();
        let mut exposures = Vec::new();
        let longest = exp_range.max().min(settled_exposure + 2 * exp_range.step());
        let mut exposure = exp_range.snap(settled_exposure - 5 * exp_range.step());
        while exposure <= longest {
            self.lock_exposure_gain(exposure, mid_gain)?;
            let y = self.mean_linear_y(FRAMES_AVERAGED / 2, cancel)?;
            exposures.push((exposure, y));
            match exposure.checked_add(exp_range.step()) {
                Some(next) if next > exposure => exposure = next,
                _ => break,
            }
        }

        let gain_exposure = exp_range.snap(settled_exposure - 1);
        let mut gains = Vec::new();
        for gain in self.limits.gain_ladder(8).unwrap_or_default() {
            self.lock_exposure_gain(gain_exposure, gain)?;
            let y = self.mean_linear_y(FRAMES_AVERAGED / 2, cancel)?;
            gains.push((gain, y));
        }

        Ok(CameraSweeps {
            exposure: exposures,
            gain: gains,
        })
    }

    fn probe(
        &self,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> Result<CameraProbe, CameraError> {
        let (exposure, gain, _) = self.settle(cancel)?;
        let settled_y = self.read_frames((frames_per_step / 2).max(1), cancel)?;

        self.lock_exposure_gain(exposure, gain)?;
        let mut steps = vec![CameraProbeStep {
            exposure_log2: exposure,
            gain,
            frames_y: self.read_frames(frames_per_step, cancel)?,
        }];

        let gain_exposure = self.limits.exposure.snap(exposure - 1);
        let mut gains = self.limits.gain_ladder(4).unwrap_or_default();
        let reversed: Vec<i32> = gains.iter().rev().skip(1).copied().collect();
        gains.extend(reversed);

        for g in gains {
            self.lock_exposure_gain(gain_exposure, g)?;
            steps.push(CameraProbeStep {
                exposure_log2: gain_exposure,
                gain: g,
                frames_y: self.read_frames(frames_per_step, cancel)?,
            });
        }

        Ok(CameraProbe {
            settled_exposure_log2: exposure,
            settled_gain: gain,
            settled_frames_y: settled_y,
            steps,
        })
    }

    fn settle(&self, cancel: &AtomicBool) -> Result<(i32, i32, Option<i32>), CameraError> {
        // SAFETY: Restoring auto mode for exposure (and WB if supported) so AE can settle.
        let _ = unsafe {
            self.camera.Set(
                CameraControl_Exposure.0,
                self.saved_exposure.0,
                CameraControl_Flags_Auto.0,
            )
        };
        if let (Some(pic), Some((wb_val, _))) = (&self.picture, self.saved_white_balance) {
            // SAFETY: Setting white balance to auto during settle.
            let _ = unsafe {
                pic.Set(
                    VideoProcAmp_WhiteBalance.0,
                    wb_val,
                    VideoProcAmp_Flags_Auto.0,
                )
            };
        }

        let start = Instant::now();
        let mut last: Option<(i32, i32, Option<i32>)> = None;
        let mut stable_since = Duration::ZERO;

        while start.elapsed() < SETTLE_TIMEOUT {
            self.read_frame(cancel)?;
            let exp = get_camera_control(&self.camera, CameraControl_Exposure.0)
                .map(|(v, _)| v)
                .ok_or_else(|| {
                    CameraError::BusyOrFailed("could not read camera exposure".to_owned())
                })?;
            let gain = self.gain_now()?;
            let wb = self.white_balance_now();
            let current = (exp, gain, wb);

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

    fn gain_now(&self) -> Result<i32, CameraError> {
        match (&self.picture, self.saved_gain) {
            (Some(pic), Some(_)) => get_proc_control(pic, VideoProcAmp_Gain.0)
                .map(|(v, _)| v)
                .ok_or_else(|| CameraError::BusyOrFailed("could not read camera gain".to_owned())),
            _ => Ok(0),
        }
    }

    fn white_balance_now(&self) -> Option<i32> {
        match (&self.picture, self.saved_white_balance) {
            (Some(pic), Some(_)) => {
                get_proc_control(pic, VideoProcAmp_WhiteBalance.0).map(|(v, _)| v)
            }
            _ => None,
        }
    }

    fn lock_exposure_gain(&self, exposure: i32, gain: i32) -> Result<(), CameraError> {
        // SAFETY: Locking manual exposure on `IAMCameraControl`.
        unsafe {
            self.camera.Set(
                CameraControl_Exposure.0,
                exposure,
                CameraControl_Flags_Manual.0,
            )
        }
        .map_err(|err| CameraError::from_win("lock exposure", &err))?;

        if let (Some(pic), Some(_)) = (&self.picture, self.saved_gain) {
            // SAFETY: Locking manual gain on `IAMVideoProcAmp`.
            unsafe { pic.Set(VideoProcAmp_Gain.0, gain, VideoProcAmp_Flags_Manual.0) }
                .map_err(|err| CameraError::from_win("lock gain", &err))?;
        }
        Ok(())
    }

    fn mean_linear_y(&self, frames: usize, cancel: &AtomicBool) -> Result<f64, CameraError> {
        for _ in 0..FRAMES_AFTER_CHANGE {
            self.read_frame(cancel)?;
        }
        let mut total = 0.0;
        for _ in 0..frames {
            total += self.read_frame(cancel)?;
        }
        Ok(total / frames.max(1) as f64)
    }

    fn read_frames(&self, count: usize, cancel: &AtomicBool) -> Result<Vec<f64>, CameraError> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.read_frame(cancel)?);
        }
        Ok(out)
    }

    fn read_frame(&self, cancel: &AtomicBool) -> Result<f64, CameraError> {
        let table = linear_table();
        let stream_index =
            u32::try_from(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0).unwrap_or(0xFFFF_FFFC);

        for _ in 0..MAXIMUM_EMPTY_READS {
            if cancel.load(Ordering::Relaxed) {
                return Err(CameraError::Cancelled);
            }

            let mut sample = None;
            // SAFETY: Reading the next video sample synchronously from the RGB32 source reader.
            unsafe {
                self.reader
                    .ReadSample(stream_index, 0, None, None, None, Some(&raw mut sample))
            }
            .map_err(|err| CameraError::from_win("read camera frame", &err))?;

            let Some(sample) = sample else {
                continue;
            };

            // SAFETY: Converting sample to a contiguous media buffer and locking its bytes.
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|err| CameraError::from_win("convert camera buffer", &err))?;
            let mut data_ptr = std::ptr::null_mut();
            let mut current_len = 0_u32;
            // SAFETY: Locking `buffer` yields a valid pointer for `current_len` bytes until `Unlock`.
            unsafe { buffer.Lock(&raw mut data_ptr, None, Some(&raw mut current_len)) }
                .map_err(|err| CameraError::from_win("lock camera buffer", &err))?;

            let mean = if data_ptr.is_null() || current_len == 0 {
                0.0
            } else {
                // SAFETY: `buffer.Lock` guarantees `data_ptr` is readable for `current_len` bytes.
                let pixels = unsafe { std::slice::from_raw_parts(data_ptr, current_len as usize) };
                mean_bgrx_linear_luma(pixels, table)
            };

            // SAFETY: Always unlock after `Lock` succeeded.
            let _ = unsafe { buffer.Unlock() };
            return Ok(mean);
        }

        Err(CameraError::NotSupported(
            "The camera delivered no frames.".to_owned(),
        ))
    }
}

impl Drop for CameraSession {
    fn drop(&mut self) {
        // Restore every camera setting to what other apps had before we opened it.
        // SAFETY: Restoring original exposure value and flags on the live camera control.
        let _ = unsafe {
            self.camera.Set(
                CameraControl_Exposure.0,
                self.saved_exposure.0,
                self.saved_exposure.1,
            )
        };
        if let (Some(pic), Some((val, flags))) = (&self.picture, self.saved_gain) {
            // SAFETY: Restoring original gain value and flags.
            let _ = unsafe { pic.Set(VideoProcAmp_Gain.0, val, flags) };
        }
        if let (Some(pic), Some((val, flags))) = (&self.picture, self.saved_white_balance) {
            // SAFETY: Restoring original white balance value and flags.
            let _ = unsafe { pic.Set(VideoProcAmp_WhiteBalance.0, val, flags) };
        }
        shutdown_activate(&self.activate);
    }
}

fn shutdown_activate(activate: &IMFActivate) {
    // SAFETY: Shutting down the activated Media Foundation device; ignoring errors if already closed.
    let _ = unsafe { activate.ShutdownObject() };
}

fn enumerate_devices() -> Result<Vec<IMFActivate>, CameraError> {
    let mut query: Option<IMFAttributes> = None;
    // SAFETY: Creating a Media Foundation attribute store for video-capture enumeration.
    unsafe { MFCreateAttributes(&raw mut query, 2) }
        .map_err(|err| CameraError::from_win("create camera query attributes", &err))?;
    let query =
        query.ok_or_else(|| CameraError::BusyOrFailed("null attribute store".to_owned()))?;

    // SAFETY: Setting the video capture device source type GUID on `query`.
    unsafe {
        query.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|err| CameraError::from_win("configure camera query", &err))?;

    let mut raw_list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0_u32;
    // SAFETY: `MFEnumDeviceSources` allocates an array of `count` `IMFActivate` pointers via CoTaskMem.
    unsafe { MFEnumDeviceSources(&query, &raw mut raw_list, &raw mut count) }
        .map_err(|err| CameraError::from_win("enumerate cameras", &err))?;

    let mut result = Vec::with_capacity(count as usize);
    if !raw_list.is_null() {
        // SAFETY: `raw_list` has `count` initialized `Option<IMFActivate>` slots owned by us.
        let slice = unsafe { std::slice::from_raw_parts_mut(raw_list, count as usize) };
        for slot in slice {
            if let Some(activate) = slot.take() {
                result.push(activate);
            }
        }
        // SAFETY: `raw_list` was allocated by `MFEnumDeviceSources` using COM task memory.
        unsafe { CoTaskMemFree(Some(raw_list.cast())) };
    }
    Ok(result)
}

fn describe_activate(activate: &IMFActivate) -> CameraDevice {
    let name = read_allocated_string(activate, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME)
        .unwrap_or_else(|| "Camera".to_owned());
    let id = read_allocated_string(
        activate,
        &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
    )
    .unwrap_or_else(|| name.clone());
    CameraDevice::new(id, name)
}

fn read_allocated_string(activate: &IMFActivate, key: &GUID) -> Option<String> {
    let mut pwstr = windows::core::PWSTR::null();
    let mut len = 0_u32;
    // SAFETY: `GetAllocatedString` allocates a NUL-terminated UTF-16 string via CoTaskMem.
    if unsafe { activate.GetAllocatedString(key, &raw mut pwstr, &raw mut len) }.is_err()
        || pwstr.is_null()
    {
        return None;
    }
    // SAFETY: `pwstr` is valid for `len` UTF-16 code units until `CoTaskMemFree`.
    let slice = unsafe { std::slice::from_raw_parts(pwstr.0, len as usize) };
    let text = String::from_utf16_lossy(slice);
    // SAFETY: `pwstr` was allocated by `GetAllocatedString` via COM task memory.
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    Some(text)
}

fn create_rgb32_reader(source: &IMFMediaSource) -> Result<IMFSourceReader, CameraError> {
    let mut attrs: Option<IMFAttributes> = None;
    // SAFETY: Creating attributes for the Media Foundation source reader.
    unsafe { MFCreateAttributes(&raw mut attrs, 2) }
        .map_err(|err| CameraError::from_win("create reader attributes", &err))?;
    let attrs = attrs.ok_or_else(|| CameraError::BusyOrFailed("null reader attrs".to_owned()))?;
    // SAFETY: Enables color conversion from YUY2/NV12/MJPEG to RGB32.
    unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
        .map_err(|err| CameraError::from_win("enable video processing", &err))?;

    // SAFETY: Creating a source reader on the active `IMFMediaSource`.
    let reader = unsafe { MFCreateSourceReaderFromMediaSource(source, &attrs) }
        .map_err(|err| CameraError::from_win("open camera stream", &err))?;

    // SAFETY: Creating output media type requesting RGB32 video.
    let output: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|err| CameraError::from_win("create output media type", &err))?;
    // SAFETY: Configuring RGB32 video output type.
    unsafe {
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| CameraError::from_win("set video major type", &err))?;
        output
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|err| CameraError::from_win("set RGB32 subtype", &err))?;
    }

    let sizes = native_frame_sizes(&reader);
    if let Some(size) = FrameSize::pick(&sizes) {
        let w = u64::from(u32::try_from(size.width).unwrap_or(640));
        let h = u64::from(u32::try_from(size.height).unwrap_or(480));
        // SAFETY: Packed `(width << 32) | height` matches `MF_MT_FRAME_SIZE`.
        let _ = unsafe { output.SetUINT64(&MF_MT_FRAME_SIZE, (w << 32) | h) };
    }

    let stream_index = u32::try_from(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0).unwrap_or(0xFFFF_FFFC);
    // SAFETY: Selecting RGB32 output on the first video stream.
    unsafe { reader.SetCurrentMediaType(stream_index, None, &output) }
        .map_err(|err| CameraError::from_win("set RGB32 output format", &err))?;

    Ok(reader)
}

fn native_frame_sizes(reader: &IMFSourceReader) -> Vec<FrameSize> {
    let mut sizes = Vec::new();
    let stream_index = u32::try_from(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0).unwrap_or(0xFFFF_FFFC);
    for index in 0..256_u32 {
        // SAFETY: Enumerating native media types until `GetNativeMediaType` returns an error.
        let Ok(media_type) = (unsafe { reader.GetNativeMediaType(stream_index, index) }) else {
            break;
        };
        // SAFETY: Querying packed frame dimensions if present on this native type.
        if let Ok(packed) = unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let width = i32::try_from(packed >> 32).unwrap_or(0);
            let height = i32::try_from(packed & 0xFFFF_FFFF).unwrap_or(0);
            if width > 0 && height > 0 {
                sizes.push(FrameSize::new(width, height));
            }
        }
    }
    sizes
}

fn get_camera_control(ctrl: &IAMCameraControl, property: i32) -> Option<(i32, i32)> {
    let mut value = 0_i32;
    let mut flags = 0_i32;
    // SAFETY: Querying current value and flags from `IAMCameraControl`.
    unsafe { ctrl.Get(property, &raw mut value, &raw mut flags) }
        .ok()
        .map(|()| (value, flags))
}

fn manual_camera_range(ctrl: &IAMCameraControl, property: i32) -> Option<ControlRange> {
    let mut min = 0_i32;
    let mut max = 0_i32;
    let mut step = 0_i32;
    let mut default = 0_i32;
    let mut flags = 0_i32;
    // SAFETY: Querying supported control range from `IAMCameraControl`.
    unsafe {
        ctrl.GetRange(
            property,
            &raw mut min,
            &raw mut max,
            &raw mut step,
            &raw mut default,
            &raw mut flags,
        )
    }
    .ok()?;
    if (flags & CameraControl_Flags_Manual.0) != 0 && max > min {
        ControlRange::new(min, max, step).ok()
    } else {
        None
    }
}

fn get_proc_control(ctrl: &IAMVideoProcAmp, property: i32) -> Option<(i32, i32)> {
    let mut value = 0_i32;
    let mut flags = 0_i32;
    // SAFETY: Querying current value and flags from `IAMVideoProcAmp`.
    unsafe { ctrl.Get(property, &raw mut value, &raw mut flags) }
        .ok()
        .map(|()| (value, flags))
}

fn manual_proc_range(ctrl: &IAMVideoProcAmp, property: i32) -> Option<ControlRange> {
    let mut min = 0_i32;
    let mut max = 0_i32;
    let mut step = 0_i32;
    let mut default = 0_i32;
    let mut flags = 0_i32;
    // SAFETY: Querying supported range from `IAMVideoProcAmp`.
    unsafe {
        ctrl.GetRange(
            property,
            &raw mut min,
            &raw mut max,
            &raw mut step,
            &raw mut default,
            &raw mut flags,
        )
    }
    .ok()?;
    if (flags & VideoProcAmp_Flags_Manual.0) != 0 && max > min {
        ControlRange::new(min, max, step).ok()
    } else {
        None
    }
}

fn has_auto_only_proc(ctrl: &IAMVideoProcAmp, property: i32) -> bool {
    let mut min = 0_i32;
    let mut max = 0_i32;
    let mut step = 0_i32;
    let mut default = 0_i32;
    let mut flags = 0_i32;
    // SAFETY: Querying supported range flags from `IAMVideoProcAmp`.
    if unsafe {
        ctrl.GetRange(
            property,
            &raw mut min,
            &raw mut max,
            &raw mut step,
            &raw mut default,
            &raw mut flags,
        )
    }
    .is_err()
    {
        return false;
    }
    (flags & VideoProcAmp_Flags_Auto.0) != 0 && (flags & VideoProcAmp_Flags_Manual.0) == 0
}

fn mean_bgrx_linear_luma(pixels: &[u8], table: &[f64; 256]) -> f64 {
    let mut sum = 0.0;
    let mut count = 0_usize;
    let mut idx = 0_usize;
    while idx + 2 < pixels.len() {
        let b = table[usize::from(pixels[idx])];
        let g = table[usize::from(pixels[idx + 1])];
        let r = table[usize::from(pixels[idx + 2])];
        sum += 0.0722 * b + 0.7152 * g + 0.2126 * r;
        count += 1;
        idx += PIXEL_STRIDE_BYTES;
    }
    if count == 0 { 0.0 } else { sum / count as f64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linear_luma_matches_rec709_endpoints() {
        let table = linear_table();
        let black = vec![0_u8; 32];
        assert!(mean_bgrx_linear_luma(&black, table).abs() < 1e-12);

        // BGRX white pixels
        let white = vec![255_u8; 32];
        assert!((mean_bgrx_linear_luma(&white, table) - 1.0).abs() < 1e-9);
    }
}
