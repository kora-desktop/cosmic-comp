// SPDX-License-Identifier: GPL-3.0-only

//! What covers a starting session until its own content is ready to be seen.

use std::io::BufReader;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use cosmic_config::{Config, ConfigGet as _};
use image::imageops::FilterType;
use smithay::backend::allocator::dmabuf::{Dmabuf, DmabufFlags};
use smithay::backend::allocator::{Fourcc, Modifier};
use smithay::backend::renderer::{ImportDma, ImportMem};
use tracing::warn;

use crate::dbus::workspaces;
use crate::shell::ground::Pixels;

/// The longest the first frame waits for the machine's wallpaper, for all screens together.
const DISK_WAIT: Duration = Duration::from_secs(2);
/// Room for a picture of 11500 by 11500.
const MAX_DECODED: u64 = 512 << 20;

#[derive(Debug, Clone)]
pub enum Backdrop {
    /// The last frame of the session before.
    Frame(Dmabuf),
    /// The wallpaper this session opens on, for a frame the GPU does not take.
    Picture(Arc<Vec<u8>>, Pixels, Origin),
    /// Nothing, for as long as nobody knows which wallpaper is the right one.
    Black,
}

/// Who gave the picture a session opens on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Registry,
    Disk,
}

/// What a session opens on whose last frame was `refused`, or that has none.
///
/// Only one that is `starting`: later, back from another VT, it has its own content
/// and may be locked. With `workspaces` the machine's wallpaper may be the wrong one,
/// and nothing is lost by asking for the right one behind black. A greeter has only that.
fn opening(
    starting: bool,
    workspaces: bool,
    refused: bool,
    size: Pixels,
    ask: impl FnOnce(Origin) -> Option<Vec<u8>>,
) -> Option<Backdrop> {
    let origin = match (starting, workspaces, refused) {
        (false, ..) | (_, false, false) => return None,
        (_, true, false) => return Some(Backdrop::Black),
        (_, true, true) => Origin::Registry,
        (_, false, true) => Origin::Disk,
    };
    match ask(origin) {
        Some(picture) => Some(Backdrop::Picture(Arc::new(picture), size, origin)),
        None => workspaces.then_some(Backdrop::Black),
    }
}

impl Backdrop {
    /// What a session opens on instead of a last frame.
    pub fn opening(starting: bool, refused: bool, size: Pixels) -> Option<Self> {
        let workspaces = workspaces::opens_on_one();
        opening(starting, workspaces, refused, size, |origin| match origin {
            Origin::Registry => workspaces::opening_wallpaper(size),
            Origin::Disk => machine_wallpaper(size),
        })
    }

    /// `frame`, or the `other` where there is none, or if this GPU `refused` it. It stays
    /// on screen while that is asked for, since nothing has been flipped yet.
    pub fn choose<R: ImportDma + ImportMem>(
        renderer: &mut R,
        frame: Option<Dmabuf>,
        other: impl FnOnce(bool) -> Option<Self>,
    ) -> Option<Self> {
        let Some(frame) = frame.map(Self::Frame) else {
            return other(false);
        };
        let Err(err) = frame.import(renderer) else {
            return Some(frame);
        };
        let other = other(true);
        warn!(
            ?err,
            wallpaper = matches!(&other, Some(Self::Picture(..))),
            "handoff: this GPU does not take the last session's frame"
        );
        other
    }

