//! Design #375: the header in Kora's supplied artwork, for a theme that draws it
//! (`icon_artwork` is Kora). Every other theme keeps the Lucide controls and the pulsing dot.

use std::cell::Cell;
use std::rc::Rc;

use iced_core::layout::{self, Layout};
use iced_core::renderer::{self, Quad};
use iced_core::widget::{Tree, Widget};
use iced_core::{
    Border, Color, Element, Event, Length, Point, Rectangle, Shell, Size, Transformation, mouse,
    svg as core_svg,
};
use iced_tiny_skia::Renderer;
use iced_widget::{Svg, button, svg};
use icetron_p::components::kora_icon::focus_ring;
use icetron_p::icetron_themes::color::mix_oklab;
use icetron_p::icetron_themes::icons::kora::{NativeApp, Variant, WindowControl};
use icetron_p::icetron_themes::{AppIdentityId, Icon, IconArtworkTokens};
use icetron_p::prelude::{
    DotPhase, IconFeedback, IconState, Plate, draws_kora_artwork, header_control_metrics,
    status_dot,
};

use super::{HaloControl, RunState};
use crate::comp_theme::CompTheme;

type Theme = iced_core::Theme;

/// The work mark's width in its 14px cut (17 of 48 units), which the run dot takes.
pub(super) const WORK_DOT_PX: f32 = 14.0 * 17.0 / 48.0;

pub(super) fn draws(theme: &CompTheme) -> bool {
    draws_kora_artwork(&**theme)
}

/// The colour cut for the header's surface.
fn variant(theme: &CompTheme) -> Variant {
    Variant::for_surface(!theme.is_dark)
}

/// A header control's artwork. ⋯ has none in the set, so it keeps its glyph.
pub(super) fn control_art(
    control: HaloControl,
    fullscreen: bool,
    filled: bool,
) -> Option<WindowControl> {
    Some(match control {
        HaloControl::NewWindow => WindowControl::NewWindow,
        HaloControl::Minimize => WindowControl::Park,
        HaloControl::Maximize if filled => WindowControl::Restore,
        HaloControl::Maximize => WindowControl::FillRestore,
        HaloControl::Fullscreen if fullscreen => WindowControl::ExitFullscreen,
        HaloControl::Fullscreen => WindowControl::Fullscreen,
        HaloControl::Close => WindowControl::Close,
        HaloControl::Capture => WindowControl::ScreenshotWindow,
        _ => return None,
    })
}

/// A first-party app's bar cut, in its own colours.
pub(super) fn app_mark<'a, Message: 'a>(
    identity: AppIdentityId,
    size: f32,
    theme: &CompTheme,
) -> Element<'a, Message, Theme, Renderer> {
    let app = NativeApp::from_identity(identity);
    let bytes = app.themed(app.bar(variant(theme)), &**theme);
    Svg::new(core_svg::Handle::from_memory(bytes))
        .width(size)
        .height(size)
        // A transparent tint opts out of the colour filter.
        .style(|_, _| svg::Style {
            color: Some(Color::TRANSPARENT),
        })
        .into()
}

/// A run's dot in the colour of its work mark: running pulses, queued holds still, done pops.
/// It does not wait to arrive, since a narrower tier moves it to another slot.
pub(super) fn work_dot<'a, Message: 'a>(
    state: RunState,
    theme: &CompTheme,
) -> Element<'a, Message, Theme, Renderer> {
    let (phase, art) = match state {
        RunState::Running => (DotPhase::Running, WindowControl::WorkRunning),
        RunState::Queued => (DotPhase::Queued, WindowControl::WorkQueued),
        RunState::Done => (DotPhase::Complete, WindowControl::WorkComplete),
    };
    let color = artwork_fill(art.icon(Variant::Mono)).unwrap_or_else(|| theme.text_primary());
    status_dot(phase, WORK_DOT_PX, color, &**theme)
        .arrive(false)
        .reduced_motion(theme.reduced_motion)
        .into()
}

/// The first `fill="#RRGGBB"` of a one-colour cut.
fn artwork_fill(icon: Icon) -> Option<Color> {
    let svg = std::str::from_utf8(icon.bytes).ok()?;
    let start = svg.find("fill=\"#")? + "fill=\"#".len();
    let hex = svg.get(start..start + 6)?;
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(Color::from_rgb8(
        (rgb >> 16) as u8,
        (rgb >> 8) as u8,
        rgb as u8,
    ))
}

/// How much of an app's tone a first-party header can wear (design #433).
const HEADER_TONE: f32 = 0.18;
/// The least contrast a control's glyph may have with the header (WCAG 1.4.11).
pub(super) const GLYPH_CONTRAST: f32 = 3.0;

