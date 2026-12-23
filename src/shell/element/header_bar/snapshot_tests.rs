//! Raster regressions for the actual Tiny-Skia SSD widget tree.

use super::*;
use iced_core::{Color, Font, Pixels, Rectangle, Size, mouse, renderer::Style};
use iced_graphics::{Viewport, damage};
use iced_runtime::{UserInterface, user_interface};
use iced_tiny_skia::{Layer, Renderer};
use icetron_p::icetron_themes::dynamic::DEFAULT_THEME_PAIR;
use std::sync::Arc;

#[test]
fn halo_header_double_click_toggles_without_stealing_button_clicks_or_drags() {
    use iced_core::{
        Event, Point, Vector,
        widget::{Id, Operation},
    };

    #[derive(Debug, Clone, PartialEq)]
    enum Message {
        Toggle,
        Drag,
        Close,
        Menu,
    }
    #[derive(Clone, Copy)]
    enum Target {
        Title,
        Maximize,
        Close,
    }
    #[derive(Clone, Copy)]
    enum Gesture {
        Single,
        Double,
        Drag,
        DoubleThenDrag,
        Right,
    }
    #[derive(Default)]
    struct Title(Option<Rectangle>);
    impl Operation for Title {
        fn traverse(&mut self, f: &mut dyn FnMut(&mut dyn Operation)) {
            f(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
            if text == "Gesture target" {
                self.0 = Some(bounds);
            }
        }
    }

    let theme = theme();
    for maximized in [false, true] {
        for (target, gesture, expected) in [
            (Target::Title, Gesture::Single, vec![]),
            (Target::Title, Gesture::Double, vec![Message::Toggle]),
            (
                Target::Title,
                Gesture::DoubleThenDrag,
                vec![Message::Toggle],
            ),
            (Target::Title, Gesture::Drag, vec![Message::Drag]),
            // The Halo has no app menu, so a right-click sends nothing.
            (Target::Title, Gesture::Right, vec![]),
            (
                Target::Maximize,
                Gesture::Double,
                vec![Message::Toggle, Message::Toggle],
            ),
            (
                Target::Close,
                Gesture::Double,
                vec![Message::Close, Message::Close],
            ),
        ] {
            let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
            let header = header_bar()
                .theme(&theme)
                .title("Gesture target")
                .focused(true)
                .maximized(maximized)
                .on_drag(Message::Drag)
                .on_maximize(Message::Toggle)
                .on_close(Message::Close)
                .on_right_click(Message::Menu)
                .into_element();
            let size = Size::new(900.0, ssd_header_render_height(&theme) as f32);
            let mut ui = UserInterface::build(
                header,
                size,
                user_interface::Cache::default(),
                &mut renderer,
            );
            ui.draw(
                &mut renderer,
                &theme.to_iced_theme(),
                &Style::default(),
                mouse::Cursor::Unavailable,
            );
            let mut title = Title::default();
            ui.operate(&renderer, &mut title);
            let metrics = theme.halo_style();
            let (pill, _) = crate::shell::element::window::halo_backdrop_blur(
                renderer.layers(),
                metrics.pill_height(),
                size.width,
            )
            .unwrap();
            let point = match target {
                Target::Title => title.0.expect("laid-out title").center(),
                Target::Close => Point::new(
                    pill.x + pill.width - metrics.padding_horizontal - metrics.control_size * 0.5,
                    pill.center_y(),
                ),
                Target::Maximize => Point::new(
                    pill.x + pill.width
                        - metrics.padding_horizontal
                        - metrics.control_size * 1.5
                        - metrics.gap,
                    pill.center_y(),
                ),
            };
            let press = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
            let release = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
            let moved = Event::Mouse(mouse::Event::CursorMoved {
                position: point + Vector::new(10.0, 0.0),
            });
            let events = match gesture {
                Gesture::Single => vec![press, release],
                Gesture::Double => vec![press.clone(), release.clone(), press, release],
                Gesture::DoubleThenDrag => {
                    vec![press.clone(), release.clone(), press, moved, release]
                }
                Gesture::Drag => vec![press, moved, release],
                Gesture::Right => vec![
                    Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)),
                    Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)),
                ],
            };
            let mut messages = Vec::new();
            let mut cursor = mouse::Cursor::Available(point);
            for event in
                std::iter::once(Event::Mouse(mouse::Event::CursorMoved { position: point }))
                    .chain(events)
            {
                if let Event::Mouse(mouse::Event::CursorMoved { position }) = event {
                    cursor = mouse::Cursor::Available(position);
                }
                ui.update(&[event], cursor, &mut renderer, &mut messages);
            }
            assert_eq!(messages, expected, "maximized={maximized}");
        }
    }
}

#[test]
fn fill_keeps_its_glyph_and_label_in_every_state_and_emits_its_action() {
    use iced_core::{
        Event, Point,
        widget::{Id, Operation},
    };
    use icetron_p::{
        prelude::TooltipReport,
        utils::platform::{now, test_clock},
    };
    #[derive(Debug, Clone, PartialEq)]
    enum Message {
        Maximize,
        Fullscreen,
    }
    #[derive(Default)]
    struct Tooltip(Option<String>);
    impl Operation for Tooltip {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }
        fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
            if let Some(report) = state.downcast_ref::<TooltipReport>() {
                self.0 = Some(report.label.clone());
            }
        }
    }
    let _clock = test_clock::Frozen::start();
    let mut tokens = icetron_p::icetron_themes::dynamic::DynamicTheme::from_theme(&*theme());
    tokens.duration_fast = 0.0;
    let theme = CompTheme::new(Arc::new(tokens), true);
    // A Lucide theme keeps the toggle's one name; Kora's names the half (`kora_artwork`).
    let fill = crate::fl!("halo-fill-restore");
    for (maximized, fullscreen) in [(false, false), (true, false), (false, true), (true, true)] {
        let expected = fill.as_str();
        let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
        let header = header_bar()
            .theme(&theme)
            .title("Document")
            .focused(true)
            .maximized(maximized)
            .on_maximize(Message::Maximize)
            .on_fullscreen(Message::Fullscreen, fullscreen)
            .into_element();
        let size = Size::new(900.0, ssd_header_render_height(&theme) as f32);
        let mut ui = UserInterface::build(
            header,
            size,
            user_interface::Cache::default(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &theme.to_iced_theme(),
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        let metrics = theme.halo_style();
        let (pill, _) = crate::shell::element::window::halo_backdrop_blur(
            renderer.layers(),
            metrics.pill_height(),
            size.width,
        )
        .unwrap();
        let point = Point::new(
            pill.x + pill.width
                - metrics.padding_horizontal
                - 1.5 * metrics.control_size
                - metrics.gap,
            pill.center_y(),
        );
        let cursor = mouse::Cursor::Available(point);
        let mut messages = Vec::new();
        ui.update(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: point }),
                Event::Window(iced_core::window::Event::RedrawRequested(now())),
            ],
            cursor,
            &mut renderer,
            &mut messages,
        );
        test_clock::advance(std::time::Duration::from_millis(400));
        ui.update(
            &[Event::Window(iced_core::window::Event::RedrawRequested(
                now(),
            ))],
            cursor,
            &mut renderer,
            &mut messages,
        );
        ui.draw(
            &mut renderer,
            &theme.to_iced_theme(),
            &Style::default(),
            cursor,
        );
        let mut tooltip = Tooltip::default();
        ui.operate(&renderer, &mut tooltip);
        assert_eq!(
            tooltip.0.as_deref(),
            Some(expected),
            "maximized={maximized}, fullscreen={fullscreen}"
        );
        ui.update(
            &[
                Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            cursor,
            &mut renderer,
            &mut messages,
        );
        assert_eq!(messages, vec![Message::Maximize]);
    }
}

fn theme() -> CompTheme {
    let mut theme = DEFAULT_THEME_PAIR.load(true);
    theme.window_header_style = WindowHeaderStyle::Halo;
    theme.halo_style = super::design_halo_style();
    theme.radii_max = 9999.0;
    theme.glass_glance = Color::from_rgba(0.0, 0.0, 0.0, 0.76);
    theme.shadow_popover = [(8.0, 16.0, 0.102), (16.0, 32.0, 0.149), (32.0, 64.0, 0.2)]
        .map(|(y, blur_radius, a)| iced_core::Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, a),
            offset: iced_core::Vector::new(0.0, y),
            blur_radius,
            ..Default::default()
        })
        .to_vec();
    CompTheme::new(Arc::new(theme), true)
}

fn layout(
    theme: &CompTheme,
    width: f32,
    title: &str,
    scale: f32,
) -> (Renderer, Viewport, user_interface::Cache) {
    layout_with(theme, width, title, scale, |header| header)
}

/// [`layout`] with the header adjusted before it is built.
fn layout_with(
    theme: &CompTheme,
    width: f32,
    title: &str,
    scale: f32,
    configure: impl for<'a> FnOnce(HeaderBar<'a, ()>) -> HeaderBar<'a, ()>,
) -> (Renderer, Viewport, user_interface::Cache) {
    render(theme, width, scale, |header| {
        configure(files(header.title(title)))
    })
}

/// The Files window [`layout_with`] draws: every control the header has.
fn files(header: HeaderBar<'_, ()>) -> HeaderBar<'_, ()> {
    header
        .app_name("Files")
        .focused(true)
        .on_close(())
        .on_minimize(())
        .on_maximize(())
        .captures(false)
        .quick_settings(hidden_files(false))
        .on_fullscreen((), false)
        .on_new_window(())
}

/// Build, update and draw an arbitrary header in a `width`-wide window.
fn render(
    theme: &CompTheme,
    width: f32,
    scale: f32,
    build: impl for<'a> FnOnce(HeaderBar<'a, ()>) -> HeaderBar<'a, ()>,
) -> (Renderer, Viewport, user_interface::Cache) {
    static FONTS: std::sync::Once = std::sync::Once::new();
    FONTS.call_once(|| {
        let mut fonts = iced_graphics::text::font_system().write().unwrap();
        for data in icetron_p::icetron_themes::fonts::ALL {
            fonts.load_font(std::borrow::Cow::Borrowed(*data));
        }
    });
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    let element = build(header_bar().theme(theme)).into_element();
    let size = Size::new(width, ssd_header_render_height(theme) as f32);
    let mut ui = UserInterface::build(
        element,
        size,
        user_interface::Cache::default(),
        &mut renderer,
    );
    let mut messages = Vec::new();
    ui.update(
        &[iced_core::Event::Window(
            iced_core::window::Event::RedrawRequested(iced_core::time::Instant::now()),
        )],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut messages,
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
    // Renderer text items hold weak paragraph references into the widget tree.
    (renderer, viewport, ui.into_cache())
}

fn draw(
    renderer: &mut Renderer,
    viewport: &Viewport,
    pixels: &mut tiny_skia::Pixmap,
    damage: &[Rectangle],
) {
    let mut mask = tiny_skia::Mask::new(pixels.width(), pixels.height()).unwrap();
    renderer.draw(
        &mut pixels.as_mut(),
        &mut mask,
        viewport,
        damage,
        Color::TRANSPARENT,
    );
}

#[test]
fn halo_partial_repaint_matches_fresh_frame() {
    let theme = theme();
    let (mut old, viewport, _old_cache) = layout(&theme, 1024.0, "A longer Explorer title", 1.5);
    let mut pixels =
        tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
    let full = [Rectangle::with_size(viewport.logical_size())];
    draw(&mut old, &viewport, &mut pixels, &full);
    let (mut current, _, _current_cache) = layout(&theme, 1024.0, "Files", 1.5);
    let damage = damage::group(
        damage::diff(
            old.layers(),
            current.layers(),
            |layer| vec![layer.bounds],
            Layer::damage,
        ),
        full[0],
    );
    draw(&mut current, &viewport, &mut pixels, &damage);
    let mut fresh = tiny_skia::Pixmap::new(pixels.width(), pixels.height()).unwrap();
    draw(&mut current, &viewport, &mut fresh, &full);
    if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        pixels.save_png(dir.join("halo-partial.png")).unwrap();
        fresh.save_png(dir.join("halo-fresh.png")).unwrap();
    }
    let different = pixels
        .data()
        .iter()
        .zip(fresh.data())
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(
        different, 0,
        "partial repaint must not leave shadow remnants"
    );
}

fn glyph_tints(renderer: &mut Renderer) -> Vec<Color> {
    renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.images)
        .filter_map(|image| match image {
            iced_graphics::Image::Vector { svg, .. } => svg.color,
            _ => None,
        })
        .collect()
}

#[test]
fn halo_controls_stay_neutral_when_the_workspace_accent_changes() {
    let mut theme = theme();
    let accent = Color::from_rgb(0.18, 0.62, 0.91);
    theme.workspace_accent = Some(accent);
    let (mut renderer, viewport, _cache) = layout(&theme, 1024.0, "Explorer", 1.0);
    let glyphs = glyph_tints(&mut renderer);
    assert_eq!(
        glyphs.len(),
        9,
        "app mark, screenshot, record, hidden files, new, minimize, fill, fullscreen, close"
    );
    for (index, color) in glyphs.into_iter().enumerate() {
        assert_eq!(
            color,
            if index == 0 {
                theme.halo_accent()
            } else {
                theme.text_secondary()
            },
            "every icon but the app mark rests in `--color-text-secondary`"
        );
    }
    if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR") {
        save(&mut renderer, &viewport, &dir, "halo-controls.png");
    }
}

