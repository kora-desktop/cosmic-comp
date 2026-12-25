// SPDX-License-Identifier: GPL-3.0-only

//! Game mode draws only the game and the game's own windows on the game's desktop, so an
//! ordinary window there can't be seen or typed into. It never stays: it goes to an ordinary
//! desktop when it is asked for, and as soon as it is found there.

use super::*;
use crate::dbus::game_mode::{
    LAUNCHER_APP_ID, app_id_of, are_two_games, is_game_child, is_registered_game,
};

/// How far up a chain of dialogs to look, so a loop of parents ends.
const PARENTS: usize = 8;

/// The same for desktops, each made over the one before.
const DESKTOPS: usize = 8;

/// Kept on a window the person asked for while game mode hid it: it is an ordinary app, even when
/// game mode's controller started it.
struct AskedFor;

pub fn was_asked_for(window: &CosmicSurface) -> bool {
    window.user_data().get::<AskedFor>().is_some()
}

/// What decides whether an ordinary window may live on a desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DesktopFacts<H> {
    handle: H,
    /// A game's, or another fullscreen window's.
    taken: bool,
    empty: bool,
}

/// The desktop a window leaving a game's goes to: the first of `wanted` that is ordinary, else
/// one that holds windows, else an empty one. A window that is `fullscreen` itself takes only
/// an empty one.
fn ordinary_desktop<H: Copy + PartialEq>(
    desktops: &[DesktopFacts<H>],
    wanted: impl IntoIterator<Item = H>,
    fullscreen: bool,
) -> Option<H> {
    let fits = |desktop: &&DesktopFacts<H>| !desktop.taken && (desktop.empty || !fullscreen);
    wanted
        .into_iter()
        .find_map(|wanted| {
            desktops
                .iter()
                .filter(fits)
                .find(|desktop| desktop.handle == wanted)
        })
        .or_else(|| desktops.iter().filter(fits).find(|desktop| !desktop.empty))
        .or_else(|| desktops.iter().find(fits))
        .map(|desktop| desktop.handle)
}

/// The desktop that shows when the person leaves a game: the first of `wanted` that is here and
/// none of the `games`', else an ordinary one.
fn desktop_beside_games<H: Copy + PartialEq>(
    desktops: &[DesktopFacts<H>],
    games: &[GameDesktop<H>],
    wanted: impl IntoIterator<Item = H>,
) -> Option<H> {
    let is_here = |wanted: &H| desktops.iter().any(|desktop| desktop.handle == *wanted);
    let is_game = |wanted: &H| games.iter().any(|(game, _)| game == wanted);
    wanted
        .into_iter()
        .find(|wanted| is_here(wanted) && !is_game(wanted))
        .or_else(|| ordinary_desktop(desktops, [], false))
}

/// A game's desktop, and those its session came from.
pub type GameDesktop<H> = (H, [Option<H>; 2]);

/// The desktop to go back to from one that is on screen, `shown`. `left_for` names the desktop a
/// game that has `desktop` to itself was opened from.
fn desktop_before_games<H: Copy>(shown: H, left_for: impl Fn(H) -> Option<H>) -> H {
    let mut before = shown;
    for _ in 0..DESKTOPS {
        match left_for(before) {
            Some(left) => before = left,
            None => break,
        }
    }
    before
}

/// The home a fullscreen window's `own` desktop gets when the one it would go back to, `home`,
/// is a game's: closing a window never brings a game on screen. With no other desktop its own
/// is the home, and stays.
fn home_off_game<H: Copy + PartialEq>(
    desktops: &[DesktopFacts<H>],
    own: H,
    home: H,
    games: &[GameDesktop<H>],
) -> Option<H> {
    let (_, came_from) = games.iter().find(|(game, _)| *game == home)?;
    let others: Vec<_> = desktops
        .iter()
        .filter(|desktop| desktop.handle != own)
        .copied()
        .collect();
    Some(ordinary_desktop(&others, came_from.iter().flatten().copied(), false).unwrap_or(own))
}

/// [`home_off_game`] for the desktop at `own` of `set`. Without its home it would go to the
/// one beside it.
pub(super) fn set_home_off_game(
    set: &WorkspaceSet,
    own: usize,
    home: &WorkspaceHandle,
    games: &[GameDesktop<WorkspaceHandle>],
) -> Option<WorkspaceHandle> {
    let desktops: Vec<_> = set
        .workspaces
        .iter()
        .map(|workspace| DesktopFacts {
            handle: workspace.handle,
            taken: games.iter().any(|(game, _)| *game == workspace.handle)
                || workspace.get_fullscreen_surfaces().next().is_some(),
            empty: workspace.is_empty(),
        })
        .collect();
    let home = desktops
        .iter()
        .find(|desktop| desktop.handle == *home)
        .or_else(|| desktops.get(desktop_beside(own)))?;
    home_off_game(&desktops, desktops[own].handle, home.handle, games)
}

