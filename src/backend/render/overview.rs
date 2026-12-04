// SPDX-License-Identifier: GPL-3.0-only

//! Draws the desktop overview (`shell::overview`) in the compositor's own pass:
//! each window from its current buffer, shrunk on the GPU, so nothing is
//! copied and no client redraws for it.

use std::time::Instant;

use iced_core::Color;
use smithay::{
    backend::renderer::{
        ImportAll, Renderer,
        element::{
            RenderElement,
            utils::{CropRenderElement, RescaleRenderElement},
        },
    },
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
};

use super::{
    AsGlowRenderer, BackdropShader, CosmicElement,
    workspace_preview::{self, Owner},
};
use crate::{
    comp_theme::CompTheme,
    shell::{
        CosmicMappedRenderElement, Workspace, desktop_label,
        element::window::CosmicWindowRenderElement,
        overview::{
            self,
            chrome::{self, DesktopInfo},
            layout::{self, Metrics, Rect},
            shown::{self, Shown},
        },
    },
    utils::{iced::IcedElement, prelude::*},
};

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn rgb(c: Color) -> [f32; 3] {
    [c.r, c.g, c.b]
}

fn local(rect: Rect) -> Rectangle<i32, Local> {
    Rectangle::new(
        (rect.loc.x.round() as i32, rect.loc.y.round() as i32).into(),
        (rect.size.w.round() as i32, rect.size.h.round() as i32).into(),
    )
}

/// `rect` shrunk by `by` on every side.
fn inset(rect: Rect, by: f64) -> Rect {
    Rect::new(
        (rect.loc.x + by, rect.loc.y + by).into(),
        (
            (rect.size.w - 2.0 * by).max(0.0),
            (rect.size.h - 2.0 * by).max(0.0),
        )
            .into(),
    )
}

/// Where a card's pictures may draw: inside its `border`, rounded as the border's
/// inner edge, in whole output pixels that never reach into the border.
fn card_clip(
    card: Rect,
    border: f64,
    radius: f64,
    output_scale: f64,
) -> (Rectangle<i32, Physical>, i32) {
    let inner = inset(card, border);
    let edge = |v: f64, round: fn(f64) -> f64| round(v * output_scale) as i32;
    let (x0, y0) = (edge(inner.loc.x, f64::ceil), edge(inner.loc.y, f64::ceil));
    let x1 = edge(inner.loc.x + inner.size.w, f64::floor).max(x0);
    let y1 = edge(inner.loc.y + inner.size.h, f64::floor).max(y0);
    let radius = ((radius - border).max(0.0) * output_scale).round() as i32;
    (
        Rectangle::new((x0, y0).into(), (x1 - x0, y1 - y0).into()),
        radius,
    )
}

/// Where a dragged window shows on the card it would land on: fitted whole
/// inside the border and centred, as big as the card allows.
fn landing(window: Size<f64, Logical>, card: Rect, border: f64) -> (Point<f64, Logical>, f64) {
    layout::fit(window, inset(card, border))
}

/// `window`'s parts drawn `size` big with its top-left at `at`, and the origin and
/// scale that shrink them to `scale` about it.
fn parts<R>(
    renderer: &mut R,
    window: &Shown,
    at: Point<f64, Logical>,
    size: Size<i32, Logical>,
    scale: f64,
    alpha: f32,
    output_scale: f64,
) -> (
    Vec<CosmicMappedRenderElement<R>>,
    Point<i32, Physical>,
    Scale<f64>,
)
where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let origin = at.to_physical_precise_round(output_scale);
    let location = (at - window.content_offset().to_f64()).to_physical_precise_round(output_scale);
    let (mut above, mut below) = (Vec::new(), Vec::new());
    let scale = match window {
        Shown::Mapped(mapped) => {
            mapped.push_render_elements::<R>(
                renderer,
                location,
                None,
                Scale::from(output_scale),
                alpha,
                None,
                None,
                &mut |e| above.push(e),
                &mut |e| below.push(e),
            );
            Scale::from(scale)
        }
        Shown::Fullscreen(surface, _) => {
            surface.push_render_elements::<R>(
                renderer,
                location,
                Scale::from(output_scale),
                alpha,
                None,
                None,
                false,
                [0; 4],
                0,
                &mut |e| {
                    above.push(CosmicMappedRenderElement::Window(
                        CosmicWindowRenderElement::Window(e),
                    ))
                },
                None,
            );
            // A game scaled up to the screen draws a smaller buffer than its place.
            let content = surface.geometry().size;
            Scale {
                x: scale * f64::from(size.w) / f64::from(content.w.max(1)),
                y: scale * f64::from(size.h) / f64::from(content.h.max(1)),
            }
        }
    };
    (above.into_iter().chain(below).collect(), origin, scale)
}