/// Every surface `theme` can draw a header on: its own, and its own in each app's tone.
pub(super) fn header_grounds(theme: &CompTheme) -> impl Iterator<Item = Color> + '_ {
    let plain = theme.surface_2();
    std::iter::once(plain).chain(
        AppIdentityId::ALL
            .into_iter()
            .filter(|_| theme.app_icon_tint_percentage().is_some())
            .map(move |app| mix_oklab(plain, theme.app_tone(Some(app)), HEADER_TONE)),
    )
}

/// The camera's colour: the artwork's own, darkened where a light header would wash it out.
/// It reads on every header of the theme, so it is the same in all windows.
pub(super) fn camera_color(theme: &CompTheme) -> Option<Color> {
    let own = artwork_fill(WindowControl::ScreenshotWindow.icon(variant(theme)))?;
    let grounds: Vec<Color> = header_grounds(theme).collect();
    (0..=20)
        .map(|step| mix_oklab(own, Color::BLACK, step as f32 * 0.05))
        .find(|color| (grounds.iter()).all(|ground| contrast(*color, *ground) >= GLYPH_CONTRAST))
}

/// The WCAG contrast ratio of two opaque colours.
pub(super) fn contrast(a: Color, b: Color) -> f32 {
    let luminance = |color: Color| {
        let [r, g, b, _] = color.into_linear();
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// What a header control draws: a cut of the set, or a glyph the set lacks.
pub(super) enum ControlGlyph {
    Art(WindowControl),
    /// A cut that breathes while what it marks goes on.
    Pulsing(WindowControl),
    Line(Icon),
}

/// A header control with the set's chrome feedback: a plate-shaped wash on hover and press,
/// the glyph pressed in, the focus ring around the plate, and the whole control faded when
/// disabled. Close draws its silhouette in the set's ink and turns red under the pointer.
pub(super) fn control_button<'a, Message: Clone + 'static>(
    glyph: ControlGlyph,
    message: Option<Message>,
    danger: bool,
    focused: bool,
    rest: f32,
    theme: &'a CompTheme,
) -> Element<'a, Message, Theme, Renderer> {
    let metrics = header_control_metrics(&**theme);
    let (icon_size, control_size) = (metrics.control_icon_size, metrics.control_size);
    let art: Element<'a, Message, Theme, Renderer> = match glyph {
        // Close is the set's one-colour cut, so it can turn red.
        ControlGlyph::Art(art) if danger => cut(art.icon(Variant::Mono), icon_size, None),
        ControlGlyph::Art(art) => {
            // Only the camera is one colour too light for a light header.
            let color = (art == WindowControl::ScreenshotWindow)
                .then(|| camera_color(theme))
                .flatten()
                .unwrap_or(Color::TRANSPARENT);
            cut(art.icon(variant(theme)), icon_size, Some(color))
        }
        ControlGlyph::Pulsing(art) => crate::utils::iced::pulse::PulsingArt::new(
            core_svg::Handle::from_memory(art.icon(variant(theme)).bytes),
            icon_size,
            theme.motion.ease_in_out_cp,
        )
        .still(theme.reduced_motion)
        .into(),
        ControlGlyph::Line(icon) => icetron_p::components::icons::icon_svg_inherit_stroked(
            icon,
            icon_size,
            theme.icon_stroke_emphasis(),
        ),
    };
    let tokens = theme.icon_artwork_tokens();
    let state = Rc::new(Cell::new(IconState::Rest));
    let face = Face {
        glyph: art,
        size: control_size,
        plate: Plate::feedback(icon_size, &tokens),
        state: state.clone(),
        focused,
        rest,
        ring: focus_ring(&**theme),
        ring_gap: theme.focus_ring_gap(),
        reduced_motion: theme.reduced_motion,
        tokens,
    };
    let ink = if danger {
        tokens.ink
    } else {
        theme.text_primary()
    };
    let red = theme.kora_red();
    button(face)
        .width(control_size)
        .height(control_size)
        .padding(0)
        .on_press_maybe(message)
        .style(move |_, status| {
            let now = match status {
                button::Status::Hovered => IconState::Hovered,
                button::Status::Pressed => IconState::Pressed,
                button::Status::Disabled => IconState::Disabled,
                button::Status::Active | button::Status::Focused => IconState::Rest,
            };
            // The button styles itself just before it draws its content, so the face
            // draws in the state the button is in.
            state.set(now);
            let lit = matches!(now, IconState::Hovered | IconState::Pressed);
            button::Style {
                text_color: if danger && lit { red } else { ink },
                background: None,
                ..Default::default()
            }
        })
        .into()
}

fn rest_opacity(state: IconState, focused: bool, rest: f32) -> f32 {
    if state == IconState::Rest && !focused {
        rest
    } else {
        1.0
    }
}

