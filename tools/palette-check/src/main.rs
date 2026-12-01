//! `palette-check [N] [--maximized]`: a window that publishes N commands (60 by default)
//! through `kora_app_commands_v1`, in a few sections, and asks for the shell palette when P is
//! pressed in it, as an app's own Ctrl+K does. It prints `mapped` once drawn, `keyboard enter`,
//! `palette` when it asks, and `invoke ID` for each command the palette runs.

use std::{fs::File, io::Write, os::fd::AsFd, process::exit};

use cosmic_protocols::kora_app_commands::v1::client::{
    kora_app_commands_handle_v1::{self, CommandFlags, KoraAppCommandsHandleV1},
    kora_app_commands_v1::KoraAppCommandsV1,
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool,
        wl_surface,
    },
};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// evdev's KEY_P.
const KEY_P: u32 = 25;
const SECTIONS: [&str; 4] = ["Document", "Layout", "Insert", "Review"];

struct App {
    qh: QueueHandle<App>,
    shm: wl_shm::WlShm,
    seat: wl_seat::WlSeat,
    surface: wl_surface::WlSurface,
    commands: KoraAppCommandsHandleV1,
    size: (u32, u32),
    drawn: bool,
    done: bool,
    files: Vec<File>,
}

impl App {
    fn draw(&mut self) {
        let (w, h) = self.size;
        let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let path = format!("{dir}/palette-check-{}", std::process::id());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("shm file");
        std::fs::remove_file(&path).expect("unlink shm file");
        let row: Vec<u8> = [0x48, 0x40, 0x38, 0xff]
            .iter()
            .copied()
            .cycle()
            .take(w as usize * 4)
            .collect();
        for _ in 0..h {
            file.write_all(&row).expect("shm write");
        }
        let pool = self
            .shm
            .create_pool(file.as_fd(), (w * h * 4) as i32, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            w as i32,
            h as i32,
            w as i32 * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        pool.destroy();
        self.files.push(file);
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage_buffer(0, 0, w as i32, h as i32);
        self.surface.commit();
    }
}

fn say(line: &str) {
    println!("{line}");
    std::io::stdout().flush().ok();
}

fn main() {
    let mut count = 60usize;
    let mut maximized = false;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--maximized" => maximized = true,
            n => match n.parse() {
                Ok(n) if (1..=256).contains(&n) => count = n,
                _ => {
                    eprintln!("usage: palette-check [1..256] [--maximized]");
                    exit(2);
                }
            },
        }
    }

    let conn = Connection::connect_to_env().expect("no Wayland display");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).expect("compositor");
    let shm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
    let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=9, ()).expect("wl_seat");
    seat.get_keyboard(&qh, ());
    let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 2..=6, ()).expect("xdg_wm_base");
    let manager: KoraAppCommandsV1 = globals.bind(&qh, 1..=2, ()).expect("kora_app_commands_v1");

    let surface = compositor.create_surface(&qh, ());
    let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = xdg.get_toplevel(&qh, ());
    toplevel.set_title("Palette check".into());
    toplevel.set_app_id("palette-check".into());
    if maximized {
        toplevel.set_maximized();
    }

    let commands = manager.get_commands(&toplevel, &qh, ());
    for at in 0..count {
        let section = SECTIONS[at * SECTIONS.len() / count];
        commands.add_command(
            format!("check.command-{at:03}"),
            format!("Command {:02}", at + 1),
            String::new(),
            section.into(),
            String::new(),
            CommandFlags::empty(),
        );
    }
    commands.done(1);
    surface.commit();

    let mut app = App {
        qh,
        shm,
        seat,
        surface,
        commands,
        size: (900, 600),
        drawn: false,
        done: false,
        files: Vec::new(),
    };
    while !app.done {
        queue.blocking_dispatch(&mut app).expect("dispatch");
    }
    say("exit");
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
            wl_keyboard::Event::Enter { .. } => say("keyboard enter"),
            wl_keyboard::Event::Key {
                serial,
                key: KEY_P,
                state: WEnum::Value(wl_keyboard::KeyState::Pressed),
                ..
            } => {
                app.commands.request_palette(&app.seat, serial);
                say("palette");
            }
            _ => {}
        }
    }
}

impl Dispatch<KoraAppCommandsHandleV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &KoraAppCommandsHandleV1,
        event: kora_app_commands_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let kora_app_commands_handle_v1::Event::Invoke { id, .. } = event {
            say(&format!("invoke {id}"));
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

impl Dispatch<xdg_toplevel::XdgToplevel, ()> for App {
    fn event(
        app: &mut Self,
        _: &xdg_toplevel::XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                app.size = (width as u32, height as u32);
            }
            xdg_toplevel::Event::Close => app.done = true,
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for App {
    fn event(
        app: &mut Self,
        xdg: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let xdg_surface::Event::Configure { serial } = event else {
            return;
        };
        xdg.ack_configure(serial);
        // Each configure may carry a new size: draw at it.
        app.draw();
        if !app.drawn {
            app.drawn = true;
            say("mapped");
        }
    }
}

delegate_noop!(App: ignore wl_compositor::WlCompositor);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_shm_pool::WlShmPool);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore KoraAppCommandsV1);
