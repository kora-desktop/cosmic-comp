//! `lock-check window [popup|drag]`: a window that prints `key CODE` and `button CODE` for what
//! reaches it, and `focus true|false` as the keyboard comes and goes. A press on it opens a
//! popup that grabs the keyboard (`popup up`, then `popup done` or `popup key CODE`), or starts
//! a drag on the next move (`drag up`, then `drag cancelled` or `drag dropped`).
//!
//! `lock-check lock`: locks the session, draws a lock screen on every output, and prints
//! `locked`, each `size WxH` it is given and what reaches it. Esc unlocks it, Delete ends it
//! without unlocking. `lock-check lock silent` draws nothing; `lock-check lock late` draws two
//! seconds after it starts, and prints `drew`.
//!
//! `lock-check ime`: an input method that takes the whole keyboard, as one does while it is
//! active; prints `key CODE` for what it gets.

use std::{fs::File, io::Write, os::fd::AsFd};

use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer,
        wl_data_source, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm,
        wl_shm_pool, wl_surface,
    },
};
use wayland_protocols::{
    ext::session_lock::v1::client::{
        ext_session_lock_manager_v1, ext_session_lock_surface_v1, ext_session_lock_v1,
    },
    xdg::decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
    xdg::shell::client::{xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base},
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2, zwp_input_method_manager_v2, zwp_input_method_v2,
};

const KEY_ESC: u32 = 1;
const KEY_DELETE: u32 = 111;
const WINDOW: [u8; 4] = [60, 90, 160, 255];
const MENU: [u8; 4] = [160, 90, 60, 255];
const LOCK: [u8; 4] = [20, 20, 24, 255];

#[derive(Clone, Copy, PartialEq)]
enum Press {
    Nothing,
    Popup,
    Drag,
}

/// Which `xdg_surface` a configure is for.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Window,
    Popup,
}

struct App {
    qh: QueueHandle<App>,
    globals: GlobalList,
    shm: wl_shm::WlShm,
    compositor: wl_compositor::WlCompositor,
    seat: wl_seat::WlSeat,
    press: Press,
    window: Option<(wl_surface::WlSurface, xdg_surface::XdgSurface)>,
    menu: Option<(
        wl_surface::WlSurface,
        xdg_surface::XdgSurface,
        xdg_popup::XdgPopup,
    )>,
    device: Option<wl_data_device::WlDataDevice>,
    /// The press a drag would start from.
    held: Option<u32>,
    on_menu: bool,
    lock: Option<ext_session_lock_v1::ExtSessionLockV1>,
    lock_surfaces: Vec<wl_surface::WlSurface>,
    /// `lock late`: the lock surfaces still to draw, with their size.
    late: Option<Vec<(usize, (u32, u32))>>,
    drawn: bool,
    done: bool,
    // The pools' files stay open until the compositor has their fds.
    files: Vec<File>,
}

fn say(line: impl std::fmt::Display) {
    println!("{line}");
    std::io::stdout().flush().ok();
}

impl App {
    fn bind<I>(&self, versions: std::ops::RangeInclusive<u32>) -> I
    where
        I: Proxy + 'static,
        App: Dispatch<I, ()>,
    {
        self.globals.bind(&self.qh, versions, ()).expect("global")
    }

    fn draw(&mut self, surface: &wl_surface::WlSurface, (w, h): (u32, u32), rgba: [u8; 4]) {
        let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let path = format!(
            "{dir}/lock-check-{}-{}",
            std::process::id(),
            self.files.len()
        );
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("shm file");
        std::fs::remove_file(&path).expect("unlink shm file");
        let pixels = [rgba[2], rgba[1], rgba[0], rgba[3]].repeat((w * h) as usize);
        file.write_all(&pixels).expect("shm write");
        let pool = (self.shm).create_pool(file.as_fd(), pixels.len() as i32, &self.qh, ());
        let format = wl_shm::Format::Argb8888;
        let (w, h) = (w as i32, h as i32);
        let buffer = pool.create_buffer(0, w, h, w * 4, format, &self.qh, ());
        pool.destroy();
        self.files.push(file);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
    }

