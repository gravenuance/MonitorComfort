use std::sync::{Arc, Mutex};

use ksni::blocking::TrayMethods;
use ksni::menu::StandardItem;
use ksni::{Icon, MenuItem, ToolTip, Tray};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::controller::{ComfortStatus, ControllerState, describe_status};
use crate::icon;
use crate::platform::{TrayController, TrayEvent};

struct LinuxTrayState {
    tx: mpsc::UnboundedSender<TrayEvent>,
    status_text: String,
    tooltip: String,
    paused: bool,
    active_icon: Icon,
    paused_icon: Icon,
}

impl LinuxTrayState {
    fn new(tx: mpsc::UnboundedSender<TrayEvent>) -> Self {
        let active_rgba = icon::render_app_icon(32, false);
        let paused_rgba = icon::render_app_icon(32, true);
        Self {
            tx,
            status_text: "Starting…".to_owned(),
            tooltip: "MonitorComfort".to_owned(),
            paused: false,
            active_icon: Icon {
                width: active_rgba.width as i32,
                height: active_rgba.height as i32,
                data: active_rgba.to_argb32(),
            },
            paused_icon: Icon {
                width: paused_rgba.width as i32,
                height: paused_rgba.height as i32,
                data: paused_rgba.to_argb32(),
            },
        }
    }
}

impl Tray for LinuxTrayState {
    fn id(&self) -> String {
        "monitorcomfort".to_owned()
    }

    fn title(&self) -> String {
        "MonitorComfort".to_owned()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        let pixmap = if self.paused {
            self.paused_icon.clone()
        } else {
            self.active_icon.clone()
        };
        vec![pixmap]
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            title: "MonitorComfort".to_owned(),
            description: self.tooltip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        let _ = self.tx.send(TrayEvent::OpenSettings);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let pause_item = if self.paused {
            StandardItem {
                label: "Resume".to_owned(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayEvent::Resume);
                }),
                ..Default::default()
            }
        } else {
            StandardItem {
                label: "Pause for 1 hour".to_owned(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayEvent::PauseOneHour);
                }),
                ..Default::default()
            }
        };

        vec![
            StandardItem {
                label: self.status_text.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Settings…".to_owned(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayEvent::OpenSettings);
                }),
                ..Default::default()
            }
            .into(),
            pause_item.into(),
            StandardItem {
                label: "Restore monitor settings".to_owned(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayEvent::RestoreOriginals);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".to_owned(),
                activate: Box::new(|this: &mut Self, _| {
                    let _ = this.tx.send(TrayEvent::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn tray_unavailable(&self, reason: ksni::Error) -> bool {
        debug!(error = %reason, "StatusNotifierItem watcher currently unavailable; waiting");
        true
    }
}

/// Native Linux `StatusNotifierItem` tray controller backed by `ksni`.
pub struct LinuxTray {
    handle: Mutex<Option<ksni::blocking::Handle<LinuxTrayState>>>,
}

impl LinuxTray {
    pub fn start() -> (Arc<Self>, mpsc::UnboundedReceiver<TrayEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let state = LinuxTrayState::new(tx);
        let handle = match state.assume_sni_available(true).spawn() {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!(
                    error = %err,
                    "Could not register Linux StatusNotifierItem tray icon; continuing headless"
                );
                None
            }
        };
        (
            Arc::new(Self {
                handle: Mutex::new(handle),
            }),
            rx,
        )
    }
}

impl TrayController for LinuxTray {
    fn update(&self, status: &ComfortStatus) {
        let guard = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(handle) = guard.as_ref() else {
            return;
        };

        let status_text = describe_status(status);
        let tooltip = format!("MonitorComfort — {status_text}");
        let paused = status.state == ControllerState::Paused;
        let _ = handle.update(move |tray| {
            tray.status_text = status_text;
            tray.tooltip = tooltip;
            tray.paused = paused;
        });
    }

    fn shutdown(&self) {
        let handle = self
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            handle.shutdown().wait();
        }
    }
}