fn save(
    renderer: &mut Renderer,
    viewport: &Viewport,
    dir: &std::ffi::OsStr,
    name: &str,
) -> tiny_skia::Pixmap {
    let mut pixels =
        tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
    draw(
        renderer,
        viewport,
        &mut pixels,
        &[Rectangle::with_size(viewport.logical_size())],
    );
    let mut png = pixels.clone();
    // tiny-skia draws BGRA for the compositor; PNG wants RGBA.
    for pixel in png.data_mut().chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    png.save_png(dir.join(name)).unwrap();
    pixels
}

#[test]
fn halo_record_glyph_turns_destructive_while_recording() {
    let theme = theme();
    let (mut renderer, _viewport, _cache) =
        layout_with(&theme, 1024.0, "Explorer", 1.0, |header| {
            header.captures(true)
        });
    let glyphs = glyph_tints(&mut renderer);
    assert_eq!(glyphs.len(), 9, "the dot is a quad, not a tenth glyph");
    for (index, color) in glyphs.into_iter().enumerate() {
        assert_eq!(
            color,
            match index {
                0 => theme.halo_accent(),
                2 => theme.feedback_error_primary(),
                _ => theme.text_secondary(),
            },
            "only the active Record glyph wears the destructive colour"
        );
    }
}

/// An On quick setting is pressed, not tinted: the primary glyph on the neutral plate.
#[test]
fn a_quick_setting_that_is_on_is_pressed_not_tinted() {
    let theme = theme();
    for (on, tint) in [
        (false, theme.text_secondary()),
        (true, theme.text_primary()),
    ] {
        let (mut renderer, _viewport, _cache) =
            layout_with(&theme, 1024.0, "Explorer", 1.0, |header| {
                header.quick_settings(hidden_files(on))
            });
        let glyphs = glyph_tints(&mut renderer);
        assert_eq!(glyphs.len(), 9, "on={on}");
        assert_eq!(glyphs[3], tint, "on={on}");
    }
}

#[test]
fn the_app_name_leads_and_the_window_title_follows_as_the_selection() {
    let theme = theme();
    let (mut same, _, _same_cache) = layout(&theme, 1024.0, "Files", 1.0);
    let (name, selection) = identity(&mut same, &theme);
    assert_eq!(name.expect("the name").source, "Files");
    assert!(
        selection.is_none(),
        "a title equal to the name is redundant"
    );

    let (mut different, _, _different_cache) = layout(&theme, 1024.0, "Documents", 1.0);
    let (name, selection) = identity(&mut different, &theme);
    assert_eq!(name.expect("the name").source, "Files");
    assert_eq!(selection.expect("the selection").source, "Documents");

    let (mut nameless, _, _cache) = render(&theme, 1024.0, 1.0, |header| {
        header.title("Documents").focused(true).on_close(())
    });
    let (name, selection) = identity(&mut nameless, &theme);
    assert_eq!(name.expect("the title").source, "Documents");
    assert!(selection.is_none());
}

/// The design lines the name and the window title up on one baseline
/// (`align-items: baseline`); centring their boxes left them a pixel apart.
#[test]
fn the_name_and_the_window_title_share_a_baseline() {
    let theme = theme();
    let (mut renderer, _, _cache) = layout(&theme, 1024.0, "Documents", 1.0);
    let baselines: Vec<(Color, f32)> = renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.text)
        .flat_map(|item| item.as_slice())
        .filter_map(|text| {
            let iced_graphics::text::Text::Paragraph {
                paragraph,
                position,
                color,
                ..
            } = text
            else {
                return None;
            };
            let paragraph = paragraph.upgrade()?;
            let line = paragraph.buffer().layout_runs().next()?;
            Some((*color, position.y + line.line_y))
        })
        .collect();
    let baseline = |wanted: Color| {
        baselines
            .iter()
            .find(|(color, _)| *color == wanted)
            .map(|(_, y)| *y)
            .expect("drawn")
    };
    let name = baseline(theme.text_primary());
    let title = baseline(theme.text_secondary());
    assert!(
        (name - title).abs() < 0.01,
        "name on {name}, window title on {title}"
    );
}

#[test]
fn the_identity_uses_the_label_and_caption_roles() {
    let theme = theme();
    let (mut renderer, _, _cache) = layout(&theme, 1024.0, "Documents", 1.0);
    let sizes: Vec<(String, f32)> = renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.text)
        .flat_map(|item| item.as_slice())
        .filter_map(|text| match text {
            iced_graphics::text::Text::Paragraph { paragraph, .. } => {
                let paragraph = paragraph.upgrade()?;
                let buffer = paragraph.buffer();
                let source = buffer.lines.first()?.text().to_owned();
                Some((source, buffer.metrics().font_size))
            }
            _ => None,
        })
        .collect();
    let size = |wanted: &str| {
        sizes
            .iter()
            .find(|(source, _)| source == wanted)
            .map(|(_, size)| *size)
    };
    use icetron_p::icetron_themes::TextRole;
    assert_eq!(
        size("Files"),
        Some(theme.text_styles().role(TextRole::Label).font_size)
    );
    assert_eq!(
        size("Documents"),
        Some(theme.text_styles().role(TextRole::Caption).font_size)
    );
}

#[test]
fn halo_shadow_fades_before_the_buffer_edge() {
    let theme = theme();
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let (mut renderer, viewport, _cache) = layout(&theme, 1024.0, "Explorer", scale);
        let mut pixels =
            tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
        draw(
            &mut renderer,
            &viewport,
            &mut pixels,
            &[Rectangle::with_size(viewport.logical_size())],
        );
        let stride = pixels.width() as usize * 4;
        for row in [0, pixels.height() as usize - 1] {
            let max_alpha = pixels.data()[row * stride..(row + 1) * stride]
                .chunks_exact(4)
                .map(|pixel| pixel[3])
                .max()
                .unwrap();
            assert_eq!(
                max_alpha, 0,
                "shadow is clipped at buffer row {row}, creating a hard strip"
            );
        }
    }
}

#[test]
fn the_drawn_pill_floats_4px_above_the_window() {
    let theme = theme();
    for scale in [1.0, 1.5, 2.0] {
        let (mut renderer, _, _cache) = layout(&theme, 1024.0, "Explorer", scale);
        let (pill, radii) = super::super::window::halo_backdrop_blur(
            renderer.layers(),
            theme.halo_style().pill_height(),
            1024.0,
        )
        .expect("actual header draw must contain the blur pill");
        let above = ssd_header_render_overhang(&theme) as f32;
        assert_eq!(pill.y - above, -36.0, "{scale}x");
        assert_eq!(pill.y + pill.height - above, -4.0, "{scale}x");
        assert_eq!(pill.height, 32.0, "{scale}x");
        assert_eq!(radii, [16; 4], "round at both ends ({scale}x)");
        let (quad, _) = renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.quads)
            .find(|(quad, _)| quad.bounds == pill && quad.border.width > 0.0)
            .expect("the Halo's own border quad");
        assert_eq!(quad.border.sides, None, "a border on all four sides");
    }
    assert_eq!(
        ssd_header_height(&theme),
        0,
        "nothing is reserved in the window"
    );
}

// ---------------------------------------------------------------------------
// Identity and overflow tiers.
// ---------------------------------------------------------------------------

/// A 16x16 square, enough to stand in for a symbolic app mark.
const TEST_ICON: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><rect width="16" height="16" fill="currentColor"/></svg>"#;

const LONG: &str = "A really extremely long window title that will not fit anywhere at all";
const LONG_WORD: &str =
    "Supercalifragilisticexpialidociousandthensomemoreofitwithoutasinglespaceanywhere";
/// Han, an emoji with a variation selector and a ZWJ family, and a combining acute.
const CLUSTERS: &str = "文書編集ファイル管理 \u{2764}\u{FE0F} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} e\u{301}dite\u{301}ur de documents tre\u{300}s long";

/// What a paragraph actually put on screen.
#[derive(Debug, Clone)]
struct DrawnText {
    /// The string the widget was given.
    source: String,
    /// The part of it the glyphs cover — `None` if a cut landed inside a
    /// character, which would mean a split glyph cluster.
    drawn: Option<String>,
    /// An ellipsis glyph stood in for the rest.
    ellipsized: bool,
    color: Color,
    /// Where the glyphs stop, in the header's logical pixels.
    right: f32,
}

impl DrawnText {
    fn drawn(&self) -> &str {
        self.drawn
            .as_deref()
            .expect("text cut on a character boundary")
    }
}

/// Every paragraph the header drew, in draw order.
fn drawn_text(renderer: &mut Renderer) -> Vec<DrawnText> {
    renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.text)
        .flat_map(|item| item.as_slice())
        .filter_map(|text| {
            let iced_graphics::text::Text::Paragraph {
                paragraph,
                color,
                position,
                ..
            } = text
            else {
                return None;
            };
            let paragraph = paragraph.upgrade()?;
            let buffer = paragraph.buffer();
            let source: String = buffer
                .lines
                .iter()
                .map(|line| line.text())
                .collect::<Vec<_>>()
                .join("\n");
            let mut ellipsized = false;
            let mut covered = 0_usize;
            let mut width = 0.0_f32;
            for run in buffer.layout_runs() {
                width = width.max(run.line_w);
                for glyph in run.glyphs {
                    // The ellipsis glyph carries no source range of its own.
                    if glyph.start == glyph.end {
                        ellipsized = true;
                    } else {
                        covered = covered.max(glyph.end);
                    }
                }
            }
            let drawn = source.get(..covered).map(str::to_owned);
            Some(DrawnText {
                source,
                drawn,
                ellipsized,
                color: *color,
                right: position.x + width,
            })
        })
        .collect()
}

fn identity(renderer: &mut Renderer, theme: &CompTheme) -> (Option<DrawnText>, Option<DrawnText>) {
    let drawn = drawn_text(renderer);
    let by_color = |wanted: Color| drawn.iter().find(|text| text.color == wanted).cloned();
    (
        by_color(theme.text_primary()),
        by_color(theme.text_secondary()),
    )
}

/// The bounds of every glyph the header drew, in draw order.
fn control_icons(renderer: &mut Renderer) -> Vec<Rectangle> {
    renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.images)
        .filter_map(|image| match image {
            iced_graphics::Image::Vector { bounds, .. } => Some(*bounds),
            _ => None,
        })
        .collect()
}

fn dividers(renderer: &mut Renderer, theme: &CompTheme) -> Vec<Rectangle> {
    let metrics = theme.halo_style();
    renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.quads)
        // A hairline: the line is the left border of a quad at least a pixel wide.
        .filter(|(quad, _)| {
            quad.border.sides == Some([0.0, 0.0, 0.0, metrics.border_width])
                && quad.bounds.height == metrics.divider_height
        })
        .map(|(quad, _)| quad.bounds)
        .collect()
}

fn pill(renderer: &mut Renderer, theme: &CompTheme, width: f32) -> Rectangle {
    super::super::window::halo_backdrop_blur(
        renderer.layers(),
        theme.halo_style().pill_height(),
        width,
    )
    .expect("the drawn Halo pill")
    .0
}

fn everything<'a>(header: HeaderBar<'a, ()>) -> HeaderBar<'a, ()> {
    header
        .title(LONG)
        .app_name("Files")
        .focused(true)
        .on_close(())
        .on_minimize(())
        .on_maximize(())
        .on_commands(())
        .captures(false)
        .quick_settings(hidden_files(false))
        .on_fullscreen((), false)
        .on_new_window(())
}

#[test]
fn the_overflow_tiers_shed_what_the_design_sheds() {
    let theme = theme();
    for (width, glyphs, divider_count, case) in [
        (
            1200.0_f32,
            9,
            2,
            "tier 1: mark, 2 pins, quick setting, +, minimize, fill, fullscreen, close",
        ),
        (680.0, 9, 2, "tier 1 at its threshold"),
        (
            600.0,
            7,
            1,
            "tier 2: mark, quick setting, +, minimize, fill, fullscreen, close",
        ),
        (480.0, 7, 1, "tier 2 at its threshold"),
        (400.0, 3, 1, "tier 3: mark, ⋯, close"),
        (280.0, 3, 1, "tier 3 at its threshold"),
        (240.0, 3, 0, "tier 4: mark, ⋯, close, no dividers"),
    ] {
        let (mut renderer, viewport, _cache) = render(&theme, width, 1.0, |header| {
            everything(header).window_width(width)
        });
        assert_eq!(
            control_icons(&mut renderer).len(),
            glyphs,
            "{width}px {case}"
        );
        assert_eq!(
            dividers(&mut renderer, &theme).len(),
            divider_count,
            "{width}px {case}"
        );
        let bounds = pill(&mut renderer, &theme, width);
        assert!(
            bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
            "{width}px: the pill {bounds:?} leaves the window"
        );
        if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR") {
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("halo-tier-{width}.png"),
            );
        }
    }
    for width in [600.0_f32, 400.0, 240.0] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header).captures(true).window_width(width)
        });
        let tints = glyph_tints(&mut renderer);
        assert_eq!(
            tints
                .iter()
                .filter(|tint| **tint == theme.feedback_error_primary())
                .count(),
            1,
            "{width}px keeps the recording pin"
        );
    }
    let (mut renderer, _, _cache) = render(&theme, 1200.0, 1.0, |header| {
        everything(header).window_width(1200.0).panel(true)
    });
    assert_eq!(control_icons(&mut renderer).len(), 3);
    assert!(dividers(&mut renderer, &theme).is_empty());
}

