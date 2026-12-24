// SPDX-License-Identifier: GPL-3.0-only

//! `inc.kora.StreamOutput1`: outputs that show on no screen, at a stream client's
//! size and rate. Each lives as long as the connection that asked for it.

use std::{
    collections::HashSet,
    os::fd::AsRawFd,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use calloop::{LoopHandle, channel::Sender};
use futures_channel::oneshot;
use futures_executor::ThreadPool;
use futures_util::StreamExt;
use tracing::{debug, info, warn};
use zbus::object_server::SignalEmitter;

use crate::{
    backend::virtual_output::StreamMode, shell::focus::stream_pointer::StreamPointerEvent,
    state::State,
};

pub const NAME: &str = "inc.kora.StreamOutput1";
pub const PATH: &str = "/inc/kora/StreamOutput1";
/// `KEY_MAX` of `input-event-codes.h`.
const MAX_KEY: u32 = 0x2ff;
/// What `Version` says, for a client that may meet an older compositor, which has no such
/// property. 2: `StreamOutputGameDrawn`. 3: `StreamOutputKey`. 4: the
/// `StreamOutputPointer` methods.
const VERSION: u32 = 4;
/// `BTN_LEFT` to `BTN_TASK` of `input-event-codes.h`: the buttons a mouse has.
const BUTTONS: std::ops::RangeInclusive<u32> = 0x110..=0x117;

pub enum Command {
    Create {
        mode: StreamMode,
        owner: String,
        reply: oneshot::Sender<String>,
    },
    Remove {
        name: String,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Place {
        name: String,
        unit: String,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    FrameInterval {
        name: String,
        interval_ns: u64,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    FrameLead {
        name: String,
        lead_ns: i64,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    LateFrame {
        name: String,
        on: bool,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Key {
        name: String,
        code: u32,
        pressed: bool,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Pointer {
        name: String,
        event: StreamPointerEvent,
        owner: String,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// The connection left the bus, so its outputs go too.
    Gone { owner: String },
}

/// Only what may drive game mode may add outputs: the same allow-list.
async fn allowed(sender: String) -> bool {
    let credentials = async {
        // Not the serving connection: a call on it from here would wait on itself.
        let conn = zbus::Connection::session().await.ok()?;
        let proxy = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
        let name = zbus::names::BusName::try_from(sender).ok()?;
        proxy.get_connection_credentials(name).await.ok()
    }
    .await;
    let Some(credentials) = credentials else {
        return false;
    };
    // Read through the pidfd when the bus gives one, so a reused pid cannot pass.
    let pid = match credentials.process_fd() {
        Some(fd) => std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))
            .ok()
            .and_then(|info| crate::dbus::game_mode::pid_in_fdinfo(&info)),
        None => credentials.process_id(),
    };
    pid.is_some_and(crate::dbus::game_mode::client_binary_allowed)
}

/// Wait until `owner` has left the bus.
pub(super) async fn owner_left(owner: &str) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let dbus = zbus::fdo::DBusProxy::new(&conn).await?;
    // Subscribed first, so leaving in between is not missed.
    let mut changes = dbus
        .receive_name_owner_changed_with_args(&[(0, owner)])
        .await?;
    if !dbus
        .name_has_owner(zbus::names::BusName::try_from(owner)?)
        .await?
    {
        return Ok(());
    }
    while let Some(change) = changes.next().await {
        if change.args().is_ok_and(|args| args.new_owner.is_none()) {
            break;
        }
    }
    Ok(())
}

struct Interface {
    cmd: Mutex<Sender<Command>>,
    executor: ThreadPool,
    watched: Mutex<HashSet<String>>,
}

impl Interface {
    async fn allow(
        &self,
        header: &zbus::message::Header<'_>,
        method: &str,
    ) -> zbus::fdo::Result<String> {
        let sender = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (done, answer) = oneshot::channel();
        let asked = sender.clone();
        self.executor.spawn_ok(async move {
            let _ = done.send(allowed(asked).await);
        });
        if answer.await.unwrap_or(false) {
            Ok(sender)
        } else {
            warn!(%sender, "Refused {NAME}.{method} from a client not allowed to drive game mode");
            Err(zbus::fdo::Error::AccessDenied(format!(
                "not allowed to call {NAME}"
            )))
        }
    }

    async fn pointer(
        &self,
        header: &zbus::message::Header<'_>,
        name: String,
        event: StreamPointerEvent,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::Pointer {
            name,
            event,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    fn send(&self, cmd: Command) -> zbus::fdo::Result<()> {
        self.cmd
            .lock()
            .unwrap()
            .send(cmd)
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))
    }

    /// Remove `owner`'s outputs once it leaves the bus; one watch per connection.
    fn watch(&self, owner: String) {
        if !self.watched.lock().unwrap().insert(owner.clone()) {
            return;
        }
        let cmd = self.cmd.lock().unwrap().clone();
        self.executor.spawn_ok(async move {
            if let Err(err) = owner_left(&owner).await {
                warn!(%owner, ?err, "Cannot follow a stream client; removing its outputs");
            }
            let _ = cmd.send(Command::Gone { owner });
        });
    }
}

#[zbus::interface(name = "inc.kora.StreamOutput1")]
impl Interface {
    /// Which of these methods and signals there are: one without the property has no signal.
    #[zbus(property(emits_changed_signal = "const"))]
    fn version(&self) -> u32 {
        VERSION
    }

    /// The game last placed on stream output `name` is in a captured picture for the first
    /// time: the one whose presentation time is `presented_ns`, and every one after it. Sent
    /// once for each `PlaceOnStreamOutput`, only to the connection that called it.
    #[zbus(signal)]
    async fn stream_output_game_drawn(
        emitter: &SignalEmitter<'_>,
        name: &str,
        presented_ns: u64,
    ) -> zbus::Result<()>;

    /// Add an output of `width`x`height` at `refresh_mhz` that shows on no screen,
    /// removed when the caller's connection closes. Returns its name.
    async fn create_stream_output(
        &self,
        width: u32,
        height: u32,
        refresh_mhz: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        let mode =
            StreamMode::new(width, height, refresh_mhz).map_err(zbus::fdo::Error::InvalidArgs)?;
        let owner = self.allow(&header, "CreateStreamOutput").await?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::Create {
            mode,
            owner: owner.clone(),
            reply,
        })?;
        let name = answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?;
        self.watch(owner);
        Ok(name)
    }

    /// Open every window of the processes in systemd unit `unit` (a game's scope) on
    /// this connection's stream output `name`, fullscreen, from now until the output
    /// goes or the game is moved off it. Call it before the game starts.
    async fn place_on_stream_output(
        &self,
        name: String,
        unit: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        crate::stream_place::valid_unit(&unit).map_err(zbus::fdo::Error::InvalidArgs)?;
        let owner = self.allow(&header, "PlaceOnStreamOutput").await?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::Place {
            name,
            unit,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    /// Run the frame clock of this connection's stream output `name` at one frame every
    /// `interval_ns`, from its next frame on; 0 for the mode's own interval. The mode and what
    /// the game is told stay the same. Refused beyond 2% from the mode's interval.
    async fn set_stream_output_frame_interval(
        &self,
        name: String,
        interval_ns: u64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::FrameInterval {
            name,
            interval_ns,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    /// Send the frame callbacks of this connection's stream output `name` `lead_ns` before its
    /// frame grid, so a game that draws on them commits about on it: 0 for on the grid, negative
    /// to follow the running game's own callback to commit time. At most 3/4 of the interval.
    async fn set_stream_output_frame_lead(
        &self,
        name: String,
        lead_ns: i64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::FrameLead {
            name,
            lead_ns,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    /// Let a game on this connection's stream output `name` that waits in its buffer swap for
    /// the frame callback draw a second frame each frame, from input read after the callback,
    /// and capture that one, at a set moment after the callback.
    ///
    /// The game draws twice as often, and one that advances a fixed step per frame runs twice
    /// as fast: turn it on per game, and off when the game on the output changes. Any client
    /// that commits within 1 ms of the callback is taken for such a game. One that draws on
    /// the callback that fast, or whose two draws do not fit in a frame, is held for a few
    /// frames until that shows; it is tried again after 10 s, then less and less often.
    /// Setting what is already set changes nothing.
    async fn set_stream_output_late_frame(
        &self,
        name: String,
        on: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::LateFrame {
            name,
            on,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    /// Press (`pressed`) or let go of key `code`, a Linux key code, in the game on stream
    /// output `name` only: it reaches that game while the seat focuses it or it keeps its
    /// focus, and no other window. The keys still held go up when the output is removed.
    async fn stream_output_key(
        &self,
        name: String,
        code: u32,
        pressed: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        if code == 0 || code > MAX_KEY {
            return Err(zbus::fdo::Error::InvalidArgs(format!("no key {code}")));
        }
        let (reply, answer) = oneshot::channel();
        self.send(Command::Key {
            name,
            code,
            pressed,
            owner,
            reply,
        })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }

    /// Move the pointer of stream output `name` to (`x`, `y`) in its pixels, or by that
    /// much when `relative`. It points only at the game on that output: nothing else there
    /// gets it, and the seat's pointer stays where it is.
    async fn stream_output_pointer_motion(
        &self,
        name: String,
        x: f64,
        y: f64,
        relative: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if !x.is_finite() || !y.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs("no point".into()));
        }
        let event = if relative {
            StreamPointerEvent::MoveBy(x, y)
        } else {
            StreamPointerEvent::MoveTo(x, y)
        };
        self.pointer(&header, name, event).await
    }

    /// Press (`pressed`) or let go of mouse button `button`, a Linux button code, where the
    /// pointer of stream output `name` points. Buttons still held go up with the output.
    async fn stream_output_pointer_button(
        &self,
        name: String,
        button: u32,
        pressed: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if !BUTTONS.contains(&button) {
            return Err(zbus::fdo::Error::InvalidArgs(format!("no button {button}")));
        }
        self.pointer(&header, name, StreamPointerEvent::Button(button, pressed))
            .await
    }

    /// Scroll where the pointer of stream output `name` points: `v120_x`/`v120_y` wheel
    /// steps of 120 from a wheel, else `dx`/`dy` pixels from a finger; all zero ends that.
    async fn stream_output_pointer_axis(
        &self,
        name: String,
        dx: f64,
        dy: f64,
        v120_x: i32,
        v120_y: i32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs("no scroll".into()));
        }
        let event = StreamPointerEvent::Scroll {
            dx,
            dy,
            v120: (v120_x, v120_y),
        };
        self.pointer(&header, name, event).await
    }

    /// Remove an output this connection added.
    async fn remove_stream_output(
        &self,
        name: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let owner = header
            .sender()
            .map(ToString::to_string)
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?;
        let (reply, answer) = oneshot::channel();
        self.send(Command::Remove { name, owner, reply })?;
        answer
            .await
            .map_err(|_| zbus::fdo::Error::Failed("the compositor is stopping".into()))?
            .map_err(zbus::fdo::Error::InvalidArgs)
    }
}

/// Kept for the session: dropping it would give the name up.
static CONNECTION: OnceLock<(zbus::Connection, ThreadPool)> = OnceLock::new();

/// Tell `owner` that the game it placed on its stream output `name` is in the picture
/// presented at `presented`.
pub fn game_drawn(owner: &str, name: &str, presented: Duration) {
    let Some((conn, executor)) = CONNECTION.get() else {
        return;
    };
    let (conn, owner, name) = (conn.clone(), owner.to_owned(), name.to_owned());
    executor.spawn_ok(async move {
        let sent = async {
            let emitter = SignalEmitter::new(&conn, PATH)?
                .set_destination(zbus::names::BusName::try_from(owner)?);
            Interface::stream_output_game_drawn(&emitter, &name, presented.as_nanos() as u64).await
        };
        if let Err(err) = sent.await {
            warn!(%name, ?err, "Cannot say that the game has drawn");
        }
    });
}

pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool) {
    let (tx, rx) = calloop::channel::channel();
    if let Err(err) = handle.insert_source(rx, |event, _, state| {
        if let calloop::channel::Event::Msg(cmd) = event {
            // Adding or removing an output drops elements whose Drop unregisters
            // loop sources, which cannot happen while this source is dispatched.
            state
                .common
                .event_loop_handle
                .insert_idle(move |state| state.handle_stream_output(cmd));
        }
    }) {
        warn!(?err, "Failed to register the stream output channel");
        return;
    }
    let interface = Interface {
        cmd: Mutex::new(tx),
        executor: executor.clone(),
        watched: Mutex::new(HashSet::new()),
    };
    let pool = executor.clone();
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
                let _ = CONNECTION.set((conn, pool));
                debug!("Serving {NAME}");
            }
            Err(err) => warn!(?err, "Failed to serve {NAME}; no stream outputs"),
        }
    });
}

impl State {
    pub fn handle_stream_output(&mut self, cmd: Command) {
        match cmd {
            Command::Create { mode, owner, reply } => {
                let name = self.create_virtual_output(mode, owner);
                let _ = reply.send(name);
            }
            Command::Remove { name, owner, reply } => {
                let result = match self.common.virtual_outputs.owner_of(&name) {
                    Some(o) if o == owner => {
                        self.remove_virtual_output(&name);
                        Ok(())
                    }
                    _ => Err(format!("no stream output {name} of this connection")),
                };
                let _ = reply.send(result);
            }
            Command::Place {
                name,
                unit,
                owner,
                reply,
            } => {
                let result = match self.common.virtual_outputs.owner_of(&name) {
                    Some(o) if o == owner => {
                        info!(%name, %unit, "windows of the unit open on the stream output");
                        let stream = self
                            .common
                            .shell
                            .read()
                            .outputs()
                            .find(|output| output.name() == name)
                            .cloned();
                        let shell = self.common.shell.clone();
                        let mut shell = shell.write();
                        shell.stream_places.place(&unit, &name);
                        self.common.virtual_outputs.await_game(&name, &unit);
                        // Windows the unit already has move now, not only the ones it opens.
                        if let Some(stream) = stream {
                            shell.move_unit_to_stream(
                                &unit,
                                &stream,
                                &mut self.common.workspace_state.update(),
                                &self.common.event_loop_handle,
                            );
                        }
                        drop(shell);
                        // Before the game runs, so an X11 game takes the stream as its desktop.
                        self.common.update_xwayland_primary_output();
                        Ok(())
                    }
                    _ => Err(format!("no stream output {name} of this connection")),
                };
                let _ = reply.send(result);
            }
            Command::FrameInterval {
                name,
                interval_ns,
                owner,
                reply,
            } => {
                let _ =
                    reply.send(self.set_virtual_output_frame_interval(&name, &owner, interval_ns));
            }
            Command::FrameLead {
                name,
                lead_ns,
                owner,
                reply,
            } => {
                let _ = reply.send(self.set_virtual_output_frame_lead(&name, &owner, lead_ns));
            }
            Command::LateFrame {
                name,
                on,
                owner,
                reply,
            } => {
                let _ = reply.send(self.set_virtual_output_late_frame(&name, &owner, on));
            }
            Command::Key {
                name,
                code,
                pressed,
                owner,
                reply,
            } => {
                let result = match self.common.virtual_outputs.owner_of(&name) {
                    Some(o) if o == owner => {
                        crate::shell::focus::stream_hold::stream_key(self, &name, code, pressed);
                        Ok(())
                    }
                    _ => Err(format!("no stream output {name} of this connection")),
                };
                let _ = reply.send(result);
            }
            Command::Pointer {
                name,
                event,
                owner,
                reply,
            } => {
                let result = match self.common.virtual_outputs.owner_of(&name) {
                    Some(o) if o == owner => {
                        crate::shell::focus::stream_pointer::stream_pointer(self, &name, event);
                        Ok(())
                    }
                    _ => Err(format!("no stream output {name} of this connection")),
                };
                let _ = reply.send(result);
            }
            Command::Gone { owner } => self.remove_virtual_outputs_of(&owner),
        }
    }
}
