// SPDX-License-Identifier: GPL-3.0-only

//! `inc.kora.Overview1`: lets the shell's command open the compositor's desktop
//! overview, the way its key does, and set the windows aside to show the desktop. Anyone in
//! the session may, as with the key.

use std::sync::{Mutex, OnceLock};

use calloop::{LoopHandle, channel::Sender};
use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender};
use futures_executor::ThreadPool;
use futures_util::StreamExt;
use tracing::{debug, warn};

use crate::state::State;

pub const NAME: &str = "inc.kora.Overview1";
pub const PATH: &str = "/inc/kora/Overview1";

#[derive(Debug, Clone, Copy)]
pub enum Command {
    Toggle,
    ShowDesktop(bool),
}

/// What the bar's Show desktop control shows, for the active screen.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DesktopState {
    pub shown: bool,
    /// There are windows to set aside, or they already are.
    pub available: bool,
}

struct Interface {
    cmd: Mutex<Sender<Command>>,
}

impl Interface {
    fn send(&self, command: Command) -> zbus::fdo::Result<()> {
        self.cmd
            .lock()
            .unwrap()
            .send(command)
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))
    }
}

#[zbus::interface(name = "inc.kora.Overview1")]
impl Interface {
    /// Opens the overview on the active screen, or closes it where it shows.
    /// Sent when the overview's "Workspace settings" is chosen, naming the workspace.
    #[zbus(signal)]
    async fn settings_requested(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        workspace: &str,
    ) -> zbus::Result<()>;

    fn toggle(&self) -> zbus::fdo::Result<()> {
        self.send(Command::Toggle)
    }

    /// Sets the active screen's windows aside, or brings them back. Does nothing where
    /// `CanShowDesktop` is false.
    fn show_desktop(&self, show: bool) -> zbus::fdo::Result<()> {
        self.send(Command::ShowDesktop(show))
    }

    /// The active screen shows its desktop with the windows set aside.
    #[zbus(property)]
    fn desktop_shown(&self) -> bool {
        DESKTOP.lock().unwrap().shown
    }

    /// The active screen has windows to set aside, or they already are.
    #[zbus(property)]
    fn can_show_desktop(&self) -> bool {
        DESKTOP.lock().unwrap().available
    }
}

static DESKTOP: Mutex<DesktopState> = Mutex::new(DesktopState {
    shown: false,
    available: false,
});

/// Wakes the task that announces changes, so they leave in order.
static CHANGED: OnceLock<UnboundedSender<()>> = OnceLock::new();

/// Record what the bar should show, and announce it if it changed.
pub fn publish(state: DesktopState) {
    let mut current = DESKTOP.lock().unwrap();
    if *current == state {
        return;
    }
    *current = state;
    drop(current);
    if let Some(changed) = CHANGED.get() {
        let _ = changed.unbounded_send(());
    }
}

async fn announce(conn: &zbus::Connection, mut changes: UnboundedReceiver<()>) -> zbus::Result<()> {
    let interface = conn.object_server().interface::<_, Interface>(PATH).await?;
    let emitter = interface.signal_emitter();
    while changes.next().await.is_some() {
        let served = interface.get().await;
        served.desktop_shown_changed(emitter).await?;
        served.can_show_desktop_changed(emitter).await?;
    }
    Ok(())
}

/// Asks whoever shows workspace settings to open them for `workspace`.
pub fn request_settings(workspace: String) {
    let Some(conn) = CONNECTION.get().cloned() else {
        warn!("No session bus; workspace settings not asked for");
        return;
    };
    std::thread::spawn(move || {
        let sent = futures_executor::block_on(conn.emit_signal(
            None::<()>,
            PATH,
            NAME,
            "SettingsRequested",
            &(workspace,),
        ));
        if let Err(err) = sent {
            warn!(?err, "Failed to ask for workspace settings");
        }
    });
}

/// Kept for the session: dropping it would give the name up.
static CONNECTION: OnceLock<zbus::Connection> = OnceLock::new();

pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool) {
    let (tx, rx) = calloop::channel::channel();
    if let Err(err) = handle.insert_source(rx, |event, _, state| match event {
        calloop::channel::Event::Msg(Command::Toggle) => state.toggle_overview(),
        calloop::channel::Event::Msg(Command::ShowDesktop(show)) => state.show_desktop(show),
        calloop::channel::Event::Closed => {}
    }) {
        warn!(?err, "Failed to register the overview channel");
        return;
    }
    let interface = Interface {
        cmd: Mutex::new(tx),
    };
    let (changed, changes) = futures_channel::mpsc::unbounded();
    let _ = CHANGED.set(changed);
    executor.spawn_ok(async move {
        let served = async {
            let conn = zbus::connection::Builder::session()?
                .serve_at(PATH, interface)?
                .build()
                .await?;
            conn.request_name(NAME).await?;
            zbus::Result::Ok(conn)
        };
        match served.await {
            Ok(conn) => {
                let _ = CONNECTION.set(conn.clone());
                debug!("Serving {NAME}");
                if let Err(err) = announce(&conn, changes).await {
                    warn!(?err, "Show desktop changes are no longer announced");
                }
            }
            Err(err) => warn!(?err, "Failed to serve {NAME}; no overview requests"),
        }
    });
}
