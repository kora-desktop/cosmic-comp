// SPDX-License-Identifier: GPL-3.0-only

//! Draws the desktops a client placed on its surface (`kora_workspace_preview_v1`):
//! each window from its own buffer, shrunk on the GPU into the placement, so no
//! picture is copied and the client never redraws for it. Only a desktop's
//! windows are drawn; layer surfaces are not part of a desktop.

use std::{
    borrow::BorrowMut,
    cell::RefCell,
    collections::HashMap,
    time::{Duration, Instant},
};

use glam::{Affine2, Mat3, Vec2};
use smithay::{
    backend::renderer::{
        ImportAll, Renderer,
        element::{
            Element, Id, Kind, RenderElement, UnderlyingStorage,
            surface::WaylandSurfaceRenderElement,
            utils::{CropRenderElement, RescaleRenderElement},
        },
        gles::{GlesFrame, GlesTexProgram, Uniform, UniformValue},
        utils::{CommitCounter, DamageSet, OpaqueRegions},
    },
    desktop::space::SpaceElement,
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{
        Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform, user_data::UserDataMap,
    },
};

use super::{
    AsGlowRenderer,
    wayland::{SurfaceRenderElement, clipped_surface::ClippingShader},
};
use crate::{
    shell::{
        CosmicMappedRenderElement, Shell, Workspace, WorkspaceRenderElement,
        element::{stack::CosmicStackRenderElement, window::CosmicWindowRenderElement},
    },
    utils::prelude::*,
    wayland::protocols::workspace_preview::{self, Placement, RoundedRect},
};

type Inner<R> = CropRenderElement<RescaleRenderElement<CosmicMappedRenderElement<R>>>;

/// A window part drawn into a preview: shrunk, cropped to the placement and,
/// for a surface, rounded at its corners. It has an id of its own, because the
/// same buffer is usually also on screen as the window itself, and two
/// elements with one id in a frame confuse damage tracking.
pub struct PreviewElement<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + 'static,
{
    id: Id,
    inner: Inner<R>,
    rounding: Option<(GlesTexProgram, Vec<Uniform<'static>>)>,
    clip: Rectangle<i32, Physical>,
    radius: i32,
}

impl<R> std::fmt::Debug for PreviewElement<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewElement")
            .field("id", &self.id)
            .field("clip", &self.clip)
            .finish_non_exhaustive()
    }
}

/// The squares of `clip`'s corners a `radius` rounds, relative to `origin`.
pub fn corner_squares(
    clip: Rectangle<i32, Physical>,
    radius: i32,
    origin: Point<i32, Physical>,
) -> Vec<Rectangle<i32, Physical>> {
    if radius <= 0 {
        return Vec::new();
    }
    let r = radius.min(clip.size.w / 2).min(clip.size.h / 2).max(0);
    let (x0, y0) = (clip.loc.x, clip.loc.y);
    let (x1, y1) = (clip.loc.x + clip.size.w - r, clip.loc.y + clip.size.h - r);
    [(x0, y0), (x1, y0), (x1, y1), (x0, y1)]
        .into_iter()
        .map(|(x, y)| Rectangle::new(Point::from((x, y)) - origin, Size::from((r, r))))
        .collect()
}

impl<R> Element for PreviewElement<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + 'static,
{
    fn id(&self) -> &Id {
        &self.id
    }
    fn current_commit(&self) -> CommitCounter {
        self.inner.current_commit()
    }
    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }
    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }
    fn transform(&self) -> Transform {
        self.inner.transform()
    }
    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        self.inner.damage_since(scale, commit)
    }
    fn opaque_regions(&self, scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        let regions = self.inner.opaque_regions(scale);
        if self.rounding.is_none() {
            return regions;
        }
        let corners = corner_squares(self.clip, self.radius, self.geometry(scale).loc);
        OpaqueRegions::from_slice(&Rectangle::subtract_rects_many(regions, corners))
    }
    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }
    fn kind(&self) -> Kind {
        self.inner.kind()
    }
}

