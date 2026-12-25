#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::process::ExitCode;

use monitorcomfort::cli::{self, CliCommand, EXIT_SUCCESS};
use monitorcomfort_core::storage::StorageLocations;

fn main() -> ExitCode {
    let paths = StorageLocations::for_current_user();
    let command = match cli::parse_args(std::env::args().skip(1)) {
        Ok(cmd) => cmd,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(err.exit_code as u8);
        }
    };

    match command {
        CliCommand::Help => {
            let (settings_dir, log_dir) = match &paths {
                Ok(p) => (
                    p.settings_directory.to_string_lossy().into_owned(),
                    p.log_directory.to_string_lossy().into_owned(),
                ),
                Err(_) => ("<unavailable>".to_owned(), "<unavailable>".to_owned()),
            };
            print!("{}", cli::help_text(&settings_dir, &log_dir));
            ExitCode::from(EXIT_SUCCESS as u8)
        }
        CliCommand::Version => {
            println!("{}", cli::version_text());
            ExitCode::from(EXIT_SUCCESS as u8)
        }
        _ => {
            eprintln!("MonitorComfort platform runtime is wired in Steps 4-6.");
            ExitCode::from(EXIT_SUCCESS as u8)
        }
    }
}
