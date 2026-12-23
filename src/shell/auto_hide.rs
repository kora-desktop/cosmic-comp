// SPDX-License-Identifier: GPL-3.0-only

//! Compositor-driven auto-hide for layer surfaces.
//!
//! When a layer surface registers for auto-hide via the render-offset protocol,
//! the compositor manages its visibility animation internally. This provides
//! smooth 60fps animation synced with the compositor's render loop, eliminating
//! the protocol round-trip latency of client-driven animation.
//!
//! The state machine:
//! - **Visible**: Surface is fully shown (offset = 0).
//! - **HidePending**: Waiting before starting hide animation.
//! - **SlidingOut**: Animate surface off the specified edge.
//! - **Hidden**: Surface is fully off-screen.
//! - **HoverPending**: Cursor hit the edge zone; waiting before showing.
//! - **SlidingIn**: Animate surface back on-screen.

use keyframe::{ease, functions::EaseInOutCubic};
use smithay::reexports::wayland_server::Resource;
use smithay::reexports::wayland_server::Weak;
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};
use std::time::{Duration, Instant};

use crate::backend::render::animations::motion::Motion;

pub use super::edge_reveal::Edge;

// ---------------------------------------------------------------------------
// Constants – matching the tuned values from the dock's previous client-side
// animation, now driven at compositor frame rate.
// ---------------------------------------------------------------------------

/// Delay before starting the hide animation after cursor leaves.
pub const HIDE_DELAY: Duration = Duration::from_millis(500);
/// Delay before starting the show animation after cursor enters edge zone.
pub const SHOW_DELAY: Duration = Duration::from_millis(400);
/// Extra pixels beyond the surface height for the hide offset (shadow/blur).
pub const SHADOW_BUFFER: i32 = 60;

/// Fullscreen reveal is confined to the outermost physical pixel; elsewhere
/// retain the client's configured logical edge zone (as used by the dock).
pub fn edge_zone_height(configured: u32, fullscreen: bool, scale: f64) -> f64 {
    if configured == 0 {
        0.0
    } else if fullscreen {
        1.0 / scale
    } else {
        f64::from(configured)
    }
}

// ---------------------------------------------------------------------------
// Edge enum – matches the protocol's auto_hide_edge enum
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoHideEdge {
    Bottom,
    Top,
    Left,
    Right,
}

impl AutoHideEdge {
    pub fn from_protocol(value: u32) -> Option<Self> {
        match value {
            0 => Some(AutoHideEdge::Bottom),
            1 => Some(AutoHideEdge::Top),
            2 => Some(AutoHideEdge::Left),
            3 => Some(AutoHideEdge::Right),
            _ => None,
        }
    }

    /// The output edge a pointer or touch reveals the surface from.
    pub fn reveal_edge(self) -> Edge {
        match self {
            AutoHideEdge::Bottom => Edge::Bottom,
            AutoHideEdge::Top => Edge::Top,
            AutoHideEdge::Left => Edge::Left,
            AutoHideEdge::Right => Edge::Right,
        }
    }

    /// How far the surface travels to leave the output: its thickness across the edge.
    fn depth(self, size: Size<i32, Logical>) -> i32 {
        if self.reveal_edge().vertical() {
            size.w
        } else {
            size.h
        }
    }
}

/// The strip `thickness` deep along `edge` of `output`, as long as `surface` runs beside it.
pub fn edge_zone_rect<K>(
    edge: AutoHideEdge,
    output: Rectangle<f64, K>,
    surface: Rectangle<f64, K>,
    thickness: f64,
) -> Rectangle<f64, K> {
    let (x, y, w, h) = match edge {
        AutoHideEdge::Bottom => (
            surface.loc.x,
            output.loc.y + output.size.h - thickness,
            surface.size.w,
            thickness,
        ),
        AutoHideEdge::Top => (surface.loc.x, output.loc.y, surface.size.w, thickness),
        AutoHideEdge::Left => (output.loc.x, surface.loc.y, thickness, surface.size.h),
        AutoHideEdge::Right => (
            output.loc.x + output.size.w - thickness,
            surface.loc.y,
            thickness,
            surface.size.h,
        ),
    };
    Rectangle::new((x, y).into(), (w, h).into())
}

/// A reveal strip along an edge, less the stretch another reveal owns there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EdgeZone<K> {
    pub edge: Edge,
    pub rect: Rectangle<f64, K>,
    /// `[start, end)` along the edge that belongs to the fullscreen Halo instead.
    pub ceded: Option<(f64, f64)>,
}

impl<K> EdgeZone<K> {
    /// Whether the strip reaches `along`, measured along its edge.
    pub fn spans(&self, along: f64) -> bool {
        let (start, len) = if self.edge.vertical() {
            (self.rect.loc.y, self.rect.size.h)
        } else {
            (self.rect.loc.x, self.rect.size.w)
        };
        along >= start
            && along < start + len
            && !self
                .ceded
                .is_some_and(|(from, to)| along >= from && along < to)
    }

    pub fn contains(&self, point: Point<f64, K>) -> bool {
        self.rect.contains(point) && self.spans(self.edge.along(point))
    }
}

