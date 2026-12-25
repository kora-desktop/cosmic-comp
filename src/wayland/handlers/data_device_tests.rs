// SPDX-License-Identifier: GPL-3.0-only

//! Two real clients drag over socket pairs: whose file list a drag carries, what a drag
//! that ends leaves behind, and when a drop kept for the registry reaches its target.

use std::{
    os::unix::net::UnixStream,
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{
    EventLoop,
    ping::{PingSource, make_ping},
};
use smithay::{
    backend::input::{ButtonState, InputTime},
    input::{
        SeatState,
        dnd::{DndFocus, Source},
        pointer::{ButtonEvent, MotionEvent},
        touch::{DownEvent, UpEvent},
    },
    reexports::wayland_server::{
        Display, DisplayHandle,
        backend::{ClientData, ClientId, DisconnectReason},
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{CompositorClientState, CompositorHandler, CompositorState},
        selection::SelectionHandler,
    },
};
use wayland_client::{
    Connection, EventQueue, Proxy, QueueHandle,
    protocol::{
        wl_compositor::WlCompositor,
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::WlDataDeviceManager,
        wl_data_offer::WlDataOffer,
        wl_data_source::{self, WlDataSource as CSource},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_surface::WlSurface as CSurface,
    },
};

use super::*;
use crate::{
    handed_files::{DROP_HOLD, Hander},
    input::dnd_hover,
    shell::is_held,
};

struct Server {
    dh: DisplayHandle,
    compositor: CompositorState,
    seats: SeatState<Self>,
    data_devices: DataDeviceState,
    surfaces: Vec<WlSurface>,
    /// Whose list each drag that began carries.
    drags: Vec<Option<ClientId>>,
    /// Each kept drop sent on, and whether its leave went with it.
    delivered: Vec<bool>,
}

struct Peer {
    compositor: CompositorClientState,
}
impl ClientData for Peer {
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
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surfaces.push(surface.clone());
    }
    fn commit(&mut self, _: &WlSurface) {}
}

// A surface's pointer focus needs one.
impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for Server {}

impl SeatHandler for Server {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seats
    }
}

impl SelectionHandler for Server {
    type SelectionUserData = ();
}

impl DataDeviceHandler for Server {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_devices
    }
}

// As `State` does it: the same rule names the list's writer, and the same code keeps the list.
impl WaylandDndGrabHandler for Server {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        _icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        let writer = list_writer(&seat, &source, type_);
        self.drags.push(writer.as_ref().map(Client::id));
        let writer = writer.map(|writer| (Hander::Machine, writer));
        let (source, _) = dnd_hover::carry(&seat, source, writer, Default::default(), None, None);
        match type_ {
            GrabType::Pointer => {
                let pointer = seat.get_pointer().unwrap();
                let start_data = pointer.grab_start_data().unwrap();
                let grab = DnDGrab::new_pointer(&self.dh, start_data, source, seat);
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            GrabType::Touch => {
                let touch = seat.get_touch().unwrap();
                let start_data = touch.grab_start_data().unwrap();
                let grab = DnDGrab::new_touch(&self.dh, start_data, source, seat);
                touch.set_grab(self, grab, serial);
            }
        }
    }
}

impl DndGrabHandler for Server {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        dnd_hover::end(&seat);
    }

    fn cancelled(&mut self, seat: Seat<Self>, _location: Point<f64, Logical>) {
        dnd_hover::end(&seat);
    }
}

smithay::delegate_dispatch2!(Server);

#[derive(Default)]
struct Globals {
    compositor: Option<WlCompositor>,
    seat: Option<WlSeat>,
    manager: Option<WlDataDeviceManager>,
    /// What its data device and its source heard of a drag, in order.
    heard: Vec<&'static str>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Globals {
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
                "wl_seat" => state.seat = Some(registry.bind(name, 5, qh, ())),
                "wl_data_device_manager" => state.manager = Some(registry.bind(name, 3, qh, ())),
                _ => {}
            }
        }
    }
}

