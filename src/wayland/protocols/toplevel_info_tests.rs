use super::*;
use crate::wayland::protocols::toplevel_visibility::{
    Visibility, VisibilityHandler, VisibilityState, delegate_toplevel_visibility,
    kora_toplevel_visibility_manager_v1, kora_toplevel_visibility_v1,
};
use crate::wayland::protocols::workspace::{Request, delegate_workspace};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Default)]
struct TestWindow(Arc<UserDataMap>);

impl PartialEq for TestWindow {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl IsAlive for TestWindow {
    fn alive(&self) -> bool {
        true
    }
}

impl Window for TestWindow {
    type Weak = Weak<UserDataMap>;

    fn title(&self) -> String {
        "Test".into()
    }
    fn app_id(&self) -> String {
        "test".into()
    }
    fn is_activated(&self) -> bool {
        false
    }
    fn is_maximized(&self) -> bool {
        false
    }
    fn is_fullscreen(&self) -> bool {
        false
    }
    fn is_minimized(&self) -> bool {
        false
    }
    fn is_sticky(&self) -> bool {
        false
    }
    fn is_resizing(&self) -> bool {
        self.0
            .get::<Resizing>()
            .is_some_and(|resizing| resizing.0.load(Ordering::Relaxed))
    }
    fn global_geometry(&self) -> Option<Rectangle<i32, Global>> {
        self.0
            .get::<Place>()
            .and_then(|place| *place.0.lock().unwrap())
    }
    fn user_data(&self) -> &UserDataMap {
        &self.0
    }
    fn downgrade(&self) -> Self::Weak {
        Arc::downgrade(&self.0)
    }
    fn upgrade(weak: &Self::Weak) -> Option<Self> {
        weak.upgrade().map(TestWindow)
    }
}

/// A client that kept its handle kept a closed window's buffers with it.
#[test]
fn a_handle_does_not_keep_its_window() {
    let window = TestWindow::default();
    let handle = ToplevelHandleStateInner::from_window(&window);
    let held = || {
        let handle = handle.lock().unwrap();
        handle.window.as_ref().and_then(TestWindow::upgrade)
    };
    assert!(held().is_some_and(|held| held == window));
    drop(window);
    assert!(held().is_none());
}

/// Where the shell last put a test window.
struct Place(Mutex<Option<Rectangle<i32, Global>>>);

fn put(window: &TestWindow, x: i32, y: i32) {
    window
        .0
        .insert_if_missing_threadsafe(|| Place(Mutex::new(None)));
    *window.0.get::<Place>().unwrap().0.lock().unwrap() =
        Some(Rectangle::new((x, y).into(), (300, 200).into()));
}

/// Whether a test window is in a resize grab.
#[derive(Default)]
struct Resizing(AtomicBool);

/// What the shell says about a test window's visibility.
#[derive(Default)]
struct Seen(Mutex<Visibility>);

fn see(window: &TestWindow, visibility: Visibility) {
    window.0.insert_if_missing_threadsafe(Seen::default);
    *window.0.get::<Seen>().unwrap().0.lock().unwrap() = visibility;
}

struct Model {
    info: ToplevelInfoState<Self, TestWindow>,
    workspaces: WorkspaceState<Self>,
    visibility: VisibilityState,
}

impl Model {
    fn new(dh: &DisplayHandle) -> Self {
        Model {
            info: ToplevelInfoState::new(dh, |_| true),
            workspaces: WorkspaceState::new(dh, |_| true),
            visibility: VisibilityState::new::<Self, _>(dh, |_| true),
        }
    }
}

impl VisibilityHandler for Model {
    fn visibility_state(&mut self) -> &mut VisibilityState {
        &mut self.visibility
    }
    fn toplevel_visibility(&self, toplevel: &ExtForeignToplevelHandleV1) -> Option<Visibility> {
        let window = window_from_ext_handle(self, toplevel)?;
        Some(*window.0.get::<Seen>()?.0.lock().unwrap())
    }
}

smithay::delegate_dispatch2!(Model);
delegate_toplevel_info!(Model, TestWindow);
delegate_workspace!(Model);
delegate_toplevel_visibility!(Model);

impl ForeignToplevelListHandler for Model {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.info.foreign_toplevel_list
    }
}

impl ToplevelInfoHandler for Model {
    type Window = TestWindow;
    fn toplevel_info_state(&self) -> &ToplevelInfoState<Self, TestWindow> {
        &self.info
    }
    fn toplevel_info_state_mut(&mut self) -> &mut ToplevelInfoState<Self, TestWindow> {
        &mut self.info
    }
}