#[test]
fn more_opens_the_commands_once_the_verbs_have_shed() {
    use iced_core::{Event, Point, mouse::Cursor};
    #[derive(Debug, Clone, PartialEq)]
    enum Message {
        Commands,
        Close,
    }
    let theme = theme();
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    let header = header_bar()
        .theme(&theme)
        .title("Files")
        .focused(true)
        .window_width(400.0)
        .on_commands(Message::Commands)
        .on_close(Message::Close)
        .into_element();
    let size = Size::new(400.0, ssd_header_render_height(&theme) as f32);
    let mut ui = UserInterface::build(
        header,
        size,
        user_interface::Cache::default(),
        &mut renderer,
    );
    ui.draw(
        &mut renderer,
        &theme.to_iced_theme(),
        &Style::default(),
        mouse::Cursor::Unavailable,
    );
    let icons = control_icons(&mut renderer);
    assert_eq!(icons.len(), 3, "mark, ⋯, close");
    let more = icons[1];
    let point = Point::new(more.center_x(), more.center_y());
    let mut messages = Vec::new();
    for event in [
        Event::Mouse(mouse::Event::CursorMoved { position: point }),
        Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
    ] {
        ui.update(
            &[event],
            Cursor::Available(point),
            &mut renderer,
            &mut messages,
        );
    }
    assert_eq!(messages, vec![Message::Commands]);
}

#[test]
fn a_lone_long_title_never_pushes_the_controls_out() {
    let theme = theme();
    let title = "Android Emulator - Pixel7_API36_1:5554";
    for width in [1200.0_f32, 604.0, 460.0, 400.0, 340.0, 302.0, 260.0] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            header
                .title(title)
                .focused(true)
                .window_width(width)
                .on_close(())
                .on_minimize(())
                .on_maximize(())
                .on_right_click(())
                .on_commands(())
                .captures(false)
                .on_fullscreen((), false)
                .on_new_window(())
        });
        let bounds = pill(&mut renderer, &theme, width);
        let icons = control_icons(&mut renderer);
        let close = icons.last().expect("the close button");
        assert!(
            close.x + close.width <= bounds.x + bounds.width,
            "{width}px: close hangs out of the pill"
        );
        let drawn = identity(&mut renderer, &theme).0.expect("the title");
        assert!(drawn.drawn().len() > 4, "{width}px left no readable name");
        assert!(drawn.ellipsized, "{width}px: 144px caps the name");
    }
}

#[test]
fn the_identity_keeps_the_design_caps() {
    let theme = theme();
    let width = 2400.0;
    let bare = {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header).title("").app_name("")
        });
        pill(&mut renderer, &theme, width).width
    };
    for (name, title) in [
        ("Files", LONG),
        (LONG, "Doc"),
        (LONG, LONG),
        (LONG_WORD, CLUSTERS),
    ] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header).title(title).app_name(name)
        });
        let extra = pill(&mut renderer, &theme, width).width - bare;
        let gap = theme.halo_style().gap;
        assert!(
            extra <= 192.0 + gap + 1.0,
            "{name:?}/{title:?}: the identity took {extra}px"
        );
        let (name_drawn, selection) = identity(&mut renderer, &theme);
        let name_drawn = name_drawn.expect("the name");
        assert_eq!(name_drawn.ellipsized, name.len() > 8, "{name:?}");
        if let Some(selection) = selection {
            assert!(
                selection.ellipsized || selection.source.len() <= 3,
                "{title:?}"
            );
            assert!(!selection.drawn().is_empty());
        }
    }
}

#[test]
fn an_unbroken_word_and_a_cluster_are_cut_on_a_character_boundary() {
    let theme = theme();
    for source in [LONG_WORD, CLUSTERS] {
        for (width, as_name) in [
            (1200.0_f32, false),
            (700.0, false),
            (400.0, true),
            (240.0, true),
        ] {
            let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
                let header = everything(header).window_width(width);
                if as_name {
                    header.title("Doc").app_name(source)
                } else {
                    header.title(source).app_name("Files")
                }
            });
            let (name, selection) = identity(&mut renderer, &theme);
            let text = if as_name { name } else { selection }.expect("the label");
            // `drawn` is `None` when the glyph coverage ends mid-character.
            let drawn = text
                .drawn
                .as_deref()
                .unwrap_or_else(|| panic!("{source:?} cut inside a character at {width}px"));
            assert!(source.starts_with(drawn), "{text:?} at {width}px");
            assert!(!drawn.is_empty(), "{text:?} at {width}px");
            if let Some(next) = source[drawn.len()..].chars().next() {
                assert!(
                    !matches!(next, '\u{0300}'..='\u{036F}' | '\u{200D}' | '\u{FE00}'..='\u{FE0F}'),
                    "{source:?} was cut before {next:?}, inside a glyph cluster, at {width}px"
                );
            }
        }
    }
}

#[test]
fn the_controls_keep_their_size_and_spacing_however_long_the_title_is() {
    let theme = theme();
    let (mut renderer, _, _cache) = render(&theme, 2400.0, 1.0, |header| {
        everything(header).title("Files").window_width(2400.0)
    });
    let roomy = pill(&mut renderer, &theme, 2400.0);
    let expected: Vec<Rectangle> = control_icons(&mut renderer).split_off(1);
    assert_eq!(expected.len(), 8);
    let expected_dividers = dividers(&mut renderer, &theme);
    assert_eq!(expected_dividers.len(), 2);
    for width in [2400.0_f32, 900.0, 700.0] {
        for title in [LONG, LONG_WORD, CLUSTERS] {
            let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
                everything(header).title(title).window_width(width)
            });
            let bounds = pill(&mut renderer, &theme, width);
            let icons = control_icons(&mut renderer).split_off(1);
            let case = format!("{width}px, {title:?}");
            assert_eq!(icons.len(), expected.len(), "a control vanished ({case})");
            for (icon, want) in icons.iter().zip(&expected) {
                assert_eq!(
                    (icon.width, icon.height),
                    (want.width, want.height),
                    "a control was shrunk ({case})"
                );
                let offset = bounds.x + bounds.width - icon.x;
                let wanted = roomy.x + roomy.width - want.x;
                assert!((offset - wanted).abs() <= 0.01, "control moved ({case})");
            }
            let drawn = dividers(&mut renderer, &theme);
            assert_eq!(drawn.len(), expected_dividers.len(), "({case})");
        }
    }
}

#[test]
fn the_tray_and_quick_settings_come_and_go_without_squeezing_anything() {
    let theme = theme();
    let width = 700.0;
    for (quick, new_window, expected) in [
        (false, false, 7),
        (true, false, 8),
        (false, true, 8),
        (true, true, 9),
    ] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            let header = header
                .title(LONG)
                .app_name("Files")
                .focused(true)
                .window_width(width)
                .on_close(())
                .on_minimize(())
                .on_maximize(())
                .captures(false)
                .on_fullscreen((), false);
            // A right-click handler never adds a control: the Halo has no app menu.
            let header = header.on_right_click(());
            let header = if quick {
                header.quick_settings(hidden_files(false))
            } else {
                header
            };
            if new_window {
                header.on_new_window(())
            } else {
                header
            }
        });
        let bounds = pill(&mut renderer, &theme, width);
        let icons = control_icons(&mut renderer);
        let case = format!("quick={quick}, new_window={new_window}");
        assert_eq!(icons.len(), expected, "{case}");
        let last = icons.last().expect("the close button");
        assert!(
            last.x + last.width <= bounds.x + bounds.width,
            "the controls hang out of the pill ({case})"
        );
    }
}

#[test]
fn an_app_icon_is_never_shrunk_to_make_room_for_the_title() {
    let theme = theme();
    let icon = || AppIcon::Svg {
        bytes: TEST_ICON,
        symbolic: true,
    };
    let (mut renderer, _, _cache) = layout_with(&theme, 2400.0, "Files", 1.0, |header| {
        header.app_icon(icon())
    });
    let mark = control_icons(&mut renderer)[0];
    assert_eq!((mark.width, mark.height), (14.0, 14.0), "a 14px mark");
    for width in [2400.0_f32, 900.0, 460.0, 400.0, 260.0] {
        let (mut renderer, _, _cache) = layout_with(&theme, width, LONG, 1.0, |header| {
            header.app_icon(icon()).window_width(width)
        });
        let icons = control_icons(&mut renderer);
        assert_eq!(
            (icons[0].width, icons[0].height),
            (mark.width, mark.height),
            "the app mark was squeezed at {width}px"
        );
        let (name, _) = identity(&mut renderer, &theme);
        assert!(!name.expect("the name").drawn().is_empty(), "{width}px");
    }
}

// iced measured an icon it could not load twice in a frame and panicked on the second.
#[test]
fn an_app_icon_that_does_not_load_still_draws_the_header() {
    let theme = theme();
    let icon = AppIcon::Image(iced_core::image::Handle::from_path(
        "/nonexistent/slack.png",
    ));
    let (mut renderer, viewport, _cache) =
        layout_with(&theme, 900.0, "Slack", 1.0, |header| header.app_icon(icon));
    let mut pixels =
        tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
    let full = [Rectangle::with_size(viewport.logical_size())];
    draw(&mut renderer, &viewport, &mut pixels, &full);
    assert!(
        pixels.pixels().iter().any(|pixel| pixel.alpha() > 0),
        "the pill is drawn"
    );
}

#[test]
fn an_absent_or_repeated_app_name_shows_the_title_alone() {
    let theme = theme();
    for name in [None, Some(""), Some(LONG)] {
        let (mut renderer, _, _cache) = render(&theme, 1200.0, 1.0, |header| {
            let header = header
                .title(LONG)
                .focused(true)
                .window_width(1200.0)
                .on_close(())
                .captures(false);
            match name {
                Some(name) => header.app_name(name),
                None => header,
            }
        });
        let (title, selection) = identity(&mut renderer, &theme);
        assert!(
            selection.is_none(),
            "{name:?} adds nothing beside the title"
        );
        assert_eq!(title.expect("the title").source, LONG, "{name:?}");
    }
}

#[test]
fn an_empty_header_still_draws_its_controls() {
    let theme = theme();
    for (width, glyphs) in [(900.0_f32, 9), (400.0, 3)] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header)
                .title("")
                .app_name("")
                .window_width(width)
        });
        // The mark is drawn even with no title: it is the route to the
        // window's commands, so it cannot depend on there being text.
        assert_eq!(control_icons(&mut renderer).len(), glyphs, "{width}px");
        assert!(drawn_text(&mut renderer).is_empty(), "{width}px");
    }
}

#[test]
fn a_window_too_narrow_for_its_own_chrome_degrades_without_panicking() {
    let theme = theme();
    for width in [300.0_f32, 200.0, 120.0, 60.0, 28.0, 4.0, 1.0] {
        for title in ["Files", LONG] {
            let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
                everything(header).title(title).window_width(width)
            });
            let case = format!("{width}px, {title:?}");
            for bounds in control_icons(&mut renderer) {
                assert!(bounds.width >= 0.0 && bounds.height >= 0.0, "{case}");
            }
            for text in drawn_text(&mut renderer) {
                assert!(text.drawn.is_some(), "{case}: {text:?}");
            }
        }
    }
}

#[test]
fn a_bar_header_is_left_alone() {
    let mut tokens = DEFAULT_THEME_PAIR.load(true);
    tokens.window_header_style = WindowHeaderStyle::Bar;
    let theme = CompTheme::new(Arc::new(tokens), true);
    let width = 400.0;
    let mut previous = None;
    for square_top in [false, true] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            header
                .title(LONG)
                .app_name("Files")
                .focused(true)
                .square_top(square_top)
                .on_close(())
                .on_minimize(())
                .on_maximize(())
        });
        // The bar's own background spans the window; no side margin appears.
        let spans_the_window = renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.quads)
            .any(|(quad, _)| quad.bounds.x == 0.0 && quad.bounds.width == width);
        assert!(spans_the_window, "square_top={square_top}");
        let title = drawn_text(&mut renderer)
            .into_iter()
            .find(|text| text.source == LONG)
            .expect("the bar title");
        let drawn = title.drawn().to_owned();
        assert!(LONG.starts_with(&drawn) && !drawn.is_empty());
        if let Some(expected) = &previous {
            assert_eq!(&drawn, expected, "the corners must not reach bar headers");
        } else {
            previous = Some(drawn);
        }
    }
}

/// End to end through the live element: a real `IcedElement` renders the Halo,
/// its painted pill comes back out of `backdrop_input_bounds`, and the band
/// beside it is left to the window behind. This is the path the compositor
/// runs on every pointer motion, stubbing nothing but the client surface.
#[test]
fn a_rendered_halo_element_hands_the_hit_test_its_painted_pill() {
    use super::super::window::{Focus, HeaderBand, halo_backdrop_blur, halo_pill_span};
    use crate::utils::iced::{CompElement, IcedElement, Program};
    use smithay::utils::{Logical, Point, Rectangle as Rect, Size as SmithaySize};

    struct Halo(String);
    impl Program for Halo {
        type Message = ();
        fn view<'a>(&'a self, theme: &'a CompTheme) -> CompElement<'a, ()> {
            everything(header_bar().theme(theme))
                .title(&self.0)
                .into_element()
        }
        fn backdrop_blur(
            &self,
            theme: &CompTheme,
            size: SmithaySize<i32, Logical>,
            layers: &[Layer],
            _: [u8; 4],
        ) -> Option<(Rectangle, [u8; 4])> {
            halo_backdrop_blur(layers, theme.halo_style().pill_height(), size.w as f32)
        }
    }

    let theme = theme();
    // The font system is global; prime it the way the raster tests do.
    let _ = render(&theme, 200.0, 1.0, |header| header);
    let event_loop = calloop::EventLoop::<crate::state::State>::try_new().unwrap();

    for width in [2400, 1280, 640] {
        let element = IcedElement::new(
            Halo(LONG.to_owned()),
            (width, ssd_header_render_height(&theme) as i32),
            event_loop.handle(),
            theme.clone(),
        );
        let bounds = element
            .backdrop_input_bounds()
            .expect("a drawn Halo reports its pill");
        let span = halo_pill_span(bounds.loc.x, bounds.size.w);
        assert!(
            span.0 > 0 && span.1 < width,
            "a {width}px window's pill {span:?} left no band to fall through"
        );
        let above = ssd_header_render_overhang(&theme) as f64;
        assert_eq!(bounds.loc.y - above, -36.0);
        assert_eq!(bounds.loc.y + bounds.size.h - above, -4.0);

        let geo = Rect::new(Point::from((0, 0)), (width, 600).into());
        let band = HeaderBand::Halo(HaloBand::new(&theme, Some(span), false));
        let hit = |x: f64, y: f64| Focus::under_geometry(geo, band, (x, y).into());
        assert_eq!(
            hit(f64::from((span.0 + span.1) / 2), -20.0),
            Some(Focus::Header)
        );
        for x in [
            0.0,
            f64::from(span.0) - 1.0,
            f64::from(span.1),
            f64::from(width - 1),
        ] {
            assert_eq!(
                hit(x, -20.0),
                None,
                "the band at {x} still blocks the window behind ({width}px)"
            );
        }
        assert_eq!(hit(-1.0, -2.0), Some(Focus::ResizeTopLeft));
        assert_eq!(hit(10.0, -2.0), Some(Focus::Header), "the bridge");
    }
}

