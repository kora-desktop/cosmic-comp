//! A game streamed to a phone is never told it lost the keyboard focus to the box's own
//! user: games pause on focus loss and drop pad input while unfocused. Keys still go only
//! to what the seat focuses.

use smithay::{
    input::{Seat, keyboard::KeyboardTarget},
    reexports::wayland_server::{Resource, protocol::wl_keyboard::KeyState},
    utils::{IsAlive, Serial},
    wayland::seat::WaylandFocus,
    xwayland::xwm::XwmId,
};

use crate::{
    shell::CosmicSurface,
    state::{Common, State},
};

use super::target::KeyboardFocusTarget;

fn window_of(target: &KeyboardFocusTarget) -> Option<CosmicSurface> {
    match target {
        KeyboardFocusTarget::Element(mapped) => Some(mapped.active_window()),
        KeyboardFocusTarget::Fullscreen(surface) => Some(surface.clone()),
        _ => None,
    }
}

/// The streamed window that keeps its focus as focus moves from `old` to `new`. Never
/// when `new` is the same client (a popup, or another window of its X server): one client
/// cannot hold two focuses.
fn holds(
    streamed: impl Fn(&CosmicSurface) -> bool,
    old: &KeyboardFocusTarget,
    new: Option<&KeyboardFocusTarget>,
) -> Option<CosmicSurface> {
    let window = window_of(old)?;
    let client = window.wl_surface().and_then(|s| s.client())?;
    let same_client = new
        .and_then(|new| new.wl_surface())
        .is_some_and(|s| s.client().as_ref() == Some(&client));
    (!same_client && streamed(&window)).then_some(window)
}

/// Runs before the seat's keyboard focus moves to `target`.
pub fn before_focus_change(
    state: &mut State,
    seat: &Seat<State>,
    target: Option<&KeyboardFocusTarget>,
    serial: Serial,
) {
    release_unstreamed(state, seat, target, serial);
    let Some(keyboard) = seat.get_keyboard() else {
        return;
    };
    let Some(old) = keyboard.current_focus() else {
        return;
    };
    let window = {
        let shell = state.common.shell.read();
        holds(|w| shell.stream_output_for(w).is_some(), &old, target)
    };
    let Some(window) = window else {
        return;
    };
    if state.common.stream_focus_held.contains(&window) {
        return;
    }
    // A leave would release held keys in the client; without one they would stick.
    if let Some(client) = window.wl_surface().and_then(|s| s.client()) {
        let time = state.common.clock.now().as_millis();
        let pressed = keyboard.pressed_keys();
        let mods = keyboard.modifier_state().serialized;
        for kbd in keyboard.client_keyboards(&client) {
            for code in &pressed {
                kbd.key(serial.into(), time, code.raw() - 8, KeyState::Released);
            }
            kbd.modifiers(serial.into(), 0, 0, mods.locked, mods.layout_effective);
        }
    }
    tracing::info!(title = %window.title(), "a streamed game keeps its focus");
    state.common.stream_focus_held.push(window);
}

/// A held window gets no leave.
pub fn is_held(state: &State, target: &KeyboardFocusTarget) -> bool {
    window_of(target).is_some_and(|w| state.common.stream_focus_held.contains(&w))
}

/// Ends `target`'s hold as the seat focuses it again; true when it needs no enter. An X
/// window still gets one: its X server's focus may have moved meanwhile.
pub fn take(state: &mut State, target: &KeyboardFocusTarget) -> bool {
    let Some(window) = window_of(target) else {
        return false;
    };
    let held = &mut state.common.stream_focus_held;
    let Some(pos) = held.iter().position(|w| *w == window) else {
        return false;
    };
    held.remove(pos);
    window.x11_surface().is_none()
}

impl Common {
    /// Keys typed elsewhere must not be forwarded to an X server whose focus a game keeps.
    pub fn stream_focus_held_in(&self, xwm: XwmId) -> bool {
        (self.stream_focus_held.iter())
            .any(|w| w.x11_surface().is_some_and(|x| x.xwm_id() == Some(xwm)))
    }
}

/// Lets go of held windows that are gone or no longer streamed, with the leave they missed.
/// One about to be focused stays held, so it gets neither that leave nor a second enter.
pub fn release_unstreamed(
    state: &mut State,
    seat: &Seat<State>,
    target: Option<&KeyboardFocusTarget>,
    serial: Serial,
) {
    if state.common.stream_focus_held.is_empty() {
        return;
    }
    let next = target.and_then(window_of);
    let held = std::mem::take(&mut state.common.stream_focus_held);
    let (keep, release): (Vec<_>, Vec<_>) = {
        let shell = state.common.shell.read();
        (held.into_iter())
            .filter(|w| w.alive())
            .partition(|w| next.as_ref() == Some(w) || shell.stream_output_for(w).is_some())
    };
    state.common.stream_focus_held = keep;
    for window in release {
        KeyboardTarget::leave(&window, seat, state, serial);
    }
}
