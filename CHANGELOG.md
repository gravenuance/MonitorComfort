# Changelog

## Unreleased

## 0.7.0 — 2026-12-25

### Added
- Linux support targeting Ubuntu's default desktop (GNOME on Wayland, with X11 fallback): DDC/CI over `/dev/i2c-*` with DRM sysfs EDID identification, `StatusNotifierItem` tray icon, V4L2 webcam light meter, GeoClue2 location lookup, D-Bus sleep/display/idle integration, and XDG autostart. Full-screen dimming works on X11 and shows a clear notice on GNOME Wayland where foreign window state is unavailable.
- Linux x86_64 release binary alongside the Windows x86_64 executable.

### Changed
- Rewrote MonitorComfort in Rust with a headless resident tray daemon and an on-demand Slint (`renderer-software` + AccessKit) settings process communicating over local IPC, shrinking the Windows executable from ~134 MB to ~9 MB and releasing all UI memory when Settings closes. See `docs/adr/0007-rewrite-in-rust-with-slint-and-linux-support.md`.
- Existing `settings.json` (including v1/v2 migrations), `original-monitor-settings.json`, `ui-state.json`, environment variables (`MONITORCOMFORT_CACHE_DIR`, `MONITORCOMFORT_LOG_LEVEL`), and CLI flags remain compatible.
- Source files remain MIT-licensed; compiled binaries linked with Slint are distributed under GPLv3.

### Fixed
- A monitor that accepts colour changes but ignores them, for example because a picture mode locks its colours, now shows as *Brightness only* after three tries instead of being sent the same change every minute.

## 0.6.2 — 2026-11-25

### Changed
- The log folder can be moved with `MONITORCOMFORT_CACHE_DIR`: logs go to `logs` inside that absolute folder. Without the variable, or with a relative or uncreatable value (which is logged as a warning), logs stay in `%LOCALAPPDATA%\MonitorComfort\logs`.
- The single-instance lock moved from the log folder to `%APPDATA%\MonitorComfort`, so changing the log folder can never let a second copy start. Update by closing the running copy first: the old and new versions use different lock files.

## 0.6.1 — 2026-11-25

### Fixed
- The tray icon shows again. Builds since the Avalonia 12.1.6 update started without one.
- Signing out or shutting down Windows no longer stalls on MonitorComfort once Settings has been opened. Settings saves on the way out, and can be opened from the tray again if the sign-out is cancelled.

## 0.6.0 — 2026-11-04

### Changed
- Room lights now switch on and off at times you set (16:00 and 23:00 to begin with) instead of following sunset and sunrise. After the update every room light switches on at 16:00, whatever its old offset from sunset, so set your own time. A light that was set to go off at sunrise goes off at 07:00, and one with a set off time keeps it. Settings saved by this version can't be read by 0.5.0 or older, which would start from defaults.
- A new **Brightness curve** option for room lights: the brightness floor starts low when the lights go on, peaks in the middle of the evening and eases off towards bedtime.
- After dark, the screens' warmth is the average of the schedule's and the room light's, so a warm lamp now makes them warmer as well as a cool light cooler. The room counts more as the sun goes down, a room colour far from the schedule counts less, and the screens are still never more than 500K warmer than the room. With the camera, warmth moves at most 300K per reading while the light drifts. See `docs/adr/0006`.
- Settings has a new look: amber on graphite in dark mode, with a matching light mode. The title bar blends in, and a status dot shows whether the app is adjusting, paused or needs you.
- Settings opens beside the tray. Profiles and monitors come first, and location and bedtime share one **Schedule** card.
- Settings has a list of pages down the left (General, Profiles, Monitors, Schedule, Room lights, Camera, Full-screen) instead of one long scroll, and reopens on the page you used last. The window has a single close button in the app's colours in place of the minimise, maximise and close buttons.
- Room lights, the camera light meter and full-screen dimming hide their options while switched off.
- Calibration shows progress and can be cancelled. **Measure now** and the camera choice wait while the camera is busy.
- Each warmth setting shows a swatch of its white. The pause button reads **Resume** while paused.
- Less work while idle. The app checks each monitor's support once per display change instead of every minute, and nothing is sent while the displays are off; waking them re-applies the settings. Display changes come from Windows instead of a check every second.
- A monitor that doesn't answer DDC/CI is retried less and less often, up to every 30 minutes, instead of every minute.
- Moving a slider without changing its value no longer re-applies and re-saves the settings.
- Uses about 23 MB less memory and starts a little faster. The exe is now 128 MB instead of 55 MB.
- Builds with .NET SDK 10.0.403.

