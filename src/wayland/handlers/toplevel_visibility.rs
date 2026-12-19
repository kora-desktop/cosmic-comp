// SPDX-License-Identifier: GPL-3.0-only

use smithay::{
    reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    utils::IsAlive,
};

use crate::{
    state::State,
    wayland::protocols::{
        toplevel_info::window_from_ext_handle,
        toplevel_visibility::{
            Visibility, VisibilityHandler, VisibilityState, delegate_toplevel_visibility,
        },
    },
};

impl VisibilityHandler for State {
    fn visibility_state(&mut self) -> &mut VisibilityState {
        &mut self.common.toplevel_visibility_state
    }

    fn toplevel_visibility(&self, toplevel: &ExtForeignToplevelHandleV1) -> Option<Visibility> {
        let window = window_from_ext_handle(self, toplevel)?;
        if !window.alive() {
            return None;
        }
        Some(self.common.shell.read().toplevel_visibility(window))
    }
}

delegate_toplevel_visibility!(State);
