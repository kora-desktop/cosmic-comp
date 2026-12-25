// SPDX-License-Identifier: GPL-3.0-only

//! A program's open menu ends when a finger goes down elsewhere, as it does with a click.
//! smithay's grab for menus sees the pointer alone.

use std::borrow::Cow;

use smithay::{
    backend::input::InputTime,
    desktop::{PopupGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy},
    input::{Seat, SeatHandler},
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::Serial,
    wayland::seat::WaylandFocus,
};

use crate::{
    shell::focus::target::PointerFocusTarget, state::State,
    wayland::handlers::xdg_shell::PopupGrabData,
};

/// Ends the menu that `seat` has open, unless `under` the finger is a surface of its program.
pub fn end_for_finger(
    seat: &Seat<State>,
    data: &mut State,
    under: Option<&PointerFocusTarget>,
    serial: Serial,
    time: InputTime,
) {
    let Some(open) = seat.user_data().get::<PopupGrabData>() else {
        return;
    };
    let Some(mut menu) = open.take() else { return };
    let under = under.and_then(touched);
    if !end_elsewhere(seat, data, &mut menu, under.as_deref(), serial, time) {
        open.set(Some(menu));
    }
}

/// The surface a finger touches. A window's title bar is ours, not its program's.
fn touched(target: &PointerFocusTarget) -> Option<Cow<'_, WlSurface>> {
    WaylandFocus::wl_surface(target)
}

