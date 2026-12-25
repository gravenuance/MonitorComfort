use std::fmt;

use monitorcomfort_core::ambient::CalibrationLevel;

pub const EXIT_SUCCESS: i32 = 0;
pub const EXIT_FAILURE: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliCommand {
    /// Start the background daemon and system tray icon.
    Daemon,
    /// Open the settings window connected to the running daemon over local IPC.
    Settings,
    /// Restore all monitors to their saved original settings and exit.
    Restore,
    /// Take one webcam ambient light reading and report it.
    MeasureLight,
    /// Probe the webcam exposure/gain response and log per-frame luma values.
    ProbeLight,
    /// Calibrate the webcam light meter at the given comfortable brightness (0-100).
    CalibrateLight {
        brightness: i32,
        level: CalibrationLevel,
    },
    /// Print CLI help and exit 0.
    Help,
    /// Print application version and exit 0.
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub message: String,
    pub exit_code: i32,
}

impl CliError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: EXIT_USAGE,
        }
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

/// Parses CLI arguments (excluding `argv[0]`).
pub fn parse_args<I, S>(args: I) -> Result<CliCommand, CliError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let items: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    if items.is_empty() {
        return Ok(CliCommand::Daemon);
    }

    let mut command: Option<CliCommand> = None;
    let mut dim = false;
    let mut i = 0;

    while i < items.len() {
        let arg = &items[i];
        if arg == "-V" {
            return Ok(CliCommand::Version);
        }
        let lower = arg.to_ascii_lowercase();
        match lower.as_str() {
            "-h" | "--help" => return Ok(CliCommand::Help),
            "--version" => return Ok(CliCommand::Version),
            "--settings" => set_command(&mut command, CliCommand::Settings)?,
            "--restore" => set_command(&mut command, CliCommand::Restore)?,
            "--measure-light" => set_command(&mut command, CliCommand::MeasureLight)?,
            "--probe-light" => set_command(&mut command, CliCommand::ProbeLight)?,
            "--dim" => dim = true,
            "--calibrate-light" => {
                let value_str = items.get(i + 1).ok_or_else(|| {
                    CliError::usage("--calibrate-light needs the comfortable brightness now, 0-100")
                })?;
                let brightness = value_str
                    .parse::<i32>()
                    .ok()
                    .filter(|&b| (0..=100).contains(&b));
                let Some(brightness) = brightness else {
                    return Err(CliError::usage(
                        "--calibrate-light needs the comfortable brightness now, 0-100",
                    ));
                };
                set_command(
                    &mut command,
                    CliCommand::CalibrateLight {
                        brightness,
                        level: CalibrationLevel::Bright,
                    },
                )?;
                i += 1;
            }
            _ => {
                return Err(CliError::usage(format!(
                    "unknown argument '{arg}'; run with --help for usage"
                )));
            }
        }
        i += 1;
    }

    match command {
        Some(CliCommand::CalibrateLight { brightness, .. }) => Ok(CliCommand::CalibrateLight {
            brightness,
            level: if dim {
                CalibrationLevel::Dim
            } else {
                CalibrationLevel::Bright
            },
        }),
        Some(other) if !dim => Ok(other),
        Some(_) | None => Err(CliError::usage(
            "--dim can only be used with --calibrate-light <0-100>",
        )),
    }
}

fn set_command(slot: &mut Option<CliCommand>, next: CliCommand) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::usage(
            "multiple mode flags given; pass only one command at a time",
        ));
    }
    *slot = Some(next);
    Ok(())
}

pub fn version_text() -> String {
    format!("MonitorComfort {}", env!("CARGO_PKG_VERSION"))
}

pub fn help_text(settings_dir: &str, log_dir: &str) -> String {
    format!(
        "\
MonitorComfort {version} — automatic monitor brightness and colour temperature via DDC/CI

Examples:
  MonitorComfort                       Start the background tray service
  MonitorComfort --settings            Open the settings window
  MonitorComfort --restore             Restore saved original monitor settings
  MonitorComfort --calibrate-light 65  Calibrate webcam light meter (bright room)
  MonitorComfort --calibrate-light 35 --dim
                                       Calibrate webcam light meter (dim room)

Options:
  --settings                       Open the settings UI connected to the running daemon
  --restore                        Restore original monitor values and exit
  --measure-light                  Take one webcam light reading and print/log it
  --probe-light                    Probe webcam exposure and gain response
  --calibrate-light <0-100>        Record current room light with comfortable brightness
  --dim                            Mark --calibrate-light as the dim-room point
  -V, --version                    Print version and exit
  -h, --help                       Print this help and exit

Environment variables:
  MONITORCOMFORT_LOG_LEVEL         Log level (trace, debug, info, warn, error; default: info)
  MONITORCOMFORT_CACHE_DIR         Override cache/log directory (must be an absolute path)

Paths:
  Settings directory: {settings_dir}
  Log directory:      {log_dir}

Exit codes:
  0  Success
  1  Runtime or hardware error
  2  Invalid arguments
",
        version = env!("CARGO_PKG_VERSION"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_args_runs_daemon() {
        assert_eq!(parse_args::<_, &str>([]), Ok(CliCommand::Daemon));
    }

    #[test]
    fn parses_all_single_flags_case_insensitively() {
        assert_eq!(parse_args(["--settings"]), Ok(CliCommand::Settings));
        assert_eq!(parse_args(["--RESTORE"]), Ok(CliCommand::Restore));
        assert_eq!(
            parse_args(["--Measure-Light"]),
            Ok(CliCommand::MeasureLight)
        );
        assert_eq!(parse_args(["--probe-light"]), Ok(CliCommand::ProbeLight));
        assert_eq!(parse_args(["-h"]), Ok(CliCommand::Help));
        assert_eq!(parse_args(["--help"]), Ok(CliCommand::Help));
        assert_eq!(parse_args(["-V"]), Ok(CliCommand::Version));
        assert_eq!(parse_args(["--version"]), Ok(CliCommand::Version));
    }

    #[test]
    fn parses_calibrate_light_bright_and_dim() {
        assert_eq!(
            parse_args(["--calibrate-light", "70"]),
            Ok(CliCommand::CalibrateLight {
                brightness: 70,
                level: CalibrationLevel::Bright,
            })
        );
        assert_eq!(
            parse_args(["--calibrate-light", "0", "--dim"]),
            Ok(CliCommand::CalibrateLight {
                brightness: 0,
                level: CalibrationLevel::Dim,
            })
        );
        assert_eq!(
            parse_args(["--dim", "--calibrate-light", "100"]),
            Ok(CliCommand::CalibrateLight {
                brightness: 100,
                level: CalibrationLevel::Dim,
            })
        );
    }

    #[test]
    fn rejects_invalid_arguments_with_usage_exit_code() {
        for bad in [
            vec!["--calibrate-light"],
            vec!["--calibrate-light", "-1"],
            vec!["--calibrate-light", "101"],
            vec!["--calibrate-light", "abc"],
            vec!["--dim"],
            vec!["--restore", "--dim"],
            vec!["--restore", "--settings"],
            vec!["--unknown"],
        ] {
            let err = parse_args(bad).expect_err("expected CLI usage error");
            assert_eq!(err.exit_code, EXIT_USAGE);
        }
    }
}