/// The app glyph is the route to a window's commands, so it must answer a click
/// whether or not the window's own mark ever resolved.
#[test]
fn the_app_glyph_answers_a_click_with_or_without_a_resolved_mark() {
    use iced_core::{Event, Point, mouse::Cursor};

    let theme = theme();
    for icon in [
        None,
        Some(AppIcon::Svg {
            bytes: TEST_ICON,
            symbolic: true,
        }),
    ] {
        let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
        let mut header = header_bar()
            .theme(&theme)
            .title("Commands target")
            .focused(true)
            .on_close(())
            .on_commands(());
        if let Some(icon) = icon.clone() {
            header = header.app_icon(icon);
        }
        let size = Size::new(900.0, ssd_header_render_height(&theme) as f32);
        let mut ui = UserInterface::build(
            header.into_element(),
            size,
            user_interface::Cache::default(),
            &mut renderer,
        );
        ui.draw(
            &mut renderer,
            &theme.to_iced_theme(),
            &Style::default(),
            mouse::Cursor::Unavailable,
        );
        // The mark is the pill's leading glyph, whatever else it carries.
        let mark = control_icons(&mut renderer)
            .into_iter()
            .next()
            .expect("the app mark is always drawn");
        let point = Point::new(mark.center_x(), mark.center_y());
        let mut messages = Vec::new();
        for event in [
            Event::Mouse(mouse::Event::CursorMoved { position: point }),
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ] {
            ui.update(
                &[event],
                Cursor::Available(point),
                &mut renderer,
                &mut messages,
            );
        }
        assert_eq!(messages, vec![()], "resolved mark: {}", icon.is_some());
    }
}

/// The tray is whatever is pinned, in pin order — not a fixed pair.
#[test]
fn the_tray_draws_the_pins_it_is_given_in_order() {
    use crate::shell::element::header_bar::TrayEntry;

    let theme = theme();
    let entry = |icon| TrayEntry {
        icon,
        message: (),
        label: String::new(),
        on: false,
    };
    for pins in [
        vec![],
        vec![entry(icons::MINUS)],
        vec![
            entry(icons::MINUS),
            entry(icons::PLUS),
            entry(icons::CAMERA),
        ],
    ] {
        let count = pins.len();
        let (mut renderer, _, _cache) = render(&theme, 1200.0, 1.0, |header| {
            header
                .title("Files")
                .focused(true)
                .on_close(())
                .tray(pins.clone())
        });
        // The app mark, the pins, and close.
        assert_eq!(
            control_icons(&mut renderer).len(),
            count + 2,
            "{count} pins"
        );
        // The divider only exists to separate the identity from the pins.
        assert_eq!(
            dividers(&mut renderer, &theme).len(),
            usize::from(count > 0) + 1,
            "{count} pins"
        );
    }
}

/// The outline shader draws the pill's edge, so the texture must not: icetron
/// mixes its own edge from the border and the accent, and the hairline that
/// left behind streaked straight past the corner at 2x.
#[test]
fn a_compositor_outlined_pill_has_no_edge_of_its_own() {
    let theme = theme();
    let (mut renderer, viewport, _cache) = layout_with(&theme, 423.0, "Explorer", 2.0, |header| {
        header.compositor_outline(true)
    });
    let (pill, _) = super::super::window::halo_backdrop_blur(
        renderer.layers(),
        theme.halo_style().pill_height(),
        423.0,
    )
    .expect("the drawn Halo pill");
    let mut pixels =
        tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
    draw(
        &mut renderer,
        &viewport,
        &mut pixels,
        &[Rectangle::with_size(viewport.logical_size())],
    );
    let top = (pill.y * 2.0).round() as u32;
    let left = ((pill.x + 20.0) * 2.0) as u32;
    let right = ((pill.x + pill.width - 20.0) * 2.0) as u32;
    for row in top.saturating_sub(1)..=top + 2 {
        for x in left..right {
            let px = pixels.pixel(x, row).unwrap();
            assert_eq!(
                (px.red(), px.green(), px.blue()),
                (0, 0, 0),
                "the texture draws an edge at ({x}, {row})"
            );
        }
    }
}

fn halo_run(state: RunState, extra: usize) -> HaloRun {
    HaloRun {
        state,
        verb: "Search the Web — 4 sources".to_owned(),
        progress: Some(0.42),
        extra,
    }
}

/// Every `diameter` dot drawn in `color`: the chip's and the glyph's marks.
fn run_dots(renderer: &mut Renderer, diameter: f32, color: Color) -> Vec<Rectangle> {
    renderer
        .layers()
        .iter()
        .flat_map(|layer| &layer.quads)
        .filter(|(quad, background)| {
            quad.bounds.width == diameter
                && quad.bounds.height == diameter
                && *background == iced_core::Background::Color(color)
        })
        .map(|(quad, _)| quad.bounds)
        .collect()
}

#[test]
fn the_run_chip_follows_the_identity_in_its_state_colour() {
    let theme = theme();
    for (state, text) in [
        (RunState::Running, "search the web · 42% +1"),
        (RunState::Queued, "queued +1"),
        (RunState::Done, "done ✓ +1"),
    ] {
        let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
            everything(header)
                .window_width(1200.0)
                .run(Some(halo_run(state, 1)), ())
        });
        let color = run_color(state, &theme);
        let drawn = drawn_text(&mut renderer);
        let chip = drawn
            .iter()
            .find(|drawn| drawn.source == text)
            .unwrap_or_else(|| panic!("{state:?}: no {text:?} in {drawn:?}"));
        assert_eq!(chip.color, color, "{state:?}");
        assert!(!chip.ellipsized, "{state:?}: the chip never gives way");
        let dots = run_dots(&mut renderer, HALO_CHIP_DOT_PX, color);
        assert_eq!(dots.len(), 1, "{state:?}");
        let mark = control_icons(&mut renderer)[0];
        let divider = dividers(&mut renderer, &theme)[0];
        assert!(
            dots[0].x > mark.x + mark.width && dots[0].x + dots[0].width < divider.x,
            "{state:?}: the chip sits between the identity and the first divider"
        );
        assert!(
            run_dots(&mut renderer, HALO_STATUS_DOT_PX, color).is_empty(),
            "{state:?}: the glyph keeps its dot for the narrow tiers"
        );
        if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR") {
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("halo-run-{state:?}.png").to_lowercase(),
            );
        }
    }
}

#[test]
fn the_chip_sheds_its_words_then_itself_and_the_glyph_takes_the_dot() {
    let theme = theme();
    let metrics = theme.halo_style();
    let color = run_color(RunState::Running, &theme);
    for (width, words, chip_dot, glyph_dot) in [
        (600.0_f32, true, true, false),
        (400.0, false, true, true),
        (240.0, false, false, true),
    ] {
        let (mut renderer, viewport, _cache) = render(&theme, width, 1.0, |header| {
            everything(header)
                .window_width(width)
                .run(Some(halo_run(RunState::Running, 0)), ())
        });
        let texts = drawn_text(&mut renderer);
        assert_eq!(
            texts.iter().any(|drawn| drawn.color == color),
            words,
            "{width}px: the chip's words"
        );
        assert_eq!(
            run_dots(&mut renderer, HALO_CHIP_DOT_PX, color).len(),
            usize::from(chip_dot),
            "{width}px: the chip"
        );
        let status = run_dots(&mut renderer, HALO_STATUS_DOT_PX, color);
        assert_eq!(
            status.len(),
            usize::from(glyph_dot),
            "{width}px: the glyph dot"
        );
        if let Some(dot) = status.first() {
            let mark = control_icons(&mut renderer)[0];
            let glyph_x = mark.center_x() - metrics.control_size / 2.0;
            let glyph_y = mark.center_y() - metrics.control_size / 2.0;
            assert_eq!(
                (dot.x, dot.y),
                (
                    glyph_x + metrics.control_size - HALO_STATUS_DOT_PX + 1.0,
                    glyph_y - 1.0
                ),
                "{width}px: 1px outside the glyph's top-right corner"
            );
        }
        let bounds = pill(&mut renderer, &theme, width);
        assert!(
            bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
            "{width}px: the chip pushes the pill {bounds:?} out of the window"
        );
        if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR") {
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("halo-run-tier-{width}.png"),
            );
        }
    }
    let (mut renderer, _, _cache) = render(&theme, 1200.0, 1.0, |header| {
        everything(header)
            .window_width(1200.0)
            .panel(true)
            .run(Some(halo_run(RunState::Queued, 0)), ())
    });
    assert_eq!(
        run_dots(
            &mut renderer,
            HALO_STATUS_DOT_PX,
            run_color(RunState::Queued, &theme)
        )
        .len(),
        1,
        "a panel is always tier 4, and still says what it runs"
    );
}

#[test]
fn a_window_with_no_run_draws_no_run_marks() {
    let theme = theme();
    for width in [1200.0_f32, 400.0, 240.0] {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header).window_width(width)
        });
        for state in [RunState::Running, RunState::Queued, RunState::Done] {
            let color = run_color(state, &theme);
            assert!(run_dots(&mut renderer, HALO_CHIP_DOT_PX, color).is_empty());
            assert!(run_dots(&mut renderer, HALO_STATUS_DOT_PX, color).is_empty());
        }
    }
}

/// What a thread's whole first prompt looks like as a run label.
const LONG_LABEL: &str = "Person sitting at his desk on his new setup with Kora OS running on his machine and a couple other PCs on the side with headless Kora OS providing inference";

fn long_run(state: RunState) -> HaloRun {
    HaloRun {
        verb: LONG_LABEL.to_owned(),
        ..halo_run(state, 0)
    }
}

#[test]
fn a_long_run_label_gives_way_to_the_name_and_the_controls() {
    let theme = theme();
    let color = run_color(RunState::Running, &theme);
    let mut ellipsized_somewhere = false;
    for scale in [1.0_f32, 1.5, 2.0] {
        for width in [
            1600.0_f32, 1200.0, 900.0, 700.0, 680.0, 600.0, 520.0, 480.0, 400.0, 280.0, 240.0,
        ] {
            let (mut renderer, viewport, _cache) = render(&theme, width, scale, |header| {
                everything(header)
                    .window_width(width)
                    .run(Some(long_run(RunState::Running)), ())
            });
            if let Some(dir) = std::env::var_os("HALO_SNAPSHOT_DIR")
                && scale == 1.0
                && width <= 1200.0
            {
                save(
                    &mut renderer,
                    &viewport,
                    &dir,
                    &format!("halo-long-label-{width}.png"),
                );
            }
            let bounds = pill(&mut renderer, &theme, width);
            assert!(
                bounds.x >= 0.0 && bounds.x + bounds.width <= width + 0.5,
                "{width}px: the label pushes the pill {bounds:?} out of the window"
            );
            let icons = control_icons(&mut renderer);
            let drawn = drawn_text(&mut renderer);
            let name = drawn
                .iter()
                .find(|text| text.color == theme.text_primary())
                .expect("the app name");
            assert!(!name.ellipsized, "{width}px: the label squeezed the name");
            let close = icons.last().expect("the close button");
            assert!(
                close.x + close.width <= bounds.x + bounds.width,
                "{width}px: close hangs out of the pill"
            );
            let Some(chip) = drawn.iter().find(|text| text.color == color) else {
                continue;
            };
            assert!(
                chip.drawn().len() > 3,
                "{width}px: a chip with no words is a stray dot"
            );
            let first_control = icons.get(1).expect("a control after the identity");
            assert!(
                chip.right <= first_control.x,
                "{width}px: the label runs {} under the controls at {}",
                chip.right,
                first_control.x
            );
            if let Some(divider) = dividers(&mut renderer, &theme).first() {
                assert!(
                    chip.right <= divider.x,
                    "{width}px: the label crosses the divider"
                );
            }
            ellipsized_somewhere |= chip.ellipsized;
        }
    }
    assert!(ellipsized_somewhere, "no width ever had to cut the label");
}

