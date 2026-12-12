//! A stream client's pointer: it points, clicks and scrolls in the game on its stream output
//! only, never in another window, the desk or a compositor shortcut, and the seat's own
//! pointer stays where it is.

use std::collections::HashSet;

use smithay::{
    backend::input::{Axis, AxisSource, ButtonState, InputTime},
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, CursorImageStatus, MotionEvent, PointerHandle, PointerTarget,
            RelativeMotionEvent,
        },
    },
    output::Output,
    reexports::wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Logical, Point, SERIAL_COUNTER, Serial},
    wayland::seat::WaylandFocus,
};

use crate::{
    shell::{CosmicSurface, Shell},
    state::State,
    utils::prelude::*,
};

use super::target::PointerFocusTarget;

/// What a stream client does with its pointer; distances and points in output pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StreamPointerEvent {
    MoveTo(f64, f64),
    MoveBy(f64, f64),
    /// A Linux button code (`BTN_LEFT` ...).
    Button(u32, bool),
    /// A scroll: wheel steps of 120 when it comes from a wheel, else a finger's distance.
    /// Nothing at all ends a finger scroll.
    Scroll {
        dx: f64,
        dy: f64,
        v120: (i32, i32),
    },
}

/// The pointer of one stream output.
#[derive(Debug, Default)]
pub struct StreamPointer {
    /// In the output's logical coordinates.
    location: Point<f64, Logical>,
    /// The surface it entered, with that enter's serial and the surface's place.
    entered: Option<(PointerFocusTarget, Serial, Point<f64, Global>)>,
    buttons: HashSet<u32>,
    /// What the game set as its cursor.
    cursor: Option<CursorImageStatus>,
}

/// A client of a window placed on `output`, or an override-redirect window of it.
fn game_clients(shell: &Shell, output: &Output) -> Vec<Client> {
    let Some(space) = shell.active_space(output) else {
        return Vec::new();
    };
    let fullscreen = space.get_fullscreen_surfaces().map(|f| f.surface.clone());
    let mapped = space
        .mapped()
        .flat_map(|m| m.windows().map(|(w, _)| w).collect::<Vec<_>>());
    let overrides = (shell.stream_overrides.iter())
        .filter(|(_, at)| at == output)
        .map(|(or, _)| CosmicSurface::from(or.clone()));
    fullscreen
        .chain(mapped)
        .filter(|w| shell.stream_output_for(w).as_ref() == Some(output))
        .chain(overrides)
        .filter_map(|w| w.wl_surface().and_then(|s| s.client()))
        .collect()
}

/// Whether a pointer event may go to `target`'s client: one of the game's, and not the one
/// the seat's own pointer is over, which cannot follow two pointers.
fn may_point<C: PartialEq>(target: Option<&C>, game: &[C], seat_on: Option<&C>) -> bool {
    target.is_some_and(|t| game.contains(t) && seat_on != Some(t))
}

/// `at` moved by `by`, kept inside `size`.
fn clamp(at: Point<f64, Logical>, size: (f64, f64)) -> Point<f64, Logical> {
    let max = |v: f64| (v - 1.0).max(0.0);
    (at.x.clamp(0.0, max(size.0)), at.y.clamp(0.0, max(size.1))).into()
}

fn client_of(target: &PointerFocusTarget) -> Option<Client> {
    target.wl_surface().and_then(|s| s.client())
}

