// SPDX-License-Identifier: GPL-3.0-only

//! Compositor-side open/close animation for layer-shell surfaces — the DEFAULT
//! show/hide transition for every surface that isn't edge-sliding (see
//! [`super::layer_slide`] and [`super::Shell::set_surface_hidden`]).
//!
//! It first shipped for kora-panel's popover surfaces and now applies to all
//! fade+rise surfaces (panels, popovers, modals, notifications, the launcher…),
//! which animate IN when shown rather than appearing instantly.
//!
//! The animation matches the design prototype, with values resolved from the
//! theme's motion tokens (captured into [`motion::Motion`] at creation):
//! - duration: `motion.layer_open`
//! - easing: `motion.ease_in_out` (design `--ease-in-out`)
//! - translateY: +6px (below the resting anchored position) → 0 (slides UP)
//! - scale: 0.97 → 1.0
//! - opacity: 0 → 1
//! - transform-origin: CENTER of the surface
//!
//! ALL THREE channels (alpha, translateY, scale) are driven from a single
//! eased factor `t ∈ [0,1]` so they stay perfectly in sync.
//! A surface that names its role (`layer_surface_visibility` v5) moves on the theme's motion
//! for it instead ([`Style::Kit`]), or FadeRise when the theme gives none.

use super::window_motion::FrameClock;
use crate::backend::render::animations::motion;
use icetron_p::animation::{easing, spring::Spring};
use icetron_p::icetron_themes::{LayerMotion, MotionCurve, MotionPose};
use std::sync::Arc;
use std::time::{Duration, Instant};
use wayland_backend::server::ObjectId;

/// Distance the surface rises during the animation (design `translateY: 6px → 0`).
pub const OPEN_RISE_PX: f32 = 6.0;
/// Starting scale of the surface (design `scale: 0.97 → 1.0`).
pub const START_SCALE: f32 = 0.97;

/// Shared preset behind the visibility protocol's `fade` transition and
/// compositor-owned popups, which have no wl_surface to send that request on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FadeRise {
    pub duration: Duration,
    pub curve: [f32; 4],
}

impl FadeRise {
    pub fn new(motion: motion::Motion) -> Self {
        Self {
            duration: motion.layer_open,
            curve: motion.ease_in_out_cp,
        }
    }

    pub fn factor(self, progress: f32) -> f32 {
        motion::cubic_bezier_cp(progress, self.curve)
    }

    pub fn offset(factor: f32) -> f32 {
        (1.0 - factor) * OPEN_RISE_PX
    }

    pub fn scale(factor: f32) -> f32 {
        START_SCALE + factor * (1.0 - START_SCALE)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Popover,
    Panel,
    ControlPanel,
    Launcher,
    Spotlight,
    Notification,
    ContextMenu,
    Modal,
    Card,
}

impl Role {
    pub fn motion(self, surfaces: &motion::SurfaceMotions) -> Option<LayerMotion> {
        match self {
            Role::Popover => surfaces.popover,
            Role::Panel => surfaces.panel,
            Role::ControlPanel => surfaces.control_panel,
            Role::Launcher => surfaces.launcher,
            Role::Spotlight => surfaces.spotlight,
            Role::Notification => surfaces.notification,
            Role::ContextMenu => surfaces.context_menu,
            Role::Modal => surfaces.modal,
            Role::Card => surfaces.card,
        }
    }
}

/// Opacity, offset in logical px and scale about the centre.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub alpha: f32,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
}

impl Pose {
    pub const REST: Self = Self {
        alpha: 1.0,
        x: 0.0,
        y: 0.0,
        scale: 1.0,
    };

    pub fn hidden(pose: MotionPose) -> Self {
        Self {
            alpha: 0.0,
            x: pose.x,
            y: pose.y,
            scale: pose.scale,
        }
    }

    /// Reduced motion keeps the fade and drops the travel and the zoom.
    pub fn still_if(self, reduced: bool) -> Self {
        if reduced {
            Self {
                x: 0.0,
                y: 0.0,
                scale: 1.0,
                ..self
            }
        } else {
            self
        }
    }

    /// A spring passes 1 on the way; only opacity is held.
    pub fn toward(self, to: Self, progress: f32) -> Self {
        let lerp = |a: f32, b: f32| a + (b - a) * progress;
        Self {
            alpha: lerp(self.alpha, to.alpha).clamp(0.0, 1.0),
            x: lerp(self.x, to.x),
            y: lerp(self.y, to.y),
            scale: lerp(self.scale, to.scale),
        }
    }
}

/// A pose and how fast each part of it changes, a second: what a reversal takes over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Moving {
    pub pose: Pose,
    pub speed: Pose,
}

