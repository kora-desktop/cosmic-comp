// SPDX-License-Identifier: GPL-3.0-only

//! Where the overview puts things on one output: the desktop strip on top and
//! the current desktop's windows in a grid under it. The grid picks the column
//! count that keeps the smallest window largest, and never enlarges a window.

use icetron_p::icetron_themes::{TextRole, ThemeInterface};
use smithay::utils::{Logical, Point, Rectangle, Size};

pub type Rect = Rectangle<f64, Logical>;

/// One window's place: its cell (the drag and select target), the picture
/// inside it, and the caption band under the picture.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Placement {
    pub cell: Rect,
    pub frame: Rect,
    pub caption: Rect,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spacing {
    pub gap: f64,
    pub padding: f64,
    pub caption: f64,
    /// The smallest cell worth dropping into, kept before the gaps go.
    pub target: f64,
}

/// The theme's sizes the overview is laid out with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// A desktop's 16:10 preview.
    pub preview: Size<f64, Logical>,
    pub card_gap: f64,
    /// Around the strip's glass, and inside it around the cards.
    pub padding: f64,
    /// The strip's header band: its title and hint, then a hairline.
    pub header: f64,
    /// Under each preview: its name and window count.
    pub footer: f64,
    pub grid: Spacing,
    /// Kept free under the grid.
    pub bottom: f64,
}

impl Metrics {
    pub fn from_theme(theme: &dyn ThemeInterface) -> Self {
        let width = f64::from(theme.spacing_20()) * 2.0;
        let line = |role| f64::from(theme.text_styles().role(role).line_height);
        Self {
            preview: Size::from((width, width * 10.0 / 16.0)),
            card_gap: f64::from(theme.spacing_3()),
            padding: f64::from(theme.spacing_3()),
            header: line(TextRole::Label)
                + line(TextRole::Caption)
                + f64::from(theme.spacing_2()) * 2.0
                + f64::from(theme.border_width_hairline()),
            footer: f64::from(theme.spacing_1()) + f64::from(theme.spacing_10()),
            grid: Spacing {
                gap: f64::from(theme.spacing_4()),
                padding: f64::from(theme.spacing_4()),
                caption: line(TextRole::Caption)
                    + f64::from(theme.spacing_0_5()) * 2.0
                    + f64::from(theme.spacing_2()),
                target: f64::from(theme.spacing_10()),
            },
            bottom: f64::from(theme.spacing_6()),
        }
    }
}

/// Everything's place on one output, in output-local logical coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    /// The strip's glass.
    pub strip: Rect,
    /// One preview per desktop, in order.
    pub cards: Vec<Rect>,
    /// Where the current desktop's windows go.
    pub area: Rect,
    /// One place per window, in the order given.
    pub windows: Vec<Placement>,
}

/// Lays out `desktops` previews and the windows of `sizes` on an `output`-sized screen.
pub fn layout(
    output: Size<f64, Logical>,
    desktops: usize,
    sizes: &[Size<f64, Logical>],
    m: &Metrics,
) -> Layout {
    let n = desktops as f64;
    let content = n * m.preview.w + (n - 1.0).max(0.0) * m.card_gap;
    let width = (content + m.padding * 2.0)
        .min(output.w - m.padding * 2.0)
        .max(0.0);
    let height = m.header + m.padding * 2.0 + m.preview.h + m.footer;
    let strip = Rect::new(
        ((output.w - width) / 2.0, m.padding).into(),
        (width, height).into(),
    );
    // A strip too narrow for its cards starts at its left edge; the rest scroll.
    let first = strip.loc.x + m.padding + ((width - m.padding * 2.0 - content) / 2.0).max(0.0);
    let cards = (0..desktops)
        .map(|i| {
            Rect::new(
                (
                    first + i as f64 * (m.preview.w + m.card_gap),
                    strip.loc.y + m.header + m.padding,
                )
                    .into(),
                m.preview,
            )
        })
        .collect();
    let top = strip.loc.y + strip.size.h + m.padding;
    let area = Rect::new(
        (0.0, top).into(),
        (output.w, (output.h - top - m.bottom).max(0.0)).into(),
    );
    Layout {
        strip,
        cards,
        area,
        windows: grid(sizes, area, m.grid),
    }
}