/// Moves, clicks or scrolls in the game on stream output `name`. Dropped when nothing of
/// the game is under the pointer, or while the seat's pointer is over the game's client.
pub fn stream_pointer(state: &mut State, name: &str, event: StreamPointerEvent) {
    let shell_arc = state.common.shell.clone();
    let mut shell = shell_arc.write();
    let seat = shell.seats.last_active().clone();
    let output = shell.outputs().find(|o| o.name() == name).cloned();
    let (Some(pointer), Some(output)) = (seat.get_pointer(), output) else {
        return;
    };
    let scale = output.current_scale().fractional_scale();
    let geo = output.geometry().to_f64();
    let size = (geo.size.w, geo.size.h);
    let sp = shell.stream_pointers.entry(name.to_owned()).or_default();
    let mut delta = None;
    match event {
        StreamPointerEvent::MoveTo(x, y) => {
            sp.location = clamp((x / scale, y / scale).into(), size);
        }
        StreamPointerEvent::MoveBy(dx, dy) => {
            let by = Point::<f64, Logical>::from((dx / scale, dy / scale));
            sp.location = clamp(sp.location + by, size);
            delta = Some(by);
        }
        _ => {}
    }
    let global = geo.loc + sp.location.as_global();
    // As with a mouse, the surface a button went down on keeps the pointer until it is up.
    let grab = (!sp.buttons.is_empty())
        .then(|| sp.entered.clone())
        .flatten()
        .filter(|(target, ..)| target.alive())
        .map(|(target, _, at)| (target, at));
    let held = sp.buttons.clone();
    let entered = sp.entered.clone();
    let under = grab.or_else(|| State::surface_under(global, &output, &shell));
    let game = game_clients(&shell, &output);
    let seat_on = pointer.current_focus().as_ref().and_then(client_of);
    let target = under.filter(|(t, _)| may_point(client_of(t).as_ref(), &game, seat_on.as_ref()));
    drop(shell);

    let time = InputTime::from_millis(state.common.clock.now().as_millis());
    let entered_now = entered
        .as_ref()
        .filter(|(_, serial, _)| pointer.last_enter() == Some(*serial));
    let Some((target, at)) = target else {
        tracing::debug!(%name, ?event, "nothing of the streamed game is under its pointer");
        if let Some((old, ..)) = entered_now.filter(|(old, ..)| old.alive()) {
            old.leave(&seat, state, SERIAL_COUNTER.next_serial(), time);
        }
        let mut shell = shell_arc.write();
        if let Some(sp) = shell.stream_pointers.get_mut(name) {
            sp.entered = None;
            if let StreamPointerEvent::Button(button, false) = event {
                sp.buttons.remove(&button);
            }
        }
        return;
    };
    let local = (global - at).as_logical();
    let serial = match entered_now {
        Some((old, serial, _)) if *old == target => {
            if matches!(
                event,
                StreamPointerEvent::MoveTo(..) | StreamPointerEvent::MoveBy(..)
            ) {
                let motion = MotionEvent {
                    location: local,
                    serial: *serial,
                    time,
                };
                target.motion(&seat, state, &motion);
            }
            *serial
        }
        old => {
            if let Some((old, ..)) = old.filter(|(old, ..)| old.alive()) {
                old.leave(&seat, state, SERIAL_COUNTER.next_serial(), time);
            }
            let serial = SERIAL_COUNTER.next_serial();
            let motion = MotionEvent {
                location: local,
                serial,
                time,
            };
            target.enter(&seat, state, &motion);
            serial
        }
    };
    if let Some(delta) = delta {
        let relative = RelativeMotionEvent {
            delta,
            delta_unaccel: delta,
            time,
        };
        target.relative_motion(&seat, state, &relative);
    }
    let mut buttons = held;
    match event {
        StreamPointerEvent::Button(button, pressed) => {
            let changed = if pressed {
                buttons.insert(button)
            } else {
                buttons.remove(&button)
            };
            if changed {
                let state_of = if pressed {
                    ButtonState::Pressed
                } else {
                    ButtonState::Released
                };
                let click = ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time,
                    button,
                    state: state_of,
                };
                target.button(&seat, state, &click);
            }
        }
        StreamPointerEvent::Scroll { dx, dy, v120 } => {
            target.axis(&seat, state, axis(time, dx, dy, v120))
        }
        _ => {}
    }
    target.frame(&seat, state);
    let mut shell = shell_arc.write();
    if let Some(sp) = shell.stream_pointers.get_mut(name) {
        sp.entered = Some((target, serial, at));
        sp.buttons = buttons;
    }
}

fn axis(time: InputTime, dx: f64, dy: f64, v120: (i32, i32)) -> AxisFrame {
    let wheel = v120 != (0, 0);
    let source = if wheel {
        AxisSource::Wheel
    } else {
        AxisSource::Finger
    };
    let mut frame = AxisFrame::new(time).source(source);
    if !wheel && dx == 0.0 && dy == 0.0 {
        return frame.stop(Axis::Horizontal).stop(Axis::Vertical);
    }
    for (axis, value, steps) in [(Axis::Horizontal, dx, v120.0), (Axis::Vertical, dy, v120.1)] {
        if value != 0.0 {
            frame = frame.value(axis, value);
        }
        if steps != 0 {
            frame = frame.v120(axis, steps);
        }
    }
    frame
}

