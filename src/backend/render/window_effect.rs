// SPDX-License-Identifier: GPL-3.0-only

//! A window's look in one texture, shadow included, and the element that draws it in an
//! open or close pose through the settle blur.

use std::borrow::{Borrow, BorrowMut};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            Bind, Color32F, Frame, Offscreen, Renderer,
            element::{
                Element, Id, Kind, RenderElement, UnderlyingStorage,
                texture::{TextureRenderBuffer, TextureRenderElement},
            },
            gles::{GlesError, GlesFrame, GlesRenderer, GlesTexProgram, GlesTexture, Uniform},
            glow::{GlowFrame, GlowRenderer},
            utils::{CommitCounter, DamageSet, OpaqueRegions},
        },
    },
    utils::{Buffer, Logical, Physical, Point, Rectangle, Scale, Size, Transform},
};

use smithay::desktop::space::SpaceElement;

use super::{element::AsGlowRenderer, has_shaders, thread_user_data};
use crate::shell::{CosmicMapped, element::CosmicMappedRenderElement, window_motion::Pose};

pub static SHADER: &str = include_str!("./shaders/window_effect.frag");

pub struct WindowEffectShader(pub GlesTexProgram);

/// How far a shadow may reach past the window and still be kept.
const SHADOW_REACH: f64 = 96.0;

/// A window drawn once into a texture, with what was around it (its shadow).
#[derive(Debug)]
pub struct Look {
    pub texture: TextureRenderBuffer<GlesTexture>,
    /// The texture's size in pixels.
    pub size: Size<i32, Physical>,
    /// The texture's origin from the window's origin, in pixels.
    pub offset: Point<i32, Physical>,
    /// The window's own size, in pixels.
    pub window: Size<i32, Physical>,
    pub scale: f64,
}

/// Draws `mapped` as it looks now. `reuse` is redrawn in place when it still fits, so an
/// opening window does not allocate every frame.
pub fn capture<R>(
    renderer: &mut R,
    mapped: &CosmicMapped,
    scale: f64,
    reuse: Option<Look>,
) -> Option<Look>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    let geometry = mapped.geometry();
    if geometry.size.w <= 0 || geometry.size.h <= 0 {
        return None;
    }
    let window = geometry.size.to_f64().to_physical(scale).to_i32_round();
    let location =
        (Point::<i32, Logical>::from((0, 0)) - geometry.loc).to_physical_precise_round(scale);
    draw(renderer.glow_renderer_mut(), window, scale, reuse, |glow| {
        let mut elements = Vec::new();
        let mut below = Vec::new();
        mapped.push_render_elements(
            glow,
            location,
            None,
            scale.into(),
            1.0,
            None,
            None,
            &mut |elem| elements.push(elem),
            &mut |elem| below.push(elem),
        );
        elements.extend(below);
        elements
    })
}

/// Draws what `elements` returns, front to back, around a window of `window` pixels.
fn draw(
    glow: &mut GlowRenderer,
    window: Size<i32, Physical>,
    scale: f64,
    reuse: Option<Look>,
    elements: impl FnOnce(&mut GlowRenderer) -> Vec<CosmicMappedRenderElement<GlowRenderer>>,
) -> Option<Look> {
    // A window's outline and shadow panic on a renderer without the custom shaders.
    if !has_shaders(Borrow::<GlesRenderer>::borrow(glow)) {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            tracing::warn!("Renderer without custom shaders: windows open and close plainly");
        });
        return None;
    }
    let mut elements = elements(glow);
    // Blur backdrops need the framebuffer behind them, which a scratch texture lacks.
    elements.retain(|elem| !elem.is_framebuffer_effect());
    if elements.is_empty() {
        return None;
    }
    let reach = (SHADOW_REACH * scale).round() as i32;
    let limit = Rectangle::new(
        Point::from((-reach, -reach)),
        Size::from((window.w + 2 * reach, window.h + 2 * reach)),
    );
    let bounds = elements
        .iter()
        .map(|e| e.geometry(scale.into()))
        .fold(Rectangle::from_size(window), |acc, g| acc.merge(g))
        .intersection(limit)?;

    let dims = bounds.size.to_logical(1).to_buffer(1, Transform::Normal);
    let mut texture = match reuse {
        Some(look) if look.size == bounds.size => look.texture,
        _ => {
            let tex = Offscreen::<GlesTexture>::create_buffer(glow, Fourcc::Abgr8888, dims)
                .inspect_err(|err| tracing::warn!(?err, "Failed to create a window look"))
                .ok()?;
            TextureRenderBuffer::from_texture(glow, tex, 1, Transform::Normal, None)
        }
    };
    texture
        .render()
        .draw::<_, GlesError>(|tex| {
            let mut target = glow.bind(tex)?;
            let mut frame = glow.render(&mut target, bounds.size, Transform::Normal)?;
            let full = [Rectangle::from_size(bounds.size)];
            frame.clear(Color32F::from([0.0, 0.0, 0.0, 0.0]), &full)?;
            for element in elements.iter().rev() {
                let mut dst = element.geometry(scale.into());
                dst.loc -= bounds.loc;
                RenderElement::<GlowRenderer>::draw(
                    element,
                    &mut frame,
                    element.src(),
                    dst,
                    &full,
                    &[],
                    None,
                )?;
            }
            drop(frame);
            Ok(vec![Rectangle::from_size(dims)])
        })
        .inspect_err(|err| tracing::warn!(?err, "Failed to draw a window look"))
        .ok()?;
    Some(Look {
        texture,
        size: bounds.size,
        offset: bounds.loc,
        window,
        scale,
    })
}

