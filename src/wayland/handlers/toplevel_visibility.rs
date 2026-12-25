// SPDX-License-Identifier: GPL-3.0-only

use std::time::Instant;

use smithay::{
    desktop::PopupKind,
    reexports::wayland_protocols::ext::foreign_toplevel_list::v1::server::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1,
    utils::IsAlive,
};

use crate::{
    shell::focus::target::{KeyboardFocusTarget, PointerFocusTarget},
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

/// Tell the followers of the window behind `target` that the user pressed something in it.
/// Called only for input a person's device sent and the window receives.
pub fn report_press(state: &mut State, target: Option<PointerFocusTarget>) {
    let moves_on_to = {
        let shell = state.common.shell.read();
        (shell.close_asks.person_waits())
            .then(|| target.as_ref()?.toplevel(&shell))
            .flatten()
    };
    if let Some(window) = moves_on_to {
        let asks = &mut state.common.shell.write().close_asks;
        asks.person_moved_on(Some(&window));
    }
    if !state.common.toplevel_visibility_state.follows_presses() {
        return;
    }
    let window = match target {
        // The compositor draws these; the client never sees the press.
        None | Some(PointerFocusTarget::StackUI(_) | PointerFocusTarget::WindowUI(_)) => None,
        Some(target) => target.toplevel(&state.common.shell.read()),
    };
    if let Some(window) = window {
        VisibilityState::pressed(state, Instant::now(), |state, toplevel| {
            window_from_ext_handle(state, toplevel) == Some(&window)
        });
    }
}

/// Where a key goes, as a target `report_press` takes: a window or one of its popups.
pub fn keyed_target(focus: Option<KeyboardFocusTarget>) -> Option<PointerFocusTarget> {
    focus
        .filter(|focus| {
            matches!(
                focus,
                KeyboardFocusTarget::Element(_)
                    | KeyboardFocusTarget::Fullscreen(_)
                    | KeyboardFocusTarget::Popup(PopupKind::Xdg(_))
            )
        })
        .map(PointerFocusTarget::from)
}