/// Pushes `window` drawn `size` big with its top-left at `at`, shrunk by `scale` about it.
#[allow(clippy::too_many_arguments)]
fn picture<R>(
    renderer: &mut R,
    window: &Shown,
    at: Point<f64, Logical>,
    size: Size<i32, Logical>,
    scale: f64,
    alpha: f32,
    output_scale: f64,
    push: &mut dyn FnMut(CosmicElement<R>),
) where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let (parts, origin, scale) = parts(renderer, window, at, size, scale, alpha, output_scale);
    for e in parts {
        push(CosmicElement::MoveGrab(RescaleRenderElement::from_element(
            e, origin, scale,
        )));
    }
}

/// As `picture`, cut to a card's `clip` (from `card_clip`) and rounded with it.
#[allow(clippy::too_many_arguments)]
fn card_picture<R>(
    renderer: &mut R,
    window: &Shown,
    at: Point<f64, Logical>,
    size: Size<i32, Logical>,
    scale: f64,
    alpha: f32,
    output_scale: f64,
    (clip, radius): (Rectangle<i32, Physical>, i32),
    key: (&Owner, usize),
    push: &mut dyn FnMut(CosmicElement<R>),
) where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let (parts, origin, scale) = parts(renderer, window, at, size, scale, alpha, output_scale);
    let clipped = workspace_preview::clipped(
        renderer,
        parts,
        origin,
        scale,
        clip,
        radius,
        output_scale,
        key,
    );
    for e in clipped {
        let e = RescaleRenderElement::from_element(e, Point::default(), 1.0);
        if let Some(e) = CropRenderElement::from_element(e, Scale::from(output_scale), clip) {
            push(e.into());
        }
    }
}

/// A window in the grid is whole on the way out and back; only one being dragged dims.
fn grid_alpha(dragged: bool) -> f32 {
    if dragged { 0.4 } else { 1.0 }
}

/// The captions show once the windows have nearly arrived.
fn caption_alpha(t: f64) -> f32 {
    ((t - 0.8) / 0.2).clamp(0.0, 1.0) as f32
}

/// Brings `element` up to `model` at `size`, then pushes it at `at` (output-local).
#[allow(clippy::too_many_arguments)]
fn show<R>(
    renderer: &mut R,
    element: &IcedElement<chrome::Chrome>,
    model: chrome::Chrome,
    at: Point<f64, Logical>,
    size: Size<f64, Logical>,
    alpha: f32,
    output_scale: f64,
    out: &mut Vec<CosmicElement<R>>,
) where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    if alpha <= 0.0 {
        return;
    }
    element.update_program(|program| {
        let changed = *program != model;
        if changed {
            *program = model;
        }
        changed
    });
    element.resize(Size::from((size.w.ceil() as i32, size.h.ceil() as i32)));
    element.push_render_elements(
        renderer,
        at.to_physical_precise_round(output_scale),
        Scale::from(output_scale),
        alpha,
        [0; 4],
        &mut |e| out.push(e.into()),
        None,
    );
}