    fn open_window(&mut self) {
        let base: xdg_wm_base::XdgWmBase = self.bind(2..=6);
        let surface = self.compositor.create_surface(&self.qh, ());
        let xdg = base.get_xdg_surface(&surface, &self.qh, Role::Window);
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_title("lock-check".into());
        toplevel.set_app_id("lock-check".into());
        // The compositor's header, whose menus the cases open.
        let decorations: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 = self.bind(1..=1);
        decorations
            .get_toplevel_decoration(&toplevel, &self.qh, ())
            .set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        surface.commit();
        self.window = Some((surface, xdg));
        if self.press == Press::Drag {
            let manager: wl_data_device_manager::WlDataDeviceManager = self.bind(3..=3);
            self.device = Some(manager.get_data_device(&self.seat, &self.qh, ()));
        }
    }

    fn open_popup(&mut self, serial: u32) {
        let base: xdg_wm_base::XdgWmBase = self.bind(2..=6);
        let positioner = base.create_positioner(&self.qh, ());
        positioner.set_size(160, 120);
        positioner.set_anchor_rect(40, 40, 1, 1);
        let surface = self.compositor.create_surface(&self.qh, ());
        let xdg = base.get_xdg_surface(&surface, &self.qh, Role::Popup);
        let parent = &self.window.as_ref().expect("a window").1;
        let popup = xdg.get_popup(Some(parent), &positioner, &self.qh, ());
        popup.grab(&self.seat, serial);
        surface.commit();
        self.menu = Some((surface, xdg, popup));
    }

    fn start_drag(&mut self, serial: u32) {
        let manager: wl_data_device_manager::WlDataDeviceManager = self.bind(3..=3);
        let source = manager.create_data_source(&self.qh, ());
        source.offer("text/plain".into());
        source.set_actions(wl_data_device_manager::DndAction::Copy);
        let origin = &self.window.as_ref().expect("a window").0;
        let device = self.device.as_ref().expect("a data device");
        device.start_drag(Some(&source), origin, None, serial);
        say("drag up");
    }

