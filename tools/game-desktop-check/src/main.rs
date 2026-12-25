//! `game-desktop-check play x11|wayland APP_ID [CMD...]`: stands in for a game launcher. It
//! starts a fullscreen red game with a small green dialog, registers it, asks for game mode,
//! and then runs CMD, whose window counts as the game's own because the launcher started it. As a
//! launcher that pauses games does, it asks for the game again each time its desktop is shown, and
//! when the game opens a window while game mode does not say it shows the game. The game opens one
//! once a file `$XDG_RUNTIME_DIR/game-window` is there, violet and full screen from the start if
//! `game-window-fills` is there too. Prints game mode's `state ACTIVE APP_ID`.
//! `APP_ID:NAME` names the game's windows NAME and NAME-tool instead of `game`. A game named
//! `violet` has that colour, and one named `small` opens a small window that it does not fill the
//! screen with itself, and a violet one later. It opens no window while a file
//! `$XDG_RUNTIME_DIR/hold-NAME` is there.
//! With a file `$XDG_RUNTIME_DIR/register-late` it fills the screen before game mode knows of it.
//! Without CMD a Wayland game prints `keyboard enter|leave`. Once a file `$XDG_RUNTIME_DIR/leave-NAME`
//! is there it leaves full screen.
//!
//! `game-desktop-check window APP_ID [fullscreen|grey|header|game|wide|busy]`: a blue window, red when fullscreen, that prints `keyboard
//! enter|leave`. A `busy` one draws all the time. Once a file `$XDG_RUNTIME_DIR/ask-APP_ID` is there it asks for an activation token
//! and activates itself, as an app does when the shell starts it again. `quit-APP_ID` closes it.
//! `rename-APP_ID` gives it another app id, renamed.APP_ID, and an icon by name. With `header` the
//! compositor draws its header. With `game` its process is a registered game's, so game mode takes the window.
//!
//! `game-desktop-check windowed`: ends game mode, which makes its game an ordinary window again.
//!
//! `game-desktop-check prompt NAME [panel|leaves]`: an overlay that holds the keyboard, as a menu or a
//! password prompt does, until a file `$XDG_RUNTIME_DIR/quit-NAME` is there. Prints `keyboard
//! enter|leave`. As a `panel` it has the keyboard on demand. One that `leaves` quits once the
//! keyboard goes elsewhere, as some launchers do.
//!
//! `game-desktop-check show-desktop`: sets the windows aside, as the taskbar does.
//!
//! `game-desktop-check sticky APP_ID`: keeps the window on every desktop.
//!
//! `game-desktop-check unfullscreen APP_ID`: takes the window out of full screen, as the taskbar does.
//!
//! `game-desktop-check activate APP_ID`: activates the window as a taskbar does.
//!
//! `game-desktop-check switcher APP_ID`: the same from an overlay that holds the keyboard and
//! goes away after it, as a window switcher does.
//!
//! `game-desktop-check launcher`: asks game mode for the launcher, as its "return to the desktop"
//! does. `game-desktop-check window inc.kora.grid fullscreen` stands in for the launcher's window.
//!
//! `game-desktop-check last-game`: prints `last game PROCESS` for the game that last had the keyboard,
//! now and with each change.
//!
//! `game-desktop-check running-games`: prints `on screen: PROCESS...` for the running games that are
//! on screen, now and with each change. `game-desktop-check show-game PROCESS` asks for one, and
//! prints `shown true|false` as answered.
//!
//! `game-desktop-check mode`: prints `mode ACTIVE ON_SCREEN` of game mode, now and with each change.
//!
//! `game-desktop-check key [nobody]`: hears the launcher key as a launcher does and prints
//! `launcher key`. With `nobody` it answers that no launcher is there.
//!
//! `game-desktop-check bar`: a violet taskbar that hides while a window fills the screen and comes
//! up at the bottom edge.
//!
//! `game-desktop-check together APP_ID APP_ID`: whether two windows are on one desktop, `yes` or `no`.
//!
//! `game-desktop-check count FILE RRGGBB`: how many pixels of a capture (PPM) have that colour.

use std::{
    collections::HashMap,
    fs::File,
    io::Write,
    os::fd::AsFd,
    process::{Command, exit},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use cosmic_protocols::{
    toplevel_info::v1::client::{zcosmic_toplevel_handle_v1, zcosmic_toplevel_info_v1},
    toplevel_management::v1::client::zcosmic_toplevel_manager_v1,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::ObjectId,
    delegate_noop, event_created_child,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer, wl_compositor, wl_keyboard, wl_registry, wl_seat, wl_shm, wl_shm_pool,
        wl_surface,
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1, ext_foreign_toplevel_list_v1,
        },
        workspace::v1::client::{
            ext_workspace_group_handle_v1, ext_workspace_handle_v1, ext_workspace_manager_v1,
        },
    },
    xdg::{
        activation::v1::client::{xdg_activation_token_v1, xdg_activation_v1},
        decoration::zv1::client::{zxdg_decoration_manager_v1, zxdg_toplevel_decoration_v1},
        shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base},
        toplevel_icon::v1::client::{xdg_toplevel_icon_manager_v1, xdg_toplevel_icon_v1},
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1,
    zwlr_layer_surface_v1::{self, KeyboardInteractivity},
};
use x11rb::{
    connection::Connection as _,
    protocol::xproto::{
        AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, PropMode,
        WindowClass,
    },
    wrapper::ConnectionExt as _,
};

