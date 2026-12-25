use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use chrono::Local;
use monitorcomfort_core::storage::{StorageLocations, create_private_dir_all};
use tracing::Level;
use tracing_subscriber::fmt::MakeWriter;

pub const LOG_LEVEL_VAR: &str = "MONITORCOMFORT_LOG_LEVEL";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

const DEFAULT_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_RETAINED_FILES: usize = 5;

static GLOBAL_LOG_WRITER: OnceLock<Arc<RotatingFileWriter>> = OnceLock::new();

/// Size-rotated log writer keeping `retained_files` files of up to `max_bytes` each.
pub struct RotatingFileWriter {
    base_path: PathBuf,
    max_bytes: u64,
    retained_files: usize,
    also_stderr: bool,
    state: Mutex<WriterState>,
}

struct WriterState {
    file: Option<File>,
    current_bytes: u64,
}

impl RotatingFileWriter {
    pub fn new(
        base_path: PathBuf,
        max_bytes: u64,
        retained_files: usize,
        also_stderr: bool,
    ) -> io::Result<Self> {
        if let Some(parent) = base_path.parent() {
            create_private_dir_all(parent)?;
        }
        let file = open_private_file(&base_path, true, false)?;
        let current_bytes = file.metadata().map_or(0, |m| m.len());
        Ok(Self {
            base_path,
            max_bytes: max_bytes.max(1),
            retained_files: retained_files.max(1),
            also_stderr,
            state: Mutex::new(WriterState {
                file: Some(file),
                current_bytes,
            }),
        })
    }

    pub fn write_bytes(&self, bytes: &[u8]) -> io::Result<()> {
        if self.also_stderr {
            let _ = io::stderr().write_all(bytes);
        }

        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.current_bytes > 0
            && guard.current_bytes.saturating_add(bytes.len() as u64) > self.max_bytes
        {
            self.rotate_locked(&mut guard)?;
        }

        if guard.file.is_none() {
            let file = open_private_file(&self.base_path, true, false)?;
            guard.current_bytes = file.metadata().map_or(0, |m| m.len());
            guard.file = Some(file);
        }

        if let Some(file) = guard.file.as_mut() {
            file.write_all(bytes)?;
            file.flush()?;
            guard.current_bytes = guard.current_bytes.saturating_add(bytes.len() as u64);
        }
        Ok(())
    }

    pub fn flush(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
        }
    }

    fn rotate_locked(&self, guard: &mut WriterState) -> io::Result<()> {
        if let Some(mut file) = guard.file.take() {
            let _ = file.flush();
        }

        if self.retained_files > 1 {
            let oldest = rotated_path(&self.base_path, self.retained_files - 1);
            let _ = fs::remove_file(&oldest);

            for index in (1..self.retained_files - 1).rev() {
                let from = rotated_path(&self.base_path, index);
                let to = rotated_path(&self.base_path, index + 1);
                if from.exists() {
                    let _ = fs::rename(&from, &to);
                }
            }

            if self.base_path.exists() {
                let first_backup = rotated_path(&self.base_path, 1);
                let _ = fs::rename(&self.base_path, &first_backup);
            }
        } else if self.base_path.exists() {
            let _ = fs::remove_file(&self.base_path);
        }

        let fresh = open_private_file(&self.base_path, false, true)?;
        guard.file = Some(fresh);
        guard.current_bytes = 0;
        Ok(())
    }
}

