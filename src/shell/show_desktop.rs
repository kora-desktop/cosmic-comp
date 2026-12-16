// SPDX-License-Identifier: GPL-3.0-only

//! Show desktop: an output's windows set aside for a moment, none of them minimized.
//! A window taking focus, another desktop, the overview or fullscreen brings them back.

use std::time::{Duration, Instant};

use smithay::{output::Output, wayland::seat::WaylandFocus};

use super::{CosmicMapped, SeatExt, Shell, focus::target::KeyboardFocusTarget, overview};
use crate::{
    backend::render::animations::motion::cubic_bezier_cp,
    state::{Common, State},
    wayland::protocols::workspace::WorkspaceHandle,
};

/// The size the windows shrink to as they fade.
const SCALE: f64 = 0.96;

/// How the windows leave and come back, from the theme.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub fade: Duration,
    pub shrink: Duration,
    pub ease: [f32; 4],
    /// Reduced motion fades in place.
    pub still: bool,
}

/// One desktop whose windows are, or were just, set aside.
#[derive(Debug, Clone)]
pub struct Aside {
    output: Output,
    workspace: WorkspaceHandle,
    shown: bool,
    since: Instant,
    /// Where fade and shrink stood when the direction last changed, 0 in place and 1 aside.
    from: (f32, f32),
    /// The windows set aside; one more is a new window, which ends it.
    windows: usize,
    timing: Timing,
}

impl Aside {
    fn new(
        output: Output,
        workspace: WorkspaceHandle,
        windows: usize,
        timing: Timing,
        now: Instant,
    ) -> Self {
        Self {
            output,
            workspace,
            shown: true,
            since: now,
            from: (0.0, 0.0),
            windows,
            timing,
        }
    }

    /// Fade and shrink at `now`, 0 in place and 1 aside.
    fn at(&self, now: Instant) -> (f32, f32) {
        let to = if self.shown { 1.0 } else { 0.0 };
        let elapsed = now.saturating_duration_since(self.since).as_secs_f32();
        let step = |from: f32, over: Duration| {
            if over.is_zero() {
                return to;
            }
            let t = (elapsed / over.as_secs_f32()).min(1.0);
            from + (to - from) * cubic_bezier_cp(t, self.timing.ease)
        };
        (
            step(self.from.0, self.timing.fade),
            step(self.from.1, self.timing.shrink),
        )
    }

    fn turn(&mut self, shown: bool, now: Instant) {
        if self.shown != shown {
            self.from = self.at(now);
            self.since = now;
            self.shown = shown;
        }
    }

    fn settled(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.since) >= self.timing.fade.max(self.timing.shrink)
    }

    fn look(&self, now: Instant) -> Look {
        let (fade, shrink) = self.at(now);
        Look {
            alpha: 1.0 - fade,
            scale: if self.timing.still {
                1.0
            } else {
                1.0 - (1.0 - SCALE) * f64::from(shrink)
            },
            gone: self.shown && self.settled(now),
        }
    }
}

/// How an output's windows are drawn on their way out or back.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub alpha: f32,
    pub scale: f64,
    /// Fully aside: there is nothing to draw.
    pub gone: bool,
}

impl Look {
    pub const IN_PLACE: Self = Self {
        alpha: 1.0,
        scale: 1.0,
        gone: false,
    };
}

impl Shell {
    /// Whether `output` shows its desktop with the windows set aside.
    pub fn desktop_shown(&self, output: &Output) -> bool {
        self.asides.iter().any(|a| a.shown && a.output == *output)
    }

    pub fn aside_look(&self, output: &Output) -> Look {
        self.asides
            .iter()
            .find(|a| a.output == *output)
            .map_or(Look::IN_PLACE, |a| a.look(Instant::now()))
    }

    pub(super) fn asides_animating(&self) -> bool {
        let now = Instant::now();
        self.asides.iter().any(|a| !a.settled(now))
    }

    /// Whether `output` has windows to set aside. A streamed or playing game, a fullscreen
    /// window and the overview keep their output as it is.
    pub fn can_show_desktop(&self, output: &Output) -> bool {
        !self.stream_places.has_output(&output.name())
            && !crate::backend::virtual_output::is_stream_name(&output.name())
            && !self.game_mode_on_screen(output)
            && self.session_lock.is_none()
            && !overview::is_shown(output)
            && self
                .active_space(output)
                .is_some_and(|w| w.get_fullscreen_surfaces().next().is_none())
            && self.windows_on(output) > 0
    }

    fn windows_on(&self, output: &Output) -> usize {
        let workspaces = self.workspaces();
        let sticky = workspaces
            .sets
            .get(output)
            .map_or(0, |set| set.sticky_layer.mapped().count());
        sticky
            + self
                .active_space(output)
                .map_or(0, |workspace| workspace.mapped().count())
    }

    /// Set the windows of `output` aside, or bring them back. Returns whether that changed.
    pub fn set_desktop_shown(&mut self, output: &Output, shown: bool) -> bool {
        if self.desktop_shown(output) == shown || (shown && !self.can_show_desktop(output)) {
            return false;
        }
        let now = Instant::now();
        let windows = self.windows_on(output);
        if let Some(aside) = self.asides.iter_mut().find(|a| a.output == *output) {
            aside.turn(shown, now);
            aside.windows = windows;
            return true;
        }
        let Some(workspace) = self.active_space(output).map(|w| w.handle) else {
            return false;
        };
        let theme = self.theme();
        let timing = Timing {
            fade: theme.motion.animation,
            shrink: theme.motion.overview,
            ease: theme.ease_out(),
            still: theme.reduced_motion,
        };
        self.asides
            .push(Aside::new(output.clone(), workspace, windows, timing, now));
        true
    }

