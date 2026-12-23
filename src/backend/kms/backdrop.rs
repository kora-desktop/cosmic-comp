// SPDX-License-Identifier: GPL-3.0-only

//! What covers a starting session until its own content is ready to be seen.

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cosmic_config::ConfigGet as _;
use image::imageops::FilterType;
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::renderer::{ImportDma, ImportMem};
use tracing::warn;

use crate::shell::ground::Pixels;

#[derive(Debug, Clone)]
pub enum Backdrop {
    /// The last frame of the session before.
    Frame(Dmabuf),
    /// The wallpaper this session opens on, for a frame the GPU does not take.
    Picture(Arc<Vec<u8>>, Pixels),
}

impl Backdrop {
    /// `frame`, or the `wallpaper` if this GPU cannot show it. The frame stays on
    /// screen while that is asked for, since nothing has been flipped yet.
    pub fn choose<R: ImportDma + ImportMem>(
        renderer: &mut R,
        frame: Dmabuf,
        wallpaper: impl FnOnce() -> Option<Self>,
    ) -> Option<Self> {
        let frame = Self::Frame(frame);
        let Err(err) = frame.import(renderer) else {
            return Some(frame);
        };
        let wallpaper = wallpaper();
        warn!(
            ?err,
            wallpaper = wallpaper.is_some(),
            "handoff: this GPU does not take the last session's frame"
        );
        wallpaper
    }

    pub fn import<R: ImportDma + ImportMem>(
        &self,
        renderer: &mut R,
    ) -> Result<R::TextureId, R::Error> {
        match self {
            Self::Frame(frame) => renderer.import_dmabuf(frame, None),
            Self::Picture(pixels, (w, h)) => {
                let size = (w.cast_signed(), h.cast_signed()).into();
                renderer.import_memory(pixels, Fourcc::Xrgb8888, size, false)
            }
        }
    }
}

/// What the wallpaper client is set to show on every screen, as far as it matters here.
#[derive(Debug, serde::Deserialize)]
struct Entry {
    source: Source,
}

#[derive(Debug, serde::Deserialize)]
enum Source {
    Path(PathBuf),
    Color(Color),
}

#[derive(Debug, serde::Deserialize)]
enum Color {
    Single([f32; 3]),
    Gradient(serde::de::IgnoredAny),
}

impl Source {
    fn pixels(&self, size: Pixels) -> Option<Vec<u8>> {
        match self {
            Self::Path(path) => picture(path, size)
                .inspect_err(|err| warn!(?err, ?path, "handoff: no wallpaper to open on"))
                .ok(),
            Self::Color(Color::Single(color)) => {
                let [r, g, b] =
                    color.map(|channel| (channel.clamp(0.0, 1.0) * 255.0).round() as u8);
                Some([b, g, r, 255].repeat(size.0 as usize * size.1 as usize))
            }
            Self::Color(Color::Gradient(_)) => None,
        }
    }
}

fn picture(path: &Path, (w, h): Pixels) -> image::ImageResult<Vec<u8>> {
    let whole = image::ImageReader::open(path)?
        .with_guessed_format()?
        .decode()?;
    let fitted = whole.resize_to_fill(w, h, FilterType::Triangle).into_rgb8();
    let pixels = fitted.pixels();
    Ok(pixels.flat_map(|p| [p[2], p[1], p[0], 255]).collect())
}

/// The machine's wallpaper, read here: for a session no registry gives a picture.
pub fn machine_wallpaper(size: Pixels) -> Option<Vec<u8>> {
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    let config = cosmic_config::Config::new("com.system76.CosmicBackground", 1).ok()?;
    config.get::<Entry>("all").ok()?.source.pixels(size)
}