fn open_private_file(path: &Path, append: bool, truncate: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true);
    if append {
        opts.append(true);
    } else {
        opts.write(true).truncate(truncate);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        #[cfg(target_os = "linux")]
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn rotated_path(base: &Path, index: usize) -> PathBuf {
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("monitorcomfort");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("log");
    base.with_file_name(format!("{stem}.{index}.{ext}"))
}

#[derive(Clone)]
struct SharedWriter(Arc<RotatingFileWriter>);

struct WriterHandle(Arc<RotatingFileWriter>);

impl Write for WriterHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write_bytes(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush();
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for SharedWriter {
    type Writer = WriterHandle;

    fn make_writer(&'a self) -> Self::Writer {
        WriterHandle(Arc::clone(&self.0))
    }
}

pub struct LogGuard {
    writer: Arc<RotatingFileWriter>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        self.writer.flush();
    }
}

/// Parses `MONITORCOMFORT_LOG_LEVEL` (case-insensitive, matching both Serilog and Rust names).
pub fn parse_log_level(value: Option<&str>) -> Level {
    match value.map_or("", str::trim).to_ascii_lowercase().as_str() {
        "trace" | "verbose" => Level::TRACE,
        "debug" => Level::DEBUG,
        "warn" | "warning" => Level::WARN,
        "error" | "fatal" | "critical" => Level::ERROR,
        _ => Level::INFO,
    }
}

/// Initializes rotating file logging (`10 MB × 5`) and installs a panic hook that flushes the log.
pub fn init_logging(paths: &StorageLocations, also_stderr: bool) -> io::Result<LogGuard> {
    let level = parse_log_level(std::env::var(LOG_LEVEL_VAR).ok().as_deref());
    let log_path = paths.log_directory.join("monitorcomfort.log");
    let writer = Arc::new(RotatingFileWriter::new(
        log_path,
        DEFAULT_MAX_FILE_BYTES,
        DEFAULT_RETAINED_FILES,
        also_stderr,
    )?);

    let _ = GLOBAL_LOG_WRITER.set(Arc::clone(&writer));
    install_panic_hook();

    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_target(true)
        .with_writer(SharedWriter(Arc::clone(&writer)))
        .finish();

    let _ = tracing::subscriber::set_global_default(subscriber);
    Ok(LogGuard { writer })
}

fn install_panic_hook() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            let location = info.location().map_or_else(
                || "unknown location".to_owned(),
                |loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
            );
            let line = format!(
                "{} ERROR monitorcomfort::panic: Unhandled panic at {}: {}\n",
                Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z"),
                location,
                payload
            );
            if let Some(writer) = GLOBAL_LOG_WRITER.get() {
                let _ = writer.write_bytes(line.as_bytes());
                writer.flush();
            }
            previous(info);
        }));
    });
}

/// Holds an OS-level exclusive lock on a file so a second daemon instance can detect the first.
pub struct SingleInstanceGuard {
    _file: File,
}

impl SingleInstanceGuard {
    /// Returns `Ok(Some(guard))` if this process acquired the lock, or `Ok(None)` if another instance holds it.
    pub fn try_acquire(lock_file_path: &Path) -> io::Result<Option<Self>> {
        if let Some(parent) = lock_file_path.parent() {
            create_private_dir_all(parent)?;
        }
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
            #[cfg(target_os = "linux")]
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(lock_file_path)?;

        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(err)) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_log_levels_case_insensitively() {
        assert_eq!(parse_log_level(None), Level::INFO);
        assert_eq!(parse_log_level(Some("Debug")), Level::DEBUG);
        assert_eq!(parse_log_level(Some("VERBOSE")), Level::TRACE);
        assert_eq!(parse_log_level(Some("Warning")), Level::WARN);
        assert_eq!(parse_log_level(Some("Fatal")), Level::ERROR);
        assert_eq!(parse_log_level(Some("garbage")), Level::INFO);
    }

    #[test]
    fn rotating_writer_rotates_and_caps_retained_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("monitorcomfort.log");
        let writer = RotatingFileWriter::new(base.clone(), 64, 3, false).expect("writer");

        for i in 0..10 {
            let payload = format!("entry-{i:02}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n");
            writer.write_bytes(payload.as_bytes()).expect("write");
        }
        writer.flush();

        assert!(base.exists());
        assert!(dir.path().join("monitorcomfort.1.log").exists());
        assert!(dir.path().join("monitorcomfort.2.log").exists());
        assert!(!dir.path().join("monitorcomfort.3.log").exists());
    }

    #[test]
    fn single_instance_guard_blocks_second_holder_until_dropped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("instance.lock");

        let first = SingleInstanceGuard::try_acquire(&lock_path)
            .expect("first acquire")
            .expect("first should succeed");

        let second = SingleInstanceGuard::try_acquire(&lock_path).expect("second acquire");
        assert!(
            second.is_none(),
            "second lock must fail while first is held"
        );

        drop(first);

        let third = SingleInstanceGuard::try_acquire(&lock_path).expect("third acquire");
        assert!(
            third.is_some(),
            "lock must be acquirable again after guard drop"
        );
    }
}
