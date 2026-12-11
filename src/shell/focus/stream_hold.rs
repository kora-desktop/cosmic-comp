//! A game streamed to a phone is never told it lost the keyboard focus to the box's own
//! user: games pause on focus loss and drop pad input while unfocused. Keys still go only
//! to what the seat focuses.

use std::collections::HashSet;

use smithay::{
    input::{Seat, keyboard::KeyboardTarget},
    reexports::wayland_server::{Resource, protocol::wl_keyboard::KeyState},
    utils::{IsAlive, SERIAL_COUNTER, Serial},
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

/// The window a stream client's keys go to: the game on its stream output, while the seat
/// focuses it or it keeps its focus. Never another window, so nothing the box's user has
/// open gets them.
fn key_target<W: Clone>(on_stream: impl Fn(&W) -> bool, focus: Option<W>, held: &[W]) -> Option<W> {
    focus
        .into_iter()
        .chain(held.iter().cloned())
        .find(on_stream)
}

/// The seat focuses another window of `target`'s own client, which would hand it a key
/// meant for `target`: an X server gives keys to the window it focuses.
fn shares_client<W: PartialEq, C: PartialEq>(
    client: impl Fn(&W) -> Option<C>,
    focus: Option<&W>,
    target: &W,
) -> bool {
    let Some(focus) = focus else {
        return false;
    };
    focus != target && client(focus).is_some_and(|c| client(target) == Some(c))
}

/// The modifier mask a game needs with `pressed` held: Shift, Control, Alt (Mod1) and the
/// logo key (Mod4), as every evdev keymap maps them.
fn modifier_mask(pressed: &HashSet<u32>) -> u32 {
    [
        ([42, 54], 1),
        ([29, 97], 4),
        ([56, 56], 8),
        ([125, 126], 64),
    ]
    .into_iter()
    .filter(|(codes, _)| codes.iter().any(|c| pressed.contains(c)))
    .fold(0, |mask, (_, bit)| mask | bit)
}

/// Presses or lets go of key `code` (a Linux key code) in the game on stream output `name`
/// only. The seat's own key state, and what it focuses, stay as they are.
pub fn stream_key(state: &mut State, name: &str, code: u32, pressed: bool) {
    let seat = state.common.shell.read().seats.last_active().clone();
    let Some(keyboard) = seat.get_keyboard() else {
        return;
    };
    let focus = keyboard.current_focus().as_ref().and_then(window_of);
    let target = {
        let shell = state.common.shell.read();
        let on_stream = |w: &CosmicSurface| {
            (shell.stream_output_for(w)).is_some_and(|output| output.name() == name)
        };
        key_target(on_stream, focus.clone(), &state.common.stream_focus_held)
    };
    let client_of = |w: &CosmicSurface| w.wl_surface().and_then(|s| s.client());
    // A key going up still goes, so none stays down in the game.
    if pressed
        && target
            .as_ref()
            .is_some_and(|t| shares_client(client_of, focus.as_ref(), t))
    {
        tracing::debug!(%name, code, "another window of the game's client has the focus");
        return;
    }
    let held = state.common.stream_keys.entry(name.to_owned()).or_default();
    let changed = if pressed {
        held.insert(code)
    } else {
        held.remove(&code)
    };
    if !changed {
        return;
    }
    let mask = modifier_mask(held);
    let client = (target.as_ref())
        .and_then(|w| w.wl_surface())
        .and_then(|s| s.client());
    let Some(client) = client else {
        tracing::debug!(%name, code, "no streamed game has the focus for a key");
        return;
    };
    let serial = SERIAL_COUNTER.next_serial();
    let time = state.common.clock.now().as_millis();
    let key_state = if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    };
    let seat_mods = keyboard.modifier_state().serialized;
    for kbd in keyboard.client_keyboards(&client) {
        kbd.key(serial.into(), time, code, key_state);
        kbd.modifiers(
            serial.into(),
            mask,
            0,
            seat_mods.locked,
            seat_mods.layout_effective,
        );
    }
}

/// Lets go of every key a stream client held in the game on `name`, as its output goes.
pub fn release_stream_keys(state: &mut State, name: &str) {
    let Some(held) = state.common.stream_keys.get(name).cloned() else {
        return;
    };
    for code in held {
        stream_key(state, name, code, false);
    }
    state.common.stream_keys.remove(name);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_go_only_to_the_game_on_the_stream_output() {
        let on_stream = |w: &&str| w.starts_with("game");
        assert_eq!(key_target(on_stream, Some("game"), &[]), Some("game"));
        // The box's user focuses a terminal: the game keeps its focus and gets the keys.
        assert_eq!(
            key_target(on_stream, Some("terminal"), &["game held"]),
            Some("game held")
        );
        assert_eq!(key_target(on_stream, Some("terminal"), &[]), None);
        assert_eq!(key_target(on_stream, None, &["browser"]), None);
    }

    #[test]
    fn a_key_is_dropped_while_another_window_of_the_game_s_client_has_the_focus() {
        let client = |w: &&str| w.split(' ').next().map(str::to_owned);
        // The game keeps its focus, and the box's user clicks Steam in the same X server.
        assert!(shares_client(client, Some(&"x11 steam"), &"x11 game"));
        assert!(!shares_client(client, Some(&"x11 game"), &"x11 game"));
        assert!(!shares_client(client, Some(&"wayland panel"), &"x11 game"));
        assert!(!shares_client(client, None, &"x11 game"));
    }

    #[test]
    fn held_modifiers_make_the_mask() {
        let held = |codes: &[u32]| codes.iter().copied().collect::<HashSet<_>>();
        assert_eq!(modifier_mask(&held(&[30])), 0);
        assert_eq!(modifier_mask(&held(&[54, 30])), 1);
        assert_eq!(modifier_mask(&held(&[29, 56])), 4 | 8);
        assert_eq!(modifier_mask(&held(&[125, 42, 97])), 64 | 1 | 4);
    }
}
