// SPDX-License-Identifier: GPL-3.0-only

//! The bars around a fullscreen window smaller than its output belong to that window: the
//! pointer there shows the window's cursor, and a constraint the window asks for holds there.

use crate::{
    shell::{CosmicSurface, SeatExt, Shell},
    state::State,
    utils::prelude::*,
};
use smithay::{
    input::{
        Seat,
        pointer::{CursorImageStatus, MotionEvent},
    },
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Point, Rectangle, SERIAL_COUNTER},
    wayland::{
        compositor::{get_parent, with_states},
        pointer_constraints::with_pointer_constraint,
        seat::WaylandFocus,
    },
};
use std::sync::Mutex;

/// The cursor a window's client last showed, kept when the pointer leaves it.
#[derive(Default)]
struct WindowCursor(Mutex<Option<CursorImageStatus>>);

fn root(surface: &WlSurface) -> WlSurface {
    let mut root = surface.clone();
    while let Some(parent) = get_parent(&root) {
        root = parent;
    }
    root
}

/// Keeps the cursor `surface`'s window shows, before the pointer leaving it resets the cursor.
pub fn remember(surface: &WlSurface, status: CursorImageStatus) {
    if !surface.alive() {
        return;
    }
    with_states(&root(surface), |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(WindowCursor::default);
        *states
            .data_map
            .get::<WindowCursor>()
            .unwrap()
            .0
            .lock()
            .unwrap() = Some(status);
    });
}

fn remembered(surface: &WlSurface) -> Option<CursorImageStatus> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<WindowCursor>()
            .and_then(|cursor| cursor.0.lock().unwrap().clone())
    })
}

/// Whether `position` is on the bars: on the output, but outside the window drawn on it.
fn on_bars(
    output: Rectangle<f64, Global>,
    window: Rectangle<f64, Global>,
    position: Point<f64, Global>,
) -> bool {
    output.contains(position) && !window.contains(position)
}

/// The point of `rect` nearest to `position`.
fn nearest_inside(
    rect: Rectangle<f64, Global>,
    position: Point<f64, Global>,
) -> Point<f64, Global> {
    let max = rect.loc + rect.size.to_point();
    Point::from((
        position
            .x
            .clamp(rect.loc.x, max.x.next_down().max(rect.loc.x)),
        position
            .y
            .clamp(rect.loc.y, max.y.next_down().max(rect.loc.y)),
    ))
}

/// The fullscreen window on top of `output` whose bars hold `position`, and where it is drawn.
fn owner(
    shell: &Shell,
    output: &Output,
    seat: &Seat<State>,
    position: Point<f64, Global>,
) -> Option<(CosmicSurface, Rectangle<f64, Global>)> {
    let workspace = shell.active_space(output)?;
    let gm = shell.game_mode_for(output);
    let controlled =
        (gm.active && gm.output.as_ref() == Some(output) && gm.workspace == Some(workspace.handle))
            .then_some(gm.game_surface.as_ref())
            .flatten();
    let fullscreen = match controlled {
        Some(base) => workspace
            .fullscreen_surfaces
            .iter()
            .find(|f| &f.surface == base)?,
        None => workspace
            .get_fullscreen(seat)
            .filter(|_| workspace.fullscreen_on_top(seat))?,
    };
    if fullscreen.is_animating() {
        return None;
    }
    let drawn = workspace
        .presented_rect(fullscreen)
        .to_global(&workspace.output);
    on_bars(output.geometry().to_f64(), drawn, position)
        .then(|| (fullscreen.surface.clone(), drawn))
}

