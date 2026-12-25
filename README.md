# MonitorComfort

A lightweight Windows and Linux tray app that adjusts external monitors over DDC/CI to reduce eye
strain. It sets brightness and colour warmth from the sun's position at your location, your
bedtime, and the light in your room. When a game or video goes full-screen on one monitor, it dims
the others.

It changes the monitors' own settings, not the graphics card's colour ramp. That keeps the
full colour range and works alongside any GPU. Developed against an Acer KA242Y and a
Samsung S24B350H; any monitor with DDC/CI enabled in its menu should work.

Supports Windows 10 version 2004 or later (64-bit) and Linux (tested for Ubuntu's default GNOME
desktop on Wayland, with X11 fallback). The tray daemon stays headless while Settings is closed;
opening Settings starts a separate short-lived window process over local IPC so UI memory returns
to the OS as soon as you close it.

## How it decides

| Input | Effect |
|---|---|
| Sun elevation | Blends from the **day** profile to **evening** across civil twilight (sun from +6° to −6°). |
| Bedtime | Blends from **evening** to **night** over 45 minutes after *night starts*, and back after *night ends*. |
| Room lights | While modelled lights are on (from the *on* time until the *off* time, which may be after midnight), brightness stays at or above a floor for the light level, and warmth follows the light's colour (see *Warmth and the room* below). With *Brightness curve* on, the floor starts at a third of its level, peaks at the middle of the window and fades back. |
| Camera light meter (opt-in) | Every 10 minutes, the webcam measures the room light at a fixed gain, and changes too small to notice are ignored. Brightness follows the line through your bright-room and dim-room calibrations, and warmth follows the light's colour, moving at most 300K per reading. This replaces the room-light model while readings are fresh (30 minutes). |
| Full-screen | After 3 s settled, the other monitors drop to a share of their scheduled brightness (default 20%). Works on Windows and Linux X11; unavailable on GNOME Wayland (see *Linux setup* below). |
| Per monitor | A brightness offset evens out panels; any monitor can be left alone. |
| Display changes | Within a second of the OS reporting a monitor being connected, removed, swapped, woken or rearranged (an unreported wake is noticed within 15 s), the app checks what each monitor supports over DDC/CI and adjusts it. A monitor that doesn't answer yet is retried after about 2, 5, 10 and 20 s, then after 1, 2, 4, 8 and 16 minutes, then every 30 minutes, until the displays change again. While the display is off nothing is sent to the monitors, and when it comes back on they are checked as if newly connected. The settings window shows each monitor as *Brightness and colour*, *Brightness only*, or not answering DDC/CI. A monitor that ignores three colour changes in a row counts as *Brightness only* until the displays change or the app restarts; if it should support colour, look for a picture mode in its own menu that locks the colours. |

Defaults: day 60% / 6500K, evening 35% / 4500K, night 15% / 3400K, night 22:30–07:00,
neutral 4000K room lights on from 16:00 to 23:00.

### Warmth and the room

Once the sun is down, the screens' warmth is the average of the schedule's and the room
light's, so the screens follow a warm lamp down and a cool ceiling light up. The room's share
grows from none in daylight to half when the sun is 6° below the horizon, so it follows the
seasons without set hours. When the two differ by more than 1000K, the room's share fades out,
and from 1500K the schedule's warmth is used. Whatever the blend, the screens are never more than
500K warmer than the room's colour, so they don't look orange in a cool-lit room.

The app only writes a value when it moves by 2 or more. Some monitors store every DDC/CI
write in their own memory, which wears with use.

Before it changes a monitor for the first time, the app saves that monitor's settings.
**Restore original monitor settings** in the tray menu puts them back and pauses the app.

### Camera light meter

Switch on **Camera light meter** in settings, then calibrate two levels:
1. **Bright room:** with the room lit as usual, drag **Comfortable now** until the screens feel
   right (they preview as you drag), then press **Save for bright room**. Keep the light steady
   for about 20 seconds. The first time, this also measures how the camera responds to exposure
   and gain.
2. **Dim room:** turn the lights down, set **Comfortable now** again, and press **Save for dim
   room**.

With more than one camera connected, a **Camera** list appears; otherwise the app uses the first
camera with manual exposure, skipping virtual cameras. Calibration belongs to the camera it was made
with: readings never come from another camera, and choosing a different one means calibrating again.
A camera without manual gain works on exposure alone, with less range in a dark room.

Brightness then follows the straight line through your two choices, measured in stops of light,
and continues past them, within 5–100%. With only one level saved, it changes 10 points per stop
around that level. Either level can be redone at any time.

The camera light comes on for about 3 seconds per reading. No image is saved or sent; only the
light level and colour are logged. Readings are skipped while the app is paused, after 15
minutes without keyboard or mouse input, and while another app (such as a video call) is using
the camera. `MonitorComfort --measure-light` takes one reading and writes it to the log;
`--probe-light` logs frame-by-frame picture brightness across gain settings. Both need the tray
app closed.
In a dark room the camera mostly sees light from the screens, so their brightness feeds back
into the reading. The adjustment settles rather than running away, but it may settle a little
off the calibrated level; calibrating with the room lit as usual keeps this small.
See `docs/adr/0002-webcam-as-light-meter.md` for how it works, and `docs/adr/0005` for how it
handles cameras other than the C920 it was developed with.

