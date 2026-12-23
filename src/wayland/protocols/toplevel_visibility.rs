// SPDX-License-Identifier: GPL-3.0-only

//! Whether a listed toplevel can be seen, and when it was pressed (kora_toplevel_visibility_v1).

pub use generated::{kora_toplevel_visibility_manager_v1, kora_toplevel_visibility_v1};

#[allow(non_snake_case, non_upper_case_globals, non_camel_case_types)]
mod generated {
    use smithay::reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::*;
    use smithay::reexports::wayland_server;

    pub mod __interfaces {
        use smithay::reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::__interfaces::*;
        use wayland_backend;
        wayland_scanner::generate_interfaces!(
            "resources/protocols/kora-toplevel-visibility-v1.xml"
        );
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("resources/protocols/kora-toplevel-visibility-v1.xml");
}

use std::time::{Duration, Instant};

use kora_toplevel_visibility_manager_v1::KoraToplevelVisibilityManagerV1;
use kora_toplevel_visibility_v1::{KoraToplevelVisibilityV1, State as Flags};
use smithay::reexports::{
    wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
        backend::{ClientId, GlobalId},
    },
};

/// Presses closer together than this are told as one, so their rhythm says nothing of the typing.
const PRESS_SPACING: Duration = Duration::from_secs(1);

/// Where a toplevel stands, as the shell sees it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Visibility {
    pub active_workspace: bool,
    pub minimized: bool,
    pub covered: bool,
}

impl Visibility {
    pub fn flags(self) -> Flags {
        let mut flags = Flags::empty();
        if self.active_workspace {
            flags |= Flags::ActiveWorkspace;
        }
        if self.covered {
            flags |= Flags::Covered;
        }
        if self.active_workspace && !self.minimized && !self.covered {
            flags |= Flags::Visible;
        }
        flags
    }
}

#[derive(Debug)]
struct Subscription {
    handle: KoraToplevelVisibilityV1,
    toplevel: Weak<ExtForeignToplevelHandleV1>,
    sent: Option<Flags>,
    pressed: Option<Instant>,
}

#[derive(Debug)]
pub struct VisibilityState {
    _global: GlobalId,
    subscriptions: Vec<Subscription>,
}

pub struct VisibilityGlobalData {
    filter: Box<dyn for<'a> Fn(&'a Client) -> bool + Send + Sync>,
}

pub trait VisibilityHandler {
    fn visibility_state(&mut self) -> &mut VisibilityState;
    /// `None` once the toplevel is gone or withdrawn from the list.
    fn toplevel_visibility(&self, toplevel: &ExtForeignToplevelHandleV1) -> Option<Visibility>;
}

impl VisibilityState {
    pub fn new<D, F>(dh: &DisplayHandle, client_filter: F) -> Self
    where
        D: GlobalDispatch<KoraToplevelVisibilityManagerV1, VisibilityGlobalData> + 'static,
        F: for<'a> Fn(&'a Client) -> bool + Send + Sync + 'static,
    {
        Self {
            _global: dh.create_global::<D, KoraToplevelVisibilityManagerV1, _>(
                2,
                VisibilityGlobalData {
                    filter: Box::new(client_filter),
                },
            ),
            subscriptions: Vec::new(),
        }
    }

    /// Whether any client follows a toplevel, so the shell can skip the work when none does.
    pub fn is_watched(&self) -> bool {
        !self.subscriptions.is_empty()
    }

    /// Whether any client is told of presses, so the input path can skip the work when none is.
    pub fn follows_presses(&self) -> bool {
        self.subscriptions
            .iter()
            .any(|s| s.handle.version() >= kora_toplevel_visibility_v1::EVT_PRESSED_SINCE)
    }

    /// Tell the followers of each toplevel that `is_pressed` picks that it was pressed at `now`.
    pub fn pressed<D: VisibilityHandler>(
        state: &mut D,
        now: Instant,
        is_pressed: impl Fn(&D, &ExtForeignToplevelHandleV1) -> bool,
    ) {
        let mut subscriptions = std::mem::take(&mut state.visibility_state().subscriptions);
        for subscription in &mut subscriptions {
            let handle = &subscription.handle;
            let told = subscription
                .pressed
                .is_some_and(|last| now.duration_since(last) < PRESS_SPACING);
            if !told
                && handle.version() >= kora_toplevel_visibility_v1::EVT_PRESSED_SINCE
                && let Ok(toplevel) = subscription.toplevel.upgrade()
                && is_pressed(state, &toplevel)
            {
                handle.pressed();
                subscription.pressed = Some(now);
            }
        }
        state.visibility_state().subscriptions = subscriptions;
    }

    /// Send each followed toplevel's state where it changed.
    pub fn refresh<D: VisibilityHandler>(state: &mut D) {
        let mut subscriptions = std::mem::take(&mut state.visibility_state().subscriptions);
        subscriptions.retain_mut(|subscription| {
            if !subscription.handle.is_alive() {
                return false;
            }
            let Ok(toplevel) = subscription.toplevel.upgrade() else {
                return true;
            };
            if let Some(flags) = state.toplevel_visibility(&toplevel).map(Visibility::flags)
                && subscription.sent != Some(flags)
            {
                subscription.handle.state(flags);
                subscription.sent = Some(flags);
            }
            true
        });
        state.visibility_state().subscriptions = subscriptions;
    }
}

