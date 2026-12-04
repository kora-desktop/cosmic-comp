//! Measurement prototype: the overview's window pictures drawn in the
//! compositor's own pass from the windows' current buffers (modes B and C of
//! `utils::superw_proto`). Not for release.

use smithay::{
    backend::renderer::{
        ImportAll, Renderer,
        element::{RenderElement, utils::RescaleRenderElement},
    },
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Point, Rectangle, Scale, Size},
};

use super::{AsGlowRenderer, BackdropShader, CosmicElement, Key};
use crate::{
    shell::{CosmicMappedRenderElement, Workspace},
    utils::{
        prelude::*,
        superw_proto::{self, Mode},
    },
};

const STRIP_TOP: f64 = 72.0;
const CARD_W: f64 = 192.0;
const CARD_H: f64 = 120.0;
const GAP: f64 = 16.0;
const RADIUS: f32 = 12.0;

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

/// Fits `size` into `slot`, centred.
fn fit(size: Size<i32, Logical>, slot: Rectangle<f64, Logical>) -> (Point<f64, Logical>, f64) {
    let s = (slot.size.w / f64::from(size.w.max(1)))
        .min(slot.size.h / f64::from(size.h.max(1)))
        .min(1.0);
    let w = f64::from(size.w) * s;
    let h = f64::from(size.h) * s;
    (
        (
            slot.loc.x + (slot.size.w - w) / 2.0,
            slot.loc.y + (slot.size.h - h) / 2.0,
        )
            .into(),
        s,
    )
}

/// Pushes the pictures of `workspace`'s windows: each from where it is (t = 0)
/// to its place in `area` (t = 1), or, with `mini`, the whole desktop shrunk
/// into `area` the way the strip's cards show it.
#[allow(clippy::too_many_arguments)]
fn windows<R>(
    renderer: &mut R,
    workspace: &Workspace,
    output_size: Size<i32, Logical>,
    area: Rectangle<f64, Logical>,
    mini: bool,
    t: f64,
    output_scale: f64,
    push: &mut dyn FnMut(CosmicElement<R>),
) where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let placed: Vec<_> = workspace
        .mapped()
        .filter_map(|mapped| Some((mapped, workspace.element_geometry(mapped)?)))
        .collect();
    let n = placed.len();
    if n == 0 {
        return;
    }
    let cols = (n as f64).sqrt().ceil() as usize;
    let rows = n.div_ceil(cols);
    let (desk_loc, desk_scale) = fit(output_size, area);
    for (i, (window, geo)) in placed.into_iter().enumerate() {
        let (loc, scale) = if mini {
            (
                Point::<f64, Logical>::from((
                    desk_loc.x + f64::from(geo.loc.x) * desk_scale,
                    desk_loc.y + f64::from(geo.loc.y) * desk_scale,
                )),
                desk_scale,
            )
        } else {
            let cell_w = area.size.w / cols as f64;
            let cell_h = area.size.h / rows as f64;
            let slot = Rectangle::new(
                (
                    area.loc.x + cell_w * (i % cols) as f64 + GAP,
                    area.loc.y + cell_h * (i / cols) as f64 + GAP,
                )
                    .into(),
                (cell_w - 2.0 * GAP, cell_h - 2.0 * GAP).into(),
            );
            let (to, s) = fit(geo.size.as_logical(), slot);
            (
                (
                    lerp(f64::from(geo.loc.x), to.x, t),
                    lerp(f64::from(geo.loc.y), to.y, t),
                )
                    .into(),
                lerp(1.0, s, t),
            )
        };
        // Drawn at full size where it goes, then shrunk about that corner by the GPU.
        let at = Point::<f64, Logical>::from((loc.x, loc.y));
        let origin = at.to_physical_precise_round(output_scale);
        let location = (at - window.geometry().loc.to_f64()).to_physical_precise_round(output_scale);
        let (mut elems, mut below) = (Vec::new(), Vec::new());
        window.push_render_elements::<R>(
            renderer,
            location,
            None,
            Scale::from(output_scale),
            1.0,
            None,
            None,
            &mut |e| elems.push(e),
            &mut |e| below.push(e),
        );
        for e in elems.into_iter().chain(below) {
            push(CosmicElement::MoveGrab(RescaleRenderElement::from_element(
                e, origin, scale,
            )));
        }
    }
}

/// The prototype's overview over `output`, topmost first, or nothing in mode A
/// or while the overview is closed.
pub fn overview_elements<R>(
    renderer: &mut R,
    output: &Output,
    overview_open: bool,
    desktops: &[Workspace],
    current: &Workspace,
) -> Vec<CosmicElement<R>>
where
    R: AsGlowRenderer + Renderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let mut out = Vec::new();
    let Some(t) = superw_proto::progress(&output.name(), overview_open) else {
        return out;
    };
    let mode = superw_proto::mode();
    if mode == Mode::A {
        return out;
    }
    let t = f64::from(t);
    let output_scale = output.current_scale().fractional_scale();
    let size = output.geometry().size.as_logical();
    let (w, h) = (f64::from(size.w), f64::from(size.h));

    // Window grid of the current desktop.
    let grid = Rectangle::<f64, Logical>::new(
        (48.0, STRIP_TOP + CARD_H + 48.0).into(),
        (w - 96.0, h - STRIP_TOP - CARD_H - 96.0).into(),
    );
    windows(renderer, current, size, grid, false, t, output_scale, &mut |e| {
        out.push(e)
    });

    // Strip: one card per desktop, its windows shrunk inside, sliding down.
    let n = desktops.len() as f64;
    let strip_w = n * CARD_W + (n - 1.0).max(0.0) * GAP;
    let slide = (1.0 - t) * -(STRIP_TOP + CARD_H);
    for (i, desktop) in desktops.iter().enumerate() {
        let card = Rectangle::<f64, Logical>::new(
            (
                (w - strip_w) / 2.0 + i as f64 * (CARD_W + GAP),
                STRIP_TOP + slide,
            )
                .into(),
            (CARD_W, CARD_H).into(),
        );
        windows(renderer, desktop, size, card, true, 1.0, output_scale, &mut |e| {
            out.push(e)
        });
        if mode == Mode::C {
            // Label stand-in under the card; real text is a cached texture.
            let label = Rectangle::new(
                (card.loc.x.round() as i32, (card.loc.y + CARD_H + 6.0).round() as i32).into(),
                ((CARD_W * 0.5) as i32, 14).into(),
            );
            out.push(CosmicElement::PixelShader(BackdropShader::element(
                renderer,
                Key::LayerSurface(0x5157_0000 + 2 * i as u32 + 1),
                label,
                [4.0; 4],
                0.6 * t as f32,
                [0.9, 0.9, 0.9],
            )));
            out.push(CosmicElement::PixelShader(BackdropShader::element(
                renderer,
                Key::LayerSurface(0x5157_0000 + 2 * i as u32),
                Rectangle::new(
                    (card.loc.x.round() as i32, card.loc.y.round() as i32).into(),
                    (CARD_W as i32, CARD_H as i32).into(),
                ),
                [RADIUS; 4],
                0.9,
                [0.16, 0.17, 0.2],
            )));
        }
    }

    if mode == Mode::C {
        // The dim over the desktop, under everything above.
        out.push(CosmicElement::PixelShader(BackdropShader::element(
            renderer,
            Key::LayerSurface(0x5157_ffff),
            Rectangle::from_size(size.as_local()),
            [0.0; 4],
            0.55 * t as f32,
            [0.02, 0.02, 0.04],
        )));
    }
    out
}