impl<R> RenderElement<R> for PreviewElement<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + 'static,
{
    fn draw(
        &self,
        frame: &mut R::Frame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&UserDataMap>,
    ) -> Result<(), R::Error> {
        if let Some((program, uniforms)) = &self.rounding {
            BorrowMut::<GlesFrame>::borrow_mut(R::glow_frame_mut(frame))
                .override_default_tex_program(program.clone(), uniforms.clone());
        }
        let drawn = self
            .inner
            .draw(frame, src, dst, damage, opaque_regions, cache);
        if self.rounding.is_some() {
            BorrowMut::<GlesFrame>::borrow_mut(R::glow_frame_mut(frame))
                .clear_tex_program_override();
        }
        drawn
    }

    fn underlying_storage(&self, _renderer: &mut R) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// How a surface's texture maps onto where it is drawn.
#[derive(Debug, Clone, Copy)]
struct TexInfo {
    buf_size: Size<f64, Logical>,
    src: Rectangle<f64, Logical>,
    transform: Transform,
}

impl TexInfo {
    fn of<R: Renderer + ImportAll>(surface: &WaylandSurfaceRenderElement<R>) -> Self {
        TexInfo {
            buf_size: surface.buffer_size().to_f64(),
            src: surface.view().src,
            transform: surface.transform(),
        }
    }

    /// An iced header's buffer is drawn whole, at scale 1, from `src`.
    fn whole(src: Rectangle<f64, Buffer>) -> Self {
        TexInfo {
            buf_size: (src.size.w, src.size.h).into(),
            src: Rectangle::new(
                (src.loc.x, src.loc.y).into(),
                (src.size.w, src.size.h).into(),
            ),
            transform: Transform::Normal,
        }
    }
}

/// The clipping shader's uniforms for a surface drawn at `dst` and rounded
/// to `clip`, all in output pixels (the same mapping `ClippedSurfaceRenderElement` uses).
fn rounding_uniforms(
    tex: TexInfo,
    dst: Rectangle<i32, Physical>,
    clip: Rectangle<i32, Physical>,
    radius: i32,
) -> Vec<Uniform<'static>> {
    let (dst, geo) = (dst.to_f64(), clip.to_f64());
    let TexInfo {
        buf_size,
        src: view_src,
        transform,
    } = tex;
    let m = transform.matrix();
    let transform = Affine2::from_translation(Vec2::new(0.5, 0.5))
        * Affine2::from_cols(
            Vec2::new(m.x.x, m.x.y),
            Vec2::new(m.y.x, m.y.y),
            Vec2::new(m.z.x, m.z.y),
        )
        * Affine2::from_translation(-Vec2::new(0.5, 0.5));
    let geo_scale = Affine2::from_scale(Vec2::new(
        (dst.size.w / geo.size.w) as f32,
        (dst.size.h / geo.size.h) as f32,
    ));
    let geo_translation = Affine2::from_translation(Vec2::new(
        ((dst.loc.x - geo.loc.x) / dst.size.w) as f32,
        ((dst.loc.y - geo.loc.y) / dst.size.h) as f32,
    ));
    let buf_scale = Affine2::from_scale(Vec2::new(
        (buf_size.w / view_src.size.w) as f32,
        (buf_size.h / view_src.size.h) as f32,
    ));
    let buf_translation = Affine2::from_translation(Vec2::new(
        (view_src.loc.x / buf_size.w) as f32,
        (view_src.loc.y / buf_size.h) as f32,
    ));
    let input_to_geo =
        Mat3::from(transform * geo_scale * geo_translation * buf_scale * buf_translation);
    vec![
        Uniform::new("geo_size", (geo.size.w as f32, geo.size.h as f32)),
        Uniform::new("corner_radius", [radius as f32; 4]),
        Uniform::new(
            "input_to_geo",
            UniformValue::Matrix3x3 {
                matrices: vec![*AsRef::<[f32; 9]>::as_ref(&input_to_geo)],
                transpose: false,
            },
        ),
        Uniform::new("noise", UniformValue::_1f(0.0)),
        // Geometry is in output pixels already.
        Uniform::new("scale", 1.0f32),
        Uniform::new("saturation", UniformValue::_1f(1.0)),
        Uniform::new("frost_tint", UniformValue::_1f(0.0)),
        Uniform::new("border", UniformValue::_1f(0.0)),
    ]
}

/// What draws a preview, so two of them never share an element id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Owner {
    Surface(ObjectId),
    /// The desktop overview on the output of this name.
    Overview(String),
}