impl smithay::wayland::output::OutputHandler for Model {}

impl WorkspaceHandler for Model {
    fn workspace_state(&self) -> &WorkspaceState<Self> {
        &self.workspaces
    }
    fn workspace_state_mut(&mut self) -> &mut WorkspaceState<Self> {
        &mut self.workspaces
    }
    fn commit_requests(&mut self, _: &DisplayHandle, _: Vec<Request>) {}
}

#[test]
fn hide_show_and_parking_keep_identity_but_actual_unmap_does_not() {
    let display = smithay::reexports::wayland_server::Display::<Model>::new().unwrap();
    let dh = display.handle();
    let mut model = Model::new(&dh);
    let window = TestWindow::default();
    model.info.new_toplevel(&window, &model.workspaces);
    let original = foreign_toplevel_identifier(&window).unwrap();
    let first = window
        .user_data()
        .get::<ToplevelState>()
        .unwrap()
        .lock()
        .unwrap()
        .foreign_handle
        .clone()
        .unwrap();
    for _ in 0..3 {
        model.info.set_visible(&model.workspaces, |_| false);
        assert!(first.is_closed());
        assert!(foreign_toplevel_identifier(&window).is_none());
        assert_eq!(
            mapped_toplevel_identifier(&window).as_deref(),
            Some(original.as_str())
        );
        model.info.set_visible(&model.workspaces, |_| true);
        assert_eq!(
            foreign_toplevel_identifier(&window).as_deref(),
            Some(original.as_str())
        );
        assert!(
            window_from_ext::<TestWindow, Model>(&model, first.clone()).is_none(),
            "the first closed handle stays retired"
        );
    }
    model.info.remove_toplevel(&window);
    assert!(mapped_toplevel_identifier(&window).is_none());
    model.info.new_toplevel(&window, &model.workspaces);
    assert_ne!(foreign_toplevel_identifier(&window).unwrap(), original);
}

#[test]
fn a_window_shown_again_keeps_its_output_and_workspace() {
    use cosmic_protocols::workspace::v2::server::zcosmic_workspace_handle_v2;
    use smithay::output::{Output, PhysicalProperties, Subpixel};
    let display = smithay::reexports::wayland_server::Display::<Model>::new().unwrap();
    let dh = display.handle();
    let mut model = Model::new(&dh);
    let output = Output::new(
        "eDP-test".into(),
        PhysicalProperties {
            size: (300, 200).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
            serial_number: String::new(),
        },
    );
    let workspace = {
        let mut update = model.workspaces.update();
        let group = update.create_workspace_group();
        update
            .create_workspace(
                &group,
                zcosmic_workspace_handle_v2::TilingState::FloatingOnly,
                None,
            )
            .unwrap()
    };
    let window = TestWindow::default();
    model.info.new_toplevel(&window, &model.workspaces);
    toplevel_enter_output(&window, &output);
    toplevel_enter_workspace(&window, &workspace);

    // A realm switch hides the window and shows it again; it never left its place.
    model.info.set_visible(&model.workspaces, |_| false);
    model.info.set_visible(&model.workspaces, |_| true);

    let state = window.user_data().get::<ToplevelState>().unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.outputs, vec![output]);
    assert!(state.in_workspace(&workspace));
}

#[derive(Default)]
struct Peer(smithay::wayland::compositor::CompositorClientState);
impl smithay::reexports::wayland_server::backend::ClientData for Peer {}

// wl_output's bind reads the client's scale; the test makes no surfaces.
impl smithay::wayland::compositor::CompositorHandler for Model {
    fn compositor_state(&mut self) -> &mut smithay::wayland::compositor::CompositorState {
        unreachable!("no surfaces")
    }
    fn client_compositor_state<'a>(
        &self,
        client: &'a Client,
    ) -> &'a smithay::wayland::compositor::CompositorClientState {
        &client.get_data::<Peer>().unwrap().0
    }
    fn commit(&mut self, _: &WlSurface) {}
}

// The server crate has no wl_display or wl_registry objects to take these from.
const GET_REGISTRY: u16 = 1;
const GLOBAL: u16 = 0;
const BIND: u16 = 0;

/// A client on a private socket, speaking just enough of the wire format to bind
/// globals and read the events the compositor sends.
struct Wire(std::os::unix::net::UnixStream);

fn word(value: u32) -> Vec<u8> {
    value.to_ne_bytes().to_vec()
}

