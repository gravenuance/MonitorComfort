use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use monitorcomfort_core::ambient::{
    CameraChoice, CameraDevice, CameraLimits, CameraSetting, ControlRange, FrameSize,
    LockedMetering,
};
use tracing::{debug, info, warn};
use v4l::Format;
use v4l::buffer::Type as BufferType;
use v4l::capability::Flags as CapFlags;
use v4l::context;
use v4l::control::{self, Control, Description as ControlDesc, Flags as CtrlFlags, Value};
use v4l::device::Device;
use v4l::format::FourCC;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;

use crate::platform::linux_protocol::{
    exposure_100us_to_log2, exposure_log2_to_100us, mean_bgr24_linear_luma, mean_rgb24_linear_luma,
    mean_yuyv_linear_luma, v4l2_exposure_range_to_log2,
};
use crate::platform::{
    CameraMeterBackend, CameraProbe, CameraProbeStep, CameraSample, CameraSweeps, MeterResult,
};

// Standard Linux UAPI V4L2 control IDs (`linux/v4l2-controls.h`).
const V4L2_CID_AUTO_WHITE_BALANCE: u32 = 0x0098_090C;
const V4L2_CID_GAIN: u32 = 0x0098_0913;
const V4L2_CID_WHITE_BALANCE_TEMPERATURE: u32 = 0x0098_091A;
const V4L2_CID_EXPOSURE_AUTO: u32 = 0x009A_0901;
const V4L2_CID_EXPOSURE_ABSOLUTE: u32 = 0x009A_0902;

const V4L2_EXPOSURE_AUTO: i64 = 0;
const V4L2_EXPOSURE_MANUAL: i64 = 1;
const V4L2_EXPOSURE_APERTURE_PRIORITY: i64 = 3;

const SETTLE_TIMEOUT: Duration = Duration::from_secs(8);
const SETTLED_FOR: Duration = Duration::from_secs(1);
const MINIMUM_SETTLE: Duration = Duration::from_secs(2);
const FRAME_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const FRAMES_AFTER_CHANGE: usize = 4;
const FRAMES_AVERAGED: usize = 8;
const MAXIMUM_EMPTY_READS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelEncoding {
    Yuyv,
    Rgb24,
    Bgr24,
}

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
    fn from_io(action: &str, err: &io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::PermissionDenied => Self::AccessDenied(format!("{action}: {err}")),
            _ => Self::BusyOrFailed(format!("{action}: {err}")),
        }
    }

    fn user_message(&self) -> String {
        match self {
            Self::NotSupported(_) => "This camera can't be used as a light meter.".to_owned(),
            Self::AccessDenied(_) => {
                "Camera permission denied. Ensure your user is in the video group.".to_owned()
            }
            Self::BusyOrFailed(_) => "Camera busy or unavailable.".to_owned(),
            Self::Cancelled => "Camera reading cancelled.".to_owned(),
        }
    }
}

/// Serialized Linux V4L2 webcam light meter.
pub struct LinuxCameraMeter {
    gate: Mutex<()>,
}

impl LinuxCameraMeter {
    pub fn new() -> Self {
        Self {
            gate: Mutex::new(()),
        }
    }

    fn run_with_session<T, F>(
        &self,
        camera_id: Option<&str>,
        action: &str,
        work: F,
    ) -> MeterResult<T>
    where
        F: FnOnce(&mut V4l2Session) -> Result<T, CameraError>,
    {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut session = match V4l2Session::open(camera_id) {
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
                warn!(action, error = %err, "Could not open V4L2 camera");
                return MeterResult::err(err.user_message());
            }
        };

        let device = session.info.clone();
        match work(&mut session) {
            Ok(value) => {
                debug!(camera = %device.name, action, "V4L2 camera action complete");
                MeterResult::ok(value, Some(device))
            }
            Err(err) => {
                warn!(camera = %device.name, action, error = %err, "V4L2 camera action failed");
                MeterResult::err(err.user_message())
            }
        }
    }
}

impl Default for LinuxCameraMeter {
    fn default() -> Self {
        Self::new()
    }
}

