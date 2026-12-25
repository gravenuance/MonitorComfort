use chrono::{DateTime, Duration, NaiveDate, TimeZone, Timelike, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use thiserror::Error;

/// Error returned when constructing a [`GeoLocation`] with out-of-range coordinates.
#[derive(Debug, Clone, PartialEq, Error)]
#[error("invalid coordinates: latitude {latitude}, longitude {longitude}")]
pub struct InvalidGeoLocation {
    pub latitude: f64,
    pub longitude: f64,
}

/// A point on Earth in decimal degrees; north and east are positive.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct GeoLocation {
    latitude: f64,
    longitude: f64,
}

impl GeoLocation {
    pub fn new(latitude: f64, longitude: f64) -> Result<Self, InvalidGeoLocation> {
        if !Self::is_valid(latitude, longitude) {
            return Err(InvalidGeoLocation {
                latitude,
                longitude,
            });
        }
        Ok(Self {
            latitude,
            longitude,
        })
    }

    pub const fn latitude(self) -> f64 {
        self.latitude
    }

    pub const fn longitude(self) -> f64 {
        self.longitude
    }

    pub fn is_valid(latitude: f64, longitude: f64) -> bool {
        latitude.is_finite()
            && longitude.is_finite()
            && (-90.0..=90.0).contains(&latitude)
            && (-180.0..=180.0).contains(&longitude)
    }
}

impl<'de> Deserialize<'de> for GeoLocation {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawGeoLocation {
            latitude: f64,
            longitude: f64,
        }

        let raw = RawGeoLocation::deserialize(deserializer)?;
        Self::new(raw.latitude, raw.longitude).map_err(serde::de::Error::custom)
    }
}

/// Whether the sun rises and sets on a given day at a location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayKind {
    Normal,
    PolarDay,
    PolarNight,
}

/// Sunrise and sunset in UTC; both are `None` on a polar day or night.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SunEvents {
    pub kind: DayKind,
    pub sunrise: Option<DateTime<Utc>>,
    pub sunset: Option<DateTime<Utc>>,
}

/// Solar position from the NOAA spreadsheet equations (accurate to about a minute for
/// sunrise and sunset between latitudes ±72°).
pub struct SolarCalculator;

impl SolarCalculator {
    // Apparent sunrise: the sun's upper limb on the horizon, including mean refraction.
    const SUNRISE_ZENITH_DEGREES: f64 = 90.833;

    // 2000-01-01T12:00:00Z in Unix seconds.
    const J2000_UNIX_SECONDS: f64 = 946_728_000.0;

    /// Geometric elevation of the sun's centre above the horizon, in degrees.
    pub fn elevation<Tz: TimeZone>(instant: &DateTime<Tz>, location: GeoLocation) -> f64 {
        let utc = instant.with_timezone(&Utc);
        let (declination, equation_of_time) = Self::sun_parameters(utc);
        let minutes_of_day = f64::from(utc.num_seconds_from_midnight()) / 60.0
            + f64::from(utc.nanosecond()) / 60_000_000_000.0;
        let true_solar_minutes = minutes_of_day + equation_of_time + (4.0 * location.longitude());
        let hour_angle = (true_solar_minutes / 4.0) - 180.0;

        let lat = location.latitude().to_radians();
        let cos_zenith = (lat.sin() * declination.sin())
            + (lat.cos() * declination.cos() * hour_angle.to_radians().cos());
        90.0 - cos_zenith.clamp(-1.0, 1.0).acos().to_degrees()
    }

    /// Sunrise and sunset for the solar day nearest `date` at the location's longitude.
    pub fn events(date: NaiveDate, location: GeoLocation) -> SunEvents {
        let Some(naive_midnight) = date.and_hms_opt(0, 0, 0) else {
            return SunEvents {
                kind: DayKind::Normal,
                sunrise: None,
                sunset: None,
            };
        };
        let midnight_utc = DateTime::<Utc>::from_naive_utc_and_offset(naive_midnight, Utc);
        let approximate_noon =
            Self::add_minutes(midnight_utc, 720.0 - (4.0 * location.longitude()));

        let sunrise = Self::event_minutes(midnight_utc, approximate_noon, location, true);
        let sunset = Self::event_minutes(midnight_utc, approximate_noon, location, false);

        if let (Some(rise), Some(set)) = (sunrise, sunset) {
            return SunEvents {
                kind: DayKind::Normal,
                sunrise: Some(Self::add_minutes(midnight_utc, rise)),
                sunset: Some(Self::add_minutes(midnight_utc, set)),
            };
        }

        let (declination, _) = Self::sun_parameters(approximate_noon);
        let kind = if Self::hour_angle_cosine(location.latitude(), declination) > 1.0 {
            DayKind::PolarNight
        } else {
            DayKind::PolarDay
        };
        SunEvents {
            kind,
            sunrise: None,
            sunset: None,
        }
    }

