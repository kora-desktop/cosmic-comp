// SPDX-License-Identifier: GPL-3.0-only

//! A real client binds the global over a socket pair and places, moves and
//! removes a preview; the committed state is read back on the server.

use std::{os::unix::net::UnixStream, sync::Arc};

use smithay::{
    reexports::{
        wayland_protocols::ext::workspace::v1::server::{
            ext_workspace_handle_v1::{self as s_handle, ExtWorkspaceHandleV1 as SHandle},
            ext_workspace_manager_v1::{self as s_manager, ExtWorkspaceManagerV1 as SManager},
        },
        wayland_server::{
            Display, DisplayHandle,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::wl_surface::WlSurface,
        },
    },
    wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState},
};
use wayland_client::{
    Connection, EventQueue, QueueHandle,
    protocol::{
        wl_compositor::WlCompositor, wl_registry::WlRegistry, wl_surface::WlSurface as CSurface,
    },
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_handle_v1::ExtWorkspaceHandleV1 as CHandle,
    ext_workspace_manager_v1::{self as c_manager, ExtWorkspaceManagerV1 as CManager},
};

use super::*;

mod client_protocol {
    #![allow(non_snake_case, non_upper_case_globals, non_camel_case_types)]
    use wayland_client::{self, protocol::*};
    use wayland_protocols::ext::workspace::v1::client::*;

    pub mod __interfaces {
        use wayland_backend;
        use wayland_client::protocol::__interfaces::*;
        use wayland_protocols::ext::workspace::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("resources/protocols/kora-workspace-preview.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("resources/protocols/kora-workspace-preview.xml");
}
use client_protocol::{
    kora_workspace_preview_manager_v1::KoraWorkspacePreviewManagerV1 as CPreviews,
    kora_workspace_preview_v1::KoraWorkspacePreviewV1 as CPreview,
};

const DESKTOP: usize = 7;

struct Server {
    compositor: CompositorState,
    _previews: WorkspacePreviewState,
    surfaces: Vec<WlSurface>,
}

struct ClientState {
    compositor: CompositorClientState,
}
impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

impl CompositorHandler for Server {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor
    }
    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client.get_data::<ClientState>().unwrap().compositor
    }
    fn new_surface(&mut self, surface: &WlSurface) {
        self.surfaces.push(surface.clone());
    }
    fn commit(&mut self, _surface: &WlSurface) {}
}
smithay::delegate_dispatch2!(Server);

impl WorkspacePreviewHandler for Server {
    fn preview_workspace(&self, _handle: &ExtWorkspaceHandleV1) -> Option<WorkspaceHandle> {
        Some(WorkspaceHandle::for_tests(DESKTOP))
    }
}
crate::delegate_workspace_preview!(Server);

// The smallest workspace global: one desktop, announced on bind.
impl GlobalDispatch<SManager, ()> for Server {
    fn bind(
        _: &mut Self,
        dh: &DisplayHandle,
        client: &Client,
        resource: New<SManager>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let manager = data_init.init(resource, ());
        let handle = client
            .create_resource::<SHandle, (), Self>(dh, manager.version(), ())
            .unwrap();
        manager.workspace(&handle);
        manager.done();
    }
}
impl Dispatch<SManager, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &SManager,
        _: s_manager::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
impl Dispatch<SHandle, ()> for Server {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &SHandle,
        _: s_handle::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}

#[derive(Default)]
struct Globals {
    compositor: Option<WlCompositor>,
    workspaces: Option<CManager>,
    previews: Option<CPreviews>,
    desktop: Option<CHandle>,
}

impl wayland_client::Dispatch<WlRegistry, ()> for Globals {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
            name, interface, ..
        } = event
        {
            match interface.as_str() {
                "wl_compositor" => state.compositor = Some(registry.bind(name, 4, qh, ())),
                "ext_workspace_manager_v1" => {
                    state.workspaces = Some(registry.bind(name, 1, qh, ()))
                }
                "kora_workspace_preview_manager_v1" => {
                    state.previews = Some(registry.bind(name, 1, qh, ()))
                }
                _ => {}
            }
        }
    }
}
impl wayland_client::Dispatch<CManager, ()> for Globals {
    fn event(
        state: &mut Self,
        _: &CManager,
        event: c_manager::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let c_manager::Event::Workspace { workspace } = event {
            state.desktop = Some(workspace);
        }
    }
    wayland_client::event_created_child!(Globals, CManager, [
        c_manager::EVT_WORKSPACE_OPCODE => (CHandle, ()),
    ]);
}
wayland_client::delegate_noop!(Globals: ignore CHandle);
wayland_client::delegate_noop!(Globals: ignore WlCompositor);
wayland_client::delegate_noop!(Globals: ignore CSurface);
wayland_client::delegate_noop!(Globals: CPreviews);
wayland_client::delegate_noop!(Globals: CPreview);

struct Rig {
    display: Display<Server>,
    server: Server,
    conn: Connection,
    queue: EventQueue<Globals>,
    globals: Globals,
}

impl Rig {
    fn new() -> Rig {
        let display = Display::<Server>::new().unwrap();
        let dh = display.handle();
        let server = Server {
            compositor: CompositorState::new::<Server>(&dh),
            _previews: WorkspacePreviewState::new::<Server, _>(&dh, |_| true),
            surfaces: Vec::new(),
        };
        dh.create_global::<Server, SManager, _>(1, ());
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        dh.clone()
            .insert_client(
                theirs,
                Arc::new(ClientState {
                    compositor: CompositorClientState::default(),
                }),
            )
            .unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let queue = conn.new_event_queue();
        conn.display().get_registry(&queue.handle(), ());
        let mut rig = Rig {
            display,
            server,
            conn,
            queue,
            globals: Globals::default(),
        };
        rig.pump();
        rig.pump();
        rig
    }

