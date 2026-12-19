//! What a workspace switch shows besides its own transition: the destination's
//! name and mark centred on the desktop (the design's `WorkspaceSwitchBanner`),
//! and its colour rising from the edge the switch came from (`WorkspaceSwitchWash`).
//! The wash rides the switch; the name keeps its own clock, so it can be read
//! when the switch is quick or reduced motion skips it.

use std::time::{Duration, Instant};

use calloop::LoopHandle;
use iced_core::{
    Alignment, Background, Border, Color, Length, Padding,
    text::{Ellipsis, Wrapping},
};
use iced_widget::{container, row};
use icetron_p::icetron_themes::{Icon, TextRole};
use icetron_p::prelude::{EntityMark, EntityMarkSize, styled_text, workspace_icon};
use smithay::{
    backend::renderer::ImportMem,
    desktop::space::SpaceElement,
    output::Output,
    utils::{Logical, Physical, Point, Rectangle, Scale, Size},
};

use crate::{
    backend::render::{animations::motion::Motion, element::AsGlowRenderer},
    comp_theme::CompTheme,
    utils::{
        apply::Apply,
        iced::{CompElement, IcedElement, IcedRenderElement, Program},
    },
};

/// How far the wash reaches from its edge: `transparent 55%`.
pub const WASH_REACH: f32 = 0.55;

/// Peaks at 0.14: the name announces, the wash only colours the arrival.
const WASH_KEYS: [(f32, f32); 3] = [(0.0, 0.0), (0.35, 0.14), (1.0, 0.0)];

fn keyframes(t: f32, keys: &[(f32, f32)], ease: impl Fn(f32) -> f32) -> f32 {
    let t = if t.is_finite() {
        t.clamp(0.0, 1.0)
    } else {
        1.0
    };
    for pair in keys.windows(2) {
        let ((start, from), (end, to)) = (pair[0], pair[1]);
        if t <= end {
            let span = end - start;
            let local = if span > 0.0 { (t - start) / span } else { 1.0 };
            return from + (to - from) * ease(local);
        }
    }
    keys.last().map_or(0.0, |(_, value)| *value)
}

pub fn wash_opacity(t: f32, motion: &Motion) -> f32 {
    keyframes(t, &WASH_KEYS, |t| motion.ease_out_expo(t))
}

/// The cue's strength `elapsed` after the switch, never over the lock screen: a lid
/// closed mid-cue stops the clock in suspend and would wake to the name over the lock.
pub fn cue_opacity(elapsed: Duration, motion: &Motion, locked: bool) -> Option<f32> {
    if locked {
        return None;
    }
    arrival_opacity(elapsed, motion)
}

/// The arrival cue's strength `elapsed` after it appeared, or `None` once it is gone.
///
/// It appears at full strength in the switch's first frame and stays still while
/// the windows settle, then fades. Reduced motion keeps it for the same time
/// without the fade.
pub fn arrival_opacity(elapsed: Duration, motion: &Motion) -> Option<f32> {
    let total = motion.arrival_hold + motion.arrival_fade;
    if elapsed >= total {
        return None;
    }
    if motion.reduced || elapsed < motion.arrival_hold || motion.arrival_fade.is_zero() {
        return Some(1.0);
    }
    let t = (elapsed - motion.arrival_hold).as_secs_f32() / motion.arrival_fade.as_secs_f32();
    Some((1.0 - motion.ease_out(t.clamp(0.0, 1.0))).clamp(0.0, 1.0))
}

/// Only a switch into another workspace is named: startup and a desktop
/// change inside the same workspace stay quiet.
pub fn announces_arrival(initial: bool, previous: Option<&str>, next: &str) -> bool {
    !initial && previous.is_some_and(|previous| previous != next)
}

/// A workspace switch's wash, for as long as the switch plays.
#[derive(Debug, Clone)]
pub struct SwitchWash {
    started: Instant,
    duration: Duration,
    /// Into a later workspace, so the colour rises from the bottom edge.
    pub forward: bool,
    /// The colour of the workspace arrived in, which the chrome now wears.
    pub color: Color,
}

impl SwitchWash {
    /// For a switch that began at `started` and plays for `duration`.
    pub fn new(color: Color, forward: bool, started: Instant, duration: Duration) -> Self {
        Self {
            started,
            duration,
            forward,
            color,
        }
    }

    /// How far through the switch, or `None` once it is over.
    pub fn progress(&self) -> Option<f32> {
        let elapsed = self.started.elapsed();
        (elapsed < self.duration).then(|| elapsed.as_secs_f32() / self.duration.as_secs_f32())
    }
}

/// The destination's name and mark, centred on every output until it fades
/// or the next key or click dismisses it.
#[derive(Debug, Clone)]
pub struct ArrivalCue {
    shown: Instant,
    banner: IcedElement<SwitchBanner>,
    size: Size<i32, Logical>,
    padding: Padding,
}

impl ArrivalCue {
    pub fn new(banner: IcedElement<SwitchBanner>, shown: Instant, theme: &CompTheme) -> Self {
        let size = banner.minimum_size();
        banner.resize(size);
        Self {
            shown,
            banner,
            size,
            padding: shadow_padding(theme),
        }
    }

    /// How strongly to draw it now, or `None` once it has gone.
    pub fn opacity(&self, motion: &Motion, locked: bool) -> Option<f32> {
        cue_opacity(self.shown.elapsed(), motion, locked)
    }

    pub fn set_theme(&mut self, theme: CompTheme) {
        self.padding = shadow_padding(&theme);
        self.banner.set_theme(theme);
        self.size = self.banner.minimum_size();
        self.banner.resize(self.size);
    }