/// The element drawing `look` with the window at `pose`; `None` when it is invisible.
pub fn element<R>(
    renderer: &R,
    look: &Look,
    pose: Pose,
    commit: CommitCounter,
) -> Option<CosmicMappedRenderElement<R>>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
{
    if pose.alpha <= 0.0 || look.window.w <= 0 {
        return None;
    }
    let scale = look.scale;
    let s = pose.rect.size.w * scale / look.window.w as f64;
    let at = pose.rect.loc.to_physical(scale)
        + Point::from((look.offset.x as f64 * s, look.offset.y as f64 * s));
    let size = Size::<f64, Logical>::from((
        look.size.w as f64 * s / scale,
        look.size.h as f64 * s / scale,
    ));
    let inner = TextureRenderElement::from_texture_render_buffer(
        at,
        &look.texture,
        Some(pose.alpha),
        Some(Rectangle::from_size(Size::from((
            look.size.w as f64,
            look.size.h as f64,
        )))),
        Some(size.to_i32_round()),
        Kind::Unspecified,
    );
    let program = (pose.settled < 1.0).then(|| shader(renderer)).flatten();
    let Some(program) = program else {
        return Some(CosmicMappedRenderElement::WindowSnapshot(inner));
    };
    let (w, h) = (look.size.w as f32, look.size.h as f32);
    let uniforms = vec![
        Uniform::new("progress", pose.settled),
        Uniform::new("size", (w, h)),
    ];
    Some(CosmicMappedRenderElement::WindowEffect(
        WindowEffectElement {
            inner,
            program,
            uniforms,
            commit,
        },
    ))
}

fn shader<R: AsGlowRenderer>(renderer: &R) -> Option<GlesTexProgram> {
    let gles: &GlesRenderer = renderer.glow_renderer().borrow();
    thread_user_data(gles)
        .get::<WindowEffectShader>()
        .map(|s| s.0.clone())
}

/// A window look drawn through the settle blur; it redraws every frame it changes.
#[derive(Debug)]
pub struct WindowEffectElement {
    inner: TextureRenderElement<GlesTexture>,
    program: GlesTexProgram,
    uniforms: Vec<Uniform<'static>>,
    commit: CommitCounter,
}

impl Element for WindowEffectElement {
    fn id(&self) -> &Id {
        self.inner.id()
    }

    fn current_commit(&self) -> CommitCounter {
        self.commit
    }

    fn src(&self) -> Rectangle<f64, Buffer> {
        self.inner.src()
    }

    fn geometry(&self, scale: Scale<f64>) -> Rectangle<i32, Physical> {
        self.inner.geometry(scale)
    }

    fn location(&self, scale: Scale<f64>) -> Point<i32, Physical> {
        self.inner.location(scale)
    }

    fn transform(&self) -> Transform {
        self.inner.transform()
    }

