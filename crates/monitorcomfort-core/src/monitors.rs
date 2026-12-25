use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::colour::RgbGains;

/// MCCS VCP feature codes this app reads or writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum VcpCode {
    Brightness = 0x10,
    ColourPreset = 0x14,
    RedGain = 0x16,
    GreenGain = 0x18,
    BlueGain = 0x1A,
}

impl VcpCode {
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VcpWrite {
    pub code: VcpCode,
    pub value: i32,
}

impl VcpWrite {
    pub const fn new(code: VcpCode, value: i32) -> Self {
        Self { code, value }
    }
}

/// A monitor's brightness and colour gains as last read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorLevels {
    pub brightness: i32,
    pub gains: RgbGains,
}

impl MonitorLevels {
    pub const fn new(brightness: i32, gains: RgbGains) -> Self {
        Self { brightness, gains }
    }
}

/// Decides which values to send. Small changes are held back because some monitors commit
/// every DDC/CI write to their own non-volatile memory, which wears with use.
pub struct WritePolicy;

impl WritePolicy {
    pub const MINIMUM_CHANGE: i32 = 2;

    /// MCCS colour preset value for the user-adjustable gains mode.
    pub const USER_COLOUR_PRESET: i32 = 0x0B;

    pub fn writes(current: Option<MonitorLevels>, target: MonitorLevels) -> Vec<VcpWrite> {
        let mut writes = Vec::with_capacity(4);
        Self::push_if_changed(
            &mut writes,
            VcpCode::Brightness,
            current.map(|c| c.brightness),
            target.brightness,
        );
        Self::push_if_changed(
            &mut writes,
            VcpCode::RedGain,
            current.map(|c| c.gains.red),
            target.gains.red,
        );
        Self::push_if_changed(
            &mut writes,
            VcpCode::GreenGain,
            current.map(|c| c.gains.green),
            target.gains.green,
        );
        Self::push_if_changed(
            &mut writes,
            VcpCode::BlueGain,
            current.map(|c| c.gains.blue),
            target.gains.blue,
        );
        writes
    }

    /// True when the gains read back differ from what was last written, so something else changed them.
    pub fn gains_changed_externally(
        last_written: Option<MonitorLevels>,
        current: Option<MonitorLevels>,
    ) -> bool {
        let (Some(written), Some(actual)) = (last_written, current) else {
            return false;
        };
        (actual.gains.red - written.gains.red).abs() >= Self::MINIMUM_CHANGE
            || (actual.gains.green - written.gains.green).abs() >= Self::MINIMUM_CHANGE
            || (actual.gains.blue - written.gains.blue).abs() >= Self::MINIMUM_CHANGE
    }

    fn push_if_changed(
        writes: &mut Vec<VcpWrite>,
        code: VcpCode,
        current: Option<i32>,
        target: i32,
    ) {
        if current.is_none_or(|c| (target - c).abs() >= Self::MINIMUM_CHANGE) {
            writes.push(VcpWrite::new(code, target));
        }
    }
}

/// The VCP codes a monitor reports in its MCCS capabilities string, with any listed values.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    codes: BTreeMap<i32, BTreeSet<i32>>,
}

impl Capabilities {
    pub fn none() -> Self {
        Self::default()
    }

    pub fn supports(&self, code: VcpCode) -> bool {
        self.codes.contains_key(&code.as_i32())
    }

    pub fn supports_value(&self, code: VcpCode, value: i32) -> bool {
        self.codes
            .get(&code.as_i32())
            .is_some_and(|values| values.contains(&value))
    }

    /// Parses the `vcp(...)` section, e.g. `vcp(10 12 14(05 06 0B) 16)`.
    pub fn parse(capabilities: Option<&str>) -> Self {
        let Some(text) = capabilities else {
            return Self::none();
        };
        if text.is_empty() {
            return Self::none();
        }

        let Some(start) = find_ascii_ignore_case(text, "vcp(") else {
            return Self::none();
        };

        let mut codes: BTreeMap<i32, BTreeSet<i32>> = BTreeMap::new();
        let mut depth: i32 = 1;
        let mut last_code: Option<i32> = None;
        let mut token = String::new();

        for ch in text[start + 4..].chars() {
            if depth <= 0 {
                break;
            }
            if ch.is_ascii_hexdigit() {
                token.push(ch);
                continue;
            }

            if !token.is_empty() {
                if let Ok(value) = i32::from_str_radix(&token, 16) {
                    if depth == 1 {
                        last_code = Some(value);
                        codes.entry(value).or_default();
                    } else if depth == 2
                        && let Some(code) = last_code
                    {
                        codes.entry(code).or_default().insert(value);
                    }
                }
                token.clear();
            }

            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                _ => {}
            }
        }

