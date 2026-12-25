use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use monitorcomfort_core::ambient::{CameraDevice, CameraLimits, ControlRange, FrameSize};
use tracing::warn;
use v4l::Format;
use v4l::buffer::Type as BufferType;
use v4l::capability::Flags as CapFlags;
use v4l::context;
use v4l::control::{Control, Description as ControlDesc, Flags as CtrlFlags, Value};
use v4l::device::Device;
use v4l::format::FourCC;
use v4l::io::mmap::Stream as MmapStream;
use v4l::io::traits::CaptureStream;
use v4l::video::Capture;

use crate::platform::camera_common::{
    CameraError, CameraStreamOps, finish_camera_action, mean_bgr24_linear_luma,
    mean_rgb24_linear_luma, mean_yuyv_linear_luma, measure_stream, missing_camera_result,
    open_first_usable_session, probe_stream, sweep_stream,
};
use crate::platform::linux_protocol::{
    exposure_100us_to_log2, exposure_log2_to_100us, v4l2_exposure_range_to_log2,
};
use crate::platform::{CameraMeterBackend, CameraProbe, CameraSample, CameraSweeps, MeterResult};

// Standard Linux UAPI V4L2 control IDs (`linux/v4l2-controls.h`).
const V4L2_CID_AUTO_WHITE_BALANCE: u32 = 0x0098_090C;
const V4L2_CID_GAIN: u32 = 0x0098_0913;
const V4L2_CID_WHITE_BALANCE_TEMPERATURE: u32 = 0x0098_091A;
const V4L2_CID_EXPOSURE_AUTO: u32 = 0x009A_0901;
const V4L2_CID_EXPOSURE_ABSOLUTE: u32 = 0x009A_0902;

const V4L2_EXPOSURE_AUTO: i64 = 0;
const V4L2_EXPOSURE_MANUAL: i64 = 1;
const V4L2_EXPOSURE_APERTURE_PRIORITY: i64 = 3;

const FRAME_POLL_TIMEOUT: Duration = Duration::from_millis(250);
const MAXIMUM_EMPTY_READS: usize = 60;
const LINUX_ACCESS_DENIED_MESSAGE: &str =
    "Camera permission denied. Ensure your user is in the video group.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PixelEncoding {
    Yuyv,
    Rgb24,
    Bgr24,
}

