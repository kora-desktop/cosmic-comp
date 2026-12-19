use super::placed_visibility;
use crate::workspace_tag::visible_in;

const SHOWN: u32 = 0x5;
const COVERED: u32 = 0x3;
const HIDDEN: u32 = 0x0;

fn bits(minimized: bool, desktop_shown: bool, fullscreen_over: bool) -> u32 {
    placed_visibility(minimized, desktop_shown, fullscreen_over)
        .flags()
        .bits()
}

/// Without a desktop of its own, a fullscreen window is drawn over the others on
/// theirs: they stay on the active desktop but cannot be seen.
#[test]
fn a_fullscreen_window_over_a_window_covers_it() {
    assert_eq!(bits(false, true, false), SHOWN);
    assert_eq!(bits(false, true, true), COVERED);
}

/// With workspaces on, a fullscreen window gets a desktop of its own, so the
/// window under it is on a desktop off screen: neither active nor covered.
#[test]
fn a_window_under_a_fullscreen_desktop_is_hidden() {
    assert_eq!(bits(false, false, false), HIDDEN);
    assert_eq!(bits(false, false, true), HIDDEN);
    // The fullscreen window itself, on its own desktop.
    assert_eq!(bits(false, true, false), SHOWN);
}

#[test]
fn a_minimized_window_is_not_visible() {
    assert_eq!(bits(true, true, false), 0x1);
}

/// With `COSMIC_WORKSPACES` unset no workspace is active, so every client's window
/// is listed and one on a shown desktop reports visible.
#[test]
fn with_workspaces_off_every_window_is_listed() {
    assert!(visible_in(None, None));
    assert!(visible_in(Some("work"), None));
    assert_eq!(bits(false, true, false), SHOWN);
}