        Self { codes }
    }
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).position(|w| w.eq_ignore_ascii_case(n))
}

/// Reads a monitor's model name and `PnP` hardware ID from EDID bytes and platform device paths.
pub struct MonitorIdentity;

impl MonitorIdentity {
    const DESCRIPTOR_START: usize = 54;
    const DESCRIPTOR_LENGTH: usize = 18;
    const DESCRIPTOR_COUNT: usize = 4;
    const MONITOR_NAME_TAG: u8 = 0xFC;

    /// The model name from an EDID's monitor-name descriptor, or `None` if it has none.
    pub fn name_from_edid(edid: &[u8]) -> Option<String> {
        for i in 0..Self::DESCRIPTOR_COUNT {
            let offset = Self::DESCRIPTOR_START + (i * Self::DESCRIPTOR_LENGTH);
            let descriptor = edid.get(offset..offset + Self::DESCRIPTOR_LENGTH)?;
            if descriptor[0] != 0
                || descriptor[1] != 0
                || descriptor[2] != 0
                || descriptor[3] != Self::MONITOR_NAME_TAG
            {
                continue;
            }

            let text = &descriptor[5..];
            let end = text.iter().position(|&b| b == 0x0A).unwrap_or(text.len());
            let slice = &text[..end];
            let name = slice
                .iter()
                .map(|&b| if b.is_ascii() { char::from(b) } else { '?' })
                .collect::<String>();
            let trimmed = name.trim();
            return if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        }

        None
    }

    /// Extracts the 7-character `PnP` hardware ID (e.g. `ACR0B70`) from EDID bytes 8..12.
    pub fn hardware_id_from_edid(edid: &[u8]) -> Option<String> {
        let header = edid.get(8..12)?;
        let mfg = u16::from_be_bytes([header[0], header[1]]);
        let c1 = ((mfg >> 10) & 0x1F) as u8;
        let c2 = ((mfg >> 5) & 0x1F) as u8;
        let c3 = (mfg & 0x1F) as u8;
        if !(1..=26).contains(&c1) || !(1..=26).contains(&c2) || !(1..=26).contains(&c3) {
            return None;
        }
        let prod = u16::from_le_bytes([header[2], header[3]]);
        Some(format!(
            "{}{}{}{:04X}",
            char::from(b'@' + c1),
            char::from(b'@' + c2),
            char::from(b'@' + c3),
            prod
        ))
    }

    /// Splits a Windows monitor device interface path such as
    /// `\\?\DISPLAY#ACR0B70#5&27c96da4&0&UID28928#{guid}` into its hardware and instance IDs.
    pub fn parse_device_interface(path: Option<&str>) -> Option<(String, String)> {
        let text = path?;
        if text.is_empty() {
            return None;
        }

        let mut parts = text.split('#');
        let _prefix = parts.next()?;
        let hw = parts.next()?;
        let instance = parts.next()?;
        if !is_safe_device_segment(hw) || !is_safe_device_segment(instance) {
            None
        } else {
            Some((hw.to_owned(), instance.to_owned()))
        }
    }

    /// Returns true when two platform display device names refer to the same output.
    ///
    /// Handles exact case-insensitive matches (such as Windows `\\.\DISPLAY1`) as well as
    /// Linux DRM vs X11 `RandR` naming differences (`HDMI-A-1` vs `HDMI-1`, `DisplayPort-0` vs `DP-0`).
    pub fn same_display_device(left: &str, right: &str) -> bool {
        if left.eq_ignore_ascii_case(right) {
            return true;
        }
        normalize_display_connector(left) == normalize_display_connector(right)
    }
}

fn is_safe_device_segment(segment: &str) -> bool {
    const MAX_SEGMENT_LEN: usize = 128;
    !segment.is_empty()
        && segment.len() <= MAX_SEGMENT_LEN
        && !segment.contains("..")
        && !segment
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\\' | '/'))
}

fn normalize_display_connector(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("hdmi-a-") {
        return format!("hdmi-{rest}");
    }
    if let Some(rest) = lower.strip_prefix("hdmi-b-") {
        return format!("hdmi-{rest}");
    }
    if let Some(rest) = lower.strip_prefix("displayport-") {
        return format!("dp-{rest}");
    }
    lower
}

