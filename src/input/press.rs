// SPDX-License-Identifier: GPL-3.0-only

//! The mouse button or finger that holds what it went down on. A move or resize that begins
//! with neither hangs on the pointer until the next click.

use smithay::{
    input::{Seat, SeatHandler, pointer::ClickGrab, touch::TouchDownGrab},
    utils::Serial,
};

use super::fingers;

/// The press that still holds `seat`: the finger that went down with `at`, or the button that
/// was down by then. Without `at`, any. The grab that a closed menu leaves behind is no press.
pub fn held<D: SeatHandler + 'static>(seat: &Seat<D>, at: Option<Serial>) -> Option<Serial> {
    let finger = seat.get_touch().and_then(|touch| {
        touch.with_grab(|press, grab| {
            grab.downcast_ref::<TouchDownGrab<D>>()
                .filter(|grab| fingers::is_down(seat, grab.start_data.slot))
                .filter(|_| at.is_none_or(|at| at == press))
                .map(|_| press)
        })
    });
    let button = seat.get_pointer().and_then(|pointer| {
        pointer.with_grab(|press, grab| {
            (grab.is::<ClickGrab<D>>() && at.is_none_or(|at| at.is_no_older_than(&press)))
                .then_some(press)
        })
    });
    finger.flatten().or(button.flatten())
}