thread_local! {
    /// Ids handed to preview elements, kept while in use so damage tracking
    /// sees the same element frame after frame.
    static IDS: RefCell<HashMap<(Owner, usize, Id), (Id, Instant)>> = RefCell::new(HashMap::new());
}

fn stable_id(owner: &Owner, slot: usize, inner: &Id) -> Id {
    const FORGET: Duration = Duration::from_secs(5);
    let now = Instant::now();
    IDS.with(|ids| {
        let mut ids = ids.borrow_mut();
        if ids.len() > 512 {
            ids.retain(|_, (_, used)| now.duration_since(*used) < FORGET);
        }
        let entry = ids
            .entry((owner.clone(), slot, inner.clone()))
            .or_insert_with(|| (Id::new(), now));
        entry.1 = now;
        entry.0.clone()
    })
}

/// Surface parts a preview can draw: blur and washes are effects of the
/// screen behind a window, and a window's own rounding gives way to the card's.
fn bare_surface<R>(elem: SurfaceRenderElement<R>) -> Option<WaylandSurfaceRenderElement<R>>
where
    R: AsGlowRenderer + ImportAll,
    R::TextureId: Send + 'static,
{
    match elem {
        SurfaceRenderElement::Wayland(surface) => Some(surface),
        SurfaceRenderElement::Clipped(clipped) => Some(clipped.into_inner()),
        SurfaceRenderElement::Blur(_) | SurfaceRenderElement::Washed(_) => None,
    }
}

/// A window's part as a preview draws it, with its surface when it is one.
/// Shadows and focus borders are left out: at a preview's size they are noise.
fn window_part<R>(elem: CosmicMappedRenderElement<R>) -> Option<Piece<R>>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    use CosmicMappedRenderElement as M;
    use CosmicStackRenderElement as S;
    use CosmicWindowRenderElement as W;
    match elem {
        M::Window(W::Window(surface)) => bare_surface(surface).map(Piece::window),
        M::Stack(S::Window(surface)) => bare_surface(surface).map(|s| Piece {
            tex: Some(TexInfo::of(&s)),
            elem: M::Stack(S::Window(SurfaceRenderElement::Wayland(s))),
        }),
        // A header along the top of a maximized window reaches the card's corners.
        M::Window(W::Header(header)) => Some(Piece {
            tex: Some(TexInfo::whole(header.src())),
            elem: M::Window(W::Header(header)),
        }),
        M::Stack(S::Header(header)) => Some(Piece {
            tex: Some(TexInfo::whole(header.src())),
            elem: M::Stack(S::Header(header)),
        }),
        _ => None,
    }
}

/// Where a placement lands on the output, as the surface is drawn this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SurfaceFrame {
    /// The surface's top-left, in output pixels.
    pub origin: Point<i32, Physical>,
    pub output_scale: f64,
    /// The surface's open or close animation: scaled by `.1` about `.0`.
    pub zoom: Option<(Point<i32, Physical>, f64)>,
}

impl SurfaceFrame {
    fn point(&self, local: Point<i32, Logical>) -> Point<f64, Physical> {
        let p = self.origin.to_f64() + local.to_f64().to_physical(self.output_scale);
        match self.zoom {
            Some((center, scale)) => center.to_f64() + (p - center.to_f64()).upscale(scale),
            None => p,
        }
    }

    fn zoom(&self) -> f64 {
        self.zoom.map_or(1.0, |(_, scale)| scale)
    }

    /// `rect` in surface-local coordinates, in output pixels.
    pub fn rect(&self, rect: Rectangle<i32, Logical>) -> Rectangle<i32, Physical> {
        let a = self.point(rect.loc).to_i32_round();
        let b = self.point(rect.loc + rect.size).to_i32_round();
        Rectangle::from_extremities(a, b)
    }

    /// A surface-local length, in output pixels.
    pub fn length(&self, length: i32) -> i32 {
        (f64::from(length) * self.output_scale * self.zoom()).round() as i32
    }
}

struct Piece<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + 'static,
{
    elem: CosmicMappedRenderElement<R>,
    /// Set for what can be rounded: a surface or a header.
    tex: Option<TexInfo>,
}

impl<R> Piece<R>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    fn window(surface: WaylandSurfaceRenderElement<R>) -> Self {
        Piece {
            tex: Some(TexInfo::of(&surface)),
            elem: CosmicMappedRenderElement::Window(CosmicWindowRenderElement::Window(
                SurfaceRenderElement::Wayland(surface),
            )),
        }
    }
}

