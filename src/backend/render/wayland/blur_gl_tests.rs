//! The blur backdrop drawn by the real shaders under a surface that fades, read back from the GPU.
//! Run with `LIBGL_ALWAYS_SOFTWARE=1 cargo test gles_ -- --ignored`.

use std::borrow::BorrowMut;

use smithay::{
    backend::{
        allocator::Fourcc,
        egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay},
        renderer::{
            Bind, ExportMem, ImportMem, Offscreen, Renderer,
            damage::OutputDamageTracker,
            element::{Id, Kind, texture::TextureRenderElement},
            gles::{GlesRenderbuffer, GlesTexture},
            glow::GlowRenderer,
        },
    },
    render_elements,
    utils::{Logical, Physical, Rectangle, Size, Transform},
};

use super::{BlurContent, BlurElement, BlurState, content_map};
use crate::backend::render::init_shaders;

const W: i32 = 64;
const H: i32 = 64;
/// The surface: a 32px square in the middle.
const AT: i32 = 16;
const SIDE: i32 = 32;

render_elements! {
    Scene<=GlowRenderer>;
    Blur=BlurElement,
    Texture=TextureRenderElement<GlesTexture>,
}

fn renderer() -> anyhow::Result<GlowRenderer> {
    // SAFETY: a fresh surfaceless context, used only on this test thread.
    let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay)? };
    let context = EGLContext::new(&display)?;
    let mut renderer = unsafe { GlowRenderer::new(context)? };
    init_shaders(renderer.borrow_mut())?;
    Ok(renderer)
}

/// Premultiplied RGBA bytes of `size`, each pixel from `pixel(x, y)`.
fn image(size: i32, pixel: impl Fn(i32, i32) -> [f32; 4]) -> Vec<u8> {
    (0..size)
        .flat_map(|y| (0..size).map(move |x| (x, y)))
        .flat_map(|(x, y)| pixel(x, y).map(|c| (c * 255.0).round() as u8))
        .collect()
}

fn texture(renderer: &mut GlowRenderer, size: i32, bytes: &[u8]) -> anyhow::Result<GlesTexture> {
    Ok(renderer.import_memory(bytes, Fourcc::Abgr8888, (size, size).into(), false)?)
}

fn place(renderer: &GlowRenderer, at: i32, texture: GlesTexture, alpha: f32) -> Scene {
    Scene::Texture(TextureRenderElement::from_static_texture(
        Id::new(),
        renderer.context_id(),
        (f64::from(at), f64::from(at)),
        texture,
        1,
        Transform::Normal,
        Some(alpha),
        None,
        None,
        None,
        Kind::Unspecified,
    ))
}

/// Draw `elements`, front first, into a fresh buffer and return its pixels row by row.
fn draw(renderer: &mut GlowRenderer, elements: &[Scene]) -> anyhow::Result<Vec<[f32; 4]>> {
    let size: Size<i32, Physical> = (W, H).into();
    let mut buffer = <GlowRenderer as Offscreen<GlesRenderbuffer>>::create_buffer(
        renderer,
        Fourcc::Abgr8888,
        (W, H).into(),
    )?;
    let mut fb = renderer.bind(&mut buffer)?;
    let mut tracker = OutputDamageTracker::new(size, 1.0, Transform::Normal);
    tracker.render_output(renderer, &mut fb, 0, elements, [0.0, 0.0, 0.0, 1.0])?;
    let mapping =
        renderer.copy_framebuffer(&fb, Rectangle::from_size((W, H).into()), Fourcc::Abgr8888)?;
    let flipped = smithay::backend::renderer::TextureMapping::flipped(&mapping);
    let bytes = renderer.map_texture(&mapping)?;
    Ok((0..H as usize)
        .flat_map(|y| {
            let y = if flipped { y } else { H as usize - 1 - y };
            (0..W as usize).map(move |x| (y * W as usize + x) * 4)
        })
        .map(|i| std::array::from_fn(|c| f32::from(bytes[i + c]) / 255.0))
        .collect())
}

/// One frame of a surface at `alpha` over the stripes, with its backdrop following its
/// `content` or, when `follow` is off, only its alpha as before.
fn frame(
    renderer: &mut GlowRenderer,
    backdrop: &GlesTexture,
    content: &GlesTexture,
    alpha: f32,
    follow: bool,
) -> anyhow::Result<Vec<[f32; 4]>> {
    let rect: Rectangle<f64, Logical> =
        Rectangle::new((f64::from(AT), f64::from(AT)).into(), (32.0, 32.0).into());
    let mut state = BlurState::default();
    let mut blur =
        BlurElement::from_state(renderer, &mut state, rect, 1.0, [0; 4], 6, alpha)?.unwrap();
    if follow {
        let view = smithay::backend::renderer::utils::SurfaceView {
            src: Rectangle::from_size((f64::from(SIDE), f64::from(SIDE)).into()),
            dst: (SIDE, SIDE).into(),
            offset: (0, 0).into(),
        };
        blur.content = Some(BlurContent {
            texture: content.clone(),
            alpha,
            map: content_map(
                rect,
                rect.loc,
                view,
                (f64::from(SIDE), f64::from(SIDE)).into(),
                false,
            )
            .unwrap(),
        });
    }
    let elements = [
        place(renderer, AT, content.clone(), alpha),
        Scene::Blur(blur),
        place(renderer, 0, backdrop.clone(), 1.0),
    ];
    draw(renderer, &elements)
}

