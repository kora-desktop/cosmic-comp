// SPDX-License-Identifier: GPL-3.0-only

//! How an app window opens and closes, following the design's window frame: it opens from 90%
//! (or out of the place that launched it) on the window spring while fading in, and closes on
//! its last frame, shrinking to 98% and sinking 4px as it fades on the close spring.
//! It sharpens out of a soft blur as it opens and blurs away as it closes. Reduced motion keeps
//! a short fade.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use smithay::utils::{IsAlive, Logical, Point, Rectangle, Size};

use crate::backend::render::animations::motion::{Motion, Spring, SpringParams};

/// Scale a window opens from when nothing launched it from a known place.
pub const OPEN_SCALE: f64 = 0.9;
/// Scale a closing window shrinks to.
pub const CLOSE_SCALE: f64 = 0.98;
/// How far a closing window sinks, in logical px.
pub const CLOSE_SINK: f64 = 4.0;
/// The size a launch point (an icon the person clicked) is taken to have, in logical px.
pub const LAUNCH_ICON: i32 = 48;

/// The most one drawn frame moves an open on: a longer stall pauses it rather than skip its start.
const MAX_FRAME_STEP: Duration = Duration::from_millis(33);

/// An open's time, counted on the frames that draw it. A window whose first frames are slow
/// to draw still shows its start instead of appearing nearly grown.
#[derive(Debug, Default)]
pub struct FrameClock(Mutex<Option<(Instant, Duration)>>);

impl FrameClock {
    /// The open's time at a frame drawn at `now`.
    pub fn tick(&self, now: Instant) -> Duration {
        let mut clock = self.0.lock().unwrap();
        let elapsed = match *clock {
            Some((last, elapsed)) => {
                elapsed + now.saturating_duration_since(last).min(MAX_FRAME_STEP)
            }
            None => Duration::ZERO,
        };
        *clock = Some((now, elapsed));
        elapsed
    }

    /// The time of the last frame drawn, if any.
    pub fn elapsed(&self) -> Option<Duration> {
        self.0.lock().unwrap().map(|(_, elapsed)| elapsed)
    }

    pub fn reset(&self) {
        *self.0.lock().unwrap() = None;
    }
}

/// Where a window is drawn and how opaque.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pose {
    pub rect: Rectangle<f64, Logical>,
    pub alpha: f32,
    /// How far the blur has cleared: 0 at full strength, 1 gone.
    pub settled: f32,
}

/// One open or close, timed from the theme.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    spring: SpringParams,
    /// Reduced motion: a linear fade this long, nothing else.
    fade: Option<Duration>,
}

impl Timing {
    pub fn open(motion: &Motion, reduced: bool) -> Self {
        Self {
            spring: motion.window_spring,
            fade: reduced.then_some(motion.layer_fade_out),
        }
    }

    /// A window opening out of the desktop widget that launched it, on the design's opening spring.
    pub fn summon(motion: &Motion, reduced: bool) -> Self {
        Self {
            spring: motion.summon_spring,
            fade: reduced.then_some(motion.layer_fade_out),
        }
    }

    /// An app window's open: [`Timing::summon`] when a desktop widget launched it.
    pub fn opening(motion: &Motion, reduced: bool, summoned: bool) -> Self {
        if summoned {
            Self::summon(motion, reduced)
        } else {
            Self::open(motion, reduced)
        }
    }

    pub fn close(motion: &Motion, reduced: bool) -> Self {
        Self {
            spring: motion.close_spring,
            fade: reduced.then_some(motion.layer_fade_out),
        }
    }

    pub fn reduced(&self) -> bool {
        self.fade.is_some()
    }

    fn spring(&self) -> Spring {
        Spring {
            from: 0.0,
            to: 1.0,
            initial_velocity: 0.0,
            params: self.spring,
        }
    }

    pub fn duration(&self) -> Duration {
        self.fade.unwrap_or_else(|| self.spring().duration())
    }

    /// Progress from 0 to 1 at `elapsed`; `None` once it is over.
    pub fn progress(&self, elapsed: Duration) -> Option<f64> {
        if elapsed >= self.duration() {
            return None;
        }
        Some(match self.fade {
            Some(fade) => elapsed.as_secs_f64() / fade.as_secs_f64().max(f64::EPSILON),
            None => self.spring().value_at(elapsed),
        })
    }
}