    pub fn import<R: ImportDma + ImportMem>(
        &self,
        renderer: &mut R,
    ) -> Result<R::TextureId, R::Error> {
        match self {
            Self::Frame(frame) => renderer.import_dmabuf(frame, None),
            Self::Picture(pixels, (w, h), _) => {
                let size = (w.cast_signed(), h.cast_signed()).into();
                renderer.import_memory(pixels, Fourcc::Xrgb8888, size, false)
            }
            Self::Black => {
                renderer.import_memory(&[0, 0, 0, 255], Fourcc::Xrgb8888, (1, 1).into(), false)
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
    // Opening a pipe would wait for its other end.
    let file = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
    }
    let mut reader = image::ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let whole = reader.decode()?;
    // Cropped first: a long, thin picture would grow out of memory.
    let ratio = f64::from(w) / f64::from(h);
    let (full_w, full_h) = (whole.width(), whole.height());
    let crop_w = ((f64::from(full_h) * ratio).round() as u32).clamp(1, full_w);
    let crop_h = ((f64::from(full_w) / ratio).round() as u32).clamp(1, full_h);
    let (x, y) = ((full_w - crop_w) / 2, (full_h - crop_h) / 2);
    let cropped = whole.crop_imm(x, y, crop_w, crop_h);
    let fitted = cropped.resize_exact(w, h, FilterType::Triangle).into_rgb8();
    let pixels = fitted.pixels();
    Ok(pixels.flat_map(|p| [p[2], p[1], p[0], 255]).collect())
}

/// The machine's wallpaper, read here: for a session no registry gives a picture.
fn machine_wallpaper(size: Pixels) -> Option<Vec<u8>> {
    static UNTIL: OnceLock<Instant> = OnceLock::new();
    if size.0 == 0 || size.1 == 0 {
        return None;
    }
    let until = *UNTIL.get_or_init(|| Instant::now() + DISK_WAIT);
    workspaces::in_time(until, move || {
        // A wallpaper client that keeps an entry for each theme mode ships a default for each.
        let modes = Config::system("com.system76.CosmicBackground.Dark", 1)
            .is_ok_and(|system| system.get_system_default::<Entry>("all").is_ok());
        let mode = modes.then(|| {
            Config::new("com.system76.CosmicTheme.Mode", 1)
                .and_then(|mode| mode.get("is_dark"))
                .map_or("Dark", |dark| if dark { "Dark" } else { "Light" })
        });
        let entry = machine_entry(mode, |name| Config::new(name, 1).ok())?;
        entry.source.pixels(size)
    })
}

/// What the wallpaper client shows: the user's entry for the theme's `mode`, if it has
/// modes, else the one they shared before.
fn machine_entry(mode: Option<&str>, config: impl Fn(&str) -> Option<Config>) -> Option<Entry> {
    mode.and_then(|mode| config(&format!("com.system76.CosmicBackground.{mode}")))
        .and_then(|own| own.get_local("all").ok())
        .or_else(|| config("com.system76.CosmicBackground")?.get("all").ok())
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
    fn the_machines_wallpaper_is_the_one_of_the_themes_mode() {
        let dir = std::env::temp_dir().join(format!("modes-{}", std::process::id()));
        let config = |name: &str| Config::with_custom_path(name, 1, dir.clone()).ok();
        let choose = |name: &str, blue: &str| {
            let entry = format!("(output: \"all\", source: Color(Single((0.0, 0.0, {blue}))))");
            let own = dir.join(format!("cosmic/com.system76.CosmicBackground{name}/v1"));
            std::fs::create_dir_all(&own).unwrap();
            std::fs::write(own.join("all"), entry).unwrap();
        };
        let shown = |mode| match machine_entry(mode, config)?.source {
            Source::Color(Color::Single([_, _, blue])) => Some(blue),
            _ => None,
        };
        assert_eq!(shown(Some("Dark")), None);
        choose("", "0.1");
        assert_eq!(shown(Some("Dark")), Some(0.1));
        choose(".Dark", "0.2");
        choose(".Light", "0.3");
        assert_eq!(shown(Some("Dark")), Some(0.2));
        assert_eq!(shown(Some("Light")), Some(0.3));
        // An older client does not know them.
        assert_eq!(shown(None), Some(0.1));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_with_workspaces_opens_on_the_right_wallpaper_or_on_black() {
        #[derive(Debug, PartialEq)]
        enum Opens {
            OnPicture,
            OnBlack,
            AsItWas,
        }
        use Opens::{AsItWas, OnBlack, OnPicture};
        let opens = |starting, workspaces, refused, there: bool| {
            let mut asked = None;
            let on = opening(starting, workspaces, refused, (1, 1), |origin| {
                asked = Some(origin);
                there.then(|| vec![0; 4])
            });
            let on = match on {
                Some(Backdrop::Picture(..)) => OnPicture,
                Some(Backdrop::Black) => OnBlack,
                Some(Backdrop::Frame(_)) => unreachable!(),
                None => AsItWas,
            };
            (asked, on)
        };
        let (registry, disk) = (Some(Origin::Registry), Some(Origin::Disk));
        assert_eq!(opens(true, true, true, true), (registry, OnPicture));
        // Not the machine's: the workspace may have chosen another.
        assert_eq!(opens(true, true, true, false), (registry, OnBlack));
        // No last frame: black hides nothing, and the first flip waits for nobody.
        assert_eq!(opens(true, true, false, true), (None, OnBlack));
        // A greeter has only the machine's.
        assert_eq!(opens(true, false, true, true), (disk, OnPicture));
        assert_eq!(opens(true, false, true, false), (disk, AsItWas));
        assert_eq!(opens(true, false, false, true), (None, AsItWas));
        for (workspaces, refused) in [(true, true), (true, false), (false, true)] {
            let later = opens(false, workspaces, refused, true);
            assert_eq!(later, (None, AsItWas));
        }
    }

    #[test]
    fn no_wallpaper_file_holds_the_start_up_or_fills_the_memory() {
        let dir = std::env::temp_dir().join(format!("wallpapers-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let screen = (2560, 1440);

        let pipe = dir.join("pipe");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &pipe,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR,
            0,
        )
        .unwrap();
        assert!(picture(&pipe, screen).is_err());
        assert!(picture(&dir, screen).is_err());

        // 100000 by 100000, by its header.
        let mut huge = Vec::new();
        let mut png = png::Encoder::new(&mut huge, 100_000, 100_000);
        png.set_color(png::ColorType::Rgb);
        let mut begun = png.write_header().unwrap();
        begun.write_chunk(png::chunk::IDAT, &[]).unwrap();
        drop(begun);
        let path = dir.join("huge.png");
        std::fs::write(&path, huge).unwrap();
        let refused = picture(&path, screen).unwrap_err();
        assert!(
            matches!(refused, image::ImageError::Limits(_)),
            "{refused:?}"
        );

        // Green in the middle, where the screen's shape is cut out.
        for (w, h) in [(20_000, 10), (10, 20_000)] {
            let path = dir.join("thin.png");
            let middle = |x: u32, y: u32| x.abs_diff(w / 2).max(y.abs_diff(h / 2)) < 20;
            let thin = image::RgbImage::from_fn(w, h, |x, y| {
                image::Rgb([0, if middle(x, y) { 255 } else { 0 }, 0])
            });
            thin.save(&path).unwrap();
            let shown = picture(&path, screen).unwrap();
            assert_eq!(shown.len(), 2560 * 1440 * 4);
            assert!(shown.chunks_exact(4).all(|pixel| pixel == [0, 255, 0, 255]));
        }
        std::fs::remove_dir_all(&dir).unwrap();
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
            assert!(Backdrop::choose(&mut renderer, Some(refused()), |_| None).is_none());

            let orange = [0x10, 0x80, 0xf0, 0];
            let wallpaper = |refused: bool| {
                assert!(refused);
                Some(Backdrop::Picture(
                    Arc::new(orange.repeat(8 * 4)),
                    (8, 4),
                    Origin::Disk,
                ))
            };
            let shown = Backdrop::choose(&mut renderer, Some(refused()), wallpaper).unwrap();
            let texture = shown.import(&mut renderer).unwrap();
            assert_eq!(texture.size(), (8, 4).into());
            let all = Rectangle::from_size((8, 4).into());
            let copy = renderer
                .copy_texture(&texture, all, Fourcc::Abgr8888)
                .unwrap();
            let pixels = renderer.map_texture(&copy).unwrap();
            assert!(pixels.chunks_exact(4).all(|p| p[..3] == [0xf0, 0x80, 0x10]));
        }

        let black = |refused: bool| (!refused).then_some(Backdrop::Black);
        let shown = Backdrop::choose(&mut renderer, None, black).unwrap();
        let texture = shown.import(&mut renderer).unwrap();
        let all = Rectangle::from_size((1, 1).into());
        let copy = renderer.copy_texture(&texture, all, Fourcc::Abgr8888);
        let pixels = renderer.map_texture(&copy.unwrap()).unwrap().to_vec();
        assert_eq!(pixels[..3], [0, 0, 0]);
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