impl wayland_client::Dispatch<WlDataDevice, ()> for Globals {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::Drop => state.heard.push("drop"),
            wl_data_device::Event::Leave => state.heard.push("leave"),
            _ => {}
        }
    }

    wayland_client::event_created_child!(Globals, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl wayland_client::Dispatch<CSource, ()> for Globals {
    fn event(
        state: &mut Self,
        _: &CSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_source::Event::Cancelled = event {
            state.heard.push("cancelled");
        }
    }
}

wayland_client::delegate_noop!(Globals: ignore WlCompositor);
wayland_client::delegate_noop!(Globals: ignore CSurface);
wayland_client::delegate_noop!(Globals: ignore WlSeat);
wayland_client::delegate_noop!(Globals: ignore WlDataDeviceManager);
wayland_client::delegate_noop!(Globals: ignore WlDataOffer);

/// One connected program: its end of the socket, and the server's name for it.
struct App {
    client: Client,
    conn: Connection,
    queue: EventQueue<Globals>,
    globals: Globals,
}

impl App {
    fn connect(dh: &DisplayHandle) -> App {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let peer = Peer {
            compositor: CompositorClientState::default(),
        };
        let client = dh.clone().insert_client(theirs, Arc::new(peer)).unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        App {
            client,
            conn,
            queue,
            globals: Globals::default(),
        }
    }

    /// A data source that offers a file list.
    fn file_list(&self) -> CSource {
        let manager = self.globals.manager.as_ref().unwrap();
        let source = manager.create_data_source(&self.queue.handle(), ());
        source.offer("text/uri-list".into());
        source
    }

    fn device(&self) -> WlDataDevice {
        let manager = self.globals.manager.as_ref().unwrap();
        let seat = self.globals.seat.as_ref().unwrap();
        manager.get_data_device(seat, &self.queue.handle(), ())
    }
}

/// The two programs of every test: Files, and an app in a box.
const FILES: usize = 0;
const BOXED: usize = 1;

struct Rig {
    display: Display<Server>,
    server: Server,
    seat: Seat<Server>,
    apps: [App; 2],
}

impl Rig {
    fn new() -> Rig {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&dh, "seat-0");
        seat.add_pointer();
        seat.add_touch();
        let server = Server {
            dh: dh.clone(),
            compositor: CompositorState::new::<Server>(&dh),
            seats,
            data_devices: DataDeviceState::new::<Server>(&dh),
            surfaces: Vec::new(),
            drags: Vec::new(),
            delivered: Vec::new(),
        };
        let apps = [App::connect(&dh), App::connect(&dh)];
        let mut rig = Rig {
            display,
            server,
            seat,
            apps,
        };
        rig.pump();
        rig.pump();
        rig
    }

    /// Requests to the server, its replies back, without blocking either side.
    fn pump(&mut self) {
        for _ in 0..3 {
            for app in &self.apps {
                let _ = app.conn.flush();
            }
            self.display.dispatch_clients(&mut self.server).unwrap();
            self.display.flush_clients().unwrap();
            for app in &mut self.apps {
                if let Some(guard) = app.queue.prepare_read() {
                    let _ = guard.read();
                }
                app.queue.dispatch_pending(&mut app.globals).unwrap();
            }
        }
    }

    /// A surface of `app`, as the app and as the server hold it.
    fn surface(&mut self, app: usize) -> (CSurface, WlSurface) {
        let app = &self.apps[app];
        let compositor = app.globals.compositor.as_ref().unwrap();
        let surface = compositor.create_surface(&app.queue.handle(), ());
        self.pump();
        (surface, self.server.surfaces.last().unwrap().clone())
    }

    /// The pointer goes down on `surface`. The press's serial.
    fn press(&mut self, surface: &WlSurface) -> Serial {
        let pointer = self.seat.get_pointer().unwrap();
        let motion = MotionEvent {
            location: (5.0, 5.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::from_millis(0),
        };
        let focus = Some((surface.clone(), Point::default()));
        pointer.motion(&mut self.server, focus, &motion);
        pointer.frame(&mut self.server);
        let press = ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::from_millis(0),
            button: 0x110,
            state: ButtonState::Pressed,
        };
        pointer.button(&mut self.server, &press);
        pointer.frame(&mut self.server);
        press.serial
    }

    /// A finger goes down on `surface`. The touch's serial.
    fn finger_down(&mut self, surface: &WlSurface) -> Serial {
        let touch = self.seat.get_touch().unwrap();
        let down = DownEvent {
            slot: Some(0).into(),
            location: (5.0, 5.0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::from_millis(0),
        };
        let focus = Some((surface.clone(), Point::default()));
        touch.down(&mut self.server, focus, &down);
        touch.frame(&mut self.server);
        down.serial
    }

    /// The pointer's button comes up.
    fn release(&mut self) {
        let pointer = self.seat.get_pointer().unwrap();
        let release = ButtonEvent {
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::from_millis(0),
            button: 0x110,
            state: ButtonState::Released,
        };
        pointer.button(&mut self.server, &release);
        pointer.frame(&mut self.server);
    }

    /// The finger is lifted.
    fn finger_up(&mut self) {
        let up = UpEvent {
            slot: Some(0).into(),
            serial: SERIAL_COUNTER.next_serial(),
            time: InputTime::from_millis(0),
        };
        let touch = self.seat.get_touch().unwrap();
        touch.up(&mut self.server, &up);
    }

    /// The server's end of `source`, which `app` made.
    fn offered(&self, app: usize, source: &CSource) -> WlDataSource {
        let id = source.id().protocol_id();
        let client = &self.apps[app].client;
        client.object_from_protocol_id(&self.server.dh, id).unwrap()
    }

    /// Files presses on its own window and drags a file list from it.
    fn files_drags_a_list(&mut self) {
        let (window, pressed) = self.surface(FILES);
        let press = self.press(&pressed);
        self.files_asks(&window, press);
    }

    /// Files asks for a drag of a file list from `window`, begun by the press `serial` names.
    fn files_asks(&mut self, window: &CSurface, serial: Serial) {
        let list = self.apps[FILES].file_list();
        let device = self.apps[FILES].device();
        device.start_drag(Some(&list), window, None, serial.into());
        self.pump();
    }

    /// Keep a drop on a surface of the boxed app, as a drop on a target that read the list
    /// early is kept. Gives the surface back.
    fn keeps_a_drop(
        &mut self,
        events: &EventLoop<'static, Server>,
        heard: PingSource,
    ) -> WlSurface {
        let (_, surface) = self.surface(BOXED);
        let _device = self.apps[BOXED].device();
        self.pump();
        let (to, on) = (surface.clone(), self.seat.clone());
        let deliver = move |server: &mut Server, left: bool| {
            server.delivered.push(left);
            <WlSurface as DndFocus<Server>>::drop::<WlDataSource>(&to, server, None, &on);
            if left {
                <WlSurface as DndFocus<Server>>::leave::<WlDataSource>(&to, server, None, &on);
            }
        };
        let kept = dnd_hover::keep(
            &mut self.server,
            &events.handle(),
            &self.seat,
            &surface,
            heard,
            Box::new(deliver),
        );
        assert!(kept);
        surface
    }
}

/// The first review's blocker, driven through the protocol: an app that offers a list of its
/// own over a press that landed on Files is lent nothing of what Files can reach.
#[test]
fn a_list_offered_over_another_clients_press_is_not_handed_over() {
    let mut rig = Rig::new();
    let (window, pressed) = rig.surface(FILES);
    let press = rig.press(&pressed);

    // The boxed app names the press that landed on Files.
    let (theirs, _) = rig.surface(BOXED);
    let list = rig.apps[BOXED].file_list();
    let device = rig.apps[BOXED].device();
    device.start_drag(Some(&list), &theirs, None, press.into());
    rig.pump();
    assert!(rig.server.drags.is_empty(), "the drag began");
    assert_eq!(rig.apps[BOXED].globals.heard, ["cancelled"]);
    assert!(!dnd_hover::carries_list(&rig.seat));
    // Were that drag let through, its list would still be nobody's.
    let offered = rig.offered(BOXED, &list);
    assert!(list_writer(&rig.seat, &offered, GrabType::Pointer).is_none());

    // Files drags from its own press, and its list is its own.
    let list = rig.apps[FILES].file_list();
    let device = rig.apps[FILES].device();
    device.start_drag(Some(&list), &window, None, press.into());
    rig.pump();
    assert_eq!(rig.server.drags, [Some(rig.apps[FILES].client.id())]);
    assert!(dnd_hover::carries_list(&rig.seat));
}

/// A program asked with the serial of its last click while a finger was down. No drag began,
/// and with no word of that it went on showing one.
#[test]
fn a_program_hears_that_its_drag_did_not_begin() {
    let mut rig = Rig::new();
    let (window, pressed) = rig.surface(FILES);
    let click = SERIAL_COUNTER.next_serial();
    rig.finger_down(&pressed);
    rig.files_asks(&window, click);
    assert!(rig.server.drags.is_empty(), "the drag began");
    assert_eq!(rig.apps[FILES].globals.heard, ["cancelled"]);
}

#[test]
fn a_drag_by_a_finger_ends_with_the_finger() {
    for lifted in [true, false] {
        let mut rig = Rig::new();
        let (window, pressed) = rig.surface(FILES);
        let touched = rig.finger_down(&pressed);
        rig.files_asks(&window, touched);
        assert!(dnd_hover::dragging(&rig.seat), "no drag began");
        assert!(rig.apps[FILES].globals.heard.is_empty());

        if lifted {
            rig.finger_up();
        } else {
            let touch = rig.seat.get_touch().unwrap();
            touch.cancel(&mut rig.server);
        }
        rig.pump();
        assert!(!dnd_hover::dragging(&rig.seat), "lifted: {lifted}");
        assert_eq!(rig.apps[FILES].globals.heard, ["cancelled"]);
    }
}

/// A window that began to move or resize after the press was over hung on the pointer.
#[test]
fn a_window_moves_only_while_something_holds_it() {
    let mut rig = Rig::new();
    let (_, window) = rig.surface(FILES);
    let holds = |rig: &Rig, press| (is_held(&rig.seat, Some(press)), is_held(&rig.seat, None));

    let pressed = rig.press(&window);
    assert_eq!(holds(&rig, pressed), (true, true));
    rig.release();
    assert_eq!(holds(&rig, pressed), (false, false));

    let touched = rig.finger_down(&window);
    assert_eq!(holds(&rig, touched), (true, true));
    assert!(!is_held(&rig.seat, Some(pressed)));
    rig.finger_up();
    assert_eq!(holds(&rig, touched), (false, false));

    // The tip of a pen presses nothing the pointer knows.
    let tip = SERIAL_COUNTER.next_serial();
    assert_eq!(holds(&rig, tip), (false, false));
}

/// A drag from an X11 app never begins here, so its drop would hand over a list the last
/// drag left behind.
#[test]
fn a_cancelled_drag_leaves_no_list_for_the_next_drop() {
    let mut rig = Rig::new();
    rig.files_drags_a_list();
    assert!(dnd_hover::carries_list(&rig.seat));

    // Esc: the drag ends with no drop.
    let pointer = rig.seat.get_pointer().unwrap();
    pointer.unset_grab(
        &mut rig.server,
        SERIAL_COUNTER.next_serial(),
        InputTime::from_millis(0),
    );
    assert!(!dnd_hover::carries_list(&rig.seat));
}

#[test]
fn a_drag_dropped_on_nothing_leaves_no_list_for_the_next_drop() {
    let mut rig = Rig::new();
    assert!(!dnd_hover::dragging(&rig.seat));
    rig.files_drags_a_list();
    assert!(dnd_hover::carries_list(&rig.seat));
    assert!(dnd_hover::dragging(&rig.seat), "a drag without an icon too");

    let pointer = rig.seat.get_pointer().unwrap();
    let release = ButtonEvent {
        serial: SERIAL_COUNTER.next_serial(),
        time: InputTime::from_millis(0),
        button: 0x110,
        state: ButtonState::Released,
    };
    pointer.button(&mut rig.server, &release);
    pointer.frame(&mut rig.server);
    assert!(!dnd_hover::carries_list(&rig.seat));
    assert!(!dnd_hover::dragging(&rig.seat));
}

/// The drop reaches a target that read the list early only once the registry heard, and the
/// event loop sends it: nothing waits for the registry on the main thread.
#[test]
fn a_kept_drop_goes_on_when_the_registry_heard_and_not_before() {
    let mut rig = Rig::new();
    let mut events = EventLoop::<Server>::try_new().unwrap();
    let (told, heard) = make_ping().unwrap();
    let surface = rig.keeps_a_drop(&events, heard);
    // The grab's leave follows its drop at once: the target hears of it after the drop.
    assert!(dnd_hover::leaves_after_kept_drop(&rig.seat, &surface));
    assert!(
        !dnd_hover::leaves_after_kept_drop(&rig.seat, &surface),
        "a later leave is another drag's"
    );

    events.dispatch(Duration::ZERO, &mut rig.server).unwrap();
    rig.pump();
    assert!(
        rig.apps[BOXED].globals.heard.is_empty(),
        "the drop went on before the registry heard"
    );

    told.ping();
    events
        .dispatch(Duration::from_secs(2), &mut rig.server)
        .unwrap();
    rig.pump();
    assert_eq!(rig.apps[BOXED].globals.heard, ["drop", "leave"]);

    // The limit passing afterwards sends nothing twice.
    events.dispatch(DROP_HOLD * 2, &mut rig.server).unwrap();
    rig.pump();
    assert_eq!(rig.server.delivered, [true]);
    assert_eq!(rig.apps[BOXED].globals.heard, ["drop", "leave"]);
}

#[test]
fn a_kept_drop_goes_on_at_the_limit_when_the_registry_is_slow() {
    let mut rig = Rig::new();
    let mut events = EventLoop::<Server>::try_new().unwrap();
    let (told, heard) = make_ping().unwrap();
    let kept = Instant::now();
    rig.keeps_a_drop(&events, heard);

    while rig.server.delivered.is_empty() && kept.elapsed() < Duration::from_secs(5) {
        events
            .dispatch(Duration::from_millis(20), &mut rig.server)
            .unwrap();
    }
    assert!(kept.elapsed() >= DROP_HOLD, "the drop went on early");
    rig.pump();
    // No leave was kept back with it, so none is sent.
    assert_eq!(rig.server.delivered, [false]);
    assert_eq!(rig.apps[BOXED].globals.heard, ["drop"]);

    // The registry's late answer sends nothing twice.
    told.ping();
    events.dispatch(Duration::ZERO, &mut rig.server).unwrap();
    rig.pump();
    assert_eq!(rig.server.delivered, [false]);
}