/// A cut in `color`, or in the button's text colour. A transparent one keeps its own fills.
fn cut<'a, Message: 'a>(
    icon: Icon,
    size: f32,
    color: Option<Color>,
) -> Element<'a, Message, Theme, Renderer> {
    Svg::new(core_svg::Handle::from_memory(icon.bytes))
        .width(size)
        .height(size)
        .style(move |_, _| svg::Style { color })
        .into()
}

/// A control's face: the wash plate and focus ring behind a glyph centred in the control,
/// drawn in the state its button last styled.
struct Face<'a, Message> {
    glyph: Element<'a, Message, Theme, Renderer>,
    size: f32,
    plate: Plate,
    state: Rc<Cell<IconState>>,
    focused: bool,
    /// The glyph's strength while idle; hover, press and keyboard focus draw it whole.
    rest: f32,
    ring: (f32, Color),
    ring_gap: f32,
    reduced_motion: bool,
    tokens: IconArtworkTokens,
}

impl<Message> Widget<Message, Theme, Renderer> for Face<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.glyph)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.glyph));
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fixed(self.size), Length::Fixed(self.size))
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        _limits: &layout::Limits,
    ) -> layout::Node {
        let size = Size::new(self.size, self.size);
        let glyph = self.glyph.as_widget_mut().layout(
            &mut tree.children[0],
            renderer,
            &layout::Limits::new(Size::ZERO, size),
        );
        let inner = glyph.size();
        let glyph = glyph.move_to(Point::new(
            (size.width - inner.width) / 2.0,
            (size.height - inner.height) / 2.0,
        ));
        layout::Node::with_children(size, vec![glyph])
    }

    // A breathing glyph asks for its next frame here.
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        if let Some(glyph_layout) = layout.children().next() {
            self.glyph.as_widget_mut().update(
                &mut tree.children[0],
                event,
                glyph_layout,
                cursor,
                renderer,
                shell,
                viewport,
            );
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        use iced_core::Renderer as _;

        let feedback = IconFeedback::of(self.state.get(), self.reduced_motion, &self.tokens);
        let center = layout.bounds().center();
        let plate = Rectangle::new(
            Point::new(
                center.x - self.plate.width / 2.0,
                center.y - self.plate.height / 2.0,
            ),
            Size::new(self.plate.width, self.plate.height),
        );
        if let Some(wash) = feedback.wash {
            renderer.fill_quad(
                Quad {
                    bounds: plate,
                    border: Border::default().rounded(self.plate.radius),
                    ..Quad::default()
                },
                wash,
            );
        }
        if self.focused {
            let (width, color) = self.ring;
            let out = width + self.ring_gap;
            renderer.fill_quad(
                Quad {
                    bounds: plate.expand(out),
                    border: Border {
                        color,
                        width,
                        radius: (self.plate.radius + out).into(),
                        ..Border::default()
                    },
                    ..Quad::default()
                },
                Color::TRANSPARENT,
            );
        }
        let Some(glyph_layout) = layout.children().next() else {
            return;
        };
        let draw = |renderer: &mut Renderer| {
            self.glyph.as_widget().draw(
                &tree.children[0],
                renderer,
                theme,
                style,
                glyph_layout,
                cursor,
                viewport,
            );
        };
        let scaled = |renderer: &mut Renderer| {
            if (feedback.glyph_scale - 1.0).abs() < f32::EPSILON {
                draw(renderer);
            } else {
                let about = Transformation::translate(center.x, center.y)
                    * Transformation::scale(feedback.glyph_scale)
                    * Transformation::translate(-center.x, -center.y);
                renderer.with_transformation(about, draw);
            }
        };
        let opacity = feedback.opacity * rest_opacity(self.state.get(), self.focused, self.rest);
        if opacity < 1.0 {
            renderer.with_opacity(layout.bounds(), opacity, scaled);
        } else {
            scaled(renderer);
        }
    }
}

impl<'a, Message: 'a> From<Face<'a, Message>> for Element<'a, Message, Theme, Renderer> {
    fn from(face: Face<'a, Message>) -> Self {
        Element::new(face)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_controls_soften_until_hovered_pressed_or_focused() {
        assert_eq!(rest_opacity(IconState::Rest, false, 0.6), 0.6);
        assert_eq!(rest_opacity(IconState::Hovered, false, 0.6), 1.0);
        assert_eq!(rest_opacity(IconState::Pressed, false, 0.6), 1.0);
        assert_eq!(
            rest_opacity(IconState::Rest, true, 0.6),
            1.0,
            "keyboard focus"
        );
        assert_eq!(
            rest_opacity(IconState::Rest, false, 1.0),
            1.0,
            "front window"
        );
    }
}