#[test]
fn the_label_goes_before_the_name_or_the_controls_are_squeezed() {
    let theme = theme();
    let color = run_color(RunState::Running, &theme);
    let at = |width: f32| {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            everything(header)
                .app_name("Photo Editor")
                .window_width(width)
                .run(Some(long_run(RunState::Running)), ())
        });
        let icons = control_icons(&mut renderer).len();
        let drawn = drawn_text(&mut renderer);
        let name = drawn
            .iter()
            .find(|text| text.color == theme.text_primary())
            .cloned()
            .expect("the app name");
        let chip = drawn.into_iter().find(|text| text.color == color);
        let dots = run_dots(&mut renderer, HALO_CHIP_DOT_PX, color).len();
        (chip, name, icons, dots)
    };
    let (roomy, name, roomy_icons, _) = at(500.0);
    assert!(roomy.is_some_and(|chip| chip.ellipsized), "room to cut to");
    assert!(!name.ellipsized);
    // The name and every control are as they were: only the words left.
    let (tight, name, tight_icons, dots) = at(480.0);
    assert!(tight.is_none(), "the label stays at 480px");
    assert_eq!(dots, 1, "the run keeps its dot");
    assert_eq!(name.drawn(), "Photo Editor");
    assert!(!name.ellipsized);
    assert_eq!(tight_icons, roomy_icons);
}

fn integrated_theme(dark: bool) -> CompTheme {
    let mut tokens = DEFAULT_THEME_PAIR.load(dark);
    tokens.window_header_style = WindowHeaderStyle::Integrated;
    CompTheme::new(Arc::new(tokens), dark)
}

/// Over a fullscreen window the same row drops in along the output's top edge.
#[test]
fn the_integrated_header_drops_in_over_a_fullscreen_window() {
    let mut theme = integrated_theme(true);
    assert!(super::reveals_over_fullscreen(&theme));
    assert_eq!(super::fullscreen_header_offset(&theme), 0.0);
    assert_eq!(super::fullscreen_pill_bottom(&theme), 40);

    let hidden = super::fullscreen_integrated_visibility(&theme, false);
    assert!(!hidden.visible);
    assert_eq!(hidden.hidden_offset, iced_core::Vector::new(0.0, -40.0));
    assert_eq!(hidden.duration, std::time::Duration::from_millis(200));
    assert_eq!(hidden.opacity_curve, [0.4, 0.0, 0.2, 1.0]);
    assert_eq!(hidden.translation_curve, hidden.opacity_curve);

    theme.reduced_motion = true;
    let instant = super::fullscreen_integrated_visibility(&theme, true);
    assert_eq!(instant.duration, std::time::Duration::ZERO);

    let mut tokens = DEFAULT_THEME_PAIR.load(true);
    tokens.window_header_style = WindowHeaderStyle::Bar;
    let bar = CompTheme::new(Arc::new(tokens), true);
    assert!(!super::reveals_over_fullscreen(&bar));
}

/// Design #308: an opaque 40px row inside the frame, its top corners the window's,
/// a 20px glyph in the text colour and 28px controls, and no ⋯ at any width.
#[test]
fn the_integrated_header_is_one_opaque_40px_row_inside_the_frame() {
    for dark in [true, false] {
        let theme = integrated_theme(dark);
        assert_eq!(ssd_header_height(&theme), 40);
        assert_eq!(ssd_header_overhang(&theme), 0);
        assert_eq!(ssd_top_reserve(&theme), 40);
        let width = 1000.0;
        let (mut renderer, viewport, _cache) = layout_with(&theme, width, "Network", 1.0, |h| {
            h.app_name("Kora Settings").on_commands(())
        });
        let radius = theme.radius_window()[0];
        let bar = renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.quads)
            .find(|(quad, fill)| {
                *fill == iced_core::Background::Color(theme.surface_2())
                    && quad.bounds.width == width
            })
            .map(|(quad, _)| *quad)
            .expect("the surface-2 row spans the window");
        assert_eq!(bar.bounds.height, 40.0);
        assert_eq!(bar.border.color, theme.stroke_subtler());
        assert_eq!(
            bar.border.sides,
            Some([0.0, 0.0, theme.divider_thickness(), 0.0]),
            "the divider is the row's own bottom border"
        );
        assert_eq!(bar.border.radius.top_left, radius);
        assert_eq!(bar.border.radius.bottom_left, 0.0);

        let icons = control_icons(&mut renderer);
        assert_eq!(
            icons[0].width, 20.0,
            "the app glyph is --size-app-glyph-header"
        );
        let close = icons.last().unwrap();
        let metrics = header_control_metrics(&*theme);
        assert_eq!(metrics.control_size, 28.0);
        assert!(close.x + close.width <= width - theme.spacing_3() - 5.0);
        assert_eq!(glyph_tints(&mut renderer)[0], theme.text_primary());
        let (name, selection) = identity(&mut renderer, &theme);
        assert_eq!(name.unwrap().drawn(), "Kora Settings");
        assert_eq!(selection.unwrap().drawn(), "Network");

        let mode = if dark { "dark" } else { "light" };
        let pixels = match std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
            Some(dir) => save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("integrated-{mode}.png"),
            ),
            None => {
                let mut pixels =
                    tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height())
                        .unwrap();
                draw(
                    &mut renderer,
                    &viewport,
                    &mut pixels,
                    &[Rectangle::with_size(viewport.logical_size())],
                );
                pixels
            }
        };
        assert_eq!(
            pixels.pixel(0, 0).unwrap().alpha(),
            0,
            "the corner is the window's"
        );
        let fill = pixels.pixel(width as u32 / 2, 20).unwrap().demultiply();
        let surface = theme.surface_2().into_rgba8();
        // BGRA, as the compositor uploads it.
        assert_eq!(
            [fill.blue(), fill.green(), fill.red()],
            [surface[0], surface[1], surface[2]]
        );

        if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
            let mut tokens = DEFAULT_THEME_PAIR.load(dark);
            tokens.window_header_style = WindowHeaderStyle::Bar;
            let bar = CompTheme::new(Arc::new(tokens), dark);
            let (mut renderer, viewport, _cache) =
                layout_with(&bar, width, "Network", 1.0, |h| h.app_name("Kora Settings"));
            save(&mut renderer, &viewport, &dir, &format!("bar-{mode}.png"));
        }
    }
}

/// Design #308 draws the divider as the header's 0.5px `--color-os-divider`
/// bottom border over its opaque surface: the header's last device row, which
/// never lets the desktop through, at every scale.
#[test]
fn the_integrated_divider_is_one_opaque_device_row() {
    for dark in [true, false] {
        let mut tokens = DEFAULT_THEME_PAIR.load(dark);
        tokens.window_header_style = WindowHeaderStyle::Integrated;
        tokens.divider_thickness = Some(0.5);
        let theme = CompTheme::new(Arc::new(tokens), dark);
        let surface = theme.surface_2();
        let line = theme.stroke_subtler();
        let over = |c: fn(Color) -> f32| {
            ((c(line) * line.a + c(surface) * (1.0 - line.a)) * 255.0).round() as u8
        };
        // BGRA, as the compositor uploads it.
        let divider = [over(|c| c.b), over(|c| c.g), over(|c| c.r), 255];
        let bar = surface.into_rgba8();
        let bar = [bar[2], bar[1], bar[0], 255];
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let width = 1000.0;
            let (mut renderer, viewport, _cache) =
                layout_with(&theme, width, "Network", scale, |h| {
                    h.app_name("Kora Settings")
                });
            let mut pixels =
                tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height())
                    .unwrap();
            draw(
                &mut renderer,
                &viewport,
                &mut pixels,
                &[Rectangle::with_size(viewport.logical_size())],
            );
            // In the drag space, clear of the identity and the controls.
            let x = (width * 0.6 * scale) as u32;
            let at = |y: u32| {
                let px = pixels.pixel(x, y).unwrap();
                [px.red(), px.green(), px.blue(), px.alpha()]
            };
            let close = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 2);
            let bottom = (40.0 * scale) as u32 - 1;
            assert_eq!(pixels.height(), bottom + 1, "{scale}x");
            assert!(
                close(at(bottom), divider),
                "{dark} {scale}x: {:?}",
                at(bottom)
            );
            assert!(
                close(at(bottom - 1), bar),
                "{dark} {scale}x: {:?}",
                at(bottom - 1)
            );
        }
    }
}

/// WINDOW-CHROME.md's tiers: capture and Close stay at every width, Park and
/// Fill until the narrowest, which folds them behind ⋯; the rest only on wide headers.
#[test]
fn the_integrated_header_keeps_what_each_tier_keeps() {
    let theme = integrated_theme(true);
    let tier = |width: f32, recording: bool| {
        let (mut renderer, viewport, _cache) = layout_with(&theme, width, "Home", 1.0, |h| {
            h.on_commands(()).captures(recording).window_width(width)
        });
        if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("integrated-{width}.png"),
            );
        }
        let (_, selection) = identity(&mut renderer, &theme);
        (glyph_tints(&mut renderer).len(), selection.is_some())
    };
    // Glyph, capture, hidden files, new window, fullscreen, park, fill, close.
    assert_eq!(tier(900.0, false), (8, true));
    assert_eq!(tier(700.0, false), (8, true));
    // Glyph, capture, park, fill, close; the title stays while it has room.
    assert_eq!(tier(500.0, false), (5, true));
    assert_eq!(tier(360.0, false), (5, true));
    assert_eq!(
        super::integrated_tier(1200.0, true),
        4,
        "panels take the narrowest tier"
    );
}

/// The app name stands 4px from the mark's square, and a line stands 6px clear of the
/// controls on each side of the capture button.
#[test]
fn the_integrated_header_sets_its_name_and_lines_as_the_design_does() {
    let theme = integrated_theme(true);
    let drawn = |width: f32| {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |header| {
            header
                .title("Home")
                .app_name("Files")
                .focused(true)
                .window_width(width)
                .captures(false)
                .on_new_window(())
                .on_minimize(())
                .on_maximize(())
                .on_close(())
        });
        let name = renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.text)
            .flat_map(|item| item.as_slice())
            .find_map(|text| {
                let iced_graphics::text::Text::Paragraph {
                    paragraph,
                    position,
                    ..
                } = text
                else {
                    return None;
                };
                let paragraph = paragraph.upgrade()?;
                let buffer = paragraph.buffer();
                (buffer.lines.first()?.text() == "Files").then(|| {
                    let glyph = &buffer.layout_runs().next().expect("a line").glyphs[0];
                    (position.x, glyph.font_weight.0)
                })
            })
            .expect("the app name");
        let lines: Vec<f32> = renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.quads)
            .filter(|(quad, _)| {
                quad.border.sides == Some([0.0, 0.0, 0.0, theme.divider_thickness()])
                    && quad.bounds.height == theme.spacing_4()
            })
            .map(|(quad, _)| quad.bounds.x)
            .collect();
        (name, lines, control_icons(&mut renderer))
    };

    let ((name, weight), lines, icons) = drawn(1000.0);
    assert_eq!(weight, 600);
    let mark = icons[0];
    assert!(
        (name - (mark.x + mark.width + 4.0 + 4.0)).abs() < 0.01,
        "the name at {name}, the mark {mark:?}"
    );
    let [first, second] = lines[..] else {
        panic!("two lines, drew {lines:?}");
    };
    // Every button is a square around its glyph, whatever the glyph's own size.
    let capture = icons[1];
    let half = super::header_control_metrics(&*theme).control_size / 2.0;
    let (left, right) = (capture.center_x() - half, capture.center_x() + half);
    let next = icons[2].center_x() - half;
    for (what, gap) in [
        ("after the first line", left - first),
        ("before the second line", second - right),
        ("after the second line", next - second),
    ] {
        assert!((6.0..=7.0).contains(&gap), "{what}: {gap}");
    }

    let (_, lines, _) = drawn(360.0);
    assert_eq!(lines.len(), 1, "the narrowest header has no room for it");
}

