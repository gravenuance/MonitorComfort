//! Platform-independent protocol, math, and parsing helpers for Linux backends.
//!
//! Kept outside `#[cfg(target_os = "linux")]` so DDC/CI framing, V4L2 exposure/luma math,
//! XDG autostart generation, and desktop session detection are compiled and unit-tested
//! on every development platform.

use monitorcomfort_core::ambient::ControlRange;

pub use crate::platform::camera_common::{
    mean_bgr24_linear_luma, mean_rgb24_linear_luma, mean_yuyv_linear_luma,
};

/// 7-bit I2C slave address for VESA DDC/CI monitors.
pub const DDC_SLAVE_ADDR: u16 = 0x37;
/// 8-bit I2C write address (`DDC_SLAVE_ADDR << 1`).
pub const DDC_HOST_WRITE_ADDR: u8 = 0x6E;
/// Host source address byte in DDC/CI host-to-display frames.
pub const DDC_SOURCE_HOST: u8 = 0x51;
/// Virtual host address byte used in DDC/CI display-to-host reply checksums.
pub const DDC_REPLY_CHECKSUM_SEED: u8 = 0x50;
/// Flag set on the length byte of every DDC/CI packet.
pub const DDC_LENGTH_MASK: u8 = 0x80;

pub const DDC_OPCODE_VCP_GET: u8 = 0x01;
pub const DDC_OPCODE_VCP_REPLY: u8 = 0x02;
pub const DDC_OPCODE_VCP_SET: u8 = 0x03;
pub const DDC_OPCODE_CAPABILITIES_REPLY: u8 = 0xE3;
pub const DDC_OPCODE_CAPABILITIES_REQUEST: u8 = 0xF3;

/// User-facing guidance shown when `/dev/i2c-*` access is denied on Linux.
pub const LINUX_I2C_ACCESS_HINT: &str = "Monitor control needs i2c permission. Run: sudo usermod -aG i2c $USER, then log out and back in.";

/// User-facing notice shown when full-screen detection isn't available on GNOME Wayland.
pub const GNOME_WAYLAND_FULLSCREEN_NOTICE: &str = "Full-screen detection isn't available on GNOME Wayland. Use Pause in the tray menu when watching a full-screen video or game.";

/// User-facing notice shown on other Wayland compositors without full-screen window query support.
pub const OTHER_WAYLAND_FULLSCREEN_NOTICE: &str = "Full-screen detection isn't available on this Wayland desktop. Use Pause in the tray menu when watching a full-screen video or game.";

/// Decoded DDC/CI VCP feature reply (`0x02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpReply {
    pub code: u8,
    pub max_value: u16,
    pub current_value: u16,
}

/// Computes the DDC/CI XOR checksum over `seed` and `bytes`.
pub fn ddc_checksum(seed: u8, bytes: &[u8]) -> u8 {
    bytes.iter().fold(seed, |acc, &b| acc ^ b)
}

/// Builds a DDC/CI Get VCP Feature (`0x01`) packet to write to I2C slave `0x37`.
pub fn build_vcp_get_packet(vcp_code: u8) -> [u8; 5] {
    let body = [
        DDC_SOURCE_HOST,
        DDC_LENGTH_MASK | 2,
        DDC_OPCODE_VCP_GET,
        vcp_code,
    ];
    let checksum = ddc_checksum(DDC_HOST_WRITE_ADDR, &body);
    [body[0], body[1], body[2], body[3], checksum]
}

/// Builds a DDC/CI Set VCP Feature (`0x03`) packet to write to I2C slave `0x37`.
pub fn build_vcp_set_packet(vcp_code: u8, value: u16) -> [u8; 7] {
    let [hi, lo] = value.to_be_bytes();
    let body = [
        DDC_SOURCE_HOST,
        DDC_LENGTH_MASK | 4,
        DDC_OPCODE_VCP_SET,
        vcp_code,
        hi,
        lo,
    ];
    let checksum = ddc_checksum(DDC_HOST_WRITE_ADDR, &body);
    [
        body[0], body[1], body[2], body[3], body[4], body[5], checksum,
    ]
}

/// Builds a DDC/CI Capabilities Request (`0xF3`) packet for a byte `offset`.
pub fn build_capabilities_request_packet(offset: u16) -> [u8; 6] {
    let [hi, lo] = offset.to_be_bytes();
    let body = [
        DDC_SOURCE_HOST,
        DDC_LENGTH_MASK | 3,
        DDC_OPCODE_CAPABILITIES_REQUEST,
        hi,
        lo,
    ];
    let checksum = ddc_checksum(DDC_HOST_WRITE_ADDR, &body);
    [body[0], body[1], body[2], body[3], body[4], checksum]
}