    /// Where the element goes so its card, not its shadow, is centred on `output_size`.
    pub fn location(&self, output_size: (i32, i32)) -> Point<i32, Logical> {
        centred(output_size, self.size, self.padding)
    }

    pub fn push_elements<R>(
        &self,
        renderer: &mut R,
        location: Point<i32, Physical>,
        scale: Scale<f64>,
        alpha: f32,
        push: &mut dyn FnMut(IcedRenderElement<R>),
    ) where
        R: AsGlowRenderer + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        self.banner
            .push_render_elements(renderer, location, scale, alpha, [0; 4], push, None);
    }
}

fn centred(output: (i32, i32), size: Size<i32, Logical>, padding: Padding) -> Point<i32, Logical> {
    let body = (
        size.w - (padding.left + padding.right) as i32,
        size.h - (padding.top + padding.bottom) as i32,
    );
    Point::from((
        (output.0 - body.0) / 2 - padding.left as i32,
        (output.1 - body.1) / 2 - padding.top as i32,
    ))
}

/// Room around the card for the popover shadow it casts.
fn shadow_padding(theme: &CompTheme) -> Padding {
    let mut padding = Padding::ZERO;
    for shadow in theme
        .shadow_popover()
        .iter()
        .filter(|s| !s.inset && s.color.a > 0.0)
    {
        // A CSS blur reaches three sigmas, 1.5x its radius, as iced draws it.
        let reach = 1.5 * shadow.blur_radius.max(0.0) + shadow.spread_radius.max(0.0);
        padding.top = padding.top.max((reach - shadow.offset.y).ceil().max(0.0));
        padding.bottom = padding
            .bottom
            .max((reach + shadow.offset.y).ceil().max(0.0));
        padding.left = padding.left.max((reach - shadow.offset.x).ceil().max(0.0));
        padding.right = padding.right.max((reach + shadow.offset.x).ceil().max(0.0));
    }
    padding
}

/// The design's `--radius-xl`, which resolves to `--radii-3xl`.
fn card_radius(theme: &CompTheme) -> f32 {
    theme.radii_3xl()
}

/// The destination's 32px mark beside its name at display size, on neutral glass.
#[derive(Debug, Clone)]
pub struct SwitchBanner {
    name: String,
    color: Option<Color>,
    icon: Icon,
    /// The narrowest output's width, so a long name ends in an ellipsis on every screen.
    max_width: f32,
}

impl SwitchBanner {
    /// `color` is the workspace's own, as its mark is drawn everywhere else.
    pub fn new(
        id: &str,
        name: String,
        color: Option<Color>,
        icon: Option<&str>,
        max_width: f32,
    ) -> Self {
        Self {
            name,
            color,
            icon: workspace_icon(id, icon).icon,
            max_width,
        }
    }

    /// Drawn on every output, each at its own scale.
    pub fn into_element(
        self,
        outputs: impl Iterator<Item = Output>,
        evlh: LoopHandle<'static, crate::state::State>,
        theme: CompTheme,
    ) -> IcedElement<Self> {
        let element = IcedElement::new(self, (1, 1), evlh, theme);
        for output in outputs {
            element.output_enter(&output, Rectangle::default());
        }
        element
    }
}

impl Program for SwitchBanner {
    type Message = ();

    fn program_name() -> &'static str {
        "SwitchBanner"
    }

    fn view<'a>(&'a self, theme: &'a CompTheme) -> CompElement<'a, Self::Message> {
        let glass = theme.glass_glance();
        let edge = Border {
            color: theme.border(),
            width: theme.border_width_hairline(),
            radius: card_radius(theme).into(),
            ..Border::default()
        };
        let shadow = theme
            .shadow_popover()
            .into_iter()
            .next()
            .unwrap_or_default();
        // `max-inline-size: calc(100% - var(--spacing-8))`, less the shadow's room.
        let padding = shadow_padding(theme);
        let max_width = (self.max_width - theme.spacing_8()).max(0.0);
        row![
            EntityMark::workspace(self.color, Some(self.icon))
                .size(EntityMarkSize::S32)
                .view(&**theme),
            styled_text(
                &self.name,
                theme.text_styles().role(TextRole::Display),
                theme.text_primary()
            )
            .wrapping(Wrapping::None)
            .ellipsis(Ellipsis::End),
        ]
        .spacing(theme.spacing_3())
        .align_y(Alignment::Center)
        .apply(container)
        .padding(Padding {
            top: theme.spacing_4(),
            bottom: theme.spacing_4(),
            left: theme.spacing_6(),
            right: theme.spacing_6(),
        })
        .max_width(max_width)
        .class(Box::new(move |_: &iced_core::Theme| container::Style {
            background: Some(Background::Color(glass)),
            border: edge,
            shadow,
            ..Default::default()
        })
            as Box<dyn Fn(&iced_core::Theme) -> container::Style>)
        .apply(container)
        .width(Length::Shrink)
        .padding(padding)
        .into()
    }

    // The card's own outline, so the glass blurs what is behind it and nothing else.
    fn backdrop_blur(
        &self,
        theme: &CompTheme,
        size: Size<i32, Logical>,
        _layers: &[iced_tiny_skia::Layer],
        _radii: [u8; 4],
    ) -> Option<(iced_core::Rectangle, [u8; 4])> {
        let padding = shadow_padding(theme);
        let radius = card_radius(theme).round().clamp(0.0, 255.0) as u8;
        Some((
            iced_core::Rectangle {
                x: padding.left,
                y: padding.top,
                width: (size.w as f32 - padding.left - padding.right).max(0.0),
                height: (size.h as f32 - padding.top - padding.bottom).max(0.0),
            },
            [radius; 4],
        ))
    }
}

#[cfg(test)]
mod tests;