/// The first empty desktop of `desktops`, each with whether it is empty, that no fullscreen
/// window goes back to.
fn free_desktop<H: Copy>(
    desktops: impl IntoIterator<Item = (H, bool)>,
    is_home: impl Fn(&H) -> bool,
) -> Option<H> {
    desktops
        .into_iter()
        .find(|(desktop, empty)| *empty && !is_home(desktop))
        .map(|(desktop, _)| desktop)
}

/// Every window on `workspace`, minimized and fullscreen ones too.
fn windows_on(workspace: &Workspace) -> impl Iterator<Item = CosmicSurface> + '_ {
    workspace
        .mapped()
        .flat_map(|mapped| mapped.windows().map(|(window, _)| window))
        .chain(
            workspace
                .minimized_windows
                .iter()
                .flat_map(|minimized| minimized.windows()),
        )
        .chain(
            workspace
                .get_fullscreen_surfaces()
                .map(|fullscreen| fullscreen.surface.clone()),
        )
}

/// The dialog's parent among `windows`.
fn parent_among(window: &CosmicSurface, windows: &[CosmicSurface]) -> Option<CosmicSurface> {
    if let Some(parent) = window.0.toplevel().and_then(|toplevel| toplevel.parent()) {
        return windows.iter().find(|w| **w == parent).cloned();
    }
    let parent = window.transient_for()?;
    windows
        .iter()
        .find(|w| w.x11_key() == Some(parent))
        .cloned()
}

/// The window the chain of dialogs `window` belongs to starts from.
fn root_among(window: &CosmicSurface, windows: &[CosmicSurface]) -> CosmicSurface {
    let mut root = window.clone();
    for _ in 0..PARENTS {
        match parent_among(&root, windows) {
            Some(parent) => root = parent,
            None => break,
        }
    }
    root
}

impl Shell {
    fn game_modes(&self) -> impl Iterator<Item = &GameMode> {
        std::iter::once(&self.game_mode)
            .chain(self.game_sessions.parked.iter().map(|parked| &parked.mode))
    }

    /// Those of the game sessions first. A game that another one took the session from still fills
    /// its own.
    pub fn game_desktops(&self) -> Vec<GameDesktop<WorkspaceHandle>> {
        let sessions = self
            .game_modes()
            .filter(|mode| mode.active)
            .filter_map(|mode| Some((mode.workspace?, [mode.home_workspace, mode.came_from])));
        let live = &self.game_mode;
        let came_from = [live.home_workspace, live.came_from];
        let left_by_session = self
            .every_space()
            .filter(|desktop| {
                let mut windows = desktop.get_fullscreen_surfaces();
                windows.any(|fullscreen| is_registered_game(&fullscreen.surface))
            })
            .map(|desktop| (desktop.handle, came_from));
        sessions.chain(left_by_session).collect()
    }

    /// The desktop game mode goes back to when it starts with `game` while `shown` is on screen. A
    /// game that opened full screen has a desktop of its own there already.
    pub fn desktop_before_game(
        &self,
        game: &CosmicSurface,
        shown: WorkspaceHandle,
    ) -> WorkspaceHandle {
        let own = &self.workspaces().fullscreen_desktops;
        desktop_before_games(shown, |desktop| {
            own.iter()
                .find(|own| own.desktop == desktop)
                .filter(|own| own.window == *game || is_registered_game(&own.window))
                .map(|own| own.home)
        })
    }