fn string(text: &str) -> Vec<u8> {
    let mut bytes = word(text.len() as u32 + 1);
    bytes.extend(text.as_bytes());
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

impl Wire {
    fn send(&mut self, object: u32, opcode: u16, args: &[u8]) {
        use std::io::Write;
        let mut message = word(object);
        message.extend(word(((8 + args.len() as u32) << 16) | u32::from(opcode)));
        message.extend(args);
        self.0.write_all(&message).unwrap();
    }

    /// Every event waiting on the socket, as (object, opcode, arguments).
    fn events(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
        use std::io::Read;
        let mut events = Vec::new();
        let mut header = [0; 8];
        while self.0.read_exact(&mut header).is_ok() {
            let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
            let size_and_opcode = u32::from_ne_bytes(header[4..].try_into().unwrap());
            let mut args = vec![0; (size_and_opcode >> 16) as usize - 8];
            self.0.read_exact(&mut args).unwrap();
            events.push((object, size_and_opcode as u16, args));
        }
        events
    }
}

/// A display with one 1600x1000 output, a wire client bound to wl_output (3), the
/// foreign toplevel list (4), cosmic toplevel info (5) and toplevel visibility (6), and
/// one window at (650, 126) whose cosmic handle is object 7.
struct Rig {
    display: smithay::reexports::wayland_server::Display<Model>,
    model: Model,
    wire: Wire,
    output: Output,
    window: TestWindow,
    foreign: u32,
}

impl Rig {
    fn new() -> Self {
        Self::with_visibility(2)
    }

    /// A client that binds the visibility protocol at `version`.
    fn with_visibility(version: u32) -> Self {
        use smithay::{
            output::{Mode, PhysicalProperties, Scale, Subpixel},
            reexports::{
                wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_list_v1,
                wayland_server::Display,
            },
        };
        let display = Display::<Model>::new().unwrap();
        let mut dh = display.handle();
        let model = Model::new(&dh);
        let output = Output::new(
            "eDP-test".into(),
            PhysicalProperties {
                size: (300, 200).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        let _global = output.create_global::<Model>(&dh);
        let mode = Mode {
            size: (1600, 1000).into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            None,
            Some(Scale::Fractional(1.0)),
            Some((0, 0).into()),
        );
        let (server, socket) = std::os::unix::net::UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(std::time::Duration::from_millis(100)))
            .unwrap();
        dh.insert_client(server, std::sync::Arc::new(Peer::default()))
            .unwrap();
        let mut rig = Rig {
            display,
            model,
            wire: Wire(socket),
            output,
            window: TestWindow::default(),
            foreign: 0,
        };

        rig.wire.send(1, GET_REGISTRY, &word(2));
        let globals = rig.roundtrip();
        for (id, interface, version) in [
            (3, "wl_output", 4),
            (4, "ext_foreign_toplevel_list_v1", 1),
            (5, "zcosmic_toplevel_info_v1", 3),
            (6, "kora_toplevel_visibility_manager_v1", version),
        ] {
            let name = globals
                .iter()
                .find(|(object, opcode, args)| {
                    *object == 2 && *opcode == GLOBAL && args[4..].starts_with(&string(interface))
                })
                .map(|(_, _, args)| u32::from_ne_bytes(args[..4].try_into().unwrap()))
                .unwrap();
            let mut args = word(name);
            args.extend(string(interface));
            args.extend(word(version));
            args.extend(word(id));
            rig.wire.send(2, BIND, &args);
        }
        rig.roundtrip();

        put(&rig.window, 650, 126);
        rig.model
            .info
            .new_toplevel(&rig.window, &rig.model.workspaces);
        toplevel_enter_output(&rig.window, &rig.output);
        rig.foreign = rig
            .roundtrip()
            .into_iter()
            .find(|(object, opcode, _)| {
                *object == 4 && *opcode == ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE
            })
            .map(|(_, _, args)| u32::from_ne_bytes(args[..4].try_into().unwrap()))
            .unwrap();
        let mut args = word(7);
        args.extend(word(rig.foreign));
        rig.wire.send(
            5,
            zcosmic_toplevel_info_v1::REQ_GET_COSMIC_TOPLEVEL_OPCODE,
            &args,
        );
        rig.roundtrip();
        rig.model.info.refresh(&rig.model.workspaces);
        rig.roundtrip();
        rig
    }

    fn roundtrip(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
        self.display.dispatch_clients(&mut self.model).unwrap();
        self.display.flush_clients().unwrap();
        self.wire.events()
    }

    /// The places sent to the cosmic handle, as (x, y, width, height).
    fn places(&mut self) -> Vec<[i32; 4]> {
        self.roundtrip()
            .into_iter()
            .filter(|(object, opcode, _)| {
                *object == 7 && *opcode == zcosmic_toplevel_handle_v1::EVT_GEOMETRY_OPCODE
            })
            .map(|(_, _, args)| {
                std::array::from_fn(|i| {
                    i32::from_ne_bytes(args[4 + 4 * i..8 + 4 * i].try_into().unwrap())
                })
            })
            .collect()
    }
}

#[test]
fn a_window_moved_by_a_scale_change_is_committed_with_done() {
    use smithay::{
        output::Scale,
        reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1,
    };
    let mut rig = Rig::new();

    // The scale goes to 150%, and the shell moves the window to keep its place on screen.
    rig.output
        .change_current_state(None, None, Some(Scale::Fractional(1.5)), None);
    put(&rig.window, 384, 47);
    rig.model.info.refresh(&rig.model.workspaces);
    let events = rig.roundtrip();
    let geometry = events
        .iter()
        .position(|(object, opcode, _)| {
            *object == 7 && *opcode == zcosmic_toplevel_handle_v1::EVT_GEOMETRY_OPCODE
        })
        .expect("the new place is sent");
    assert!(
        events[geometry..].iter().any(|(object, opcode, _)| {
            *object == rig.foreign && *opcode == ext_foreign_toplevel_handle_v1::EVT_DONE_OPCODE
        }),
        "a done follows it, or clients keep the old place"
    );
}

/// The layout places a dragged window only on the drop, so an outline drawn around it
/// jumped there after the drag instead of following it.
#[test]
fn a_dragged_window_is_followed_frame_by_frame() {
    use std::time::{Duration, Instant};
    let mut rig = Rig::new();
    let frame = Duration::from_millis(16);
    let start = Instant::now();
    let workspaces = &rig.model.workspaces;

    toplevel_moved(
        &rig.window,
        Some(Rectangle::new((700, 150).into(), (300, 200).into())),
    );
    let due = rig.model.info.refresh_live(workspaces, start, frame, false);
    assert_eq!(due, None);
    assert_eq!(
        rig.places(),
        vec![[700, 150, 300, 200]],
        "sent during the drag"
    );

    // A second motion within the same frame waits for the next one.
    toplevel_moved(
        &rig.window,
        Some(Rectangle::new((720, 160).into(), (300, 200).into())),
    );
    let due = rig.model.info.refresh_live(
        &rig.model.workspaces,
        start + Duration::from_millis(4),
        frame,
        false,
    );
    assert_eq!(due, Some(start + frame));
    assert_eq!(rig.places(), Vec::<[i32; 4]>::new());
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start + frame, frame, false);
    assert_eq!(rig.places(), vec![[720, 160, 300, 200]]);

    // The drop hands the place back to the layout.
    toplevel_moved(&rig.window, None);
    put(&rig.window, 730, 170);
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start + frame * 2, frame, false);
    assert_eq!(rig.places(), vec![[730, 170, 300, 200]]);
}