    fn damage_since(
        &self,
        scale: Scale<f64>,
        commit: Option<CommitCounter>,
    ) -> DamageSet<i32, Physical> {
        if commit == Some(self.commit) {
            return DamageSet::default();
        }
        DamageSet::from_slice(&[Rectangle::from_size(self.geometry(scale).size)])
    }

    fn opaque_regions(&self, _scale: Scale<f64>) -> OpaqueRegions<i32, Physical> {
        OpaqueRegions::default()
    }

    fn alpha(&self) -> f32 {
        self.inner.alpha()
    }

    fn kind(&self) -> Kind {
        Kind::Unspecified
    }
}

impl RenderElement<GlowRenderer> for WindowEffectElement {
    fn draw(
        &self,
        frame: &mut GlowFrame<'_, '_>,
        src: Rectangle<f64, Buffer>,
        dst: Rectangle<i32, Physical>,
        damage: &[Rectangle<i32, Physical>],
        opaque_regions: &[Rectangle<i32, Physical>],
        cache: Option<&smithay::utils::user_data::UserDataMap>,
    ) -> Result<(), GlesError> {
        BorrowMut::<GlesFrame>::borrow_mut(frame)
            .override_default_tex_program(self.program.clone(), self.uniforms.clone());
        let result = RenderElement::<GlowRenderer>::draw(
            &self.inner,
            frame,
            src,
            dst,
            damage,
            opaque_regions,
            cache,
        );
        BorrowMut::<GlesFrame>::borrow_mut(frame).clear_tex_program_override();
        result
    }

    fn underlying_storage(&self, _renderer: &mut GlowRenderer) -> Option<UnderlyingStorage<'_>> {
        None
    }
}

/// Compile the shader; a renderer without it draws plain looks.
pub fn compile(renderer: &mut GlesRenderer) -> Result<GlesTexProgram, GlesError> {
    use smithay::backend::renderer::gles::{UniformName, UniformType};
    renderer.compile_custom_texture_shader(
        SHADER,
        &[
            UniformName::new("progress", UniformType::_1f),
            UniformName::new("size", UniformType::_2f),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::{
            kms::KmsState,
            render::{IndicatorShader, RendererRef},
        },
        state::BackendData,
    };
    use smithay::backend::renderer::{ExportMem, element::Id};

    /// A closing window's look on the renderer a machine without a GPU draws it with. It
    /// once ended the compositor at every window close: that renderer had no shaders.
    #[test]
    #[ignore = "requires Mesa's software EGL device (llvmpipe)"]
    fn gles_a_closing_window_look_draws_on_the_software_renderer() -> anyhow::Result<()> {
        let mut backend = BackendData::Test(crate::backend::kms::software_renderer()?);
        let BackendData::Test(software) = &mut backend else {
            unreachable!()
        };
        let window = Size::<i32, Physical>::from((120, 80));
        let key = Id::new();
        let outline = |glow: &mut GlowRenderer| {
            vec![CosmicMappedRenderElement::FocusIndicator(
                IndicatorShader::element(
                    &*glow,
                    key.clone(),
                    Rectangle::from_size((120, 80).into()),
                    2,
                    [8; 4],
                    1.0,
                    1.0,
                    [1.0, 0.0, 0.0],
                ),
            )]
        };

        assert!(
            draw(software, window, 1.0, None, outline).is_none(),
            "without shaders the effect is skipped"
        );

        // As the close effect gets it with no GPU.
        let no_gpu = |_: &mut KmsState| None::<smithay::backend::drm::DrmNode>;
        let renderer = backend.offscreen_renderer(no_gpu);
        let RendererRef::Glow(glow) = renderer.map_err(|err| anyhow::anyhow!("{err}"))? else {
            unreachable!()
        };
        let mut look = draw(glow, window, 1.0, None, outline).expect("a look with shaders");
        let mut drawn = 0;
        look.texture
            .render()
            .draw::<_, GlesError>(|tex| {
                let size = look.size.to_logical(1).to_buffer(1, Transform::Normal);
                let mapping =
                    glow.copy_texture(tex, Rectangle::from_size(size), Fourcc::Abgr8888)?;
                let bytes = glow.map_texture(&mapping)?;
                drawn = bytes.chunks_exact(4).filter(|px| px[3] > 0).count();
                Ok(Vec::new())
            })
            .map_err(anyhow::Error::from)?;
        assert!(drawn > 0, "the outline is in the look");
        Ok(())
    }
}