    /// The desktop of `output` that shows when the person leaves the game on it, made when every
    /// other one is a game's: the one it was started from can be gone or another game's by now.
    pub fn desktop_beside_games(
        &mut self,
        output: &Output,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<usize> {
        let games = self.game_desktops();
        let desktops: Vec<_> = self
            .workspaces()
            .spaces_for_output(output)
            .map(|workspace| DesktopFacts {
                handle: workspace.handle,
                taken: games.iter().any(|(game, _)| *game == workspace.handle)
                    || (workspace.get_fullscreen_surfaces())
                        .any(|fullscreen| app_id_of(&fullscreen.surface) != 0),
                empty: workspace.is_empty(),
            })
            .collect();
        let wanted = [self.game_mode.home_workspace, self.game_mode.came_from];
        let desktop = desktop_beside_games(&desktops, &games, wanted.into_iter().flatten())
            .or_else(|| self.add_desktop(output, state))?;
        self.workspaces().idx_for_handle(output, &desktop)
    }

    /// The empty desktop of `output` a game takes, if one is free.
    pub fn free_desktop_for_game(&self, output: &Output) -> Option<WorkspaceHandle> {
        let realm = self.workspaces();
        free_desktop(
            realm
                .spaces_for_output(output)
                .map(|workspace| (workspace.handle, workspace.is_empty())),
            |desktop| realm.fullscreen_desktops.iter().any(|f| f.home == *desktop),
        )
    }

    /// The game session on whose desktop `window` is without being drawn there.
    pub fn game_mode_covering(&self, window: &CosmicSurface) -> Option<&GameMode> {
        self.game_modes().find(|mode| {
            let (true, Some(app_id), Some(desktop)) = (mode.active, mode.app_id, mode.workspace)
            else {
                return false;
            };
            // Over the launcher an app draws as soon as it is focused.
            app_id != LAUNCHER_APP_ID
                && !window.is_overlay()
                && mode.input_grab.as_ref() != Some(window)
                && !crate::dbus::game_mode::is_session_quick_access(self, window)
                && mode.game_surface.as_ref().map_or_else(
                    || app_id_of(window) != app_id,
                    |base| base != window && !is_game_child(base, app_id, window),
                )
                && self
                    .workspaces()
                    .space_for_handle(&desktop)
                    .is_some_and(|workspace| windows_on(workspace).any(|w| &w == window))
        })
    }

    /// The window of `surface` on any desktop on screen or off, minimized and fullscreen ones too.
    pub fn window_of_surface(&self, surface: &WlSurface) -> Option<CosmicSurface> {
        self.workspaces()
            .spaces()
            .flat_map(windows_on)
            .find(|window| window == surface)
    }

    /// A window the person asks for, on a desktop where game mode draws only the game, goes to
    /// an ordinary desktop with its dialogs. The game keeps its desktop, size and fullscreen.
    pub fn bring_off_game_desktop(
        &mut self,
        window: &CosmicSurface,
        state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> bool {
        let Some(mode) = self.game_mode_covering(window) else {
            return false;
        };
        let (Some(desktop), wanted) = (mode.workspace, [mode.home_workspace, mode.came_from])
        else {
            return false;
        };
        let Some(workspace) = self.workspaces().space_for_handle(&desktop) else {
            return false;
        };
        let here: Vec<_> = windows_on(workspace).collect();
        let root = root_among(window, &here);
        let family: Vec<_> = if self.game_mode_covering(&root).is_some() {
            here.iter()
                .filter(|w| root_among(w, &here) == root)
                .cloned()
                .collect()
        } else {
            vec![window.clone()]
        };
        for window in &family {
            window.user_data().insert_if_missing_threadsafe(|| AskedFor);
        }
        self.leave_game_desktop(&family, desktop, wanted, state, evlh)
    }

    /// The windows game mode does not draw on the live session's desktop, however they came there:
    /// folded in with another desktop, dragged, there before the game, or opened by another game
    /// that nobody waits for any more.
    pub fn strays_on_game_desktop(&self) -> Vec<CosmicSurface> {
        let mode = &self.game_mode;
        // A launching game's window can still be untagged.
        if !self.game_mode_shows_game() || mode.pending_app_id.is_some() {
            return Vec::new();
        }
        let Some(workspace) = mode
            .workspace
            .and_then(|desktop| self.workspaces().space_for_handle(&desktop))
            // The common case: the game alone.
            .filter(|workspace| workspace.len() > 1)
        else {
            return Vec::new();
        };
        let here: Vec<_> = windows_on(workspace).collect();
        here.iter()
            .filter(|window| self.is_stray(&root_among(window, &here)))
            .cloned()
            .collect()
    }

    fn is_stray(&self, window: &CosmicSurface) -> bool {
        self.opened_over_game_mode(window)
            || (self.game_mode.game_surface.as_ref())
                .is_some_and(|game| !window.is_useless() && are_two_games(game, window))
    }

    /// Sends `strays` to an ordinary desktop. The screen stays on the game.
    pub fn clear_game_desktop(
        &mut self,
        strays: &[CosmicSurface],
        state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) {
        let mode = &self.game_mode;
        let (Some(desktop), wanted) = (mode.workspace, [mode.home_workspace, mode.came_from])
        else {
            return;
        };
        self.leave_game_desktop(strays, desktop, wanted, state, evlh);
    }

    /// Whether `to` is the game's desktop, where `window`, an ordinary one, could not be seen.
    pub fn game_desktop_refuses(&self, window: &CosmicSurface, to: &WorkspaceHandle) -> bool {
        self.game_mode_shows_game()
            && self.game_mode.workspace == Some(*to)
            && self.is_stray(window)
    }

    fn leave_game_desktop(
        &mut self,
        windows: &[CosmicSurface],
        from: WorkspaceHandle,
        wanted: [Option<WorkspaceHandle>; 2],
        state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> bool {
        let mut moved = false;
        for window in windows {
            let Some(workspace) = self.workspaces().space_for_handle(&from) else {
                return moved;
            };
            let output = workspace.output.clone();
            let fullscreen = workspace
                .get_fullscreen_surfaces()
                .any(|f| &f.surface == window);
            let mapped = workspace
                .mapped()
                .find(|m| m.windows().any(|(w, _)| &w == window))
                .cloned();
            // Another tab of a stack that has moved already.
            if !windows_on(workspace).any(|w| &w == window) {
                continue;
            }
            let Some(to) = self.desktop_off_game(&output, wanted, fullscreen, state) else {
                return moved;
            };
            match mapped {
                Some(mapped) => {
                    let _ = self.move_element(None, &mapped, &from, &to, false, None, state);
                }
                None => {
                    let _ = self.move_window(None, window, &from, &to, false, None, state, evlh);
                }
            }
            moved = true;
            tracing::info!(
                target: crate::logger::GAMING_TARGET,
                app = %window.app_id(),
                desktop = self.workspaces().idx_for_handle(&output, &to).map(|idx| idx + 1),
                "a window game mode does not draw leaves the game's desktop"
            );
        }
        moved
    }

    /// An ordinary desktop of `output`, made when there is none.
    fn desktop_off_game(
        &mut self,
        output: &Output,
        wanted: [Option<WorkspaceHandle>; 2],
        fullscreen: bool,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let games: Vec<_> = self
            .game_modes()
            .filter(|mode| mode.active)
            .filter_map(|mode| mode.workspace)
            .collect();
        let desktops: Vec<_> = self
            .workspaces()
            .spaces_for_output(output)
            .map(|workspace| DesktopFacts {
                handle: workspace.handle,
                taken: games.contains(&workspace.handle)
                    || workspace.get_fullscreen_surfaces().next().is_some(),
                empty: workspace.is_empty(),
            })
            .collect();
        ordinary_desktop(&desktops, wanted.into_iter().flatten(), fullscreen)
            .or_else(|| self.add_desktop(output, state))
    }

    /// A new, empty desktop at the end of `output`'s.
    pub fn add_desktop(
        &mut self,
        output: &Output,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        // Desktops that span outputs stay index-aligned.
        let global = self.workspaces().mode == WorkspaceMode::Global;
        for set in self.workspaces_mut().sets.values_mut() {
            if global || &set.output == output {
                set.add_empty_workspace(state);
            }
        }
        self.workspaces()
            .sets
            .get(output)?
            .workspaces
            .last()
            .map(|workspace| workspace.handle)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DesktopFacts, desktop_before_games, desktop_beside_games, free_desktop, home_off_game,
        ordinary_desktop,
    };

    const MAIN: u32 = 1;
    const SECOND: u32 = 2;
    const GAME: u32 = 3;
    const SPARE: u32 = 4;

    fn desktop(handle: u32, taken: bool, empty: bool) -> DesktopFacts<u32> {
        DesktopFacts {
            handle,
            taken,
            empty,
        }
    }

    #[test]
    fn a_window_goes_to_the_desktop_the_game_was_started_from() {
        let desktops = [
            desktop(MAIN, false, false),
            desktop(SECOND, false, false),
            desktop(GAME, true, false),
            desktop(SPARE, false, true),
        ];
        assert_eq!(ordinary_desktop(&desktops, [SECOND], false), Some(SECOND));
    }

    #[test]
    fn without_that_desktop_it_joins_other_windows_before_an_empty_one() {
        let desktops = [
            desktop(SPARE, false, true),
            desktop(GAME, true, false),
            desktop(MAIN, false, false),
        ];
        assert_eq!(ordinary_desktop(&desktops, [], false), Some(MAIN));
        assert_eq!(ordinary_desktop(&desktops, [GAME], false), Some(MAIN));
        assert_eq!(ordinary_desktop(&desktops[..2], [], false), Some(SPARE));
    }

    #[test]
    fn a_fullscreen_window_takes_an_empty_desktop_only() {
        let desktops = [
            desktop(MAIN, false, false),
            desktop(GAME, true, false),
            desktop(SPARE, false, true),
        ];
        assert_eq!(ordinary_desktop(&desktops, [MAIN], true), Some(SPARE));
        assert_eq!(ordinary_desktop(&desktops[..2], [MAIN], true), None);
    }

    #[test]
    fn another_window_s_own_desktop_is_never_taken() {
        let desktops = [desktop(MAIN, true, false), desktop(GAME, true, false)];
        assert_eq!(ordinary_desktop(&desktops, [MAIN], false), None);
    }

    /// The launcher's own desktop has the game's as its home: it came to this screen while the
    /// game was on it, or the game took the empty desktop it had left.
    #[test]
    fn closing_the_launcher_leaves_the_game_off_screen() {
        let launcher = SPARE;
        let desktops = [
            desktop(MAIN, false, false),
            desktop(SECOND, false, false),
            desktop(GAME, true, false),
            desktop(launcher, false, true),
        ];
        let from = |from| [(GAME, from)];
        assert_eq!(
            home_off_game(&desktops, launcher, GAME, &from([Some(SECOND), None])),
            Some(SECOND),
            "where the game was started from"
        );
        assert_eq!(
            home_off_game(&desktops, launcher, GAME, &from([Some(launcher), None])),
            Some(MAIN),
            "never its own, which goes"
        );
        assert_eq!(
            home_off_game(&desktops, launcher, MAIN, &from([Some(SECOND), None])),
            None,
            "an ordinary home stays"
        );
    }

    #[test]
    fn with_only_games_beside_it_the_launcher_s_desktop_stays() {
        let desktops = [
            desktop(GAME, true, false),
            desktop(SECOND, true, false),
            desktop(MAIN, false, true),
        ];
        let games = [(GAME, [None, None]), (SECOND, [None, None])];
        assert_eq!(home_off_game(&desktops, MAIN, SECOND, &games), Some(MAIN));
    }

    /// The second game takes the empty desktop that the first was started from. Leaving one of
    /// them then showed the other.
    #[test]
    fn leaving_a_game_never_shows_another_one() {
        let started_from = Some(MAIN);
        for count in 1..=3 {
            // Three games' desktops, with the start's among them or not.
            for first in [MAIN, GAME] {
                let games: Vec<_> = (0..count).map(|n| (first + 10 * n, [None; 2])).collect();
                let of_games = || games.iter().map(|(game, _)| desktop(*game, true, false));
                let shown = |others: &[DesktopFacts<u32>]| {
                    let desktops: Vec<_> = of_games().chain(others.iter().copied()).collect();
                    desktop_beside_games(&desktops, &games, started_from)
                };
                let start_is_a_games = first == MAIN;
                assert_eq!(shown(&[]), None, "one is made");
                assert_eq!(shown(&[desktop(SPARE, false, true)]), Some(SPARE));
                let others = [desktop(SPARE, false, true), desktop(SECOND, false, false)];
                assert_eq!(
                    shown(&others),
                    Some(SECOND),
                    "with windows before an empty one"
                );
                if !start_is_a_games {
                    let others = [others[0], others[1], desktop(MAIN, false, true)];
                    assert_eq!(shown(&others), Some(MAIN));
                }
            }
        }
    }

    /// The game's own desktop counted as the one it came from, so quitting the game started over it
    /// brought it back.
    #[test]
    fn game_mode_goes_back_to_the_desktop_before_the_games() {
        let before = |shown, left_for: &[(u32, u32)]| {
            desktop_before_games(shown, |desktop| {
                let left = left_for.iter().find(|(own, _)| *own == desktop);
                left.map(|(_, left)| *left)
            })
        };
        assert_eq!(before(MAIN, &[(GAME, MAIN)]), MAIN);
        assert_eq!(before(GAME, &[(GAME, MAIN)]), MAIN);
        assert_eq!(before(SPARE, &[(GAME, MAIN), (SPARE, GAME)]), MAIN);
        // One that lost its home goes back to itself.
        assert_eq!(before(GAME, &[(GAME, GAME)]), GAME);
    }

    #[test]
    fn a_game_never_takes_a_desktop_a_fullscreen_window_goes_back_to() {
        let desktops = [(MAIN, false), (SECOND, true), (SPARE, true)];
        assert_eq!(free_desktop(desktops, |_| false), Some(SECOND));
        assert_eq!(free_desktop(desktops, |d| *d == SECOND), Some(SPARE));
        assert_eq!(free_desktop(desktops[..2].to_vec(), |d| *d == SECOND), None);
    }
}