/// Tab walks exactly the controls each integrated tier draws, from each breakpoint's low edge.
#[test]
fn integrated_keyboard_focus_walks_what_each_tier_draws() {
    use HaloControl::*;
    let theme = integrated_theme(true);
    for (width, panel, run, expected) in [
        (
            800.0,
            false,
            false,
            vec![
                Capture,
                QuickSetting(0),
                NewWindow,
                Fullscreen,
                Minimize,
                Maximize,
                Close,
            ],
        ),
        (
            600.0,
            false,
            true,
            vec![
                Chip,
                Capture,
                QuickSetting(0),
                NewWindow,
                Fullscreen,
                Minimize,
                Maximize,
                Close,
            ],
        ),
        (
            400.0,
            false,
            false,
            vec![Capture, Minimize, Maximize, Close],
        ),
        (
            399.0,
            false,
            true,
            vec![Chip, Capture, Minimize, Maximize, Close],
        ),
        (1200.0, true, false, vec![Capture, Close]),
    ] {
        fn build(header: HeaderBar<'_, ()>, width: f32, panel: bool) -> HeaderBar<'_, ()> {
            files(header)
                .on_commands(())
                .window_width(width)
                .panel(panel)
        }
        let header = build(header_bar().theme(&theme), width, panel);
        let header = if run {
            header.run(Some(halo_run(RunState::Running, 0)), ())
        } else {
            header
        };
        assert_eq!(header.controls(), expected, "{width}px, panel {panel}");
        // Each button is one drawn glyph; the app's passive mark is the other.
        let (mut renderer, _viewport, _cache) =
            render(&theme, width, 1.0, |h| build(h, width, panel));
        assert_eq!(
            control_icons(&mut renderer).len() - 1,
            build(header_bar().theme(&theme), width, panel)
                .controls()
                .len(),
            "{width}px, panel {panel}"
        );
    }
}

/// The glyph is passive: a click on it sends nothing.
#[test]
fn the_integrated_glyph_is_passive() {
    let theme = integrated_theme(true);
    let (mut renderer, _viewport, _cache) =
        layout_with(&theme, 1000.0, "Home", 1.0, |h| h.on_commands(()));
    let glyph = control_icons(&mut renderer)[0];
    let element = header_bar::<()>()
        .theme(&theme)
        .title("Home")
        .app_name("Files")
        .on_commands(())
        .on_close(())
        .into_element();
    let size = Size::new(1000.0, ssd_header_render_height(&theme) as f32);
    let mut ui = UserInterface::build(
        element,
        size,
        user_interface::Cache::default(),
        &mut renderer,
    );
    let at = iced_core::Point::new(glyph.center_x(), glyph.center_y());
    let mut messages = Vec::new();
    for event in [
        iced_core::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
        iced_core::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
    ] {
        ui.update(
            &[event],
            mouse::Cursor::Available(at),
            &mut renderer,
            &mut messages,
        );
    }
    assert!(messages.is_empty(), "the glyph opens no menu: {messages:?}");
}

#[test]
fn the_integrated_header_cuts_a_long_run_label_clear_of_its_controls() {
    let theme = integrated_theme(true);
    let color = run_color(RunState::Running, &theme);
    for width in [
        1600.0_f32, 900.0, 800.0, 700.0, 600.0, 500.0, 400.0, 360.0, 300.0,
    ] {
        let (mut renderer, viewport, _cache) = layout_with(&theme, width, "Home", 1.0, |h| {
            h.on_commands(())
                .captures(false)
                .window_width(width)
                .run(Some(long_run(RunState::Running)), ())
        });
        if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("integrated-long-label-{width}.png"),
            );
        }
        let icons = control_icons(&mut renderer);
        let close = icons.last().expect("the close button");
        assert!(
            close.x + close.width <= width + 0.5,
            "{width}px: close hangs out of the window"
        );
        let drawn = drawn_text(&mut renderer);
        let name = drawn
            .iter()
            .find(|text| text.color == theme.text_primary())
            .expect("the app name");
        assert!(!name.ellipsized, "{width}px: the label squeezed the name");
        let Some(chip) = drawn.iter().find(|text| text.color == color) else {
            continue;
        };
        assert!(
            chip.drawn().len() > 3,
            "{width}px: a chip with no words is a stray dot"
        );
        let first_control = icons.get(1).expect("a control after the identity");
        assert!(
            chip.right <= first_control.x,
            "{width}px: the label runs {} under the controls at {}",
            chip.right,
            first_control.x
        );
    }
}

/// What a narrow integrated header shows of a running Chat window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Shed {
    Nothing,
    TitleCut,
    WordsCut,
    WordsGone,
    TitleGone,
}

/// The window title is cut first, then the run's words; the words leave for
/// their dot before the title goes, and the dot stays at every width.
#[test]
fn the_integrated_header_cuts_the_title_and_the_run_before_it_drops_them() {
    let theme = integrated_theme(true);
    let color = run_color(RunState::Running, &theme);
    let at = |width: f32, title: &str| {
        let (mut renderer, viewport, _cache) = render(&theme, width, 1.0, |h| {
            h.title(title)
                .app_name("Chat")
                .focused(true)
                .on_close(())
                .on_minimize(())
                .on_maximize(())
                .captures(false)
                .window_width(width)
                .run(Some(halo_run(RunState::Running, 0)), ())
        });
        let (name, selection) = identity(&mut renderer, &theme);
        let words = drawn_text(&mut renderer)
            .into_iter()
            .find(|text| text.color == color);
        let dots = run_dots(&mut renderer, HALO_CHIP_DOT_PX, color).len();
        (
            renderer,
            viewport,
            name.expect("the app name"),
            selection,
            words,
            dots,
        )
    };

    if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
        for dark in [true, false] {
            let theme = integrated_theme(dark);
            for (app, title, run) in [("Chat", "#general", true), ("Edit", "notes.md", false)] {
                let (mut renderer, viewport, _cache) = render(&theme, 575.0, 1.5, |h| {
                    h.title(title)
                        .app_name(app)
                        .focused(true)
                        .on_close(())
                        .on_minimize(())
                        .on_maximize(())
                        .captures(false)
                        .window_width(575.0)
                        .run(run.then(|| halo_run(RunState::Running, 0)), ())
                });
                let mode = if dark { "dark" } else { "light" };
                let name = format!("integrated-{}-575-{mode}.png", app.to_lowercase());
                save(&mut renderer, &viewport, &dir, &name);
            }
        }
    }

    // The laptop's 575px Chat window: room for all of it.
    let (_, _, name, selection, words, dots) = at(575.0, "#general");
    assert_eq!(name.drawn(), "Chat");
    let selection = selection.expect("the channel at 575px");
    assert!(!selection.ellipsized, "{selection:?}");
    let words = words.expect("the run's words at 575px");
    assert!(!words.ellipsized, "{words:?}");
    assert_eq!(dots, 1);

    let mut seen = Vec::new();
    for tier_range in [(800.0_f32, 1000.0_f32), (600.0, 800.0), (400.0, 600.0)] {
        let mut last = Shed::Nothing;
        let mut width = tier_range.1 - 2.0;
        while width >= tier_range.0 {
            let (_, _, name, selection, words, dots) = at(width, LONG);
            assert!(!name.ellipsized, "{width}px: the name was cut");
            assert_eq!(dots, 1, "{width}px: the run lost its dot");
            let shed = match (&selection, &words) {
                (Some(selection), Some(words)) => {
                    assert!(words.drawn().len() > 3, "{width}px: {words:?}");
                    if words.ellipsized {
                        assert!(
                            selection.ellipsized,
                            "{width}px: words cut before the title"
                        );
                        Shed::WordsCut
                    } else if selection.ellipsized {
                        Shed::TitleCut
                    } else {
                        Shed::Nothing
                    }
                }
                (Some(_), None) => Shed::WordsGone,
                (None, None) => Shed::TitleGone,
                (None, Some(_)) => panic!("{width}px: the title left before the run's words"),
            };
            assert!(shed >= last, "{width}px: {shed:?} after {last:?}");
            last = shed;
            seen.push(shed);
            width -= 4.0;
        }
    }
    for shed in [Shed::TitleCut, Shed::WordsCut] {
        assert!(seen.contains(&shed), "no width ever reached {shed:?}");
    }
}

/// With no room for the run's words, the status keeps its dot beside the name.
#[test]
fn the_integrated_run_keeps_its_dot_when_its_words_have_no_room() {
    let theme = integrated_theme(true);
    let color = run_color(RunState::Running, &theme);
    let (mut renderer, viewport, _cache) = render(&theme, 400.0, 1.0, |h| {
        h.title(LONG)
            .app_name("Photo Editor")
            .focused(true)
            .on_close(())
            .on_minimize(())
            .on_maximize(())
            .captures(false)
            .window_width(400.0)
            .run(Some(long_run(RunState::Running)), ())
    });
    if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
        save(&mut renderer, &viewport, &dir, "integrated-run-dot-400.png");
    }
    let drawn = drawn_text(&mut renderer);
    assert!(drawn.iter().all(|text| text.color != color), "{drawn:?}");
    let (name, _) = identity(&mut renderer, &theme);
    assert_eq!(name.expect("the app name").drawn(), "Photo Editor");
    assert_eq!(run_dots(&mut renderer, HALO_CHIP_DOT_PX, color).len(), 1);
}

/// Kora's first-party window ids, the name each had before design #352 and the one it has now.
const FIRST_PARTY: [(&str, &str, &str); 15] = [
    ("inc.kora.Chord", "Chord", "Chat"),
    ("slate", "Edit", "Create"),
    ("inc.kora.explorer", "Explorer", "Files"),
    ("inc.kora.Discover", "Discover", "Store"),
    ("inc.kora.Intelligence", "Memory", "Remember"),
    ("kora-processes", "Activity", "Monitor"),
    ("inc.kora.Hive", "Hive", "Workspaces"),
    ("inc.kora.grid", "GameFrame", "Play"),
    ("inc.kora.mail-suite", "Mail", "Organize"),
    ("inc.kora.calendar", "Calendar", "Organize"),
    ("inc.kora.Settings", "Kora Settings", "Settings"),
    ("inc.kora.Settings.Network", "Kora Settings", "Settings"),
    ("kora-term", "Terminal", "Terminal"),
    ("inc.kora.GetStarted", "Get Started", "Get Started"),
    ("kora-get-started", "Get Started", "Get Started"),
];

/// A Kora theme with design #352's app hues: tinted tiles and a hue per identity.
fn toned_theme(dark: bool) -> CompTheme {
    let mut tokens = DEFAULT_THEME_PAIR.load(dark);
    tokens.window_header_style = WindowHeaderStyle::Integrated;
    tokens.app_icon_tint_percentage = Some(0.12);
    tokens.app_color_chord = Some(Color::from_rgb8(0x75, 0xb5, 0xfa));
    tokens.app_color_hive = Some(Color::from_rgb8(0x7b, 0xcb, 0xd0));
    CompTheme::new(Arc::new(tokens), dark)
}

/// The mark's tint, and the frame with the cache its text still points into.
fn integrated_mark(
    theme: &CompTheme,
    app_id: &str,
    name: Option<&str>,
) -> (Color, Renderer, user_interface::Cache) {
    let identity = AppIdentityId::from_app_id(app_id);
    let (mut renderer, _, cache) = render(theme, 1000.0, 1.0, |header| {
        let header = header
            .title("Home")
            .focused(true)
            .app_identity(identity)
            .app_icon(AppIcon::Svg {
                bytes: TEST_ICON,
                symbolic: true,
            })
            .on_close(());
        match name {
            Some(name) => header.app_name(name),
            None => header,
        }
    });
    (glyph_tints(&mut renderer)[0], renderer, cache)
}

/// Every window Kora ships, under its own id, an old name or a legacy id, is one identity
/// named as design #352 names it.
#[test]
fn first_party_windows_resolve_to_the_design_names() {
    for (app_id, old, new) in FIRST_PARTY {
        let app = AppIdentityId::from_app_id(app_id).unwrap_or_else(|| panic!("{app_id}"));
        assert_eq!(app.label(), new, "{app_id}");
        if old != "Calendar" && old != "Mail" {
            assert_eq!(AppIdentityId::from_app_id(old), Some(app), "{old}");
        }
    }
    for legacy in [
        "explorer",
        "chord",
        "gameframe",
        "game-frame",
        "discover",
        "memory",
    ] {
        assert!(AppIdentityId::from_app_id(legacy).is_some(), "{legacy}");
    }
}

/// Third-party ids, Kora apps without a design identity and HumainOS apps keep plain chrome.
#[test]
fn other_windows_have_no_identity() {
    for app_id in [
        "org.mozilla.firefox",
        "google-chrome",
        "steam_app_570",
        "org.gnome.Nautilus",
        "code",
        "foot",
        "com.onepassword.OnePassword",
        "explorer.exe",
        "org.telegram.desktop",
        "Zoom",
        "one.playtron.KoraCapture",
        "inc.kora.Flow",
        "chrome-one.humain.com__-humainos-chat",
        "",
    ] {
        assert_eq!(AppIdentityId::from_app_id(app_id), None, "{app_id}");
    }
}

/// Design #352's halo inks a first-party mark in its app tone and any other in the text colour.
#[test]
fn a_first_party_mark_wears_its_app_tone() {
    for dark in [true, false] {
        let theme = toned_theme(dark);
        for (app_id, _, new) in FIRST_PARTY {
            let app = AppIdentityId::from_app_id(app_id);
            let (tint, ..) = integrated_mark(&theme, app_id, Some(new));
            assert_eq!(tint, theme.app_tone(app), "{app_id}");
        }
        let (chord, ..) = integrated_mark(&theme, "inc.kora.Chord", Some("Chat"));
        assert_eq!(chord, Color::from_rgb8(0x75, 0xb5, 0xfa));
        let (other, ..) = integrated_mark(&theme, "org.mozilla.firefox", Some("Firefox"));
        assert_eq!(
            other,
            theme.text_primary(),
            "a third-party mark is unchanged"
        );
    }
}

/// A theme file from before the app hues (and HumainOS's) keeps every mark plain.
#[test]
fn a_theme_without_app_hues_keeps_marks_plain() {
    for dark in [true, false] {
        let theme = integrated_theme(dark);
        assert_eq!(theme.app_icon_tint_percentage(), None);
        let (tint, ..) = integrated_mark(&theme, "inc.kora.Chord", Some("Chat"));
        assert_eq!(tint, theme.text_primary());
    }
}

/// The desktop entry names the window; a first-party window without one takes the kit's name.
#[test]
fn the_entry_names_the_app_and_the_kit_stands_in_without_one() {
    let theme = toned_theme(true);
    let (_, mut renderer, _cache) = integrated_mark(&theme, "inc.kora.Hive", Some("Workspaces"));
    let (name, selection) = identity(&mut renderer, &theme);
    assert_eq!(name.unwrap().drawn(), "Workspaces");
    assert_eq!(selection.unwrap().drawn(), "Home");

    let (_, mut renderer, _cache) = integrated_mark(&theme, "inc.kora.Hive", None);
    let (name, selection) = identity(&mut renderer, &theme);
    assert_eq!(name.unwrap().drawn(), "Workspaces");
    assert_eq!(selection.unwrap().drawn(), "Home");

    let (_, mut renderer, _cache) = integrated_mark(&theme, "org.mozilla.firefox", None);
    let (name, selection) = identity(&mut renderer, &theme);
    assert_eq!(
        name.unwrap().drawn(),
        "Home",
        "a third-party window keeps its title"
    );
    assert!(selection.is_none());
}