#[allow(non_upper_case_globals, non_camel_case_types, clippy::all)]
mod auto_hide {
    use wayland_client;
    use wayland_client::protocol::*;
    pub mod __interfaces {
        use wayland_client::backend as wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("../../resources/protocols/layer-auto-hide.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("../../resources/protocols/layer-auto-hide.xml");
}
use auto_hide::{layer_auto_hide_manager_v1, layer_auto_hide_v1};

/// Game mode's id for the launcher itself.
const LAUNCHER: u32 = 769;
const WINDOWED_GAME: u32 = 77;
/// A `RunningGames` entry: process, app id, session, workspace, output, on screen.
type RunningGame = (u32, u32, u32, String, String, bool);
const RED: [u8; 3] = [0xe0, 0x20, 0x20];
const GREEN: [u8; 3] = [0x20, 0xc0, 0x40];
const VIOLET: [u8; 3] = [0x90, 0x30, 0xd0];
const BLUE: [u8; 3] = [0x20, 0x50, 0xe0];
const GREY: [u8; 3] = [0x80, 0x80, 0x80];

fn say(line: &str) {
    println!("{line}");
    std::io::stdout().flush().ok();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["play", kind, game, cmd @ ..] => play(kind, game, cmd),
        ["game", "x11", game] => x11_game(named(game)),
        ["game", "wayland", game] => Client::new().game(named(game).1),
        ["window", app_id, how @ ..] => Client::new().window(app_id, how),
        ["activate", app_id] => Client::new().activate(app_id),
        ["switcher", app_id] => Client::new().switcher(app_id),
        ["close", app_id] => Client::new().close(app_id),
        ["prompt", name, how @ ..] => Client::new().prompt(name, how),
        ["show-desktop"] => show_desktop(),
        ["windowed"] => windowed(),
        ["sticky", app_id] => Client::new().sticky(app_id),
        ["unfullscreen", app_id] => Client::new().unfullscreen(app_id),
        ["open", app_id] => Client::new().open(app_id),
        ["launcher"] => ask_for_launcher(),
        ["last-game"] => last_game(),
        ["running-games"] => running_games(),
        ["show-game", process] => show_game(process.parse().expect("a process")),
        ["mode"] => mode(),
        ["asker", how] => asker(how),
        ["key"] => key_hearer(false),
        ["key", "nobody"] => key_hearer(true),
        ["bar"] => Client::new().bar(),
        ["together", a, b] => Client::new().together(a, b),
        ["count", file, colour] => count(file, colour),
        _ => {
            eprintln!(
                "usage: game-desktop-check play | window | activate | switcher | prompt | show-desktop | sticky | close | open | launcher | last-game | running-games | show-game | mode | windowed | asker | bar | together | count | key"
            );
            exit(2);
        }
    }
}

fn game_mode() -> zbus::blocking::Proxy<'static> {
    let bus = zbus::blocking::Connection::session().expect("the private bus");
    zbus::blocking::Proxy::new(
        &bus,
        "inc.kora.GameMode",
        "/inc/kora/GameMode",
        "inc.kora.GameMode",
    )
    .expect("game mode")
}

fn show_desktop() {
    let bus = zbus::blocking::Connection::session().expect("the private bus");
    let (name, path) = ("inc.kora.Overview1", "/inc/kora/Overview1");
    bus.call_method(Some(name), path, Some(name), "ShowDesktop", &(true,))
        .expect("show the desktop");
    say("desktop");
}

fn windowed() {
    game_mode()
        .call_method("ExitGameMode", &())
        .expect("end game mode");
    say("windowed");
}

fn last_game() {
    let proxy = game_mode();
    let changes = proxy.receive_property_changed::<u32>("LastGameProcess");
    let now: u32 = proxy
        .get_property("LastGameProcess")
        .expect("LastGameProcess");
    say(&format!("last game {now}"));
    for change in changes {
        say(&format!("last game {}", change.get().expect("a process")));
    }
}

fn running_games() {
    let proxy = game_mode();
    let on_screen = |games: Vec<RunningGame>| {
        let shown = (games.iter()).filter(|(.., shown)| *shown);
        let mut shown: Vec<_> = shown.map(|(process, ..)| *process).collect();
        shown.sort_unstable();
        let shown: Vec<_> = shown.iter().map(u32::to_string).collect();
        say(&format!("on screen: {}", shown.join(" ")));
    };
    let changes = proxy.receive_property_changed::<Vec<RunningGame>>("RunningGames");
    on_screen(proxy.get_property("RunningGames").expect("RunningGames"));
    for change in changes {
        on_screen(change.get().expect("the running games"));
    }
}

fn show_game(process: u32) {
    let answer = game_mode()
        .call_method("ShowGame", &(process,))
        .expect("show the game");
    say("asked to show");
    let shown: bool = answer.body().deserialize().unwrap_or(false);
    say(&format!("shown {shown}"));
}

