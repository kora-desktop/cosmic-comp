// SPDX-License-Identifier: GPL-3.0-only

use cosmic_settings_config::{shortcuts::action::Orientation, window_rules::ApplicationException};
use regex::{Regex, RegexSet};
use smithay::{
    desktop::WindowSurface,
    utils::{Logical, Rectangle, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
    xwayland::xwm::WmWindowType,
};
use tracing::warn;

use super::CosmicSurface;

pub mod floating;
pub mod tiling;

pub fn is_dialog(window: &CosmicSurface) -> bool {
    // Check "window type"
    match window.0.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            if with_states(toplevel.wl_surface(), |states| {
                let attrs = states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap();
                attrs.parent.is_some()
            }) {
                return true;
            }
        }
        WindowSurface::X11(surface) => {
            let is_or = surface.is_override_redirect();
            let is_modal = surface.is_modal();
            let transient_for = surface.is_transient_for();
            let win_type = surface.window_type();
            let type_is_dialog = !matches!(
                win_type,
                None | Some(WmWindowType::Normal) | Some(WmWindowType::Utility)
            );
            if is_or || is_modal || transient_for.is_some() || type_is_dialog {
                return true;
            }
        }
    };

    // Check if sizing suggest dialog
    let max_size = window.max_size_without_ssd();
    let min_size = window.min_size_without_ssd();

    if min_size.is_some() && min_size == max_size {
        return true;
    }

    false
}

/// Browsers whose picture-in-picture player is an ordinary toplevel, known by its title, by
/// the start of their app id: Chromium's family and Firefox's, native and as Flatpaks.
const PIP_BROWSERS: &[&str] = &[
    "google-chrome",
    "chrome",
    "chromium",
    "org.chromium.chromium",
    "com.google.chrome",
    "brave-browser",
    "com.brave.browser",
    "microsoft-edge",
    "vivaldi",
    "firefox",
    "org.mozilla.firefox",
    "librewolf",
];

/// Whether the window is a browser's picture-in-picture player: one of [`PIP_BROWSERS`] with
/// the title they give it, "Picture-in-Picture" (Firefox) or "Picture in picture" (Chromium).
pub fn is_picture_in_picture(window: &CosmicSurface) -> bool {
    is_picture_in_picture_named(&window.app_id(), &window.title())
}

pub fn is_picture_in_picture_named(app_id: &str, title: &str) -> bool {
    let app_id = app_id.to_lowercase();
    let browser = PIP_BROWSERS.iter().any(|b| app_id.starts_with(b));
    browser && title.trim().to_lowercase().replace('-', " ") == "picture in picture"
}

/// Where a picture-in-picture player goes in `area`, the output's usable part: the bottom
/// right corner, a margin in, no bigger than a third of the area's width and height (keeping
/// its shape), and a 16:9 player when it asks for no size.
pub fn picture_in_picture_geometry(
    asked: Size<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    const MARGIN: i32 = 16;
    let asked = if asked.w > 0 && asked.h > 0 {
        asked
    } else {
        Size::from((400, 225))
    };
    let (most_w, most_h) = ((area.size.w / 3).max(160), (area.size.h / 3).max(90));
    let scale = (f64::from(most_w) / f64::from(asked.w))
        .min(f64::from(most_h) / f64::from(asked.h))
        .min(1.0);
    let size = Size::from((
        ((f64::from(asked.w) * scale).round() as i32).max(1),
        ((f64::from(asked.h) * scale).round() as i32).max(1),
    ));
    let x = area.loc.x + (area.size.w - size.w - MARGIN).max(0);
    let y = area.loc.y + (area.size.h - size.h - MARGIN).max(0);
    Rectangle::new((x, y).into(), size)
}

#[derive(Debug, Clone, Default)]
pub struct TilingExceptions {
    app_ids: RegexSet,
    titles: RegexSet,
}

impl TilingExceptions {
    pub fn new<'a, I>(exceptions_config: I) -> Self
    where
        I: Iterator<Item = &'a ApplicationException>,
    {
        let mut app_ids = Vec::new();
        let mut titles = Vec::new();

        for exception in exceptions_config {
            if let Err(e) = Regex::new(&exception.appid) {
                warn!("Invalid regex for appid: {}, {}", exception.appid, e);
                continue;
            }
            if let Err(e) = Regex::new(&exception.title) {
                warn!("Invalid regex for title: {}, {}", exception.appid, e);
                continue;
            }

            app_ids.push(exception.appid.clone());
            titles.push(exception.title.clone());
        }

        Self {
            app_ids: RegexSet::new(app_ids).unwrap(),
            titles: RegexSet::new(titles).unwrap(),
        }
    }
}

pub fn has_floating_exception(exceptions: &TilingExceptions, window: &CosmicSurface) -> bool {
    // else take a look at our exceptions
    let appid_matches = exceptions.app_ids.matches(&window.app_id());
    let title_matches = exceptions.titles.matches(&window.title());
    for idx in appid_matches.into_iter() {
        if title_matches.matched(idx) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod picture_in_picture_tests {
    use super::*;

    #[test]
    fn chromium_and_firefox_players_are_picture_in_picture() {
        assert!(is_picture_in_picture_named(
            "google-chrome",
            "Picture in picture"
        ));
        assert!(is_picture_in_picture_named(
            "chromium-browser",
            "Picture in picture"
        ));
        assert!(is_picture_in_picture_named("firefox", "Picture-in-Picture"));
        assert!(is_picture_in_picture_named(
            "org.mozilla.firefox",
            "Picture-in-Picture"
        ));
    }

    #[test]
    fn other_windows_with_that_title_or_browser_windows_are_not() {
        // An ordinary app cannot pin itself above everything by naming its window so.
        assert!(!is_picture_in_picture_named(
            "org.example.Notes",
            "Picture-in-Picture"
        ));
        assert!(!is_picture_in_picture_named(
            "google-chrome",
            "Meet - Google Chrome"
        ));
        assert!(!is_picture_in_picture_named(
            "firefox",
            "Picture-in-Picture tips"
        ));
    }

    #[test]
    fn a_player_sits_in_the_bottom_right_corner_and_keeps_small() {
        let area = Rectangle::new((0, 40).into(), (1920, 1040).into());
        let big = picture_in_picture_geometry((1280, 720).into(), area);
        assert_eq!(
            big.size,
            (615, 346).into(),
            "a third of the height, 16:9 kept"
        );
        assert_eq!(big.loc, (1920 - 615 - 16, 40 + 1040 - 346 - 16).into());
        let small = picture_in_picture_geometry((320, 180).into(), area);
        assert_eq!(
            small.size,
            (320, 180).into(),
            "a small player keeps its size"
        );
        let unknown = picture_in_picture_geometry((0, 0).into(), area);
        assert_eq!(unknown.size, (400, 225).into());
    }
}
