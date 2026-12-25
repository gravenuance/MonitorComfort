use std::time::Duration;

use monitorcomfort_core::solar::{GeoLocation, LocationLookupError};
use tracing::warn;
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

use crate::platform::LocationBackend;
use crate::platform::linux::display_events::next_message;

const GEOCLUE_SERVICE: &str = "org.freedesktop.GeoClue2";
const GEOCLUE_MANAGER_PATH: &str = "/org/freedesktop/GeoClue2/Manager";
const GEOCLUE_MANAGER_IFACE: &str = "org.freedesktop.GeoClue2.Manager";
const GEOCLUE_CLIENT_IFACE: &str = "org.freedesktop.GeoClue2.Client";
const GEOCLUE_LOCATION_IFACE: &str = "org.freedesktop.GeoClue2.Location";
const DBUS_PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(15);

/// Linux geolocation backend backed by `org.freedesktop.GeoClue2` over the system D-Bus.
pub struct LinuxLocationBackend;

impl LinuxLocationBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LinuxLocationBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LocationBackend for LinuxLocationBackend {
    fn platform_name(&self) -> &'static str {
        "Linux"
    }

    fn detect_location(&self) -> Result<GeoLocation, LocationLookupError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| LocationLookupError::Failed)?;

        match rt.block_on(tokio::time::timeout(
            LOOKUP_TIMEOUT,
            fetch_geoclue_location(),
        )) {
            Ok(result) => result,
            Err(_) => {
                warn!("GeoClue2 location lookup timed out");
                Err(LocationLookupError::TimedOut)
            }
        }
    }
}

async fn fetch_geoclue_location() -> Result<GeoLocation, LocationLookupError> {
    let conn = Connection::system()
        .await
        .map_err(|err| map_dbus_error(&err))?;

    let client_reply = conn
        .call_method(
            Some(GEOCLUE_SERVICE),
            GEOCLUE_MANAGER_PATH,
            Some(GEOCLUE_MANAGER_IFACE),
            "GetClient",
            &(),
        )
        .await
        .map_err(|err| map_dbus_error(&err))?;

    let client_path: OwnedObjectPath = client_reply
        .body()
        .deserialize()
        .map_err(|_| LocationLookupError::Failed)?;

    // GeoClue2 requires a DesktopId matching a desktop file name before `Start()`.
    set_property(
        &conn,
        client_path.as_str(),
        GEOCLUE_CLIENT_IFACE,
        "DesktopId",
        Variant::from("monitorcomfort"),
    )
    .await?;
    set_property(
        &conn,
        client_path.as_str(),
        GEOCLUE_CLIENT_IFACE,
        "DistanceThreshold",
        Variant::from(1000_u32),
    )
    .await?;

    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(GEOCLUE_CLIENT_IFACE)
        .member("LocationUpdated")
        .path(client_path.as_str())
        .build()
        .map_err(|_| LocationLookupError::Failed)?;
    let mut updates = MessageStream::for_match_rule(rule, &conn, None)
        .await
        .map_err(|err| map_dbus_error(&err))?;

    conn.call_method(
        Some(GEOCLUE_SERVICE),
        client_path.as_str(),
        Some(GEOCLUE_CLIENT_IFACE),
        "Start",
        &(),
    )
    .await
    .map_err(|err| map_dbus_error(&err))?;

    let location_result = wait_for_location(&conn, client_path.as_str(), &mut updates).await;

    // Best-effort Stop so GeoClue2 releases location hardware immediately.
    let _ = conn
        .call_method(
            Some(GEOCLUE_SERVICE),
            client_path.as_str(),
            Some(GEOCLUE_CLIENT_IFACE),
            "Stop",
            &(),
        )
        .await;

    location_result
}

async fn wait_for_location(
    conn: &Connection,
    client_path: &str,
    updates: &mut MessageStream,
) -> Result<GeoLocation, LocationLookupError> {
    if let Ok(existing) =
        get_object_path_property(conn, client_path, GEOCLUE_CLIENT_IFACE, "Location").await
        && existing.as_str() != "/"
    {
        return read_coordinates(conn, existing.as_str()).await;
    }

    while let Some(item) = next_message(updates).await {
        let Ok(msg) = item else {
            continue;
        };
        if let Ok((_old, new_path)) = msg
            .body()
            .deserialize::<(OwnedObjectPath, OwnedObjectPath)>()
            && new_path.as_str() != "/"
        {
            return read_coordinates(conn, new_path.as_str()).await;
        }
    }

    Err(LocationLookupError::Failed)
}

async fn read_coordinates(
    conn: &Connection,
    location_path: &str,
) -> Result<GeoLocation, LocationLookupError> {
    let lat = get_f64_property(conn, location_path, GEOCLUE_LOCATION_IFACE, "Latitude").await?;
    let lon = get_f64_property(conn, location_path, GEOCLUE_LOCATION_IFACE, "Longitude").await?;
    let rounded_lat = (lat * 100.0).round() / 100.0;
    let rounded_lon = (lon * 100.0).round() / 100.0;
    GeoLocation::new(rounded_lat, rounded_lon).map_err(|_| LocationLookupError::Failed)
}

async fn set_property(
    conn: &Connection,
    path: &str,
    interface: &str,
    property: &str,
    value: Variant<'_>,
) -> Result<(), LocationLookupError> {
    conn.call_method(
        Some(GEOCLUE_SERVICE),
        path,
        Some(DBUS_PROPERTIES_IFACE),
        "Set",
        &(interface, property, value),
    )
    .await
    .map(|_| ())
    .map_err(|err| map_dbus_error(&err))
}

async fn get_object_path_property(
    conn: &Connection,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<OwnedObjectPath, LocationLookupError> {
    let reply = conn
        .call_method(
            Some(GEOCLUE_SERVICE),
            path,
            Some(DBUS_PROPERTIES_IFACE),
            "Get",
            &(interface, property),
        )
        .await
        .map_err(|err| map_dbus_error(&err))?;
    let variant: OwnedVariant = reply
        .body()
        .deserialize()
        .map_err(|_| LocationLookupError::Failed)?;
    OwnedObjectPath::try_from(variant).map_err(|_| LocationLookupError::Failed)
}

async fn get_f64_property(
    conn: &Connection,
    path: &str,
    interface: &str,
    property: &str,
) -> Result<f64, LocationLookupError> {
    let reply = conn
        .call_method(
            Some(GEOCLUE_SERVICE),
            path,
            Some(DBUS_PROPERTIES_IFACE),
            "Get",
            &(interface, property),
        )
        .await
        .map_err(|err| map_dbus_error(&err))?;
    let variant: OwnedVariant = reply
        .body()
        .deserialize()
        .map_err(|_| LocationLookupError::Failed)?;
    f64::try_from(variant).map_err(|_| LocationLookupError::Failed)
}

fn map_dbus_error(err: &zbus::Error) -> LocationLookupError {
    let text = err.to_string().to_ascii_lowercase();
    if text.contains("accessdenied")
        || text.contains("access denied")
        || text.contains("not authorized")
    {
        LocationLookupError::Denied
    } else if text.contains("serviceunknown") || text.contains("not provided by any .service") {
        LocationLookupError::ServiceDisabled
    } else {
        warn!(error = %err, "GeoClue2 D-Bus call failed");
        LocationLookupError::Failed
    }
}
