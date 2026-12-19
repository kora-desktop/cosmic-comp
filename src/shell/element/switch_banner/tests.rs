use super::*;
use icetron_p::icetron_themes::dynamic::DEFAULT_THEME_PAIR;

fn motion() -> Motion {
    Motion::from_theme(&DEFAULT_THEME_PAIR.load(true))
}

fn at(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

#[test]
fn the_name_appears_at_once_holds_780_ms_then_fades_by_900() {
    let motion = motion();
    assert_eq!(
        motion.arrival_hold,
        at(780),
        "the design's --duration-slower"
    );
    assert_eq!(motion.arrival_fade, at(120), "the design's --duration-fast");
    // Full strength in the switch's first frame: it never fades in.
    assert_eq!(arrival_opacity(at(0), &motion), Some(1.0));
    assert_eq!(arrival_opacity(at(400), &motion), Some(1.0));
    assert_eq!(arrival_opacity(at(779), &motion), Some(1.0));
    let mid = arrival_opacity(at(840), &motion).unwrap();
    // `--ease-out` covers most of the fade in its first half.
    assert!(mid > 0.0 && mid < 0.45, "half way through the fade: {mid}");
    let late = arrival_opacity(at(899), &motion).unwrap();
    assert!(late < 0.05, "{late}");
    assert_eq!(arrival_opacity(at(900), &motion), None);
    assert_eq!(arrival_opacity(at(5000), &motion), None);
}

#[test]
fn the_fade_never_brightens() {
    let motion = motion();
    let mut last = 1.0;
    for ms in 0..900 {
        let now = arrival_opacity(at(ms), &motion).unwrap();
        assert!(now <= last + f32::EPSILON, "{ms} ms: {now} after {last}");
        last = now;
    }
}

#[test]
fn reduced_motion_shows_the_name_for_900_ms_without_animating() {
    let mut motion = motion();
    motion.reduced = true;
    for ms in [0, 500, 780, 850, 899] {
        assert_eq!(arrival_opacity(at(ms), &motion), Some(1.0), "{ms} ms");
    }
    assert_eq!(arrival_opacity(at(900), &motion), None);
}

#[test]
fn the_cue_never_draws_over_the_lock_screen() {
    let motion = motion();
    assert_eq!(cue_opacity(at(100), &motion, false), Some(1.0));
    for ms in [0, 100, 840] {
        assert_eq!(cue_opacity(at(ms), &motion, true), None, "{ms} ms");
    }
}

#[test]
fn only_a_switch_into_another_workspace_is_named() {
    assert!(announces_arrival(false, Some("personal"), "driftlands"));
    assert!(
        !announces_arrival(true, Some("personal"), "driftlands"),
        "startup"
    );
    assert!(
        !announces_arrival(false, None, "personal"),
        "first workspace"
    );
    // Same workspace: a recolour or a desktop change inside it.
    assert!(!announces_arrival(false, Some("personal"), "personal"));
}

#[test]
fn the_card_not_its_shadow_is_centred() {
    let padding = Padding {
        top: 2.0,
        bottom: 30.0,
        left: 16.0,
        right: 16.0,
    };
    let size = Size::from((232, 96));
    let at = centred((1920, 1080), size, padding);
    let body = (200, 64);
    assert_eq!(at.x + padding.left as i32, (1920 - body.0) / 2);
    assert_eq!(at.y + padding.top as i32, (1080 - body.1) / 2);
}

#[test]
fn the_wash_blooms_to_a_seventh_and_recedes_by_the_end() {
    let motion = motion();
    assert_eq!(wash_opacity(0.0, &motion), 0.0);
    assert!((wash_opacity(0.35, &motion) - 0.14).abs() < 1e-4);
    assert!(wash_opacity(1.0, &motion).abs() < 1e-4);
    let peak = (0..=100)
        .map(|i| wash_opacity(i as f32 / 100.0, &motion))
        .fold(0.0, f32::max);
    assert!(peak <= 0.14 + 1e-4);
}

/// The banner drawn by tiny-skia at `scale`, BGRA, with its logical size.
fn raster(banner: &SwitchBanner, dark: bool, scale: f32) -> (tiny_skia::Pixmap, (f32, f32)) {
    let theme = CompTheme::new(std::sync::Arc::new(DEFAULT_THEME_PAIR.load(dark)), dark);
    let mode = if dark { "dark" } else { "light" };
    raster_in(banner, &theme, mode, scale)
}

fn raster_in(
    banner: &SwitchBanner,
    theme: &CompTheme,
    mode: &str,
    scale: f32,
) -> (tiny_skia::Pixmap, (f32, f32)) {
    use iced_core::{Font, Pixels, Size, mouse, renderer::Style};
    use iced_graphics::Viewport;
    use iced_runtime::{UserInterface, user_interface};
    static FONTS: std::sync::Once = std::sync::Once::new();
    FONTS.call_once(|| {
        let mut fonts = iced_graphics::text::font_system().write().unwrap();
        for data in icetron_p::icetron_themes::fonts::ALL {
            fonts.load_font(std::borrow::Cow::Borrowed(*data));
        }
    });
    let mut renderer = iced_tiny_skia::Renderer::new(Font::DEFAULT, Pixels(16.0));
    let size = {
        let mut element = banner.view(theme);
        let tree = &mut iced_core::widget::Tree::new(element.as_widget());
        let node = element.as_widget_mut().layout(
            tree,
            &renderer,
            &iced_core::layout::Limits::new(Size::ZERO, Size::INFINITE)
                .width(Length::Shrink)
                .height(Length::Shrink),
        );
        node.size()
    };
    let mut ui = UserInterface::build(
        banner.view(theme),
        size,
        user_interface::Cache::default(),
        &mut renderer,
    );
    ui.draw(
        &mut renderer,
        &iced_core::Theme::Dark,
        &Style::default(),
        mouse::Cursor::Unavailable,
    );
    let viewport = Viewport::with_physical_size(
        Size::new(
            (size.width * scale).round() as u32,
            (size.height * scale).round() as u32,
        ),
        scale,
    );
    let mut pixels =
        tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
    let mut mask = tiny_skia::Mask::new(pixels.width(), pixels.height()).unwrap();
    renderer.draw(
        &mut pixels.as_mut(),
        &mut mask,
        &viewport,
        &[iced_core::Rectangle::with_size(size)],
        Color::TRANSPARENT,
    );
    if let Some(dir) = std::env::var_os("SWITCH_BANNER_SNAPSHOT_DIR") {
        let mut png = pixels.clone();
        for pixel in png.data_mut().chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let len = banner.name.len();
        png.save_png(dir.join(format!("arrival-{mode}-{len}-{scale}x.png")))
            .unwrap();
    }
    (pixels, (size.width, size.height))
}

#[test]
fn the_card_holds_the_mark_then_the_name_at_display_size_on_neutral_glass() {
    let crimson = Color::from_rgb8(0xe9, 0x7c, 0x86);
    let banner = SwitchBanner::new(
        "ws-a",
        "Driftlands".into(),
        Some(crimson),
        Some("swords"),
        1920.0,
    );
    for dark in [true, false] {
        let theme = DEFAULT_THEME_PAIR.load(dark);
        let comp = CompTheme::new(std::sync::Arc::new(theme.clone()), dark);
        let glass = icetron_p::icetron_themes::ThemeInterface::glass_glance(&theme).into_rgba8();
        let pad = shadow_padding(&comp);
        let mode = if dark { "dark" } else { "light" };
        for scale in [1.0, 1.5] {
            let (pixels, (width, height)) = raster(&banner, dark, scale);
            let body_h = height - pad.top - pad.bottom;
            let display = comp.text_styles().role(TextRole::Display).line_height;
            assert_eq!(
                body_h,
                2.0 * comp.spacing_4() + display.max(32.0),
                "16px above and below the taller of the mark and the name"
            );
            let px = |x: f32, y: f32| {
                let p = pixels
                    .pixel((x * scale) as u32, (y * scale) as u32)
                    .unwrap()
                    .demultiply();
                // BGRA, as the compositor uploads it.
                [p.blue(), p.green(), p.red(), p.alpha()]
            };
            let near =
                |a: [u8; 4], b: [u8; 4], by: u8| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= by);
            // Inside the card, right of the name, the fill is the glass.
            let card = px(width - pad.right - 6.0, pad.top + body_h / 2.0);
            assert!(
                near(card, glass, 3),
                "card {card:?} is the glass {glass:?} in {mode} at {scale}x"
            );
            // Its corner is rounded off, so only the shadow (if anything) is there.
            let corner = px(pad.left + 1.0, pad.top + 1.0);
            assert!(
                corner[3] < glass[3],
                "the card's corners are round in {mode} at {scale}x"
            );
            // The mark is the kit's tile, filled in the workspace's colour out to where a
            // disc's edge would already have curved away.
            let left = pad.left + comp.spacing_6();
            let [r, g, b, _] = crimson.into_rgba8();
            let off = |c: [u8; 4]| {
                u32::from(c[0].abs_diff(r))
                    + u32::from(c[1].abs_diff(g))
                    + u32::from(c[2].abs_diff(b))
            };
            for (dx, dy) in [(2.0, 0.0), (2.0, -9.0), (30.0, 9.0)] {
                let tile = px(left + dx, pad.top + body_h / 2.0 + dy);
                assert!(
                    off(tile) < 24,
                    "tile {tile:?} at {dx},{dy} in {mode} at {scale}x"
                );
            }
            // The name is written after the mark and the 12px gap.
            let start = left + 32.0 + comp.spacing_3();
            let inked = ((pad.top * scale) as u32..((pad.top + body_h) * scale) as u32).any(|y| {
                ((start * scale) as u32..((width - pad.right - 8.0) * scale) as u32).any(|x| {
                    let p = pixels.pixel(x, y).unwrap().demultiply();
                    !near([p.blue(), p.green(), p.red(), p.alpha()], card, 60)
                })
            });
            assert!(inked, "the name is drawn in {mode} at {scale}x");
        }
    }
}