/// Where a whole `output`-sized desktop sits shrunk inside `card`, and by how much.
pub fn fit(output: Size<f64, Logical>, card: Rect) -> (Point<f64, Logical>, f64) {
    let scale = (card.size.w / output.w.max(1.0)).min(card.size.h / output.h.max(1.0));
    (
        (
            card.loc.x + (card.size.w - output.w * scale) / 2.0,
            card.loc.y + (card.size.h - output.h * scale) / 2.0,
        )
            .into(),
        scale,
    )
}

#[derive(Debug, Clone, Copy)]
struct Grid {
    columns: usize,
    cell: Size<f64, Logical>,
    gap: (f64, f64),
    padding: f64,
    width: f64,
    caption: f64,
    score: f64,
}

fn grid_for(
    sizes: &[Size<f64, Logical>],
    bounds: Rect,
    spacing: Spacing,
    target: f64,
    padding: f64,
) -> Option<Grid> {
    let width = bounds.size.w - padding * 2.0;
    let height = bounds.size.h - padding * 2.0;
    let caption = spacing.caption.min(height / 2.0).max(0.0);
    let mut best: Option<Grid> = None;
    for columns in 1..=sizes.len() {
        let rows = sizes.len().div_ceil(columns);
        let (c, r) = (columns as f64, rows as f64);
        if width < c * target || height < r * target {
            continue;
        }
        let gap = |count: usize, n: f64, room: f64| {
            if count > 1 {
                spacing
                    .gap
                    .min(room / (n * 2.0))
                    .min((room - n * target) / (n - 1.0))
                    .max(0.0)
            } else {
                0.0
            }
        };
        let (gap_x, gap_y) = (gap(columns, c, width), gap(rows, r, height));
        let cell = Size::from((
            (width - gap_x * (c - 1.0)) / c,
            (height - gap_y * (r - 1.0)) / r,
        ));
        if cell.h <= caption {
            continue;
        }
        let score = sizes
            .iter()
            .map(|s| 1f64.min(cell.w / s.w).min((cell.h - caption) / s.h))
            .fold(f64::INFINITY, f64::min);
        let better = best.is_none_or(|b| {
            score > b.score
                || ((score - b.score).abs() < f64::EPSILON
                    && columns * rows < b.columns * sizes.len().div_ceil(b.columns))
        });
        if better {
            best = Some(Grid {
                columns,
                cell,
                gap: (gap_x, gap_y),
                padding,
                width,
                caption,
                score,
            });
        }
    }
    best
}