/// Lets go of every button the stream client of `name` held, and leaves the game, as its
/// output goes.
pub fn release_stream_pointer(state: &mut State, name: &str) {
    let held = (state.common.shell.read().stream_pointers.get(name))
        .map(|sp| sp.buttons.clone())
        .unwrap_or_default();
    for button in held {
        stream_pointer(state, name, StreamPointerEvent::Button(button, false));
    }
    let gone = state.common.shell.write().stream_pointers.remove(name);
    let seat = state.common.shell.read().seats.last_active().clone();
    let Some(pointer) = seat.get_pointer() else {
        return;
    };
    if let Some((target, serial, _)) = gone.and_then(|sp| sp.entered)
        && pointer.last_enter() == Some(serial)
        && target.alive()
    {
        let time = InputTime::from_millis(state.common.clock.now().as_millis());
        target.leave(&seat, state, SERIAL_COUNTER.next_serial(), time);
    }
}

/// Keeps a cursor a game sets for a stream pointer off the seat, whose user does not point
/// there; true when it was one. The game can only set one with that pointer's last enter.
pub fn take_cursor(state: &mut State, seat: &Seat<State>, image: &CursorImageStatus) -> bool {
    let Some(serial) = seat
        .get_pointer()
        .as_ref()
        .and_then(PointerHandle::last_enter)
    else {
        return false;
    };
    let mut shell = state.common.shell.write();
    let Some(sp) = (shell.stream_pointers.values_mut())
        .find(|sp| sp.entered.as_ref().is_some_and(|(_, s, _)| *s == serial))
    else {
        return false;
    };
    sp.cursor = Some(image.clone());
    true
}

impl Shell {
    /// The game's cursor on stream output `output` and where it points, while it points at
    /// the game.
    pub fn stream_cursor(&self, output: &Output) -> Option<(WlSurface, Point<f64, Logical>)> {
        let sp = self.stream_pointers.get(&output.name())?;
        sp.entered.as_ref()?;
        match &sp.cursor {
            Some(CursorImageStatus::Surface(surface)) if surface.alive() => {
                Some((surface.clone(), sp.location))
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_reaches_only_the_game_s_client() {
        let game = ["game", "game x server"];
        assert!(may_point(Some(&"game"), &game, None));
        assert!(may_point(Some(&"game x server"), &game, Some(&"terminal")));
        // The desk, a panel or another window on that output.
        assert!(!may_point(Some(&"panel"), &game, None));
        assert!(!may_point(None, &game, None));
    }

    #[test]
    fn the_pointer_is_dropped_while_the_seat_points_at_the_game_s_client() {
        // The box's user points at Steam in the game's own X server.
        assert!(!may_point(
            Some(&"x server"),
            &["x server"],
            Some(&"x server")
        ));
    }

    #[test]
    fn the_pointer_stays_on_its_output() {
        let size = (1920.0, 1080.0);
        let at = |x: f64, y: f64| clamp((x, y).into(), size);
        assert_eq!(at(10.0, 20.0), (10.0, 20.0).into());
        assert_eq!(at(-5.0, 2000.0), (0.0, 1079.0).into());
        assert_eq!(at(1920.0, 1080.0), (1919.0, 1079.0).into());
    }

    #[test]
    fn a_wheel_scroll_has_steps_and_a_finger_scroll_ends() {
        let time = InputTime::from_millis(1);
        let wheel = axis(time, 0.0, 15.0, (0, 120));
        assert_eq!(wheel.source, Some(AxisSource::Wheel));
        assert_eq!(wheel.v120, Some((0, 120)));
        let finger = axis(time, 4.0, 0.0, (0, 0));
        assert_eq!(finger.source, Some(AxisSource::Finger));
        assert_eq!(finger.axis, (4.0, 0.0));
        let end = axis(time, 0.0, 0.0, (0, 0));
        assert_eq!(end.stop, (true, true));
    }
}
