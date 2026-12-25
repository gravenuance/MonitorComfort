# 0007: Rewrite in Rust with Slint and add Linux support
**Status:** Accepted · **Date:** 2026-12-25

## Context
By 0.6.2 the .NET 10 / Avalonia build had grown to a ~134 MB self-contained executable and
roughly 50–90 MB of working-set memory while sitting idle in the tray. Most of that footprint came
from shipping the CLR and an always-loaded Avalonia UI stack for a settings window that is closed
almost all the time. The user also runs Ubuntu (default GNOME desktop on Wayland) and wanted
Linux support alongside Windows without maintaining two separate codebases.

## Options
- **Trim the .NET / Avalonia app further**: NativeAOT is not fully supported across Avalonia and
  WinRT, and Avalonia still holds GPU/UI resources in the resident process.
- **C++ with Win32 / GTK or Qt**: small binaries and low idle RAM, but managing cross-platform
  dependencies (DDC/CI, V4L2, D-Bus, SNI tray, JSON, async IPC) across MSVC and Linux toolchains
  adds build and maintenance friction.
- **Rust with a headless daemon/tray and an on-demand Slint `--settings` process**: single Cargo
  workspace (`monitorcomfort-core` + `monitorcomfort`), small native binary, low idle RAM because
  the UI lives in a short-lived subprocess connected over local IPC, and mature crates for both
  Windows (`windows`) and Linux (`i2cdev`, `v4l`, `zbus`, `ksni`, `x11rb`).

## Decision
Rewrite in-place in Rust (edition 2024, pinned toolchain in `rust-toolchain.toml`):

1. **Split daemon and settings UI across one binary.** Running `MonitorComfort` with no arguments
   starts only the headless daemon, native tray (`Shell_NotifyIconW` on Windows, `ksni`
   `StatusNotifierItem` on Linux), and local IPC server (named pipe on Windows, Unix domain socket
   on Linux). Opening Settings launches `MonitorComfort --settings`, which renders the UI with
   Slint (`backend-winit` + `renderer-software` + AccessKit accessibility) and releases all UI
   memory back to the OS when closed.
2. **Keep `monitorcomfort-core` platform-free.** Solar position, schedule blending, room-light
   curve, colour temperature, camera metering/smoothing, VCP diff/backoff, and versioned JSON
   persistence (`settings.json` v1–v3, `original-monitor-settings.json`, `ui-state.json`) remain
   pure Rust with no OS dependencies, keeping full compatibility with existing user files and
   CLI flags.
3. **Support Ubuntu Linux (GNOME Wayland and X11 fallback).** Monitors are controlled over
   `/dev/i2c-*` DDC/CI (`0x37`) with EDID reads from `/sys/class/drm`, webcams via V4L2, location
   via GeoClue2 D-Bus, sleep/display events via `login1` and Mutter D-Bus, idle time via Mutter
   `IdleMonitor` / freedesktop `ScreenSaver` / X11, and autostart via an XDG `.desktop` entry.
   Full-screen dimming works on Windows and X11; GNOME on Wayland does not expose foreign window
   geometry to clients, so the UI shows an explicit notice rather than guessing.
4. **Software renderer for Slint.** Forcing `renderer-software` avoids pulling in `skia-bindings`,
   `wgpu`, or `femtovg` and avoids allocating a GPU context for a static settings window.

## Consequences
- The release executable drops from ~134 MB to ~9 MB, and idle tray memory drops sharply because
  neither the CLR nor the Slint runtime is loaded while Settings is closed.
- Windows and Linux builds share one planning/settings core and run the same formatting, Clippy
  pedantic, and unit/integration test suite in CI.
- Source code remains under the MIT licence. Because Slint's open-source licence is GPL-3.0-only,
  compiled binaries linked against Slint are distributed under GPLv3 (noted in `LICENSE` and
  `README.md`).
- Linux users need read/write permission on `/dev/i2c-*` (normally the `i2c` group with `i2c-dev`
  loaded) for DDC/CI; the settings window surfaces the setup hint if access is denied.