fn scaled_about(
    rect: Rectangle<f64, Logical>,
    scale: f64,
    centre: Point<f64, Logical>,
) -> Rectangle<f64, Logical> {
    let size = Size::from((rect.size.w * scale, rect.size.h * scale));
    Rectangle::new(
        Point::from((centre.x - size.w / 2.0, centre.y - size.h / 2.0)),
        size,
    )
}

fn centre(rect: Rectangle<f64, Logical>) -> Point<f64, Logical> {
    Point::from((
        rect.loc.x + rect.size.w / 2.0,
        rect.loc.y + rect.size.h / 2.0,
    ))
}

/// The opening window `to` at progress `p`, grown out of `from` when it was launched from there.
pub fn open_pose(
    p: f64,
    to: Rectangle<f64, Logical>,
    from: Option<Rectangle<f64, Logical>>,
    reduced: bool,
) -> Pose {
    let alpha = p.clamp(0.0, 1.0) as f32;
    if reduced {
        return Pose {
            rect: to,
            alpha,
            settled: 1.0,
        };
    }
    let (start_scale, start_centre) = match from {
        Some(from) if to.size.w > 0.0 && to.size.h > 0.0 => (
            (from.size.w / to.size.w)
                .min(from.size.h / to.size.h)
                .clamp(0.0, 1.0),
            centre(from),
        ),
        _ => (OPEN_SCALE, centre(to)),
    };
    let scale = start_scale + (1.0 - start_scale) * p;
    let end = centre(to);
    let at = Point::from((
        start_centre.x + (end.x - start_centre.x) * p,
        start_centre.y + (end.y - start_centre.y) * p,
    ));
    Pose {
        rect: scaled_about(to, scale, at),
        alpha,
        settled: p.clamp(0.0, 1.0) as f32,
    }
}

/// The closing window, last seen at `at`, at progress `p`.
pub fn close_pose(p: f64, at: Rectangle<f64, Logical>, reduced: bool) -> Pose {
    let alpha = (1.0 - p).clamp(0.0, 1.0) as f32;
    if reduced {
        return Pose {
            rect: at,
            alpha,
            settled: 1.0,
        };
    }
    let mut c = centre(at);
    c.y += CLOSE_SINK * p;
    Pose {
        rect: scaled_about(at, 1.0 - (1.0 - CLOSE_SCALE) * p, c),
        alpha,
        settled: alpha,
    }
}

/// A new tiled window at progress `p` of the tiling layout's own animation: it grows from
/// `OPEN_SCALE` about its tile's centre, while the layout fades it in.
pub fn tiled_open_rect<C>(p: f64, tile: Rectangle<i32, C>) -> Rectangle<i32, C> {
    let scale = OPEN_SCALE + (1.0 - OPEN_SCALE) * p.clamp(0.0, 1.0);
    let size = Size::<f64, C>::from((tile.size.w as f64 * scale, tile.size.h as f64 * scale));
    let x = tile.loc.x as f64 + (tile.size.w as f64 - size.w) / 2.0;
    let y = tile.loc.y as f64 + (tile.size.h as f64 - size.h) / 2.0;
    Rectangle::new(
        Point::from((x.round() as i32, y.round() as i32)),
        Size::from((size.w.round() as i32, size.h.round() as i32)),
    )
}