    /// Requests to the server, its replies back, without blocking either side.
    fn pump(&mut self) {
        for _ in 0..3 {
            let _ = self.conn.flush();
            self.display.dispatch_clients(&mut self.server).unwrap();
            self.display.flush_clients().unwrap();
            if let Some(guard) = self.queue.prepare_read() {
                let _ = guard.read();
            }
            self.queue.dispatch_pending(&mut self.globals).unwrap();
        }
    }

    fn surface(&mut self) -> CSurface {
        let qh = self.queue.handle();
        let surface = self
            .globals
            .compositor
            .as_ref()
            .unwrap()
            .create_surface(&qh, ());
        self.pump();
        surface
    }

    fn preview(&mut self, surface: &CSurface) -> CPreview {
        let qh = self.queue.handle();
        let desktop = self.globals.desktop.clone().unwrap();
        let preview =
            self.globals
                .previews
                .as_ref()
                .unwrap()
                .get_preview(surface, &desktop, &qh, ());
        self.pump();
        preview
    }

    fn committed(&self) -> Vec<Placement> {
        with_states(self.server.surfaces.last().unwrap(), |states| {
            states
                .cached_state
                .get::<SurfacePreviews>()
                .current()
                .0
                .iter()
                .map(|(_, p)| p.clone())
                .collect()
        })
    }
}

fn above(rects: &[[i32; 5]]) -> Vec<u8> {
    rects
        .iter()
        .flatten()
        .flat_map(|i| i.to_ne_bytes())
        .collect()
}

#[test]
fn a_bound_client_places_a_desktop_on_commit() {
    let mut rig = Rig::new();
    assert!(rig.globals.previews.is_some(), "the global is advertised");
    let surface = rig.surface();
    let preview = rig.preview(&surface);
    preview.set_geometry(16, 40, 168, 105, 12);
    preview.set_clip(12, 0, 560, 300);
    preview.set_above(above(&[[148, 44, 16, 16, 8]]));
    rig.pump();
    assert!(
        rig.committed().is_empty(),
        "nothing shows before the commit"
    );

    surface.commit();
    rig.pump();
    let placed = rig.committed();
    assert_eq!(placed.len(), 1);
    let placement = &placed[0];
    assert_eq!(
        placement.workspace,
        Some(WorkspaceHandle::for_tests(DESKTOP))
    );
    assert_eq!(
        placement.geometry,
        RoundedRect {
            rect: Rectangle::new((16, 40).into(), (168, 105).into()),
            radius: 12,
        }
    );
    assert_eq!(
        placement.clip,
        Some(Rectangle::new((12, 0).into(), (560, 300).into()))
    );
    assert_eq!(placement.above.len(), 1);
    assert!(placement.shown());
}

#[test]
fn a_moved_preview_keeps_its_old_place_until_the_commit() {
    let mut rig = Rig::new();
    let surface = rig.surface();
    let preview = rig.preview(&surface);
    preview.set_geometry(0, 0, 168, 105, 12);
    surface.commit();
    rig.pump();

    preview.set_geometry(-40, 0, 168, 105, 12);
    rig.pump();
    assert_eq!(rig.committed()[0].geometry.rect.loc.x, 0);
    surface.commit();
    rig.pump();
    assert_eq!(rig.committed()[0].geometry.rect.loc.x, -40);
}

#[test]
fn a_destroyed_preview_leaves_on_the_next_commit() {
    let mut rig = Rig::new();
    let surface = rig.surface();
    let first = rig.preview(&surface);
    let second = rig.preview(&surface);
    first.set_geometry(0, 0, 168, 105, 12);
    second.set_geometry(180, 0, 168, 105, 12);
    surface.commit();
    rig.pump();
    assert_eq!(rig.committed().len(), 2);

    first.destroy();
    rig.pump();
    surface.commit();
    rig.pump();
    let placed = rig.committed();
    assert_eq!(placed.len(), 1);
    assert_eq!(placed[0].geometry.rect.loc.x, 180);
}

#[test]
fn an_above_array_of_partial_rectangles_is_a_protocol_error() {
    let mut rig = Rig::new();
    let surface = rig.surface();
    let preview = rig.preview(&surface);
    preview.set_above(vec![0; 12]);
    rig.pump();
    let error = rig.conn.protocol_error().expect("the client is told");
    assert_eq!(
        error.code,
        kora_workspace_preview_v1::Error::InvalidAbove as u32
    );
}

#[test]
fn above_rectangles_are_read_in_fives() {
    let parsed = parse_above(&above(&[[1, 2, 3, 4, 5], [6, 7, 8, 9, 0]])).unwrap();
    assert_eq!(parsed[1].rect, Rectangle::new((6, 7).into(), (8, 9).into()));
    assert_eq!(parsed[0].radius, 5);
    assert!(parse_above(&above(&[[0, 0, -1, 4, 0]])).is_none());
    assert_eq!(parse_above(&[]), Some(Vec::new()));
}

#[test]
fn the_clip_trims_what_is_drawn() {
    let mut placement = Placement::new(Some(WorkspaceHandle::for_tests(1)));
    placement.geometry.rect = Rectangle::new((-50, 10).into(), (168, 105).into());
    assert_eq!(placement.visible(), Some(placement.geometry.rect));
    placement.clip = Some(Rectangle::new((0, 0).into(), (600, 300).into()));
    assert_eq!(
        placement.visible(),
        Some(Rectangle::new((0, 10).into(), (118, 105).into()))
    );
    placement.clip = Some(Rectangle::new((200, 0).into(), (100, 100).into()));
    assert_eq!(placement.visible(), None);
}