fn pixel(frame: &[[f32; 4]], x: i32, y: i32) -> [f32; 4] {
    frame[(y * W + x) as usize]
}

/// A card opening drew its frosted backdrop at the card's own alpha under content drawn at
/// that alpha too, so mid-fade the blur showed through more than the card did: the blur
/// arrived first. Faded as one picture, every pixel is the screen behind and the settled
/// card mixed at the card's alpha, at every step of the fade and wherever the card's own
/// glass is clear, tinted or solid.
#[test]
#[ignore = "requires surfaceless EGL (Mesa llvmpipe or a GPU driver)"]
fn gles_the_backdrop_fades_with_its_surface_as_one_picture() -> anyhow::Result<()> {
    let mut renderer = renderer()?;
    // Fine stripes, so a blurred backdrop is plainly told from a sharp one.
    let stripes = image(W, |x, _| {
        let v = if (x / 2) % 2 == 0 { 0.9 } else { 0.1 };
        [v, v * 0.5, 1.0 - v, 1.0]
    });
    let backdrop = texture(&mut renderer, W, &stripes)?;
    // The card's glass: clear in the top third, a light tint in the middle, solid below.
    let glass = image(SIDE, |_, y| {
        let coverage = match y * 3 / SIDE {
            0 => 0.0,
            1 => 0.6,
            _ => 1.0,
        };
        [coverage * 0.8, coverage * 0.8, coverage * 0.9, coverage]
    });
    let content = texture(&mut renderer, SIDE, &glass)?;

    let behind = frame(&mut renderer, &backdrop, &content, 0.0, true)?;
    let settled = frame(&mut renderer, &backdrop, &content, 1.0, true)?;
    let before = frame(&mut renderer, &backdrop, &content, 1.0, false)?;
    for y in 0..H {
        for x in 0..W {
            let (a, b) = (pixel(&settled, x, y), pixel(&before, x, y));
            assert!(
                (0..3).all(|c| (a[c] - b[c]).abs() <= 1.5 / 255.0),
                "a settled card looks as it did at ({x}, {y}): {a:?} against {b:?}"
            );
        }
    }

    // Inside the card, away from its edges and the bands' edges.
    let probes = [(AT + 16, AT + 4), (AT + 16, AT + 16), (AT + 16, AT + 28)];
    let mut lead = 0.0f32;
    for alpha in [0.1, 0.25, 0.5, 0.75, 0.9] {
        let now = frame(&mut renderer, &backdrop, &content, alpha, true)?;
        let old = frame(&mut renderer, &backdrop, &content, alpha, false)?;
        for (x, y) in probes {
            for dx in 0..4 {
                let (x, y) = (x + dx, y);
                let (behind, settled) = (pixel(&behind, x, y), pixel(&settled, x, y));
                let want: [f32; 3] =
                    std::array::from_fn(|c| behind[c] * (1.0 - alpha) + settled[c] * alpha);
                let got = pixel(&now, x, y);
                assert!(
                    (0..3).all(|c| (got[c] - want[c]).abs() <= 3.0 / 255.0),
                    "at alpha {alpha}, ({x}, {y}) is {got:?}, the faded picture {want:?}"
                );
                let was = pixel(&old, x, y);
                lead = lead.max((0..3).map(|c| (was[c] - want[c]).abs()).fold(0.0, f32::max));
            }
        }
        // Outside the card the screen is untouched at every step.
        for (x, y) in [
            (4, 4),
            (AT - 3, AT + 10),
            (AT + SIDE + 2, AT + 10),
            (60, 60),
        ] {
            let (got, want) = (pixel(&now, x, y), pixel(&behind, x, y));
            assert!(
                (0..3).all(|c| (got[c] - want[c]).abs() <= 1.0 / 255.0),
                "at alpha {alpha} the backdrop spilled to ({x}, {y})"
            );
        }
    }
    assert!(
        lead > 8.0 / 255.0,
        "alpha alone must have drawn the blur ahead of the card here, or this test proves nothing"
    );
    Ok(())
}

/// The backdrop's rect is found in the surface's buffer through its crop and scale.
#[test]
fn a_rect_maps_into_the_surface_buffer() {
    let view = smithay::backend::renderer::utils::SurfaceView {
        src: Rectangle::new((10.0, 0.0).into(), (100.0, 50.0).into()),
        dst: (200, 100).into(),
        offset: (0, 0).into(),
    };
    let rect = Rectangle::new((120.0, 70.0).into(), (100.0, 50.0).into());
    let map = content_map(
        rect,
        (100.0, 50.0).into(),
        view,
        (200.0, 100.0).into(),
        false,
    )
    .unwrap();
    // 20 logical px in is 10 buffer px into the crop, which starts at 10.
    assert_eq!(map, [0.1, 0.1, 0.25, 0.25]);
    let flipped = content_map(
        rect,
        (100.0, 50.0).into(),
        view,
        (200.0, 100.0).into(),
        true,
    )
    .unwrap();
    assert_eq!(flipped, [0.1, 0.9, 0.25, -0.25]);
    assert!(content_map(rect, (0.0, 0.0).into(), view, (0.0, 100.0).into(), false).is_none());
}