/// Following ran the whole refresh at frame rate while nothing moved, under a game too.
#[test]
fn a_still_window_waits_for_a_requested_refresh() {
    use std::time::{Duration, Instant};
    let mut rig = Rig::new();
    let frame = Duration::from_millis(16);
    let start = Instant::now();
    put(&rig.window, 700, 150);
    let due = rig
        .model
        .info
        .refresh_live(&rig.model.workspaces, start, frame, false);
    assert_eq!(due, None);
    assert_eq!(rig.places(), Vec::<[i32; 4]>::new(), "nothing live");

    rig.model.info.request_refresh();
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start + frame, frame, false);
    assert_eq!(rig.places(), vec![[700, 150, 300, 200]]);

    put(&rig.window, 710, 150);
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start + frame * 2, frame, true);
    assert_eq!(
        rig.places(),
        vec![[710, 150, 300, 200]],
        "an animation runs"
    );
}

/// The throttled refresh sent a place 2 ms after a followed one.
#[test]
fn a_requested_refresh_keeps_to_the_frame_limit() {
    use std::time::{Duration, Instant};
    let mut rig = Rig::new();
    let frame = Duration::from_millis(16);
    let start = Instant::now();
    toplevel_moved(
        &rig.window,
        Some(Rectangle::new((700, 150).into(), (300, 200).into())),
    );
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start, frame, false);
    assert_eq!(rig.places(), vec![[700, 150, 300, 200]]);

    toplevel_moved(&rig.window, None);
    put(&rig.window, 730, 170);
    rig.model.info.request_refresh();
    let due = rig.model.info.refresh_live(
        &rig.model.workspaces,
        start + Duration::from_millis(2),
        frame,
        false,
    );
    assert_eq!(due, Some(start + frame));
    assert_eq!(rig.places(), Vec::<[i32; 4]>::new());
    rig.model
        .info
        .refresh_live(&rig.model.workspaces, start + frame, frame, false);
    assert_eq!(rig.places(), vec![[730, 170, 300, 200]]);
    let due = rig
        .model
        .info
        .refresh_live(&rig.model.workspaces, start + frame * 2, frame, false);
    assert_eq!(due, None, "settled");
}