/// Every plane goes in: a compressed buffer keeps its compression state in planes of
/// their own, and EGL refuses it without them.
pub fn frozen_dmabuf(
    size: (i32, i32),
    format: Fourcc,
    modifier: Modifier,
    planes: Vec<(OwnedFd, u32, u32)>,
) -> Option<Dmabuf> {
    let mut builder = Dmabuf::builder(size, format, modifier, DmabufFlags::empty());
    for (fd, offset, pitch) in planes {
        builder.add_plane(fd, offset, pitch);
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::backend::allocator::{Allocator, gbm};
    use smithay::backend::drm::DrmDeviceFd;
    use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
    use smithay::backend::renderer::{ExportMem, Texture as _, gles::GlesRenderer};
    use smithay::utils::{DeviceFd, Rectangle};

    fn planes(count: usize) -> Vec<(OwnedFd, u32, u32)> {
        let fd = || std::fs::File::open("/dev/null").unwrap().into();
        [(0, 10240), (15728640, 2560), (15794176, 2560)][..count]
            .iter()
            .map(|(offset, pitch)| (fd(), *offset, *pitch))
            .collect()
    }

    /// A compressed frame went over with its first plane alone, EGL refused it, and the
    /// session opened on an empty screen.
    #[test]
    fn a_frame_goes_over_with_all_its_planes() {
        let modifier = Modifier::from(0x200000440517901);
        for count in 1..=3 {
            let format = Fourcc::Xbgr2101010;
            let frame = frozen_dmabuf((2560, 1440), format, modifier, planes(count)).unwrap();
            assert_eq!(frame.num_planes(), count);
            let offsets = [0, 15728640, 15794176];
            assert_eq!(frame.offsets().collect::<Vec<_>>(), offsets[..count]);
            let pitches = [10240, 2560, 2560];
            assert_eq!(frame.strides().collect::<Vec<_>>(), pitches[..count]);
        }
    }

    #[test]
    fn the_machines_wallpaper_fills_the_screen() {
        let path = std::env::temp_dir().join(format!("machine-{}.png", std::process::id()));
        let blue = image::RgbImage::from_pixel(30, 10, image::Rgb([1, 2, 250]));
        blue.save(&path).unwrap();
        let entry = |source: &str| {
            let text = format!(
                "(output: \"all\", source: {source}, filter_by_theme: true, \
                 rotation_frequency: 300, filter_method: Lanczos, scaling_mode: Zoom, \
                 sampling_method: Alphanumeric)"
            );
            ron::from_str::<Entry>(&text).unwrap().source
        };
        let picture = entry(&format!("Path({path:?})"));
        assert_eq!(picture.pixels((8, 4)).unwrap(), [250, 2, 1, 255].repeat(32));
        std::fs::remove_file(&path).unwrap();
        assert!(picture.pixels((8, 4)).is_none());
        let red = entry("Color(Single((1.0, 0.0, 0.0)))");
        assert_eq!(red.pixels((8, 4)).unwrap(), [0, 0, 255, 255].repeat(32));
        let gradient = entry("Color(Gradient((colors: [(1.0, 0.0, 0.0)], radius: 90.0)))");
        assert!(gradient.pixels((8, 4)).is_none());
    }

    #[test]
    #[ignore = "requires surfaceless EGL (Mesa llvmpipe or a GPU driver)"]
    fn egl_a_frame_the_gpu_refuses_gives_way_to_the_wallpaper() {
        // SAFETY: a fresh surfaceless context, used only on this test thread.
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay) }.unwrap();
        let context = EGLContext::new(&display).unwrap();
        let mut renderer = unsafe { GlesRenderer::new(context) }.unwrap();
        for count in 1..=3 {
            let refused = || {
                let modifier = Modifier::from(0x200000440517901);
                frozen_dmabuf((2560, 1440), Fourcc::Xbgr2101010, modifier, planes(count)).unwrap()
            };
            assert!(Backdrop::choose(&mut renderer, refused(), || None).is_none());

            let orange = [0x10, 0x80, 0xf0, 0];
            let wallpaper = || Some(Backdrop::Picture(Arc::new(orange.repeat(8 * 4)), (8, 4)));
            let shown = Backdrop::choose(&mut renderer, refused(), wallpaper).unwrap();
            let texture = shown.import(&mut renderer).unwrap();
            assert_eq!(texture.size(), (8, 4).into());
            let all = Rectangle::from_size((8, 4).into());
            let copy = renderer
                .copy_texture(&texture, all, Fourcc::Abgr8888)
                .unwrap();
            let pixels = renderer.map_texture(&copy).unwrap();
            assert!(pixels.chunks_exact(4).all(|p| p[..3] == [0xf0, 0x80, 0x10]));
        }
    }

    /// On the GPU whose render node `HANDOFF_RENDER_NODE` names.
    #[test]
    #[ignore = "needs a GPU that scans out compressed buffers"]
    fn egl_takes_a_compressed_frame_only_with_all_its_planes() {
        let node = std::env::var("HANDOFF_RENDER_NODE").expect("HANDOFF_RENDER_NODE");
        let file = std::fs::File::options().read(true).write(true).open(node);
        let device = DrmDeviceFd::new(DeviceFd::from(OwnedFd::from(file.unwrap())));
        let device = gbm::GbmDevice::new(device).unwrap();
        // SAFETY: a fresh context, used only on this test thread.
        let display = unsafe { EGLDisplay::new(device.clone()) }.unwrap();
        let context = EGLContext::new(&display).unwrap();
        let mut renderer = unsafe { GlesRenderer::new(context) }.unwrap();
        let flags = gbm::GbmBufferFlags::RENDERING | gbm::GbmBufferFlags::SCANOUT;
        let mut allocator = gbm::GbmAllocator::new(device, flags);
        let mut compressed = 0;
        for format in renderer.dmabuf_formats() {
            if format.code != Fourcc::Abgr2101010 {
                continue;
            }
            let Ok(buffer) = allocator.create_buffer(2560, 1440, format.code, &[format.modifier])
            else {
                continue;
            };
            let mut takes = |count: u32| {
                let plane = |i| {
                    (
                        buffer.fd().unwrap(),
                        buffer.offset(i),
                        buffer.stride_for_plane(i),
                    )
                };
                let planes = (0..count.cast_signed()).map(plane).collect();
                let (code, modifier) = (Fourcc::Xbgr2101010, format.modifier);
                let frame = frozen_dmabuf((2560, 1440), code, modifier, planes);
                Backdrop::Frame(frame.unwrap())
                    .import(&mut renderer)
                    .is_ok()
            };
            let planes = buffer.plane_count();
            println!("{:?}: {planes} planes", format.modifier);
            assert!(takes(planes), "{:?}", format.modifier);
            if planes > 1 {
                let alone = "with its first plane alone";
                assert!(!takes(1), "{:?} {alone}", format.modifier);
                compressed += 1;
            }
        }
        assert!(compressed > 0, "no compressed format to try");
    }
}
