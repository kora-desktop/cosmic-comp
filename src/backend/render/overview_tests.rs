// SPDX-License-Identifier: GPL-3.0-only

use super::*;

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect::new((x, y).into(), (w, h).into())
}

/// The clip in logical pixels at `scale`, to compare with the card.
fn logical(clip: Rectangle<i32, Physical>, scale: f64) -> (f64, f64, f64, f64) {
    let (x, y) = (f64::from(clip.loc.x) / scale, f64::from(clip.loc.y) / scale);
    let (w, h) = (
        f64::from(clip.size.w) / scale,
        f64::from(clip.size.h) / scale,
    );
    (x, y, x + w, y + h)
}

#[test]
fn a_card_s_pictures_stay_inside_its_border() {
    // A card part way through the strip's drop, at the fractional scales outputs use.
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        for border in [1.0, 3.0] {
            let card = rect(100.3, 30.55, 160.0, 100.0);
            let (clip, radius) = card_clip(card, border, 12.0, scale);
            let (x0, y0, x1, y1) = logical(clip, scale);
            assert!(x0 >= card.loc.x + border, "{scale} {border}: left {x0}");
            assert!(y0 >= card.loc.y + border, "{scale} {border}: top {y0}");
            assert!(
                x1 <= card.loc.x + card.size.w - border,
                "{scale} {border}: right {x1}"
            );
            assert!(
                y1 <= card.loc.y + card.size.h - border,
                "{scale} {border}: bottom {y1}"
            );
            // Never more than a pixel short of the border on any side.
            assert!(x1 - x0 > card.size.w - 2.0 * border - 2.0 / scale);
            assert!(y1 - y0 > card.size.h - 2.0 * border - 2.0 / scale);
            assert_eq!(radius, ((12.0 - border) * scale).round() as i32);
        }
    }
}

#[test]
fn a_card_s_clip_in_output_pixels() {
    let (clip, radius) = card_clip(rect(100.0, 30.5, 160.0, 100.0), 1.0, 12.0, 1.5);
    assert_eq!(clip, Rectangle::new((152, 48).into(), (236, 146).into()));
    assert_eq!(radius, 17);
}

#[test]
fn a_border_wider_than_the_radius_leaves_square_corners() {
    let (clip, radius) = card_clip(rect(0.0, 0.0, 160.0, 100.0), 4.0, 3.0, 2.0);
    assert_eq!(clip, Rectangle::new((8, 8).into(), (304, 184).into()));
    assert_eq!(radius, 0);
}

#[test]
fn a_dragged_window_lands_whole_inside_the_card() {
    let card = rect(196.0, 77.0, 160.0, 100.0);
    let border = 3.0;
    // Wider and taller than the card's 16:10, and a window bigger than the screen.
    for (w, h) in [
        (775.0, 525.0),
        (1920.0, 800.0),
        (600.0, 1000.0),
        (4000.0, 2500.0),
    ] {
        let (at, scale) = landing(Size::from((w, h)), card, border);
        let (right, bottom) = (at.x + w * scale, at.y + h * scale);
        let eps = 1e-9;
        assert!(at.x >= card.loc.x + border - eps, "{w}x{h}: left {}", at.x);
        assert!(at.y >= card.loc.y + border - eps, "{w}x{h}: top {}", at.y);
        assert!(
            right <= card.loc.x + card.size.w - border + eps,
            "{w}x{h}: right {right}"
        );
        assert!(
            bottom <= card.loc.y + card.size.h - border + eps,
            "{w}x{h}: bottom {bottom}"
        );
        // Centred on the card, wherever the pointer is.
        let centre = (at.x + right) / 2.0;
        assert!((centre - (card.loc.x + card.size.w / 2.0)).abs() < 1e-6);
        let middle = (at.y + bottom) / 2.0;
        assert!((middle - (card.loc.y + card.size.h / 2.0)).abs() < 1e-6);
    }
}

/// Closing is the opening run backwards: the strip, captions and dim fade, while
/// every window but a dragged one stays whole from its grid place to its own.
#[test]
fn windows_stay_whole_while_it_closes() {
    for step in 0..=20 {
        let t = 1.0 - f64::from(step) / 20.0;
        assert_eq!(grid_alpha(false), 1.0, "a window faded at t = {t}");
        assert!(caption_alpha(t) <= t as f32 + f32::EPSILON);
    }
    assert!(grid_alpha(true) < 1.0, "the dragged one shows where it was");
}