/// The icon-sized place a launch at `point` came from.
pub fn launch_rect(point: Point<i32, Logical>) -> Rectangle<i32, Logical> {
    Rectangle::new(
        point - Point::from((LAUNCH_ICON / 2, LAUNCH_ICON / 2)),
        Size::from((LAUNCH_ICON, LAUNCH_ICON)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A launch whose first frame stalls (a slow first draw) still shows the window small at its
    /// launcher on the frames after, rather than jumping most of the way.
    #[test]
    fn a_stall_pauses_an_open_instead_of_skipping_its_start() {
        let clock = FrameClock::default();
        let t0 = Instant::now();
        assert_eq!(clock.elapsed(), None);
        assert_eq!(clock.tick(t0), Duration::ZERO);
        let stalled = clock.tick(t0 + Duration::from_millis(400));
        assert_eq!(stalled, MAX_FRAME_STEP);
        let next = clock.tick(t0 + Duration::from_millis(416));
        assert_eq!(next, MAX_FRAME_STEP + Duration::from_millis(16));
        assert_eq!(clock.elapsed(), Some(next));

        let timing = Timing::summon(&motion(), false);
        let p = timing.progress(next).unwrap();
        assert!(
            p < 0.3,
            "two frames after a stall the open is already {p} along"
        );

        clock.reset();
        assert_eq!(clock.tick(t0 + Duration::from_secs(1)), Duration::ZERO);
    }

    /// GPUs by number, 0 the primary. A look drawn on another GPU than the output's next
    /// frames is skipped by the renderer, and the window just vanishes.
    #[test]
    fn a_closing_look_is_drawn_on_the_gpu_its_output_draws_next() {
        assert_eq!(close_look_node(Some(0), Some(0), &[0]), Some(0));
        // On the second GPU's output the primary composites while a window of its is left.
        assert_eq!(close_look_node(Some(0), Some(1), &[0]), Some(0));
        // Once the last one closes, or the rest are its own, that GPU draws alone.
        assert_eq!(close_look_node(Some(0), Some(1), &[]), Some(1));
        assert_eq!(close_look_node(Some(0), Some(1), &[1, 0]), Some(1));
        // An output without a device of its own.
        assert_eq!(close_look_node(Some(0), None, &[]), Some(0));
    }

    /// With no GPU the look is the output's device's: the standalone software renderer,
    /// which `None` selects, shares no textures with any output.
    #[test]
    fn without_a_gpu_a_closing_look_is_drawn_on_the_outputs_device() {
        assert_eq!(close_look_node(None, Some(1), &[]), Some(1));
        assert_eq!(close_look_node(None::<u8>, None, &[]), None);
    }

    fn motion() -> Motion {
        crate::comp_theme::CompTheme::default().motion
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rectangle<f64, Logical> {
        Rectangle::new(Point::from((x, y)), Size::from((w, h)))
    }

    #[test]
    fn open_starts_small_and_clear_and_lands_in_place() {
        let to = rect(100.0, 100.0, 800.0, 600.0);
        let start = open_pose(0.0, to, None, false);
        assert_eq!(start.alpha, 0.0);
        assert!((start.rect.size.w - 720.0).abs() < 1e-6);
        assert_eq!(centre(start.rect), centre(to));
        assert_eq!(open_pose(1.0, to, None, false).rect, to);
    }

    #[test]
    fn open_grows_out_of_its_launch_place() {
        let to = rect(400.0, 200.0, 800.0, 600.0);
        let icon = rect(20.0, 1000.0, 48.0, 48.0);
        let start = open_pose(0.0, to, Some(icon), false);
        assert_eq!(centre(start.rect), centre(icon));
        assert!(start.rect.size.h <= 48.0 + 1e-6);
        let mid = open_pose(0.5, to, Some(icon), false);
        assert!(mid.rect.size.w > start.rect.size.w && mid.rect.size.w < to.size.w);
        assert_eq!(open_pose(1.0, to, Some(icon), false).rect, to);
    }

    // The design's Ask Kora frames: a 126x40 widget at (1770, 968), Chat landing on 1040x694.
    #[test]
    fn a_widget_launch_starts_as_the_widget_and_fades_in() {
        let to = rect(440.0, 193.0, 1040.0, 694.0);
        let widget = rect(1770.0, 968.0, 126.0, 40.0);
        let start = open_pose(0.0, to, Some(widget), false);
        assert_eq!(start.alpha, 0.0);
        assert_eq!(centre(start.rect), centre(widget));
        assert!((start.rect.size.h - 40.0).abs() < 1e-6);
        let mid = open_pose(0.5, to, Some(widget), false);
        assert_eq!(mid.alpha, 0.5);
        assert!(mid.rect.size.w / mid.rect.size.h - to.size.w / to.size.h < 1e-9);
    }

    #[test]
    fn a_summon_runs_on_the_summon_spring() {
        let m = motion();
        let summon = Spring {
            from: 0.0,
            to: 1.0,
            initial_velocity: 0.0,
            params: m.summon_spring,
        };
        assert_eq!(Timing::summon(&m, false).duration(), summon.duration());
        assert!(Timing::summon(&m, true).reduced());
    }

    #[test]
    fn close_shrinks_a_little_sinks_and_fades() {
        let at = rect(0.0, 0.0, 1000.0, 500.0);
        let end = close_pose(1.0, at, false);
        assert_eq!(end.alpha, 0.0);
        assert!((end.rect.size.w - 980.0).abs() < 1e-6);
        assert!((centre(end.rect).y - (250.0 + CLOSE_SINK)).abs() < 1e-6);
        assert_eq!(close_pose(0.0, at, false).rect, at);
    }

    #[test]
    fn reduced_motion_only_fades_and_is_short() {
        let motion = motion();
        let to = rect(10.0, 10.0, 300.0, 200.0);
        let open = Timing::open(&motion, true);
        assert!(open.reduced());
        assert_eq!(open.duration(), motion.layer_fade_out);
        assert!(open.duration() < Timing::open(&motion, false).duration());
        let half = open_pose(open.progress(open.duration() / 2).unwrap(), to, None, true);
        assert_eq!(half.rect, to);
        assert!((half.alpha - 0.5).abs() < 0.02);
        assert_eq!(half.settled, 1.0);
        assert_eq!(close_pose(0.5, to, true).rect, to);
    }

    #[test]
    fn spring_progress_rises_and_ends() {
        let timing = Timing::open(&motion(), false);
        let d = timing.duration();
        assert!(d > Duration::from_millis(100) && d < Duration::from_secs(2));
        let mut last = -1.0;
        for i in 0..20 {
            let p = timing.progress(d * i / 20).unwrap();
            assert!(p >= last - 0.02, "progress fell back at step {i}");
            last = p;
        }
        assert!(last > 0.9);
        assert_eq!(timing.progress(d), None);
    }

    #[test]
    fn close_keeps_the_first_frame_with_content_only() {
        let base = Closing {
            windows: 1,
            has_content: true,
            ..Default::default()
        };
        assert!(base.keeps());
        // Null buffer already applied, or the surface torn down: only a shadow would be left.
        assert!(
            !Closing {
                has_content: false,
                ..base
            }
            .keeps()
        );
        // The null-buffer commit kept it; the toplevel's destruction after it must not again.
        assert!(
            !Closing {
                already_kept: true,
                ..base
            }
            .keeps()
        );
        assert!(!Closing { windows: 2, ..base }.keeps());
        assert!(
            !Closing {
                fullscreen: true,
                ..base
            }
            .keeps()
        );
        assert!(
            !Closing {
                minimized: true,
                ..base
            }
            .keeps()
        );
        assert!(!Closing { game: true, ..base }.keeps());
    }

    #[test]
    fn only_a_null_buffer_unmaps() {
        use smithay::wayland::compositor::BufferAssignment;
        assert!(unmaps(Some(&BufferAssignment::Removed)));
        assert!(!unmaps(None));
    }

    #[test]
    fn tiled_open_grows_into_its_tile() {
        let tile = Rectangle::<i32, Logical>::new(Point::from((0, 0)), Size::from((1000, 600)));
        let start = tiled_open_rect(0.0, tile);
        assert_eq!(start.size, Size::from((900, 540)));
        assert_eq!(start.loc, Point::from((50, 30)));
        assert_eq!(tiled_open_rect(1.0, tile), tile);
        assert_eq!(tiled_open_rect(2.0, tile), tile);
    }

    #[test]
    fn launch_rect_is_centred_on_the_click() {
        let r = launch_rect(Point::from((100, 900)));
        assert_eq!(r.loc, Point::from((76, 876)));
        assert_eq!(r.size, Size::from((LAUNCH_ICON, LAUNCH_ICON)));
    }
}

/// What decides whether a closing window keeps its last frame for an exit.
#[derive(Debug, Clone, Copy, Default)]
pub struct Closing {
    /// Windows in its element; one tab of a stack leaves as it did.
    pub windows: usize,
    pub fullscreen: bool,
    pub minimized: bool,
    pub game: bool,
    /// A buffer is still attached. Without one only the shadow would be kept.
    pub has_content: bool,
    /// An earlier teardown step (null buffer, surface or toplevel destroyed) kept it already.
    pub already_kept: bool,
}

impl Closing {
    pub fn keeps(&self) -> bool {
        self.windows == 1
            && !self.fullscreen
            && !self.minimized
            && !self.game
            && self.has_content
            && !self.already_kept
    }
}

/// A commit with this buffer state takes the window's content away.
pub fn unmaps(buffer: Option<&smithay::wayland::compositor::BufferAssignment>) -> bool {
    matches!(
        buffer,
        Some(smithay::wayland::compositor::BufferAssignment::Removed)
    )
}

/// The GPU that draws a closing window's look: the one its output draws the coming frames
/// on, as no other can show it. `remaining` is where the other windows' buffers live.
pub(crate) fn close_look_node<N: Copy + PartialEq>(
    primary: Option<N>,
    target: Option<N>,
    remaining: &[N],
) -> Option<N> {
    match (primary, target) {
        (Some(primary), Some(target)) => Some(crate::backend::kms::render_node_for_windows(
            remaining, &primary, &target,
        )),
        // With no GPU, the output's own device and not the standalone software renderer.
        (primary, target) => primary.or(target),
    }
}

/// Keeps how a closing window last looked and starts its exit. Called at each teardown step
/// (null buffer, surface destroyed, toplevel destroyed, X11 unmap); the first with content wins.
pub fn capture_close<S>(state: &mut crate::state::State, surface: &S)
where
    crate::shell::CosmicSurface: PartialEq<S>,
{
    use crate::backend::render::{RendererRef, window_effect};
    use smithay::{
        backend::renderer::utils::with_renderer_surface_state, wayland::seat::WaylandFocus,
    };
    use std::sync::atomic::Ordering;

    let (mapped, handle, geometry, scale, output, remaining) = {
        let shell = state.common.shell.read();
        let Some(mapped) = shell.element_for_surface(surface).cloned() else {
            return;
        };
        let window = mapped.active_window();
        let closing = Closing {
            windows: mapped.windows().count(),
            fullscreen: mapped.is_fullscreen(false),
            minimized: mapped.is_minimized(),
            game: shell.game_mode.active && shell.in_game_mode_workspace(&window),
            has_content: window
                .wl_surface()
                .and_then(|s| with_renderer_surface_state(&s, |s| s.buffer().is_some()))
                .unwrap_or(false),
            already_kept: mapped.close_kept.load(Ordering::SeqCst),
        };
        if !closing.keeps() {
            tracing::debug!(?closing, "closing window leaves without its look");
            return;
        }
        let Some(workspace) = shell.space_for(&mapped) else {
            return;
        };
        let Some(geometry) = workspace.element_geometry(&mapped) else {
            return;
        };
        let output = workspace.output().clone();
        let scale = output.current_scale().fractional_scale();
        let remaining =
            crate::backend::kms::window_nodes(&output, &shell, Some(&mapped)).unwrap_or_default();
        (mapped, workspace.handle, geometry, scale, output, remaining)
    };
    tracing::debug!(
        ?geometry,
        alive = mapped.alive(),
        "keeping a closing window's look"
    );
    let look = match state.backend.offscreen_renderer(|kms| {
        let primary = *kms.primary_node.read().unwrap();
        close_look_node(primary, kms.target_node_for_output(&output), &remaining)
    }) {
        Ok(RendererRef::Glow(renderer)) => window_effect::capture(renderer, &mapped, scale, None),
        Ok(RendererRef::GlMulti(mut renderer)) => {
            window_effect::capture(&mut renderer, &mapped, scale, None)
        }
        Err(err) => {
            tracing::debug!(?err, "No renderer to keep a closing window's look");
            None
        }
    };
    let Some(look) = look else {
        return;
    };
    mapped.close_kept.store(true, Ordering::SeqCst);
    let mut shell = state.common.shell.write();
    if let Some(workspace) = shell.workspaces_mut().space_for_handle_mut(&handle) {
        workspace.floating_layer.push_exit(look, geometry);
    }
}

/// Where a launch came from, kept on the window's surface until it maps.
#[derive(Debug, Default)]
struct LaunchFrom(
    std::sync::Mutex<
        Option<(
            Point<i32, crate::utils::prelude::Global>,
            std::time::Instant,
        )>,
    >,
);

pub fn remember_launch(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    point: Point<i32, crate::utils::prelude::Global>,
) {
    smithay::wayland::compositor::with_states(surface, |states| {
        let from = states
            .data_map
            .get_or_insert_threadsafe(LaunchFrom::default);
        *from.0.lock().unwrap() = Some((point, std::time::Instant::now()));
    });
}

pub fn take_launch(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
) -> Option<Point<i32, crate::utils::prelude::Global>> {
    smithay::wayland::compositor::with_states(surface, |states| {
        let from = states.data_map.get::<LaunchFrom>()?;
        let (point, at) = from.0.lock().unwrap().take()?;
        (at.elapsed() < Duration::from_secs(10)).then_some(point)
    })
}
