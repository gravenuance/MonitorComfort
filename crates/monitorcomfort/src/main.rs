#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use monitorcomfort::cli::{self, CliCommand, EXIT_FAILURE, EXIT_SUCCESS};
use monitorcomfort::daemon::DaemonHost;
use monitorcomfort::diagnostics::{self, APP_VERSION, LOG_LEVEL_VAR, SingleInstanceGuard};
use monitorcomfort::ipc::{IpcClient, IpcEndpoint, IpcRequest};
use monitorcomfort::platform;
use monitorcomfort_core::storage::StorageLocations;
use tracing::{error, info, warn};

fn main() -> ExitCode {
    let command = match cli::parse_args(std::env::args().skip(1)) {
        Ok(cmd) => cmd,
        Err(err) => {
            attach_parent_console();
            eprintln!("error: {err}");
            return ExitCode::from(err.exit_code as u8);
        }
    };

    let paths = StorageLocations::for_current_user();

    match command {
        CliCommand::Help => {
            attach_parent_console();
            let (settings_dir, log_dir) = match &paths {
                Ok(p) => (
                    p.settings_directory.to_string_lossy().into_owned(),
                    p.log_directory.to_string_lossy().into_owned(),
                ),
                Err(_) => ("<unavailable>".to_owned(), "<unavailable>".to_owned()),
            };
            print!("{}", cli::help_text(&settings_dir, &log_dir));
            return ExitCode::from(EXIT_SUCCESS as u8);
        }
        CliCommand::Version => {
            attach_parent_console();
            println!("{}", cli::version_text());
            return ExitCode::from(EXIT_SUCCESS as u8);
        }
        _ => {}
    }

    let paths = match paths {
        Ok(p) => p,
        Err(err) => {
            attach_parent_console();
            eprintln!("MonitorComfort could not determine storage directories: {err}");
            return ExitCode::from(EXIT_FAILURE as u8);
        }
    };

    let is_cli_oneshot = matches!(
        command,
        CliCommand::Restore
            | CliCommand::MeasureLight
            | CliCommand::ProbeLight
            | CliCommand::CalibrateLight { .. }
    );
    if is_cli_oneshot {
        attach_parent_console();
    }

    let _log_guard = match diagnostics::init_logging(&paths, is_cli_oneshot) {
        Ok(guard) => Some(guard),
        Err(err) => {
            eprintln!("MonitorComfort could not initialize logging: {err}");
            None
        }
    };

    if let Some(warning) = &paths.warning {
        warn!(problem = %warning, "Storage path warning");
    }

    if command == CliCommand::Settings {
        return ExitCode::from(run_settings_command(&paths) as u8);
    }

    ExitCode::from(run_host_command(command, paths) as u8)
}

fn run_host_command(command: CliCommand, paths: StorageLocations) -> i32 {
    let instance_guard = match SingleInstanceGuard::try_acquire(&paths.instance_lock_file) {
        Ok(guard) => guard,
        Err(err) => {
            error!(error = %err, "Failed checking single-instance lock");
            return EXIT_FAILURE;
        }
    };

    let Some(_instance_guard) = instance_guard else {
        info!("Another MonitorComfort instance is running; exiting");
        return EXIT_SUCCESS;
    };

    info!(
        version = APP_VERSION,
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        settings_dir = %paths.settings_directory.display(),
        log_dir = %paths.log_directory.display(),
        log_level_var = LOG_LEVEL_VAR,
        "MonitorComfort starting"
    );

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(error = %err, "Could not start async runtime");
            return EXIT_FAILURE;
        }
    };

    let backends = platform::create_backends();
    let host = DaemonHost::new(paths, backends);

    let exit_code = runtime.block_on(async move {
        match command {
            CliCommand::Daemon => host.run_daemon().await,
            CliCommand::Restore => host.run_restore().await,
            CliCommand::MeasureLight => host.run_measure_light().await,
            CliCommand::ProbeLight => host.run_probe_light().await,
            CliCommand::CalibrateLight { brightness, level } => {
                host.run_calibrate_light(brightness, level).await
            }
            CliCommand::Settings | CliCommand::Help | CliCommand::Version => EXIT_SUCCESS,
        }
    });

    info!(exit_code, "MonitorComfort exited");
    exit_code
}

fn run_settings_command(paths: &StorageLocations) -> i32 {
    let endpoint = IpcEndpoint::for_storage(paths);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            error!(error = %err, "Could not start settings runtime");
            return EXIT_FAILURE;
        }
    };

    // Step 6 replaces this probe with the Slint settings window bound to `IpcClient`.
    runtime.block_on(async move {
        match IpcClient::connect(&endpoint).await {
            Ok(mut client) => match client.request(IpcRequest::Ping).await {
                Ok(_) => {
                    info!("Connected to MonitorComfort daemon over IPC (Slint UI wired in Step 6)");
                    EXIT_SUCCESS
                }
                Err(err) => {
                    error!(error = %err, "IPC ping to MonitorComfort daemon failed");
                    EXIT_FAILURE
                }
            },
            Err(err) => {
                warn!(error = %err, "MonitorComfort daemon is not running");
                EXIT_FAILURE
            }
        }
    })
}

/// Reattaches stdout/stderr to the parent terminal on Windows release builds (`windows_subsystem = "windows"`).
#[cfg(windows)]
fn attach_parent_console() {
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
    // SAFETY: `AttachConsole(ATTACH_PARENT_PROCESS)` is safe to call once at process start;
    // failure simply means there is no parent console (e.g. Explorer launch).
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
}

#[cfg(not(windows))]
fn attach_parent_console() {}