impl Moving {
    pub const fn still(pose: Pose) -> Self {
        Self {
            pose,
            speed: Pose {
                alpha: 0.0,
                x: 0.0,
                y: 0.0,
                scale: 0.0,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Kit {
    pub motion: LayerMotion,
    pub duration: Duration,
    /// How many times as fast as it came the surface leaves, on the same curve.
    leaves: f32,
}

/// A panel that was dismissed should be out of the way sooner than it came.
const PANEL_LEAVES: f32 = 1.5;

impl Kit {
    pub fn new(motion: LayerMotion) -> Self {
        let duration = match motion.curve {
            MotionCurve::Spring(spring) => {
                motion::ms(Spring::from_token(spring).settle_time() * 1000.0)
            }
            MotionCurve::Tween { ms, .. } => motion::ms(ms),
        };
        Self {
            motion,
            duration,
            leaves: 1.0,
        }
    }

    /// The motion for going away.
    fn leaving(self) -> Self {
        let MotionCurve::Spring([stiffness, damping, mass]) = self.motion.curve else {
            return self;
        };
        let pace = self.leaves;
        let curve = MotionCurve::Spring([stiffness * pace * pace, damping * pace, mass]);
        Self {
            leaves: pace,
            ..Self::new(LayerMotion {
                curve,
                ..self.motion
            })
        }
    }

    pub fn progress(&self, elapsed: Duration) -> f32 {
        match self.motion.curve {
            MotionCurve::Spring(spring) => {
                Spring::from_token(spring).progress(elapsed.as_secs_f32()).0
            }
            MotionCurve::Tween { ease, .. } => {
                let t = if self.duration.is_zero() {
                    1.0
                } else {
                    (elapsed.as_secs_f32() / self.duration.as_secs_f32()).min(1.0)
                };
                motion::cubic_bezier_cp(t, ease)
            }
        }
    }

    /// Where `from` is `elapsed` after it set off for `to`. A spring keeps the speed `from` had,
    /// so a surface that turns does so without a jolt; a tween has none to keep.
    pub fn toward(&self, from: Moving, to: Pose, elapsed: Duration) -> Moving {
        let MotionCurve::Spring(token) = self.motion.curve else {
            return Moving::still(from.pose.toward(to, self.progress(elapsed)));
        };
        let [stiffness, damping, mass] = token.map(|value| value.max(f32::EPSILON));
        let (progress, rate) = Spring::from_token(token).progress(elapsed.as_secs_f32());
        // From rest the way left is 1 - progress. What a push of 1 a second adds is that curve's
        // own rate over stiffness/mass, since both solve the same equation.
        let gain = (stiffness * (1.0 - progress) - damping * rate) / mass;
        let per = mass / stiffness;
        let along = |from: f32, speed: f32, to: f32| {
            (
                to + (from - to) * (1.0 - progress) + speed * rate * per,
                (to - from) * rate + speed * gain * per,
            )
        };
        let (at, v) = (from.pose, from.speed);
        let alpha = along(at.alpha, v.alpha, to.alpha);
        let x = along(at.x, v.x, to.x);
        let y = along(at.y, v.y, to.y);
        let scale = along(at.scale, v.scale, to.scale);
        Moving {
            pose: Pose {
                alpha: alpha.0.clamp(0.0, 1.0),
                x: x.0,
                y: y.0,
                scale: scale.0,
            },
            speed: Pose {
                alpha: alpha.1,
                x: x.1,
                y: y.1,
                scale: scale.1,
            },
        }
    }

    pub fn enter(&self) -> Pose {
        Pose::hidden(self.motion.enter)
    }

    pub fn exit(&self) -> Pose {
        Pose::hidden(self.motion.exit)
    }
}

/// Which show/hide motion a surface plays.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Style {
    /// The default: a subtle rise and fade, for popovers, panels and modals.
    #[default]
    FadeRise,
    /// The chat input's arrival, from the design's `fluidReveal` /
    /// `fluidDismiss` keyframes.
    ///
    /// Travels much further than [`Style::FadeRise`] and overshoots on the way
    /// in, so it reads as something landing rather than materialising. It lives
    /// here, in the compositor, rather than in the client because the surface's
    /// BACKDROP BLUR animates with the surface — a client animating its own
    /// pixels leaves the blur behind as a rectangle that cannot follow it.
    FluidReveal,
    Kit(Kit),
}

impl Style {
    pub fn for_role(role: Role, motion: &motion::Motion) -> Self {
        let leaves = if matches!(role, Role::Panel | Role::Card) {
            PANEL_LEAVES
        } else {
            1.0
        };
        role.motion(&motion.surfaces)
            .map_or(Style::FadeRise, |motion| {
                Style::Kit(Kit {
                    leaves,
                    ..Kit::new(motion)
                })
            })
    }

    fn leaving(self) -> Self {
        match self {
            Style::Kit(kit) => Style::Kit(kit.leaving()),
            style => style,
        }
    }
}

/// `fluidReveal`: distance the surface starts below its resting place.
pub const FLUID_ENTER_RISE_PX: f32 = 24.0;
/// `fluidReveal`: scale it starts at.
pub const FLUID_ENTER_SCALE: f32 = 0.92;
/// `fluidDismiss`: distance the surface sinks to. Less than it rose — leaving
/// is deliberately not the arrival reversed.
pub const FLUID_EXIT_DROP_PX: f32 = 16.0;
/// `fluidDismiss`: scale it ends at.
pub const FLUID_EXIT_SCALE: f32 = 0.96;
/// `fluidReveal`: 400ms in.
pub const FLUID_ENTER: Duration = Duration::from_millis(400);
/// `fluidDismiss`: 300ms out, shorter than the arrival.
pub const FLUID_EXIT: Duration = Duration::from_millis(300);
/// `fluidReveal`: the point the opacity ramp changes slope, as a fraction of
/// the duration. The content is most of the way readable by here, while the
/// overshoot is still settling.
const FLUID_FADE_KNEE: f32 = 0.4;
/// `fluidReveal`: opacity at the knee.
const FLUID_FADE_KNEE_ALPHA: f32 = 0.8;

/// `COSMIC_HOLD_LAYER_OPEN_MS` stops entrances that many ms in, for harness frame strips.
pub(crate) fn held_open() -> Option<Duration> {
    static HOLD: std::sync::OnceLock<Option<Duration>> = std::sync::OnceLock::new();
    *HOLD.get_or_init(|| {
        std::env::var("COSMIC_HOLD_LAYER_OPEN_MS")
            .ok()?
            .parse()
            .ok()
            .map(Duration::from_millis)
    })
}

/// Per-surface open-animation tracking.
#[derive(Debug, Clone)]
pub struct LayerOpen {
    /// The surface ObjectId this open animation is for.
    pub surface_id: ObjectId,
    /// When the animation started (first buffer commit), back-dated with `back`.
    pub start: Instant,
    /// Motion tokens captured from the theme when the animation began.
    motion: motion::Motion,
    /// Which motion this surface asked for.
    style: Style,
    from: Option<Moving>,
    /// How far in the open begins, for a reversal taking over from a close.
    back: Duration,
    /// Time counted on drawn frames: a slow first frame (a big buffer, a first blur) would
    /// otherwise run the open unseen and show the surface already settled.
    clock: Arc<FrameClock>,
}

impl LayerOpen {
    pub fn style(&self) -> Style {
        self.style
    }

    /// Plays `style` instead, on the same clock.
    pub fn restyle(&mut self, style: Style) {
        self.style = style;
        self.from = None;
    }

    pub fn new(surface_id: ObjectId, motion: motion::Motion) -> Self {
        Self::styled(surface_id, motion, Style::default())
    }

    /// As [`LayerOpen::new`], with an explicit [`Style`].
    pub fn styled(surface_id: ObjectId, motion: motion::Motion, style: Style) -> Self {
        Self {
            surface_id,
            start: Instant::now(),
            motion,
            style,
            from: None,
            back: Duration::ZERO,
            clock: Arc::default(),
        }
    }

    /// Moves the open on to a frame drawn at `now`.
    pub fn tick(&self, now: Instant) {
        self.clock.tick(now);
    }

    /// A [`Style::Kit`] motion taking over at `from`, as motion retargets from the current value.
    pub fn styled_from(
        surface_id: ObjectId,
        motion: motion::Motion,
        style: Style,
        from: Moving,
    ) -> Self {
        Self {
            from: Some(from),
            ..Self::styled(surface_id, motion, style)
        }
    }

    /// How long this style's entrance runs for.
    fn duration(&self) -> Duration {
        match self.style {
            Style::FadeRise => FadeRise::new(self.motion).duration,
            Style::FluidReveal => FLUID_ENTER,
            Style::Kit(kit) => kit.duration,
        }
    }

    /// Create an open whose clock is back-dated by `back_ms`, so it begins at a
    /// non-zero progress. Used to hand off from an in-flight CLOSE seamlessly:
    /// starting the open at linear progress `1 - p` (i.e.
    /// `back_ms = (1 - p) * layer_open`) makes its first frame match the
    /// close's current alpha/scale/offset exactly — because the easing is
    /// point-symmetric about (0.5, 0.5) — so a surface re-shown mid-dismissal
    /// rises the rest of the way instead of snapping to fully hidden first.
    pub fn new_backdated(surface_id: ObjectId, back_ms: u64, motion: motion::Motion) -> Self {
        Self::styled_backdated(surface_id, back_ms, motion, Style::default())
    }

    /// As [`LayerOpen::new_backdated`], with an explicit [`Style`].
    pub fn styled_backdated(
        surface_id: ObjectId,
        back_ms: u64,
        motion: motion::Motion,
        style: Style,
    ) -> Self {
        let now = Instant::now();
        let back = Duration::from_millis(back_ms);
        Self {
            start: now.checked_sub(back).unwrap_or(now),
            back,
            ..Self::styled(surface_id, motion, style)
        }
    }

    /// Time into the open: nothing until its first frame is drawn.
    pub fn elapsed(&self) -> Duration {
        held_open().unwrap_or_else(|| self.back + self.clock.elapsed().unwrap_or_default())
    }

    /// Linear progress through the animation, `0.0` at start to `1.0` at rest.
    fn progress(&self) -> f32 {
        (self.elapsed().as_secs_f32() / self.duration().as_secs_f32()).clamp(0.0, 1.0)
    }

    /// The single eased factor `t ∈ [0,1]` that drives translate and scale.
    /// `0.0` at animation start, `1.0` at rest.
    ///
    /// `FluidReveal` uses icetron's `EASE_OUT_BACK` — the same curve the design
    /// names — which deliberately returns values ABOVE 1.0 partway through. That
    /// overshoot is the effect; anything consuming this must not clamp it.
    pub fn factor(&self) -> f32 {
        match self.style {
            Style::FadeRise => FadeRise::new(self.motion).factor(self.progress()),
            Style::FluidReveal => easing::EASE_OUT_BACK.y_at_x(self.progress()),
            Style::Kit(kit) => kit.progress(self.elapsed()),
        }
    }

    /// Opacity for the surface: `0.0 → 1.0`.
    ///
    /// `FluidReveal` runs opacity on its own two-slope ramp rather than the
    /// eased factor, so the content is readable well before the overshoot has
    /// settled — and so the overshoot above 1.0 never reaches alpha.
    pub fn alpha(&self) -> f32 {
        match self.style {
            Style::FadeRise => self.factor(),
            Style::Kit(_) => self.pose().alpha,
            Style::FluidReveal => {
                let p = self.progress();
                if p < FLUID_FADE_KNEE {
                    p / FLUID_FADE_KNEE * FLUID_FADE_KNEE_ALPHA
                } else {
                    FLUID_FADE_KNEE_ALPHA
                        + (p - FLUID_FADE_KNEE) / (1.0 - FLUID_FADE_KNEE)
                            * (1.0 - FLUID_FADE_KNEE_ALPHA)
                }
            }
        }
    }

    /// Translation offset `(x, y)` in logical pixels.
    /// Starts at `(0, +OPEN_RISE_PX)` (below the resting position) and settles to
    /// `(0, 0)` — i.e. it slides UP.
    pub fn translate_offset(&self) -> (i32, i32) {
        if self.motion.reduced {
            return (0, 0);
        }
        if let Style::Kit(_) = self.style {
            let pose = self.pose();
            return (pose.x.round() as i32, pose.y.round() as i32);
        }
        let t = self.factor();
        let offset = match self.style {
            Style::FadeRise | Style::Kit(_) => FadeRise::offset(t),
            Style::FluidReveal => (1.0 - t) * FLUID_ENTER_RISE_PX,
        };
        (0, offset.round() as i32)
    }

    /// Scale for the surface, rising to `1.0` about its CENTER.
    pub fn scale(&self) -> f32 {
        if self.motion.reduced {
            return 1.0;
        }
        let t = self.factor();
        match self.style {
            Style::FadeRise => FadeRise::scale(t),
            Style::FluidReveal => FLUID_ENTER_SCALE + t * (1.0 - FLUID_ENTER_SCALE),
            Style::Kit(_) => self.pose().scale,
        }
    }

    pub fn pose(&self) -> Pose {
        self.moving().pose
    }

    /// The current pose and its speed, for a reversal to carry on from.
    pub fn moving(&self) -> Moving {
        let moving = match self.style {
            Style::Kit(kit) => {
                let from = self.from.unwrap_or_else(|| Moving::still(kit.enter()));
                kit.toward(from, Pose::REST, self.elapsed())
            }
            _ => {
                let (x, y) = self.translate_offset();
                Moving::still(Pose {
                    alpha: self.alpha(),
                    x: x as f32,
                    y: y as f32,
                    scale: self.scale(),
                })
            }
        };
        Moving {
            pose: moving.pose.still_if(self.motion.reduced),
            ..moving
        }
    }

    /// True while the animation is still running.
    pub fn is_animating(&self) -> bool {
        if let Some(held) = held_open() {
            return held < self.duration();
        }
        // One never drawn (its output asleep, its desktop not shown) still ends.
        let wall = self.start.elapsed();
        let drawn = self.clock.elapsed().map_or(wall, |drawn| self.back + drawn);
        drawn < self.duration() && wall < self.duration() * PENDING_DRAW_LIMIT
    }
}

/// Moves on the opens whose surface `drawn` says this frame drew.
pub fn tick_drawn(opens: &[LayerOpen], now: Instant, drawn: impl Fn(&ObjectId) -> bool) {
    for open in opens.iter().filter(|open| drawn(&open.surface_id)) {
        open.tick(now);
    }
}

/// How many durations an open may wait on frames that draw it before it is let go.
const PENDING_DRAW_LIMIT: u32 = 4;

/// Per-surface close-animation tracking: the EXACT REVERSE of [`LayerOpen`].
///
/// Plays when a fade+rise surface is hidden via the `layer_surface_visibility`
/// protocol (the client sends `HideWindow`, then typically destroys the surface
/// once this completes). The surface stays alive and rendered (from its last
/// committed buffer) for the duration so it can animate OUT — the reverse of the
/// entrance:
/// - translateY: 0 → +6px (slides DOWN, below the resting position)
/// - scale: 1.0 → 0.97 (scales DOWN about CENTER)
/// - opacity: 1 → 0 (fades OUT)
///
/// All three channels are driven from the SAME eased factor so they stay
/// in sync, identical easing to the open.
#[derive(Debug, Clone)]
pub struct LayerClose {
    /// The surface ObjectId this close animation is for.
    pub surface_id: ObjectId,
    /// When the animation started (the `set_surface_hidden(true)` request).
    pub start: Instant,
    /// Motion tokens captured from the theme when the animation began.
    motion: motion::Motion,
    /// Which motion this surface asked for.
    style: Style,
    from: Option<Moving>,
}

impl LayerClose {
    pub fn new(surface_id: ObjectId, motion: motion::Motion) -> Self {
        Self::styled(surface_id, motion, Style::default())
    }

    /// As [`LayerClose::new`], with an explicit [`Style`].
    pub fn styled(surface_id: ObjectId, motion: motion::Motion, style: Style) -> Self {
        Self {
            surface_id,
            start: Instant::now(),
            motion,
            style: style.leaving(),
            from: None,
        }
    }

    pub fn styled_from(
        surface_id: ObjectId,
        motion: motion::Motion,
        style: Style,
        from: Moving,
    ) -> Self {
        Self {
            from: Some(from),
            ..Self::styled(surface_id, motion, style)
        }
    }

    /// How long this style's exit runs for.
    fn duration(&self) -> Duration {
        match self.style {
            Style::FadeRise => self.motion.layer_open,
            Style::FluidReveal => FLUID_EXIT,
            Style::Kit(kit) => kit.duration,
        }
    }

    /// Create a close whose clock is back-dated by `back_ms`, so it begins at a
    /// non-zero progress. Used to hand off from an in-flight OPEN seamlessly:
    /// because the easing is point-symmetric about (0.5, 0.5), starting the
    /// close at linear progress `1 - p` (i.e. `back_ms = (1 - p) * layer_open`)
    /// makes its first frame match the open's current alpha/scale/offset exactly
    /// — no jump when a popover is dismissed mid-entrance. A surface that was
    /// never actually shown (`back_ms == layer_open`) starts already hidden.
    pub fn new_backdated(surface_id: ObjectId, back_ms: u64, motion: motion::Motion) -> Self {
        Self::styled_backdated(surface_id, back_ms, motion, Style::default())
    }

    /// As [`LayerClose::new_backdated`], with an explicit [`Style`].
    pub fn styled_backdated(
        surface_id: ObjectId,
        back_ms: u64,
        motion: motion::Motion,
        style: Style,
    ) -> Self {
        let now = Instant::now();
        let start = now
            .checked_sub(Duration::from_millis(back_ms))
            .unwrap_or(now);
        Self {
            surface_id,
            start,
            motion,
            style: style.leaving(),
            from: None,
        }
    }

    /// Linear progress through the animation, `0.0` at start to `1.0` when hidden.
    fn progress(&self) -> f32 {
        (self.start.elapsed().as_secs_f32() / self.duration().as_secs_f32()).clamp(0.0, 1.0)
    }

    /// The single eased factor `t ∈ [0,1]` driving all three channels.
    /// `0.0` at the start of the close, `1.0` when fully hidden.
    ///
    /// `FluidReveal` leaves on `EASE_IN` — accelerating away, so it never looks
    /// like it settled. Not the entrance reversed: that would decelerate into
    /// the exit and read as hesitation.
    pub fn factor(&self) -> f32 {
        match self.style {
            Style::FadeRise => self.motion.ease_in_out(self.progress()),
            Style::FluidReveal => easing::EASE_IN.y_at_x(self.progress()),
            Style::Kit(kit) => kit.progress(self.start.elapsed()),
        }
    }

    /// Opacity for the surface: `1.0 → 0.0`.
    pub fn alpha(&self) -> f32 {
        match self.style {
            Style::Kit(_) => self.pose().alpha,
            _ => 1.0 - self.factor(),
        }
    }

    /// Translation offset `(x, y)` in logical pixels.
    /// Starts at `(0, 0)` (resting) and settles to `(0, +OPEN_RISE_PX)` — i.e.
    /// it slides DOWN, the reverse of the open's slide-up.
    pub fn translate_offset(&self) -> (i32, i32) {
        if self.motion.reduced {
            return (0, 0);
        }
        if let Style::Kit(_) = self.style {
            let pose = self.pose();
            return (pose.x.round() as i32, pose.y.round() as i32);
        }
        let t = self.factor();
        let drop = match self.style {
            Style::FadeRise | Style::Kit(_) => OPEN_RISE_PX,
            Style::FluidReveal => FLUID_EXIT_DROP_PX,
        };
        (0, (t * drop).round() as i32)
    }

    /// Scale for the surface, falling away about its CENTER.
    pub fn scale(&self) -> f32 {
        if self.motion.reduced {
            return 1.0;
        }
        if let Style::Kit(_) = self.style {
            return self.pose().scale;
        }
        let t = self.factor();
        let to = match self.style {
            Style::FadeRise | Style::Kit(_) => START_SCALE,
            Style::FluidReveal => FLUID_EXIT_SCALE,
        };
        1.0 - t * (1.0 - to)
    }

    pub fn pose(&self) -> Pose {
        self.moving().pose
    }

    /// The current pose and its speed, for a reversal to carry on from.
    pub fn moving(&self) -> Moving {
        let moving = match self.style {
            Style::Kit(kit) => {
                let from = self.from.unwrap_or_else(|| Moving::still(Pose::REST));
                kit.toward(from, kit.exit(), self.start.elapsed())
            }
            _ => {
                let (x, y) = self.translate_offset();
                Moving::still(Pose {
                    alpha: self.alpha(),
                    x: x as f32,
                    y: y as f32,
                    scale: self.scale(),
                })
            }
        };
        Moving {
            pose: moving.pose.still_if(self.motion.reduced),
            ..moving
        }
    }

    /// True while the animation is still running.
    pub fn is_animating(&self) -> bool {
        self.start.elapsed() < self.duration()
    }
}

// The eased factor is `Motion::ease_in_out` (the theme's `--ease-in-out`),
// shared with every other curve consumer via the captured `motion::Motion`.

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comp_theme::CompTheme;

    const TIMES: [u64; 5] = [0, 40, 88, 120, 200];

    fn pose(x: f32, y: f32, scale: f32) -> MotionPose {
        MotionPose { x, y, scale }
    }

    fn role(curve: MotionCurve, enter: MotionPose, exit: MotionPose) -> LayerMotion {
        LayerMotion { curve, enter, exit }
    }

    fn kit() -> motion::SurfaceMotions {
        let snappy = MotionCurve::Spring([400.0, 32.0, 1.0]);
        motion::SurfaceMotions {
            popover: Some(role(snappy, pose(0.0, 6.0, 0.97), pose(0.0, 4.0, 0.97))),
            panel: Some(role(snappy, pose(0.0, 8.0, 0.98), pose(0.0, 6.0, 0.98))),
            control_panel: Some(role(
                MotionCurve::Tween {
                    ms: 160.0,
                    ease: [0.42, 0.0, 0.58, 1.0],
                },
                pose(0.0, 6.0, 0.97),
                pose(0.0, 4.0, 0.97),
            )),
            launcher: Some(role(snappy, pose(0.0, -10.0, 0.97), pose(0.0, -8.0, 0.97))),
            spotlight: Some(role(snappy, pose(0.0, 0.0, 0.97), pose(0.0, 0.0, 0.97))),
            notification: Some(role(
                MotionCurve::Spring([350.0, 25.0, 0.8]),
                pose(24.0, 0.0, 0.97),
                pose(16.0, 0.0, 0.97),
            )),
            context_menu: Some(role(
                MotionCurve::Tween {
                    ms: 120.0,
                    ease: [0.16, 1.0, 0.3, 1.0],
                },
                pose(0.0, -2.0, 0.97),
                pose(0.0, -2.0, 0.98),
            )),
            modal: Some(role(
                MotionCurve::Spring([350.0, 30.0, 1.0]),
                pose(0.0, -8.0, 0.96),
                pose(0.0, -4.0, 0.97),
            )),
            card: Some(role(
                MotionCurve::Tween {
                    ms: 200.0,
                    ease: [0.16, 1.0, 0.3, 1.0],
                },
                pose(0.0, 8.0, 0.97),
                pose(0.0, 8.0, 0.97),
            )),
        }
    }

    /// Read off motion itself: motion-dom's spring and motion-utils' cubicBezier.
    fn motion_truth(role: Role) -> ([f32; 5], Option<u64>) {
        let snappy = ([0.0, 0.207637, 0.595652, 0.787073, 0.993347], Some(473));
        match role {
            Role::Popover | Role::Panel | Role::Launcher | Role::Spotlight => snappy,
            Role::Notification => ([0.0, 0.227870, 0.646824, 0.843486, 1.023697], Some(433)),
            Role::Modal => ([0.0, 0.186741, 0.553639, 0.746477, 0.978180], Some(504)),
            Role::ControlPanel => ([0.0, 0.128941, 0.585682, 0.871059, 1.0], None),
            Role::ContextMenu => ([0.0, 0.902844, 0.997116, 1.0, 1.0], None),
            Role::Card => ([0.0, 0.752126, 0.955169, 0.987965, 1.0], None),
        }
    }

    const ROLES: [Role; 9] = [
        Role::Popover,
        Role::Panel,
        Role::ControlPanel,
        Role::Launcher,
        Role::Spotlight,
        Role::Notification,
        Role::ContextMenu,
        Role::Modal,
        Role::Card,
    ];

    fn kit_motion() -> motion::Motion {
        let mut motion = CompTheme::default().motion;
        motion.surfaces = kit();
        motion
    }

    #[test]
    fn each_role_moves_on_motion_s_curve() {
        let motion = kit_motion();
        for role in ROLES {
            let Style::Kit(kit) = Style::for_role(role, &motion) else {
                panic!("{role:?} has a motion");
            };
            let (truth, done) = motion_truth(role);
            for (ms, want) in TIMES.into_iter().zip(truth) {
                let got = kit.progress(Duration::from_millis(ms));
                // motion solves a cubic bezier to about 1/4096 of its x; springs agree closer.
                assert!(
                    (got - want).abs() < 5e-4,
                    "{role:?} at {ms}ms: {got} vs {want}"
                );
            }
            if let Some(done) = done {
                assert_eq!(
                    kit.duration,
                    Duration::from_millis(done),
                    "{role:?} settles"
                );
            }
        }
    }

    #[test]
    fn an_entrance_runs_from_the_enter_pose_to_rest() {
        let motion = kit_motion();
        for role in ROLES {
            let m = role.motion(&motion.surfaces).unwrap();
            let (truth, _) = motion_truth(role);
            for (ms, p) in TIMES.into_iter().zip(truth) {
                let open = LayerOpen::styled_backdated(
                    ObjectId::null(),
                    ms,
                    motion,
                    Style::for_role(role, &motion),
                );
                let got = open.pose();
                let want_y = m.enter.y * (1.0 - p);
                let want_scale = m.enter.scale + (1.0 - m.enter.scale) * p;
                assert!(
                    (got.y - want_y).abs() < 0.05,
                    "{role:?} at {ms}ms: y {}",
                    got.y
                );
                assert!(
                    (got.x - m.enter.x * (1.0 - p)).abs() < 0.05,
                    "{role:?} at {ms}ms: x"
                );
                assert!(
                    (got.scale - want_scale).abs() < 1e-3,
                    "{role:?} at {ms}ms: scale"
                );
                assert!(
                    (got.alpha - p.min(1.0)).abs() < 1e-2,
                    "{role:?} at {ms}ms: alpha"
                );
                assert_eq!(
                    open.translate_offset(),
                    (got.x.round() as i32, got.y.round() as i32)
                );
            }
        }
    }

    /// What `read` says when it was not interrupted: a pose moves on with the clock, and a busy
    /// computer may stop the test between two of them.
    fn undisturbed<T>(mut read: impl FnMut() -> T) -> T {
        loop {
            let begun = Instant::now();
            let said = read();
            if begun.elapsed() < Duration::from_micros(500) {
                return said;
            }
        }
    }

    #[test]
    fn an_exit_leaves_toward_the_exit_pose() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Popover, &motion);
        let start =
            undisturbed(|| LayerClose::styled_backdated(ObjectId::null(), 0, motion, style).pose());
        assert!((start.alpha - 1.0).abs() < 1e-2);
        let gone = LayerClose::styled_backdated(ObjectId::null(), 2000, motion, style);
        assert!(!gone.is_animating());
        let at_rest = gone.pose();
        assert!(at_rest.alpha < 1e-3);
        assert!(
            (at_rest.y - 4.0).abs() < 0.05,
            "popovers leave 4px low, not 6"
        );
        assert!((at_rest.scale - 0.97).abs() < 1e-3);
    }

