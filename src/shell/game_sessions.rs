//! Game mode per game session: one per Kora workspace and output.
//!
//! The session on the focused output is the live one, kept in `Shell::game_mode` so the
//! game-mode code acts on it as before; the others wait here with their own tunables.

use super::GameMode;
use crate::dbus::game_mode::{ScalingFilter, ScalingMode, VrrMode};

/// What a client tunes for its game; each session keeps its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GameTunables {
    pub tearing: bool,
    pub fps_limit: u32,
    pub vrr: VrrMode,
    pub scaling: (u32, u32, ScalingMode),
    pub sharpness: f32,
    pub filter: ScalingFilter,
}

impl Default for GameTunables {
    fn default() -> Self {
        Self {
            tearing: false,
            fps_limit: 0,
            vrr: VrrMode::Auto,
            scaling: (0, 0, ScalingMode::Fit),
            sharpness: crate::backend::render::nis::DEFAULT_SHARPNESS,
            filter: ScalingFilter::Auto,
        }
    }
}

#[derive(Debug)]
pub struct ParkedSession {
    pub mode: GameMode,
    pub tunables: GameTunables,
}

#[derive(Debug, Default)]
pub struct GameSessions {
    pub parked: Vec<ParkedSession>,
    last_id: u32,
    /// A session is swapped in for a request; nested refreshes leave the others be.
    pub busy: bool,
    /// The session being kept up is not the focused one, so it never takes focus.
    pub parked_tick: bool,
}

impl GameSessions {
    pub fn next_id(&mut self) -> u32 {
        self.last_id += 1;
        self.last_id
    }

    /// Forget sessions that left game mode; the live one stays for its workspace.
    pub fn drop_unused(&mut self) {
        self.parked
            .retain(|parked| SessionView::of(&parked.mode).in_use);
    }
}

/// What routing needs to know of a session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionView<'a> {
    /// The Kora workspace its controller runs in.
    pub workspace: Option<&'a str>,
    /// The output it was started on, until it has one.
    pub output: Option<&'a str>,
    /// Active, or waiting for its app's window.
    pub in_use: bool,
}

impl<'a> SessionView<'a> {
    pub fn of(mode: &'a GameMode) -> Self {
        Self {
            workspace: mode.controller_workspace.as_deref(),
            output: mode.session_output.as_deref(),
            in_use: mode.active || mode.pending_app_id.is_some(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Live,
    Parked(usize),
    /// A new session on the focused output; the live one is parked.
    New,
}

/// The session a request from a client in `caller` acts on. A game started from a
/// workspace with a session on another output gets a session of its own there.
pub fn route(
    live: SessionView<'_>,
    parked: &[SessionView<'_>],
    caller: Option<&str>,
    focused_output: &str,
    starts_game: bool,
) -> Route {
    // Outside Kora workspaces, and for the machine plane, there is the one session.
    let Some(caller) = caller else {
        return Route::Live;
    };
    let candidates = std::iter::once((Route::Live, live))
        .chain(
            parked
                .iter()
                .enumerate()
                .map(|(idx, view)| (Route::Parked(idx), *view)),
        )
        .filter(|(_, view)| view.workspace == Some(caller));
    let found = if starts_game {
        let mut fallback = None;
        let mut found = None;
        for (route, view) in candidates {
            if view.output == Some(focused_output) {
                found = Some(route);
                break;
            }
            if fallback.is_none() && (view.output.is_none() || !view.in_use) {
                fallback = Some(route);
            }
        }
        found.or(fallback)
    } else {
        candidates.map(|(route, _)| route).next()
    };
    match found {
        Some(route) => route,
        // A session nobody uses is free for whoever asks next.
        None if !live.in_use => Route::Live,
        None => Route::New,
    }
}

/// The session to make live when `focused` shows a parked one and the live one is
/// not shown there.
pub fn follow_focus(live_shown_on_focused: bool, parked_shown: &[bool]) -> Option<usize> {
    if live_shown_on_focused {
        return None;
    }
    parked_shown.iter().position(|shown| *shown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view<'a>(workspace: &'a str, output: Option<&'a str>, in_use: bool) -> SessionView<'a> {
        SessionView {
            workspace: Some(workspace),
            output,
            in_use,
        }
    }

    #[test]
    fn the_machine_plane_and_plain_sessions_act_on_the_live_session() {
        let live = view("a", Some("DP-1"), true);
        let parked = [view("b", Some("DP-2"), true)];
        assert_eq!(route(live, &parked, None, "DP-2", true), Route::Live);
    }

    #[test]
    fn one_output_keeps_one_session_per_workspace() {
        let live = view("a", Some("DP-1"), true);
        assert_eq!(route(live, &[], Some("a"), "DP-1", true), Route::Live);
        assert_eq!(route(live, &[], Some("a"), "DP-1", false), Route::Live);
    }

    #[test]
    fn a_game_on_another_output_gets_its_own_session() {
        let live = view("a", Some("DP-1"), true);
        assert_eq!(route(live, &[], Some("a"), "DP-2", true), Route::New);
        // The workspace's other requests stay with its session.
        assert_eq!(route(live, &[], Some("a"), "DP-2", false), Route::Live);
    }

    #[test]
    fn a_request_reaches_its_workspace_s_parked_session() {
        let live = view("a", Some("DP-1"), true);
        let parked = [view("b", Some("DP-1"), true), view("a", Some("DP-2"), true)];
        assert_eq!(
            route(live, &parked, Some("b"), "DP-1", false),
            Route::Parked(0)
        );
        assert_eq!(
            route(live, &parked, Some("a"), "DP-2", true),
            Route::Parked(1)
        );
        assert_eq!(route(live, &parked, Some("a"), "DP-1", true), Route::Live);
    }

    #[test]
    fn another_workspace_gets_a_new_session_unless_the_live_one_is_idle() {
        let busy = view("a", Some("DP-1"), true);
        assert_eq!(route(busy, &[], Some("b"), "DP-1", false), Route::New);
        let idle = view("a", Some("DP-1"), false);
        assert_eq!(route(idle, &[], Some("b"), "DP-1", true), Route::Live);
    }

    #[test]
    fn a_session_not_yet_placed_takes_the_workspace_s_first_game() {
        let live = view("a", None, false);
        assert_eq!(route(live, &[], Some("a"), "DP-2", true), Route::Live);
    }

    #[test]
    fn focus_moves_to_the_session_shown_on_the_focused_output() {
        assert_eq!(follow_focus(true, &[true]), None);
        assert_eq!(follow_focus(false, &[false, true]), Some(1));
        // Nothing shown there: the compatibility properties keep the last session.
        assert_eq!(follow_focus(false, &[false]), None);
    }
}
