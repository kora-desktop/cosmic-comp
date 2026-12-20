// SPDX-License-Identifier: GPL-3.0-only

//! Desktop previews drawn by the compositor (kora_workspace_preview_v1).
//!
//! A client marks where a desktop goes on one of its surfaces; the renderer
//! draws that desktop's windows there each time it composes the surface (see
//! `backend::render::workspace_preview`). Placements are double-buffered on
//! the surface through smithay's cached state, so they move with the
//! client's own content in the same commit.

pub use generated::{kora_workspace_preview_manager_v1, kora_workspace_preview_v1};

#[allow(non_snake_case, non_upper_case_globals, non_camel_case_types)]
mod generated {
    use smithay::reexports::wayland_protocols::ext::workspace::v1::server::*;
    use smithay::reexports::wayland_server::{self, protocol::*};

    pub mod __interfaces {
        use smithay::reexports::wayland_protocols::ext::workspace::v1::server::__interfaces::*;
        use smithay::reexports::wayland_server::protocol::__interfaces::*;
        use wayland_backend;
        wayland_scanner::generate_interfaces!("resources/protocols/kora-workspace-preview.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("resources/protocols/kora-workspace-preview.xml");
}

use std::sync::atomic::{AtomicUsize, Ordering};

use kora_workspace_preview_manager_v1::KoraWorkspacePreviewManagerV1;
use kora_workspace_preview_v1::KoraWorkspacePreviewV1;
use smithay::{
    reexports::{
        wayland_protocols::ext::workspace::v1::server::ext_workspace_handle_v1::ExtWorkspaceHandleV1,
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::{ClientId, GlobalId, ObjectId},
            protocol::wl_surface::WlSurface,
        },
    },
    utils::{Logical, Point, Rectangle, Size},
    wayland::compositor::{Cacheable, with_states},
};

use crate::wayland::protocols::workspace::WorkspaceHandle;

/// Preview objects alive across all clients, so the common case of none
/// costs a commit or a frame nothing.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// Whether any client holds a preview.
pub fn any_previews() -> bool {
    LIVE.load(Ordering::Relaxed) > 0
}

/// A rounded rectangle in surface-local coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoundedRect {
    pub rect: Rectangle<i32, Logical>,
    pub radius: i32,
}

/// Where one desktop is drawn on a surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement {
    /// `None` once the desktop is gone or was never known: nothing is drawn.
    pub workspace: Option<WorkspaceHandle>,
    pub geometry: RoundedRect,
    pub clip: Option<Rectangle<i32, Logical>>,
    pub above: Vec<RoundedRect>,
}

impl Placement {
    fn new(workspace: Option<WorkspaceHandle>) -> Self {
        Placement {
            workspace,
            geometry: RoundedRect {
                rect: Rectangle::default(),
                radius: 0,
            },
            clip: None,
            above: Vec::new(),
        }
    }

    /// Whether this placement draws anything.
    pub fn shown(&self) -> bool {
        self.workspace.is_some() && !self.geometry.rect.is_empty()
    }

    /// The part of the geometry that may be drawn: inside the clip, if any.
    pub fn visible(&self) -> Option<Rectangle<i32, Logical>> {
        let rect = self.geometry.rect;
        match self.clip {
            Some(clip) => rect.intersection(clip),
            None => Some(rect),
        }
        .filter(|r| !r.is_empty())
    }
}

/// The previews on a surface, in creation order, keyed by their object.
#[derive(Debug, Default, Clone)]
pub struct SurfacePreviews(pub Vec<(ObjectId, Placement)>);

impl Cacheable for SurfacePreviews {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }
    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// The committed previews of `surface`, the ones that draw something.
pub fn previews(surface: &WlSurface) -> Vec<Placement> {
    if !any_previews() {
        return Vec::new();
    }
    with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfacePreviews>()
            .current()
            .0
            .iter()
            .filter(|(_, p)| p.shown())
            .map(|(_, p)| p.clone())
            .collect()
    })
}

fn edit(
    surface: &WlSurface,
    id: &ObjectId,
    f: impl FnOnce(&mut Vec<(ObjectId, Placement)>, &ObjectId),
) {
    with_states(surface, |states| {
        f(
            &mut states.cached_state.get::<SurfacePreviews>().pending().0,
            id,
        )
    });
}

fn edit_placement(surface: &WlSurface, id: &ObjectId, f: impl FnOnce(&mut Placement)) {
    edit(surface, id, |list, id| {
        if let Some((_, placement)) = list.iter_mut().find(|(key, _)| key == id) {
            f(placement);
        }
    });
}

/// `x, y, width, height, radius` quintuples, as `set_above` sends them.
pub fn parse_above(bytes: &[u8]) -> Option<Vec<RoundedRect>> {
    const ONE: usize = 5 * 4;
    if !bytes.len().is_multiple_of(ONE) {
        return None;
    }
    let ints: Vec<i32> = bytes
        .chunks_exact(4)
        .map(|b| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let mut rects = Vec::with_capacity(ints.len() / 5);
    for q in ints.chunks_exact(5) {
        if q[2] < 0 || q[3] < 0 || q[4] < 0 {
            return None;
        }
        rects.push(RoundedRect {
            rect: Rectangle::new(Point::from((q[0], q[1])), Size::from((q[2], q[3]))),
            radius: q[4],
        });
    }
    Some(rects)
}

/// Lets the protocol name a desktop by the client's workspace handle.
pub trait WorkspacePreviewHandler {
    fn preview_workspace(&self, handle: &ExtWorkspaceHandleV1) -> Option<WorkspaceHandle>;
}

#[derive(Debug)]
pub struct PreviewData {
    surface: Weak<WlSurface>,
}

pub struct PreviewGlobalData {
    filter: Box<dyn for<'a> Fn(&'a Client) -> bool + Send + Sync>,
}

