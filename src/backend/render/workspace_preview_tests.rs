// SPDX-License-Identifier: GPL-3.0-only

use super::*;

fn frame(zoom: Option<((i32, i32), f64)>) -> SurfaceFrame {
    SurfaceFrame {
        origin: Point::from((100, 200)),
        output_scale: 2.0,
        zoom: zoom.map(|(c, s)| (Point::from(c), s)),
    }
}

fn logical(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

#[test]
fn a_placement_lands_where_the_surface_is_drawn() {
    let rect = frame(None).rect(logical(10, 20, 168, 105));
    assert_eq!(rect, Rectangle::new((120, 240).into(), (336, 210).into()));
    assert_eq!(frame(None).length(12), 24);
}

#[test]
fn a_placement_follows_the_surface_s_open_animation() {
    // Scaled to half about the surface's top-left: everything halves towards it.
    let rect = frame(Some(((100, 200), 0.5))).rect(logical(10, 20, 168, 105));
    assert_eq!(rect, Rectangle::new((110, 220).into(), (168, 105).into()));
    assert_eq!(frame(Some(((100, 200), 0.5))).length(12), 12);
}

#[test]
fn rounded_corners_are_left_out_of_what_covers() {
    let clip = Rectangle::new((10, 10).into(), (100, 60).into());
    let corners = corner_squares(clip, 8, Point::from((10, 10)));
    assert_eq!(corners.len(), 4);
    assert_eq!(corners[0], Rectangle::new((0, 0).into(), (8, 8).into()));
    assert_eq!(corners[2], Rectangle::new((92, 52).into(), (8, 8).into()));
    assert!(corner_squares(clip, 0, Point::default()).is_empty());
    // A radius past half the side is held to it.
    assert_eq!(corner_squares(clip, 90, Point::default())[0].size.w, 30);
}