fn mode() {
    let proxy = game_mode();
    let get = |name| proxy.get_property::<bool>(name).unwrap_or(false);
    let mut last = None;
    loop {
        let now = (get("Active"), get("OnScreen"));
        if last.replace(now) != Some(now) {
            say(&format!("mode {} {}", now.0, now.1));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ask_for_launcher() {
    game_mode()
        .call_method("EnterGameMode", &(LAUNCHER,))
        .expect("ask for the launcher");
    say("asked for the launcher");
}

/// Hears the launcher key for launchers: with `nobody` it says that none is there.
fn key_hearer(nobody: bool) {
    let proxy = game_mode();
    let keys = proxy
        .receive_signal("LauncherKeyPressed")
        .expect("LauncherKeyPressed");
    say("hears the key");
    for signal in keys {
        let pressed: bool = signal.body().deserialize().expect("an edge");
        if !pressed {
            say("launcher key");
            if nobody {
                (proxy.call_method("LauncherKeyUnheard", &())).expect("say so");
            }
        }
    }
}

/// Asked before a game's window closes, as its launcher is: `taken`, `refused` or `silent`, until
/// the check wants it gone, or `late`, which is `taken` once a file `asker-answers` is there.
/// Opens the launcher's window, a red one, when the check asks for it.
fn asker(how: &str) {
    let proxy = game_mode();
    let requests = proxy
        .receive_signal("AppCloseRequested")
        .expect("AppCloseRequested");
    proxy
        .call_method("SetCloseAsker", &(true,))
        .expect("register");
    say("asker up");
    std::thread::spawn(|| {
        while std::fs::remove_file(runtime_file("asker-window")).is_err() {
            std::thread::sleep(Duration::from_millis(50));
        }
        Client::new().window("inc.kora.grid", &["red"]);
    });
    std::thread::spawn(|| {
        while std::fs::remove_file(runtime_file("asker-leave")).is_err() {
            std::thread::sleep(Duration::from_millis(50));
        }
        say("asker gone");
        exit(0);
    });
    let last = Arc::new(AtomicU32::new(0));
    std::thread::spawn({
        let (proxy, last) = (proxy.clone(), last.clone());
        move || loop {
            std::thread::sleep(Duration::from_millis(50));
            if std::fs::remove_file(runtime_file("asker-over")).is_ok() {
                proxy
                    .call_method("AnswerAppClose", &(last.load(Ordering::Relaxed), false))
                    .expect("answer");
            }
        }
    });
    for signal in requests {
        let (request, _workspace, app_id, process): (u32, String, u32, u32) =
            signal.body().deserialize().expect("request");
        last.store(request, Ordering::Relaxed);
        say(&format!("asked about {app_id}"));
        say(&format!("asked about process {process}"));
        while how == "late" && std::fs::remove_file(runtime_file("asker-answers")).is_err() {
            std::thread::sleep(Duration::from_millis(20));
        }
        if how != "silent" {
            proxy
                .call_method("AnswerAppClose", &(request, how != "refused"))
                .expect("answer");
            say("answered");
        }
    }
}

/// The id and the name of `APP_ID[:NAME]`.
fn named(game: &str) -> (u32, &str) {
    let (app_id, name) = game.split_once(':').unwrap_or((game, "game"));
    (app_id.parse().expect("app id"), name)
}

fn colour_of(name: &str) -> [u8; 3] {
    if name == "violet" { VIOLET } else { RED }
}

/// The size of a game's window that does not ask for the whole screen.
fn small(name: &str) -> Option<(u32, u32)> {
    (name == "small").then_some((500, 300))
}

fn register(proxy: &zbus::blocking::Proxy<'_>, app_id: u32, pid: rustix::process::Pid) {
    let pidfd = rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
        .expect("the game's pidfd");
    proxy
        .call_method(
            "RegisterGameProcess",
            &(app_id, zbus::zvariant::Fd::from(pidfd.as_fd())),
        )
        .expect("register the game");
}

/// Set for a game whose output no app of its launcher shares.
const GAME_TALKS: &str = "GAME_TALKS";

fn play(kind: &str, name: &str, cmd: &[&str]) {
    let app_id = named(name).0;
    let me = std::env::current_exe().expect("own path");
    let mut game = Command::new(me);
    game.args(["game", kind, name]);
    if cmd.is_empty() {
        game.env(GAME_TALKS, "1");
    }
    let mut game = game.spawn().expect("the game");
    say(&format!("game process {}", game.id()));
    let proxy = game_mode();
    // Its window can be there before game mode knows the game.
    if std::fs::exists(runtime_file("register-late")).unwrap_or(false) {
        std::thread::sleep(Duration::from_millis(1500));
    }
    register(&proxy, app_id, rustix::process::Pid::from_child(&game));
    // Give the game's window time to be an ordinary one first, as one that starts slowly is.
    std::thread::sleep(Duration::from_millis(700));
    proxy
        .call_method("EnterGameMode", &(app_id,))
        .expect("enter game mode");
    let mut entered = false;
    for _ in 0..100 {
        entered = proxy.get_property::<bool>("Active").unwrap_or(false);
        if entered {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    say(if entered { "game mode" } else { "no game mode" });
    std::thread::spawn({
        let proxy = proxy.clone();
        move || {
            for signal in proxy.receive_signal("StateChanged").expect("StateChanged") {
                let (active, app): (bool, u32) = signal.body().deserialize().expect("state");
                say(&format!("state {active} {app}"));
            }
        }
    });
    std::thread::spawn(move || pull_up(&proxy, app_id));
    let mut app = cmd.split_first().map(|(program, args)| {
        std::thread::sleep(Duration::from_millis(500));
        Command::new(program).args(args).spawn().expect("the app")
    });
    game.wait().ok();
    if let Some(app) = &mut app {
        app.wait().ok();
    }
}

fn pull_up(proxy: &zbus::blocking::Proxy<'_>, app_id: u32) {
    let get = |name| proxy.get_property::<bool>(name).unwrap_or(false);
    let mut shown = true;
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let now = get("OnScreen");
        let shows_game =
            get("Active") && proxy.get_property::<u32>("ActiveAppId").ok() == Some(app_id);
        let new_window = std::fs::remove_file(runtime_file("game-window-open")).is_ok();
        if (now && !shown) || (new_window && !shows_game) {
            proxy
                .call_method("EnterGameMode", &(app_id,))
                .expect("enter game mode");
            say("asked for the game");
        }
        shown = now;
    }
}

fn runtime_file(name: &str) -> String {
    let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
    format!("{dir}/{name}")
}

/// The game loads for as long as the check wants.
fn load(name: &str) {
    let hold = runtime_file(&format!("hold-{name}"));
    while std::fs::exists(&hold).unwrap_or(false) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether the check wants another window of the game; `opened` then tells the launcher.
fn wants_window() -> bool {
    std::fs::remove_file(runtime_file("game-window")).is_ok()
}

/// Whether the game leaves full screen by itself, as some do without the keyboard.
fn wants_to_leave(name: &str) -> bool {
    std::fs::remove_file(runtime_file(&format!("leave-{name}"))).is_ok()
}

/// Whether that window fills the screen from the start.
fn window_fills() -> bool {
    std::fs::remove_file(runtime_file("game-window-fills")).is_ok()
}

/// The colour of the window that the game `name` opens later.
fn later_colour(name: &str, fills: bool) -> [u8; 3] {
    if fills || small(name).is_some() {
        VIOLET
    } else {
        RED
    }
}

fn opened() {
    File::create(runtime_file("game-window-open")).expect("window file");
    say("game window");
}

fn x11_game((app_id, name): (u32, &str)) {
    load(name);
    let class = |suffix: &str| format!("{name}{suffix}\0{name}{suffix}\0").into_bytes();
    let (conn, screen) = x11rb::connect(None).expect("no X display");
    let screen = &conn.setup().roots[screen];
    let atom = |name: &str| {
        conn.intern_atom(false, name.as_bytes())
            .expect("intern")
            .reply()
            .expect("atom")
            .atom
    };
    let (state, fullscreen) = (atom("_NET_WM_STATE"), atom("_NET_WM_STATE_FULLSCREEN"));
    let (steam_game, wm_pid) = (atom("STEAM_GAME"), atom("_NET_WM_PID"));
    let window = |rgb: [u8; 3], w: u16, h: u16, class: &[u8]| {
        let id = conn.generate_id().expect("id");
        let pixel = u32::from_be_bytes([0, rgb[0], rgb[1], rgb[2]]);
        conn.create_window(
            screen.root_depth,
            id,
            screen.root,
            0,
            0,
            w,
            h,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &CreateWindowAux::new().background_pixel(pixel),
        )
        .expect("create");
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            class,
        )
        .expect("class");
        conn.change_property32(
            PropMode::REPLACE,
            id,
            wm_pid,
            AtomEnum::CARDINAL,
            &[std::process::id()],
        )
        .expect("pid");
        id
    };
    let (w, h) = small(name).map_or(
        (screen.width_in_pixels, screen.height_in_pixels),
        |(w, h)| (w as u16, h as u16),
    );
    let game = window(colour_of(name), w, h, &class(""));
    conn.change_property32(
        PropMode::REPLACE,
        game,
        steam_game,
        AtomEnum::CARDINAL,
        &[app_id],
    )
    .expect("game id");
    if small(name).is_none() {
        conn.change_property32(
            PropMode::REPLACE,
            game,
            state,
            AtomEnum::ATOM,
            &[fullscreen],
        )
        .expect("fullscreen");
    }
    conn.map_window(game).expect("map");
    conn.flush().expect("flush");
    std::thread::sleep(Duration::from_secs(2));
    let dialog = window(GREEN, 300, 200, b"dialog\0dialog\0");
    conn.change_property32(
        PropMode::REPLACE,
        dialog,
        AtomEnum::WM_TRANSIENT_FOR,
        AtomEnum::WINDOW,
        &[game],
    )
    .expect("transient");
    conn.map_window(dialog).expect("map");
    conn.flush().expect("flush");
    say("game mapped");
    while !wants_window() {
        std::thread::sleep(Duration::from_millis(100));
        if wants_to_leave(name) {
            let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
            let leave = ClientMessageEvent::new(32, game, state, [0, fullscreen, 0, 1, 0]);
            conn.send_event(false, screen.root, mask, leave)
                .expect("leave full screen");
            conn.flush().expect("flush");
        }
    }
    let fills = window_fills();
    let (w, h) = if fills {
        (screen.width_in_pixels, screen.height_in_pixels)
    } else {
        (640, 400)
    };
    let second = window(later_colour(name, fills), w, h, &class("-tool"));
    if fills {
        conn.change_property32(
            PropMode::REPLACE,
            second,
            state,
            AtomEnum::ATOM,
            &[fullscreen],
        )
        .expect("fullscreen");
    }
    conn.change_property32(
        PropMode::REPLACE,
        second,
        steam_game,
        AtomEnum::CARDINAL,
        &[app_id],
    )
    .expect("game id");
    conn.map_window(second).expect("map");
    conn.flush().expect("flush");
    opened();
    while conn.wait_for_event().is_ok() {}
}

struct Surface {
    surface: wl_surface::WlSurface,
    rgb: [u8; 3],
    size: (u32, u32),
    drawn: Option<(u32, u32)>,
}

struct App {
    qh: QueueHandle<App>,
    shm: wl_shm::WlShm,
    surfaces: HashMap<u32, Surface>,
    /// Foreign toplevels, with the app id once known.
    windows: Vec<(
        ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
        String,
    )>,
    /// The desktop each window is on.
    desktops: HashMap<ObjectId, ObjectId>,
    token: Option<String>,
    /// Prints what happens to its windows; a game shares its output with the launcher's app.
    talks: bool,
    /// Quits once the keyboard goes elsewhere.
    leaves: bool,
    // The pools' files stay open until the compositor has their fds.
    files: Vec<File>,
}

struct Client {
    globals: GlobalList,
    queue: EventQueue<App>,
    qh: QueueHandle<App>,
    app: App,
    seat: wl_seat::WlSeat,
    next: u32,
}

impl Client {
    fn new() -> Self {
        let conn = Connection::connect_to_env().expect("no Wayland display");
        let (globals, queue) = registry_queue_init::<App>(&conn).expect("registry");
        let qh = queue.handle();
        let shm = globals.bind(&qh, 1..=1, ()).expect("wl_shm");
        let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=9, ()).expect("wl_seat");
        seat.get_keyboard(&qh, ());
        let app = App {
            qh: qh.clone(),
            shm,
            surfaces: HashMap::new(),
            windows: Vec::new(),
            desktops: HashMap::new(),
            token: None,
            talks: false,
            leaves: false,
            files: Vec::new(),
        };
        Self {
            globals,
            queue,
            qh,
            app,
            seat,
            next: 0,
        }
    }

    fn surface(&mut self, rgb: [u8; 3], size: (u32, u32)) -> (u32, wl_surface::WlSurface) {
        let compositor: wl_compositor::WlCompositor =
            self.globals.bind(&self.qh, 4..=6, ()).expect("compositor");
        let surface = compositor.create_surface(&self.qh, ());
        let id = self.next;
        self.next += 1;
        self.app.surfaces.insert(
            id,
            Surface {
                surface: surface.clone(),
                rgb,
                size,
                drawn: None,
            },
        );
        (id, surface)
    }

    fn toplevel(
        &mut self,
        rgb: [u8; 3],
        size: (u32, u32),
        app_id: &str,
        parent: Option<&xdg_toplevel::XdgToplevel>,
    ) -> (wl_surface::WlSurface, xdg_toplevel::XdgToplevel) {
        let base: xdg_wm_base::XdgWmBase =
            self.globals.bind(&self.qh, 2..=6, ()).expect("xdg_wm_base");
        let (id, surface) = self.surface(rgb, size);
        let toplevel = base
            .get_xdg_surface(&surface, &self.qh, id)
            .get_toplevel(&self.qh, id);
        toplevel.set_app_id(app_id.into());
        toplevel.set_title(app_id.into());
        toplevel.set_parent(parent);
        (surface, toplevel)
    }

    fn turn(&mut self) {
        self.queue.roundtrip(&mut self.app).expect("roundtrip");
        std::thread::sleep(Duration::from_millis(30));
    }

    fn game(mut self, name: &str) {
        self.app.talks = std::env::var_os(GAME_TALKS).is_some();
        load(name);
        let size = small(name).unwrap_or((1280, 720));
        let (surface_of_game, game) = self.toplevel(colour_of(name), size, name, None);
        if small(name).is_none() {
            game.set_fullscreen(None);
        }
        surface_of_game.commit();
        for _ in 0..60 {
            self.turn();
        }
        let (surface, _dialog) = self.toplevel(GREEN, (300, 200), "game-dialog", Some(&game));
        surface.commit();
        say("game mapped");
        while !wants_window() {
            self.turn();
            if wants_to_leave(name) {
                game.unset_fullscreen();
                surface_of_game.commit();
            }
        }
        let tool = format!("{name}-tool");
        let fills = window_fills();
        let (surface, second) = self.toplevel(later_colour(name, fills), (640, 400), &tool, None);
        if fills {
            second.set_fullscreen(None);
        }
        surface.commit();
        self.turn();
        opened();
        loop {
            self.turn();
        }
    }

    fn window(mut self, app_id: &str, how: &[&str]) {
        self.app.talks = true;
        let fullscreen = how.contains(&"fullscreen");
        let colour = if fullscreen || how.contains(&"red") {
            RED
        } else if how.contains(&"grey") {
            GREY
        } else {
            BLUE
        };
        if how.contains(&"game") {
            let game_mode = game_mode();
            register(&game_mode, WINDOWED_GAME, rustix::process::getpid());
            say(&format!("game process {}", std::process::id()));
            if how.contains(&"beside") {
                // Before it has a window: that opens as any other's, on the desktop on screen.
                game_mode
                    .call_method("ExitGameMode", &())
                    .expect("end game mode");
            }
        }
        let width = if how.contains(&"wide") { 1100 } else { 700 };
        let (surface, toplevel) = self.toplevel(colour, (width, 500), app_id, None);
        if fullscreen {
            toplevel.set_fullscreen(None);
        }
        if how.contains(&"header") {
            let decoration: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1 = self
                .globals
                .bind(&self.qh, 1..=1, ())
                .expect("zxdg_decoration_manager_v1");
            decoration
                .get_toplevel_decoration(&toplevel, &self.qh, ())
                .set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        }
        surface.commit();
        let ask = runtime_file(&format!("ask-{app_id}"));
        let quit = runtime_file(&format!("quit-{app_id}"));
        let rename = runtime_file(&format!("rename-{app_id}"));
        let is_busy = how.contains(&"busy");
        loop {
            self.turn();
            for _ in 0..if is_busy { 20 } else { 0 } {
                surface.damage_buffer(0, 0, 1, 1);
                surface.commit();
                self.queue.flush().expect("flush");
                std::thread::sleep(Duration::from_millis(2));
            }
            if std::fs::remove_file(&rename).is_ok() {
                toplevel.set_app_id(format!("renamed.{app_id}"));
                let icons: xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1 = self
                    .globals
                    .bind(&self.qh, 1..=1, ())
                    .expect("xdg_toplevel_icon_manager_v1");
                let icon = icons.create_icon(&self.qh, ());
                icon.set_name(format!("icon.{app_id}"));
                icons.set_icon(&toplevel, Some(&icon));
                surface.commit();
                say("renamed");
            }
            if std::fs::remove_file(&quit).is_ok() {
                say("quit");
                return;
            }
            if std::fs::remove_file(&ask).is_err() {
                continue;
            }
            let activation: xdg_activation_v1::XdgActivationV1 = self
                .globals
                .bind(&self.qh, 1..=1, ())
                .expect("xdg_activation_v1");
            let token = activation.get_activation_token(&self.qh, ());
            token.set_app_id(app_id.into());
            token.commit();
            while self.app.token.is_none() {
                self.queue
                    .blocking_dispatch(&mut self.app)
                    .expect("dispatch");
            }
            activation.activate(self.app.token.take().unwrap(), &surface);
            say("asked");
        }
    }

    /// The compositor's handle on each open window, in the order of `windows`.
    fn handles(&mut self) -> Vec<zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1> {
        let _list: ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1 = self
            .globals
            .bind(&self.qh, 1..=1, ())
            .expect("ext_foreign_toplevel_list_v1");
        let info: zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1 = self
            .globals
            .bind(&self.qh, 2..=3, ())
            .expect("toplevel info");
        for _ in 0..3 {
            self.turn();
        }
        let windows = self.app.windows.iter();
        windows
            .map(|(window, _)| info.get_cosmic_toplevel(window, &self.qh, ()))
            .collect()
    }

    fn position(&self, app_id: &str) -> usize {
        let mut ids = self.app.windows.iter().map(|(_, id)| id);
        ids.position(|id| id == app_id).unwrap_or_else(|| {
            let known: Vec<_> = self.app.windows.iter().map(|(_, id)| id).collect();
            eprintln!("no window {app_id} among {known:?}");
            exit(1);
        })
    }

    fn together(mut self, a: &str, b: &str) {
        let _desktops: ext_workspace_manager_v1::ExtWorkspaceManagerV1 = self
            .globals
            .bind(&self.qh, 1..=1, ())
            .expect("ext_workspace_manager_v1");
        self.turn();
        let handles = self.handles();
        self.turn();
        self.turn();
        let desktop = |app_id| self.app.desktops.get(&handles[self.position(app_id)].id());
        let (a, b) = (desktop(a), desktop(b));
        say(if a.is_some() && a == b { "yes" } else { "no" });
    }

    fn activate(&mut self, app_id: &str) {
        let manager: zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1 = self
            .globals
            .bind(&self.qh, 1..=4, ())
            .expect("toplevel manager");
        let handles = self.handles();
        manager.activate(&handles[self.position(app_id)], &self.seat);
        self.turn();
        say("activated");
    }

    fn close(mut self, app_id: &str) {
        let manager: zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1 = self
            .globals
            .bind(&self.qh, 1..=4, ())
            .expect("toplevel manager");
        let handles = self.handles();
        manager.close(&handles[self.position(app_id)]);
        self.turn();
        say("asked to close");
    }

    /// Whether a window is open.
    fn open(mut self, app_id: &str) {
        self.handles();
        let open = self.app.windows.iter().any(|(_, id)| id == app_id);
        say(if open { "yes" } else { "no" });
    }

    fn bar(mut self) {
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
            self.globals.bind(&self.qh, 1..=4, ()).expect("layer shell");
        let hides: layer_auto_hide_manager_v1::LayerAutoHideManagerV1 =
            self.globals.bind(&self.qh, 2..=2, ()).expect("auto-hide");
        let (id, surface) = self.surface(VIOLET, (1, 48));
        let layer = shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            "taskbar".into(),
            &self.qh,
            id,
        );
        layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Bottom
                | zwlr_layer_surface_v1::Anchor::Left
                | zwlr_layer_surface_v1::Anchor::Right,
        );
        layer.set_size(0, 48);
        surface.commit();
        self.turn();
        let hide = hides.get_auto_hide(&surface, &self.qh, ());
        hide.set_auto_hide(
            layer_auto_hide_v1::Edge::Bottom,
            4,
            layer_auto_hide_v1::Mode::OnFullscreen,
        );
        surface.commit();
        self.turn();
        say("bar up");
        loop {
            self.turn();
        }
    }

    /// An overlay that holds the keyboard.
    fn overlay(
        &mut self,
        name: &str,
        keyboard: KeyboardInteractivity,
    ) -> (
        wl_surface::WlSurface,
        zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    ) {
        let shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 =
            self.globals.bind(&self.qh, 1..=4, ()).expect("layer shell");
        let (id, surface) = self.surface(GREY, (400, 120));
        let layer = shell.get_layer_surface(
            &surface,
            None,
            zwlr_layer_shell_v1::Layer::Overlay,
            name.into(),
            &self.qh,
            id,
        );
        layer.set_size(400, 120);
        layer.set_keyboard_interactivity(keyboard);
        surface.commit();
        (surface, layer)
    }

    fn prompt(mut self, name: &str, how: &[&str]) {
        self.app.talks = true;
        self.app.leaves = how.contains(&"leaves");
        let _shown = self.overlay(
            name,
            if how.contains(&"panel") {
                KeyboardInteractivity::OnDemand
            } else {
                KeyboardInteractivity::Exclusive
            },
        );
        let quit = runtime_file(&format!("quit-{name}"));
        while std::fs::remove_file(&quit).is_err() {
            self.turn();
        }
        say("quit");
    }

    fn sticky(mut self, app_id: &str) {
        let manager: zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1 = self
            .globals
            .bind(&self.qh, 3..=4, ())
            .expect("toplevel manager");
        let handles = self.handles();
        manager.set_sticky(&handles[self.position(app_id)]);
        self.turn();
        say("sticky");
    }

    fn unfullscreen(mut self, app_id: &str) {
        let manager: zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1 = self
            .globals
            .bind(&self.qh, 1..=4, ())
            .expect("toplevel manager");
        let handles = self.handles();
        manager.unset_fullscreen(&handles[self.position(app_id)]);
        self.turn();
        say("asked to leave full screen");
    }

    fn switcher(mut self, app_id: &str) {
        let (surface, layer) = self.overlay("switcher", KeyboardInteractivity::Exclusive);
        for _ in 0..15 {
            self.turn();
        }
        self.activate(app_id);
        layer.destroy();
        surface.destroy();
        self.turn();
    }
}

impl App {
    fn draw(&mut self, id: u32) {
        let Some(shown) = self.surfaces.get_mut(&id) else {
            return;
        };
        let (w, h) = shown.size;
        if shown.drawn == Some((w, h)) {
            shown.surface.commit();
            return;
        }
        let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let path = format!("{dir}/game-desktop-check-{}-{id}", std::process::id());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("shm file");
        std::fs::remove_file(&path).expect("unlink shm file");
        let [r, g, b] = shown.rgb;
        file.write_all(&[b, g, r, 0xff].repeat((w * h) as usize))
            .expect("shm write");
        let pool = self
            .shm
            .create_pool(file.as_fd(), (w * h * 4) as i32, &self.qh, ());
        let (w, h) = (w as i32, h as i32);
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        self.files.push(file);
        shown.surface.attach(Some(&buffer), 0, 0);
        shown.surface.damage_buffer(0, 0, w, h);
        shown.surface.commit();
        if shown.drawn.replace(shown.size).is_none() && self.talks {
            say("mapped");
        }
    }

    fn resize(&mut self, id: u32, width: u32, height: u32) {
        if width > 0
            && height > 0
            && let Some(shown) = self.surfaces.get_mut(&id)
        {
            shown.size = (width, height);
        }
    }
}

fn count(file: &str, colour: &str) {
    let data = std::fs::read(file).expect("capture");
    // P6 <width> <height> <max>, each followed by one whitespace byte.
    let mut at = 0;
    for _ in 0..4 {
        while !data[at].is_ascii_whitespace() {
            at += 1;
        }
        at += 1;
    }
    let want: Vec<u8> = (0..3)
        .map(|i| u8::from_str_radix(&colour[i * 2..i * 2 + 2], 16).expect("RRGGBB"))
        .collect();
    let n = data[at..]
        .chunks_exact(3)
        .filter(|p| *p == want.as_slice())
        .count();
    say(&n.to_string());
}

macro_rules! on {
    ($proxy:ty, $data:ty, |$app:pat_param, $object:pat_param, $event:pat_param, $id:pat_param| $body:block) => {
        impl Dispatch<$proxy, $data> for App {
            fn event(
                $app: &mut Self,
                $object: &$proxy,
                $event: <$proxy as Proxy>::Event,
                $id: &$data,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) $body
        }
    };
}

on!(wl_registry::WlRegistry, GlobalListContents, |_, _, _, _| {});
on!(wl_keyboard::WlKeyboard, (), |app, _, event, _| {
    match event {
        wl_keyboard::Event::Enter { .. } if app.talks => say("keyboard enter"),
        wl_keyboard::Event::Leave { .. } if app.talks => {
            say("keyboard leave");
            if app.leaves {
                say("quit");
                exit(0);
            }
        }
        _ => {}
    }
});
on!(xdg_wm_base::XdgWmBase, (), |_, base, event, _| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        base.pong(serial);
    }
});
on!(xdg_toplevel::XdgToplevel, u32, |app, _, event, id| {
    match event {
        xdg_toplevel::Event::Configure { width, height, .. } => {
            app.resize(*id, width as u32, height as u32);
        }
        xdg_toplevel::Event::Close => exit(0),
        _ => {}
    }
});
on!(xdg_surface::XdgSurface, u32, |app, xdg, event, id| {
    if let xdg_surface::Event::Configure { serial } = event {
        xdg.ack_configure(serial);
        app.draw(*id);
    }
});
on!(
    zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    u32,
    |app, layer, event, id| {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            layer.ack_configure(serial);
            app.resize(*id, width, height);
            app.draw(*id);
        }
    }
);
on!(
    xdg_activation_token_v1::XdgActivationTokenV1,
    (),
    |app, _, event, _| {
        if let xdg_activation_token_v1::Event::Done { token } = event {
            app.token = Some(token);
        }
    }
);
on!(
    ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    (),
    |app, handle, event, _| {
        if let ext_foreign_toplevel_handle_v1::Event::AppId { app_id } = event
            && let Some(window) = app.windows.iter_mut().find(|(h, _)| h == handle)
        {
            window.1 = app_id;
        }
    }
);