/// Lays out windows of `sizes` inside `bounds`, in order. Empty when nothing fits.
pub fn grid(sizes: &[Size<f64, Logical>], bounds: Rect, spacing: Spacing) -> Vec<Placement> {
    let usable =
        |s: &Size<f64, Logical>| s.w > 0.0 && s.h > 0.0 && s.w.is_finite() && s.h.is_finite();
    if sizes.is_empty() || !sizes.iter().all(usable) || bounds.size.w <= 0.0 || bounds.size.h <= 0.0
    {
        return Vec::new();
    }
    let base = spacing
        .padding
        .min(bounds.size.w / 4.0)
        .min(bounds.size.h / 4.0)
        .max(0.0);
    // Give up the padding before the drop target, and the target last.
    let found = [spacing.target, 0.0]
        .into_iter()
        .flat_map(|target| [base, 0.0].map(|padding| (target, padding)))
        .find_map(|(target, padding)| grid_for(sizes, bounds, spacing, target, padding));
    let Some(g) = found else {
        return Vec::new();
    };
    sizes
        .iter()
        .enumerate()
        .map(|(index, size)| {
            let (row, column) = (index / g.columns, index % g.columns);
            let in_row = g.columns.min(sizes.len() - row * g.columns) as f64;
            let row_width = in_row * g.cell.w + (in_row - 1.0) * g.gap.0;
            let cell = Rect::new(
                (
                    bounds.loc.x
                        + g.padding
                        + (g.width - row_width) / 2.0
                        + column as f64 * (g.cell.w + g.gap.0),
                    bounds.loc.y + g.padding + row as f64 * (g.cell.h + g.gap.1),
                )
                    .into(),
                g.cell,
            );
            let picture = cell.size.h - g.caption;
            let scale = 1f64.min(cell.size.w / size.w).min(picture / size.h);
            let frame = Rect::new(
                (
                    cell.loc.x + (cell.size.w - size.w * scale) / 2.0,
                    cell.loc.y + (picture - size.h * scale) / 2.0,
                )
                    .into(),
                (size.w * scale, size.h * scale).into(),
            );
            let caption = Rect::new(
                (cell.loc.x, frame.loc.y + frame.size.h).into(),
                (cell.size.w, g.caption).into(),
            );
            Placement {
                cell,
                frame,
                caption,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> Metrics {
        Metrics {
            preview: Size::from((160.0, 100.0)),
            card_gap: 12.0,
            padding: 12.0,
            header: 40.0,
            footer: 44.0,
            grid: Spacing {
                gap: 16.0,
                padding: 16.0,
                caption: 28.0,
                target: 40.0,
            },
            bottom: 24.0,
        }
    }

    fn size(w: f64, h: f64) -> Size<f64, Logical> {
        Size::from((w, h))
    }

    fn inside(inner: Rect, outer: Rect) -> bool {
        let e = 1e-6;
        inner.loc.x >= outer.loc.x - e
            && inner.loc.y >= outer.loc.y - e
            && inner.loc.x + inner.size.w <= outer.loc.x + outer.size.w + e
            && inner.loc.y + inner.size.h <= outer.loc.y + outer.size.h + e
    }

    #[test]
    fn a_small_window_keeps_its_size_and_is_centred() {
        let area = Rect::new((0.0, 0.0).into(), (1920.0, 900.0).into());
        let placed = grid(&[size(800.0, 600.0)], area, metrics().grid);
        assert_eq!(placed.len(), 1);
        let frame = placed[0].frame;
        assert_eq!(frame.size, size(800.0, 600.0));
        assert!((frame.loc.x + frame.size.w / 2.0 - 960.0).abs() < 1e-6);
    }

    #[test]
    fn many_windows_stay_inside_and_apart() {
        let area = Rect::new((0.0, 200.0).into(), (1920.0, 860.0).into());
        let sizes = vec![size(1920.0, 1080.0); 9];
        let placed = grid(&sizes, area, metrics().grid);
        assert_eq!(placed.len(), 9);
        for (i, a) in placed.iter().enumerate() {
            assert!(inside(a.cell, area));
            assert!(inside(a.frame, a.cell));
            for b in &placed[i + 1..] {
                assert!(!a.cell.overlaps(b.cell), "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn nothing_to_lay_out_gives_nothing() {
        let area = Rect::new((0.0, 0.0).into(), (100.0, 100.0).into());
        assert!(grid(&[], area, metrics().grid).is_empty());
        assert!(grid(&[size(0.0, 10.0)], area, metrics().grid).is_empty());
    }

    #[test]
    fn the_strip_is_centred_over_the_grid() {
        let m = metrics();
        let out = layout(size(1920.0, 1080.0), 3, &[size(1280.0, 800.0)], &m);
        assert_eq!(out.cards.len(), 3);
        let centre = out.strip.loc.x + out.strip.size.w / 2.0;
        assert!((centre - 960.0).abs() < 1e-6);
        for card in &out.cards {
            assert!(inside(*card, out.strip));
        }
        assert!(out.area.loc.y >= out.strip.loc.y + out.strip.size.h);
        assert!(inside(out.windows[0].frame, out.area));
    }

    #[test]
    fn a_crowded_strip_keeps_to_the_screen() {
        let out = layout(size(800.0, 600.0), 12, &[], &metrics());
        assert!(out.strip.loc.x >= 0.0);
        assert!(out.strip.loc.x + out.strip.size.w <= 800.0);
        assert_eq!(out.cards[0].loc.x, out.strip.loc.x + 12.0);
    }

    #[test]
    fn a_desktop_fits_its_card_whole() {
        let card = Rect::new((10.0, 10.0).into(), (160.0, 100.0).into());
        let (at, scale) = fit(size(1920.0, 1080.0), card);
        assert!((scale - 160.0 / 1920.0).abs() < 1e-9);
        assert!(inside(
            Rect::new(at, (1920.0 * scale, 1080.0 * scale).into()),
            card
        ));
    }
}