#[test]
fn a_long_name_ends_in_an_ellipsis_inside_the_screen() {
    let name = "A workspace with a very long name that will never fit a small screen".repeat(3);
    let banner = SwitchBanner::new("ws-b", name, None, None, 640.0);
    let (_, (width, _)) = raster(&banner, true, 1.0);
    let comp = CompTheme::new(std::sync::Arc::new(DEFAULT_THEME_PAIR.load(true)), true);
    let pad = shadow_padding(&comp);
    let card = width - pad.left - pad.right;
    assert!(
        card <= 640.0 - comp.spacing_8() + 0.5,
        "card {card} on a 640 screen"
    );
    assert!(card > 400.0, "it still uses the room it has: {card}");
}

/// The card exists so the name reads over any wallpaper: check it on black and on white.
#[test]
fn the_name_reads_on_the_card_over_a_black_or_a_white_wallpaper() {
    use icetron_p::icetron_themes::ThemeInterface;
    let luminance = |c: Color| {
        let lin = |v: f32| {
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
    };
    let over = |top: Color, under: f32| Color {
        r: top.r * top.a + under * (1.0 - top.a),
        g: top.g * top.a + under * (1.0 - top.a),
        b: top.b * top.a + under * (1.0 - top.a),
        a: 1.0,
    };
    for dark in [true, false] {
        let theme = DEFAULT_THEME_PAIR.load(dark);
        let text = luminance(theme.text_primary());
        for wallpaper in [0.0, 1.0] {
            let ground = luminance(over(theme.glass_glance(), wallpaper));
            let ratio = (text.max(ground) + 0.05) / (text.min(ground) + 0.05);
            assert!(ratio >= 3.0, "{ratio:.2}:1 in dark={dark} over {wallpaper}");
        }
    }
}

/// With `SWITCH_BANNER_SNAPSHOT_DIR` set, writes the card in each theme and the cue's
/// strength at every 60 Hz frame, for review films; `SWITCH_BANNER_THEMES` adds installed themes.
#[test]
fn review_frames() {
    let Some(dir) = std::env::var_os("SWITCH_BANNER_SNAPSHOT_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let mut themes = vec![
        (
            "dark".to_owned(),
            CompTheme::new(std::sync::Arc::new(DEFAULT_THEME_PAIR.load(true)), true),
        ),
        (
            "light".to_owned(),
            CompTheme::new(std::sync::Arc::new(DEFAULT_THEME_PAIR.load(false)), false),
        ),
    ];
    // `name:dark` or `name:light`, comma separated.
    for entry in std::env::var("SWITCH_BANNER_THEMES")
        .unwrap_or_default()
        .split(',')
    {
        if let Some((name, mode)) = entry.split_once(':') {
            let theme = CompTheme::from_file(name, mode == "dark");
            themes.push((format!("{name}-{mode}"), theme));
        }
    }
    // The design's seeded workspaces: registry accents (dark-mode hex), seeded icons.
    let marks = [
        (
            "ws-personal",
            "Personal",
            Color::from_rgb8(0xe9, 0x7c, 0x86),
        ),
        (
            "ws-driftlands",
            "Driftlands",
            Color::from_rgb8(0x45, 0xbb, 0x82),
        ),
        (
            "ws-meridian",
            "Meridian",
            Color::from_rgb8(0x92, 0xaf, 0x47),
        ),
    ];
    for (mode, theme) in &themes {
        for (id, name, accent) in marks {
            let color = theme.workspace_color(accent);
            let banner = SwitchBanner::new(id, name.into(), color, None, 1280.0);
            let (pixels, _) = raster_in(&banner, theme, mode, 1.0);
            let mut png = pixels.clone();
            for pixel in png.data_mut().chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            png.save_png(dir.join(format!("card-{mode}-{name}.png")))
                .unwrap();
        }
        let pad = shadow_padding(theme);
        std::fs::write(
            dir.join(format!("card-{mode}-padding.txt")),
            format!("{} {} {} {}\n", pad.left, pad.top, pad.right, pad.bottom),
        )
        .unwrap();
    }
    let mut curve = String::new();
    for reduced in [false, true] {
        let mut motion = motion();
        motion.reduced = reduced;
        for frame in 0..=60 {
            let ms = frame as f64 * 1000.0 / 60.0;
            let opacity = arrival_opacity(Duration::from_secs_f64(ms / 1000.0), &motion);
            curve += &format!("{reduced} {frame} {ms:.1} {}\n", opacity.unwrap_or(-1.0));
        }
    }
    std::fs::write(dir.join("curve.txt"), curve).unwrap();
}