fn io_camera_error(action: &str, err: &io::Error) -> CameraError {
    match err.kind() {
        io::ErrorKind::PermissionDenied => CameraError::AccessDenied(format!("{action}: {err}")),
        _ => CameraError::BusyOrFailed(format!("{action}: {err}")),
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
        F: FnOnce(&mut ActiveV4l2Stream<'_>) -> Result<T, CameraError>,
    {
        let _lock = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let session = match V4l2Session::open(camera_id) {
            Ok(Some(session)) => session,
            Ok(None) => return missing_camera_result(camera_id),
            Err(err) => {
                warn!(action, error = %err, "Could not open V4L2 camera");
                return MeterResult::err(err.user_message(LINUX_ACCESS_DENIED_MESSAGE));
            }
        };

        let device = session.info.clone();
        let outcome = session
            .start_stream()
            .and_then(|mut active| work(&mut active));
        finish_camera_action(device, action, LINUX_ACCESS_DENIED_MESSAGE, outcome)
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
        self.run_with_session(camera_id, "measure", |stream| {
            measure_stream(stream, cancel)
        })
    }

    fn sweep(&self, camera_id: Option<&str>, cancel: &AtomicBool) -> MeterResult<CameraSweeps> {
        self.run_with_session(camera_id, "measure response of", |stream| {
            sweep_stream(stream, cancel)
        })
    }

    fn probe(
        &self,
        camera_id: Option<&str>,
        frames_per_step: usize,
        cancel: &AtomicBool,
    ) -> MeterResult<CameraProbe> {
        self.run_with_session(camera_id, "probe", |stream| {
            probe_stream(stream, frames_per_step, cancel)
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

struct ActiveV4l2Stream<'a> {
    session: &'a V4l2Session,
    stream: MmapStream<'a>,
}

impl V4l2Session {
    fn open(chosen_id: Option<&str>) -> Result<Option<Self>, CameraError> {
        let all_devices = enumerate_capture_devices();
        open_first_usable_session(&all_devices, chosen_id, |candidate| {
            Self::open_device(candidate.clone())
        })
    }

    fn open_device(info: CameraDevice) -> Result<Self, CameraError> {
        let device =
            Device::with_path(&info.id).map_err(|err| io_camera_error("open camera", &err))?;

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

    fn start_stream(&self) -> Result<ActiveV4l2Stream<'_>, CameraError> {
        let mut stream = MmapStream::with_buffers(&self.device, BufferType::VideoCapture, 4)
            .map_err(|err| io_camera_error("start camera stream", &err))?;
        stream.set_timeout(FRAME_POLL_TIMEOUT);
        Ok(ActiveV4l2Stream {
            session: self,
            stream,
        })
    }

    fn exposure_log2_now(&self) -> Result<i32, CameraError> {
        let ctrl = self
            .device
            .control(V4L2_CID_EXPOSURE_ABSOLUTE)
            .map_err(|err| io_camera_error("read camera exposure", &err))?;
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
            .map_err(|err| io_camera_error("read camera gain", &err))?;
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
}

impl CameraStreamOps for ActiveV4l2Stream<'_> {
    fn limits(&self) -> CameraLimits {
        self.session.limits
    }

    fn enable_auto(&mut self) {
        let _ = self.session.device.set_control(Control {
            id: V4L2_CID_EXPOSURE_AUTO,
            value: Value::Integer(self.session.auto_exposure_value),
        });
        if let Some(ref auto_wb) = self.session.saved_auto_wb {
            let enable = match auto_wb.value {
                Value::Boolean(_) => Value::Boolean(true),
                _ => Value::Integer(1),
            };
            let _ = self.session.device.set_control(Control {
                id: V4L2_CID_AUTO_WHITE_BALANCE,
                value: enable,
            });
        }
    }

    fn read_controls(&self) -> Result<(i32, i32, Option<i32>), CameraError> {
        let exp_log2 = self.session.exposure_log2_now()?;
        let gain = self.session.gain_now()?;
        let wb = self.session.white_balance_now();
        Ok((exp_log2, gain, wb))
    }

    fn lock_exposure_gain(&mut self, exposure_log2: i32, gain: i32) -> Result<(), CameraError> {
        self.session
            .device
            .set_control(Control {
                id: V4L2_CID_EXPOSURE_AUTO,
                value: Value::Integer(V4L2_EXPOSURE_MANUAL),
            })
            .map_err(|err| io_camera_error("set manual exposure mode", &err))?;

        let units = exposure_log2_to_100us(
            exposure_log2,
            self.session.exposure_min_100us,
            self.session.exposure_max_100us,
            self.session.exposure_step_100us,
        );
        self.session
            .device
            .set_control(Control {
                id: V4L2_CID_EXPOSURE_ABSOLUTE,
                value: Value::Integer(units),
            })
            .map_err(|err| io_camera_error("lock exposure", &err))?;

        if self.session.saved_gain.is_some() {
            self.session
                .device
                .set_control(Control {
                    id: V4L2_CID_GAIN,
                    value: Value::Integer(i64::from(gain)),
                })
                .map_err(|err| io_camera_error("lock gain", &err))?;
        }
        Ok(())
    }

    fn read_frame(&mut self, cancel: &AtomicBool) -> Result<f64, CameraError> {
        for _ in 0..MAXIMUM_EMPTY_READS {
            if cancel.load(Ordering::Relaxed) {
                return Err(CameraError::Cancelled);
            }
            match self.stream.next() {
                Ok((buf, meta)) => {
                    let used = usize::try_from(meta.bytesused)
                        .unwrap_or(buf.len())
                        .min(buf.len());
                    if used == 0 {
                        continue;
                    }
                    let slice = &buf[..used];
                    let luma = match self.session.encoding {
                        PixelEncoding::Yuyv => mean_yuyv_linear_luma(slice),
                        PixelEncoding::Rgb24 => mean_rgb24_linear_luma(slice),
                        PixelEncoding::Bgr24 => mean_bgr24_linear_luma(slice),
                    };
                    return Ok(luma);
                }
                Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
                Err(err) => return Err(io_camera_error("read camera frame", &err)),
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
    for &(fourcc, _) in &candidates {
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
        if let Ok(actual) = device.set_format(&requested)
            && let Some(&(_, encoding)) = candidates.iter().find(|&&(cc, _)| cc == actual.fourcc)
        {
            return Ok(encoding);
        }
    }

    Err(CameraError::NotSupported(
        "The camera does not support YUYV or RGB24 capture.".to_owned(),
    ))
}
