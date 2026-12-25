use std::future::poll_fn;
use std::pin::Pin;
use std::thread;

use futures_core::Stream;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use zbus::message::Type as MessageType;
use zbus::{Connection, MatchRule, Message, MessageStream};

use crate::platform::{DisplayEvent, DisplayEventBackend};

/// Watches Linux D-Bus signals for suspend/resume (`login1`) and monitor layout changes (`Mutter`).
pub struct LinuxDisplayEvents;

impl LinuxDisplayEvents {
    pub fn new() -> Self {
        Self
    }
}

impl Default for LinuxDisplayEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayEventBackend for LinuxDisplayEvents {
    fn start(&self) -> mpsc::UnboundedReceiver<DisplayEvent> {
        let (tx, rx) = mpsc::unbounded_channel();
        let spawned = thread::Builder::new()
            .name("linux-display-events".to_owned())
            .spawn(move || run_event_loop(&tx));

        if let Err(err) = spawned {
            warn!(error = %err, "Could not start Linux display event thread");
        }
        rx
    }
}

fn run_event_loop(tx: &mpsc::UnboundedSender<DisplayEvent>) {
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            warn!(error = %err, "Could not create Tokio runtime for Linux display events");
            return;
        }
    };

    rt.block_on(watch_dbus_signals(tx));
}

async fn watch_dbus_signals(tx: &mpsc::UnboundedSender<DisplayEvent>) {
    let mut sleep_stream = connect_sleep_stream().await;
    let mut mutter_stream = connect_mutter_stream().await;

    if sleep_stream.is_none() && mutter_stream.is_none() {
        debug!("No Linux D-Bus display/sleep signal streams available");
        return;
    }

    loop {
        if tx.is_closed() {
            break;
        }

        match (&mut sleep_stream, &mut mutter_stream) {
            (Some(sleep), Some(mutter)) => {
                tokio::select! {
                    item = next_message(sleep) => {
                        if !handle_sleep_item(item, tx) {
                            sleep_stream = None;
                        }
                    }
                    item = next_message(mutter) => {
                        if !handle_mutter_item(item, tx) {
                            mutter_stream = None;
                        }
                    }
                }
            }
            (Some(sleep), None) => {
                let item = next_message(sleep).await;
                if !handle_sleep_item(item, tx) {
                    break;
                }
            }
            (None, Some(mutter)) => {
                let item = next_message(mutter).await;
                if !handle_mutter_item(item, tx) {
                    break;
                }
            }
            (None, None) => break,
        }
    }
}

async fn connect_sleep_stream() -> Option<MessageStream> {
    let conn = match Connection::system().await {
        Ok(conn) => conn,
        Err(err) => {
            debug!(error = %err, "System D-Bus unavailable for PrepareForSleep monitoring");
            return None;
        }
    };
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.freedesktop.login1.Manager")
        .member("PrepareForSleep")
        .path("/org/freedesktop/login1")
        .build()
        .ok()?;

    match MessageStream::for_match_rule(rule, &conn, None).await {
        Ok(stream) => Some(stream),
        Err(err) => {
            debug!(error = %err, "Could not subscribe to login1 PrepareForSleep");
            None
        }
    }
}

async fn connect_mutter_stream() -> Option<MessageStream> {
    let conn = match Connection::session().await {
        Ok(conn) => conn,
        Err(err) => {
            debug!(error = %err, "Session D-Bus unavailable for Mutter DisplayConfig monitoring");
            return None;
        }
    };
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface("org.gnome.Mutter.DisplayConfig")
        .member("MonitorsChanged")
        .path("/org/gnome/Mutter/DisplayConfig")
        .build()
        .ok()?;

    match MessageStream::for_match_rule(rule, &conn, None).await {
        Ok(stream) => Some(stream),
        Err(err) => {
            debug!(error = %err, "Could not subscribe to Mutter MonitorsChanged");
            None
        }
    }
}

fn handle_sleep_item(
    item: Option<zbus::Result<Message>>,
    tx: &mpsc::UnboundedSender<DisplayEvent>,
) -> bool {
    match item {
        Some(Ok(msg)) => {
            if let Ok(going_to_sleep) = msg.body().deserialize::<bool>() {
                let event = DisplayEvent::ConsoleDisplayChanged {
                    on: !going_to_sleep,
                };
                if tx.send(event).is_err() {
                    return false;
                }
            }
            true
        }
        Some(Err(err)) => {
            debug!(error = %err, "Error receiving PrepareForSleep D-Bus signal");
            true
        }
        None => false,
    }
}

fn handle_mutter_item(
    item: Option<zbus::Result<Message>>,
    tx: &mpsc::UnboundedSender<DisplayEvent>,
) -> bool {
    match item {
        Some(Ok(_)) => tx.send(DisplayEvent::TopologyMayHaveChanged).is_ok(),
        Some(Err(err)) => {
            debug!(error = %err, "Error receiving MonitorsChanged D-Bus signal");
            true
        }
        None => false,
    }
}

pub(crate) async fn next_message(stream: &mut MessageStream) -> Option<zbus::Result<Message>> {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await
}