/// Validates a DDC/CI display-to-host reply frame and returns its payload slice (starting at opcode).
fn parse_ddc_reply_payload(buf: &[u8], min_payload: usize) -> Option<&[u8]> {
    if buf.len() < 2 + min_payload + 1 {
        return None;
    }
    let len_byte = buf[1];
    if (len_byte & DDC_LENGTH_MASK) == 0 {
        return None;
    }
    let payload_len = usize::from(len_byte & 0x7F);
    if payload_len < min_payload || buf.len() < 2 + payload_len + 1 {
        return None;
    }

    let packet = &buf[..2 + payload_len];
    let checksum = buf[2 + payload_len];
    if ddc_checksum(DDC_REPLY_CHECKSUM_SEED, packet) != checksum {
        return None;
    }

    Some(&buf[2..2 + payload_len])
}

/// Parses a DDC/CI Get VCP Feature Reply (`0x02`) buffer read from I2C slave `0x37`.
///
/// Expected wire format:
/// `[source(0x6E), 0x88, 0x02, result_code(0x00), vcp_code, vcp_type, max_hi, max_lo, cur_hi, cur_lo, checksum]`
pub fn parse_vcp_reply(buf: &[u8], expected_code: u8) -> Option<VcpReply> {
    let payload = parse_ddc_reply_payload(buf, 8)?;

    // Payload: [opcode, result, vcp_code, vcp_type, max_hi, max_lo, cur_hi, cur_lo]
    if payload[0] != DDC_OPCODE_VCP_REPLY || payload[1] != 0x00 || payload[2] != expected_code {
        return None;
    }

    let max_value = u16::from_be_bytes([payload[4], payload[5]]);
    let current_value = u16::from_be_bytes([payload[6], payload[7]]);
    Some(VcpReply {
        code: payload[2],
        max_value,
        current_value,
    })
}

/// Parses a DDC/CI Capabilities Reply (`0xE3`) packet and returns its ASCII fragment bytes.
///
/// An empty `Vec` signals the monitor has reached the end of the capabilities string.
pub fn parse_capabilities_reply(buf: &[u8], expected_offset: u16) -> Option<Vec<u8>> {
    let payload = parse_ddc_reply_payload(buf, 3)?;

    if payload[0] != DDC_OPCODE_CAPABILITIES_REPLY {
        return None;
    }
    let reply_offset = u16::from_be_bytes([payload[1], payload[2]]);
    if reply_offset != expected_offset {
        return None;
    }

    Some(payload[3..].to_vec())
}

/// Parses an I2C bus basename such as `"i2c-4"` into its bus index `4`.
pub fn parse_i2c_bus_name(name: &str) -> Option<u32> {
    name.strip_prefix("i2c-")?.parse::<u32>().ok()
}

/// Converts a V4L2 `V4L2_CID_EXPOSURE_ABSOLUTE` value (100 µs units) to integer `log2(seconds)`.
pub fn exposure_100us_to_log2(units_100us: i64) -> Option<i32> {
    if units_100us <= 0 {
        return None;
    }
    let seconds = units_100us as f64 * 1e-4;
    Some(seconds.log2().round() as i32)
}

/// Converts an integer `log2(seconds)` stop into a V4L2 `100 µs` exposure value clamped and snapped to `[min, max]`.
pub fn exposure_log2_to_100us(log2_sec: i32, min_100us: i64, max_100us: i64, step: i64) -> i64 {
    let raw = (2.0_f64.powi(log2_sec) * 10_000.0).round() as i64;
    let clamped = raw.clamp(min_100us, max_100us);
    let step = step.max(1);
    let offset = clamped - min_100us;
    let snapped_steps = (offset + step / 2) / step;
    (min_100us + snapped_steps * step).clamp(min_100us, max_100us)
}

/// Converts a V4L2 `V4L2_CID_EXPOSURE_ABSOLUTE` `[min, max]` range (in 100 µs units) to a `log2(seconds)` [`ControlRange`].
pub fn v4l2_exposure_range_to_log2(min_100us: i64, max_100us: i64) -> Option<ControlRange> {
    if max_100us <= 0 || min_100us > max_100us {
        return None;
    }
    let min_stop = exposure_100us_to_log2(min_100us.max(1))?;
    let max_stop = exposure_100us_to_log2(max_100us)?;
    ControlRange::new(min_stop, max_stop.max(min_stop), 1).ok()
}