/// What this app can change on a monitor over DDC/CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MonitorSupport {
    /// Not asked yet: the app doesn't talk to monitors while paused or without a location.
    Unknown,
    /// The monitor doesn't answer a brightness read.
    None,
    BrightnessOnly,
    BrightnessAndColour,
}

pub struct MonitorSupportRules;

impl MonitorSupportRules {
    /// A live brightness read decides whether the monitor answers at all, because capabilities are cached
    /// and outlive DDC/CI being switched off; some monitors also answer reads despite a broken capabilities string.
    pub fn classify(capabilities: &Capabilities, answers_brightness: bool) -> MonitorSupport {
        if !answers_brightness {
            return MonitorSupport::None;
        }
        if Self::can_set_colour(capabilities) {
            MonitorSupport::BrightnessAndColour
        } else {
            MonitorSupport::BrightnessOnly
        }
    }

    // Gains only take effect in the user colour preset, so the monitor must offer that preset too.
    fn can_set_colour(capabilities: &Capabilities) -> bool {
        capabilities.supports_value(VcpCode::ColourPreset, WritePolicy::USER_COLOUR_PRESET)
            && capabilities.supports(VcpCode::RedGain)
            && capabilities.supports(VcpCode::GreenGain)
            && capabilities.supports(VcpCode::BlueGain)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("failed check count must be at least 1, got {0}")]
pub struct InvalidFailedChecks(pub i32);

/// When to plan next: every minute normally, but in quick retries after the displays change,
/// because a monitor that was just connected or woken often ignores DDC/CI for several seconds,
/// or takes writes without applying them while still reporting the written values.
#[derive(Debug, Default)]
pub struct ReplanSchedule {
    settling_plans_left: usize,
}

impl ReplanSchedule {
    pub const INTERVAL: Duration = Duration::from_mins(1);
    const MAX_UNANSWERED_DELAY: Duration = Duration::from_mins(30);

    // Plans land at the change and about 2, 5, 10, 20 and 40 seconds after it.
    const RETRY_DELAYS: [Duration; 5] = [
        Duration::from_secs(2),
        Duration::from_secs(3),
        Duration::from_secs(5),
        Duration::from_secs(10),
        Duration::from_secs(20),
    ];

    pub const fn new() -> Self {
        Self {
            settling_plans_left: 0,
        }
    }

    /// True for the plans of the retry window, whose readback can't be trusted,
    /// so every value is written again.
    pub const fn is_settling(&self) -> bool {
        self.settling_plans_left > 0
    }

    pub const fn displays_changed(&mut self) {
        self.settling_plans_left = Self::RETRY_DELAYS.len() + 1;
    }

    /// How long to leave a monitor that didn't answer before asking again, after this many failed checks.
    pub fn unanswered_delay(failed_checks: i32) -> Result<Duration, InvalidFailedChecks> {
        if failed_checks < 1 {
            return Err(InvalidFailedChecks(failed_checks));
        }
        let shift = (failed_checks - 1).min(10) as u32;
        let factor = 1_u32 << shift;
        let delay = Self::INTERVAL.saturating_mul(factor);
        Ok(delay.min(Self::MAX_UNANSWERED_DELAY))
    }