/// Places were held back while a window was in a resize grab.
#[test]
fn a_window_being_resized_is_followed() {
    let mut rig = Rig::new();
    rig.window.0.insert_if_missing_threadsafe(Resizing::default);
    rig.window
        .0
        .get::<Resizing>()
        .unwrap()
        .0
        .store(true, Ordering::Relaxed);
    *rig.window.0.get::<Place>().unwrap().0.lock().unwrap() =
        Some(Rectangle::new((650, 126).into(), (340, 230).into()));
    rig.model.info.refresh(&rig.model.workspaces);
    assert_eq!(rig.places(), vec![[650, 126, 340, 230]]);
}

/// The guide's outline stayed on a button of a window a fullscreen one had covered.
#[test]
fn a_fullscreen_cover_flips_visible() {
    let mut rig = Rig::new();
    let shown = Visibility {
        active_workspace: true,
        ..Visibility::default()
    };
    see(&rig.window, shown);
    let mut args = word(8);
    args.extend(word(rig.foreign));
    rig.wire.send(
        6,
        kora_toplevel_visibility_manager_v1::REQ_GET_VISIBILITY_OPCODE,
        &args,
    );
    let states = |rig: &mut Rig| -> Vec<u32> {
        VisibilityState::refresh(&mut rig.model);
        rig.roundtrip()
            .into_iter()
            .filter(|(object, opcode, _)| {
                *object == 8 && *opcode == kora_toplevel_visibility_v1::EVT_STATE_OPCODE
            })
            .map(|(_, _, args)| u32::from_ne_bytes(args[..4].try_into().unwrap()))
            .collect()
    };
    let flags = kora_toplevel_visibility_v1::State::bits;
    let active = flags(&kora_toplevel_visibility_v1::State::ActiveWorkspace);
    let covered = flags(&kora_toplevel_visibility_v1::State::Covered);
    let visible = flags(&kora_toplevel_visibility_v1::State::Visible);
    assert_eq!(states(&mut rig), vec![active | visible]);

    see(
        &rig.window,
        Visibility {
            covered: true,
            ..shown
        },
    );
    assert_eq!(states(&mut rig), vec![active | covered]);
    assert_eq!(states(&mut rig), Vec::<u32>::new(), "sent once per change");

    see(&rig.window, shown);
    assert_eq!(states(&mut rig), vec![active | visible]);
}

/// Follow the rig's window, press it at each of `at` seconds, and count the events sent.
fn presses_told(version: u32, at: &[f32], pressed: bool) -> usize {
    use std::time::{Duration, Instant};
    let mut rig = Rig::with_visibility(version);
    let mut args = word(8);
    args.extend(word(rig.foreign));
    rig.wire.send(
        6,
        kora_toplevel_visibility_manager_v1::REQ_GET_VISIBILITY_OPCODE,
        &args,
    );
    rig.roundtrip();
    assert_eq!(rig.model.visibility.follows_presses(), version >= 2);
    let start = Instant::now();
    for seconds in at {
        let now = start + Duration::from_secs_f32(*seconds);
        VisibilityState::pressed(&mut rig.model, now, |_, _| pressed);
    }
    rig.roundtrip()
        .into_iter()
        .filter(|(object, opcode, args)| {
            let told = *object == 8 && *opcode == kora_toplevel_visibility_v1::EVT_PRESSED_OPCODE;
            assert!(!told || args.is_empty(), "nothing but that it was pressed");
            told
        })
        .count()
}

#[test]
fn a_press_in_a_followed_window_is_told() {
    assert_eq!(presses_told(2, &[0.0], true), 1);
    assert_eq!(presses_told(2, &[0.0], false), 0, "another window's press");
}

#[test]
fn fast_typing_is_told_once_a_second() {
    assert_eq!(presses_told(2, &[0.0, 0.1, 0.4, 0.9, 1.0, 1.5], true), 2);
}

#[test]
fn a_client_of_the_first_version_hears_of_no_press() {
    assert_eq!(presses_told(1, &[0.0, 5.0], true), 0);
}