    fn lock(&mut self, silent: bool) {
        let manager: ext_session_lock_manager_v1::ExtSessionLockManagerV1 = self.bind(1..=1);
        let lock = manager.lock(&self.qh, ());
        if silent {
            self.lock = Some(lock);
            return;
        }
        let outputs: Vec<wl_output::WlOutput> = self.globals.contents().with_list(|list| {
            (list.iter().filter(|g| g.interface == "wl_output"))
                .map(|g| {
                    self.globals
                        .registry()
                        .bind(g.name, g.version.min(4), &self.qh, ())
                })
                .collect()
        });
        for (index, output) in outputs.iter().enumerate() {
            let surface = self.compositor.create_surface(&self.qh, ());
            lock.get_lock_surface(&surface, output, &self.qh, index);
            self.lock_surfaces.push(surface);
        }
        self.lock = Some(lock);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let conn = Connection::connect_to_env().expect("no Wayland display");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();
    let mut app = App {
        shm: globals.bind(&qh, 1..=1, ()).expect("wl_shm"),
        compositor: globals.bind(&qh, 4..=6, ()).expect("compositor"),
        seat: globals.bind(&qh, 5..=9, ()).expect("wl_seat"),
        qh: qh.clone(),
        globals,
        press: match args[..] {
            [_, "popup"] => Press::Popup,
            [_, "drag"] => Press::Drag,
            _ => Press::Nothing,
        },
        window: None,
        menu: None,
        device: None,
        held: None,
        on_menu: false,
        lock: None,
        lock_surfaces: Vec::new(),
        late: (args[..] == ["lock", "late"]).then(Vec::new),
        drawn: false,
        done: false,
        files: Vec::new(),
    };
    match args.first() {
        Some(&"window") => app.open_window(),
        Some(&"lock") => app.lock(args.get(1) == Some(&"silent")),
        Some(&"ime") => {
            let manager: zwp_input_method_manager_v2::ZwpInputMethodManagerV2 = app.bind(1..=1);
            manager
                .get_input_method(&app.seat, &qh, ())
                .grab_keyboard(&qh, ());
            say("ime up");
        }
        _ => panic!("usage: lock-check window [popup|drag] | lock [silent|late] | ime"),
    }
    if args[0] != "ime" {
        app.seat.get_keyboard(&qh, ());
        app.seat.get_pointer(&qh, ());
    }
    let born = std::time::Instant::now();
    while app.late.is_some() && !app.done {
        queue.roundtrip(&mut app).expect("roundtrip");
        if born.elapsed() >= std::time::Duration::from_secs(2) {
            for (index, size) in app.late.take().unwrap_or_default() {
                let surface = app.lock_surfaces[index].clone();
                app.draw(&surface, size, LOCK);
            }
            say("drew");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    while !app.done {
        queue.blocking_dispatch(&mut app).expect("dispatch");
    }
    if let Some(lock) = app.lock.take() {
        lock.unlock_and_destroy();
        conn.roundtrip().expect("roundtrip");
        say("unlocked");
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                app.on_menu = app.menu.as_ref().is_some_and(|(menu, ..)| *menu == surface);
                say("focus true");
            }
            wl_keyboard::Event::Leave { .. } => say("focus false"),
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                say(format_args!(
                    "{}key {key}",
                    if app.on_menu { "popup " } else { "" }
                ));
                app.done |= key == KEY_ESC && app.lock.is_some();
                if key == KEY_DELETE && app.lock.is_some() {
                    say("died");
                    std::process::exit(1);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Button {
                serial,
                button,
                state: WEnum::Value(wl_pointer::ButtonState::Pressed),
                ..
            } => {
                say(format_args!("button {button}"));
                match app.press {
                    Press::Popup if app.menu.is_none() => app.open_popup(serial),
                    Press::Drag => app.held = Some(serial),
                    _ => {}
                }
            }
            wl_pointer::Event::Motion { .. } => {
                if let Some(serial) = app.held.take() {
                    app.start_drag(serial);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, Role> for App {
    fn event(
        app: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        role: &Role,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        xdg.ack_configure(serial);
        match (role, &app.window, &app.menu) {
            (Role::Window, Some((window, _)), _) => {
                let window = window.clone();
                if app.drawn {
                    window.commit();
                } else {
                    app.drawn = true;
                    app.draw(&window, (640, 400), WINDOW);
                }
            }
            (Role::Popup, _, Some((menu, ..))) => {
                let menu = menu.clone();
                app.draw(&menu, (160, 120), MENU);
                say("popup up");
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_popup::XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event
            && let Some((surface, xdg, popup)) = app.menu.take()
        {
            say("popup done");
            popup.destroy();
            xdg.destroy();
            surface.destroy();
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        app.done |= matches!(event, xdg_toplevel::Event::Close);
        if let xdg_toplevel::Event::Configure { states, .. } = event
            && states.contains(&(xdg_toplevel::State::Resizing as u8))
        {
            say("resizing");
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        base: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_source::WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Cancelled => say("drag cancelled"),
            wl_data_source::Event::DndDropPerformed => say("drag dropped"),
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for App {
    fn event(
        _: &mut Self,
        _: &wl_data_device::WlDataDevice,
        _: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, ()),
    ]);
}

impl Dispatch<ext_session_lock_v1::ExtSessionLockV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ext_session_lock_v1::ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => say("locked"),
            ext_session_lock_v1::Event::Finished => panic!("the session is already locked"),
            _ => {}
        }
    }
}

impl Dispatch<ext_session_lock_surface_v1::ExtSessionLockSurfaceV1, usize> for App {
    fn event(
        app: &mut Self,
        lock: &ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            lock.ack_configure(serial);
            say(format_args!("size {width}x{height}"));
            if let Some(late) = app.late.as_mut() {
                late.push((*index, (width, height)));
                return;
            }
            let surface = app.lock_surfaces[*index].clone();
            app.draw(&surface, (width, height), LOCK);
        }
    }
}

impl Dispatch<zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2, ()> for App {
    fn event(
        _: &mut Self,
        _: &zwp_input_method_keyboard_grab_v2::ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_input_method_keyboard_grab_v2::Event::Key {
            key,
            state: WEnum::Value(wl_keyboard::KeyState::Pressed),
            ..
        } = event
        {
            say(format_args!("key {key}"));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_output::WlOutput);
delegate_noop!(App: ignore wl_data_offer::WlDataOffer);
delegate_noop!(App: ignore wl_data_device_manager::WlDataDeviceManager);
delegate_noop!(App: ignore xdg_positioner::XdgPositioner);
delegate_noop!(App: ignore zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
delegate_noop!(App: ignore ext_session_lock_manager_v1::ExtSessionLockManagerV1);
delegate_noop!(App: ignore zwp_input_method_manager_v2::ZwpInputMethodManagerV2);
delegate_noop!(App: ignore zwp_input_method_v2::ZwpInputMethodV2);
