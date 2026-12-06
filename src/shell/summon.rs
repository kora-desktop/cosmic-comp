// SPDX-License-Identifier: GPL-3.0-only

//! A window launched from a desktop widget grows out of it: drawn at its final size, it starts
//! as the widget's rounded rectangle over the window's bottom-right corner and opens up and to
//! the left on one spring, its corners easing from the widget's to the window's.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle, Size},
    wayland::compositor::with_states,
};

use crate::utils::prelude::{Global, Local};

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

/// One frame of the reveal, in the same coordinates as the window's final `to`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reveal {
    /// How far the window is drawn from where it lands.
    pub offset: Point<f64, Logical>,
    /// The part of it shown, already moved by `offset`.
    pub clip: Rectangle<f64, Logical>,
    pub radius: f64,
}

/// The reveal at spring progress `p` (0 at the click, 1 landed) of a window landing on `to`
/// out of the widget at `from`. `radius` is the window's own corner radius.
pub fn reveal(
    p: f64,
    from: Rectangle<i32, Local>,
    to: Rectangle<i32, Local>,
    radius: f64,
) -> Reveal {
    let left = 1.0 - p;
    let (w, h) = (f64::from(to.size.w), f64::from(to.size.h));
    let (fw, fh) = (f64::from(from.size.w).min(w), f64::from(from.size.h).min(h));
    let crop = (w - fw, h - fh);
    // The window's bottom-right corner starts on the widget's.
    let start = (
        f64::from(from.loc.x) + fw - f64::from(to.loc.x) - w,
        f64::from(from.loc.y) + fh - f64::from(to.loc.y) - h,
    );
    let offset = Point::from((start.0 * left, start.1 * left));
    let inset = (crop.0 * left, crop.1 * left);
    let clip = Rectangle::new(
        Point::from((
            f64::from(to.loc.x) + offset.x + inset.0,
            f64::from(to.loc.y) + offset.y + inset.1,
        )),
        Size::from((w - inset.0, h - inset.1)),
    );
    Reveal {
        offset,
        clip,
        radius: (fw.min(fh) / 2.0 * left).max(radius),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Local> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    // Measured from the design's frames: a 126x40 widget at (1770, 968), Chat landing at
    // (440, 193) 1040x694.
    const FROM: (i32, i32, i32, i32) = (1770, 968, 126, 40);
    const TO: (i32, i32, i32, i32) = (440, 193, 1040, 694);

    #[test]
    fn it_starts_as_the_widget() {
        let r = reveal(
            0.0,
            rect(FROM.0, FROM.1, FROM.2, FROM.3),
            rect(TO.0, TO.1, TO.2, TO.3),
            12.0,
        );
        assert_eq!(r.offset, Point::from((416.0, 121.0)));
        assert_eq!(
            r.clip,
            Rectangle::new(Point::from((1770.0, 968.0)), Size::from((126.0, 40.0)))
        );
        assert_eq!(r.radius, 20.0);
    }

    #[test]
    fn it_lands_whole_with_its_own_corners() {
        let r = reveal(
            1.0,
            rect(FROM.0, FROM.1, FROM.2, FROM.3),
            rect(TO.0, TO.1, TO.2, TO.3),
            12.0,
        );
        assert_eq!(r.offset, Point::from((0.0, 0.0)));
        assert_eq!(
            r.clip,
            Rectangle::new(Point::from((440.0, 193.0)), Size::from((1040.0, 694.0)))
        );
        assert_eq!(r.radius, 12.0);
    }

    #[test]
    fn halfway_matches_the_design_frame() {
        // Design frame 6 (100 ms): translate (249.35, 72.53), inset 392.01 top 547.87 left.
        let p = 1.0 - 249.353 / 416.0;
        let r = reveal(
            p,
            rect(FROM.0, FROM.1, FROM.2, FROM.3),
            rect(TO.0, TO.1, TO.2, TO.3),
            0.0,
        );
        assert!((r.offset.y - 72.53).abs() < 0.05, "{r:?}");
        assert!(
            (r.clip.loc.y - (193.0 + 72.53 + 392.01)).abs() < 0.1,
            "{r:?}"
        );
        assert!(
            (r.clip.loc.x - (440.0 + 249.35 + 547.87)).abs() < 0.1,
            "{r:?}"
        );
        assert!((r.radius - 11.99).abs() < 0.05, "{r:?}");
    }

    #[test]
    fn a_widget_wider_than_the_window_starts_at_the_window_width() {
        let r = reveal(0.0, rect(0, 900, 800, 40), rect(100, 100, 400, 300), 0.0);
        assert_eq!(r.clip.size, Size::from((400.0, 40.0)));
    }
}