impl Dispatch<ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            app.windows.push((toplevel, String::new()));
        }
    }

    event_created_child!(App, ext_foreign_toplevel_list_v1::ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE =>
            (ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1,
        _: zcosmic_toplevel_info_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, zcosmic_toplevel_info_v1::ZcosmicToplevelInfoV1, [
        zcosmic_toplevel_info_v1::EVT_TOPLEVEL_OPCODE =>
            (zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1, ()),
    ]);
}

delegate_noop!(App: wl_compositor::WlCompositor);
delegate_noop!(App: wl_shm_pool::WlShmPool);
delegate_noop!(App: xdg_activation_v1::XdgActivationV1);
delegate_noop!(App: zwlr_layer_shell_v1::ZwlrLayerShellV1);
delegate_noop!(App: layer_auto_hide_manager_v1::LayerAutoHideManagerV1);
delegate_noop!(App: ignore layer_auto_hide_v1::LayerAutoHideV1);
delegate_noop!(App: xdg_toplevel_icon_v1::XdgToplevelIconV1);
delegate_noop!(App: ignore xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1);
delegate_noop!(App: zxdg_decoration_manager_v1::ZxdgDecorationManagerV1);
delegate_noop!(App: ignore zxdg_toplevel_decoration_v1::ZxdgToplevelDecorationV1);
delegate_noop!(App: ignore wl_buffer::WlBuffer);
delegate_noop!(App: ignore wl_seat::WlSeat);
delegate_noop!(App: ignore wl_shm::WlShm);
delegate_noop!(App: ignore wl_surface::WlSurface);
delegate_noop!(App: ignore ext_workspace_group_handle_v1::ExtWorkspaceGroupHandleV1);
delegate_noop!(App: ignore ext_workspace_handle_v1::ExtWorkspaceHandleV1);
delegate_noop!(App: ignore zcosmic_toplevel_manager_v1::ZcosmicToplevelManagerV1);

on!(
    zcosmic_toplevel_handle_v1::ZcosmicToplevelHandleV1,
    (),
    |app, handle, event, _| {
        match event {
            zcosmic_toplevel_handle_v1::Event::ExtWorkspaceEnter { workspace } => {
                app.desktops.insert(handle.id(), workspace.id());
            }
            zcosmic_toplevel_handle_v1::Event::ExtWorkspaceLeave { workspace }
                if app.desktops.get(&handle.id()) == Some(&workspace.id()) =>
            {
                app.desktops.remove(&handle.id());
            }
            _ => {}
        }
    }
);

impl Dispatch<ext_workspace_manager_v1::ExtWorkspaceManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ext_workspace_manager_v1::ExtWorkspaceManagerV1,
        _: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, ext_workspace_manager_v1::ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE =>
            (ext_workspace_group_handle_v1::ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE =>
            (ext_workspace_handle_v1::ExtWorkspaceHandleV1, ()),
    ]);
}