## Linux setup (Ubuntu)

External monitors on Linux are controlled directly over `/dev/i2c-*` using DDC/CI:

```bash
sudo modprobe i2c-dev
echo i2c-dev | sudo tee /etc/modules-load.d/i2c-dev.conf
sudo usermod -aG i2c "$USER"
```

Sign out and back in for the `i2c` group membership to take effect. If access to `/dev/i2c-*` is
denied, the **Monitors** page in Settings shows the same setup hint.

- **Tray icon:** uses `StatusNotifierItem` over D-Bus, which works out of the box with Ubuntu's
  default `ubuntu-appindicators` extension.
- **Location:** **Use my location** queries GeoClue2 over D-Bus when Location Services are enabled
  in Ubuntu Settings.
- **Full-screen dimming:** works on X11 sessions. GNOME on Wayland does not expose other apps'
  full-screen windows to clients, so full-screen dimming stays inactive there and notes why in
  Settings.
- **Autostart:** **Start at sign-in** writes `~/.config/autostart/monitorcomfort.desktop`.

## Build and test

Requires the Rust toolchain pinned in `rust-toolchain.toml` (`rustup` installs it automatically).
On Ubuntu/Debian, install the development headers first:

```bash
sudo apt-get install -y pkg-config libclang-dev libv4l-dev libdbus-1-dev \
  libxkbcommon-dev libfontconfig1-dev libx11-dev libxcb1-dev \
  libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libwayland-dev
```

Build, lint and test:

```bash
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo build --release --locked
```

## Run

```bash
cargo run --release --locked
```

On first start the settings window opens with Stockholm as the location; change it there if
needed, then close the window. The app keeps running in the tray. (**Use my location** needs
Windows Location Services or GeoClue2 on Linux, which some managed systems disable.)

CLI options:

- `--settings` — open the settings window connected to the running tray app
- `--restore` — restore saved original monitor settings and exit
- `--measure-light` — take one camera light reading and log it (close the tray app first)
- `--probe-light` — probe camera exposure/gain response and log it (close the tray app first)
- `--calibrate-light <0-100> [--dim]` — calibrate the bright or dim level from the CLI
- `-V`, `--version` — print the version
- `-h`, `--help` — print usage

## Install

Download `MonitorComfort-<version>-win-x64.exe` (Windows) or
`MonitorComfort-<version>-linux-x64` (Linux) from the
[latest release](https://github.com/gravenuance/MonitorComfort/releases/latest), put it anywhere
permanent and run it (`chmod +x MonitorComfort-<version>-linux-x64` on Linux). Turning on
**Start with Windows** / **Start on sign-in** in settings registers that copy to start at sign-in.

The Windows executable is unsigned, so Windows SmartScreen may warn on first launch (**More info**
→ **Run anyway**). Before running a downloaded binary, compare its checksum with the `.sha256`
file next to it in the release, or verify its build provenance with the GitHub CLI:

```powershell
(Get-FileHash .\MonitorComfort-0.7.0-win-x64.exe -Algorithm SHA256).Hash
gh attestation verify .\MonitorComfort-0.7.0-win-x64.exe --repo gravenuance/MonitorComfort
```

```bash
sha256sum -c MonitorComfort-0.7.0-linux-x64.sha256
gh attestation verify ./MonitorComfort-0.7.0-linux-x64 --repo gravenuance/MonitorComfort
```

To build the executable yourself instead:

```bash
cargo build --release --locked
# Output: target/release/MonitorComfort.exe (Windows) or target/release/MonitorComfort (Linux)
```

## Files

| What | Windows | Linux |
|---|---|---|
| Settings | `%APPDATA%\MonitorComfort\settings.json` | `$XDG_CONFIG_HOME/MonitorComfort/settings.json` (`~/.config/...`) |
| Monitors' original settings | `%APPDATA%\MonitorComfort\original-monitor-settings.json` | `$XDG_CONFIG_HOME/MonitorComfort/original-monitor-settings.json` |
| Last settings page | `%APPDATA%\MonitorComfort\ui-state.json` | `$XDG_CONFIG_HOME/MonitorComfort/ui-state.json` |
| Single-instance lock | `%APPDATA%\MonitorComfort\instance.lock` | `$XDG_CONFIG_HOME/MonitorComfort/instance.lock` |
| Log (10 MB × 5) | `%LOCALAPPDATA%\MonitorComfort\logs\monitorcomfort.log` | `$XDG_CACHE_HOME/MonitorComfort/logs/monitorcomfort.log` (`~/.cache/...`) |

Set `MONITORCOMFORT_LOG_LEVEL=Debug` to log every value written. Set `MONITORCOMFORT_CACHE_DIR` to
an absolute folder to keep logs in `logs/monitorcomfort.log` inside it; unset, empty, relative or
uncreatable values fall back to the default cache folder with a warning in the log.

## Licence

Source code is licensed under MIT; see `LICENSE`. Pre-built binaries (and binaries compiled from
source) link against Slint under GPL-3.0-only and are distributed under GPLv3.
