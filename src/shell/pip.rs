// SPDX-License-Identifier: GPL-3.0-only

//! Picture-in-picture surfaces (`xdg-pip-v1`): small, in a corner of an output, above every
//! window on every desktop. A drag moves one; on release it settles in the nearest corner.

use smithay::{
    desktop::{WindowSurfaceType, layer_map_for_output, utils::under_from_surface_tree},
    output::Output,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Point, Rectangle, Size},
};

use crate::{
    utils::prelude::*,
    wayland::protocols::xdg_pip::{PipCommit, PipSurface},
};

use super::Shell;

/// The gap between a surface and the edges of its corner.
pub const MARGIN: i32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// The biggest surface the app may draw: a third of the area each way.
pub fn bounds(area: Size<i32, Logical>) -> Size<i32, Logical> {
    Size::from(((area.w / 3).max(160), (area.h / 3).max(90)))
}

/// Where a surface of `size` sits in `area` at `corner`, a margin in from both edges.
pub fn corner_rect(
    size: Size<i32, Logical>,
    area: Rectangle<i32, Global>,
    corner: Corner,
) -> Rectangle<i32, Global> {
    let left = area.loc.x + MARGIN.min((area.size.w - size.w).max(0));
    let right = area.loc.x + (area.size.w - size.w - MARGIN).max(0);
    let top = area.loc.y + MARGIN.min((area.size.h - size.h).max(0));
    let bottom = area.loc.y + (area.size.h - size.h - MARGIN).max(0);
    let (x, y) = match corner {
        Corner::TopLeft => (left, top),
        Corner::TopRight => (right, top),
        Corner::BottomLeft => (left, bottom),
        Corner::BottomRight => (right, bottom),
    };
    Rectangle::new((x, y).into(), (size.w, size.h).into())
}

/// The corner of `area` whose quarter holds `point`.
pub fn nearest_corner(point: Point<i32, Global>, area: Rectangle<i32, Global>) -> Corner {
    let left = point.x < area.loc.x + area.size.w / 2;
    let top = point.y < area.loc.y + area.size.h / 2;
    match (left, top) {
        (true, true) => Corner::TopLeft,
        (false, true) => Corner::TopRight,
        (true, false) => Corner::BottomLeft,
        (false, false) => Corner::BottomRight,
    }
}

#[derive(Debug)]
pub struct PipWindow {
    pub surface: PipSurface,
    pub output: Output,
    pub corner: Corner,
    /// Where the surface's top left is while a drag holds it.
    pub dragged: Option<Point<i32, Global>>,
    /// Whether it has a buffer to show.
    pub mapped: bool,
}

/// Every picture-in-picture surface, the last one on top.
#[derive(Debug, Default)]
pub struct PictureInPicture {
    pub windows: Vec<PipWindow>,
}

impl PictureInPicture {
    pub fn surfaces(&self) -> impl Iterator<Item = &WlSurface> {
        self.windows
            .iter()
            .map(|window| window.surface.wl_surface())
    }

    pub fn window(&self, surface: &WlSurface) -> Option<&PipWindow> {
        (self.windows.iter()).find(|window| window.surface.wl_surface() == surface)
    }

    pub fn window_mut(&mut self, surface: &WlSurface) -> Option<&mut PipWindow> {
        (self.windows.iter_mut()).find(|window| window.surface.wl_surface() == surface)
    }
}

impl Shell {
    /// The part of `output` a picture-in-picture surface keeps to: clear of panels and docks.
    pub fn pip_area(&self, output: &Output) -> Rectangle<i32, Global> {
        let mut zone = layer_map_for_output(output)
            .non_exclusive_zone()
            .as_global();
        zone.loc += output.geometry().loc;
        zone
    }

    /// Where `window`'s window geometry is on screen.
    pub fn pip_rect(&self, window: &PipWindow) -> Rectangle<i32, Global> {
        let size = window.surface.geometry().size;
        match window.dragged {
            Some(at) => Rectangle::new(at, (size.w, size.h).into()),
            None => corner_rect(size, self.pip_area(&window.output), window.corner),
        }
    }

    /// The surfaces shown on `output`, topmost first, each with where its surface tree starts.
    pub fn pip_shown(&self, output: &Output) -> Vec<(&WlSurface, Point<i32, Global>)> {
        let screen = output.geometry();
        (self.pip.windows.iter().rev())
            .filter(|window| window.mapped)
            .filter_map(|window| {
                let rect = self.pip_rect(window);
                rect.intersection(screen)?;
                let offset = window.surface.geometry().loc;
                let origin = rect.loc - Point::<i32, Global>::from((offset.x, offset.y));
                Some((window.surface.wl_surface(), origin))
            })
            .collect()
    }

    /// The picture-in-picture surface under `point` on `output`, the surface of its tree hit
    /// and where that one starts.
    pub fn pip_under(
        &self,
        output: &Output,
        point: Point<f64, Global>,
    ) -> Option<(WlSurface, WlSurface, Point<i32, Global>)> {
        self.pip_shown(output)
            .into_iter()
            .find_map(|(root, origin)| {
                let (hit, at) = under_from_surface_tree(
                    root,
                    point.as_logical(),
                    origin.as_logical(),
                    WindowSurfaceType::ALL,
                )?;
                Some((root.clone(), hit, at.as_global()))
            })
    }