/// Whether `menu` ended for a press on `under`.
fn end_elsewhere<D>(
    seat: &Seat<D>,
    data: &mut D,
    menu: &mut PopupGrab<D>,
    under: Option<&WlSurface>,
    serial: Serial,
    time: InputTime,
) -> bool
where
    D: SeatHandler + 'static,
    <D as SeatHandler>::KeyboardFocus: WaylandFocus + From<PopupKind>,
    <D as SeatHandler>::PointerFocus: From<<D as SeatHandler>::KeyboardFocus> + WaylandFocus,
{
    let own = menu.current_grab();
    let is_own = under.is_some_and(|under| own.is_some_and(|own| own.same_client_as(&under.id())));
    if menu.has_ended() || is_own {
        return false;
    }
    menu.ungrab(PopupUngrabStrategy::All);
    // Its end gives the keys back to the window below the menu, too.
    if let Some(pointer) = seat.get_pointer()
        && pointer.with_grab(|_, grab| grab.is::<PopupPointerGrab<D>>()) == Some(true)
    {
        pointer.unset_grab(data, serial, time);
    }
    true
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixStream, sync::Arc};

    use calloop::EventLoop;
    use icetron_p::icetron_themes::dynamic::DEFAULT_THEME_PAIR;
    use smithay::{
        backend::input::{ButtonState, TouchSlot},
        desktop::{PopupKeyboardGrab, PopupManager, find_popup_root_surface},
        input::{
            SeatState,
            keyboard::XkbConfig,
            pointer::{ButtonEvent, Focus, MotionEvent},
            touch::{DownEvent, UpEvent},
        },
        reexports::wayland_server::{
            Client, Display,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_seat::WlSeat,
        },
        utils::SERIAL_COUNTER,
        wayland::{
            compositor::{CompositorClientState, CompositorHandler, CompositorState},
            shell::xdg::{
                PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            },
        },
    };
    use wayland_client::{
        Connection, EventQueue, Proxy, QueueHandle,
        protocol::{
            wl_compositor::WlCompositor,
            wl_registry::{self, WlRegistry},
            wl_seat::WlSeat as CSeat,
            wl_surface::WlSurface as CSurface,
        },
    };
    use wayland_protocols::xdg::shell::client::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::XdgPositioner,
        xdg_surface::XdgSurface,
        xdg_toplevel::XdgToplevel as CToplevel,
        xdg_wm_base::XdgWmBase,
    };

    use super::*;
    use crate::{
        comp_theme::CompTheme,
        input::{
            fingers,
            press::{held, held_on},
        },
        shell::{CosmicSurface, element::CosmicWindow},
    };

    struct Server {
        compositor: CompositorState,
        xdg: XdgShellState,
        seats: SeatState<Self>,
        menus: PopupManager,
        surfaces: Vec<WlSurface>,
        windows: Vec<ToplevelSurface>,
        open: Option<PopupGrab<Self>>,
    }

    struct Peer(CompositorClientState);
    impl ClientData for Peer {
        fn initialized(&self, _: ClientId) {}
        fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
    }

    impl CompositorHandler for Server {
        fn compositor_state(&mut self) -> &mut CompositorState {
            &mut self.compositor
        }
        fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
            &client.get_data::<Peer>().unwrap().0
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

    impl XdgShellHandler for Server {
        fn xdg_shell_state(&mut self) -> &mut XdgShellState {
            &mut self.xdg
        }
        fn new_toplevel(&mut self, window: ToplevelSurface) {
            self.windows.push(window);
        }
        fn new_popup(&mut self, menu: PopupSurface, _: PositionerState) {
            self.menus.track_popup(PopupKind::Xdg(menu)).unwrap();
        }
        fn reposition_request(&mut self, _: PopupSurface, _: PositionerState, _: u32) {}
        // As `State` does it.
        fn grab(&mut self, menu: PopupSurface, seat: WlSeat, serial: Serial) {
            let seat = Seat::<Self>::from_resource(&seat).unwrap();
            let menu = PopupKind::Xdg(menu);
            let window = find_popup_root_surface(&menu).unwrap();
            let grab = self.menus.grab_popup(window, menu, &seat, serial).unwrap();
            let keyboard = seat.get_keyboard().unwrap();
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
            let pointer = seat.get_pointer().unwrap();
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
            self.open = Some(grab);
        }
    }

    smithay::delegate_dispatch2!(Server);

    #[derive(Default)]
    struct Globals {
        compositor: Option<WlCompositor>,
        seat: Option<CSeat>,
        shell: Option<XdgWmBase>,
        /// Its menu was closed for it.
        is_done: bool,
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
                    "xdg_wm_base" => state.shell = Some(registry.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
    }

    impl wayland_client::Dispatch<XdgPopup, ()> for Globals {
        fn event(
            state: &mut Self,
            _: &XdgPopup,
            event: xdg_popup::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            state.is_done |= matches!(event, xdg_popup::Event::PopupDone);
        }
    }

    wayland_client::delegate_noop!(Globals: ignore WlCompositor);
    wayland_client::delegate_noop!(Globals: ignore CSurface);
    wayland_client::delegate_noop!(Globals: ignore CSeat);
    wayland_client::delegate_noop!(Globals: ignore XdgWmBase);
    wayland_client::delegate_noop!(Globals: ignore XdgSurface);
    wayland_client::delegate_noop!(Globals: ignore CToplevel);
    wayland_client::delegate_noop!(Globals: ignore XdgPositioner);

    struct App {
        conn: Connection,
        queue: EventQueue<Globals>,
        globals: Globals,
        menu: Option<(XdgPopup, XdgSurface, CSurface)>,
    }

    impl App {
        fn surface(&self) -> CSurface {
            let compositor = self.globals.compositor.as_ref().unwrap();
            compositor.create_surface(&self.queue.handle(), ())
        }

        fn open_window(&self) -> XdgSurface {
            let (shell, qh) = (self.globals.shell.as_ref().unwrap(), self.queue.handle());
            let window = self.surface();
            let role = shell.get_xdg_surface(&window, &qh, ());
            role.get_toplevel(&qh, ());
            window.commit();
            role
        }

        /// Opens a menu on `window`, for the same press each time. It has the keyboard and the
        /// pointer.
        fn open_menu(&mut self, window: &XdgSurface) {
            let (shell, qh) = (self.globals.shell.as_ref().unwrap(), self.queue.handle());
            let place = shell.create_positioner(&qh, ());
            place.set_size(10, 10);
            place.set_anchor_rect(0, 0, 10, 10);
            let menu = self.surface();
            let role = shell.get_xdg_surface(&menu, &qh, ());
            let popup = role.get_popup(Some(window), &place, &qh, ());
            popup.grab(self.globals.seat.as_ref().unwrap(), 1);
            menu.commit();
            self.menu = Some((popup, role, menu));
        }

        fn close_menu(&mut self) {
            let (popup, role, menu) = self.menu.take().unwrap();
            popup.destroy();
            role.destroy();
            menu.destroy();
        }
    }

    fn pump(display: &mut Display<Server>, server: &mut Server, apps: &mut [App]) {
        for _ in 0..5 {
            for app in apps.iter() {
                let _ = app.conn.flush();
            }
            display.dispatch_clients(server).unwrap();
            display.flush_clients().unwrap();
            for app in apps.iter_mut() {
                if let Some(guard) = app.queue.prepare_read() {
                    let _ = guard.read();
                }
                app.queue.dispatch_pending(&mut app.globals).unwrap();
            }
        }
    }

    struct Rig {
        display: Display<Server>,
        server: Server,
        seat: Seat<Server>,
        apps: [App; 2],
        /// The first program's.
        window: XdgSurface,
    }

    impl Rig {
        /// The first of two programs has a menu open.
        fn new() -> Rig {
            let display = Display::<Server>::new().unwrap();
            let dh = display.handle();
            let mut seats = SeatState::new();
            let mut seat = seats.new_wl_seat(&dh, "seat-0");
            seat.add_pointer();
            seat.add_touch();
            seat.add_keyboard(XkbConfig::default(), 600, 25).unwrap();
            let mut server = Server {
                compositor: CompositorState::new::<Server>(&dh),
                xdg: XdgShellState::new::<Server>(&dh),
                seats,
                menus: PopupManager::default(),
                surfaces: Vec::new(),
                windows: Vec::new(),
                open: None,
            };
            let connect = || {
                let (ours, theirs) = UnixStream::pair().unwrap();
                ours.set_nonblocking(true).unwrap();
                let peer = Peer(CompositorClientState::default());
                dh.clone().insert_client(theirs, Arc::new(peer)).unwrap();
                let conn = Connection::from_socket(ours).unwrap();
                let queue = conn.new_event_queue();
                conn.display().get_registry(&queue.handle(), ());
                App {
                    conn,
                    queue,
                    globals: Globals::default(),
                    menu: None,
                }
            };
            let (mut display, mut apps) = (display, [connect(), connect()]);
            pump(&mut display, &mut server, &mut apps);
            let window = apps[0].open_window();
            apps[0].open_menu(&window);
            let mut rig = Rig {
                display,
                server,
                seat,
                apps,
                window,
            };
            rig.pump();
            assert!(rig.holds(), "no menu opened");
            rig
        }

        fn pump(&mut self) {
            pump(&mut self.display, &mut self.server, &mut self.apps);
            // As the shell's refresh does it.
            self.server.menus.cleanup();
        }

        /// Whether a menu holds the keyboard and the pointer.
        fn holds(&self) -> bool {
            let (keyboard, pointer) = (self.seat.get_keyboard(), self.seat.get_pointer());
            let holds = (
                keyboard.unwrap().is_grabbed(),
                pointer.unwrap().is_grabbed(),
            );
            assert_eq!(holds.0, holds.1);
            holds.0
        }

        /// The left button goes down or up where nothing of a program is.
        fn button(&mut self, state: ButtonState) -> Serial {
            let event = ButtonEvent {
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(0),
                button: 0x110,
                state,
            };
            let pointer = self.seat.get_pointer().unwrap();
            pointer.button(&mut self.server, &event);
            event.serial
        }

        fn move_mouse(&mut self) {
            self.move_mouse_over(None);
        }

        fn move_mouse_over(&mut self, under: Option<&WlSurface>) {
            let event = MotionEvent {
                location: (5., 5.).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(0),
            };
            let pointer = self.seat.get_pointer().unwrap();
            let under = under.map(|surface| (surface.clone(), (0., 0.).into()));
            pointer.motion(&mut self.server, under, &event);
        }

        fn finger_down(&mut self, slot: TouchSlot) -> Serial {
            self.finger_down_on(slot, None)
        }

        fn finger_down_on(&mut self, slot: TouchSlot, under: Option<&WlSurface>) -> Serial {
            let event = DownEvent {
                slot,
                location: (5., 5.).into(),
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(0),
            };
            let under = under.map(|surface| (surface.clone(), (0., 0.).into()));
            fingers::down(&self.seat, &mut self.server, under, &event);
            event.serial
        }

        fn finger_up(&mut self, slot: TouchSlot) {
            let event = UpEvent {
                slot,
                serial: SERIAL_COUNTER.next_serial(),
                time: InputTime::from_millis(0),
            };
            fingers::up(&self.seat, &mut self.server, &event);
        }

        /// A finger goes down on `under`. Whether the first program's menu was closed.
        fn tap(&mut self, under: Option<&WlSurface>) -> bool {
            let mut menu = self.server.open.take().unwrap();
            let (serial, time) = (SERIAL_COUNTER.next_serial(), InputTime::from_millis(0));
            let server = &mut self.server;
            let ended = end_elsewhere(&self.seat, server, &mut menu, under, serial, time);
            self.server.open = Some(menu);
            self.pump();
            assert_eq!(ended, self.apps[0].globals.is_done);
            assert_eq!(ended, !self.holds());
            ended
        }
    }

    /// It stayed, with the keyboard, for a person who has only fingers.
    #[test]
    fn a_menu_ends_with_a_finger_on_another_program_or_on_nothing() {
        for on_another in [true, false] {
            let mut rig = Rig::new();
            let [window, menu] = &rig.server.surfaces[..] else {
                panic!("a window and its menu");
            };
            let (window, menu) = (window.clone(), menu.clone());
            assert!(!rig.tap(Some(&menu)));
            assert!(!rig.tap(Some(&window)), "its program decides");

            let other = rig.apps[1].surface();
            rig.pump();
            assert!(other.is_alive());
            let other = rig.server.surfaces.last().unwrap().clone();
            assert!(rig.tap(on_another.then_some(&other)));
            let keyboard = rig.seat.get_keyboard().unwrap();
            assert_eq!(keyboard.current_focus(), Some(window));
        }
    }

    /// After a click, fingers opened every menu for that click. The pointer still had the menu
    /// before, whose end took the keyboard from the new one.
    #[test]
    fn a_second_menu_for_the_same_press_keeps_the_keyboard() {
        for on_the_first in [false, true] {
            let mut rig = Rig::new();
            let parent = if on_the_first {
                rig.apps[0].menu.as_ref().unwrap().1.clone()
            } else {
                rig.apps[0].close_menu();
                rig.pump();
                rig.window.clone()
            };
            rig.apps[0].open_menu(&parent);
            rig.pump();
            assert!(rig.holds());
            let keyboard = rig.seat.get_keyboard().unwrap();
            let menu = rig.server.surfaces.last().unwrap();
            assert_eq!(keyboard.current_focus().as_ref(), Some(menu));
        }
    }

    /// Nothing held the button that closed a menu, so it could not drag a window.
    #[test]
    fn the_press_that_ends_a_menu_holds_what_it_lands_on() {
        for closed_before in [false, true] {
            let mut rig = Rig::new();
            if closed_before {
                rig.apps[0].close_menu();
                rig.pump();
            }
            let pressed = rig.button(ButtonState::Pressed);
            rig.pump();
            assert!(!rig.seat.get_keyboard().unwrap().is_grabbed());
            assert_eq!(rig.apps[0].globals.is_done, !closed_before);
            assert_eq!(held(&rig.seat, pressed), Some(pressed));
            rig.move_mouse();
            assert_eq!(held(&rig.seat, pressed), Some(pressed));

            let released = rig.button(ButtonState::Released);
            assert_eq!(held(&rig.seat, released), None);
            assert!(!rig.holds());
        }
    }

    /// A window that began to move or resize without one hung on the pointer.
    #[test]
    fn only_a_button_or_finger_that_is_down_holds() {
        let mut rig = Rig::new();
        rig.apps[0].close_menu();
        rig.pump();
        assert!(rig.seat.get_pointer().unwrap().is_grabbed());
        let now = SERIAL_COUNTER.next_serial();
        assert_eq!(held(&rig.seat, now), None, "what the menu left behind");

        let (one, two) = (TouchSlot::from(Some(0)), TouchSlot::from(Some(1)));
        let first = rig.finger_down(one);
        let second = rig.finger_down(two);
        let now = SERIAL_COUNTER.next_serial();
        assert_eq!(held(&rig.seat, first), Some(first));
        assert_eq!(held(&rig.seat, second), Some(first), "the one beside it");
        assert_eq!(held(&rig.seat, now), None, "no finger's press");
        rig.finger_up(one);
        assert!(rig.seat.get_touch().unwrap().has_grab(first));
        for press in [first, second] {
            assert_eq!(held(&rig.seat, press), None, "the first is up again");
        }

        // A move takes the screen from both, and ends with the first.
        let touch = rig.seat.get_touch().unwrap();
        touch.unset_grab(&mut rig.server);
        let again = rig.finger_down(one);
        assert_eq!(held(&rig.seat, again), Some(again), "beside a resting one");
        assert_eq!(held(&rig.seat, second), None, "older than that press");
        rig.finger_up(one);
        rig.finger_up(two);

        rig.move_mouse();
        let before = SERIAL_COUNTER.next_serial();
        let pressed = rig.button(ButtonState::Pressed);
        let moved = SERIAL_COUNTER.next_serial();
        assert_eq!(held(&rig.seat, moved), Some(pressed));
        assert_eq!(held(&rig.seat, before), None, "another press");
        rig.button(ButtonState::Released);
        assert_eq!(held(&rig.seat, moved), None);
    }

    /// With a finger resting elsewhere, the mouse moved no window whose program names no press.
    #[test]
    fn a_program_that_names_no_press_gets_the_one_on_its_window() {
        let mut rig = Rig::new();
        rig.apps[0].close_menu();
        rig.apps[1].surface();
        rig.pump();
        rig.move_mouse();
        let own = rig.server.surfaces.first().unwrap().clone();
        let other = rig.server.surfaces.last().unwrap().clone();
        let slot = TouchSlot::from(Some(0));

        for resting in [None, Some(&other)] {
            let finger = rig.finger_down_on(slot, resting);
            assert_eq!(held_on(&rig.seat, &own), None);
            rig.move_mouse_over(Some(&own));
            let pressed = rig.button(ButtonState::Pressed);
            assert_eq!(held_on(&rig.seat, &own), Some(pressed));
            assert_eq!(held_on(&rig.seat, &other), resting.map(|_| finger));
            rig.button(ButtonState::Released);
            rig.finger_up(slot);
        }
        let finger = rig.finger_down_on(slot, Some(&own));
        assert_eq!(held_on(&rig.seat, &own), Some(finger));
        rig.finger_up(slot);
        assert_eq!(held_on(&rig.seat, &own), None);
    }

    /// The title bar's + opened a window over the menu, and the program waited for it for good.
    #[test]
    fn a_menu_ends_with_a_finger_on_its_own_windows_title_bar() {
        let mut rig = Rig::new();
        let events = EventLoop::<State>::try_new().unwrap();
        let theme = CompTheme::new(Arc::new(DEFAULT_THEME_PAIR.load(true)), true);
        let window = CosmicSurface::from(rig.server.windows[0].clone());
        assert!(!rig.tap(window.wl_surface().as_deref()));

        let bar = CosmicWindow::new(window, events.handle(), theme, Default::default());
        assert!(rig.tap(touched(&PointerFocusTarget::WindowUI(bar)).as_deref()));
    }
}