    #[test]
    fn a_panel_leaves_sooner_than_it_came() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Panel, &motion);
        let at = |ms| {
            undisturbed(|| {
                let open = LayerOpen::styled_backdated(ObjectId::null(), ms, motion, style);
                let close = LayerClose::styled_backdated(ObjectId::null(), ms, motion, style);
                (open.pose().alpha, 1.0 - close.pose().alpha)
            })
        };
        // The same curve, reached in two thirds of the time.
        assert!((at(120).0 - at(80).1).abs() < 1e-2);
        assert!(at(140).1 > 0.98, "gone before its surface is taken away");
    }

    /// The Ask Kora window's first frame took longer than its open, so it appeared settled with no
    /// rise. The open holds its start pose until drawn, and a stalled frame moves it one step.
    #[test]
    fn an_open_runs_on_the_frames_that_draw_it() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Popover, &motion);
        let open = LayerOpen::styled(ObjectId::null(), motion, style);
        assert_eq!(open.alpha(), 0.0, "nothing drawn yet");
        assert!(open.is_animating());

        let t0 = Instant::now();
        open.tick(t0);
        assert_eq!(open.alpha(), 0.0, "the first frame shows the start");
        open.tick(t0 + Duration::from_millis(400));
        let after_stall = open.alpha();
        assert!(
            after_stall < 0.5,
            "a stall jumped the open to {after_stall}"
        );
        assert!(open.is_animating());
        open.tick(t0 + Duration::from_millis(416));
        assert!(open.alpha() > after_stall, "the next frame moves it on");
        for ms in (432..1600).step_by(16) {
            open.tick(t0 + Duration::from_millis(ms));
        }
        assert!(open.alpha() > 0.99);
        assert!(!open.is_animating());
    }

    /// With two outputs, the other one's 60 Hz frames during this output's slow first frame ran
    /// the open on unseen. Only frames of the output that holds the surface move it.
    #[test]
    fn another_outputs_frames_leave_an_open_alone() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Popover, &motion);
        let opens = [LayerOpen::styled(ObjectId::null(), motion, style)];
        let on_this_output = |_: &ObjectId| true;
        let on_the_other = |_: &ObjectId| false;

        let t0 = Instant::now();
        tick_drawn(&opens, t0, on_this_output);
        for frame in 1..25 {
            tick_drawn(&opens, t0 + Duration::from_millis(frame * 16), on_the_other);
        }
        assert_eq!(opens[0].elapsed(), Duration::ZERO);
        tick_drawn(&opens, t0 + Duration::from_millis(400), on_this_output);
        assert_eq!(opens[0].elapsed(), Duration::from_millis(33));
        assert!(opens[0].alpha() < 0.5);
    }

    /// An open whose surface is never drawn still ends, so redraws stop.
    #[test]
    fn an_open_never_drawn_still_ends() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Popover, &motion);
        let mut open = LayerOpen::styled(ObjectId::null(), motion, style);
        open.start -= open.duration() * PENDING_DRAW_LIMIT;
        assert!(!open.is_animating());
    }

    #[test]
    fn a_reversal_starts_from_the_current_pose() {
        let motion = kit_motion();
        let style = Style::for_role(Role::Launcher, &motion);
        let (reached, start, reopened) = undisturbed(|| {
            let open = LayerOpen::styled_backdated(ObjectId::null(), 40, motion, style);
            let reached = open.moving();
            let close = LayerClose::styled_from(ObjectId::null(), motion, style, reached);
            let start = close.pose();
            let reopen = LayerOpen::styled_from(ObjectId::null(), motion, style, close.moving());
            (reached, start, reopen.pose())
        });
        assert!(
            (start.y - reached.pose.y).abs() < 0.05
                && (start.alpha - reached.pose.alpha).abs() < 1e-2
        );
        assert!((reopened.scale - start.scale).abs() < 1e-3);
    }

    /// Opened, closed, opened and closed again before any of it is done, 120 frames a second: the
    /// spring's pull is all that may change a step, so no turn starts again from rest.
    #[test]
    fn a_turn_keeps_its_speed() {
        let motion = kit_motion();
        let Style::Kit(kit) = Style::for_role(Role::Panel, &motion) else {
            panic!("a panel moves on the kit");
        };
        let frame = |n: u32| Duration::from_secs(1) * n / 120;
        let mut at = Moving::still(kit.enter());
        let mut poses = vec![at.pose];
        for (to, frames) in [
            (Pose::REST, 9),
            (kit.exit(), 5),
            (Pose::REST, 8),
            (kit.exit(), 90),
        ] {
            let from = at;
            for n in 1..=frames {
                let kit = if to == Pose::REST { kit } else { kit.leaving() };
                at = kit.toward(from, to, frame(n));
                poses.push(at.pose);
            }
        }
        let steps: Vec<f32> = poses.windows(2).map(|p| p[1].y - p[0].y).collect();
        let fastest = steps
            .iter()
            .fold(0.0_f32, |most, step| most.max(step.abs()));
        // 8 px of way at 400, and 32 for the speed, over a frame squared; a close is quicker.
        let pull = 400.0 * 8.0 * PANEL_LEAVES * PANEL_LEAVES;
        let most = (pull + 32.0 * PANEL_LEAVES * fastest * 120.0) / (120.0 * 120.0) * 1.1;
        for (n, pair) in steps.windows(2).enumerate() {
            let change = (pair[1] - pair[0]).abs();
            assert!(change <= most, "frame {n}: {change} over {most}");
        }
        let last = poses[poses.len() - 1];
        assert!(last.alpha < 1e-3 && (last.y - 6.0).abs() < 0.05, "{last:?}");
        assert!(poses.iter().all(|pose| (0.0..=1.0).contains(&pose.alpha)));
    }

    #[test]
    fn reduced_motion_fades_in_place() {
        let mut kit_reduced = kit_motion();
        kit_reduced.reduced = true;
        let mut plain_reduced = CompTheme::default().motion;
        plain_reduced.reduced = true;
        let styles = [
            (plain_reduced, Style::FadeRise),
            (plain_reduced, Style::FluidReveal),
            (kit_reduced, Style::for_role(Role::Launcher, &kit_reduced)),
        ];
        for (motion, style) in styles {
            let open = LayerOpen::styled_backdated(ObjectId::null(), 40, motion, style);
            let close = LayerClose::styled_backdated(ObjectId::null(), 40, motion, style);
            for (pose, offset, scale) in [
                (open.pose(), open.translate_offset(), open.scale()),
                (close.pose(), close.translate_offset(), close.scale()),
            ] {
                assert_eq!((pose.x, pose.y, pose.scale), (0.0, 0.0, 1.0), "{style:?}");
                assert_eq!((offset, scale), ((0, 0), 1.0), "{style:?}");
                assert!(
                    pose.alpha > 0.0 && pose.alpha < 1.0,
                    "{style:?} still fades"
                );
            }
        }
    }

    #[test]
    fn popovers_and_menus_the_theme_leaves_alone_move_as_the_kit_s() {
        let motion = CompTheme::default().motion;
        let kit = kit();
        assert_eq!(Role::Popover.motion(&motion.surfaces), kit.popover);
        assert_eq!(Role::ContextMenu.motion(&motion.surfaces), kit.context_menu);
    }

    #[test]
    fn a_role_the_theme_leaves_alone_is_fade_rise() {
        let motion = CompTheme::default().motion;
        let alone = ROLES
            .into_iter()
            .filter(|role| !matches!(role, Role::Popover | Role::ContextMenu));
        for role in alone {
            assert_eq!(role.motion(&motion.surfaces), None);
            assert_eq!(Style::for_role(role, &motion), Style::FadeRise);
        }
        let preset = FadeRise::new(motion);
        for ms in TIMES {
            let open = LayerOpen::styled_backdated(ObjectId::null(), ms, motion, Style::FadeRise);
            let p = (ms as f32 / preset.duration.as_millis() as f32).min(1.0);
            let t = preset.factor(p);
            assert!((open.alpha() - t).abs() < 2e-2, "{ms}ms");
            assert_eq!(
                open.translate_offset().1,
                FadeRise::offset(open.factor()).round() as i32
            );
        }
    }
}
