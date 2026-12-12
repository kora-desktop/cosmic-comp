// SPDX-License-Identifier: GPL-3.0-only

//! `xdg-pip-v1`: an app asks for a picture-in-picture surface, an `xdg_surface` the compositor
//! keeps small, in a corner and above every window. The compositor picks its size and place;
//! the app may only start a move.

use std::sync::Mutex;

use cosmic_protocols::xdg_pip::v1::server::{
    xdg_pip_v1::{self, XdgPipV1},
    xdg_wm_pip_v1::{self, XdgWmPipV1},
};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::utils::bbox_from_surface_tree,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_surface::{self, XdgSurface},
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, GlobalId},
            protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Rectangle, SERIAL_COUNTER, Serial, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{SurfaceCachedState, give_xdg_surface_role, release_xdg_surface_role},
    },
};

/// The role `get_pip` gives a surface.
pub const XDG_PIP_ROLE: &str = "xdg_pip_v1";

#[derive(Debug)]
pub struct XdgPipState {
    _global: GlobalId,
}

impl XdgPipState {
    pub fn new<D>(dh: &DisplayHandle) -> Self
    where
        D: GlobalDispatch<XdgWmPipV1, ()> + 'static,
    {
        Self {
            _global: dh.create_global::<D, XdgWmPipV1, _>(1, ()),
        }
    }
}

pub trait XdgPipHandler {
    /// An app made `pip` a picture-in-picture surface. It shows nothing until its first commit
    /// is configured and a later one brings a buffer.
    fn new_pip(&mut self, pip: PipSurface);
    /// The app asked to move `pip` in answer to the press or touch with `serial`.
    fn pip_move(&mut self, pip: PipSurface, seat: WlSeat, serial: Serial);
    /// `pip` is gone: the app destroyed it or disconnected.
    fn pip_destroyed(&mut self, pip: PipSurface);
}

/// A picture-in-picture surface: its role object, the `xdg_surface` it was made from and its
/// `wl_surface`.
#[derive(Debug, Clone, PartialEq)]
pub struct PipSurface {
    pip: XdgPipV1,
    xdg_surface: XdgSurface,
    surface: WlSurface,
}

/// What a commit of a picture-in-picture surface asks of the compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipCommit {
    /// The first commit: answer it with [`PipSurface::configure`].
    Configure,
    /// A commit after the configure: the surface shows when it has a buffer.
    Content { has_buffer: bool },
    /// A closed surface; nothing changes any more.
    Ignored,
}

/// The role's state, in the `wl_surface`'s data map.
#[derive(Debug, Default)]
struct PipRole {
    app_id: String,
    /// Configure serials sent and not acknowledged yet, oldest first.
    pending: Vec<Serial>,
    configured: bool,
    acked: bool,
    closed: bool,
}

fn with_role<T>(surface: &WlSurface, f: impl FnOnce(&mut PipRole) -> T) -> T {
    with_states(surface, |states| {
        let role = states
            .data_map
            .get_or_insert_threadsafe(|| Mutex::new(PipRole::default()));
        f(&mut role.lock().unwrap())
    })
}

fn has_buffer(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}

impl PipSurface {
    pub fn wl_surface(&self) -> &WlSurface {
        &self.surface
    }

    pub fn alive(&self) -> bool {
        self.pip.is_alive() && self.surface.is_alive()
    }

    pub fn app_id(&self) -> String {
        with_role(&self.surface, |role| role.app_id.clone())
    }

    /// The surface's window geometry: what the app set, else everything it draws.
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        let set = with_states(&self.surface, |states| {
            states
                .cached_state
                .get::<SurfaceCachedState>()
                .current()
                .geometry
        });
        set.unwrap_or_else(|| bbox_from_surface_tree(&self.surface, (0, 0)))
    }

    /// Asks the app for a surface of `size` (zero: its own choice) no bigger than `bounds`.
    pub fn configure(&self, bounds: Size<i32, Logical>, size: Size<i32, Logical>) -> Serial {
        let serial = SERIAL_COUNTER.next_serial();
        with_role(&self.surface, |role| {
            role.configured = true;
            role.pending.push(serial);
        });
        self.pip.configure_bounds(bounds.w, bounds.h);
        self.pip.configure_size(size.w, size.h);
        self.xdg_surface.configure(serial.into());
        serial
    }

    /// Tells the app the surface will not show again.
    pub fn close(&self) {
        let first = with_role(&self.surface, |role| {
            !std::mem::replace(&mut role.closed, true)
        });
        if first && self.pip.is_alive() {
            self.pip.closed();
        }
    }

    pub fn is_closed(&self) -> bool {
        with_role(&self.surface, |role| role.closed)
    }

    /// Reads a commit of this surface. A buffer before the first configure was acknowledged
    /// is a protocol error.
    pub fn commit(&self) -> PipCommit {
        let buffer = has_buffer(&self.surface);
        let (configured, acked, closed) = with_role(&self.surface, |role| {
            (role.configured, role.acked, role.closed)
        });
        if closed {
            return PipCommit::Ignored;
        }
        if buffer && !acked {
            self.xdg_surface.post_error(
                xdg_surface::Error::UnconfiguredBuffer,
                "a picture-in-picture surface attached a buffer before acknowledging a configure",
            );
            return PipCommit::Ignored;
        }
        if !configured {
            return PipCommit::Configure;
        }
        PipCommit::Content { has_buffer: buffer }
    }
}

