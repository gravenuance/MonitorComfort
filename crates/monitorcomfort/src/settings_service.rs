use std::sync::{Arc, Mutex};
use std::time::Duration;

use monitorcomfort_core::settings::{ComfortSettings, VersionedJsonFile};
use tokio::sync::{Notify, watch};
use tracing::{error, warn};

const SAVE_DELAY: Duration = Duration::from_millis(500);

struct SettingsState {
    current: ComfortSettings,
    dirty: bool,
}

/// Current settings shared by the controller, ambient service, and IPC layer.
///
/// Updates apply immediately in memory and coalesce disk writes over a 500 ms debounce window.
pub struct SettingsService {
    file: VersionedJsonFile<ComfortSettings>,
    state: Mutex<SettingsState>,
    save_gate: Mutex<()>,
    is_first_run: bool,
    save_delay: Duration,
    changed_tx: watch::Sender<u64>,
    save_notify: Notify,
}

impl SettingsService {
    pub fn new(file: VersionedJsonFile<ComfortSettings>) -> Arc<Self> {
        Self::with_save_delay(file, SAVE_DELAY)
    }

    pub fn with_save_delay(
        file: VersionedJsonFile<ComfortSettings>,
        save_delay: Duration,
    ) -> Arc<Self> {
        let loaded = file.load();
        if let Some(problem) = &loaded.problem {
            warn!(problem = %problem, "Settings loaded with warning");
        }

        let (normalized, corrections) = loaded.value.normalize();
        for correction in &corrections {
            warn!(correction = %correction, "Settings corrected");
        }

        let is_first_run = !loaded.existed;
        let dirty = is_first_run || loaded.migrated;
        let (changed_tx, _) = watch::channel(0_u64);

        let service = Arc::new(Self {
            file,
            state: Mutex::new(SettingsState {
                current: normalized,
                dirty,
            }),
            save_gate: Mutex::new(()),
            is_first_run,
            save_delay,
            changed_tx,
            save_notify: Notify::new(),
        });

        // Save defaults or upgraded files right away so the next start is clean.
        service.flush();
        service
    }

    pub const fn is_first_run(&self) -> bool {
        self.is_first_run
    }

    pub fn current(&self) -> ComfortSettings {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.current.clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed_tx.subscribe()
    }

    /// Updates settings in memory. Returns `true` if the value changed.
    pub fn update<F>(&self, change: F) -> bool
    where
        F: FnOnce(&ComfortSettings) -> ComfortSettings,
    {
        let changed = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let next = change(&guard.current);
            let (normalized, _) = next.normalize();
            if normalized == guard.current {
                false
            } else {
                guard.current = normalized;
                guard.dirty = true;
                true
            }
        };

        if changed {
            let next_gen = self.changed_tx.borrow().wrapping_add(1);
            self.changed_tx.send_replace(next_gen);
            self.save_notify.notify_one();
        }
        changed
    }

    /// Persists pending changes immediately if dirty.
    pub fn flush(&self) {
        let _save_lock = self
            .save_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let snapshot = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !guard.dirty {
                return;
            }
            guard.dirty = false;
            guard.current.clone()
        };

        if let Err(err) = self.file.save(&snapshot) {
            error!(path = %self.file.path().display(), error = %err, "Could not save settings");
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.dirty = true;
        }
    }

    /// Spawns the background debounced-save task until `shutdown` signals `true`.
    pub fn spawn_saver(
        self: &Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        let service = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = service.save_notify.notified() => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        continue;
                    }
                }

                // Reset debounce deadline whenever another update arrives during the window.
                loop {
                    tokio::select! {
                        () = tokio::time::sleep(service.save_delay) => {
                            service.flush();
                            break;
                        }
                        () = service.save_notify.notified() => {}
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                service.flush();
                                return;
                            }
                        }
                    }
                }
            }
            service.flush();
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monitorcomfort_core::settings::SettingsFiles;

    #[test]
    fn first_run_creates_settings_file_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = SettingsFiles::settings(dir.path());
        let path = file.path().to_path_buf();
        let svc = SettingsService::new(file);

        assert!(svc.is_first_run());
        assert!(path.exists());
    }

    #[tokio::test]
    async fn debounced_saver_coalesces_rapid_updates_and_flushes_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let svc = SettingsService::with_save_delay(
            SettingsFiles::settings(dir.path()),
            Duration::from_millis(60),
        );
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = svc.spawn_saver(shutdown_rx);

        let rx = svc.subscribe();
        for brightness in [50, 55, 60, 65] {
            assert!(svc.update(|s| {
                let mut next = s.clone();
                next.day.brightness = brightness;
                next
            }));
        }
        // No-op update should return false.
        assert!(!svc.update(Clone::clone));
        assert!(rx.has_changed().expect("watch open"));

        // Shut down before debounce elapses; final flush must still persist 65.
        let _ = shutdown_tx.send(true);
        handle.await.expect("saver task joined");

        let reloaded = SettingsFiles::settings(dir.path()).load().value;
        assert_eq!(reloaded.day.brightness, 65);
    }
}
