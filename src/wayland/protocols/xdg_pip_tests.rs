// SPDX-License-Identifier: GPL-3.0-only

//! A real client asks for picture-in-picture surfaces over a socket pair: the configure round
//! trip, the role rules, a move and a close.

use std::{os::unix::net::UnixStream, sync::Arc};

use cosmic_protocols::xdg_pip::v1::client::{
    xdg_pip_v1::{self as c_pip, XdgPipV1 as CPip},
    xdg_wm_pip_v1::{self as c_wm_pip, XdgWmPipV1 as CWmPip},
};
use smithay::{
    input::{Seat, SeatHandler, SeatState},
    reexports::wayland_server::Display,
    reexports::wayland_server::backend::DisconnectReason,
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
        },
    },
};
use wayland_client::{
    Connection, EventQueue, QueueHandle,
    protocol::{
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat as CSeat,
        wl_surface::WlSurface as CSurface,
    },
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self as c_xdg_surface, XdgSurface as CXdgSurface},
    xdg_toplevel::XdgToplevel as CToplevel,
    xdg_wm_base::{self as c_wm_base, XdgWmBase as CWmBase},
};

use super::*;

const BOUNDS: (i32, i32) = (640, 360);

struct Server {
    compositor: CompositorState,
    xdg: XdgShellState,
    seats: SeatState<Self>,
    _pip: XdgPipState,
    pips: Vec<PipSurface>,
    moves: Vec<Serial>,
    destroyed: usize,
    commits: Vec<PipCommit>,
}

struct Peer {
    compositor: CompositorClientState,
}
impl smithay::reexports::wayland_server::backend::ClientData for Peer {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<Peer>().unwrap().compositor
    }
    fn commit(&mut self, surface: &WlSurface) {
        let Some(pip) = pip_surface(surface) else {
            return;
        };
        let commit = pip.commit();
        if commit == PipCommit::Configure {
            pip.configure(BOUNDS.into(), (0, 0).into());
        }
        self.commits.push(commit);
    }
}

// A seat with a pointer needs one.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for Server {}

impl SeatHandler for Server {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;
    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
}

impl XdgShellHandler for Server {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg
    }
    fn new_toplevel(&mut self, _: ToplevelSurface) {}
    fn new_popup(&mut self, _: PopupSurface, _: PositionerState) {}
    fn grab(&mut self, _: PopupSurface, _: WlSeat, _: Serial) {}
    fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
    fn ack_role_configure(&mut self, surface: WlSurface, serial: Serial) -> bool {
        ack_configure(&surface, serial)
    }
}

impl XdgPipHandler for Server {
    fn new_pip(&mut self, pip: PipSurface) {
        self.pips.push(pip);
    }
    fn pip_move(&mut self, _: PipSurface, _: WlSeat, serial: Serial) {
        self.moves.push(serial);
    }
    fn pip_destroyed(&mut self, _: PipSurface) {
        self.destroyed += 1;
    }
}

smithay::delegate_dispatch2!(Server);
delegate_xdg_pip!(Server);

#[derive(Default)]
struct App {
    compositor: Option<WlCompositor>,
    wm_base: Option<CWmBase>,
    wm_pip: Option<CWmPip>,
    seat: Option<CSeat>,
    permission: Option<c_wm_pip::Permission>,
    /// What the pip heard, in order.
    heard: Vec<String>,
    serials: Vec<u32>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for App {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => state.compositor = Some(registry.bind(name, 4, qh, ())),
                "xdg_wm_base" => state.wm_base = Some(registry.bind(name, 1, qh, ())),
                "xdg_wm_pip_v1" => state.wm_pip = Some(registry.bind(name, 1, qh, ())),
                "wl_seat" => state.seat = Some(registry.bind(name, 5, qh, ())),
                _ => {}
            }
        }
    }
}

impl wayland_client::Dispatch<CWmPip, ()> for App {
    fn event(
        state: &mut Self,
        _: &CWmPip,
        event: c_wm_pip::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let c_wm_pip::Event::Permission {
            permission: wayland_client::WEnum::Value(permission),
        } = event
        {
            state.permission = Some(permission);
        }
    }
}

impl wayland_client::Dispatch<CPip, ()> for App {
    fn event(
        state: &mut Self,
        _: &CPip,
        event: c_pip::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.heard.push(match event {
            c_pip::Event::ConfigureBounds { width, height } => format!("bounds {width}x{height}"),
            c_pip::Event::ConfigureSize { width, height } => format!("size {width}x{height}"),
            c_pip::Event::Closed => "closed".into(),
            _ => return,
        });
    }
}

impl wayland_client::Dispatch<CXdgSurface, ()> for App {
    fn event(
        state: &mut Self,
        _: &CXdgSurface,
        event: c_xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let c_xdg_surface::Event::Configure { serial } = event {
            state.heard.push("configure".into());
            state.serials.push(serial);
        }
    }
}