    // Two refinement passes evaluate the sun's position at the event itself rather than at noon.
    fn event_minutes(
        midnight_utc: DateTime<Utc>,
        estimate: DateTime<Utc>,
        location: GeoLocation,
        rising: bool,
    ) -> Option<f64> {
        let mut instant = estimate;
        let mut minutes = 0.0;
        for _ in 0..3 {
            let (declination, equation_of_time) = Self::sun_parameters(instant);
            let cos_hour_angle = Self::hour_angle_cosine(location.latitude(), declination);
            if !(-1.0..=1.0).contains(&cos_hour_angle) {
                return None;
            }

            let hour_angle = cos_hour_angle.acos().to_degrees();
            let solar_noon = 720.0 - (4.0 * location.longitude()) - equation_of_time;
            minutes = if rising {
                solar_noon - (4.0 * hour_angle)
            } else {
                solar_noon + (4.0 * hour_angle)
            };
            instant = Self::add_minutes(midnight_utc, minutes);
        }

        Some(minutes)
    }

    fn hour_angle_cosine(latitude_degrees: f64, declination: f64) -> f64 {
        let lat = latitude_degrees.to_radians();
        (Self::SUNRISE_ZENITH_DEGREES.to_radians().cos() / (lat.cos() * declination.cos()))
            - (lat.tan() * declination.tan())
    }

    // Returns the declination (radians) and the equation of time (minutes).
    fn sun_parameters(utc: DateTime<Utc>) -> (f64, f64) {
        let unix_seconds =
            utc.timestamp() as f64 + f64::from(utc.timestamp_subsec_nanos()) / 1_000_000_000.0;
        let days_since_j2000 = (unix_seconds - Self::J2000_UNIX_SECONDS) / 86_400.0;
        let t = days_since_j2000 / 36_525.0;

        let mean_longitude = Self::normalize(280.46646 + (t * (36_000.769_83 + (t * 0.000_303_2))));
        let mean_anomaly = 357.52911 + (t * (35_999.050_29 - (0.000_153_7 * t)));
        let eccentricity = 0.016_708_634 - (t * (0.000_042_037 + (0.000_000_126_7 * t)));

        let m = mean_anomaly.to_radians();
        let centre = (m.sin() * (1.914_602 - (t * (0.004_817 + (0.000_014 * t)))))
            + ((2.0 * m).sin() * (0.019_993 - (0.000_101 * t)))
            + ((3.0 * m).sin() * 0.000_289);
        let omega = (125.04 - (1934.136 * t)).to_radians();
        let apparent_longitude =
            (mean_longitude + centre - 0.00569 - (0.00478 * omega.sin())).to_radians();

        let mean_obliquity = 23.0
            + ((26.0 + ((21.448 - (t * (46.815 + (t * (0.00059 - (t * 0.001_813)))))) / 60.0))
                / 60.0);
        let obliquity = (mean_obliquity + (0.00256 * omega.cos())).to_radians();

        let declination = (obliquity.sin() * apparent_longitude.sin()).asin();

        let y = (obliquity / 2.0).tan().powi(2);
        let l0 = mean_longitude.to_radians();
        let equation_of_time = 4.0
            * ((y * (2.0 * l0).sin()) - (2.0 * eccentricity * m.sin())
                + (4.0 * eccentricity * y * m.sin() * (2.0 * l0).cos())
                - (0.5 * y * y * (4.0 * l0).sin())
                - (1.25 * eccentricity * eccentricity * (2.0 * m).sin()))
            .to_degrees();

        (declination, equation_of_time)
    }

    fn normalize(degrees: f64) -> f64 {
        let result = degrees % 360.0;
        if result < 0.0 { result + 360.0 } else { result }
    }

    fn add_minutes(base: DateTime<Utc>, minutes: f64) -> DateTime<Utc> {
        let millis = (minutes * 60_000.0).round() as i64;
        base + Duration::milliseconds(millis)
    }
}

/// Platform-independent classification of location lookup failures.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LocationLookupError {
    #[error("timed out")]
    TimedOut,
    #[error("denied")]
    Denied,
    #[error("service disabled")]
    ServiceDisabled,
    #[error("failed")]
    Failed,
    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LocationResult {
    pub location: Option<GeoLocation>,
    pub error: Option<String>,
}

/// Turns platform location lookup failures into a short user-facing message while keeping
/// caller cancellation distinct from an internal timeout.
pub struct LocationLookup;

impl LocationLookup {
    pub fn interpret(
        result: &Result<GeoLocation, LocationLookupError>,
        platform_name: &str,
    ) -> Result<LocationResult, LocationLookupError> {
        match result {
            Ok(location) => Ok(LocationResult {
                location: Some(*location),
                error: None,
            }),
            Err(LocationLookupError::Cancelled) => Err(LocationLookupError::Cancelled),
            Err(LocationLookupError::TimedOut) => Ok(LocationResult {
                location: None,
                error: Some(format!(
                    "{platform_name} couldn't find your location in time."
                )),
            }),
            Err(LocationLookupError::Denied) => Ok(LocationResult {
                location: None,
                error: Some(format!(
                    "Location is off in {platform_name} privacy settings."
                )),
            }),
            Err(LocationLookupError::ServiceDisabled) => Ok(LocationResult {
                location: None,
                error: Some(format!(
                    "The {platform_name} location service is turned off."
                )),
            }),
            Err(LocationLookupError::Failed) => Ok(LocationResult {
                location: None,
                error: Some(format!("{platform_name} couldn't find your location.")),
            }),
        }
    }
}
