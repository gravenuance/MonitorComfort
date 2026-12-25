use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use monitorcomfort_core::solar::{GeoLocation, LocationLookupError};
use windows::Devices::Geolocation::{GeolocationAccessStatus, Geolocator, PositionAccuracy};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::platform::LocationBackend;

const TIMEOUT: Duration = Duration::from_secs(15);

/// One-shot city-level position lookup through Windows Location Services (`WinRT Geolocator`).
pub struct WindowsLocationBackend;

impl WindowsLocationBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl Default for WindowsLocationBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LocationBackend for WindowsLocationBackend {
    fn platform_name(&self) -> &'static str {
        "Windows"
    }

    fn detect_location(&self) -> Result<GeoLocation, LocationLookupError> {
        let (tx, rx) = mpsc::channel();
        let spawn_result = thread::Builder::new()
            .name("windows-location".to_owned())
            .spawn(move || {
                let res = locate_blocking();
                let _ = tx.send(res);
            });
        if spawn_result.is_err() {
            return Err(LocationLookupError::Failed);
        }

        match rx.recv_timeout(TIMEOUT) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(LocationLookupError::TimedOut),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(LocationLookupError::Failed),
        }
    }
}

fn locate_blocking() -> Result<GeoLocation, LocationLookupError> {
    // SAFETY: Initializing MTA COM on this dedicated worker thread; balanced with `CoUninitialize`.
    let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let result = query_geolocator();
    if com_ok {
        // SAFETY: Matches successful `CoInitializeEx` on this same thread.
        unsafe { CoUninitialize() };
    }
    result
}

fn query_geolocator() -> Result<GeoLocation, LocationLookupError> {
    let access_op = Geolocator::RequestAccessAsync().map_err(classify_winrt_error)?;
    let access = access_op.join().map_err(classify_winrt_error)?;
    if access != GeolocationAccessStatus::Allowed {
        return Err(LocationLookupError::Denied);
    }

    let locator = Geolocator::new().map_err(classify_winrt_error)?;
    let _ = locator.SetDesiredAccuracy(PositionAccuracy::Default);
    let pos_op = locator
        .GetGeopositionAsync()
        .map_err(classify_winrt_error)?;
    let pos = pos_op.join().map_err(classify_winrt_error)?;
    let point = pos
        .Coordinate()
        .map_err(classify_winrt_error)?
        .Point()
        .map_err(classify_winrt_error)?
        .Position()
        .map_err(classify_winrt_error)?;

    let lat = (point.Latitude * 100.0).round() / 100.0;
    let lon = (point.Longitude * 100.0).round() / 100.0;
    GeoLocation::new(lat, lon).map_err(|_| LocationLookupError::Failed)
}

#[allow(clippy::needless_pass_by_value)] // Passed directly to `Result::map_err`.
fn classify_winrt_error(err: windows::core::Error) -> LocationLookupError {
    // E_ACCESSDENIED (0x80070005)
    const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
    if err.code().0 == E_ACCESSDENIED {
        LocationLookupError::Denied
    } else {
        LocationLookupError::Failed
    }
}