#[derive(Debug)]
pub struct WorkspacePreviewState {
    global: GlobalId,
}

impl WorkspacePreviewState {
    pub fn new<D, F>(dh: &DisplayHandle, client_filter: F) -> WorkspacePreviewState
    where
        D: GlobalDispatch<KoraWorkspacePreviewManagerV1, PreviewGlobalData>
            + Dispatch<KoraWorkspacePreviewManagerV1, ()>
            + Dispatch<KoraWorkspacePreviewV1, PreviewData>
            + WorkspacePreviewHandler
            + 'static,
        F: for<'a> Fn(&'a Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, KoraWorkspacePreviewManagerV1, _>(
            1,
            PreviewGlobalData {
                filter: Box::new(client_filter),
            },
        );
        WorkspacePreviewState { global }
    }

    pub fn global_id(&self) -> GlobalId {
        self.global.clone()
    }
}

impl<D> GlobalDispatch<KoraWorkspacePreviewManagerV1, PreviewGlobalData, D>
    for WorkspacePreviewState
where
    D: GlobalDispatch<KoraWorkspacePreviewManagerV1, PreviewGlobalData>
        + Dispatch<KoraWorkspacePreviewManagerV1, ()>
        + Dispatch<KoraWorkspacePreviewV1, PreviewData>
        + WorkspacePreviewHandler
        + 'static,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<KoraWorkspacePreviewManagerV1>,
        _global_data: &PreviewGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &PreviewGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<KoraWorkspacePreviewManagerV1, (), D> for WorkspacePreviewState
where
    D: GlobalDispatch<KoraWorkspacePreviewManagerV1, PreviewGlobalData>
        + Dispatch<KoraWorkspacePreviewManagerV1, ()>
        + Dispatch<KoraWorkspacePreviewV1, PreviewData>
        + WorkspacePreviewHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &KoraWorkspacePreviewManagerV1,
        request: kora_workspace_preview_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            kora_workspace_preview_manager_v1::Request::Destroy => {}
            kora_workspace_preview_manager_v1::Request::GetPreview {
                id,
                surface,
                workspace,
            } => {
                let workspace = state.preview_workspace(&workspace);
                let preview = data_init.init(
                    id,
                    PreviewData {
                        surface: surface.downgrade(),
                    },
                );
                LIVE.fetch_add(1, Ordering::Relaxed);
                edit(&surface, &preview.id(), |list, id| {
                    list.push((id.clone(), Placement::new(workspace)));
                });
            }
        }
    }
}

impl<D> Dispatch<KoraWorkspacePreviewV1, PreviewData, D> for WorkspacePreviewState
where
    D: Dispatch<KoraWorkspacePreviewV1, PreviewData> + 'static,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        resource: &KoraWorkspacePreviewV1,
        request: kora_workspace_preview_v1::Request,
        data: &PreviewData,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        use kora_workspace_preview_v1::{Error, Request};
        let Ok(surface) = data.surface.upgrade() else {
            return;
        };
        let id = resource.id();
        match request {
            Request::Destroy => edit(&surface, &id, |list, id| list.retain(|(k, _)| k != id)),
            Request::SetGeometry {
                x,
                y,
                width,
                height,
                radius,
            } => {
                if width < 0 || height < 0 || radius < 0 {
                    resource.post_error(Error::InvalidSize, "negative width, height or radius");
                    return;
                }
                edit_placement(&surface, &id, |p| {
                    p.geometry = RoundedRect {
                        rect: Rectangle::new((x, y).into(), (width, height).into()),
                        radius,
                    };
                });
            }
            Request::SetClip {
                x,
                y,
                width,
                height,
            } => {
                if width < 0 || height < 0 {
                    resource.post_error(Error::InvalidSize, "negative width or height");
                    return;
                }
                let clip = (width > 0 && height > 0)
                    .then(|| Rectangle::new((x, y).into(), (width, height).into()));
                edit_placement(&surface, &id, |p| p.clip = clip);
            }
            Request::SetAbove { rectangles } => {
                let Some(above) = parse_above(&rectangles) else {
                    resource.post_error(Error::InvalidAbove, "not whole x, y, w, h, radius sets");
                    return;
                };
                edit_placement(&surface, &id, |p| p.above = above);
            }
        }
    }

    fn destroyed(
        _state: &mut D,
        _client: ClientId,
        resource: &KoraWorkspacePreviewV1,
        data: &PreviewData,
    ) {
        LIVE.fetch_sub(1, Ordering::Relaxed);
        if let Ok(surface) = data.surface.upgrade() {
            edit(&surface, &resource.id(), |list, id| {
                list.retain(|(k, _)| k != id)
            });
        }
    }
}

#[macro_export]
macro_rules! delegate_workspace_preview {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::workspace_preview::kora_workspace_preview_manager_v1::KoraWorkspacePreviewManagerV1: $crate::wayland::protocols::workspace_preview::PreviewGlobalData
        ] => $crate::wayland::protocols::workspace_preview::WorkspacePreviewState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::workspace_preview::kora_workspace_preview_manager_v1::KoraWorkspacePreviewManagerV1: ()
        ] => $crate::wayland::protocols::workspace_preview::WorkspacePreviewState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::workspace_preview::kora_workspace_preview_v1::KoraWorkspacePreviewV1: $crate::wayland::protocols::workspace_preview::PreviewData
        ] => $crate::wayland::protocols::workspace_preview::WorkspacePreviewState);
    };
}

#[cfg(test)]
#[path = "workspace_preview_tests.rs"]
mod tests;
