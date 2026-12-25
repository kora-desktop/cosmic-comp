// SPDX-License-Identifier: GPL-3.0-only

//! The mouse button or finger that holds what it went down on. A move or resize that begins
//! with neither hangs on the pointer until the next click.

use smithay::{
    input::{Seat, SeatHandler, pointer::ClickGrab, touch::TouchDownGrab},
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::Serial,
    wayland::seat::WaylandFocus,
};

use super::fingers;

/// The finger that holds the touch screen, with what it went down on.
fn finger<D: SeatHandler + 'static, T>(
    seat: &Seat<D>,
    then: impl FnOnce(Serial, Option<&D::TouchFocus>) -> Option<T>,
) -> Option<T> {
    seat.get_touch()?.with_grab(|press, grab| {
        let start = &grab.downcast_ref::<TouchDownGrab<D>>()?.start_data;
        fingers::is_down(seat, start.slot).then_some(())?;
        then(press, start.focus.as_ref().map(|(focus, _)| focus))
    })?
}

/// The same for a button. The grab that a closed menu leaves behind is no press.
fn button<D: SeatHandler + 'static, T>(
    seat: &Seat<D>,
    then: impl FnOnce(Serial, Option<&D::PointerFocus>) -> Option<T>,
) -> Option<T> {
    seat.get_pointer()?.with_grab(|press, grab| {
        grab.is::<ClickGrab<D>>().then_some(())?;
        let focus = grab.start_data().focus.as_ref();
        then(press, focus.map(|(focus, _)| focus))
    })?
}

/// The press that still holds `seat` for what a finger or a button asked `at` that event: the
/// first finger, also when one that went down beside it asks, or the button that was down by then.
pub fn held<D: SeatHandler + 'static>(seat: &Seat<D>, at: Serial) -> Option<Serial> {
    finger(seat, |press, _| {
        (at.is_no_older_than(&press) && fingers::holds(seat, at)).then_some(press)
    })
    .or_else(|| {
        button(seat, |press, _| {
            at.is_no_older_than(&press).then_some(press)
        })
    })
}

/// The press that holds a window of the program of `surface`, for one that cannot name it.
pub fn held_on<D>(seat: &Seat<D>, surface: &WlSurface) -> Option<Serial>
where
    D: SeatHandler + 'static,
    D::PointerFocus: WaylandFocus,
    D::TouchFocus: WaylandFocus,
{
    let id = surface.id();
    button(seat, |press, focus| {
        focus?.same_client_as(&id).then_some(press)
    })
    .or_else(|| {
        finger(seat, |press, focus| {
            focus?.same_client_as(&id).then_some(press)
        })
    })
}