/// Returns true when `path` points inside a local Cargo build output folder that shouldn't be registered for autostart.
pub fn is_linux_dev_build_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.contains("/target/debug/") || lower.contains("/target/release/")
}

/// Escapes an executable path for the `Exec=` field of a Freedesktop `.desktop` file.
///
/// The Desktop Entry Spec applies general string unescaping first (collapsing `\\` -> `\`)
/// and `Exec` quoted-argument unescaping second (handling `\"`, `` \` ``, `\$`, `\\`).
/// Control characters (including newlines) are rejected so they cannot inject extra keys.
fn escape_desktop_exec_arg(arg: &str) -> Result<String, String> {
    if arg.is_empty() || arg.chars().any(char::is_control) {
        return Err("executable path contains invalid control characters".to_owned());
    }
    let mut escaped = String::with_capacity(arg.len() + 2);
    escaped.push('"');
    for ch in arg.chars() {
        match ch {
            '"' => escaped.push_str(r#"\\""#),
            '`' => escaped.push_str(r"\\`"),
            '$' => escaped.push_str(r"\\$"),
            '\\' => escaped.push_str(r"\\\\"),
            '%' => escaped.push_str("%%"),
            _ => escaped.push(ch),
        }
    }
    escaped.push('"');
    Ok(escaped)
}

/// Renders the XDG autostart `.desktop` entry for `MonitorComfort`.
pub fn render_autostart_desktop_entry(exe_path: &str) -> Result<String, String> {
    let exec = escape_desktop_exec_arg(exe_path)?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=MonitorComfort\n\
         Comment=Automatic monitor brightness and colour temperature\n\
         Exec={exec}\n\
         Terminal=false\n\
         StartupNotify=false\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

/// Resolves the XDG autostart `.desktop` file path using an absolute `XDG_CONFIG_HOME` or `HOME`.
pub fn resolve_xdg_autostart_path(
    xdg_config_home: Option<&str>,
    home: Option<&str>,
    desktop_file_name: &str,
) -> Option<std::path::PathBuf> {
    if let Some(xdg) = xdg_config_home.map(str::trim)
        && xdg.starts_with('/')
    {
        return Some(
            std::path::Path::new(xdg)
                .join("autostart")
                .join(desktop_file_name),
        );
    }
    let home = home.map(str::trim).filter(|h| h.starts_with('/'))?;
    Some(
        std::path::Path::new(home)
            .join(".config")
            .join("autostart")
            .join(desktop_file_name),
    )
}

/// Picks the output containing `window`'s center, falling back to `outputs[0]` or `fallback`.
pub fn select_output_or_fallback(
    outputs: &[(String, monitorcomfort_core::context::PixelRect)],
    window: monitorcomfort_core::context::PixelRect,
    fallback: (String, monitorcomfort_core::context::PixelRect),
) -> (String, monitorcomfort_core::context::PixelRect) {
    let cx = i64::from(window.left) + i64::from(window.right);
    let cy = i64::from(window.top) + i64::from(window.bottom);
    let center_x = (cx / 2) as i32;
    let center_y = (cy / 2) as i32;

    outputs
        .iter()
        .find(|(_, rect)| {
            center_x >= rect.left
                && center_x < rect.right
                && center_y >= rect.top
                && center_y < rect.bottom
        })
        .or_else(|| outputs.first())
        .cloned()
        .unwrap_or(fallback)
}

/// Classified Linux desktop session for full-screen detection capability reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopSessionKind {
    X11,
    GnomeWayland,
    OtherWayland,
    Unknown,
}

/// Classifies the current Linux desktop session from `XDG_SESSION_TYPE`, `XDG_CURRENT_DESKTOP`, and `DISPLAY`.
pub fn detect_desktop_session(
    session_type: Option<&str>,
    current_desktop: Option<&str>,
    has_display: bool,
) -> DesktopSessionKind {
    let session = session_type.unwrap_or_default().trim().to_ascii_lowercase();
    let desktop = current_desktop
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();

    match session.as_str() {
        "wayland" => {
            if desktop.contains("gnome") || desktop.contains("ubuntu") {
                DesktopSessionKind::GnomeWayland
            } else {
                DesktopSessionKind::OtherWayland
            }
        }
        "x11" => DesktopSessionKind::X11,
        _ if has_display => DesktopSessionKind::X11,
        _ => DesktopSessionKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_checksums_ddc_packets() {
        let get = build_vcp_get_packet(0x10);
        assert_eq!(
            get,
            [0x51, 0x82, 0x01, 0x10, 0x6E ^ 0x51 ^ 0x82 ^ 0x01 ^ 0x10]
        );

        let set = build_vcp_set_packet(0x10, 0x014B);
        assert_eq!(
            set,
            [
                0x51,
                0x84,
                0x03,
                0x10,
                0x01,
                0x4B,
                0x6E ^ 0x51 ^ 0x84 ^ 0x03 ^ 0x10 ^ 0x01 ^ 0x4B
            ]
        );

        let caps = build_capabilities_request_packet(0x0120);
        assert_eq!(
            caps,
            [
                0x51,
                0x83,
                0xF3,
                0x01,
                0x20,
                0x6E ^ 0x51 ^ 0x83 ^ 0xF3 ^ 0x01 ^ 0x20
            ]
        );
    }

    #[test]
    fn parses_valid_vcp_reply_and_rejects_bad_checksum_or_code() {
        let mut reply = [
            0x6E, 0x88, 0x02, 0x00, 0x10, 0x00, 0x00, 0x64, 0x00, 0x32, 0x00,
        ];
        reply[10] = ddc_checksum(DDC_REPLY_CHECKSUM_SEED, &reply[..10]);

        let parsed = parse_vcp_reply(&reply, 0x10).expect("valid VCP reply");
        assert_eq!(
            parsed,
            VcpReply {
                code: 0x10,
                max_value: 100,
                current_value: 50,
            }
        );

        // Wrong VCP code rejected.
        assert!(parse_vcp_reply(&reply, 0x16).is_none());

        // Bad checksum rejected.
        let mut corrupted = reply;
        corrupted[10] ^= 0xFF;
        assert!(parse_vcp_reply(&corrupted, 0x10).is_none());

        // Non-zero result code (unsupported VCP) rejected.
        let mut unsupported = reply;
        unsupported[3] = 0x01;
        unsupported[10] = ddc_checksum(DDC_REPLY_CHECKSUM_SEED, &unsupported[..10]);
        assert!(parse_vcp_reply(&unsupported, 0x10).is_none());
    }

    #[test]
    fn parses_capabilities_reply_fragments_and_end_marker() {
        let fragment = b"(prot(monitor)vcp(10))";
        let payload_len = (3 + fragment.len()) as u8;
        let mut buf = vec![0x6E, DDC_LENGTH_MASK | payload_len, 0xE3, 0x00, 0x00];
        buf.extend_from_slice(fragment);
        let checksum = ddc_checksum(DDC_REPLY_CHECKSUM_SEED, &buf);
        buf.push(checksum);

        let parsed = parse_capabilities_reply(&buf, 0).expect("valid capabilities reply");
        assert_eq!(parsed, fragment);
        assert!(parse_capabilities_reply(&buf, 32).is_none());

        // Empty fragment indicates end of capabilities string.
        let mut end = vec![0x6E, DDC_LENGTH_MASK | 3, 0xE3, 0x00, 0x16];
        end.push(ddc_checksum(DDC_REPLY_CHECKSUM_SEED, &end));
        assert_eq!(parse_capabilities_reply(&end, 0x16), Some(Vec::new()));
    }

    #[test]
    fn converts_v4l2_exposure_between_100us_and_log2_stops() {
        // 1/64 s = 156.25 * 100us -> -6 stops
        assert_eq!(exposure_100us_to_log2(156), Some(-6));
        // 1/1024 s ~ 10 * 100us -> -10 stops
        assert_eq!(exposure_100us_to_log2(10), Some(-10));
        // 0 or negative is invalid
        assert_eq!(exposure_100us_to_log2(0), None);
        assert_eq!(exposure_100us_to_log2(-5), None);

        // Round-trip log2 -> 100us with clamping and step snapping
        assert_eq!(exposure_log2_to_100us(-6, 3, 2047, 1), 156);
        assert_eq!(exposure_log2_to_100us(-13, 3, 2047, 1), 3);
        assert_eq!(exposure_log2_to_100us(0, 3, 2047, 1), 2047);
        assert_eq!(exposure_log2_to_100us(-6, 5, 2000, 10), 155);

        let range = v4l2_exposure_range_to_log2(3, 2047).expect("valid range");
        assert_eq!(range.min(), -12);
        assert_eq!(range.max(), -2);
        assert_eq!(range.step(), 1);
    }

    #[test]
    fn computes_linear_luma_for_yuyv_rgb24_and_bgr24() {
        assert_eq!(mean_yuyv_linear_luma(&[]), 0.0);
        let white_yuyv = [255, 128, 255, 128, 255, 128, 255, 128];
        assert!((mean_yuyv_linear_luma(&white_yuyv) - 1.0).abs() < 1e-6);

        let black_yuyv = [0, 128, 0, 128];
        assert!((mean_yuyv_linear_luma(&black_yuyv)).abs() < 1e-9);

        let red_rgb = [255, 0, 0];
        assert!((mean_rgb24_linear_luma(&red_rgb) - 0.2126).abs() < 1e-6);

        let blue_bgr = [255, 0, 0];
        assert!((mean_bgr24_linear_luma(&blue_bgr) - 0.0722).abs() < 1e-6);
    }

    #[test]
    fn renders_xdg_autostart_entry_and_detects_dev_paths() {
        assert!(is_linux_dev_build_path(
            "/home/user/MonitorComfort/target/debug/MonitorComfort"
        ));
        assert!(is_linux_dev_build_path(
            "/home/user/MonitorComfort/target/release/MonitorComfort"
        ));
        assert!(!is_linux_dev_build_path("/usr/local/bin/MonitorComfort"));

        let entry = render_autostart_desktop_entry("/home/me/My Apps/MonitorComfort").unwrap();
        assert!(entry.contains("[Desktop Entry]\n"));
        assert!(entry.contains("Exec=\"/home/me/My Apps/MonitorComfort\"\n"));
        assert!(entry.contains("X-GNOME-Autostart-enabled=true\n"));

        // Double-layer escaping for Exec quoted arguments + percent
        let special =
            render_autostart_desktop_entry(r#"/home/me/a"b$c`d\e%f/MonitorComfort"#).unwrap();
        assert!(
            special.contains("Exec=\"/home/me/a\\\\\"b\\\\$c\\\\`d\\\\\\\\e%%f/MonitorComfort\"\n")
        );

        // Control characters (e.g. newline key injection) are rejected
        assert!(render_autostart_desktop_entry("/tmp/x\nExec=/bin/sh").is_err());
        assert!(render_autostart_desktop_entry("/tmp/x\r/app").is_err());
        assert!(render_autostart_desktop_entry("").is_err());

        // Relative XDG_CONFIG_HOME is ignored in favor of HOME/.config
        let resolved =
            resolve_xdg_autostart_path(Some("relative/cfg"), Some("/home/me"), "mc.desktop");
        assert_eq!(
            resolved,
            Some(std::path::PathBuf::from(
                "/home/me/.config/autostart/mc.desktop"
            ))
        );

        // Empty RandR output list falls back cleanly without panicking
        let fallback_rect = monitorcomfort_core::context::PixelRect::new(0, 0, 1920, 1080);
        let picked =
            select_output_or_fallback(&[], fallback_rect, ("X11".to_owned(), fallback_rect));
        assert_eq!(picked, ("X11".to_owned(), fallback_rect));
    }

    #[test]
    fn classifies_linux_desktop_sessions() {
        assert_eq!(
            detect_desktop_session(Some("wayland"), Some("ubuntu:GNOME"), true),
            DesktopSessionKind::GnomeWayland
        );
        assert_eq!(
            detect_desktop_session(Some("wayland"), Some("sway"), false),
            DesktopSessionKind::OtherWayland
        );
        assert_eq!(
            detect_desktop_session(Some("x11"), Some("ubuntu:GNOME"), true),
            DesktopSessionKind::X11
        );
        assert_eq!(
            detect_desktop_session(None, None, true),
            DesktopSessionKind::X11
        );
        assert_eq!(
            detect_desktop_session(None, None, false),
            DesktopSessionKind::Unknown
        );
    }

    #[test]
    fn parses_i2c_bus_names() {
        assert_eq!(parse_i2c_bus_name("i2c-0"), Some(0));
        assert_eq!(parse_i2c_bus_name("i2c-14"), Some(14));
        assert_eq!(parse_i2c_bus_name("drm"), None);
        assert_eq!(parse_i2c_bus_name("i2c-"), None);
    }
}
