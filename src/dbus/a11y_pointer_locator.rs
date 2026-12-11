// SPDX-License-Identifier: GPL-3.0-only

//! `org.freedesktop.a11y.PointerLocator`: tells the screen reader which app is under the
//! pointer and where on its surface, so mouse review can read what the pointer is on.
//! The app is named by pid; AT-SPI hit-tests that app's windows at the surface-local point.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_channel::oneshot;
use smithay::{
    backend::input::Device,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point},
    wayland::compositor::{SubsurfaceCachedState, get_parent, with_states},
};
use tracing::debug;
use zbus::{
    message::Header,
    names::UniqueName,
    object_server::SignalEmitter,
    zvariant::{OwnedValue, Value},
};

use super::{a11y_keyboard_monitor::ALLOWED_NAMES, name_owners::NameOwners};
use crate::{
    shell::focus::target::PointerFocusTarget,
    state::State,
    utils::prelude::{Global, PointExt, PointGlobalExt, SeatExt},
};

pub const PATH: &str = "/org/freedesktop/a11y/Manager";

/// The app under the pointer, and the pointer's place on the app's surface, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerTarget {
    pub pid: i32,
    pub x: f64,
    pub y: f64,
}

/// Answers a query with what is under the pointer now, or `None` when no app's surface is.
pub type Locate = Box<dyn Fn(oneshot::Sender<Option<PointerTarget>>) + Send + Sync>;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop")]
pub enum A11yError {
    #[zbus(error)]
    ZBus(zbus::Error),
    #[zbus(name = "a11y.UnknownToplevel")]
    UnknownToplevel(String),
    #[zbus(name = "DBus.Error.AccessDenied")]
    AccessDenied(String),
}

/// Callers that asked where the pointer is and get one `PointerPositionChanged` at its next move.
#[derive(Debug, Clone, Default)]
pub struct Requesters {
    names: Arc<Mutex<HashSet<UniqueName<'static>>>>,
    // Read on every pointer move, so a session without a screen reader skips the lock.
    waiting: Arc<AtomicBool>,
}

impl Requesters {
    fn add(&self, name: &UniqueName<'_>) {
        self.names.lock().unwrap().insert(name.to_owned());
        self.waiting.store(true, Ordering::Release);
    }

    pub fn waiting(&self) -> bool {
        self.waiting.load(Ordering::Acquire)
    }

    /// The callers to tell about this move; each is told once until it asks again.
    pub fn take(&self) -> Vec<UniqueName<'static>> {
        if !self.waiting() {
            return Vec::new();
        }
        let mut names = self.names.lock().unwrap();
        self.waiting.store(false, Ordering::Release);
        names.drain().collect()
    }

    fn retain(&self, keep: impl Fn(&UniqueName<'static>) -> bool) {
        let mut names = self.names.lock().unwrap();
        names.retain(|name| keep(name));
        self.waiting.store(!names.is_empty(), Ordering::Release);
    }
}

/// Uinput devices (a stream's virtual pads and pointers) sit under this sysfs path.
fn is_virtual(syspath: Option<&Path>) -> bool {
    syspath.is_some_and(|path| path.starts_with("/sys/devices/virtual"))
}

/// Sends `PointerPositionChanged` to each of `names` alone.
pub async fn emit_moved(conn: zbus::Connection, names: Vec<UniqueName<'static>>) {
    for name in names {
        let Ok(emitter) = SignalEmitter::new(&conn, PATH) else {
            return;
        };
        let emitter = emitter.set_destination(name.into());
        let _ = PointerLocator::pointer_position_changed(&emitter).await;
    }
}

#[derive(Debug)]
pub struct A11yPointerLocatorState {
    executor: calloop::futures::Scheduler<()>,
    requesters: Requesters,
    conn: zbus::Connection,
    name_owners: NameOwners,
}

impl A11yPointerLocatorState {
    pub async fn new(
        conn: &zbus::Connection,
        name_owners: &NameOwners,
        executor: &calloop::futures::Scheduler<()>,
        locate: Locate,
    ) -> zbus::Result<Self> {
        let requesters = Requesters::default();
        let locator = PointerLocator {
            requesters: requesters.clone(),
            name_owners: name_owners.clone(),
            locate,
        };
        conn.object_server().at(PATH, locator).await?;
        Ok(Self {
            executor: executor.clone(),
            requesters,
            conn: conn.clone(),
            name_owners: name_owners.clone(),
        })
    }