/// Runs after the pointer moved or its focus changed. On a fullscreen window's bars, where
/// nothing takes the pointer, it shows the cursor that window last showed (none, for a game
/// that hides it), and a constraint the focused window is waiting on pulls the pointer in.
pub fn sync(state: &mut State, seat: &Seat<State>) {
    let Some(pointer) = seat.get_pointer() else {
        return;
    };
    if pointer.is_grabbed() || pointer.current_focus().is_some() {
        return;
    }
    let position = pointer.current_location().as_global();
    let output = seat.active_output();
    let shell = state.common.shell.read();
    let Some((window, drawn)) = owner(&shell, &output, seat, position) else {
        return;
    };
    let Some(root) = window.wl_surface().map(|s| s.into_owned()) else {
        return;
    };

    let focused = seat
        .get_keyboard()
        .and_then(|keyboard| keyboard.current_focus())
        .is_some_and(|focus| focus.has_surface(&shell, &root));
    let waiting = focused
        && with_pointer_constraint(&root, &pointer, |constraint| {
            constraint.is_some_and(|constraint| !constraint.is_active())
        });
    if waiting {
        let inside = nearest_inside(drawn, position);
        let under = State::surface_under(inside, &output, &shell)
            .filter(|(target, _)| target.wl_surface().as_deref() == Some(&root))
            .map(|(target, loc)| {
                let point = target
                    .client_coordinates(inside.as_logical() - loc.as_logical(), &shell)
                    .to_i32_floor();
                (target, loc.as_logical(), point)
            });
        drop(shell);
        let Some((target, loc, point)) = under else {
            return;
        };
        let holds = with_pointer_constraint(&root, &pointer, |constraint| {
            constraint.is_some_and(|constraint| {
                constraint
                    .region()
                    .is_none_or(|region| region.contains(point))
            })
        });
        if !holds {
            return;
        }
        pointer.motion(
            state,
            Some((target, loc)),
            &MotionEvent {
                location: inside.as_logical(),
                serial: SERIAL_COUNTER.next_serial(),
                time: smithay::backend::input::InputTime::now(),
            },
        );
        pointer.frame(state);
        with_pointer_constraint(&root, &pointer, |constraint| {
            if let Some(constraint) = constraint {
                constraint.activate();
            }
        });
        state
            .common
            .shell
            .write()
            .update_pointer_position(inside.to_local(&output), &output);
        return;
    }
    drop(shell);

    if let Some(status) = remembered(&root) {
        seat.set_cursor_image_status(status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Global> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn at(x: f64, y: f64) -> Point<f64, Global> {
        (x, y).into()
    }

    /// A 16:9 game on a 16:10 screen: 1440x810 drawn at y 45 of 1440x900, bars above and below.
    #[test]
    fn the_bars_are_the_output_outside_the_window() {
        let output = rect(0., 0., 1440., 900.);
        let game = rect(0., 45., 1440., 810.);
        assert!(on_bars(output, game, at(700., 10.)), "top bar");
        assert!(on_bars(output, game, at(700., 880.)), "bottom bar");
        assert!(!on_bars(output, game, at(700., 450.)), "the game");
        assert!(!on_bars(output, game, at(700., 45.)), "the game's top row");
        assert!(!on_bars(output, game, at(1500., 10.)), "another output");
    }

    #[test]
    fn a_window_that_fills_its_output_has_no_bars() {
        let output = rect(1440., 0., 1920., 1080.);
        for point in [at(1440., 0.), at(2000., 500.), at(3359., 1079.)] {
            assert!(!on_bars(output, output, point));
        }
    }

    /// A constraint the game asks for while the pointer is on a bar pulls it to the game's edge.
    #[test]
    fn a_pointer_on_the_bars_is_pulled_to_the_nearest_edge() {
        let game = rect(160., 0., 1600., 1200.);
        assert_eq!(nearest_inside(game, at(20., 600.)), at(160., 600.));
        let right = nearest_inside(game, at(1900., 1300.));
        assert!(right.x < 1760. && right.x > 1759.99, "{right:?}");
        assert!(right.y < 1200. && right.y > 1199.99, "{right:?}");
        assert!(game.contains(right));
        assert_eq!(nearest_inside(game, at(500., 500.)), at(500., 500.));
    }
}