## 0.5.0 — 2026-10-15

### Added
- Cameras other than the C920: the light meter uses the first camera with manual exposure, skipping virtual cameras, and keeps exposure and gain on the steps the camera reports. It reads at a frame size the camera offers, and works without a manual gain control.
- With more than one camera connected, a **Camera** list in settings picks the light meter's camera. Choosing a different camera clears the calibration, to be redone with that camera.
- Releases are built on GitHub from the tag, with a SHA-256 checksum and build provenance.

### Changed
- A calibration belongs to the camera it was made with, and readings never come from another camera; the same webcam on another USB port still counts as that camera. An existing calibration is assigned to the camera its next reading comes from, so it carries over without redoing.
- A camera whose exposure can't be set by hand now reports "This camera can't be used as a light meter" instead of "Camera busy or unavailable".

## 0.4.0 — 2026-10-14

### Fixed
- Brightness no longer swings 15-25 points every 10 minutes in an unchanged room. The C920 reports a stale gain while its automatic exposure runs, so readings were taken at whatever gain was left over, often a near-black picture at gain 0 that read 0.7 stops too dark. Readings now lock a fixed gain and step exposure until the picture is well exposed. Calibrations made before this give about 6 points less brightness until redone.

### Changed
- Automatic readings within 0.25 stops of the last one are ignored, changes up to 1 stop move half the way, and larger ones are followed at once. Measure now and calibration still act on the raw reading.

### Added
- `--probe-light` diagnostic: logs frame-by-frame picture brightness after locking what automatic exposure reported and across gain steps.

## 0.3.1 — 2026-10-08

### Fixed
- After sign-in or switching a monitor on, monitors now get the right settings without pressing Measure now: every value is rewritten for about 40 seconds after a display change, because a monitor still starting up can drop writes while reporting them as applied.

## 0.3.0 — 2026-10-08

### Added
- Reacts within a second to displays being connected, removed, swapped, woken or rearranged, and retries a new monitor quickly until it answers DDC/CI.
- Each monitor's row in the settings window shows what it supports: brightness and colour, brightness only, or no DDC/CI answer (its switch is then disabled).

### Changed
- A monitor that doesn't answer DDC/CI is left alone and logged once, instead of on every cycle.

## 0.2.0 — 2026-10-07

### Added
- Opt-in camera light meter: reads the webcam's automatic exposure and white balance every 10 minutes to set brightness and warmth from the measured room light. Calibrate a bright-room and a dim-room brightness, with live preview; brightness follows the line through the two. Falls back to the room-light model when there's no recent reading.
- `--measure-light` and `--calibrate-light <brightness> [--dim]` diagnostics, logged.

### Changed
- Settings schema 2: the camera calibration holds a bright and a dim point. A version 1 file is upgraded once on start, and kept as `settings.json.v1.bak`.

## 0.1.0 — 2026-10-07

### Added
- Tray app that adjusts monitor brightness and colour warmth over DDC/CI from sun elevation, bedtime and modelled room lights.
- Dims the other monitors while something is full-screen.
- Settings window: location (typed or from Windows Location), bedtime, day/evening/night profiles, room lights, full-screen dimming, per-monitor offsets, start with Windows.
- Saves each monitor's own settings before the first change; tray action and `--restore` put them back.
- Stockholm is the default location.

### Fixed
- "Use my location" closed the app when the Windows location service is disabled; it now shows a message, and no UI error can close the app.
- First cycle compared colour gains from the previous colour preset, leaving a stale channel until the next minute.
- Shell surfaces and overlays could count as full-screen; on the primary monitor Windows' own full-screen signal must now agree.
- Starting at sign-in: the settings window no longer opens on every start, a monitor that isn't answering yet is retried instead of losing colour control, and a monitor is only changed once its original settings were read completely.
