use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use monitorcomfort_core::ambient::{CameraDevice, CameraLimits, ControlRange, FrameSize};
use tracing::warn;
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

use crate::platform::camera_common::{
    CameraError, CameraStreamOps, finish_camera_action, mean_bgrx_linear_luma, measure_stream,
    missing_camera_result, open_first_usable_session, probe_stream, sweep_stream,
};
use crate::platform::{CameraMeterBackend, CameraProbe, CameraSample, CameraSweeps, MeterResult};

const MAXIMUM_EMPTY_READS: usize = 200;
const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
const WINDOWS_ACCESS_DENIED_MESSAGE: &str = "Camera access is off in Windows privacy settings.";

fn win_camera_error(action: &str, err: &windows::core::Error) -> CameraError {
    if err.code().0 == E_ACCESSDENIED {
        CameraError::AccessDenied(format!("{action}: {}", err.message()))
    } else {
        CameraError::BusyOrFailed(format!(
            "{action}: 0x{:08X} {}",
            err.code().0,
            err.message()
        ))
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
            .map_err(|err| win_camera_error("start Media Foundation", &err))?;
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
        F: FnOnce(&mut CameraSession) -> Result<T, CameraError>,
    {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _com = ComGuard::init();

        if let Err(err) = self.ensure_started() {
            warn!(action, error = %err, "Could not start Media Foundation");
            return MeterResult::err(err.user_message(WINDOWS_ACCESS_DENIED_MESSAGE));
        }

        let mut session = match CameraSession::open(camera_id) {
            Ok(Some(session)) => session,
            Ok(None) => return missing_camera_result(camera_id),
            Err(err) => {
                warn!(action, error = %err, "Could not open camera");
                return MeterResult::err(err.user_message(WINDOWS_ACCESS_DENIED_MESSAGE));
            }
        };

        let device = session.device.clone();
        let outcome = work(&mut session);
        finish_camera_action(device, action, WINDOWS_ACCESS_DENIED_MESSAGE, outcome)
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
        self.run_with_session(camera_id, "measure", |session| {
            measure_stream(session, cancel)
        })
    }

    fn sweep(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSweeps> {
        self.run_with_session(camera_id, "measure response of", |session| {
            sweep_stream(session, cancel)
        })
    }

    fn probe(
        &self,
        camera_id: Option<&str>,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> MeterResult<CameraProbe> {
        self.run_with_session(camera_id, "probe", |session| {
            probe_stream(session, frames_per_step, cancel)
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

        open_first_usable_session(&all_devices, chosen_id, |candidate| {
            let (_, activate) = devices
                .iter()
                .find(|(d, _)| d.id == candidate.id)
                .ok_or_else(|| CameraError::BusyOrFailed("camera disappeared".to_owned()))?;
            Self::open_activate(activate.clone(), candidate.clone())
        })
    }

    fn open_activate(activate: IMFActivate, device: CameraDevice) -> Result<Self, CameraError> {
        // SAFETY: Activating `IMFMediaSource` from an enumerated `IMFActivate`.
        let source: IMFMediaSource = unsafe { activate.ActivateObject() }
            .map_err(|err| win_camera_error("activate camera", &err))?;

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
        let gain_raw = picture
            .as_ref()
            .and_then(|p| proc_range_raw(p, VideoProcAmp_Gain.0));
        let gain_range = gain_raw.and_then(|(min, max, step, flags)| {
            ((flags & VideoProcAmp_Flags_Manual.0) != 0 && max > min)
                .then(|| ControlRange::new(min, max, step).ok())
                .flatten()
        });
        if gain_range.is_none()
            && gain_raw.is_some_and(|(_, _, _, flags)| {
                (flags & VideoProcAmp_Flags_Auto.0) != 0
                    && (flags & VideoProcAmp_Flags_Manual.0) == 0
            })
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
}

impl CameraStreamOps for CameraSession {
    fn limits(&self) -> CameraLimits {
        self.limits
    }

    fn enable_auto(&mut self) {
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
    }

    fn read_controls(&self) -> Result<(i32, i32, Option<i32>), CameraError> {
        let exp = get_camera_control(&self.camera, CameraControl_Exposure.0)
            .map(|(v, _)| v)
            .ok_or_else(|| {
                CameraError::BusyOrFailed("could not read camera exposure".to_owned())
            })?;
        let gain = self.gain_now()?;
        let wb = self.white_balance_now();
        Ok((exp, gain, wb))
    }

    fn lock_exposure_gain(&mut self, exposure: i32, gain: i32) -> Result<(), CameraError> {
        // SAFETY: Locking manual exposure on `IAMCameraControl`.
        unsafe {
            self.camera.Set(
                CameraControl_Exposure.0,
                exposure,
                CameraControl_Flags_Manual.0,
            )
        }
        .map_err(|err| win_camera_error("lock exposure", &err))?;

        if let (Some(pic), Some(_)) = (&self.picture, self.saved_gain) {
            // SAFETY: Locking manual gain on `IAMVideoProcAmp`.
            unsafe { pic.Set(VideoProcAmp_Gain.0, gain, VideoProcAmp_Flags_Manual.0) }
                .map_err(|err| win_camera_error("lock gain", &err))?;
        }
        Ok(())
    }

    fn read_frame(&mut self, cancel: &AtomicBool) -> Result<f64, CameraError> {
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
            .map_err(|err| win_camera_error("read camera frame", &err))?;

            let Some(sample) = sample else {
                continue;
            };

            // SAFETY: Converting sample to a contiguous media buffer and locking its bytes.
            let buffer = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|err| win_camera_error("convert camera buffer", &err))?;
            let mut data_ptr = std::ptr::null_mut();
            let mut current_len = 0_u32;
            // SAFETY: Locking `buffer` yields a valid pointer for `current_len` bytes until `Unlock`.
            unsafe { buffer.Lock(&raw mut data_ptr, None, Some(&raw mut current_len)) }
                .map_err(|err| win_camera_error("lock camera buffer", &err))?;

            let mean = if data_ptr.is_null() || current_len == 0 {
                0.0
            } else {
                // SAFETY: `buffer.Lock` guarantees `data_ptr` is readable for `current_len` bytes.
                let pixels = unsafe { std::slice::from_raw_parts(data_ptr, current_len as usize) };
                mean_bgrx_linear_luma(pixels)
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
        .map_err(|err| win_camera_error("create camera query attributes", &err))?;
    let query =
        query.ok_or_else(|| CameraError::BusyOrFailed("null attribute store".to_owned()))?;

    // SAFETY: Setting the video capture device source type GUID on `query`.
    unsafe {
        query.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        )
    }
    .map_err(|err| win_camera_error("configure camera query", &err))?;

    let mut raw_list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0_u32;
    // SAFETY: `MFEnumDeviceSources` allocates an array of `count` `IMFActivate` pointers via CoTaskMem.
    unsafe { MFEnumDeviceSources(&query, &raw mut raw_list, &raw mut count) }
        .map_err(|err| win_camera_error("enumerate cameras", &err))?;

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
        .map_err(|err| win_camera_error("create reader attributes", &err))?;
    let attrs = attrs.ok_or_else(|| CameraError::BusyOrFailed("null reader attrs".to_owned()))?;
    // SAFETY: Enables color conversion from YUY2/NV12/MJPEG to RGB32.
    unsafe { attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1) }
        .map_err(|err| win_camera_error("enable video processing", &err))?;

    // SAFETY: Creating a source reader on the active `IMFMediaSource`.
    let reader = unsafe { MFCreateSourceReaderFromMediaSource(source, &attrs) }
        .map_err(|err| win_camera_error("open camera stream", &err))?;

    // SAFETY: Creating output media type requesting RGB32 video.
    let output: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|err| win_camera_error("create output media type", &err))?;
    // SAFETY: Configuring RGB32 video output type.
    unsafe {
        output
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|err| win_camera_error("set video major type", &err))?;
        output
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(|err| win_camera_error("set RGB32 subtype", &err))?;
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
        .map_err(|err| win_camera_error("set RGB32 output format", &err))?;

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

fn proc_range_raw(ctrl: &IAMVideoProcAmp, property: i32) -> Option<(i32, i32, i32, i32)> {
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
    .ok()
    .map(|()| (min, max, step, flags))
}
