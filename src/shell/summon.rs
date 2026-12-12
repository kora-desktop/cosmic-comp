// SPDX-License-Identifier: GPL-3.0-only

//! A window launched from a desktop widget grows out of it: the widget's rectangle rides on the
//! activation token to the window, which opens from it (`window_motion::open_pose`) on the
//! summon spring.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface, utils::Rectangle,
    wayland::compositor::with_states,
};

use crate::utils::prelude::Global;

/// The widget an activation token was asked for, kept on the token.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SummonFrom(pub Rectangle<i32, Global>);

/// A token's widget, kept on the toplevel it activated until that maps.
#[derive(Debug, Default)]
struct Pending(Mutex<Option<(Rectangle<i32, Global>, Instant)>>);

/// A launch that has not mapped by then was not this click's.
const PENDING_FOR: Duration = Duration::from_secs(10);

/// An activation arriving this soon after the map still grows the window out of its widget.
pub const LATE_ACTIVATION: Duration = Duration::from_millis(250);

pub fn remember(surface: &WlSurface, from: Rectangle<i32, Global>) {
    with_states(surface, |states| {
        let pending = states.data_map.get_or_insert_threadsafe(Pending::default);
        *pending.0.lock().unwrap() = Some((from, Instant::now()));
    });
}

pub fn take(surface: &WlSurface) -> Option<Rectangle<i32, Global>> {
    with_states(surface, |states| {
        let pending = states.data_map.get::<Pending>()?;
        let (from, at) = pending.0.lock().unwrap().take()?;
        (at.elapsed() < PENDING_FOR).then_some(from)
    })
}