/// HumainOS draws the Bar header: an identity changes nothing there.
#[test]
fn a_bar_header_ignores_the_app_identity() {
    let mut tokens = DEFAULT_THEME_PAIR.load(true);
    tokens.window_header_style = WindowHeaderStyle::Bar;
    tokens.app_icon_tint_percentage = Some(0.12);
    let theme = CompTheme::new(Arc::new(tokens), true);
    let frame = |identity| {
        let (mut renderer, viewport, _cache) = render(&theme, 800.0, 1.0, |header| {
            header
                .title("Network")
                .app_identity(identity)
                .app_icon(AppIcon::Svg {
                    bytes: TEST_ICON,
                    symbolic: true,
                })
                .focused(true)
                .on_close(())
        });
        let mut pixels =
            tiny_skia::Pixmap::new(viewport.physical_width(), viewport.physical_height()).unwrap();
        draw(
            &mut renderer,
            &viewport,
            &mut pixels,
            &[Rectangle::with_size(viewport.logical_size())],
        );
        pixels.data().to_vec()
    };
    assert!(frame(None) == frame(Some(AppIdentityId::Settings)));
}

/// PR images: each first-party header before (old name, plain mark) and after, in the theme
/// files `HEADER_THEMES` lists (`name=path,…`), saved to `INTEGRATED_SNAPSHOT_DIR`.
#[test]
fn first_party_headers_in_shipped_themes() {
    let (Some(dir), Some(themes)) = (
        std::env::var_os("INTEGRATED_SNAPSHOT_DIR"),
        std::env::var("HEADER_THEMES").ok(),
    ) else {
        return;
    };
    for entry in themes.split(',') {
        let (label, path) = entry.split_once('=').expect("name=path");
        let tokens =
            icetron_p::icetron_themes::dynamic::DynamicTheme::load(path).expect("a theme file");
        let dark = !label.contains("light");
        let theme = CompTheme::new(Arc::new(tokens), dark);
        for (app_id, old, new) in FIRST_PARTY {
            for (when, name, identity) in [
                ("before", old, None),
                ("after", new, AppIdentityId::from_app_id(app_id)),
            ] {
                let (mut renderer, viewport, _cache) = render(&theme, 620.0, 1.5, |header| {
                    header
                        .title(name)
                        .app_name(name)
                        .app_identity(identity)
                        .app_icon(AppIcon::Svg {
                            bytes: icons::APP_WINDOW.bytes,
                            symbolic: true,
                        })
                        .focused(true)
                        .on_close(())
                        .on_minimize(())
                        .on_maximize(())
                });
                save(
                    &mut renderer,
                    &viewport,
                    &dir,
                    &format!("{label}-{app_id}-{when}.png"),
                );
            }
        }
    }
}

/// Apps put their own name in the window title; the header already leads with it,
/// so the title part keeps only what it adds ("Terminal — ~" under Terminal reads "~").
#[test]
fn the_window_title_drops_the_app_name_the_header_already_shows() {
    let header = |theme: &CompTheme, app: &'static str, title: &'static str, scale: f32| {
        render(theme, 575.0, scale, move |h| {
            h.title(title)
                .app_name(app)
                .focused(true)
                .on_close(())
                .on_minimize(())
                .on_maximize(())
                .window_width(575.0)
        })
    };
    if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
        for dark in [true, false] {
            let theme = integrated_theme(dark);
            let mode = if dark { "dark" } else { "light" };
            for (app, title) in [("Terminal", "Terminal — ~"), ("Edit", "notes.md — Edit")] {
                let (mut renderer, viewport, _cache) = header(&theme, app, title, 1.5);
                let name = format!("label-{}-{mode}.png", app.to_lowercase());
                save(&mut renderer, &viewport, &dir, &name);
            }
        }
    }
    for theme in [integrated_theme(true), theme()] {
        for (app, title, expected) in [
            ("Terminal", "Terminal — ~", Some("~")),
            ("Terminal", "Terminal — htop", Some("htop")),
            ("Edit", "notes.md - Edit", Some("notes.md")),
            ("Remember", "Remember", None),
            ("Remember", "Remember —", None),
            ("Files", "Files settings", Some("Files settings")),
            (
                "Firefox",
                "Welcome to Firefox - Mozilla Firefox",
                Some("Welcome to Firefox"),
            ),
        ] {
            let (mut renderer, _, _cache) = header(&theme, app, title, 1.0);
            let (name, selection) = identity(&mut renderer, &theme);
            assert_eq!(name.expect("the app name").source, app, "{title}");
            assert_eq!(
                selection.as_ref().map(|text| text.source.as_str()),
                expected,
                "{app}: {title}"
            );
        }
    }
}

/// Capture, Park, Fill and Close stay at every width. A dialog keeps Capture and Close, and a
/// recording window's Capture button ends the recording itself.
#[test]
fn the_integrated_header_keeps_capture_park_fill_and_close_at_every_width() {
    if let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") {
        for dark in [true, false] {
            let mode = if dark { "dark" } else { "light" };
            let (mut renderer, viewport, _cache) =
                render(&integrated_theme(dark), 360.0, 1.5, |h| {
                    h.title("Home")
                        .app_name("Files")
                        .focused(true)
                        .window_width(360.0)
                        .on_commands(())
                        .captures(false)
                        .on_minimize(())
                        .on_maximize(())
                        .on_close(())
                });
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("narrow-files-360-{mode}.png"),
            );
        }
    }
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Msg {
        Commands,
        Capture,
        Stop,
        Close,
        Minimize,
        Maximize,
    }
    let theme = integrated_theme(true);
    let build = |width: f32, panel: bool, recording: bool| {
        header_bar::<Msg>()
            .theme(&theme)
            .title("Home")
            .app_name("Files")
            .focused(true)
            .window_width(width)
            .panel(panel)
            .capture(recording, Msg::Capture, Msg::Stop)
            .on_commands(Msg::Commands)
            .on_minimize(Msg::Minimize)
            .on_maximize(Msg::Maximize)
            .on_close(Msg::Close)
            .into_element()
    };
    // What a click on each drawn control sends, left to right.
    let presses = |width: f32, panel: bool, recording: bool| {
        let (mut renderer, _, _cache) = render(&theme, width, 1.0, |h| h);
        let size = Size::new(width, ssd_header_render_height(&theme) as f32);
        let mut ui = UserInterface::build(
            build(width, panel, recording),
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
        let icons = control_icons(&mut renderer);
        let mut sent = Vec::new();
        for icon in icons {
            let mut ui = UserInterface::build(
                build(width, panel, recording),
                size,
                user_interface::Cache::default(),
                &mut renderer,
            );
            let at = iced_core::Point::new(icon.center_x(), icon.center_y());
            for event in [
                iced_core::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
                iced_core::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ] {
                ui.update(
                    &[event],
                    mouse::Cursor::Available(at),
                    &mut renderer,
                    &mut sent,
                );
            }
        }
        sent
    };
    use Msg::*;
    for width in [1200.0, 700.0, 360.0] {
        assert_eq!(
            presses(width, false, false),
            [Capture, Minimize, Maximize, Close]
        );
        assert_eq!(
            presses(width, false, true),
            [Stop, Minimize, Maximize, Close]
        );
        assert_eq!(presses(width, true, false), [Capture, Close]);
    }
}

mod kora_artwork {
    //! Design #375: a theme that draws Kora's artwork gets the set's window controls, app
    //! mark and run dot; every other theme keeps its own.

    use super::*;
    use iced_core::{Event, Point};
    use icetron_p::icetron_themes::IconArtwork;
    use icetron_p::icetron_themes::icons::kora::{NativeApp, Variant, WindowControl};
    use icetron_p::prelude::Plate;

    const STYLES: [WindowHeaderStyle; 2] = [WindowHeaderStyle::Halo, WindowHeaderStyle::Integrated];

    fn kora_theme(style: WindowHeaderStyle, dark: bool, artwork: IconArtwork) -> CompTheme {
        let mut tokens = DEFAULT_THEME_PAIR.load(dark);
        tokens.window_header_style = style;
        if style == WindowHeaderStyle::Halo {
            tokens.halo_style = super::super::design_halo_style();
            tokens.radii_max = 9999.0;
        }
        tokens.icon_artwork = artwork;
        CompTheme::new(Arc::new(tokens), dark)
    }