/// The gap between `surface` and the `edge` of `output` it hides toward, if any.
pub fn margin_rect<K>(
    edge: AutoHideEdge,
    output: Rectangle<i32, K>,
    surface: Rectangle<i32, K>,
) -> Option<Rectangle<i32, K>> {
    let (x, y, w, h) = match edge {
        AutoHideEdge::Bottom => {
            let top = surface.loc.y + surface.size.h;
            let gap = output.loc.y + output.size.h - top;
            (surface.loc.x, top, surface.size.w, gap)
        }
        AutoHideEdge::Top => {
            let gap = surface.loc.y - output.loc.y;
            (surface.loc.x, output.loc.y, surface.size.w, gap)
        }
        AutoHideEdge::Left => {
            let gap = surface.loc.x - output.loc.x;
            (output.loc.x, surface.loc.y, gap, surface.size.h)
        }
        AutoHideEdge::Right => {
            let left = surface.loc.x + surface.size.w;
            let gap = output.loc.x + output.size.w - left;
            (left, surface.loc.y, gap, surface.size.h)
        }
    };
    (w > 0 && h > 0).then(|| Rectangle::new((x, y).into(), (w, h).into()))
}

/// The strip `configured` deep along `edge` that reveals `surface`; none at 0.
pub fn reveal_zone<K>(
    edge: AutoHideEdge,
    configured: u32,
    fullscreen: bool,
    scale: f64,
    output: Rectangle<f64, K>,
    surface: Rectangle<f64, K>,
) -> Option<EdgeZone<K>> {
    (configured != 0).then(|| EdgeZone {
        edge: edge.reveal_edge(),
        rect: edge_zone_rect(
            edge,
            output,
            surface,
            edge_zone_height(configured, fullscreen, scale),
        ),
        ceded: None,
    })
}

/// Whether `pointer` rests where it reveals the surface: its edge zone or its margin.
pub fn pointer_in_reveal<K>(
    pointer: Point<f64, K>,
    zone: Option<&EdgeZone<K>>,
    margin: Option<Rectangle<i32, K>>,
) -> bool {
    zone.is_some_and(|zone| zone.contains(pointer))
        || margin.is_some_and(|margin| margin.to_f64().contains(pointer))
}

// ---------------------------------------------------------------------------
// Mode enum – controls when auto-hide triggers
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoHideMode {
    /// Hide whenever the pointer leaves, on an empty desktop too.
    Always,
    /// Only hide when maximized/fullscreen windows exist on the same output.
    OnMaximize,
    /// Stay visible on the desktop, hiding only while this output has fullscreen content.
    OnFullscreen,
}

impl AutoHideMode {
    pub fn should_hide(self, has_maximized: bool, has_fullscreen: bool) -> bool {
        match self {
            Self::Always => true,
            Self::OnMaximize => has_maximized,
            Self::OnFullscreen => has_fullscreen,
        }
    }

    pub fn from_protocol(value: u32) -> Self {
        match value {
            1 => AutoHideMode::OnMaximize,
            2 => AutoHideMode::OnFullscreen,
            _ => AutoHideMode::Always, // 0 or unknown defaults to Always
        }
    }
}

/// What one output looks like when deciding whether a fullscreen window still
/// owns its screen. The renderer gates the Top layer on the same rule
/// (`has_focused_fullscreen` in `focus::order`), so whatever is drawn over the
/// panel is what may hide it.
#[derive(Debug, Clone, Copy)]
pub struct ScreenOwnership {
    /// Game mode holds this output exclusively for a settled fullscreen game.
    pub game_mode_exclusive: bool,
    /// This output's fullscreen window holds the keyboard.
    pub focus_held: bool,
    /// The fullscreen window is drawn above everything else on its desktop.
    pub fullscreen_on_top: bool,
    /// A shell surface below the Overlay layer holds the keyboard exclusively.
    pub shell_grabs_keyboard: bool,
    /// Whether the workspace overview is open over this output.
    pub overview_is_open: bool,
}

impl ScreenOwnership {
    /// Whether a fullscreen window owns the screen, and so hides the Top layer
    /// and an `OnFullscreen` panel.
    ///
    /// It does while it is the window on top of its desktop, wherever the
    /// keyboard is: a window that moved here from a removed output, or one
    /// whose keyboard went to a hidden card, must not get the shell drawn over
    /// it. Raising another window on its desktop gives the screen back. The
    /// overview and an exclusive shell grab draw over everything, unless the
    /// fullscreen window still holds the keyboard; a game outranks all of it.
    pub fn fullscreen_holds_screen(self) -> bool {
        self.game_mode_exclusive
            || self.focus_held
            || (self.fullscreen_on_top && !self.overview_is_open && !self.shell_grabs_keyboard)
    }
}