    /// Whether a move is announced: only once the screen reader asked where the pointer is,
    /// and never for a virtual device, whose syspath is read only then.
    pub fn announces(&self, syspath: impl FnOnce() -> Option<PathBuf>) -> bool {
        self.requesters.waiting() && !is_virtual(syspath().as_deref())
    }

    /// The pointer moved: tells each caller that asked since its last move.
    pub fn pointer_moved(&self) {
        let names = self.requesters.take();
        if names.is_empty() {
            return;
        }
        let _ = self.executor.schedule(emit_moved(self.conn.clone(), names));
    }

    /// Forgets callers that left the bus or gave up the screen reader's name.
    pub fn refresh(&mut self) {
        self.requesters
            .retain(|name| self.name_owners.check_owner_no_poll(name, ALLOWED_NAMES));
    }
}

pub struct PointerLocator {
    pub requesters: Requesters,
    pub name_owners: NameOwners,
    pub locate: Locate,
}

#[zbus::interface(name = "org.freedesktop.a11y.PointerLocator")]
impl PointerLocator {
    async fn query_pointer(
        &self,
        #[zbus(header)] header: Header<'_>,
    ) -> Result<(HashMap<String, OwnedValue>, f64, f64), A11yError> {
        let Some(sender) = header.sender() else {
            return Err(denied());
        };
        // Only the screen reader may follow the pointer, as only it may watch the keyboard.
        if !self.name_owners.check_owner(sender, ALLOWED_NAMES).await {
            return Err(denied());
        }
        self.requesters.add(sender);

        let (reply, answer) = oneshot::channel();
        (self.locate)(reply);
        let Some(target) = answer.await.ok().flatten() else {
            return Err(A11yError::UnknownToplevel(
                "No app's surface is under the pointer".into(),
            ));
        };
        debug!(?target, "pointer queried by {}", sender);
        let pid = OwnedValue::try_from(Value::from(target.pid)).map_err(zbus::Error::from)?;
        let data = HashMap::from([("pid".to_owned(), pid)]);
        Ok((data, target.x, target.y))
    }

    #[zbus(signal)]
    async fn pointer_position_changed(ctx: &SignalEmitter<'_>) -> zbus::Result<()>;
}

fn denied() -> A11yError {
    A11yError::AccessDenied("Access denied".into())
}

/// Moves `origin`, the place of `surface`, to the place of the surface its subsurface tree
/// hangs from: apps lay their accessibility tree out on that one.
fn root_of(
    mut surface: WlSurface,
    mut origin: Point<f64, Global>,
) -> (WlSurface, Point<f64, Global>) {
    while let Some(parent) = get_parent(&surface) {
        let offset: Point<i32, Logical> = with_states(&surface, |states| {
            states
                .cached_state
                .get::<SubsurfaceCachedState>()
                .current()
                .location
        });
        origin -= offset.to_f64().as_global();
        surface = parent;
    }
    (surface, origin)
}

impl State {
    /// Tells a listening screen reader that `device`, a person's pointer, moved.
    pub fn a11y_pointer_moved(&self, device: &impl Device) {
        if let Some(locator) = self.common.dbus_state.a11y_pointer_locator()
            && locator.announces(|| device.syspath())
        {
            locator.pointer_moved();
        }
    }

    /// The app under the pointer and the pointer's place on its surface.
    pub fn a11y_pointer_target(&self) -> Option<PointerTarget> {
        let shell = self.common.shell.read();
        let seat = shell.seats.last_active().clone();
        let position = seat.get_pointer()?.current_location().as_global();
        let output = seat.active_output();
        let (target, origin) = State::surface_under(position, &output, &shell)?;
        drop(shell);

        let (pid, origin) = match target {
            PointerFocusTarget::WlSurface { surface, .. } => {
                let (surface, origin) = root_of(surface, origin);
                let client = surface.client()?;
                let credentials = client.get_credentials(&self.common.display_handle).ok()?;
                (credentials.pid, origin)
            }
            PointerFocusTarget::X11Surface { surface, .. } => (surface.pid()? as i32, origin),
            // The compositor's own window frames and controls have no accessibility tree.
            _ => return None,
        };
        let relative = position.as_logical() - origin.as_logical();
        Some(PointerTarget {
            pid,
            x: relative.x,
            y: relative.y,
        })
    }
}

#[cfg(test)]
#[path = "a11y_pointer_locator_tests.rs"]
mod tests;
