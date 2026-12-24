// SPDX-License-Identifier: GPL-3.0-only

//! Asking a game's launcher before a person's Close reaches the game's window, so that it can ask
//! "Quit the game?" first (`SetCloseAsker` on `inc.kora.GameMode`). With nobody registered, or no
//! answer in time, the close goes through as for any window.

use std::time::Duration;

use smithay::{
    reexports::calloop::timer::{TimeoutAction, Timer},
    utils::IsAlive,
};
use tracing::{info, warn};

use super::{
    CosmicMapped, CosmicSurface, Shell, Workspace, WorkspaceDelta,
    focus::target::KeyboardFocusTarget,
};
use crate::{
    dbus::game_mode::{LAUNCHER_APP_ID, app_id_of},
    logger::GAMING_TARGET,
    state::State,
    wayland::protocols::workspace::{State as WState, WorkspaceHandle},
};

/// How long a window waits for the launcher's answer.
const ANSWER_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug)]
struct Asker {
    /// Its unique bus name.
    name: String,
    /// The Kora workspace it runs in.
    workspace: Option<String>,
}

#[derive(Debug)]
struct Game<W> {
    window: W,
    workspace: Option<String>,
    app_id: u32,
}

#[derive(Debug)]
struct Open<W> {
    request: u32,
    asker: String,
    window: W,
}

/// What to send the launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub request: u32,
    pub asker: String,
    pub workspace: Option<String>,
    pub app_id: u32,
}

/// What a person's Close on a window does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// It goes to the window.
    Close,
    /// The launcher is asked first.
    Ask(Ask),
    /// The launcher was already asked and has not answered.
    Waits,
}

#[derive(Debug)]
pub struct CloseAsks<W> {
    askers: Vec<Asker>,
    /// The windows game mode took as a game's, the newest last.
    games: Vec<Game<W>>,
    open: Vec<Open<W>>,
    last_request: u32,
}

impl<W> Default for CloseAsks<W> {
    fn default() -> Self {
        Self {
            askers: Vec::new(),
            games: Vec::new(),
            open: Vec::new(),
            last_request: 0,
        }
    }
}

impl<W: Clone + PartialEq> CloseAsks<W> {
    /// The newest connection to register in a workspace is the one asked. Whether it is new.
    pub fn add_asker(&mut self, name: String, workspace: Option<String>) -> bool {
        let new = self.askers.iter().all(|asker| asker.name != name);
        self.askers.retain(|asker| asker.workspace != workspace);
        self.askers.push(Asker { name, workspace });
        new
    }

    /// The windows still waiting for this connection, which nobody answers for now.
    pub fn drop_asker(&mut self, name: &str) -> Vec<W> {
        self.askers.retain(|asker| asker.name != name);
        (self.open.extract_if(.., |open| open.asker == name))
            .map(|open| open.window)
            .collect()
    }

    pub fn add_game(&mut self, window: W, workspace: Option<String>, app_id: u32) {
        self.games.retain(|game| game.window != window);
        self.games.push(Game {
            window,
            workspace,
            app_id,
        });
    }

    /// Only a game's newest window asks, and never one with a parent: a launcher's small window
    /// beside the game closes directly.
    pub fn press(&mut self, window: &W, has_parent: bool) -> Press {
        if self.open.iter().any(|open| open.window == *window) {
            return Press::Waits;
        }
        let Some(at) = self.games.iter().position(|game| game.window == *window) else {
            return Press::Close;
        };
        let game = &self.games[at];
        let newer = (self.games[at + 1..].iter())
            .any(|other| other.app_id == game.app_id && other.workspace == game.workspace);
        // One outside every workspace answers for all of them, one inside only for its own.
        let asker = [&game.workspace, &None]
            .into_iter()
            .find_map(|workspace| self.askers.iter().find(|a| a.workspace == *workspace));
        let Some(asker) = asker.filter(|_| !newer && !has_parent) else {
            return Press::Close;
        };
        self.last_request += 1;
        self.open.push(Open {
            request: self.last_request,
            asker: asker.name.clone(),
            window: window.clone(),
        });
        Press::Ask(Ask {
            request: self.last_request,
            asker: asker.name.clone(),
            workspace: game.workspace.clone(),
            app_id: game.app_id,
        })
    }

    /// The window an answer is about; none when it is late, unknown or from someone else.
    pub fn answer(&mut self, name: &str, request: u32) -> Option<W> {
        let at = (self.open.iter()).position(|o| o.request == request && o.asker == name)?;
        Some(self.open.remove(at).window)
    }

    /// The window whose request got no answer in time.
    pub fn give_up(&mut self, request: u32) -> Option<W> {
        let at = self.open.iter().position(|o| o.request == request)?;
        Some(self.open.remove(at).window)
    }

    /// Forgets every window that is not kept, and what was asked about it.
    pub fn retain(&mut self, keep: impl Fn(&W) -> bool) {
        self.games.retain(|game| keep(&game.window));
        self.open.retain(|open| keep(&open.window));
    }
}

/// What a person asked to close.
#[derive(Debug, Clone)]
pub enum CloseTarget {
    Window(CosmicSurface),
    /// The active window of an element.
    Element(CosmicMapped),
}

