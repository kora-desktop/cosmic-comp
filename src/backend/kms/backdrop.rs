// SPDX-License-Identifier: GPL-3.0-only

//! What covers a starting session until its own content is ready to be seen.

use std::os::fd::OwnedFd;
use std::sync::Arc;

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