/// Wraps `pieces`, drawn at full size, shrunk by `scale` about `origin`,
/// cropped and rounded to `clip`.
#[allow(clippy::too_many_arguments)]
fn wrap<R>(
    out: &mut Vec<WorkspaceRenderElement<R>>,
    pieces: Vec<Piece<R>>,
    origin: Point<i32, Physical>,
    scale: Scale<f64>,
    clip: Rectangle<i32, Physical>,
    radius: i32,
    output_scale: f64,
    key: (&Owner, usize),
    program: &GlesTexProgram,
) where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let output_scale = Scale::from(output_scale);
    for Piece { elem, tex } in pieces {
        let id = stable_id(key.0, key.1, elem.id());
        let shrunk = RescaleRenderElement::from_element(elem, origin, scale);
        let dst = shrunk.geometry(output_scale);
        let Some(inner) = CropRenderElement::from_element(shrunk, output_scale, clip) else {
            continue;
        };
        let rounding = tex
            .filter(|_| radius > 0 && !dst.is_empty() && !clip.is_empty())
            .map(|tex| (program.clone(), rounding_uniforms(tex, dst, clip, radius)));
        out.push(WorkspaceRenderElement::Preview(PreviewElement {
            id,
            inner,
            rounding,
            clip,
            radius,
        }));
    }
}

/// The windows of `workspace` drawn at full size with its top-left at `origin`.
fn desktop_pieces<R>(
    renderer: &mut R,
    workspace: &Workspace,
    origin: Point<i32, Physical>,
    output_scale: f64,
    alpha: f32,
) -> Vec<Piece<R>>
where
    R: AsGlowRenderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let mut pieces = Vec::new();
    let scale = Scale::from(output_scale);
    let mut keep = |elem: CosmicMappedRenderElement<R>| pieces.extend(window_part(elem));
    for fullscreen in workspace.get_fullscreen_surfaces() {
        let mut above = Vec::new();
        fullscreen.surface.push_render_elements(
            renderer,
            origin,
            scale,
            alpha,
            Some(false),
            None,
            false,
            [0; 4],
            0,
            &mut |e| above.push(e),
            None,
        );
        for elem in above {
            keep(CosmicMappedRenderElement::Window(
                CosmicWindowRenderElement::Window(elem),
            ));
        }
    }
    // Topmost first, as the renderer stacks them.
    let windows: Vec<_> = workspace
        .mapped()
        .filter_map(|mapped| Some((mapped.clone(), workspace.element_geometry(mapped)?)))
        .collect();
    for (window, geo) in windows {
        let at = geo.loc.as_logical() - window.geometry().loc;
        let location = origin + at.to_f64().to_physical(output_scale).to_i32_round();
        let (mut above, mut below) = (Vec::new(), Vec::new());
        window.push_render_elements::<R>(
            renderer,
            location,
            None,
            scale,
            alpha,
            Some(false),
            None,
            &mut |e| above.push(e),
            &mut |e| below.push(e),
        );
        above.into_iter().chain(below).for_each(&mut keep);
    }
    pieces
}