    /// An app made a picture-in-picture surface: it goes to the output in use.
    pub fn new_pip(&mut self, surface: PipSurface) {
        let output = self.seats.last_active().active_output();
        self.pip.windows.push(PipWindow {
            surface,
            output,
            corner: Corner::BottomRight,
            dragged: None,
            mapped: false,
        });
    }

    /// Answers a commit of `surface`: the first gets the configure, later ones show or hide it.
    /// The output to draw again, if any.
    pub fn pip_commit(&mut self, surface: &PipSurface) -> Option<Output> {
        let output = self.pip.window(surface.wl_surface())?.output.clone();
        match surface.commit() {
            PipCommit::Configure => {
                let area = self.pip_area(&output);
                surface.configure(bounds((area.size.w, area.size.h).into()), (0, 0).into());
                None
            }
            PipCommit::Content { has_buffer } => {
                self.pip.window_mut(surface.wl_surface())?.mapped = has_buffer;
                Some(output)
            }
            PipCommit::Ignored => None,
        }
    }

    pub fn pip_destroyed(&mut self, surface: &WlSurface) -> Option<Output> {
        let at = (self.pip.windows.iter()).position(|w| w.surface.wl_surface() == surface)?;
        Some(self.pip.windows.remove(at).output)
    }

    /// Closes the surface under `point`: the close shortcut works on what the pointer is over.
    pub fn close_pip_under(&mut self, output: &Output, point: Point<f64, Global>) -> bool {
        let Some((root, ..)) = self.pip_under(output, point) else {
            return false;
        };
        let Some(window) = self.pip.window_mut(&root) else {
            return false;
        };
        window.mapped = false;
        window.surface.close();
        true
    }

    /// Settles a dragged surface in the corner nearest its centre, on the output under it.
    pub fn pip_drop(&mut self, surface: &WlSurface) {
        let Some(window) = self.pip.window(surface) else {
            return;
        };
        let rect = self.pip_rect(window);
        let centre = rect.loc + Point::from((rect.size.w / 2, rect.size.h / 2));
        let output = (self.outputs())
            .find(|output| output.geometry().contains(centre))
            .cloned()
            .unwrap_or_else(|| window.output.clone());
        let area = self.pip_area(&output);
        let moved = output != window.output;
        let Some(window) = self.pip.window_mut(surface) else {
            return;
        };
        window.corner = nearest_corner(centre, area);
        window.dragged = None;
        if moved {
            window.output = output;
            window
                .surface
                .configure(bounds((area.size.w, area.size.h).into()), (0, 0).into());
        }
    }

    /// Drops destroyed and closed surfaces, and moves the ones on an output that is gone.
    pub fn refresh_pip(&mut self) {
        self.pip
            .windows
            .retain(|window| window.surface.alive() && !window.surface.is_closed());
        let Some(first) = self.outputs().next().cloned() else {
            return;
        };
        let outputs = self.outputs().cloned().collect::<Vec<_>>();
        for window in &mut self.pip.windows {
            if !outputs.contains(&window.output) {
                window.output = first.clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rectangle<i32, Global> {
        Rectangle::new((0, 40).into(), (1920, 1040).into())
    }

    #[test]
    fn each_corner_keeps_a_margin_from_both_edges() {
        let size = Size::from((400, 225));
        let at = |corner| corner_rect(size, area(), corner).loc;
        assert_eq!(at(Corner::TopLeft), (16, 56).into());
        assert_eq!(at(Corner::TopRight), (1920 - 400 - 16, 56).into());
        assert_eq!(at(Corner::BottomLeft), (16, 40 + 1040 - 225 - 16).into());
        assert_eq!(
            at(Corner::BottomRight),
            (1920 - 400 - 16, 40 + 1040 - 225 - 16).into()
        );
    }

    #[test]
    fn a_surface_bigger_than_the_area_stays_on_it() {
        let small = Rectangle::new((100, 0).into(), (300, 200).into());
        let rect = corner_rect((400, 250).into(), small, Corner::BottomRight);
        assert_eq!(rect.loc, (100, 0).into(), "pinned to the area's top left");
    }

    #[test]
    fn a_drop_settles_in_the_quarter_it_lands_in() {
        assert_eq!(nearest_corner((10, 60).into(), area()), Corner::TopLeft);
        assert_eq!(nearest_corner((1900, 60).into(), area()), Corner::TopRight);
        assert_eq!(
            nearest_corner((10, 1000).into(), area()),
            Corner::BottomLeft
        );
        assert_eq!(
            nearest_corner((961, 561).into(), area()),
            Corner::BottomRight,
            "past the middle both ways"
        );
    }

    #[test]
    fn bounds_are_a_third_of_the_area_with_a_floor() {
        assert_eq!(bounds((1920, 1040).into()), (640, 346).into());
        assert_eq!(bounds((300, 200).into()), (160, 90).into());
    }
}