/// The overview over `output`, topmost first; empty while it is closed.
pub fn elements<R>(
    renderer: &mut R,
    output: &Output,
    theme: &CompTheme,
    desktops: &[Workspace],
    current: &Workspace,
    workspace: Option<&chrome::WorkspaceMark>,
) -> Vec<CosmicElement<R>>
where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let Some(t) = overview::with(output, |o| o.progress(Instant::now())) else {
        return Vec::new();
    };
    let t = f64::from(theme.motion.overview_ease(t as f32));
    let output_scale = output.current_scale().fractional_scale();
    let size: Size<f64, Logical> = output.geometry().size.as_logical().to_f64();
    let metrics = Metrics::from_theme(&**theme);

    let windows = shown::in_grid(output, current);
    let sizes: Vec<_> = windows
        .iter()
        .map(|(_, geo)| geo.size.as_logical().to_f64())
        .collect();
    let places = layout::layout(size, desktops.len(), &sizes, &metrics);
    let infos: Vec<DesktopInfo> = desktops
        .iter()
        .enumerate()
        .map(|(idx, desktop)| DesktopInfo {
            name: desktop_label(idx, desktop.name.as_deref()),
            current: desktop.handle == current.handle,
            windows: shown::windows(desktop)
                .iter()
                .map(|(window, geo)| (geo.as_logical().to_f64(), window.badge()))
                .collect(),
        })
        .collect();
    let (interaction, elements) =
        overview::with(output, |o| (o.interaction.clone(), o.chrome.clone()));
    // The strip comes down from above the screen.
    let drop = (1.0 - t) * -(places.strip.loc.y + places.strip.size.h);

    let mut out = Vec::new();
    let mut strip_chrome = Vec::new();
    if let Some(elements) = &elements {
        if let Some(current_info) = infos.iter().find(|d| d.current) {
            // Captions follow the windows' grid places, not their stacking.
            let in_grid = DesktopInfo {
                windows: windows
                    .iter()
                    .map(|(window, geo)| (geo.as_logical().to_f64(), window.badge()))
                    .collect(),
                ..current_info.clone()
            };
            let grid = chrome::Chrome::Grid(chrome::grid(&places, size, &in_grid, &interaction));
            show(
                renderer,
                &elements.grid,
                grid,
                Point::default(),
                size,
                caption_alpha(t),
                output_scale,
                &mut out,
            );
        }
        let strip = chrome::Chrome::Strip(chrome::strip(
            &places,
            size,
            &infos,
            workspace,
            &interaction,
            theme,
        ));
        let mut at = places.strip.loc;
        at.y += drop;
        show(
            renderer,
            &elements.strip,
            strip,
            at,
            places.strip.size,
            t as f32,
            output_scale,
            &mut strip_chrome,
        );
    }
    let push = &mut |e| out.push(e);
    let owner = Owner::Overview(output.name());
    let radius = f64::from(theme.radii_lg());
    let card_at = |index: usize| {
        places.cards.get(index).map(|card| {
            let mut card = *card;
            card.loc.y += drop;
            card
        })
    };

    // The current desktop's windows, each from where it is to its place in the grid.
    let dragged = interaction.drag.filter(|d| d.moved);
    let target = interaction.target.filter(|_| dragged.is_some());
    let mut ghost = Vec::new();
    // Over the desktop it would land on, the dragged window sits inside that card, under its border.
    let mut landing_ghost = Vec::new();
    if let Some(drag) = dragged
        && let Some((window, geo)) = windows.get(drag.window)
        && let Some(card) = target.and_then(card_at)
    {
        let border = f64::from(chrome::card_border(theme, true));
        let (at, scale) = landing(geo.size.as_logical().to_f64(), card, border);
        card_picture(
            renderer,
            window,
            at,
            geo.size.as_logical(),
            scale,
            0.9,
            output_scale,
            card_clip(card, border, radius, output_scale),
            (&owner, usize::MAX),
            &mut |e| landing_ghost.push(e),
        );
    } else if let Some(drag) = dragged
        && let Some((window, geo)) = windows.get(drag.window)
    {
        // Under the pointer, the size of a desktop's picture.
        let scale = (metrics.preview.w / f64::from(geo.size.w.max(1)))
            .min(metrics.preview.h / f64::from(geo.size.h.max(1)));
        let at = Point::from((
            drag.at.x - f64::from(geo.size.w) * scale / 2.0,
            drag.at.y - f64::from(geo.size.h) * scale / 2.0,
        ));
        picture(
            renderer,
            window,
            at,
            geo.size.as_logical(),
            scale,
            0.9,
            output_scale,
            &mut |e| ghost.push(e),
        );
    }
    // Drawn as they stack, topmost first, each from its own place in the grid.
    let stacking = shown::windows(current);
    let mut drawn: Vec<usize> = (0..windows.len().min(places.windows.len())).collect();
    drawn.sort_by_key(|&i| {
        stacking
            .iter()
            .position(|(w, _)| *w == windows[i].0)
            .unwrap_or(usize::MAX)
    });
    for index in drawn {
        let ((window, geo), place) = (&windows[index], &places.windows[index]);
        let alpha = grid_alpha(dragged.is_some_and(|d| d.window == index));
        let from = geo.loc.as_logical().to_f64();
        let scale = place.frame.size.w / f64::from(geo.size.w.max(1));
        let at = Point::from((
            lerp(from.x, place.frame.loc.x, t),
            lerp(from.y, place.frame.loc.y, t),
        ));
        picture(
            renderer,
            window,
            at,
            geo.size.as_logical(),
            lerp(1.0, scale, t),
            alpha,
            output_scale,
            push,
        );
    }
    out.splice(0..0, ghost);
    // The border and marks over each card are in the strip's chrome, above its pictures.
    out.append(&mut strip_chrome);
    out.append(&mut landing_ghost);
    let push = &mut |e| out.push(e);

    let alpha = t as f32;
    let shapes = overview::with(output, |o| {
        let cards: Vec<_> = (0..desktops.len()).map(|i| o.shapes.card(i)).collect();
        (o.shapes.dim.clone(), o.shapes.strip.clone(), cards)
    });
    for (index, (desktop, id)) in desktops.iter().zip(shapes.2).enumerate() {
        let Some(card) = card_at(index) else {
            continue;
        };
        let border = f64::from(chrome::card_border(theme, target == Some(index)));
        let clip = card_clip(card, border, radius, output_scale);
        let (at, scale) = layout::fit(size, card);
        for (window, geo) in shown::windows(desktop) {
            let loc = geo.loc.as_logical().to_f64();
            let at = Point::from((at.x + loc.x * scale, at.y + loc.y * scale));
            card_picture(
                renderer,
                &window,
                at,
                geo.size.as_logical(),
                scale,
                alpha,
                output_scale,
                clip,
                (&owner, index),
                push,
            );
        }
        push(CosmicElement::PixelShader(BackdropShader::element(
            renderer,
            id,
            local(card),
            [radius as f32; 4],
            alpha,
            rgb(theme.background()),
        )));
    }

    let mut strip = places.strip;
    strip.loc.y += drop;
    let glass = theme.glass_glance();
    push(CosmicElement::PixelShader(BackdropShader::element(
        renderer,
        shapes.1,
        local(strip),
        [radius as f32; 4],
        glass.a * alpha,
        rgb(glass),
    )));

    let scrim = theme.scrim_mid();
    push(CosmicElement::PixelShader(BackdropShader::element(
        renderer,
        shapes.0,
        local(Rectangle::from_size(size)),
        [0.0; 4],
        scrim.a * alpha,
        rgb(scrim),
    )));
    out
}

#[cfg(test)]
#[path = "overview_tests.rs"]
mod tests;