/// The picture-in-picture surface `surface` is the `wl_surface` of, if any.
pub fn pip_surface(surface: &WlSurface) -> Option<PipSurface> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<PipObject>()
            .map(|object| object.0.clone())
    })
}

#[derive(Debug)]
struct PipObject(PipSurface);

/// Takes the app's acknowledgement of configure `serial` for `surface`: whether it was sent.
/// Older serials are dropped with it.
pub fn ack_configure(surface: &WlSurface, serial: Serial) -> bool {
    with_role(surface, |role| {
        let Some(at) = role.pending.iter().position(|sent| *sent == serial) else {
            return false;
        };
        role.pending.drain(..=at);
        role.acked = true;
        true
    })
}

impl<D> GlobalDispatch<XdgWmPipV1, (), D> for XdgPipState
where
    D: GlobalDispatch<XdgWmPipV1, ()> + Dispatch<XdgWmPipV1, ()> + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<XdgWmPipV1>,
        _data: &(),
        data_init: &mut DataInit<'_, D>,
    ) {
        let wm = data_init.init(resource, ());
        wm.permission(xdg_wm_pip_v1::Permission::Granted);
    }
}

impl<D> Dispatch<XdgWmPipV1, (), D> for XdgPipState
where
    D: Dispatch<XdgWmPipV1, ()> + Dispatch<XdgPipV1, PipSurfaceData> + XdgPipHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &XdgWmPipV1,
        request: xdg_wm_pip_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        let xdg_wm_pip_v1::Request::GetPip { id, xdg_surface } = request else {
            return;
        };
        let surface = match give_xdg_surface_role(&xdg_surface, XDG_PIP_ROLE) {
            Ok(surface) => surface,
            Err(_) => {
                resource.post_error(xdg_wm_pip_v1::Error::Role, "the surface already has a role");
                return;
            }
        };
        if has_buffer(&surface) {
            resource.post_error(
                xdg_wm_pip_v1::Error::AlreadyConstructed,
                "the surface already has a buffer",
            );
            return;
        }
        let pip = data_init.init(
            id,
            PipSurfaceData {
                xdg_surface: xdg_surface.clone(),
                surface: surface.clone(),
            },
        );
        let pip = PipSurface {
            pip,
            xdg_surface,
            surface,
        };
        with_states(&pip.surface, |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(|| PipObject(pip.clone()))
        });
        state.new_pip(pip);
    }
}

/// The user data of an `xdg_pip_v1`.
#[derive(Debug)]
pub struct PipSurfaceData {
    xdg_surface: XdgSurface,
    surface: WlSurface,
}

impl PipSurfaceData {
    fn pip(&self, pip: &XdgPipV1) -> PipSurface {
        PipSurface {
            pip: pip.clone(),
            xdg_surface: self.xdg_surface.clone(),
            surface: self.surface.clone(),
        }
    }
}

impl<D> Dispatch<XdgPipV1, PipSurfaceData, D> for XdgPipState
where
    D: Dispatch<XdgPipV1, PipSurfaceData> + XdgPipHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &XdgPipV1,
        request: xdg_pip_v1::Request,
        data: &PipSurfaceData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            xdg_pip_v1::Request::SetAppId { app_id } => {
                with_role(&data.surface, |role| role.app_id = app_id);
            }
            xdg_pip_v1::Request::Move { seat, serial } => {
                state.pip_move(data.pip(resource), seat, Serial::from(serial));
            }
            // The compositor keeps the size it gave; where the video came from does not move
            // the surface.
            _ => {}
        }
    }

    fn destroyed(state: &mut D, _client: ClientId, resource: &XdgPipV1, data: &PipSurfaceData) {
        release_xdg_surface_role(&data.xdg_surface);
        with_role(&data.surface, |role| role.closed = true);
        state.pip_destroyed(data.pip(resource));
    }
}

macro_rules! delegate_xdg_pip {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            cosmic_protocols::xdg_pip::v1::server::xdg_wm_pip_v1::XdgWmPipV1: ()
        ] => $crate::wayland::protocols::xdg_pip::XdgPipState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            cosmic_protocols::xdg_pip::v1::server::xdg_wm_pip_v1::XdgWmPipV1: ()
        ] => $crate::wayland::protocols::xdg_pip::XdgPipState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            cosmic_protocols::xdg_pip::v1::server::xdg_pip_v1::XdgPipV1: $crate::wayland::protocols::xdg_pip::PipSurfaceData
        ] => $crate::wayland::protocols::xdg_pip::XdgPipState);
    };
}
pub(crate) use delegate_xdg_pip;

#[cfg(test)]
#[path = "xdg_pip_tests.rs"]
mod tests;