// ---------------------------------------------------------------------------
// Visibility state machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum AutoHideVisibility {
    /// Fully visible (factor = 0.0).
    Visible,
    /// Waiting before starting hide animation.
    HidePending { start: Instant },
    /// Actively hiding (sliding off-screen) over `duration`.
    SlidingOut {
        start: Instant,
        from_factor: f32,
        duration: Duration,
        /// Making way for a fullscreen window: the pointer cannot turn it around.
        making_way: bool,
    },
    /// Fully hidden (factor = 1.0).
    Hidden,
    /// Cursor entered edge zone; waiting before showing.
    HoverPending { start: Instant },
    /// Actively showing (sliding on-screen).
    SlidingIn {
        start: Instant,
        from_factor: f32,
        duration: Duration,
    },
}

impl AutoHideVisibility {
    /// Returns the current visibility factor: 0.0 = fully visible, 1.0 = fully hidden.
    pub fn factor(&self) -> f32 {
        match self {
            Self::Visible | Self::HidePending { .. } => 0.0,
            Self::SlidingOut {
                start,
                from_factor,
                duration,
                ..
            } => {
                let t = progress_clamped(*start, *duration);
                let eased = ease(EaseInOutCubic, 0.0_f32, 1.0_f32, t);
                from_factor + (1.0 - from_factor) * eased
            }
            Self::Hidden | Self::HoverPending { .. } => 1.0,
            Self::SlidingIn {
                start,
                from_factor,
                duration,
            } => {
                let t = progress_clamped(*start, *duration);
                let eased = ease_out_back(t);
                from_factor * (1.0 - eased)
            }
        }
    }

    /// True while any animation or pending delay is active.
    pub fn is_animating(&self) -> bool {
        !matches!(self, Self::Visible | Self::Hidden)
    }

