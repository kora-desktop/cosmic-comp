// SPDX-License-Identifier: GPL-3.0-only

use cosmic_settings_config::{shortcuts::action::Orientation, window_rules::ApplicationException};
use regex::{Regex, RegexSet};
use smithay::{
    desktop::{WindowSurface, space::SpaceElement},
    utils::{Logical, Rectangle, Size},
    wayland::{compositor::with_states, shell::xdg::XdgToplevelSurfaceData},
    xwayland::xwm::WmWindowType,
};
use tracing::warn;

use super::{CosmicSurface, ManagedLayer};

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

/// Where a browser's picture-in-picture player goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureInPicture {
    /// Always the sticky layer: drawn above every workspace's windows, on every workspace.
    pub layer: ManagedLayer,
    /// Where on the output, in its usable area.
    pub geometry: Rectangle<i32, Logical>,
}

/// How the window is placed if it is a browser's picture-in-picture player, given the size it
/// asked for and `area`, the usable part of its output.
pub fn picture_in_picture(
    window: &CosmicSurface,
    area: Rectangle<i32, Logical>,
) -> Option<PictureInPicture> {
    picture_in_picture_named(
        &window.app_id(),
        &window.title(),
        window.geometry().size,
        area,
    )
}

/// [`picture_in_picture`] for a window with this app id and title: one of [`PIP_BROWSERS`]
/// with the title they give the player, "Picture-in-Picture" (Firefox) or "Picture in
/// picture" (Chromium).
pub fn picture_in_picture_named(
    app_id: &str,
    title: &str,
    asked: Size<i32, Logical>,
    area: Rectangle<i32, Logical>,
) -> Option<PictureInPicture> {
    let app_id = app_id.to_lowercase();
    let browser = PIP_BROWSERS.iter().any(|b| app_id.starts_with(b));
    let player = title.trim().to_lowercase().replace('-', " ") == "picture in picture";
    (browser && player).then(|| PictureInPicture {
        layer: ManagedLayer::Sticky,
        geometry: picture_in_picture_geometry(asked, area),
    })
}

/// The bottom right corner of `area`, a margin in, no bigger than a third of its width and
/// height (keeping the player's shape), and a 16:9 player when it asks for no size.
fn picture_in_picture_geometry(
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

    fn area() -> Rectangle<i32, Logical> {
        // A 1920x1080 output under a 40 px panel.
        Rectangle::new((0, 40).into(), (1920, 1040).into())
    }

    fn player(app_id: &str, title: &str, asked: (i32, i32)) -> Option<PictureInPicture> {
        picture_in_picture_named(app_id, title, asked.into(), area())
    }

    /// Above every window and on every workspace: the sticky layer.
    fn assert_floats_above_everywhere(found: Option<PictureInPicture>) {
        let found = found.expect("a picture-in-picture player");
        assert_eq!(found.layer, ManagedLayer::Sticky);
    }

    /// In the bottom right corner, 16 px in, within a third of the area.
    fn assert_small_in_the_corner(found: Option<PictureInPicture>) {
        let at = found.expect("a picture-in-picture player").geometry;
        let area = area();
        assert!(
            at.size.w <= area.size.w / 3 && at.size.h <= area.size.h / 3,
            "{at:?}"
        );
        assert_eq!(
            at.loc.x + at.size.w,
            area.loc.x + area.size.w - 16,
            "{at:?}"
        );
        assert_eq!(
            at.loc.y + at.size.h,
            area.loc.y + area.size.h - 16,
            "{at:?}"
        );
    }

    #[test]
    fn chrome_players_float_above_every_window_on_every_workspace() {
        assert_floats_above_everywhere(player("google-chrome", "Picture in picture", (1280, 720)));
        assert_floats_above_everywhere(player(
            "com.google.Chrome",
            "Picture in picture",
            (1280, 720),
        ));
    }

    #[test]
    fn chrome_players_sit_small_in_the_corner() {
        assert_small_in_the_corner(player("google-chrome", "Picture in picture", (1280, 720)));
    }

    #[test]
    fn chromium_players_float_above_every_window_on_every_workspace() {
        assert_floats_above_everywhere(player(
            "chromium-browser",
            "Picture in picture",
            (1280, 720),
        ));
        assert_floats_above_everywhere(player(
            "org.chromium.Chromium",
            "Picture in picture",
            (1280, 720),
        ));
    }

    #[test]
    fn chromium_players_sit_small_in_the_corner() {
        assert_small_in_the_corner(player("chromium", "Picture in picture", (1280, 720)));
    }

    #[test]
    fn firefox_players_float_above_every_window_on_every_workspace() {
        assert_floats_above_everywhere(player("firefox", "Picture-in-Picture", (1280, 720)));
        assert_floats_above_everywhere(player(
            "org.mozilla.firefox",
            "Picture-in-Picture",
            (1280, 720),
        ));
    }

    #[test]
    fn firefox_players_sit_small_in_the_corner() {
        assert_small_in_the_corner(player("firefox", "Picture-in-Picture", (1280, 720)));
    }

    #[test]
    fn other_windows_with_that_title_or_browser_windows_are_not_players() {
        // An ordinary app cannot pin itself above everything by naming its window so.
        assert_eq!(
            player("org.example.Notes", "Picture-in-Picture", (400, 225)),
            None
        );
        assert_eq!(
            player("google-chrome", "Meet - Google Chrome", (1280, 720)),
            None
        );
        assert_eq!(
            player("firefox", "Picture-in-Picture tips", (1280, 720)),
            None
        );
    }

    #[test]
    fn a_large_player_shrinks_to_a_third_keeping_its_shape() {
        let at = player("firefox", "Picture-in-Picture", (1280, 720))
            .unwrap()
            .geometry;
        assert_eq!(
            at.size,
            (615, 346).into(),
            "a third of the height, 16:9 kept"
        );
        assert_eq!(at.loc, (1920 - 615 - 16, 40 + 1040 - 346 - 16).into());
    }

    #[test]
    fn a_small_player_keeps_its_size_and_one_asking_none_gets_16_by_9() {
        let small = player("google-chrome", "Picture in picture", (320, 180)).unwrap();
        assert_eq!(small.geometry.size, (320, 180).into());
        let unknown = player("google-chrome", "Picture in picture", (0, 0)).unwrap();
        assert_eq!(unknown.geometry.size, (400, 225).into());
    }
}
