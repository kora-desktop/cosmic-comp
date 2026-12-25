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
    /// The app it shows or waits for.
    pub game: Option<u32>,
}

impl<'a> SessionView<'a> {
    pub fn of(mode: &'a GameMode) -> Self {
        Self {
            workspace: mode.controller_workspace.as_deref(),
            output: mode.session_output.as_deref(),
            in_use: mode.active || mode.pending_app_id.is_some(),
            game: mode.pending_app_id.or(mode.app_id.filter(|_| mode.active)),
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

/// The output an idle session reused to start a game is for: the focused one, where the
/// launcher that asked is, never the one it last ran on.
pub fn start_output(starts_game: bool, in_use: bool, focused_output: &str) -> Option<String> {
    (starts_game && !in_use).then(|| focused_output.to_string())
}

/// The session a request from a client in `caller` acts on. A game started from a
/// workspace with a session on another output gets a session of its own there; asking
/// to show a game (`shows`) that a session already runs acts on that session.
pub fn route(
    live: SessionView<'_>,
    parked: &[SessionView<'_>],
    caller: Option<&str>,
    focused_output: &str,
    starts_game: bool,
    shows: Option<u32>,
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
    // Resuming a game on another output than the focused one must not start a second
    // session for it. Two games may share an app id, so the focused output's comes first.
    if let Some(app) = shows.filter(|_| starts_game) {
        let runs: Vec<_> = (candidates.clone())
            .filter(|(_, view)| view.game == Some(app))
            .collect();
        let here = runs
            .iter()
            .find(|(_, view)| view.output == Some(focused_output));
        if let Some((route, _)) = here.or(runs.first()) {
            return *route;
        }
    }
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

/// Whether asking for `app_id` can start a session. Play's launcher is an ordinary app:
/// its window alone is no game, so it never holds a session or turns game mode on.
pub fn starts_session(app_id: u32) -> bool {
    app_id != crate::dbus::game_mode::LAUNCHER_APP_ID
}

/// The session to make live when `focused` shows a parked one and the live one is not
/// shown there, or, when the live one is unused, a session with a game elsewhere.
/// Each entry is (shown on the focused output, in use).
pub fn follow_focus(live: (bool, bool), parked: &[(bool, bool)]) -> Option<usize> {
    let (live_shown, live_in_use) = live;
    if live_shown {
        return None;
    }
    (parked.iter().position(|(shown, _)| *shown)).or_else(|| {
        (!live_in_use)
            .then(|| parked.iter().position(|(_, in_use)| *in_use))
            .flatten()
    })
}

/// Whether a window of workspace `window` may be the game of a session run from `controller`.
/// A window of a workspace another session runs in is that session's alone.
pub fn belongs_to_session<'a>(
    window: Option<&str>,
    controller: Option<&str>,
    mut others: impl Iterator<Item = Option<&'a str>>,
) -> bool {
    crate::dbus::game_mode::same_workspace(window, controller)
        && (controller.is_some() || window.is_none_or(|window| !others.any(|o| o == Some(window))))
}

/// Whether a window of registered game process `candidate` can replace `current`'s window.
/// Every non-Steam game shares one app id, so the id alone cannot tell two games apart.
pub fn same_game(current: Option<u32>, candidate: Option<u32>) -> bool {
    current.is_none_or(|current| candidate == Some(current))
}

/// Whether a window of registered game process `candidate` may be `game`'s: one that belongs to
/// no registered process is told by its app id alone.
pub fn may_be_game(game: Option<u32>, candidate: Option<u32>) -> bool {
    candidate.is_none() || same_game(game, candidate)
}

/// Whether the game that is shown, registered as `shown`, is the one a request waits for. One for
/// `pending` waits for that game's own first window.
pub fn is_waited_for(pending: Option<u32>, shown: Option<u32>) -> bool {
    pending.is_none() || pending == shown
}

/// Whether a caller in `caller` becomes the controller of a session run from `session`. One in
/// no workspace never does: the session would then claim every workspace's windows.
pub fn takes_controller(caller: Option<&str>, session: Option<&str>) -> bool {
    caller.is_some() || session.is_none()
}

/// What happens to a session whose game window is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameGone {
    /// Start waiting for a replacement window.
    Wait,
    /// Still waiting.
    Waiting,
    /// The session ends.
    End,
}

/// A game may replace its window, so its session waits for one, unless what ran it is
/// gone: its registered process exited (`running`), or, for a game nobody registered,
/// its Wayland client disconnected.
pub fn game_gone(
    running: Option<bool>,
    client_gone: bool,
    waited: Option<std::time::Duration>,
    wait: std::time::Duration,
) -> GameGone {
    if running.unwrap_or(!client_gone) {
        match waited {
            None => GameGone::Wait,
            Some(waited) if waited < wait => GameGone::Waiting,
            Some(_) => GameGone::End,
        }
    } else {
        GameGone::End
    }
}

/// Whether a game registered as `(app id, workspace)` runs for a request for `app_id` made
/// from `workspace`. Another workspace's game with the same id is not it.
pub fn requested_game_runs<'a>(
    mut games: impl Iterator<Item = (u32, Option<&'a str>)>,
    app_id: u32,
    workspace: Option<&str>,
) -> bool {
    games.any(|(id, game_workspace)| {
        id == app_id && crate::dbus::game_mode::same_workspace(game_workspace, workspace)
    })
}

/// Whether a session still waits for the first window of the game it was asked for. A
/// request sent just before the game quit arrives with nothing left to map one.
pub fn keeps_waiting(
    running: bool,
    waited: std::time::Duration,
    wait: std::time::Duration,
) -> bool {
    running || waited < wait
}

#[cfg(test)]
mod tests {
    use super::*;

    // Play on the external screen reuses a session that last ran a game on the internal one.
    #[test]
    fn an_idle_session_starts_a_game_on_the_focused_output() {
        assert_eq!(
            start_output(true, false, "HDMI-A-1").as_deref(),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn a_session_in_use_keeps_its_output() {
        assert_eq!(start_output(true, true, "HDMI-A-1"), None);
        assert_eq!(start_output(false, false, "HDMI-A-1"), None);
    }

    fn view<'a>(workspace: &'a str, output: Option<&'a str>, in_use: bool) -> SessionView<'a> {
        SessionView {
            workspace: Some(workspace),
            output,
            in_use,
            game: None,
        }
    }

    #[test]
    fn the_machine_plane_and_plain_sessions_act_on_the_live_session() {
        let live = view("a", Some("DP-1"), true);
        let parked = [view("b", Some("DP-2"), true)];
        assert_eq!(route(live, &parked, None, "DP-2", true, None), Route::Live);
    }

    #[test]
    fn one_output_keeps_one_session_per_workspace() {
        let live = view("a", Some("DP-1"), true);
        assert_eq!(route(live, &[], Some("a"), "DP-1", true, None), Route::Live);
        assert_eq!(
            route(live, &[], Some("a"), "DP-1", false, None),
            Route::Live
        );
    }

    #[test]
    fn a_game_on_another_output_gets_its_own_session() {
        let live = view("a", Some("DP-1"), true);
        assert_eq!(route(live, &[], Some("a"), "DP-2", true, None), Route::New);
        // The workspace's other requests stay with its session.
        assert_eq!(
            route(live, &[], Some("a"), "DP-2", false, None),
            Route::Live
        );
    }

    #[test]
    fn a_request_reaches_its_workspace_s_parked_session() {
        let live = view("a", Some("DP-1"), true);
        let parked = [view("b", Some("DP-1"), true), view("a", Some("DP-2"), true)];
        assert_eq!(
            route(live, &parked, Some("b"), "DP-1", false, None),
            Route::Parked(0)
        );
        assert_eq!(
            route(live, &parked, Some("a"), "DP-2", true, None),
            Route::Parked(1)
        );
        assert_eq!(
            route(live, &parked, Some("a"), "DP-1", true, None),
            Route::Live
        );
    }

    #[test]
    fn another_workspace_gets_a_new_session_unless_the_live_one_is_idle() {
        let busy = view("a", Some("DP-1"), true);
        assert_eq!(route(busy, &[], Some("b"), "DP-1", false, None), Route::New);
        let idle = view("a", Some("DP-1"), false);
        assert_eq!(route(idle, &[], Some("b"), "DP-1", true, None), Route::Live);
    }

    #[test]
    fn resuming_a_game_on_another_output_keeps_its_session() {
        let game = |output, app| SessionView {
            game: Some(app),
            ..view("a", Some(output), true)
        };
        // The game plays on HDMI-A-1 while Play's screen, eDP-1, has focus.
        let live = game("HDMI-A-1", 281_200);
        assert_eq!(
            route(live, &[], Some("a"), "eDP-1", true, Some(281_200)),
            Route::Live
        );
        let parked = [game("HDMI-A-1", 281_200)];
        assert_eq!(
            route(
                game("eDP-1", 7),
                &parked,
                Some("a"),
                "eDP-1",
                true,
                Some(281_200)
            ),
            Route::Parked(0)
        );
        // Of two sessions showing one app id, the focused output's is asked.
        let parked = [game("eDP-1", 2)];
        assert_eq!(
            route(
                game("HDMI-A-1", 2),
                &parked,
                Some("a"),
                "eDP-1",
                true,
                Some(2)
            ),
            Route::Parked(0)
        );
        // Another workspace's game with that id is not it, nor is a new process.
        assert_eq!(
            route(live, &[], Some("b"), "eDP-1", true, Some(281_200)),
            Route::New
        );
        assert_eq!(route(live, &[], Some("a"), "eDP-1", true, None), Route::New);
    }

    #[test]
    fn a_session_not_yet_placed_takes_the_workspace_s_first_game() {
        let live = view("a", None, false);
        assert_eq!(route(live, &[], Some("a"), "DP-2", true, None), Route::Live);
    }

    #[test]
    fn focus_moves_to_the_session_shown_on_the_focused_output() {
        assert_eq!(follow_focus((true, true), &[(true, true)]), None);
        assert_eq!(
            follow_focus((false, true), &[(false, true), (true, true)]),
            Some(1)
        );
        // Nothing shown there: the compatibility properties keep the last session.
        assert_eq!(follow_focus((false, true), &[(false, true)]), None);
    }

    #[test]
    fn game_mode_stays_active_while_a_game_plays_on_another_output() {
        // The focused output's game quit; the other output's game is still a session.
        assert_eq!(
            follow_focus((false, false), &[(false, false), (false, true)]),
            Some(1)
        );
        assert_eq!(follow_focus((false, false), &[(false, false)]), None);
    }

    #[test]
    fn a_launcher_only_session_leaves_game_mode_inactive() {
        use crate::dbus::game_mode::LAUNCHER_APP_ID;
        assert!(!starts_session(LAUNCHER_APP_ID));
        assert!(starts_session(1_237_320));
        // So the launcher's session is unused: a game takes it over rather than parking
        // it, and it is dropped when parked.
        let mode = GameMode::default();
        let launcher = SessionView::of(&mode);
        assert!(!launcher.in_use);
        assert_eq!(
            route(launcher, &[], Some("a"), "DP-1", true, None),
            Route::Live
        );
        let mut sessions = GameSessions::default();
        sessions.parked.push(ParkedSession {
            mode: GameMode::default(),
            tunables: GameTunables::default(),
        });
        sessions.drop_unused();
        assert!(sessions.parked.is_empty());
    }

    #[test]
    fn restarting_play_three_times_leaves_one_session_at_most() {
        use crate::dbus::game_mode::LAUNCHER_APP_ID;
        let mut live = GameMode::default();
        let mut sessions = GameSessions::default();
        for _ in 0..3 {
            // Each new Play asks to be shown, as playserve does when it connects.
            let view = SessionView::of(&live);
            match route(view, &[], None, "DP-1", false, None) {
                Route::Live => {
                    if live.session_id == 0 {
                        live.session_id = sessions.next_id();
                    }
                    if starts_session(LAUNCHER_APP_ID) {
                        live.active = true;
                        live.app_id = Some(LAUNCHER_APP_ID);
                    }
                }
                other => panic!("a launcher request routed to {other:?}"),
            }
            sessions.drop_unused();
        }
        assert!(!live.active);
        assert!(sessions.parked.is_empty());
    }

    #[test]
    fn a_game_window_stays_with_its_own_workspace_session() {
        let others = |list: &'static [Option<&'static str>]| list.iter().copied();
        // A's session runs in qa-k1; B's window runs in default.
        assert!(!belongs_to_session(
            Some("default"),
            Some("qa-k1"),
            others(&[Some("default")])
        ));
        assert!(belongs_to_session(
            Some("qa-k1"),
            Some("qa-k1"),
            others(&[Some("default")])
        ));
        // A session in no workspace never takes a window whose workspace has a session.
        assert!(!belongs_to_session(
            Some("default"),
            None,
            others(&[Some("default")])
        ));
        assert!(belongs_to_session(Some("default"), None, others(&[])));
        // Outside Kora workspaces there is the one session.
        assert!(belongs_to_session(None, None, others(&[])));
    }

    #[test]
    fn another_game_with_the_same_app_id_is_no_replacement() {
        // A (pid 10) and B (pid 20) both carry app id 2.
        assert!(!same_game(Some(10), Some(20)));
        assert!(!same_game(Some(10), None));
        // A's loading banner and its real window come from one registered process.
        assert!(same_game(Some(10), Some(10)));
        // An unregistered game (Steam's own) keeps following its windows.
        assert!(same_game(None, Some(20)));
        assert!(same_game(None, None));
    }

    #[test]
    fn a_game_asked_for_is_found_by_its_process_or_by_its_id_alone() {
        assert!(may_be_game(Some(10), Some(10)));
        assert!(!may_be_game(Some(10), Some(20)), "another one's window");
        assert!(may_be_game(Some(10), None), "one that names no process");
        assert!(may_be_game(None, Some(20)));
    }

    #[test]
    fn a_request_for_a_loading_game_outlives_the_shown_one() {
        // B (pid 20) loads behind A, whose window is still there though its process (pid 10) ended.
        assert!(!is_waited_for(Some(20), None));
        assert!(!is_waited_for(Some(20), Some(10)));
        assert!(is_waited_for(Some(20), Some(20)));
        // Without a process named, the one shown answers it.
        assert!(is_waited_for(None, Some(10)));
        assert!(is_waited_for(None, None));
    }

    #[test]
    fn a_caller_in_no_workspace_never_takes_a_workspace_session() {
        assert!(!takes_controller(None, Some("qa-k1")));
        assert!(takes_controller(Some("qa-k1"), Some("qa-k1")));
        assert!(takes_controller(Some("default"), None));
        assert!(takes_controller(None, None));
    }

    #[test]
    fn a_paused_game_keeps_its_session() {
        let wait = std::time::Duration::from_secs(8);
        // A stopped game's process still runs and its client stays connected: even if
        // its window went away, the session only waits for a new one.
        assert_eq!(game_gone(Some(true), false, None, wait), GameGone::Wait);
        assert_eq!(game_gone(None, false, None, wait), GameGone::Wait);
    }

    #[test]
    fn game_mode_stays_active_for_a_paused_game_when_the_other_quits() {
        // B (live, on screen) quit; A is paused on a desktop not shown: A's session
        // becomes the live one, so Active stays true, and it is not on screen.
        assert_eq!(
            follow_focus((false, false), &[(false, true)]),
            Some(0),
            "A's session is live again"
        );
        // Once A quits too, nothing is in use: game mode is off.
        assert_eq!(follow_focus((false, false), &[]), None);
    }

    #[test]
    fn a_session_ends_with_its_game() {
        let wait = std::time::Duration::from_secs(8);
        let secs = std::time::Duration::from_secs;
        // The client disconnected and nothing registered the game: it is gone now.
        assert_eq!(game_gone(None, true, None, wait), GameGone::End);
        // Its registered process exited: gone, whatever the client does.
        assert_eq!(game_gone(Some(false), false, None, wait), GameGone::End);
        // Still running, or nothing to tell: a replacement window may come.
        assert_eq!(game_gone(Some(true), true, None, wait), GameGone::Wait);
        assert_eq!(game_gone(None, false, None, wait), GameGone::Wait);
        assert_eq!(
            game_gone(None, false, Some(secs(2)), wait),
            GameGone::Waiting
        );
        // None came: the session ends rather than becoming the launcher's.
        assert_eq!(game_gone(None, false, Some(secs(8)), wait), GameGone::End);
    }

    #[test]
    fn a_request_arriving_after_its_game_quit_ends_the_session() {
        let wait = std::time::Duration::from_secs(30);
        let secs = std::time::Duration::from_secs;
        // Both games share the custom id 2: A runs in gameframe, B in saltwake quit.
        let running = [(2, Some("gameframe"))];
        let b_runs = requested_game_runs(running.iter().copied(), 2, Some("saltwake"));
        assert!(!b_runs, "A's game keeps no request of B's workspace");
        assert!(requested_game_runs(
            running.iter().copied(),
            2,
            Some("gameframe")
        ));
        // B's request, sent as B quit, arrived after its session ended: it waits no longer
        // than `wait`, and the session then leaves `Games`.
        assert!(keeps_waiting(b_runs, secs(2), wait));
        assert!(!keeps_waiting(b_runs, wait, wait));
        let mut sessions = GameSessions::default();
        sessions.parked.push(ParkedSession {
            mode: GameMode {
                session_id: 2,
                controller_workspace: Some("saltwake".into()),
                pending_app_id: Some(2),
                ..GameMode::default()
            },
            tunables: GameTunables::default(),
        });
        sessions.drop_unused();
        assert_eq!(sessions.parked.len(), 1, "waiting, it is still in use");
        sessions.parked[0].mode.pending_app_id = None;
        sessions.drop_unused();
        assert!(sessions.parked.is_empty());
        // A launch whose game runs waits however long its first window takes.
        assert!(keeps_waiting(true, secs(600), wait));
    }
}