impl CloseTarget {
    fn surface(&self) -> CosmicSurface {
        match self {
            CloseTarget::Window(window) => window.clone(),
            CloseTarget::Element(mapped) => mapped.active_window(),
        }
    }

    fn send_close(&self) {
        match self {
            CloseTarget::Window(window) => window.close(),
            CloseTarget::Element(mapped) => mapped.send_close(),
        }
    }
}

impl From<CosmicSurface> for CloseTarget {
    fn from(window: CosmicSurface) -> Self {
        CloseTarget::Window(window)
    }
}

impl From<CosmicMapped> for CloseTarget {
    fn from(mapped: CosmicMapped) -> Self {
        CloseTarget::Element(mapped)
    }
}

fn windows_on(desktop: &Workspace) -> impl Iterator<Item = CosmicSurface> + '_ {
    (desktop.get_fullscreen_surfaces().map(|f| f.surface.clone()))
        .chain(
            desktop
                .mapped()
                .flat_map(|m| m.windows().map(|(window, _)| window)),
        )
        .chain(desktop.minimized_windows.iter().flat_map(|m| m.windows()))
}

impl Shell {
    fn realm_and_desktop_of(&self, window: &CosmicSurface) -> Option<(&str, WorkspaceHandle)> {
        self.realms.iter().find_map(|(realm, desktops)| {
            let mut spaces = desktops.spaces();
            let desktop = spaces.find(|ws| windows_on(ws).any(|w| w == *window))?;
            Some((realm.as_str(), desktop.handle))
        })
    }

    fn launcher_in_realm(&self, realm: &str) -> Option<(CosmicSurface, WorkspaceHandle)> {
        self.realms.get(realm)?.spaces().find_map(|desktop| {
            let launcher = windows_on(desktop)
                .find(|w| w.alive() && !w.is_useless() && app_id_of(w) == LAUNCHER_APP_ID)?;
            Some((launcher, desktop.handle))
        })
    }
}

impl State {
    /// Closes what a person asked to close, a game's window once its launcher agrees. What the
    /// compositor closes by itself calls `CosmicSurface::close`.
    pub fn close_by_person(&mut self, target: impl Into<CloseTarget>) {
        let target = target.into();
        let window = target.surface();
        let has_parent = window.has_parent();
        let press = (self.common.shell.write().close_asks).press(&window, has_parent);
        let ask = match press {
            Press::Close => return target.send_close(),
            Press::Waits => return,
            Press::Ask(ask) => ask,
        };
        let request = ask.request;
        info!(target: GAMING_TARGET, request, app_id = ask.app_id, "asking the launcher before closing the game");
        self.common.game_mode_bridge.notify_app_close_requested(ask);
        let timer = self.common.event_loop_handle.insert_source(
            Timer::from_duration(ANSWER_WAIT),
            move |_, _, state| {
                state.close_unanswered(request);
                TimeoutAction::Drop
            },
        );
        if let Err(err) = timer {
            warn!(?err, "Cannot wait for the launcher's answer");
            self.close_unanswered(request);
        }
    }

    fn close_unanswered(&mut self, request: u32) {
        let window = self.common.shell.write().close_asks.give_up(request);
        if let Some(window) = window.filter(|window| window.alive()) {
            info!(target: GAMING_TARGET, request, "no answer from the launcher; closing the game's window");
            window.close();
        }
    }

    pub fn set_close_asker(&mut self, name: String, workspace: Option<String>, on: bool) {
        if on {
            info!(target: GAMING_TARGET, %name, ?workspace, "asked before a game's window closes");
            let new = (self.common.shell.write().close_asks).add_asker(name.clone(), workspace);
            if new {
                self.common.game_mode_bridge.watch_close_asker(name);
            }
        } else {
            self.drop_close_asker(&name);
        }
    }

    pub fn drop_close_asker(&mut self, name: &str) {
        let waiting = self.common.shell.write().close_asks.drop_asker(name);
        for window in waiting.iter().filter(|window| window.alive()) {
            window.close();
        }
    }

    pub fn answer_app_close(&mut self, name: &str, request: u32, taken: bool) {
        let window = self.common.shell.write().close_asks.answer(name, request);
        let Some(window) = window.filter(|window| window.alive()) else {
            return;
        };
        info!(target: GAMING_TARGET, request, taken, "the launcher answered");
        if !taken {
            window.close();
            return;
        }
        self.show_launcher_asking_about(&window);
        self.leave_overview();
    }