/// The previews `surface` placed, topmost first: the parts of its own content
/// it keeps on top, then each desktop's windows. `own` are the surface's
/// elements as drawn this frame, read only when something is kept on top.
#[allow(clippy::too_many_arguments)]
pub fn elements<R>(
    renderer: &mut R,
    shell: &Shell,
    surface: &WlSurface,
    frame: SurfaceFrame,
    alpha: f32,
    own: &mut dyn FnMut(&mut R) -> Vec<SurfaceRenderElement<R>>,
) -> Vec<WorkspaceRenderElement<R>>
where
    R: AsGlowRenderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
    CosmicMappedRenderElement<R>: RenderElement<R>,
{
    let placements = workspace_preview::previews(surface);
    if placements.is_empty() {
        return Vec::new();
    }
    let program = ClippingShader::get(renderer);
    let key = Owner::Surface(surface.id());
    let mut out = Vec::new();

    let above: Vec<RoundedRect> = placements.iter().flat_map(|p| p.above.clone()).collect();
    let zoom = frame.zoom.unwrap_or((Point::default(), 1.0));
    for (slot, kept) in above.iter().enumerate() {
        let pieces = own(renderer)
            .into_iter()
            .filter_map(bare_surface)
            .map(Piece::window)
            .collect();
        {
            wrap(
                &mut out,
                pieces,
                zoom.0,
                Scale::from(zoom.1),
                frame.rect(kept.rect),
                frame.length(kept.radius),
                frame.output_scale,
                (&key, usize::MAX - slot),
                &program,
            );
        }
    }

    for (slot, placement) in placements.iter().enumerate().rev() {
        let Some(workspace) = placement
            .workspace
            .and_then(|handle| shell.space_for_handle_any_realm(&handle))
        else {
            continue;
        };
        let Some(visible) = placement.visible() else {
            continue;
        };
        let Some((origin, scale)) = fit(placement, workspace, &frame) else {
            continue;
        };
        let pieces = desktop_pieces(renderer, workspace, origin, frame.output_scale, alpha);
        let clip = frame.rect(visible);
        let card = frame.rect(placement.geometry.rect);
        // Rounding follows the card; a scrolled-away edge is cut straight.
        let radius = if clip == card {
            frame.length(placement.geometry.radius)
        } else {
            0
        };
        wrap(
            &mut out,
            pieces,
            origin,
            Scale::from(scale),
            clip,
            radius,
            frame.output_scale,
            (&key, slot),
            &program,
        );
    }
    out
}

/// A window's `parts`, drawn at full size, shrunk by `scale` about `origin`,
/// cropped and rounded to `clip`, as a preview draws them.
#[allow(clippy::too_many_arguments)]
pub fn clipped<R>(
    renderer: &mut R,
    parts: Vec<CosmicMappedRenderElement<R>>,
    origin: Point<i32, Physical>,
    scale: Scale<f64>,
    clip: Rectangle<i32, Physical>,
    radius: i32,
    output_scale: f64,
    key: (&Owner, usize),
) -> Vec<WorkspaceRenderElement<R>>
where
    R: AsGlowRenderer + ImportAll,
    R::TextureId: Send + Clone + 'static,
{
    let program = ClippingShader::get(renderer);
    let pieces = parts.into_iter().filter_map(window_part).collect();
    let mut out = Vec::new();
    wrap(
        &mut out,
        pieces,
        origin,
        scale,
        clip,
        radius,
        output_scale,
        key,
        &program,
    );
    out
}

/// Where the desktop's top-left lands and how much it shrinks: scaled as a
/// whole to the placement's width.
pub fn fit(
    placement: &Placement,
    workspace: &Workspace,
    frame: &SurfaceFrame,
) -> Option<(Point<i32, Physical>, f64)> {
    let desktop = workspace.output().geometry().size;
    if desktop.w <= 0 {
        return None;
    }
    let rect = placement.geometry.rect;
    let scale = f64::from(rect.size.w) / f64::from(desktop.w) * frame.zoom();
    Some((frame.rect(rect).loc, scale))
}

/// The desktops previewed on `output`'s layer surfaces.
pub fn previewed_on<'a>(shell: &'a Shell, output: &smithay::output::Output) -> Vec<&'a Workspace> {
    if !workspace_preview::any_previews() {
        return Vec::new();
    }
    let map = smithay::desktop::layer_map_for_output(output);
    let mut handles: Vec<_> = map
        .layers()
        .flat_map(|layer| workspace_preview::previews(layer.wl_surface()))
        .filter_map(|p| p.workspace)
        .collect();
    handles.dedup();
    handles
        .iter()
        .filter_map(|h| shell.space_for_handle_any_realm(h))
        .collect()
}

/// Outputs showing a preview of the desktop that holds `surface`, which
/// must be drawn again when it changes.
pub fn outputs_previewing(shell: &Shell, surface: &WlSurface) -> Vec<smithay::output::Output> {
    use smithay::desktop::WindowSurfaceType;
    if !workspace_preview::any_previews() {
        return Vec::new();
    }
    shell
        .outputs()
        .filter(|output| {
            previewed_on(shell, output).iter().any(|ws| {
                ws.mapped()
                    .any(|m| m.has_surface(surface, WindowSurfaceType::ALL))
                    || ws
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface.has_surface(surface, WindowSurfaceType::ALL))
            })
        })
        .cloned()
        .collect()
}

#[cfg(test)]
#[path = "workspace_preview_tests.rs"]
mod tests;