    /// Advance the state machine. Returns `true` if a state transition occurred
    /// (callers should send `visibility_changed` events for terminal transitions).
    pub fn update(&mut self, motion: Motion) -> Option<bool> {
        match self {
            Self::HidePending { start } => {
                if start.elapsed() >= HIDE_DELAY {
                    *self = Self::SlidingOut {
                        start: Instant::now(),
                        from_factor: 0.0,
                        duration: motion.panel_hide_travel(),
                        making_way: false,
                    };
                }
                None
            }
            Self::SlidingOut {
                start, duration, ..
            } => {
                if start.elapsed() >= *duration {
                    *self = Self::Hidden;
                    Some(false) // now hidden → visibility_changed(0)
                } else {
                    None
                }
            }
            Self::HoverPending { start } => {
                if start.elapsed() >= SHOW_DELAY {
                    *self = Self::SlidingIn {
                        start: Instant::now(),
                        from_factor: 1.0,
                        duration: motion.panel_travel(),
                    };
                }
                None
            }
            Self::SlidingIn {
                start, duration, ..
            } => {
                if start.elapsed() >= *duration {
                    *self = Self::Visible;
                    Some(true) // now visible → visibility_changed(1)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// [`Self::update`], but reduced motion lands a slide where it is going at once.
    pub fn update_with(&mut self, motion: Motion) -> Option<bool> {
        let changed = self.update(motion);
        if !motion.reduced || changed.is_some() {
            return changed;
        }
        match self {
            Self::SlidingOut { .. } => {
                *self = Self::Hidden;
                Some(false)
            }
            Self::SlidingIn { .. } => {
                *self = Self::Visible;
                Some(true)
            }
            _ => None,
        }
    }

    // -- State transition helpers --

    /// Begin hiding (with optional delay). Call when maximize detected or
    /// cursor leaves the surface while maximized windows exist.
    pub fn start_hide(&mut self, with_delay: bool, motion: Motion) {
        match self {
            Self::Visible => {
                if with_delay {
                    *self = Self::HidePending {
                        start: Instant::now(),
                    };
                } else {
                    *self = Self::SlidingOut {
                        start: Instant::now(),
                        from_factor: 0.0,
                        duration: motion.panel_hide_travel(),
                        making_way: false,
                    };
                }
            }
            Self::SlidingIn { .. } => {
                // Reverse from current position.
                let current = self.factor();
                *self = Self::SlidingOut {
                    start: Instant::now(),
                    from_factor: current,
                    duration: motion.panel_hide_travel(),
                    making_way: false,
                };
            }
            Self::HoverPending { .. } => {
                // Cancel pending show; stay hidden.
                *self = Self::Hidden;
            }
            _ => {} // Already hiding or hidden
        }
    }

    /// Begin showing. Call when cursor enters edge zone while hidden, or
    /// when all maximized/fullscreen windows are gone.
    pub fn start_show(&mut self, with_delay: bool, motion: Motion) {
        match self {
            Self::Hidden => {
                if with_delay {
                    *self = Self::HoverPending {
                        start: Instant::now(),
                    };
                } else {
                    *self = Self::SlidingIn {
                        start: Instant::now(),
                        from_factor: 1.0,
                        duration: motion.panel_travel(),
                    };
                }
            }
            Self::SlidingOut {
                making_way: true, ..
            } if with_delay => {}
            Self::SlidingOut { .. } => {
                // Reverse from current position.
                let current = self.factor();
                *self = Self::SlidingIn {
                    start: Instant::now(),
                    from_factor: current,
                    duration: motion.panel_travel(),
                };
            }
            Self::HidePending { .. } => {
                // Cancel pending hide; stay visible.
                *self = Self::Visible;
            }
            _ => {} // Already showing or visible
        }
    }

    /// The output's windows changed: show once the mode stops hiding, else hide
    /// unless the pointer or a touch holds the surface.
    pub fn follow_output(&mut self, should_hide: bool, held: bool, motion: Motion) {
        if !should_hide {
            self.force_show(motion);
        } else if !held {
            self.start_hide(false, motion);
        }
    }

    /// A fullscreen window took the screen: leave at once, under a resting pointer too.
    pub fn make_way(&mut self, motion: Motion) {
        match self {
            Self::Hidden => {}
            Self::HoverPending { .. } => *self = Self::Hidden,
            Self::SlidingOut { making_way, .. } => *making_way = true,
            Self::Visible | Self::HidePending { .. } | Self::SlidingIn { .. } => {
                *self = Self::SlidingOut {
                    start: Instant::now(),
                    from_factor: self.factor(),
                    duration: motion.panel_hide_travel(),
                    making_way: true,
                };
            }
        }
    }

    /// The pointer left the surface: hide after the delay, unless a touch holds it.
    /// Returns whether the hide started.
    pub fn pointer_left(&mut self, should_hide: bool, touch_held: bool, motion: Motion) -> bool {
        let hide = should_hide && !touch_held;
        if hide {
            self.start_hide(true, motion);
        }
        hide
    }

    /// A new registration: a mapped surface slides out unless the pointer already
    /// holds it; an unmapped one snaps hidden. Returns whether it snapped.
    pub fn arm(&mut self, should_hide: bool, mapped: bool, held: bool, motion: Motion) -> bool {
        if !should_hide || (mapped && held) {
            return false;
        }
        if mapped {
            self.start_hide(false, motion);
            return false;
        }
        *self = Self::Hidden;
        true
    }

    /// Force immediate show (no delay). Used when un-maximize occurs.
    pub fn force_show(&mut self, motion: Motion) {
        match self {
            Self::Hidden | Self::HoverPending { .. } => {
                *self = Self::SlidingIn {
                    start: Instant::now(),
                    from_factor: 1.0,
                    duration: motion.panel_travel(),
                };
            }
            Self::SlidingOut { .. } => {
                let current = self.factor();
                *self = Self::SlidingIn {
                    start: Instant::now(),
                    from_factor: current,
                    duration: motion.panel_travel(),
                };
            }
            Self::HidePending { .. } => {
                *self = Self::Visible;
            }
            _ => {} // Already visible or showing
        }
    }
}

/// The fullscreen window a surface last made way for.
#[derive(Debug)]
pub struct ScreenHolder<T>(Option<T>);

impl<T: PartialEq> ScreenHolder<T> {
    /// A surface registered while `holder` has the screen does not make way for it again.
    pub fn new(holder: Option<T>) -> Self {
        Self(holder)
    }

    /// Whether `holder` newly took the screen. A drag keeps the surface it may drop on,
    /// and the next change asks again.
    pub fn taken_by(&mut self, holder: Option<T>, dragging: bool) -> bool {
        let taken = holder.is_some() && holder != self.0;
        if taken && dragging {
            return false;
        }
        self.0 = holder;
        taken
    }
}

// ---------------------------------------------------------------------------
// Per-surface auto-hide tracking
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct AutoHideSurface {
    /// Weak reference to the underlying wl_surface.
    pub surface: Weak<WlSurface>,
    /// Protocol ID of the wl_surface (for logging).
    pub surface_id: u32,
    /// Which edge the surface hides toward.
    pub edge: AutoHideEdge,
    /// When to trigger auto-hide.
    pub mode: AutoHideMode,
    /// Current animation state.
    pub visibility: AutoHideVisibility,
    /// Whether the cursor is currently over this surface or its edge zone.
    pub cursor_over: bool,
    /// Swiped in by touch: shown until a touch lands outside its client.
    pub touch_held: bool,
    /// The window holding the screen, by its surface: a game may have none here.
    pub screen_holder: ScreenHolder<Option<ObjectId>>,
}

impl AutoHideSurface {
    pub fn new(surface: &WlSurface, edge: AutoHideEdge, mode: AutoHideMode) -> Self {
        Self {
            surface: surface.downgrade(),
            surface_id: surface.id().protocol_id(),
            edge,
            mode,
            visibility: AutoHideVisibility::Visible,
            cursor_over: false,
            touch_held: false,
            screen_holder: ScreenHolder::new(None),
        }
    }

    /// The pointer or a touch keeps it shown.
    pub fn held(&self) -> bool {
        self.cursor_over || self.touch_held
    }

    /// The render offset for the current animation factor, sliding `surface_size`
    /// off its edge.
    pub fn render_offset(&self, surface_size: Size<i32, Logical>) -> (i32, i32) {
        slide_offset(self.edge, surface_size, self.visibility.factor())
    }
}

/// How far a surface of `size` sits off `edge` at `factor` (1 hidden). The show
/// overshoot makes the factor briefly negative (bounce).
pub fn slide_offset(edge: AutoHideEdge, size: Size<i32, Logical>, factor: f32) -> (i32, i32) {
    if factor == 0.0 {
        return (0, 0);
    }
    let travel = ((edge.depth(size) + SHADOW_BUFFER) as f32 * factor).round() as i32;
    match edge {
        AutoHideEdge::Bottom => (0, travel),
        AutoHideEdge::Top => (0, -travel),
        AutoHideEdge::Left => (-travel, 0),
        AutoHideEdge::Right => (travel, 0),
    }
}

// ---------------------------------------------------------------------------
// Easing functions
// ---------------------------------------------------------------------------

/// Ease-out-back: overshoot past the target then settle back for a
/// springy bounce feel.  c1 = 1.2 gives a subtle ~7 % overshoot.
fn ease_out_back(t: f32) -> f32 {
    let c1: f32 = 1.2;
    let c3 = c1 + 1.0;
    1.0 + c3 * (t - 1.0).powi(3) + c1 * (t - 1.0).powi(2)
}

/// Clamped progress ratio for an animation started at `start` with `duration`.
fn progress_clamped(start: Instant, duration: Duration) -> f32 {
    (start.elapsed().as_secs_f32() / duration.as_secs_f32()).min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m() -> Motion {
        crate::comp_theme::CompTheme::default().motion
    }

    #[test]
    fn fullscreen_mode_leaves_normal_and_maximized_desktops_visible() {
        for (_windows, maximized, fullscreen) in [
            (false, false, false),
            (true, false, false),
            (true, true, false),
            (true, true, true),
        ] {
            assert_eq!(
                AutoHideMode::OnFullscreen.should_hide(maximized, fullscreen),
                fullscreen
            );
            assert_eq!(
                AutoHideMode::OnMaximize.should_hide(maximized, fullscreen),
                maximized
            );
            // A taskbar set to hide automatically hides on an empty desktop too.
            assert!(AutoHideMode::Always.should_hide(maximized, fullscreen));
        }
        assert_eq!(AutoHideMode::from_protocol(2), AutoHideMode::OnFullscreen);
        assert_eq!(
            crate::wayland::protocols::layer_auto_hide::layer_auto_hide_v1::Mode::OnFullscreen
                as u32,
            2
        );
    }

    fn owns(focus_held: bool, on_top: bool, grab: bool, overview: bool, game: bool) -> bool {
        ScreenOwnership {
            game_mode_exclusive: game,
            focus_held,
            fullscreen_on_top: on_top,
            shell_grabs_keyboard: grab,
            overview_is_open: overview,
        }
        .fullscreen_holds_screen()
    }

    /// Raising another window over the fullscreen one gives the screen back to
    /// the shell, so an `OnFullscreen` panel must reappear.
    #[test]
    fn a_window_raised_over_the_fullscreen_one_brings_the_panel_back() {
        assert!(!owns(false, false, false, false, false));
        let holds = owns(false, false, false, false, false);
        assert!(!AutoHideMode::OnFullscreen.should_hide(true, holds));
        assert!(
            AutoHideMode::OnMaximize.should_hide(true, holds),
            "a maximized window still hides an OnMaximize panel"
        );
    }

    /// A fullscreen window moved from a removed output came on screen while the
    /// keyboard stayed on a card, and the bar and the card were drawn over it.
    #[test]
    fn a_fullscreen_window_on_top_holds_the_screen_without_the_keyboard() {
        assert!(owns(false, true, false, false, false));
        assert!(
            AutoHideMode::OnFullscreen.should_hide(true, owns(false, true, false, false, false))
        );
        assert!(owns(true, true, false, false, false));
    }

    /// The overview and an exclusive shell grab draw over everything, so they
    /// give the screen back, unless the fullscreen window still has the keyboard.
    #[test]
    fn the_overview_and_a_shell_grab_release_the_screen() {
        assert!(!owns(false, true, false, true, false));
        assert!(!owns(false, true, true, false, false));
        assert!(owns(true, true, false, true, false));
    }

    /// A settled fullscreen game holds its output whatever else happens.
    #[test]
    fn game_mode_outranks_everything() {
        for bits in 0..16u8 {
            let bit = |n: u8| bits & (1 << n) != 0;
            assert!(owns(bit(0), bit(1), bit(2), bit(3), true));
        }
    }

    #[test]
    fn fullscreen_bottom_trigger_is_one_physical_pixel_at_every_scale() {
        use smithay::utils::{Logical, Point, Rectangle};
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let height = edge_zone_height(4, true, scale);
            let edge = Rectangle::<f64, Logical>::new(
                (1920.0, 1080.0 - height).into(),
                (1920.0, height).into(),
            );
            assert!(edge.contains(Point::from((2100.0, 1080.0 - 0.5 / scale))));
            assert!(!edge.contains(Point::from((2100.0, 1080.0 - 1.1 / scale))));
            assert!(!edge.contains(Point::from((1800.0, 1080.0 - 0.5 / scale))));
            assert!(!edge.contains(Point::from((2100.0, 1080.0))));
            assert_eq!(edge_zone_height(4, false, scale), 4.0);
            assert_eq!(edge_zone_height(0, true, scale), 0.0);
        }
    }

    #[test]
    fn every_protocol_edge_is_known_and_slides_off_its_own_side() {
        let edges = [
            (0, AutoHideEdge::Bottom, (0, 1)),
            (1, AutoHideEdge::Top, (0, -1)),
            (2, AutoHideEdge::Left, (-1, 0)),
            (3, AutoHideEdge::Right, (1, 0)),
        ];
        for (value, edge, (dx, dy)) in edges {
            assert_eq!(AutoHideEdge::from_protocol(value), Some(edge));
            // A side bar is 72 wide and spans the output; a bottom or top one is 56 high.
            let size = if edge.reveal_edge().vertical() {
                Size::from((72, 1080))
            } else {
                Size::from((1920, 56))
            };
            assert_eq!(slide_offset(edge, size, 0.0), (0, 0));
            let depth = if dx != 0 { 72 } else { 56 } + SHADOW_BUFFER;
            assert_eq!(
                slide_offset(edge, size, 1.0),
                (dx * depth, dy * depth),
                "{edge:?}"
            );
            let (ox, oy) = slide_offset(edge, size, -0.05);
            assert!(
                ox * dx + oy * dy < 0,
                "{edge:?}: the bounce overshoots inward"
            );
        }
        assert_eq!(AutoHideEdge::from_protocol(4), None);
    }

    /// On a second output at x=1920, each strip lies on the bar's own edge of
    /// that output and runs only beside the bar.
    #[test]
    fn edge_zones_lie_on_the_bars_edge_of_its_own_output() {
        let output = Rectangle::<f64, Logical>::new((1920.0, 0.0).into(), (1280.0, 800.0).into());
        let zone = |edge, surface: Rectangle<f64, Logical>| EdgeZone {
            edge: AutoHideEdge::reveal_edge(edge),
            rect: edge_zone_rect(edge, output, surface, 4.0),
            ceded: None,
        };
        let bottom = zone(
            AutoHideEdge::Bottom,
            Rectangle::new((1920.0, 744.0).into(), (1280.0, 56.0).into()),
        );
        assert!(bottom.contains((2500.0, 797.0).into()));
        assert!(!bottom.contains((2500.0, 795.0).into()));
        assert!(!bottom.contains((1500.0, 797.0).into()), "another output");

        let top = zone(
            AutoHideEdge::Top,
            Rectangle::new((2000.0, 0.0).into(), (600.0, 56.0).into()),
        );
        assert!(top.contains((2100.0, 3.0).into()));
        assert!(!top.contains((2100.0, 4.0).into()));
        assert!(!top.contains((2700.0, 0.0).into()), "past the bar's end");

        let left = zone(
            AutoHideEdge::Left,
            Rectangle::new((1920.0, 0.0).into(), (72.0, 800.0).into()),
        );
        assert!(left.contains((1920.0, 400.0).into()));
        assert!(left.contains((1923.9, 799.0).into()));
        assert!(!left.contains((1924.0, 400.0).into()));
        assert!(
            !left.contains((1919.0, 400.0).into()),
            "the output to the left"
        );
        assert!(left.spans(10.0) && !left.spans(800.0));

        let right = zone(
            AutoHideEdge::Right,
            Rectangle::new((3128.0, 0.0).into(), (72.0, 800.0).into()),
        );
        assert!(right.contains((3199.0, 400.0).into()));
        assert!(right.contains((3196.0, 0.0).into()));
        assert!(!right.contains((3195.0, 400.0).into()));
        assert!(!right.contains((3200.0, 400.0).into()));
    }

    /// Over a fullscreen window the Halo keeps the stretch of the top edge above
    /// its pill; a top bar reveals from the rest, so one push never shows both.
    #[test]
    fn a_top_bar_leaves_the_halos_stretch_of_the_edge_to_the_halo() {
        let output = Rectangle::<f64, Logical>::new((0.0, 0.0).into(), (1920.0, 1080.0).into());
        let surface = Rectangle::new((0.0, 0.0).into(), (1920.0, 56.0).into());
        let thickness = edge_zone_height(4, true, 1.5);
        let zone = EdgeZone {
            edge: Edge::Top,
            rect: edge_zone_rect(AutoHideEdge::Top, output, surface, thickness),
            ceded: Some((760.0, 1160.0)),
        };
        assert!(zone.contains((100.0, 0.5).into()));
        assert!(zone.contains((1919.0, 0.5).into()));
        assert!(!zone.contains((760.0, 0.5).into()), "the Halo's");
        assert!(!zone.contains((1159.0, 0.5).into()), "the Halo's");
        assert!(zone.contains((1160.0, 0.5).into()));
        assert!(
            !zone.contains((100.0, 0.7).into()),
            "one physical pixel in fullscreen"
        );
    }

    #[test]
    fn a_floating_bar_keeps_its_margin_to_its_own_edge() {
        let output = Rectangle::<i32, Logical>::new((1920, 0).into(), (1280, 800).into());
        let at = |x, y, w, h| Rectangle::<i32, Logical>::new((x, y).into(), (w, h).into());
        assert_eq!(
            margin_rect(AutoHideEdge::Bottom, output, at(1920, 734, 1280, 56)),
            Some(at(1920, 790, 1280, 10))
        );
        assert_eq!(
            margin_rect(AutoHideEdge::Top, output, at(1920, 10, 1280, 56)),
            Some(at(1920, 0, 1280, 10))
        );
        assert_eq!(
            margin_rect(AutoHideEdge::Left, output, at(1930, 0, 72, 800)),
            Some(at(1920, 0, 10, 800))
        );
        assert_eq!(
            margin_rect(AutoHideEdge::Right, output, at(3118, 0, 72, 800)),
            Some(at(3190, 0, 10, 800))
        );
        assert_eq!(
            margin_rect(AutoHideEdge::Left, output, at(1920, 0, 72, 800)),
            None,
            "flush"
        );
    }

    /// A touch has no pointer to leave with: its hold alone keeps a swiped-in
    /// surface up through window changes and pointer leaves.
    #[test]
    fn a_touch_hold_keeps_a_revealed_surface_until_released() {
        let mut visibility = AutoHideVisibility::Hidden;
        visibility.start_show(false, m());
        visibility.follow_output(true, true, m());
        assert!(matches!(visibility, AutoHideVisibility::SlidingIn { .. }));
        assert!(!visibility.pointer_left(true, true, m()));
        assert!(matches!(visibility, AutoHideVisibility::SlidingIn { .. }));

        visibility.follow_output(true, false, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingOut { .. }),
            "released, it hides"
        );
        visibility.follow_output(false, false, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingIn { .. }),
            "a mode that stops hiding shows it"
        );
    }

    #[test]
    fn a_pointer_resting_in_the_reveal_at_registration_holds_the_surface() {
        let output = Rectangle::<i32, Logical>::new((0, 0).into(), (1280, 800).into());
        let bar = Rectangle::<i32, Logical>::new((400, 734).into(), (480, 56).into());
        let margin = margin_rect(AutoHideEdge::Bottom, output, bar);
        let zone = EdgeZone {
            edge: AutoHideEdge::Bottom.reveal_edge(),
            rect: edge_zone_rect(AutoHideEdge::Bottom, output.to_f64(), bar.to_f64(), 2.0),
            ceded: None,
        };
        let rests = |x: f64, y: f64| pointer_in_reveal((x, y).into(), Some(&zone), margin);
        assert!(rests(500.0, 799.0), "on the edge row");
        assert!(rests(500.0, 792.0), "in the margin");
        assert!(
            !rests(500.0, 760.0),
            "on the bar is the surface's own hover"
        );
        assert!(!rests(100.0, 799.0), "beside the bar");

        let mut held = AutoHideVisibility::Visible;
        assert!(!held.arm(true, true, true, m()));
        assert!(
            matches!(held, AutoHideVisibility::Visible),
            "the pointer holds it"
        );
        let mut free = AutoHideVisibility::Visible;
        assert!(!free.arm(true, true, false, m()));
        assert!(matches!(free, AutoHideVisibility::SlidingOut { .. }));
        let mut unmapped = AutoHideVisibility::Visible;
        assert!(
            unmapped.arm(true, false, false, m()),
            "startup snaps hidden"
        );
        assert!(matches!(unmapped, AutoHideVisibility::Hidden));
        let mut shown = AutoHideVisibility::Visible;
        assert!(!shown.arm(false, true, false, m()));
        assert!(matches!(shown, AutoHideVisibility::Visible));
    }

    /// The panel unsets auto-hide while its menu is open (its committed zone drops to 0)
    /// and sets it again when a click on the edge row closes the menu.
    #[test]
    fn an_edge_click_that_closes_the_menu_keeps_the_bar() {
        let output = Rectangle::<i32, Logical>::new((0, 0).into(), (1280, 800).into());
        // The panel's surface reaches past the edge to hold its shadow: no margin.
        let bar = Rectangle::<i32, Logical>::new((0, 714).into(), (1280, 100).into());
        let margin = margin_rect(AutoHideEdge::Bottom, output, bar);
        assert_eq!(margin, None);
        let zone = |configured| {
            reveal_zone(
                AutoHideEdge::Bottom,
                configured,
                false,
                1.5,
                output.to_f64(),
                bar.to_f64(),
            )
        };
        let edge_row = (640.0, 799.5).into();

        let committed = zone(0);
        assert!(
            !pointer_in_reveal(edge_row, committed.as_ref(), margin),
            "the committed zone after an unset misses the pointer"
        );
        let mut slid = AutoHideVisibility::Visible;
        slid.arm(true, true, false, m());
        assert!(matches!(slid, AutoHideVisibility::SlidingOut { .. }));

        let requested = zone(4);
        let held = pointer_in_reveal(edge_row, requested.as_ref(), margin);
        assert!(held, "the zone the registration asks for holds the bar");
        let mut kept = AutoHideVisibility::Visible;
        assert!(!kept.arm(true, true, held, m()));
        assert_eq!(kept.update(m()), None);
        assert!(matches!(kept, AutoHideVisibility::Visible));
        assert!(!pointer_in_reveal(
            (640.0, 400.0).into(),
            requested.as_ref(),
            margin
        ));
    }

    /// An app opened from the bar goes fullscreen while the pointer still rests on the bar.
    #[test]
    fn a_new_fullscreen_window_sends_the_bar_away_under_the_pointer() {
        let mut visibility = AutoHideVisibility::Visible;
        visibility.make_way(m());
        assert!(matches!(visibility, AutoHideVisibility::SlidingOut { .. }));
        visibility.start_show(true, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingOut { .. }),
            "the pointer catches the sliding bar and does not bring it back"
        );
        visibility.start_show(false, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingIn { .. }),
            "a touch swipe does"
        );
    }

    #[test]
    fn the_edge_reveals_a_bar_that_made_way() {
        let mut visibility = AutoHideVisibility::Visible;
        visibility.make_way(m());
        let reduced = Motion {
            reduced: true,
            ..m()
        };
        assert_eq!(visibility.update_with(reduced), Some(false));
        visibility.start_show(true, m());
        assert!(matches!(
            visibility,
            AutoHideVisibility::HoverPending { .. }
        ));
        visibility.make_way(m());
        assert!(matches!(visibility, AutoHideVisibility::Hidden));
    }

    #[test]
    fn making_way_ends_a_pending_hide_and_a_reveal() {
        let mut pending = AutoHideVisibility::Visible;
        pending.start_hide(true, m());
        pending.make_way(m());
        assert!(matches!(pending, AutoHideVisibility::SlidingOut { .. }));
        let mut revealing = AutoHideVisibility::Hidden;
        revealing.start_show(false, m());
        revealing.make_way(m());
        assert!(matches!(revealing, AutoHideVisibility::SlidingOut { .. }));
    }

    /// Only a window that newly takes the screen counts, so a bar revealed over it stays.
    #[test]
    fn a_bar_makes_way_once_per_fullscreen_window() {
        let mut holder = ScreenHolder::new(None);
        assert!(!holder.taken_by(None, false));
        assert!(holder.taken_by(Some(1), false));
        assert!(!holder.taken_by(Some(1), false), "still the same window");
        assert!(
            holder.taken_by(Some(2), false),
            "another one came to the front"
        );
        assert!(!holder.taken_by(None, false), "it left the screen");
        assert!(holder.taken_by(Some(2), false), "and came back");
        assert!(
            !ScreenHolder::new(Some(1)).taken_by(Some(1), false),
            "registered over it"
        );
    }

    /// A game grabs the pointer and may have no fullscreen window of its own here.
    #[test]
    fn a_game_takes_the_screen_without_a_window() {
        let mut holder = ScreenHolder::new(None);
        assert!(holder.taken_by(Some(None), false));
        assert!(!holder.taken_by(Some(None), false));
        assert!(holder.taken_by(Some(Some(1)), false));
    }

    #[test]
    fn a_drag_keeps_the_bar_until_the_next_change() {
        let mut holder = ScreenHolder::new(None);
        assert!(!holder.taken_by(Some(1), true));
        assert!(holder.taken_by(Some(1), false));
    }

    #[test]
    fn the_pointer_leaving_hides_after_the_delay() {
        let mut visibility = AutoHideVisibility::Visible;
        assert!(
            !visibility.pointer_left(false, false, m()),
            "nothing to hide for"
        );
        assert!(matches!(visibility, AutoHideVisibility::Visible));
        assert!(visibility.pointer_left(true, false, m()));
        assert!(matches!(visibility, AutoHideVisibility::HidePending { .. }));
    }

    #[test]
    fn leaving_and_reentering_revealed_panel_respects_hide_delay() {
        let mut visibility = AutoHideVisibility::Visible;
        visibility.start_hide(true, m());
        assert!(matches!(visibility, AutoHideVisibility::HidePending { .. }));
        visibility.start_show(true, m());
        assert!(matches!(visibility, AutoHideVisibility::Visible));
        visibility.start_hide(false, m());
        assert!(matches!(visibility, AutoHideVisibility::SlidingOut { .. }));
        visibility.force_show(m());
        assert!(matches!(visibility, AutoHideVisibility::SlidingIn { .. }));
    }

    #[test]
    fn reduced_motion_lands_a_slide_at_once() {
        let mut visibility = AutoHideVisibility::Visible;
        visibility.start_hide(false, m());
        assert_eq!(
            visibility.update_with(Motion {
                reduced: true,
                ..m()
            }),
            Some(false)
        );
        assert!(matches!(visibility, AutoHideVisibility::Hidden));
        visibility.start_show(false, m());
        assert_eq!(
            visibility.update_with(Motion {
                reduced: true,
                ..m()
            }),
            Some(true)
        );
        assert!(matches!(visibility, AutoHideVisibility::Visible));
    }

    // The design slides the bar in on `slow` and out on `slower`.
    #[test]
    fn the_bar_slides_in_on_slow_and_out_on_slower() {
        let mut visibility = AutoHideVisibility::Visible;
        visibility.start_hide(false, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingOut { duration, .. } if duration == m().panel_hide)
        );
        let mut visibility = AutoHideVisibility::Hidden;
        visibility.start_show(false, m());
        assert!(
            matches!(visibility, AutoHideVisibility::SlidingIn { duration, .. } if duration == m().panel_slide)
        );
    }
}