    /// Brings the launcher forward to ask about `game`: the person's click on Close asked for it.
    /// Over a game on screen the launcher draws the question itself, and one in another workspace
    /// only gets marked.
    fn show_launcher_asking_about(&mut self, game: &CosmicSurface) {
        let (launcher, desktop, here) = {
            let shell = self.common.shell.read();
            let Some((realm, desktop)) = shell.realm_and_desktop_of(game) else {
                return;
            };
            if shell.workspaces().output_showing(&desktop).is_some() {
                return;
            }
            let Some((launcher, desktop)) = shell.launcher_in_realm(realm) else {
                return;
            };
            (launcher, desktop, realm == shell.active_realm())
        };
        if !here {
            let mut update = self.common.workspace_state.update();
            update.add_workspace_state(&desktop, WState::Urgent);
            return;
        }
        let (seat, target) = {
            let mut shell = self.common.shell.write();
            let seat = shell.seats.last_active().clone();
            shell.unminimize_request(&launcher, &seat, &self.common.event_loop_handle);
            let Some(output) = (shell.workspaces().space_for_handle(&desktop))
                .map(|desktop| desktop.output().clone())
            else {
                return;
            };
            if let Some(idx) = shell.workspaces().idx_for_handle(&output, &desktop) {
                let _ = shell.activate(
                    &output,
                    idx,
                    WorkspaceDelta::new_shortcut(),
                    &mut self.common.workspace_state.update(),
                );
            }
            let target = match shell.element_for_surface(&launcher) {
                Some(mapped) => {
                    mapped.focus_window(&launcher);
                    KeyboardFocusTarget::Element(mapped.clone())
                }
                None => KeyboardFocusTarget::Fullscreen(launcher),
            };
            (seat, target)
        };
        Shell::set_focus(self, Some(&target), &seat, None, true);
    }
}

#[cfg(test)]
mod tests {
    use super::{Ask, CloseAsks, Press};

    const PLAY: &str = ":1.7";

    fn home() -> Option<String> {
        Some("home".into())
    }

    /// The launcher of "home" registered, with game 42 in window 1.
    fn asks() -> CloseAsks<u32> {
        let mut asks = CloseAsks::default();
        assert!(asks.add_asker(PLAY.into(), home()));
        asks.add_game(1, home(), 42);
        asks
    }

    fn request(press: Press) -> u32 {
        match press {
            Press::Ask(ask) => ask.request,
            press => panic!("the launcher is not asked: {press:?}"),
        }
    }

    #[test]
    fn a_registered_launcher_is_asked_with_the_games_workspace_and_id() {
        let mut asks = asks();
        let expected = Ask {
            request: 1,
            asker: PLAY.into(),
            workspace: home(),
            app_id: 42,
        };
        assert_eq!(asks.press(&1, false), Press::Ask(expected));
        assert_eq!(asks.answer(PLAY, 1), Some(1));
    }

    #[test]
    fn without_a_launcher_it_closes_at_once() {
        let mut asks = asks();
        assert!(asks.drop_asker(PLAY).is_empty());
        assert_eq!(asks.press(&1, false), Press::Close);
    }

    #[test]
    fn a_silent_launcher_is_given_up_and_its_late_answer_does_nothing() {
        let mut asks = asks();
        let first = request(asks.press(&1, false));
        assert_eq!(asks.give_up(first), Some(1));
        assert_eq!(asks.answer(PLAY, first), None);
        // Answered in time, the wait ends without a close, and the next press asks anew.
        let second = request(asks.press(&1, false));
        assert_ne!(first, second);
        assert_eq!(asks.answer(PLAY, second), Some(1));
        assert_eq!(asks.give_up(second), None);
    }

    #[test]
    fn a_launcher_that_leaves_the_bus_lets_go_of_what_waits_for_it() {
        let mut asks = asks();
        let open = request(asks.press(&1, false));
        assert_eq!(asks.drop_asker(PLAY), [1]);
        assert_eq!(asks.give_up(open), None);
        assert_eq!(asks.press(&1, false), Press::Close);
    }

    #[test]
    fn a_second_press_waits_for_the_first() {
        let mut asks = asks();
        request(asks.press(&1, false));
        assert_eq!(asks.press(&1, false), Press::Waits);
    }

    #[test]
    fn only_a_games_newest_window_without_a_parent_asks() {
        let mut asks = asks();
        asks.add_game(2, home(), 42);
        assert_eq!(asks.press(&1, false), Press::Close);
        assert_eq!(asks.press(&2, true), Press::Close);
        assert_eq!(asks.press(&9, false), Press::Close);
        request(asks.press(&2, false));
        // The newer one gone, the first is the game's again.
        asks.retain(|window| *window != 2);
        request(asks.press(&1, false));
    }

    #[test]
    fn a_window_that_went_away_is_forgotten() {
        let mut asks = asks();
        let open = request(asks.press(&1, false));
        asks.retain(|window| *window != 1);
        assert_eq!(asks.answer(PLAY, open), None);
        assert_eq!(asks.give_up(open), None);
    }

    #[test]
    fn two_games_in_two_workspaces_ask_apart() {
        let mut asks = asks();
        asks.add_game(2, Some("work".into()), 42);
        // Not the launcher of another workspace, but one outside all of them.
        assert_eq!(asks.press(&2, false), Press::Close);
        assert!(asks.add_asker(":1.9".into(), None));
        let work = request(asks.press(&2, false));
        let home = request(asks.press(&1, false));
        assert_eq!(asks.answer(PLAY, work), None);
        assert_eq!(asks.answer(":1.9", work), Some(2));
        assert_eq!(asks.answer(PLAY, home), Some(1));
    }
}