    /// End what no longer holds: windows come back for a new one, and at once where the
    /// desktop they were set aside on is no longer the one shown.
    pub(super) fn settle_asides(&mut self) {
        if self.asides.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut asides = std::mem::take(&mut self.asides);
        asides.retain_mut(|aside| {
            let here = self
                .active_space(&aside.output)
                .is_some_and(|w| w.handle == aside.workspace);
            if !here || !self.can_show_desktop(&aside.output) && self.session_lock.is_none() {
                return false;
            }
            let windows = self.windows_on(&aside.output);
            if windows > aside.windows {
                aside.turn(false, now);
            }
            aside.windows = windows;
            aside.shown || !aside.settled(now)
        });
        self.asides = asides;
    }

    /// A window came forward without the keyboard: its output's windows come back.
    pub(super) fn end_aside_with(&mut self, mapped: &CosmicMapped) {
        let output = self.workspaces().sets.iter().find_map(|(output, set)| {
            let here = set.sticky_layer.mapped().any(|m| m == mapped)
                || (set.workspaces.iter()).any(|w| w.mapped().any(|m| m == mapped));
            here.then(|| output.clone())
        });
        if let Some(output) = output {
            self.set_desktop_shown(&output, false);
        }
    }

    /// A window took focus: its output's windows come back.
    pub(super) fn end_aside_for(&mut self, target: &KeyboardFocusTarget, active: &Output) {
        let output = match target {
            KeyboardFocusTarget::Element(_)
            | KeyboardFocusTarget::Fullscreen(_)
            | KeyboardFocusTarget::Group(_) => target
                .wl_surface()
                .and_then(|surface| self.workspace_for_surface(&surface))
                .map_or_else(|| active.clone(), |(_, output)| output),
            _ => return,
        };
        self.set_desktop_shown(&output, false);
    }
}

impl Common {
    /// Tell the bar whether the active screen shows its desktop, and whether it can.
    pub(super) fn publish_desktop_shown(&self) {
        let shell = self.shell.read();
        let Some(seat) = shell.seats.last_active_checked() else {
            return;
        };
        let output = seat.active_output();
        let shown = shell.desktop_shown(&output);
        crate::dbus::overview::publish(crate::dbus::overview::DesktopState {
            shown,
            available: shown || shell.can_show_desktop(&output),
        });
    }
}

impl State {
    /// Show the active screen's desktop, or return to the window that had the keyboard.
    pub fn show_desktop(&mut self, shown: bool) {
        let mut shell = self.common.shell.write();
        let Some(seat) = shell.seats.last_active_checked().cloned() else {
            return;
        };
        let output = seat.active_output();
        let changed = shell.set_desktop_shown(&output, shown);
        let back = shell
            .active_space(&output)
            // While locked the keyboard stays on the lock screen.
            .filter(|_| changed && !shown && shell.session_lock.is_none())
            .and_then(|workspace| workspace.focus_stack.get(&seat).last().cloned());
        drop(shell);
        if changed {
            if let Some(window) = back {
                Shell::set_focus(self, Some(&window.into()), &seat, None, false);
            } else {
                Common::refresh_focus(self);
            }
            self.backend.schedule_render(&output);
        }
        self.common.publish_desktop_shown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FADE: Duration = Duration::from_millis(150);
    const SHRINK: Duration = Duration::from_millis(200);

    fn aside(still: bool, now: Instant) -> Aside {
        let output = crate::backend::virtual_output::stream_output_for_tests("test", 0);
        let timing = Timing {
            fade: FADE,
            shrink: SHRINK,
            ease: [0.0, 0.0, 0.2, 1.0],
            still,
        };
        Aside::new(output, WorkspaceHandle::for_tests(1), 2, timing, now)
    }

    #[test]
    fn windows_fade_and_shrink_away_then_come_back_whole() {
        let t0 = Instant::now();
        let mut aside = aside(false, t0);
        assert_eq!(aside.look(t0), Look::IN_PLACE);
        let mid = aside.look(t0 + FADE / 2);
        assert!(mid.alpha > 0.0 && mid.alpha < 1.0, "{mid:?}");
        assert!(mid.scale > SCALE && mid.scale < 1.0, "{mid:?}");
        let away = aside.look(t0 + SHRINK);
        assert!(away.gone && away.alpha.abs() < 1e-4, "{away:?}");
        assert!((away.scale - SCALE).abs() < 1e-4, "{away:?}");

        aside.turn(false, t0 + SHRINK);
        assert!(!aside.look(t0 + SHRINK).gone, "drawn again at once");
        let back = aside.look(t0 + SHRINK * 2);
        assert!((back.alpha - 1.0).abs() < 1e-4, "{back:?}");
        assert!((back.scale - 1.0).abs() < 1e-4, "{back:?}");
    }

    #[test]
    fn turning_back_midway_does_not_jump() {
        let t0 = Instant::now();
        let mut aside = aside(false, t0);
        let turn = t0 + FADE / 3;
        let before = aside.look(turn);
        aside.turn(false, turn);
        let after = aside.look(turn);
        assert!((before.alpha - after.alpha).abs() < 1e-4);
        assert!((before.scale - after.scale).abs() < 1e-4);
    }

    #[test]
    fn reduced_motion_fades_without_shrinking() {
        let t0 = Instant::now();
        let aside = aside(true, t0);
        for ms in [0, 50, 100, 200] {
            let look = aside.look(t0 + Duration::from_millis(ms));
            assert!((look.scale - 1.0).abs() < f64::EPSILON, "{ms} ms: {look:?}");
        }
        assert!(aside.look(t0 + SHRINK).gone);
    }
}