impl<D> GlobalDispatch<KoraToplevelVisibilityManagerV1, VisibilityGlobalData, D> for VisibilityState
where
    D: GlobalDispatch<KoraToplevelVisibilityManagerV1, VisibilityGlobalData>
        + Dispatch<KoraToplevelVisibilityManagerV1, ()>
        + 'static,
{
    fn bind(
        _state: &mut D,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<KoraToplevelVisibilityManagerV1>,
        _data: &VisibilityGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &VisibilityGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<KoraToplevelVisibilityManagerV1, (), D> for VisibilityState
where
    D: Dispatch<KoraToplevelVisibilityManagerV1, ()>
        + Dispatch<KoraToplevelVisibilityV1, ()>
        + VisibilityHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &KoraToplevelVisibilityManagerV1,
        request: kora_toplevel_visibility_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        if let kora_toplevel_visibility_manager_v1::Request::GetVisibility { id, toplevel } =
            request
        {
            let handle = data_init.init(id, ());
            // Another client's handle would let it follow windows it cannot list.
            if !toplevel.id().same_client_as(&handle.id()) {
                return;
            }
            state.visibility_state().subscriptions.push(Subscription {
                handle,
                toplevel: toplevel.downgrade(),
                sent: None,
                pressed: None,
            });
            Self::refresh(state);
        }
    }
}

impl<D> Dispatch<KoraToplevelVisibilityV1, (), D> for VisibilityState
where
    D: Dispatch<KoraToplevelVisibilityV1, ()> + VisibilityHandler,
{
    fn request(
        _state: &mut D,
        _client: &Client,
        _resource: &KoraToplevelVisibilityV1,
        _request: kora_toplevel_visibility_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
    }

    fn destroyed(
        state: &mut D,
        _client: ClientId,
        resource: &KoraToplevelVisibilityV1,
        _data: &(),
    ) {
        state
            .visibility_state()
            .subscriptions
            .retain(|s| s.handle != *resource);
    }
}

macro_rules! delegate_toplevel_visibility {
    ($ty:ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($ty: [
            $crate::wayland::protocols::toplevel_visibility::kora_toplevel_visibility_manager_v1::KoraToplevelVisibilityManagerV1: $crate::wayland::protocols::toplevel_visibility::VisibilityGlobalData
        ] => $crate::wayland::protocols::toplevel_visibility::VisibilityState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            $crate::wayland::protocols::toplevel_visibility::kora_toplevel_visibility_manager_v1::KoraToplevelVisibilityManagerV1: ()
        ] => $crate::wayland::protocols::toplevel_visibility::VisibilityState);
        smithay::reexports::wayland_server::delegate_dispatch!($ty: [
            $crate::wayland::protocols::toplevel_visibility::kora_toplevel_visibility_v1::KoraToplevelVisibilityV1: ()
        ] => $crate::wayland::protocols::toplevel_visibility::VisibilityState);
    };
}
pub(crate) use delegate_toplevel_visibility;