    fn files_window<'a>(header: HeaderBar<'a, ()>) -> HeaderBar<'a, ()> {
        files(header.title("Documents")).app_identity(Some(NativeApp::Files.identity()))
    }

    fn id(bytes: impl Into<std::borrow::Cow<'static, [u8]>>) -> u64 {
        iced_core::svg::Handle::from_memory(bytes).id()
    }

    /// Every vector the header drew: its handle and bounds.
    fn vectors(renderer: &mut Renderer) -> Vec<(u64, Rectangle)> {
        renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.images)
            .filter_map(|image| match image {
                iced_graphics::Image::Vector { svg, bounds, .. } => {
                    Some((svg.handle.id(), *bounds))
                }
                _ => None,
            })
            .collect()
    }

    /// The tint each drawn vector with this handle took.
    fn tints(renderer: &mut Renderer, id: u64) -> Vec<Option<Color>> {
        renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.images)
            .filter_map(|image| match image {
                iced_graphics::Image::Vector { svg, .. } if svg.handle.id() == id => {
                    Some(svg.color)
                }
                _ => None,
            })
            .collect()
    }

    fn quads(renderer: &mut Renderer) -> Vec<(iced_graphics::core::renderer::Quad, Color)> {
        renderer
            .layers()
            .iter()
            .flat_map(|layer| &layer.quads)
            .filter_map(|(quad, background)| match background {
                iced_core::Background::Color(color) => Some((*quad, *color)),
                _ => None,
            })
            .collect()
    }

    fn mode(theme: &CompTheme) -> &'static str {
        if theme.is_dark { "dark" } else { "light" }
    }

    fn snapshot_dir(style: WindowHeaderStyle) -> Option<std::ffi::OsString> {
        std::env::var_os(match style {
            WindowHeaderStyle::Integrated => "INTEGRATED_SNAPSHOT_DIR",
            _ => "HALO_SNAPSHOT_DIR",
        })
    }

    fn style_name(style: WindowHeaderStyle) -> &'static str {
        match style {
            WindowHeaderStyle::Integrated => "integrated",
            _ => "halo",
        }
    }

    /// The header drawn with the pointer at `at`, held down when `pressed`.
    fn render_under(
        theme: &CompTheme,
        width: f32,
        at: Point,
        pressed: bool,
    ) -> (Renderer, Viewport, user_interface::Cache) {
        let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
        let element = files_window(header_bar().theme(theme)).into_element();
        let size = Size::new(width, ssd_header_render_height(theme) as f32);
        let mut ui = UserInterface::build(
            element,
            size,
            user_interface::Cache::default(),
            &mut renderer,
        );
        let cursor = mouse::Cursor::Available(at);
        let mut events = vec![Event::Mouse(mouse::Event::CursorMoved { position: at })];
        if pressed {
            events.push(Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            )));
        }
        events.push(Event::Window(iced_core::window::Event::RedrawRequested(
            iced_core::time::Instant::now(),
        )));
        let mut messages = Vec::new();
        ui.update(&events, cursor, &mut renderer, &mut messages);
        ui.draw(
            &mut renderer,
            &iced_core::Theme::Dark,
            &Style::default(),
            cursor,
        );
        let viewport = Viewport::with_physical_size(
            Size::new(size.width.round() as u32, size.height.round() as u32),
            1.0,
        );
        (renderer, viewport, ui.into_cache())
    }

    #[test]
    fn the_controls_and_the_mark_are_the_sets_cuts_for_the_surface() {
        for style in STYLES {
            for dark in [true, false] {
                let theme = kora_theme(style, dark, IconArtwork::Kora);
                let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
                    files_window(header).run(Some(halo_run(RunState::Running, 0)), ())
                });
                let drawn: Vec<u64> = vectors(&mut renderer)
                    .into_iter()
                    .map(|(id, _)| id)
                    .collect();
                let variant = Variant::for_surface(!dark);
                let app = NativeApp::Files;
                let mark = id(app.themed(app.bar(variant), &*theme));
                assert!(
                    drawn.contains(&mark),
                    "{style:?} dark={dark}: the bar cut of Files"
                );
                for control in [
                    WindowControl::NewWindow,
                    WindowControl::Park,
                    WindowControl::FillRestore,
                    WindowControl::Fullscreen,
                ] {
                    assert!(
                        drawn.contains(&id(control.icon(variant).bytes)),
                        "{style:?} dark={dark}: {control:?} in the surface's colour cut"
                    );
                }
                assert!(
                    drawn.contains(&id(WindowControl::Close.icon(Variant::Mono).bytes)),
                    "{style:?} dark={dark}: Close in its one-colour cut"
                );
                if let Some(dir) = snapshot_dir(style) {
                    let name = format!("kora-{}-{}.png", style_name(style), mode(&theme));
                    save(&mut renderer, &viewport, &dir, &name);
                }
            }
        }
    }

    /// Design #429: one Capture button, which turns red and stops the recording while one runs.
    #[test]
    fn capture_is_the_screenshot_cut_and_the_red_one_while_recording() {
        let style = WindowHeaderStyle::Integrated;
        for dark in [true, false] {
            let theme = kora_theme(style, dark, IconArtwork::Kora);
            let variant = Variant::for_surface(!dark);
            let capture = id(WindowControl::ScreenshotWindow.icon(variant).bytes);
            let stop = id(WindowControl::RecordingActive.icon(variant).bytes);
            for recording in [false, true] {
                for width in [1200.0, 360.0] {
                    let (mut renderer, viewport, _cache) = render(&theme, width, 2.0, |header| {
                        files_window(header).captures(recording).window_width(width)
                    });
                    let drawn: Vec<u64> = vectors(&mut renderer)
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    let at = format!("dark={dark} recording={recording} {width}px");
                    assert_eq!(drawn.contains(&capture), !recording, "{at}");
                    assert_eq!(drawn.contains(&stop), recording, "{at}");
                    // A transparent tint here would draw nothing.
                    let shown = if recording { stop } else { capture };
                    let tint =
                        (!recording).then(|| super::super::kora::camera_color(&theme).unwrap());
                    assert_eq!(tints(&mut renderer, shown), [tint], "{at}");
                    if let Some(dir) = snapshot_dir(style) {
                        let state = if recording { "recording" } else { "idle" };
                        let name = format!("capture-{state}-{width}-{}.png", mode(&theme));
                        save(&mut renderer, &viewport, &dir, &name);
                    }
                }
            }
        }
    }

    /// The camera is readable on every header a shipped theme can draw, in any app's tone,
    /// and keeps its own colour where that already is.
    #[test]
    fn the_camera_reads_on_every_header() {
        use super::super::kora::{GLYPH_CONTRAST, camera_color, contrast, header_grounds};
        let own = Color::from_rgb8(0x00, 0xd0, 0xd4);
        for dark in [true, false] {
            let mut tokens = DEFAULT_THEME_PAIR.load(dark);
            tokens.app_icon_tint_percentage = Some(0.12);
            // The darkest tone an app could have, to bound every other one.
            tokens.app_color_chord = Some(Color::BLACK);
            for tokens in [DEFAULT_THEME_PAIR.load(dark), tokens] {
                let theme = CompTheme::new(Arc::new(tokens), dark);
                let color = camera_color(&theme).expect("a readable camera");
                for ground in header_grounds(&theme) {
                    let ratio = contrast(color, ground);
                    assert!(ratio >= GLYPH_CONTRAST, "dark={dark} {ground:?}: {ratio}");
                }
                assert_eq!(color.into_rgba8() == own.into_rgba8(), dark);
            }
        }
    }

    /// The recording mark breathes: it asks for its next frame, unless motion is reduced.
    #[test]
    fn the_recording_button_asks_for_frames_until_motion_is_reduced() {
        use iced_core::window::{Event::RedrawRequested, RedrawRequest};
        for (recording, reduced) in [(true, false), (true, true), (false, false)] {
            let mut theme = kora_theme(WindowHeaderStyle::Integrated, true, IconArtwork::Kora);
            theme.reduced_motion = reduced;
            let (mut renderer, _, cache) = render(&theme, 1200.0, 1.0, |h| h);
            let header = files_window(header_bar().theme(&theme)).captures(recording);
            let size = Size::new(1200.0, ssd_header_render_height(&theme) as f32);
            let mut ui = UserInterface::build(header.into_element(), size, cache, &mut renderer);
            // Past the frame in which the title fades in.
            let late = iced_core::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut asked = RedrawRequest::Wait;
            for _ in 0..2 {
                let (state, _) = ui.update(
                    &[Event::Window(RedrawRequested(late))],
                    mouse::Cursor::Unavailable,
                    &mut renderer,
                    &mut Vec::new(),
                );
                if let user_interface::State::Updated { redraw_request, .. } = state {
                    asked = redraw_request;
                }
            }
            let frames = asked != RedrawRequest::Wait;
            assert_eq!(
                frames,
                recording && !reduced,
                "{recording} {reduced}: {asked:?}"
            );
        }
    }

    /// Design #388: Fill shows its own cut and name until the window fills its area or the
    /// screen, then Restore shows the two-windows cut, since a click there puts it back.
    #[test]
    fn fill_turns_to_restore_once_the_window_is_filled() {
        for style in STYLES {
            for dark in [true, false] {
                let theme = kora_theme(style, dark, IconArtwork::Kora);
                let variant = Variant::for_surface(!dark);
                let fill = id(WindowControl::FillRestore.icon(variant).bytes);
                let restore = id(WindowControl::Restore.icon(variant).bytes);
                for (maximized, fullscreen, name) in [
                    (false, false, "fill"),
                    (true, false, "restore"),
                    (false, true, "restore-fullscreen"),
                ] {
                    let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
                        files_window(header)
                            .maximized(maximized)
                            .on_fullscreen((), fullscreen)
                    });
                    let drawn: Vec<u64> = vectors(&mut renderer)
                        .into_iter()
                        .map(|(id, _)| id)
                        .collect();
                    let filled = maximized || fullscreen;
                    let at = format!("{style:?} dark={dark} {name}");
                    assert_eq!(drawn.contains(&restore), filled, "{at}: Restore's cut");
                    assert_eq!(drawn.contains(&fill), !filled, "{at}: Fill's cut");
                    let label = super::super::fill_label(filled, &theme);
                    assert_eq!(label, if filled { "Restore" } else { "Fill" }, "{at}");
                    if let Some(dir) = snapshot_dir(style) {
                        let file =
                            format!("kora-{}-{}-{name}.png", style_name(style), mode(&theme));
                        save(&mut renderer, &viewport, &dir, &file);
                    }
                }
                let lucide = kora_theme(style, dark, IconArtwork::Lucide);
                for filled in [false, true] {
                    assert_eq!(super::super::fill_label(filled, &lucide), "Fill / restore");
                }
            }
        }
    }

    #[test]
    fn a_theme_that_keeps_lucide_draws_none_of_the_set() {
        let cuts: Vec<u64> = WindowControl::ALL
            .into_iter()
            .flat_map(|control| {
                [Variant::Dark, Variant::Light, Variant::Mono].map(|v| id(control.icon(v).bytes))
            })
            .chain([Variant::Dark, Variant::Light].map(|v| id(NativeApp::Files.bar(v).bytes)))
            .collect();
        for style in STYLES {
            for dark in [true, false] {
                let theme = kora_theme(style, dark, IconArtwork::Lucide);
                let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
                    files_window(header).run(Some(halo_run(RunState::Running, 0)), ())
                });
                if let Some(dir) = snapshot_dir(style) {
                    let name = format!("lucide-{}-{}.png", style_name(style), mode(&theme));
                    save(&mut renderer, &viewport, &dir, &name);
                }
                let drawn = vectors(&mut renderer);
                assert!(
                    drawn.iter().all(|(id, _)| !cuts.contains(id)),
                    "{style:?} dark={dark}: a Lucide theme drew Kora artwork"
                );
                assert_eq!(
                    run_dots(
                        &mut renderer,
                        HALO_CHIP_DOT_PX,
                        run_color(RunState::Running, &theme)
                    )
                    .len(),
                    1,
                    "{style:?} dark={dark}: the Lucide header keeps its pulsing dot"
                );
            }
        }
    }

    #[test]
    fn hover_and_press_wash_the_plate_and_close_turns_red() {
        for style in STYLES {
            let theme = kora_theme(style, true, IconArtwork::Kora);
            let tokens = theme.icon_artwork_tokens();
            let metrics = header_control_metrics(&*theme);
            let plate = Plate::feedback(metrics.control_icon_size, &tokens);
            let (mut renderer, _, _cache) = render(&theme, 1200.0, 1.0, files_window);
            let close_id = id(WindowControl::Close.icon(Variant::Mono).bytes);
            let close = vectors(&mut renderer)
                .into_iter()
                .find(|(id, _)| *id == close_id)
                .map(|(_, bounds)| bounds)
                .expect("the close cut");
            let washes = |renderer: &mut Renderer, color: Color| {
                quads(renderer)
                    .into_iter()
                    .filter(|(quad, background)| {
                        *background == color
                            && (quad.bounds.width - plate.width).abs() < 0.01
                            && (quad.bounds.height - plate.height).abs() < 0.01
                    })
                    .map(|(quad, _)| quad.bounds)
                    .collect::<Vec<_>>()
            };
            assert!(
                washes(&mut renderer, tokens.hover).is_empty(),
                "{style:?}: no wash at rest"
            );
            assert_eq!(
                tints(&mut renderer, close_id),
                vec![Some(tokens.ink)],
                "{style:?}: Close rests in the controls' ink"
            );
            for (pressed, wash, state) in [
                (false, tokens.hover, "hover"),
                (true, tokens.press, "press"),
            ] {
                let (mut renderer, viewport, _cache) =
                    render_under(&theme, 1200.0, close.center(), pressed);
                assert_eq!(
                    tints(&mut renderer, close_id),
                    vec![Some(theme.kora_red())],
                    "{style:?} {state}: Close turns red"
                );
                let plates = washes(&mut renderer, wash);
                assert_eq!(plates.len(), 1, "{style:?} {state}: one plate behind Close");
                let center = plates[0].center();
                assert!(
                    (center.x - close.center().x).abs() < 0.01
                        && (center.y - close.center().y).abs() < 0.01,
                    "{style:?} {state}: the plate is centred on the glyph"
                );
                if let Some(dir) = snapshot_dir(style) {
                    let name = format!("kora-{}-close-{state}.png", style_name(style));
                    save(&mut renderer, &viewport, &dir, &name);
                }
            }
        }
    }

    #[test]
    fn keyboard_focus_rings_the_plate_in_the_icon_ink() {
        let theme = kora_theme(WindowHeaderStyle::Halo, true, IconArtwork::Kora);
        let (width, ink) = icetron_p::components::kora_icon::focus_ring(&*theme);
        let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
            files_window(header).keyboard_focus(Some(HaloControl::Close))
        });
        let rings: Vec<_> = quads(&mut renderer)
            .into_iter()
            .filter(|(quad, _)| quad.border.color == ink && quad.border.width == width)
            .collect();
        assert_eq!(rings.len(), 1, "one ring, around Close's plate");
        if let Some(dir) = snapshot_dir(WindowHeaderStyle::Halo) {
            save(&mut renderer, &viewport, &dir, "kora-halo-close-focus.png");
        }
    }

    #[test]
    fn the_run_dot_takes_its_work_marks_colour_and_the_chip_reads_in_the_text_colour() {
        for (state, hex) in [
            (RunState::Running, 0x53D11A),
            (RunState::Queued, 0xFFCC00),
            (RunState::Done, 0x0073FF),
        ] {
            let mut theme = kora_theme(WindowHeaderStyle::Halo, true, IconArtwork::Kora);
            // A finished dot pops in from half size; still, it is drawn whole.
            theme.reduced_motion = state == RunState::Done;
            let color = Color::from_rgb8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8);
            let (mut renderer, viewport, _cache) = render(&theme, 1200.0, 1.0, |header| {
                files_window(header).run(Some(halo_run(state, 0)), ())
            });
            let dots: Vec<_> = quads(&mut renderer)
                .into_iter()
                .filter(|(quad, background)| {
                    *background == color && (quad.bounds.width - kora::WORK_DOT_PX).abs() < 0.01
                })
                .collect();
            assert_eq!(
                dots.len(),
                1,
                "{state:?}: one dot in its work mark's colour"
            );
            let chip = drawn_text(&mut renderer)
                .into_iter()
                .find(|drawn| drawn.source == halo_run(state, 0).chip_text())
                .unwrap_or_else(|| panic!("{state:?}: no chip text"));
            assert_eq!(chip.color, theme.text_primary(), "{state:?}");
            assert!(
                !chip.ellipsized,
                "{state:?}: the chip keeps its words at 1200px"
            );
            if let Some(dir) = snapshot_dir(WindowHeaderStyle::Halo) {
                let name = format!("kora-halo-run-{state:?}.png").to_lowercase();
                save(&mut renderer, &viewport, &dir, &name);
            }
        }
    }
}

#[test]
fn a_background_window_softens_its_name_and_title_and_the_front_one_restores_them() {
    let mut tokens = DEFAULT_THEME_PAIR.load(true);
    tokens.window_header_style = WindowHeaderStyle::Integrated;
    let theme = CompTheme::new(Arc::new(tokens), true);
    for focused in [true, false, true] {
        let (mut renderer, _, _cache) = render(&theme, 1024.0, 1.0, |header| {
            files(header.title("Documents")).focused(focused)
        });
        let drawn = drawn_text(&mut renderer);
        let find = |source: &str| {
            drawn
                .iter()
                .find(|text| text.source == source)
                .unwrap_or_else(|| panic!("{source} is drawn"))
                .color
        };
        let (name, selection) = if focused {
            (theme.text_primary(), theme.text_secondary())
        } else {
            (theme.text_tertiary(), theme.text_tertiary())
        };
        assert_eq!(find("Files"), name, "focused: {focused}");
        assert_eq!(find("Documents"), selection, "focused: {focused}");
    }
}

/// With `INTEGRATED_SNAPSHOT_DIR` set, writes a front and a background header in each
/// installed Kora theme, for side-by-side review against the design.
#[test]
fn focus_review_headers() {
    let Some(dir) = std::env::var_os("INTEGRATED_SNAPSHOT_DIR") else {
        return;
    };
    for (name, dark) in [("playtron", true), ("playtron", false), ("aurora", true)] {
        let theme = CompTheme::from_file(name, dark);
        let mode = if dark { "dark" } else { "light" };
        for focused in [true, false] {
            let (mut renderer, viewport, _cache) = render(&theme, 640.0, 2.0, |header| {
                files(header.title("Documents")).focused(focused)
            });
            let state = if focused { "front" } else { "behind" };
            save(
                &mut renderer,
                &viewport,
                &dir,
                &format!("focus-{name}-{mode}-{state}.png"),
            );
        }
    }
}