impl CameraMeterBackend for LinuxCameraMeter {
    fn list_cameras(&self) -> Vec<CameraDevice> {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        enumerate_capture_devices()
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

struct V4l2Session {
    device: Device,
    info: CameraDevice,
    limits: CameraLimits,
    encoding: PixelEncoding,
    exposure_min_100us: i64,
    exposure_max_100us: i64,
    exposure_step_100us: i64,
    auto_exposure_value: i64,
    saved_exposure_auto: Control,
    saved_exposure_abs: Control,
    saved_gain: Option<Control>,
    saved_auto_wb: Option<Control>,
    saved_wb_temp: Option<Control>,
}

impl V4l2Session {
    fn open(chosen_id: Option<&str>) -> Result<Option<Self>, CameraError> {
        let all_devices = enumerate_capture_devices();
        let candidates = CameraChoice::candidates(&all_devices, chosen_id);

        let mut last_error: Option<CameraError> = None;
        for candidate in candidates {
            match Self::open_device(candidate.clone()) {
                Ok(session) => return Ok(Some(session)),
                Err(CameraError::NotSupported(reason)) => {
                    info!(
                        camera_name = %candidate.name,
                        camera_id = %candidate.id,
                        reason = %reason,
                        "Skipping V4L2 camera without manual exposure"
                    );
                    last_error = Some(CameraError::NotSupported(reason));
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(err) = last_error {
            return Err(err);
        }
        Ok(None)
    }

    fn open_device(info: CameraDevice) -> Result<Self, CameraError> {
        let device =
            Device::with_path(&info.id).map_err(|err| CameraError::from_io("open camera", &err))?;

        let controls = device.query_controls().map_err(|_| {
            CameraError::NotSupported("The camera reports no V4L2 controls.".to_owned())
        })?;

        // Check manual exposure support BEFORE negotiating formats or opening mmap buffers.
        let exp_auto_desc =
            find_writable_control(&controls, V4L2_CID_EXPOSURE_AUTO).ok_or_else(|| {
                CameraError::NotSupported("The camera has no exposure mode control.".to_owned())
            })?;
        if !menu_allows_value(exp_auto_desc, V4L2_EXPOSURE_MANUAL) {
            return Err(CameraError::NotSupported(
                "The camera has no manual exposure mode.".to_owned(),
            ));
        }

        let exp_abs_desc = find_writable_control(&controls, V4L2_CID_EXPOSURE_ABSOLUTE)
            .ok_or_else(|| {
                CameraError::NotSupported("The camera has no manual exposure control.".to_owned())
            })?;
        let exposure_range =
            v4l2_exposure_range_to_log2(exp_abs_desc.minimum, exp_abs_desc.maximum).ok_or_else(
                || CameraError::NotSupported("Invalid V4L2 exposure range.".to_owned()),
            )?;

        let saved_exposure_auto = device.control(V4L2_CID_EXPOSURE_AUTO).map_err(|_| {
            CameraError::NotSupported("Could not read exposure mode control.".to_owned())
        })?;
        let saved_exposure_abs = device.control(V4L2_CID_EXPOSURE_ABSOLUTE).map_err(|_| {
            CameraError::NotSupported("Could not read manual exposure control.".to_owned())
        })?;

        let auto_exposure_value =
            if menu_allows_value(exp_auto_desc, V4L2_EXPOSURE_APERTURE_PRIORITY) {
                V4L2_EXPOSURE_APERTURE_PRIORITY
            } else if menu_allows_value(exp_auto_desc, V4L2_EXPOSURE_AUTO) {
                V4L2_EXPOSURE_AUTO
            } else {
                match saved_exposure_auto.value {
                    Value::Integer(v) => v,
                    _ => V4L2_EXPOSURE_APERTURE_PRIORITY,
                }
            };

        let gain_desc = find_writable_control(&controls, V4L2_CID_GAIN);
        let (gain_range, saved_gain) = match gain_desc {
            Some(desc) => {
                let range = ControlRange::new(
                    desc.minimum as i32,
                    desc.maximum as i32,
                    (desc.step.max(1)) as i32,
                )
                .ok();
                let saved = device.control(V4L2_CID_GAIN).ok();
                (saved.as_ref().and(range), saved)
            }
            None => (None, None),
        };

        let saved_auto_wb = device.control(V4L2_CID_AUTO_WHITE_BALANCE).ok();
        let saved_wb_temp = device.control(V4L2_CID_WHITE_BALANCE_TEMPERATURE).ok();

        let encoding = configure_capture_format(&device)?;
        let limits = CameraLimits::new(exposure_range, gain_range);

        Ok(Self {
            device,
            info,
            limits,
            encoding,
            exposure_min_100us: exp_abs_desc.minimum,
            exposure_max_100us: exp_abs_desc.maximum,
            exposure_step_100us: exp_abs_desc.step.max(1) as i64,
            auto_exposure_value,
            saved_exposure_auto,
            saved_exposure_abs,
            saved_gain,
            saved_auto_wb,
            saved_wb_temp,
        })
    }

    fn start_stream(&self) -> Result<MmapStream<'_>, CameraError> {
        let mut stream = MmapStream::with_buffers(&self.device, BufferType::VideoCapture, 4)
            .map_err(|err| CameraError::from_io("start camera stream", &err))?;
        stream.set_timeout(FRAME_POLL_TIMEOUT);
        Ok(stream)
    }

    fn measure(&mut self, cancel: &AtomicBool) -> Result<CameraSample, CameraError> {
        let mut stream = self.start_stream()?;
        let (exposure, gain, white_balance) = self.settle(&mut stream, cancel)?;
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
                match self.mean_linear_y(&mut stream, FRAMES_AVERAGED, cancel) {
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

    fn sweep(&mut self, cancel: &AtomicBool) -> Result<CameraSweeps, CameraError> {
        let mut stream = self.start_stream()?;
        let (settled_exposure, _, _) = self.settle(&mut stream, cancel)?;
        let exp_range = self.limits.exposure;

        let mid_gain = self.limits.metering_gain();
        let mut exposures = Vec::new();
        let longest = exp_range.max().min(settled_exposure + 2 * exp_range.step());
        let mut exposure = exp_range.snap(settled_exposure - 5 * exp_range.step());
        while exposure <= longest {
            self.lock_exposure_gain(exposure, mid_gain)?;
            let y = self.mean_linear_y(&mut stream, FRAMES_AVERAGED / 2, cancel)?;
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
            let y = self.mean_linear_y(&mut stream, FRAMES_AVERAGED / 2, cancel)?;
            gains.push((gain, y));
        }

        Ok(CameraSweeps {
            exposure: exposures,
            gain: gains,
        })
    }

    fn probe(
        &mut self,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> Result<CameraProbe, CameraError> {
        let mut stream = self.start_stream()?;
        let (exposure, gain, _) = self.settle(&mut stream, cancel)?;
        let settled_y = self.read_frames(&mut stream, (frames_per_step / 2).max(1), cancel)?;

        self.lock_exposure_gain(exposure, gain)?;
        let mut steps = vec![CameraProbeStep {
            exposure_log2: exposure,
            gain,
            frames_y: self.read_frames(&mut stream, frames_per_step, cancel)?,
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
                frames_y: self.read_frames(&mut stream, frames_per_step, cancel)?,
            });
        }

        Ok(CameraProbe {
            settled_exposure_log2: exposure,
            settled_gain: gain,
            settled_frames_y: settled_y,
            steps,
        })
    }

    fn settle(
        &self,
        stream: &mut MmapStream<'_>,
        cancel: &AtomicBool,
    ) -> Result<(i32, i32, Option<i32>), CameraError> {
        let _ = self.device.set_control(Control {
            id: V4L2_CID_EXPOSURE_AUTO,
            value: Value::Integer(self.auto_exposure_value),
        });
        if let Some(ref auto_wb) = self.saved_auto_wb {
            let enable = match auto_wb.value {
                Value::Boolean(_) => Value::Boolean(true),
                _ => Value::Integer(1),
            };
            let _ = self.device.set_control(Control {
                id: V4L2_CID_AUTO_WHITE_BALANCE,
                value: enable,
            });
        }

        let start = Instant::now();
        let mut last: Option<(i32, i32, Option<i32>)> = None;
        let mut stable_since = Duration::ZERO;

        while start.elapsed() < SETTLE_TIMEOUT {
            self.read_frame(stream, cancel)?;
            let exp_log2 = self.exposure_log2_now()?;
            let gain = self.gain_now()?;
            let wb = self.white_balance_now();
            let current = (exp_log2, gain, wb);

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

    fn exposure_log2_now(&self) -> Result<i32, CameraError> {
        let ctrl = self
            .device
            .control(V4L2_CID_EXPOSURE_ABSOLUTE)
            .map_err(|err| CameraError::from_io("read camera exposure", &err))?;
        let Value::Integer(units) = ctrl.value else {
            return Err(CameraError::BusyOrFailed(
                "unexpected exposure control value type".to_owned(),
            ));
        };
        exposure_100us_to_log2(units).ok_or_else(|| {
            CameraError::BusyOrFailed(format!("non-positive camera exposure: {units}"))
        })
    }

    fn gain_now(&self) -> Result<i32, CameraError> {
        if self.saved_gain.is_none() {
            return Ok(0);
        }
        let ctrl = self
            .device
            .control(V4L2_CID_GAIN)
            .map_err(|err| CameraError::from_io("read camera gain", &err))?;
        match ctrl.value {
            Value::Integer(v) => Ok(v as i32),
            _ => Ok(0),
        }
    }

    fn white_balance_now(&self) -> Option<i32> {
        self.saved_wb_temp.as_ref()?;
        match self
            .device
            .control(V4L2_CID_WHITE_BALANCE_TEMPERATURE)
            .ok()?
            .value
        {
            Value::Integer(v) => Some(v as i32),
            _ => None,
        }
    }

    fn lock_exposure_gain(&self, exposure_log2: i32, gain: i32) -> Result<(), CameraError> {
        self.device
            .set_control(Control {
                id: V4L2_CID_EXPOSURE_AUTO,
                value: Value::Integer(V4L2_EXPOSURE_MANUAL),
            })
            .map_err(|err| CameraError::from_io("set manual exposure mode", &err))?;

        let units = exposure_log2_to_100us(
            exposure_log2,
            self.exposure_min_100us,
            self.exposure_max_100us,
            self.exposure_step_100us,
        );
        self.device
            .set_control(Control {
                id: V4L2_CID_EXPOSURE_ABSOLUTE,
                value: Value::Integer(units),
            })
            .map_err(|err| CameraError::from_io("lock exposure", &err))?;

        if self.saved_gain.is_some() {
            self.device
                .set_control(Control {
                    id: V4L2_CID_GAIN,
                    value: Value::Integer(i64::from(gain)),
                })
                .map_err(|err| CameraError::from_io("lock gain", &err))?;
        }
        Ok(())
    }

    fn mean_linear_y(
        &self,
        stream: &mut MmapStream<'_>,
        frames: usize,
        cancel: &AtomicBool,
    ) -> Result<f64, CameraError> {
        for _ in 0..FRAMES_AFTER_CHANGE {
            self.read_frame(stream, cancel)?;
        }
        let mut total = 0.0;
        for _ in 0..frames {
            total += self.read_frame(stream, cancel)?;
        }
        Ok(total / frames.max(1) as f64)
    }

    fn read_frames(
        &self,
        stream: &mut MmapStream<'_>,
        count: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<f64>, CameraError> {
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            out.push(self.read_frame(stream, cancel)?);
        }
        Ok(out)
    }

    fn read_frame(
        &self,
        stream: &mut MmapStream<'_>,
        cancel: &AtomicBool,
    ) -> Result<f64, CameraError> {
        for _ in 0..MAXIMUM_EMPTY_READS {
            if cancel.load(Ordering::Relaxed) {
                return Err(CameraError::Cancelled);
            }
            match stream.next() {
                Ok((buf, meta)) => {
                    let used = usize::try_from(meta.bytesused)
                        .unwrap_or(buf.len())
                        .min(buf.len());
                    if used == 0 {
                        continue;
                    }
                    let slice = &buf[..used];
                    let luma = match self.encoding {
                        PixelEncoding::Yuyv => mean_yuyv_linear_luma(slice),
                        PixelEncoding::Rgb24 => mean_rgb24_linear_luma(slice),
                        PixelEncoding::Bgr24 => mean_bgr24_linear_luma(slice),
                    };
                    return Ok(luma);
                }
                Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
                Err(err) => return Err(CameraError::from_io("read camera frame", &err)),
            }
        }
        Err(CameraError::NotSupported(
            "The camera delivered no frames.".to_owned(),
        ))
    }
}

impl Drop for V4l2Session {
    fn drop(&mut self) {
        // Restore every V4L2 control we touched so video-call apps see the camera unchanged.
        let _ = self.device.set_control(Control {
            id: self.saved_exposure_auto.id,
            value: clone_control_value(&self.saved_exposure_auto.value),
        });
        if matches!(
            self.saved_exposure_auto.value,
            Value::Integer(V4L2_EXPOSURE_MANUAL)
        ) {
            let _ = self.device.set_control(Control {
                id: self.saved_exposure_abs.id,
                value: clone_control_value(&self.saved_exposure_abs.value),
            });
        }
        if let Some(ref gain) = self.saved_gain {
            let _ = self.device.set_control(Control {
                id: gain.id,
                value: clone_control_value(&gain.value),
            });
        }
        if let Some(ref auto_wb) = self.saved_auto_wb {
            let _ = self.device.set_control(Control {
                id: auto_wb.id,
                value: clone_control_value(&auto_wb.value),
            });
        }
        if let Some(ref wb_temp) = self.saved_wb_temp {
            let _ = self.device.set_control(Control {
                id: wb_temp.id,
                value: clone_control_value(&wb_temp.value),
            });
        }
    }
}

fn clone_control_value(value: &Value) -> Value {
    match value {
        Value::None => Value::None,
        Value::Integer(v) => Value::Integer(*v),
        Value::Boolean(v) => Value::Boolean(*v),
        Value::String(s) => Value::String(s.clone()),
        Value::CompoundU8(v) => Value::CompoundU8(v.clone()),
        Value::CompoundU16(v) => Value::CompoundU16(v.clone()),
        Value::CompoundU32(v) => Value::CompoundU32(v.clone()),
        Value::CompoundPtr(v) => Value::CompoundPtr(v.clone()),
    }
}

fn enumerate_capture_devices() -> Vec<CameraDevice> {
    let mut nodes = context::enum_devices();
    nodes.sort_by_key(context::Node::index);

    let mut devices = Vec::new();
    for node in nodes {
        let path = node.path().to_string_lossy().into_owned();
        let Ok(dev) = Device::with_path(&path) else {
            continue;
        };
        let Ok(caps) = dev.query_caps() else {
            continue;
        };
        if !caps
            .capabilities
            .contains(CapFlags::VIDEO_CAPTURE | CapFlags::STREAMING)
        {
            continue;
        }
        let name = node
            .name()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| caps.card.clone());
        devices.push(CameraDevice::new(path, name));
    }
    devices
}

fn find_writable_control(controls: &[ControlDesc], id: u32) -> Option<&ControlDesc> {
    controls.iter().find(|ctrl| {
        ctrl.id == id
            && !ctrl.flags.contains(CtrlFlags::DISABLED)
            && !ctrl.flags.contains(CtrlFlags::READ_ONLY)
    })
}

fn menu_allows_value(desc: &ControlDesc, value: i64) -> bool {
    if let Some(ref items) = desc.items {
        return items.iter().any(|(idx, _)| i64::from(*idx) == value);
    }
    (desc.minimum..=desc.maximum).contains(&value)
}

fn configure_capture_format(device: &Device) -> Result<PixelEncoding, CameraError> {
    let candidates = [
        (FourCC::new(b"YUYV"), PixelEncoding::Yuyv),
        (FourCC::new(b"RGB3"), PixelEncoding::Rgb24),
        (FourCC::new(b"BGR3"), PixelEncoding::Bgr24),
    ];

    let formats = device.enum_formats().unwrap_or_default();
    for (fourcc, encoding) in candidates {
        if !formats.is_empty() && !formats.iter().any(|f| f.fourcc == fourcc) {
            continue;
        }
        let sizes: Vec<FrameSize> = device
            .enum_framesizes(fourcc)
            .unwrap_or_default()
            .into_iter()
            .flat_map(|fs| fs.size.to_discrete())
            .map(|d| FrameSize::new(d.width as i32, d.height as i32))
            .collect();
        let (width, height) = FrameSize::pick(&sizes).map_or((640, 480), |s| {
            (
                u32::try_from(s.width).unwrap_or(640),
                u32::try_from(s.height).unwrap_or(480),
            )
        });
        let requested = Format::new(width, height, fourcc);
        if let Ok(actual) = device.set_format(&requested) {
            if actual.fourcc == fourcc {
                return Ok(encoding);
            }
            if actual.fourcc == FourCC::new(b"YUYV") {
                return Ok(PixelEncoding::Yuyv);
            }
            if actual.fourcc == FourCC::new(b"RGB3") {
                return Ok(PixelEncoding::Rgb24);
            }
            if actual.fourcc == FourCC::new(b"BGR3") {
                return Ok(PixelEncoding::Bgr24);
            }
        }
    }

    Err(CameraError::NotSupported(
        "The camera does not support YUYV or RGB24 capture.".to_owned(),
    ))
}
