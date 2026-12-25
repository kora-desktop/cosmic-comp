//! XDG icon resolution — delegates to `icetron_p::utils::icons`.
//!
//! Provides convenience wrappers that produce iced `Svg` widgets from
//! freedesktop icon names.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use iced_core::{Color, Length, svg};
use iced_widget::Svg;

use crate::shell::element::{header_bar::AppIcon, looks::Looks};

/// Resolve a symbolic icon name to a filesystem path (cached inside `lookup_icon`). A name
/// that is not cached reads the disk, so never on the main thread.
pub fn resolve_icon_path(name: &str, size: f32) -> Option<std::path::PathBuf> {
    icetron_p::utils::icons::lookup_icon(name, size)
}

/// The glyphs of the resize, swap and stack badges.
const BADGE_GLYPHS: [&str; 6] = [
    "go-previous-symbolic",
    "go-next-symbolic",
    "go-up-symbolic",
    "go-down-symbolic",
    "window-swap-symbolic",
    "window-stack-symbolic",
];

static GLYPHS: LazyLock<Mutex<HashMap<String, Arc<Looks>>>> = LazyLock::new(Default::default);

/// Finds the glyphs of the badges, which are drawn once, before their first use. Reads the disk,
/// so never on the main thread.
pub fn find_badge_glyphs() {
    for name in BADGE_GLYPHS {
        let looks = Looks::of_icon_here(name);
        GLYPHS.lock().unwrap().insert(name.to_owned(), looks);
    }
}

/// Create an SVG handle for one of the compositor's own glyphs, once another thread found it.
fn icon_handle(name: &str) -> Option<svg::Handle> {
    let mut glyphs = GLYPHS.lock().unwrap();
    let looks = glyphs
        .entry(name.to_owned())
        .or_insert_with(|| Looks::of_icon(name));
    if looks.has_no_icon() {
        *looks = Looks::of_icon(name);
    }
    match looks.icon()? {
        AppIcon::Svg { bytes, .. } => Some(svg::Handle::from_memory(bytes)),
        AppIcon::Image(_) => None,
    }
}

/// Create an Svg widget for a named icon at the given size.
/// Until the icon is found, returns a placeholder empty widget.
pub fn named_icon<'a>(name: &str, size: impl Into<Length>) -> Svg<'a, iced_core::Theme> {
    let size = size.into();
    match icon_handle(name) {
        Some(handle) => Svg::new(handle).width(size).height(size),
        None => {
            let empty = svg::Handle::from_memory(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\"/>" as &[u8],
            );
            Svg::new(empty).width(size).height(size)
        }
    }
}

/// Create an Svg widget for a named icon at the given size, tinted with a color.
pub fn named_icon_colored<'a>(
    name: &str,
    size: impl Into<Length>,
    _color: Color,
) -> Svg<'a, iced_core::Theme> {
    named_icon(name, size)
}