impl wayland_client::Dispatch<CWmBase, ()> for App {
    fn event(
        _: &mut Self,
        wm_base: &CWmBase,
        event: c_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let c_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

wayland_client::delegate_noop!(App: ignore WlCompositor);
wayland_client::delegate_noop!(App: ignore CSurface);
wayland_client::delegate_noop!(App: ignore CSeat);
wayland_client::delegate_noop!(App: ignore CToplevel);

struct Rig {
    display: Display<Server>,
    server: Server,
    _seat: Seat<Server>,
    conn: Connection,
    queue: EventQueue<App>,
    app: App,
}

impl Rig {
    fn new() -> Rig {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut seats = SeatState::new();
        let seat = seats.new_wl_seat(&dh, "seat-0");
        let server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            xdg: XdgShellState::new::<Server>(&dh),
            seats,
            _pip: XdgPipState::new::<Server>(&dh),
            pips: Vec::new(),
            moves: Vec::new(),
            destroyed: 0,
            commits: Vec::new(),
        };
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let peer = Peer {
            compositor: CompositorClientState::default(),
        };
        dh.clone().insert_client(theirs, Arc::new(peer)).unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut rig = Rig {
            display,
            server,
            _seat: seat,
            conn,
            queue,
            app: App::default(),
        };
        rig.pump();
        rig
    }

    /// Requests to the server, its replies back, without blocking either side.
    fn pump(&mut self) {
        for _ in 0..3 {
            let _ = self.conn.flush();
            self.display.dispatch_clients(&mut self.server).unwrap();
            let _ = self.display.flush_clients();
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            let _ = self.queue.dispatch_pending(&mut self.app);
        }
    }

    /// A new picture-in-picture surface, committed once to ask for its configure.
    fn pip(&mut self) -> (CSurface, CXdgSurface, CPip) {
        let qh = self.queue.handle();
        let surface = self
            .app
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        let xdg_surface = self
            .app
            .wm_base
            .as_ref()
            .unwrap()
            .get_xdg_surface(&surface, &qh, ());
        let pip = self
            .app
            .wm_pip
            .as_ref()
            .unwrap()
            .get_pip(&xdg_surface, &qh, ());
        pip.set_app_id("org.example.Player".into());
        surface.commit();
        self.pump();
        (surface, xdg_surface, pip)
    }

    fn protocol_error(&self) -> Option<u32> {
        self.conn.protocol_error().map(|error| error.code)
    }
}

#[test]
fn the_first_commit_is_configured_and_its_ack_accepted() {
    let mut rig = Rig::new();
    assert_eq!(rig.app.permission, Some(c_wm_pip::Permission::Granted));
    let (surface, xdg_surface, _pip) = rig.pip();
    assert_eq!(
        rig.app.heard,
        ["bounds 640x360", "size 0x0", "configure"],
        "bounds, a size of the app's choosing, then the serial to ack"
    );
    assert_eq!(rig.server.pips.len(), 1);
    assert_eq!(rig.server.pips[0].app_id(), "org.example.Player");
    xdg_surface.ack_configure(rig.app.serials[0]);
    surface.commit();
    rig.pump();
    assert_eq!(rig.protocol_error(), None);
    assert_eq!(
        rig.server.commits,
        [
            PipCommit::Configure,
            PipCommit::Content { has_buffer: false }
        ]
    );
}

#[test]
fn acknowledging_a_serial_never_sent_is_an_error() {
    let mut rig = Rig::new();
    let (_surface, xdg_surface, _pip) = rig.pip();
    xdg_surface.ack_configure(rig.app.serials[0].wrapping_add(1000));
    rig.pump();
    assert_eq!(
        rig.protocol_error(),
        Some(xdg_wm_base_error(
            smithay::reexports::wayland_protocols::xdg::shell::server::xdg_wm_base::Error::InvalidSurfaceState
        ))
    );
}

#[test]
fn a_toplevel_cannot_become_a_picture_in_picture_surface() {
    let mut rig = Rig::new();
    let qh = rig.queue.handle();
    let surface = rig.app.compositor.as_ref().unwrap().create_surface(&qh, ());
    let xdg_surface = rig
        .app
        .wm_base
        .as_ref()
        .unwrap()
        .get_xdg_surface(&surface, &qh, ());
    let _toplevel = xdg_surface.get_toplevel(&qh, ());
    rig.app
        .wm_pip
        .as_ref()
        .unwrap()
        .get_pip(&xdg_surface, &qh, ());
    rig.pump();
    assert_eq!(
        rig.protocol_error(),
        Some(xdg_wm_pip_v1::Error::Role as u32)
    );
    assert!(rig.server.pips.is_empty());
}

#[test]
fn a_move_reaches_the_shell_with_its_serial() {
    let mut rig = Rig::new();
    let (_surface, _xdg_surface, pip) = rig.pip();
    pip._move(rig.app.seat.as_ref().unwrap(), 42);
    rig.pump();
    assert_eq!(rig.server.moves, [Serial::from(42)]);
}

#[test]
fn a_closed_surface_hears_closed_once_and_its_commits_are_ignored() {
    let mut rig = Rig::new();
    let (surface, _xdg_surface, pip) = rig.pip();
    let server_pip = rig.server.pips[0].clone();
    server_pip.close();
    server_pip.close();
    rig.pump();
    assert_eq!(rig.app.heard.iter().filter(|e| *e == "closed").count(), 1);
    surface.commit();
    rig.pump();
    assert_eq!(rig.server.commits.last(), Some(&PipCommit::Ignored));
    pip.destroy();
    rig.pump();
    assert_eq!(rig.server.destroyed, 1);
}

#[test]
fn the_xdg_surface_outlives_its_pip_only_after_the_pip_is_destroyed() {
    let mut rig = Rig::new();
    let (_surface, xdg_surface, pip) = rig.pip();
    pip.destroy();
    xdg_surface.destroy();
    rig.pump();
    assert_eq!(rig.protocol_error(), None, "role released with the pip");

    let (_surface, xdg_surface, _pip) = rig.pip();
    xdg_surface.destroy();
    rig.pump();
    assert_eq!(
        rig.protocol_error(),
        Some(xdg_wm_base_error(
            smithay::reexports::wayland_protocols::xdg::shell::server::xdg_wm_base::Error::Role
        ))
    );
}

fn xdg_wm_base_error(
    error: smithay::reexports::wayland_protocols::xdg::shell::server::xdg_wm_base::Error,
) -> u32 {
    error as u32
}