    /// The delay after a plan.
    pub fn next_delay(&mut self) -> Duration {
        if self.settling_plans_left == 0 {
            return Self::INTERVAL;
        }
        self.settling_plans_left -= 1;
        if self.settling_plans_left == 0 {
            Self::INTERVAL
        } else {
            Self::RETRY_DELAYS[Self::RETRY_DELAYS.len() - self.settling_plans_left]
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("MonitorSupport::Unknown cannot be recorded")]
pub struct UnknownSupportRecorded;

#[derive(Debug, Clone)]
struct SupportEntry {
    support: MonitorSupport,
    verified: bool,
    in_user_preset: bool,
    lost_colours: u32,
    failed_checks: i32,
    next_check: Option<DateTime<Utc>>,
}

impl Default for SupportEntry {
    fn default() -> Self {
        Self {
            support: MonitorSupport::Unknown,
            verified: false,
            in_user_preset: false,
            lost_colours: 0,
            failed_checks: 0,
            next_check: None,
        }
    }
}

/// What is known about each monitor so DDC/CI isn't asked again needlessly.
#[derive(Debug, Default)]
pub struct MonitorSupportCache {
    entries: BTreeMap<String, SupportEntry>,
}

impl MonitorSupportCache {
    /// Colours lost in this many checks in a row mean the monitor ignores them.
    const MAX_LOST_COLOURS: u32 = 3;

    pub fn new() -> Self {
        Self::default()
    }

    fn key(monitor_id: &str) -> String {
        monitor_id.to_ascii_lowercase()
    }

    /// The last answer, which survives [`Self::topology_changed`] so the settings window still has something to show.
    pub fn support_of(&self, monitor_id: &str) -> MonitorSupport {
        self.entries
            .get(&Self::key(monitor_id))
            .map_or(MonitorSupport::Unknown, |e| e.support)
    }

    /// Whether to ask the monitor now.
    pub fn needs_check(
        &self,
        monitor_id: &str,
        now: DateTime<Utc>,
        scheduled: bool,
        settling: bool,
    ) -> bool {
        let Some(entry) = self.entries.get(&Self::key(monitor_id)) else {
            return true;
        };

        if entry.support != MonitorSupport::None {
            return !entry.verified;
        }

        scheduled && (settling || entry.next_check.is_none_or(|next| now >= next))
    }

    /// Stores an answer; returns `true` for the first answer and for a change.
    pub fn record(
        &mut self,
        monitor_id: &str,
        support: MonitorSupport,
        now: DateTime<Utc>,
        settling: bool,
    ) -> Result<bool, UnknownSupportRecorded> {
        if support == MonitorSupport::Unknown {
            return Err(UnknownSupportRecorded);
        }

        let key = Self::key(monitor_id);
        let is_new = !self.entries.contains_key(&key);
        let entry = self.entries.entry(key).or_default();
        let changed = is_new || entry.support != support;
        entry.support = support;

        if support == MonitorSupport::None {
            entry.verified = false;
            entry.in_user_preset = false;

            // Failures in the retry window are expected while a monitor starts up, so they don't count.
            if !settling {
                entry.failed_checks = entry.failed_checks.saturating_add(1);
                let delay = ReplanSchedule::unanswered_delay(entry.failed_checks)
                    .unwrap_or(ReplanSchedule::INTERVAL);
                let chrono_delay =
                    chrono::Duration::from_std(delay).unwrap_or(chrono::Duration::minutes(30));
                entry.next_check = Some(now + chrono_delay);
            }
        } else {
            entry.verified = true;
            entry.failed_checks = 0;
        }

        Ok(changed)
    }

    /// A read or write failed: classify the monitor again and re-verify its colour preset.
    pub fn invalidate(&mut self, monitor_id: &str) {
        if let Some(entry) = self.entries.get_mut(&Self::key(monitor_id)) {
            entry.verified = false;
            entry.in_user_preset = false;
        }
    }

    /// The display layout changed: everything is asked again, and unanswered monitors start their backoff over.
    pub fn topology_changed(&mut self) {
        for entry in self.entries.values_mut() {
            entry.verified = false;
            entry.in_user_preset = false;
            entry.lost_colours = 0;
            entry.failed_checks = 0;
            entry.next_check = None;
        }
    }

    pub fn in_user_preset(&self, monitor_id: &str) -> bool {
        self.entries
            .get(&Self::key(monitor_id))
            .is_some_and(|e| e.in_user_preset)
    }

    pub fn set_in_user_preset(&mut self, monitor_id: &str, in_user_preset: bool) {
        let key = Self::key(monitor_id);
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.in_user_preset = in_user_preset;
        } else if in_user_preset {
            self.entries.insert(
                key,
                SupportEntry {
                    in_user_preset: true,
                    ..SupportEntry::default()
                },
            );
        }
    }

    /// The monitor kept the colours written last, or reported its user preset. The preset is proof enough,
    /// because some monitors round gains or report them late.
    pub fn colours_held(&mut self, monitor_id: &str) {
        if let Some(entry) = self.entries.get_mut(&Self::key(monitor_id)) {
            entry.lost_colours = 0;
        }
    }

    /// The colours written last are gone, so the preset is verified again. Returns `true` once the
    /// monitor keeps ignoring colours: it then counts as brightness only until it is classified again.
    pub fn colours_lost(&mut self, monitor_id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(&Self::key(monitor_id)) else {
            return false;
        };
        entry.in_user_preset = false;
        entry.lost_colours += 1;
        if entry.lost_colours < Self::MAX_LOST_COLOURS {
            return false;
        }
        entry.support = MonitorSupport::BrightnessOnly;
        true
    }

    pub fn forget_user_presets(&mut self) {
        for entry in self.entries.values_mut() {
            entry.in_user_preset = false;
        }
    }
}
