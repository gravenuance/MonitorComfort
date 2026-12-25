use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Where the app keeps its files, decided from plain paths so it can be tested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLocations {
    /// Fixed in the user's config/roaming directory.
    pub settings_directory: PathBuf,
    /// Rebuildable; `MONITORCOMFORT_CACHE_DIR` can move it.
    pub log_directory: PathBuf,
    /// Where logs go without the variable.
    pub default_log_directory: PathBuf,
    /// In the settings folder, never the log folder, so no setting can make two instances disagree.
    pub instance_lock_file: PathBuf,
    /// Set when the variable held a value that cannot be used and the default applies.
    pub warning: Option<String>,
}

impl StorageLocations {
    pub const CACHE_DIR_VARIABLE: &'static str = "MONITORCOMFORT_CACHE_DIR";
    const FOLDER_NAME: &'static str = "MonitorComfort";

    /// Resolves the current user's folders without creating them (used by `--help`).
    pub fn resolve_for_current_user() -> Result<Self, std::io::Error> {
        let (settings_root, cache_root) = current_user_roots()?;
        let cache_override = env::var(Self::CACHE_DIR_VARIABLE).ok();
        Ok(Self::resolve(
            &settings_root,
            &cache_root,
            cache_override.as_deref(),
        ))
    }

    /// The current user's folders, created, honouring `MONITORCOMFORT_CACHE_DIR`.
    pub fn for_current_user() -> Result<Self, std::io::Error> {
        Self::resolve_for_current_user()?.create_directories()
    }

    pub fn resolve(
        settings_root: impl AsRef<Path>,
        cache_root: impl AsRef<Path>,
        cache_directory: Option<&str>,
    ) -> Self {
        let settings = settings_root.as_ref().join(Self::FOLDER_NAME);
        let default_logs = cache_root.as_ref().join(Self::FOLDER_NAME).join("logs");
        let lock_file = settings.join("instance.lock");

        let Some(raw) = cache_directory.filter(|s| !s.trim().is_empty()) else {
            return Self {
                settings_directory: settings,
                log_directory: default_logs.clone(),
                default_log_directory: default_logs,
                instance_lock_file: lock_file,
                warning: None,
            };
        };

        let override_path = Path::new(raw);
        if !override_path.is_absolute() {
            return Self {
                settings_directory: settings,
                log_directory: default_logs.clone(),
                default_log_directory: default_logs.clone(),
                instance_lock_file: lock_file,
                warning: Some(format!(
                    "{} is '{raw}', which is not an absolute path; using {} instead.",
                    Self::CACHE_DIR_VARIABLE,
                    default_logs.display()
                )),
            };
        }

        Self {
            settings_directory: settings,
            log_directory: override_path.join("logs"),
            default_log_directory: default_logs,
            instance_lock_file: lock_file,
            warning: None,
        }
    }

    /// Creates the folders. A log folder that cannot be created falls back to the default,
    /// so a bad override never stops the tray app from starting.
    pub fn create_directories(mut self) -> Result<Self, std::io::Error> {
        create_private_dir_all(&self.settings_directory)?;
        if let Err(err) = create_private_dir_all(&self.log_directory) {
            if self.log_directory == self.default_log_directory {
                return Err(err);
            }
            create_private_dir_all(&self.default_log_directory)?;
            let failed = self.log_directory.display().to_string();
            self.log_directory = self.default_log_directory.clone();
            self.warning = Some(format!(
                "{} points at '{failed}', which cannot be created ({err}); using {} instead.",
                Self::CACHE_DIR_VARIABLE,
                self.default_log_directory.display()
            ));
        }
        Ok(self)
    }
}

/// Creates a directory (and any parents) restricted to the current user (`0700`) on Unix.
pub fn create_private_dir_all(path: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if let Ok(meta) = fs::symlink_metadata(path) {
            if !meta.file_type().is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("refusing to chmod non-directory {}", path.display()),
                ));
            }
        } else {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(path)?;
        }

        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("refusing to chmod non-directory {}", path.display()),
            ));
        }
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

#[cfg(windows)]
fn current_user_roots() -> Result<(PathBuf, PathBuf), std::io::Error> {
    let roaming = env::var_os("APPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "APPDATA is not set"))?;
    let local = env::var_os("LOCALAPPDATA").map_or_else(|| roaming.clone(), PathBuf::from);
    Ok((roaming, local))
}

#[cfg(not(windows))]
fn current_user_roots() -> Result<(PathBuf, PathBuf), std::io::Error> {
    let home = env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set"))?;
    let config = env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let cache = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".cache"));
    Ok((config, cache))
}
