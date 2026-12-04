// SPDX-License-Identifier: GPL-3.0-only

//! `inc.kora.Overview1`: lets the shell's command open the compositor's desktop
//! overview, the way its key does. Anyone in the session may, as with the key.

use std::sync::{Mutex, OnceLock};

use calloop::{LoopHandle, channel::Sender};
use futures_executor::ThreadPool;
use tracing::{debug, warn};

use crate::state::State;

pub const NAME: &str = "inc.kora.Overview1";
pub const PATH: &str = "/inc/kora/Overview1";

#[derive(Debug, Clone, Copy)]
pub enum Command {
    Toggle,
}

struct Interface {
    cmd: Mutex<Sender<Command>>,
}

#[zbus::interface(name = "inc.kora.Overview1")]
impl Interface {
    /// Opens the overview on the active screen, or closes it where it shows.
    fn toggle(&self) -> zbus::fdo::Result<()> {
        self.cmd
            .lock()
            .unwrap()
            .send(Command::Toggle)
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))
    }
}

/// Kept for the session: dropping it would give the name up.
static CONNECTION: OnceLock<zbus::Connection> = OnceLock::new();

pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool) {
    let (tx, rx) = calloop::channel::channel();
    if let Err(err) = handle.insert_source(rx, |event, _, state| {
        if let calloop::channel::Event::Msg(Command::Toggle) = event {
            state.toggle_overview();
        }
    }) {
        warn!(?err, "Failed to register the overview channel");
        return;
    }
    let interface = Interface {
        cmd: Mutex::new(tx),
    };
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
                let _ = CONNECTION.set(conn);
                debug!("Serving {NAME}");
            }
            Err(err) => warn!(?err, "Failed to serve {NAME}; no overview requests"),
        }
    });
}
