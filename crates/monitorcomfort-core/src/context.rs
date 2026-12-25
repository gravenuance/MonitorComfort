use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::clock::Clock;

/// A screen rectangle in physical pixels; right and bottom are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PixelRect {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

/// What the detector knows about the foreground window and the monitor it is on.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct FullscreenCandidate {
    pub window: PixelRect,
    pub monitor: PixelRect,
    pub window_class: String,
    pub visible: bool,
    pub cloaked: bool,
    pub extended_style: i32,
    pub on_primary_monitor: bool,
    pub shell_reports_fullscreen: bool,
}

pub struct FullscreenRule;

impl FullscreenRule {
    // Overlays and helper windows: tool windows, windows that never take focus, click-through layers.
    const OVERLAY_STYLES: i32 = 0x80 | 0x0800_0000 | 0x20;

    // Desktop, taskbars and shell surfaces can briefly own focus at monitor size but are not full-screen content.
    const SHELL_WINDOW_CLASSES: [&'static str; 8] = [
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Windows.UI.Core.CoreWindow",
        "XamlExplorerHostIslandWindow",
        "MultitaskingViewFrame",
        "ForegroundStaging",
    ];

    /// On the primary monitor Windows' own full-screen signal must agree; Windows doesn't give
    /// that signal for other monitors, so there the window checks stand alone.
    pub fn is_fullscreen(candidate: &FullscreenCandidate) -> bool {
        candidate.visible
            && !candidate.cloaked
            && (candidate.extended_style & Self::OVERLAY_STYLES) == 0
            && Self::covers(candidate.window, candidate.monitor, &candidate.window_class)
            && (!candidate.on_primary_monitor || candidate.shell_reports_fullscreen)
    }

    pub fn covers(window: PixelRect, monitor: PixelRect, window_class: &str) -> bool {
        !Self::SHELL_WINDOW_CLASSES.contains(&window_class)
            && window.left <= monitor.left
            && window.top <= monitor.top
            && window.right >= monitor.right
            && window.bottom >= monitor.bottom
    }
}

/// Reports a new value only once it has been observed unchanged for the settle time, so a
/// quick alt-tab doesn't swing a monitor's brightness back and forth.
pub struct SettledValue<T> {
    clock: Arc<dyn Clock>,
    settle: chrono::Duration,
    current: T,
    candidate: T,
    candidate_since: DateTime<Utc>,
}

impl<T: Clone + PartialEq> SettledValue<T> {
    pub fn new(initial: T, settle: Duration, clock: Arc<dyn Clock>) -> Self {
        let now = clock.now_utc();
        let settle = chrono::Duration::from_std(settle).unwrap_or(chrono::Duration::MAX);
        Self {
            clock,
            settle,
            current: initial.clone(),
            candidate: initial,
            candidate_since: now,
        }
    }

    pub fn current(&self) -> &T {
        &self.current
    }

    /// Records an observation; returns `true` when [`Self::current`] changed.
    pub fn observe(&mut self, value: T) -> bool {
        let now = self.clock.now_utc();
        if value != self.candidate {
            self.candidate = value;
            self.candidate_since = now;
        }

        if self.candidate == self.current || (now - self.candidate_since) < self.settle {
            return false;
        }

        self.current = self.candidate.clone();
        true
    }
}
