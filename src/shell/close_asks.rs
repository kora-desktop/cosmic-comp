// SPDX-License-Identifier: GPL-3.0-only

//! Asking a game's launcher before a person's Close reaches the game's window, so that it can ask
//! "Quit the game?" first (`SetCloseAsker` on `inc.kora.GameMode`). With nobody registered, or no
//! answer in time, the close goes through as for any window.

use std::time::{Duration, Instant};

use smithay::{
    input::Seat,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::backend::ObjectId,
    },
    utils::IsAlive,
};
use tracing::{info, warn};

use super::{
    CosmicMapped, CosmicSurface, Shell, Workspace, WorkspaceDelta, WorkspaceSet, Workspaces,
    focus::FocusTarget, seats::SeatExt,
};
use crate::{
    dbus::game_mode::{
        LAUNCHER_APP_ID, app_id_of, base_candidate_rank, is_launcher_window, is_launchers_own,
        launcher_client_of,
    },
    logger::GAMING_TARGET,
    state::State,
    wayland::protocols::workspace::{State as WState, WorkspaceHandle, WorkspaceUpdateGuard},
};

/// How long a window waits for the launcher's answer. Without a graphics card it may take a second
/// for each of its frames.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// How long after its answer the launcher may take to open the window it asks in. It gives its
/// question up after ten seconds itself, and would come forward without one.
const WINDOW_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct Asker {
    /// Its unique bus name.
    name: String,
    pid: u32,
    /// The Kora workspace it runs in.
    workspace: Option<String>,
}

#[derive(Debug)]
struct Game<W> {
    window: W,
    workspace: Option<String>,
    app_id: u32,
}

/// What the person had before them when they pressed Close.
#[derive(Debug, Clone)]
struct AtPress<W, K> {
    /// What held the keyboard exclusively.
    holders: Vec<K>,
    /// The window in front.
    front: Option<W>,
    /// The person has worked in a window or started something since.
    moved_on: bool,
}

impl<W, K> Default for AtPress<W, K> {
    fn default() -> Self {
        Self {
            holders: Vec::new(),
            front: None,
            moved_on: false,
        }
    }
}

impl<W: PartialEq, K: PartialEq> AtPress<W, K> {
    /// How the launcher comes, with `front` in front and `holders` and `field` as in
    /// [`Comes::past`] now. It takes the keyboard from no window the person went on to.
    fn comes(&self, front: Option<&W>, holders: &[K], field: Option<&K>) -> Comes {
        if self.moved_on || self.front.as_ref() != front {
            Comes::Marked
        } else {
            Comes::past(&self.holders, holders, field)
        }
    }
}

#[derive(Debug)]
struct Open<W, K> {
    request: u32,
    asker: String,
    window: W,
    at_press: AtPress<W, K>,
}

/// A launcher that asks about `game` and has no window yet.
#[derive(Debug)]
struct Coming<W, K> {
    game: W,
    realm: String,
    asker: String,
    pid: u32,
    until: Instant,
    at_press: AtPress<W, K>,
}

/// A game the launcher asks the person about.
#[derive(Debug)]
struct Asked<W> {
    request: u32,
    asker: String,
    game: W,
}

/// How the launcher comes to ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Comes {
    /// In front, with the keyboard.
    InFront,
    /// On screen, behind what the person pressed Close in, such as a menu that stays open. That
    /// keeps the keyboard, and hands it to the launcher when it closes.
    Behind,
    /// Not on screen: its desktop is marked.
    Marked,
}

impl Comes {
    /// By what held the keyboard at the press and holds it `now`. One that opened since, such as
    /// a password prompt, is not disturbed, nor is a panel's `field` that is typed in since.
    fn past<K: PartialEq>(at_press: &[K], now: &[K], field: Option<&K>) -> Self {
        if now
            .iter()
            .chain(field)
            .any(|holder| !at_press.contains(holder))
        {
            Self::Marked
        } else if now.is_empty() {
            Self::InFront
        } else {
            Self::Behind
        }
    }
}

/// What to send the launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub request: u32,
    pub asker: String,
    pub workspace: Option<String>,
    pub app_id: u32,
    /// The registered process the window belongs to.
    pub process: Option<u32>,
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
pub struct CloseAsks<W, K> {
    askers: Vec<Asker>,
    /// The windows game mode took and those of registered games, the newest last.
    games: Vec<Game<W>>,
    open: Vec<Open<W, K>>,
    coming: Vec<Coming<W, K>>,
    /// Until the question is over, or the person went to another window from it.
    asked: Vec<Asked<W>>,
    /// The slide that brought a launcher's desktop up, and the game asked about.
    slid: Option<(Instant, W)>,
    last_request: u32,
}

impl<W, K> Default for CloseAsks<W, K> {
    fn default() -> Self {
        Self {
            askers: Vec::new(),
            games: Vec::new(),
            open: Vec::new(),
            coming: Vec::new(),
            asked: Vec::new(),
            slid: None,
            last_request: 0,
        }
    }
}

impl<W: Clone + PartialEq, K: Clone + PartialEq> CloseAsks<W, K> {
    /// The newest connection to register in a workspace is the one asked, and once it leaves the
    /// one before. Whether it is new.
    pub fn add_asker(&mut self, name: String, pid: u32, workspace: Option<String>) -> bool {
        let new = self.askers.iter().all(|asker| asker.name != name);
        self.askers.retain(|asker| asker.name != name);
        self.askers.push(Asker {
            name,
            pid,
            workspace,
        });
        new
    }

    /// The windows still waiting for this connection, which nobody answers for now.
    pub fn drop_asker(&mut self, name: &str) -> Vec<W> {
        self.askers.retain(|asker| asker.name != name);
        self.coming.retain(|coming| coming.asker != name);
        self.asked.retain(|asked| asked.asker != name);
        (self.open.extract_if(.., |open| open.asker == name))
            .map(|open| open.window)
            .collect()
    }

    /// A window known already keeps its place, and its workspace when none is known this time.
    pub fn add_game(&mut self, window: W, workspace: Option<String>, app_id: u32) {
        if let Some(game) = self.games.iter_mut().find(|game| game.window == window) {
            game.workspace = workspace.or(game.workspace.take());
            game.app_id = app_id;
            return;
        }
        self.games.push(Game {
            window,
            workspace,
            app_id,
        });
    }

    /// Only the window that stands for its game asks, the one with the highest `rank` and of
    /// equals the newest. The game's others close directly, as does one without a rank.
    /// Games of other stores share one app id, so windows with a registered `process` are told
    /// apart by it alone.
    pub fn press<R: Ord>(
        &mut self,
        window: &W,
        process: impl Fn(&W) -> Option<u32>,
        rank: impl Fn(&W) -> Option<R>,
    ) -> Press {
        if self.open.iter().any(|open| open.window == *window) {
            return Press::Waits;
        }
        let Some(game) = self.games.iter().find(|game| game.window == *window) else {
            return Press::Close;
        };
        let own = process(window);
        let same_game = |other: &&Game<W>| match (own, process(&other.window)) {
            (None, None) => other.app_id == game.app_id && other.workspace == game.workspace,
            (own, other) => own == other,
        };
        let stands_for_game = (self.games.iter())
            .filter(same_game)
            .filter_map(|other| Some((rank(&other.window)?, &other.window)))
            .max_by(|(a, _), (b, _)| a.cmp(b))
            .is_some_and(|(_, best)| best == window);
        // One outside every workspace answers for all of them, one inside only for its own.
        let asker = [&game.workspace, &None]
            .into_iter()
            .find_map(|workspace| (self.askers.iter().rev()).find(|a| a.workspace == *workspace));
        let Some(asker) = asker.filter(|_| stands_for_game) else {
            return Press::Close;
        };
        self.last_request += 1;
        self.open.push(Open {
            request: self.last_request,
            asker: asker.name.clone(),
            window: window.clone(),
            at_press: AtPress::default(),
        });
        Press::Ask(Ask {
            request: self.last_request,
            asker: asker.name.clone(),
            workspace: game.workspace.clone(),
            app_id: game.app_id,
            process: own,
        })
    }

    /// `holders` had the keyboard and `front` was in front at the press that asked `request`.
    fn pressed_under(&mut self, request: u32, holders: Vec<K>, front: Option<W>) {
        if let Some(open) = self.open.iter_mut().find(|open| open.request == request) {
            open.at_press = AtPress {
                holders,
                front,
                moved_on: false,
            };
        }
    }

    fn at_press(&self, request: u32) -> AtPress<W, K> {
        let open = self.open.iter().find(|open| open.request == request);
        open.map(|open| open.at_press.clone()).unwrap_or_default()
    }

    /// The window an answer is about; none when it is late, unknown or from someone else.
    pub fn answer(&mut self, name: &str, request: u32) -> Option<W> {
        let at = (self.open.iter()).position(|o| o.request == request && o.asker == name)?;
        Some(self.open.remove(at).window)
    }

    /// The answer to `request` was that the person is asked about `game`.
    fn asks_about(&mut self, name: &str, request: u32, game: W) {
        self.asked.retain(|asked| asked.game != game);
        self.asked.push(Asked {
            request,
            asker: name.to_owned(),
            game,
        });
    }

    /// The question of `request` is over, answered or not. Whether there was one.
    fn question_over(&mut self, name: &str, request: u32) -> bool {
        let asked = self.asked.len();
        self.asked
            .retain(|asked| asked.asker != name || asked.request != request);
        self.asked.len() != asked
    }

    /// Whether the person is asked about one of the windows for which `is` holds.
    pub fn asks_about_any(&self, is: impl Fn(&W) -> bool) -> bool {
        self.asked.iter().any(|asked| is(&asked.game))
    }

    /// The person went on from the questions, which stay where they are.
    pub fn left_questions(&mut self) {
        self.asked.clear();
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
        self.coming.retain(|coming| keep(&coming.game));
        self.asked.retain(|asked| keep(&asked.game));
        self.slid.take_if(|(_, game)| !keep(game));
    }

    /// Whether a press in `window`, on the desktop that `slide` takes away, keeps the person
    /// there: the slide is that of a question, and the press not a second one on the game's Close.
    fn stays_in(&self, window: &W, slide: Instant) -> bool {
        (self.slid.as_ref()).is_some_and(|(begun, game)| *begun == slide && game != window)
    }

    /// `asker` asks about `game` and has no window in `realm` yet.
    fn expect_launcher(
        &mut self,
        asker: &str,
        realm: String,
        game: W,
        at_press: AtPress<W, K>,
        now: Instant,
    ) {
        self.coming.retain(|coming| coming.realm != realm);
        let Some(asker) = self.askers.iter().find(|a| a.name == asker) else {
            return;
        };
        self.coming.push(Coming {
            game,
            realm,
            asker: asker.name.clone(),
            pid: asker.pid,
            until: now + WINDOW_WAIT,
            at_press,
        });
    }

    pub fn awaits_launcher(&self) -> bool {
        !self.coming.is_empty()
    }

    /// Whether it matters where the person goes on to.
    pub fn person_waits(&self) -> bool {
        !self.open.is_empty() || !self.coming.is_empty()
    }

    /// The person works in the window `to` or started something: a launcher that asks does not
    /// take the keyboard from it. Work in the game it is asked about changes nothing before its
    /// answer.
    pub fn person_moved_on(&mut self, to: Option<&W>) {
        for coming in &mut self.coming {
            coming.at_press.moved_on = true;
        }
        for open in &mut self.open {
            open.at_press.moved_on |= to != Some(&open.window);
        }
    }

    /// The game that a launcher whose first window opens in `realm` asks about, and how it comes
    /// with `holders` having the keyboard now, or a panel's `field`. `own` tells whether the
    /// window is the launcher's with that pid.
    fn launcher_came(
        &mut self,
        realm: &str,
        front: Option<&W>,
        holders: &[K],
        field: Option<&K>,
        now: Instant,
        own: impl Fn(u32) -> bool,
    ) -> Option<(W, Comes)> {
        self.coming.retain(|coming| now < coming.until);
        let at = (self.coming.iter()).position(|c| c.realm == realm && own(c.pid))?;
        let coming = self.coming.remove(at);
        Some((coming.game, coming.at_press.comes(front, holders, field)))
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

/// Whether `window` is the launcher's main one.
pub(super) fn is_launchers(window: &CosmicSurface) -> bool {
    app_id_of(window) == LAUNCHER_APP_ID && launcher_client_of(window).is_some()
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

/// Every window with its desktop. One kept on all of them is on the one that shows.
pub(super) fn windows_in(
    desktops: &Workspaces,
) -> impl Iterator<Item = (CosmicSurface, WorkspaceHandle)> + '_ {
    desktops.sets.values().flat_map(windows_of)
}

/// [`windows_in`], on one output.
pub(super) fn windows_of(
    set: &WorkspaceSet,
) -> impl Iterator<Item = (CosmicSurface, WorkspaceHandle)> + '_ {
    let shown = set.workspaces.get(set.active).map(|desktop| desktop.handle);
    let kept = (set.sticky_layer.mapped())
        .flat_map(|mapped| mapped.windows().map(|(window, _)| window))
        .chain(set.minimized_windows.iter().flat_map(|m| m.windows()))
        .filter_map(move |window| Some((window, shown?)));
    (set.workspaces.iter())
        .flat_map(|desktop| windows_on(desktop).map(|window| (window, desktop.handle)))
        .chain(kept)
}

impl Shell {
    /// The desktop `window` is on, in any workspace.
    pub fn desktop_of(&self, window: &CosmicSurface) -> Option<WorkspaceHandle> {
        self.realm_and_desktop_of(window)
            .map(|(_, desktop)| desktop)
    }

    fn realm_and_desktop_of(&self, window: &CosmicSurface) -> Option<(&str, WorkspaceHandle)> {
        self.realms.iter().find_map(|(realm, desktops)| {
            let (_, desktop) = windows_in(desktops).find(|(w, _)| w == window)?;
            Some((realm.as_str(), desktop))
        })
    }

    /// How well `window` stands for its game: the one game mode controls first, then as game mode
    /// picks a game's window. None for one with a parent or on no desktop.
    fn game_window_rank(&self, window: &CosmicSurface) -> Option<impl Ord + use<>> {
        if window.is_useless() || window.has_parent() || self.realm_and_desktop_of(window).is_none()
        {
            return None;
        }
        let controlled = self.game_mode_controls(window) || self.another_sessions_game(window);
        Some((controlled, base_candidate_rank(window)))
    }

    /// What a person's Close on `window` does.
    fn press_close(&mut self, window: &CosmicSurface) -> Press {
        let mut asks = std::mem::take(&mut self.close_asks);
        let press = asks.press(
            window,
            |window| self.registered_game_pid(window),
            |window| self.game_window_rank(window),
        );
        if let Press::Ask(ask) = &press {
            let holders = self.keyboard_holders().into_iter();
            let holders = holders.chain(self.field_in_use()).collect();
            asks.pressed_under(ask.request, holders, self.window_in_front());
        }
        self.close_asks = asks;
        press
    }

    fn launcher_in_realm(&self, realm: &str) -> Option<(CosmicSurface, WorkspaceHandle)> {
        windows_in(self.realms.get(realm)?)
            .find(|(w, _)| w.alive() && !w.is_useless() && is_launchers(w))
    }

    /// Whether the launcher in front on `desktop` asks about a window that is kept on every one of
    /// `desktops`: it is drawn over the kept windows then, which would hide the question.
    pub fn asks_over_kept_windows(
        &self,
        desktops: &WorkspaceSet,
        desktop: &Workspace,
        seat: &Seat<State>,
    ) -> bool {
        let is_kept = |game: &CosmicSurface| {
            let mut kept = desktops.sticky_layer.mapped();
            kept.any(|mapped| mapped.windows().any(|(window, _)| window == *game))
        };
        self.close_asks.asks_about_any(is_kept)
            && (desktop.focus_stack.get(seat).last())
                .is_some_and(|front| is_launchers(&front.window()))
    }

    /// The window the person has in front: the one with the keyboard, else the one that gets it
    /// back from a panel or the overview.
    fn window_in_front(&self) -> Option<CosmicSurface> {
        let seat = self.seats.last_active();
        let focused = (seat.get_keyboard())
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|focus| focus.active_window());
        focused.or_else(|| {
            // Not where the pointer is: a panel there leaves the window in front on its own screen.
            let desktop = self.active_space(&seat.active_window_output())?;
            Some(desktop.focus_stack.get(seat).last()?.window())
        })
    }

    /// Before `window` maps: the game its launcher asks about in it, and how it comes.
    pub fn launcher_came(&mut self, window: &CosmicSurface) -> Option<(CosmicSurface, Comes)> {
        if !self.close_asks.awaits_launcher() || !is_launcher_window(window) || window.has_parent()
        {
            return None;
        }
        let client = launcher_client_of(window)?;
        let realm = crate::workspace_tag::realm_for(
            self.client_workspace(window).as_deref(),
            self.active_realm(),
        );
        let (front, holders) = (self.window_in_front(), self.keyboard_holders());
        let field = self.field_in_use();
        self.close_asks.retain(|window| window.alive());
        self.close_asks.launcher_came(
            &realm,
            front.as_ref(),
            &holders,
            field.as_ref(),
            Instant::now(),
            |pid| is_launchers_own(&client, pid),
        )
    }

    /// The person pressed in `window`. When a question slides its desktop away, they stay there
    /// and the question waits behind.
    pub fn stay_with(
        &mut self,
        window: &CosmicSurface,
        marks: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let left = self.workspaces().sets.iter().find_map(|(output, set)| {
            let Some((from, WorkspaceDelta::Shortcut(slide))) = set.previously_active else {
                return None;
            };
            let stays = self.close_asks.stays_in(window, slide)
                && windows_on(set.workspaces.get(from)?).any(|w| w == *window);
            stays.then(|| (output.clone(), from, set.workspaces[set.active].handle))
        });
        if let Some((output, idx, launchers)) = left
            && (self.activate(&output, idx, WorkspaceDelta::new_shortcut(), marks)).is_ok()
        {
            info!(target: GAMING_TARGET, "the person went on; the launcher's question waits behind");
            marks.add_workspace_state(&launchers, WState::Urgent);
        }
    }

    /// Whether the launcher draws its question over `game`: game mode has it on the screen.
    /// Over one in an ordinary window, also one kept on every desktop, it has to come forward.
    fn launcher_draws_over(&self, game: &CosmicSurface, desktop: &WorkspaceHandle) -> bool {
        (self.game_mode_controls(game) || self.another_sessions_game(game))
            && !game.is_minimized()
            && self.workspaces().output_showing(desktop).is_some()
    }
}

impl State {
    /// Closes what a person asked to close, a game's window once its launcher agrees. What the
    /// compositor closes by itself calls `CosmicSurface::close`.
    pub fn close_by_person(&mut self, target: impl Into<CloseTarget>) {
        let target = target.into();
        let window = target.surface();
        let press = self.common.shell.write().press_close(&window);
        let ask = match press {
            Press::Close => return target.send_close(),
            Press::Waits => return,
            Press::Ask(ask) => ask,
        };
        let request = ask.request;
        info!(target: GAMING_TARGET, request, app_id = ask.app_id, process = ask.process, "asking the launcher before closing the game");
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

    pub fn set_close_asker(&mut self, name: String, pid: u32, workspace: Option<String>, on: bool) {
        if on {
            info!(target: GAMING_TARGET, %name, ?workspace, "asked before a game's window closes");
            let new =
                (self.common.shell.write().close_asks).add_asker(name.clone(), pid, workspace);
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
        let (window, at_press) = {
            let asks = &mut self.common.shell.write().close_asks;
            let at_press = asks.at_press(request);
            (asks.answer(name, request), at_press)
        };
        let Some(window) = window.filter(|window| window.alive()) else {
            let mut shell = self.common.shell.write();
            if !taken && shell.close_asks.question_over(name, request) {
                info!(target: GAMING_TARGET, request, "the launcher's question is over");
                for output in shell.outputs() {
                    self.backend.schedule_render(output);
                }
            }
            return;
        };
        info!(target: GAMING_TARGET, request, taken, "the launcher answered");
        if !taken {
            window.close();
            return;
        }
        (self.common.shell.write().close_asks).asks_about(name, request, window.clone());
        self.show_launcher_asking_about(&window, name, at_press);
        self.leave_overview();
    }

    /// Brings the launcher forward to ask about `game`: the person's click on Close asked for it.
    /// Without a window yet, its first one comes forward.
    fn show_launcher_asking_about(
        &mut self,
        game: &CosmicSurface,
        asker: &str,
        at_press: AtPress<CosmicSurface, ObjectId>,
    ) {
        let (launcher, comes) = {
            let mut shell = self.common.shell.write();
            let Some((realm, desktop)) = shell.realm_and_desktop_of(game) else {
                return;
            };
            let launcher = shell.launcher_in_realm(realm);
            let (front, field) = (shell.window_in_front(), shell.field_in_use());
            let comes = at_press.comes(front.as_ref(), &shell.keyboard_holders(), field.as_ref());
            if launcher.is_none() && !shell.launcher_draws_over(game, &desktop) {
                let realm = realm.to_owned();
                info!(target: GAMING_TARGET, realm, "the launcher that asks has no window yet");
                (shell.close_asks).expect_launcher(
                    asker,
                    realm,
                    game.clone(),
                    at_press,
                    Instant::now(),
                );
            }
            (launcher, comes)
        };
        if let Some((launcher, _)) = launcher {
            self.show_launcher_over_apps(launcher, game, comes);
        }
    }

    /// Over a game on screen the launcher draws the question itself. One in another workspace only
    /// gets marked.
    pub fn show_launcher_over_apps(
        &mut self,
        launcher: CosmicSurface,
        game: &CosmicSurface,
        comes: Comes,
    ) {
        let (desktop, here, shown) = {
            let shell = self.common.shell.read();
            let drawn_over = (shell.realm_and_desktop_of(game))
                .is_none_or(|(_, desktop)| shell.launcher_draws_over(game, &desktop));
            if drawn_over {
                return;
            }
            let Some((realm, desktop)) = shell.realm_and_desktop_of(&launcher) else {
                return;
            };
            let here = realm == shell.active_realm();
            let shown = here && shell.workspaces().output_showing(&desktop).is_some();
            (desktop, here, shown)
        };
        if !here || comes == Comes::Marked {
            if shown {
                return;
            }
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
            let set = shell.workspaces().sets.get(&output);
            let slid = match set.and_then(|set| set.previously_active) {
                Some((_, WorkspaceDelta::Shortcut(slide))) => Some((slide, game.clone())),
                _ => None,
            };
            shell.close_asks.slid = slid;
            let target = match shell.element_for_surface(&launcher) {
                Some(mapped) => {
                    mapped.focus_window(&launcher);
                    FocusTarget::Window(mapped.clone())
                }
                None => FocusTarget::Fullscreen(launcher),
            };
            (seat, target)
        };
        if comes == Comes::InFront {
            Shell::set_focus(self, Some(&target.into()), &seat, None, true);
        } else {
            self.common.shell.write().focus_next(target, &seat);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{Ask, AtPress, CloseAsks, Comes, Press};

    const PLAY: &str = ":1.7";
    const PLAY_PID: u32 = 71;

    /// By window, and by what holds the keyboard.
    type Asks = CloseAsks<u32, char>;

    /// Every window of one process.
    fn one(_: &u32) -> Option<u32> {
        Some(700)
    }

    /// Every window as good as the next.
    fn even(_: &u32) -> Option<u32> {
        Some(0)
    }

    fn home() -> Option<String> {
        Some("home".into())
    }

    /// The launcher of "home" registered, with game 42 in window 1.
    fn asks() -> Asks {
        let mut asks = Asks::default();
        assert!(asks.add_asker(PLAY.into(), PLAY_PID, home()));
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
            process: Some(700),
        };
        assert_eq!(asks.press(&1, one, even), Press::Ask(expected));
        assert_eq!(asks.answer(PLAY, 1), Some(1));
    }

    #[test]
    fn without_a_launcher_it_closes_at_once() {
        let mut asks = asks();
        assert!(asks.drop_asker(PLAY).is_empty());
        assert_eq!(asks.press(&1, one, even), Press::Close);
    }

    #[test]
    fn a_silent_launcher_is_given_up_and_its_late_answer_does_nothing() {
        let mut asks = asks();
        let first = request(asks.press(&1, one, even));
        assert_eq!(asks.give_up(first), Some(1));
        assert_eq!(asks.answer(PLAY, first), None);
        // Answered in time, the wait ends without a close, and the next press asks anew.
        let second = request(asks.press(&1, one, even));
        assert_ne!(first, second);
        assert_eq!(asks.answer(PLAY, second), Some(1));
        assert_eq!(asks.give_up(second), None);
    }

    #[test]
    fn a_launcher_that_leaves_the_bus_lets_go_of_what_waits_for_it() {
        let mut asks = asks();
        let open = request(asks.press(&1, one, even));
        assert_eq!(asks.drop_asker(PLAY), [1]);
        assert_eq!(asks.give_up(open), None);
        assert_eq!(asks.press(&1, one, even), Press::Close);
    }

    #[test]
    fn once_the_newest_launcher_leaves_the_one_before_is_asked() {
        let mut asks = asks();
        assert!(asks.add_asker(":1.9".into(), 91, home()));
        let asker = |press| match press {
            Press::Ask(ask) => ask.asker,
            press => panic!("no launcher is asked: {press:?}"),
        };
        assert_eq!(asker(asks.press(&1, one, even)), ":1.9");
        assert_eq!(asks.drop_asker(":1.9"), [1]);
        assert_eq!(asker(asks.press(&1, one, even)), PLAY);
    }

    #[test]
    fn a_second_press_waits_for_the_first() {
        let mut asks = asks();
        request(asks.press(&1, one, even));
        assert_eq!(asks.press(&1, one, even), Press::Waits);
    }

    #[test]
    fn two_games_with_one_id_in_one_workspace_ask_apart() {
        let mut asks = Asks::default();
        asks.add_asker(PLAY.into(), PLAY_PID, home());
        asks.add_game(1, home(), 2);
        asks.add_game(2, home(), 2);
        for (window, process) in [(1, 700), (2, 800)] {
            match asks.press(&window, |w| Some([700, 800][*w as usize - 1]), even) {
                Press::Ask(ask) => assert_eq!((ask.app_id, ask.process), (2, Some(process))),
                press => panic!("window {window} is not asked about: {press:?}"),
            }
        }
    }

    #[test]
    fn of_one_processs_windows_only_the_one_that_stands_for_the_game_asks() {
        // The game, a small window it opened later and a dialog, which has no rank.
        let rank = |window: &u32| [None, Some(9), Some(1), None][*window as usize];
        let mut asks = asks();
        asks.add_game(2, home(), 42);
        asks.add_game(3, home(), 42);
        assert_eq!(asks.press(&2, one, rank), Press::Close);
        assert_eq!(asks.press(&3, one, rank), Press::Close);
        request(asks.press(&1, one, rank));
        // With the game gone, the small one is what is left of it.
        asks.retain(|window| *window != 1);
        request(asks.press(&2, one, rank));
    }

    #[test]
    fn of_equal_windows_the_newest_asks() {
        let mut asks = asks();
        asks.add_game(2, home(), 42);
        // Seen again, the first keeps its place.
        asks.add_game(1, home(), 42);
        assert_eq!(asks.press(&1, one, even), Press::Close);
        assert_eq!(asks.press(&9, one, even), Press::Close);
        request(asks.press(&2, one, even));
        asks.retain(|window| *window != 2);
        request(asks.press(&1, one, even));
    }

    #[test]
    fn without_a_process_the_id_and_the_workspace_tell_games_apart() {
        let mut asks = Asks::default();
        asks.add_asker(PLAY.into(), PLAY_PID, None);
        asks.add_game(1, home(), 42);
        asks.add_game(2, home(), 42);
        asks.add_game(3, home(), 43);
        asks.add_game(4, Some("work".into()), 42);
        assert_eq!(asks.press(&1, |_| None, even), Press::Close);
        for window in [2, 3, 4] {
            request(asks.press(&window, |_| None, even));
        }
    }

    #[test]
    fn a_window_with_a_process_and_one_without_are_two_games() {
        let mut asks = asks();
        asks.add_game(2, home(), 42);
        let first = |window: &u32| (*window == 1).then_some(700);
        request(asks.press(&1, first, even));
        request(asks.press(&2, first, even));
    }

    #[test]
    fn a_window_that_went_away_is_forgotten() {
        let mut asks = asks();
        let open = request(asks.press(&1, one, even));
        asks.retain(|window| *window != 1);
        assert_eq!(asks.answer(PLAY, open), None);
        assert_eq!(asks.give_up(open), None);
    }

    #[test]
    fn a_question_is_there_until_it_is_over_or_left() {
        let mut asks = asks();
        let about = |asks: &Asks, game| asks.asks_about_any(|asked| *asked == game);
        asks.asks_about(PLAY, 1, 1);
        assert!(about(&asks, 1) && !about(&asks, 2));
        assert!(!asks.question_over(PLAY, 2), "another request");
        assert!(!asks.question_over(":1.9", 1), "somebody else's");
        assert!(asks.question_over(PLAY, 1));
        assert!(!about(&asks, 1));

        // Asked once more meanwhile, the first request says nothing about it.
        asks.asks_about(PLAY, 3, 1);
        asks.asks_about(PLAY, 4, 1);
        assert!(!asks.question_over(PLAY, 3));
        assert!(about(&asks, 1));
        asks.left_questions();
        assert!(!about(&asks, 1));

        asks.asks_about(PLAY, 5, 1);
        asks.retain(|window| *window != 1);
        assert!(!about(&asks, 1), "its window is gone");
        asks.asks_about(PLAY, 6, 2);
        asks.drop_asker(PLAY);
        assert!(!about(&asks, 2), "the launcher is gone");
    }

    #[test]
    fn two_games_in_two_workspaces_ask_apart() {
        let mut asks = asks();
        asks.add_game(2, Some("work".into()), 42);
        // Not the launcher of another workspace, but one outside all of them.
        assert_eq!(asks.press(&2, |_| None, even), Press::Close);
        assert!(asks.add_asker(":1.9".into(), 91, None));
        let work = request(asks.press(&2, |_| None, even));
        let home = request(asks.press(&1, |_| None, even));
        assert_eq!(asks.answer(PLAY, work), None);
        assert_eq!(asks.answer(":1.9", work), Some(2));
        assert_eq!(asks.answer(PLAY, home), Some(1));
    }

    /// Close was pressed with this window in front.
    fn over(front: u32) -> AtPress<u32, char> {
        AtPress {
            front: Some(front),
            ..Default::default()
        }
    }

    /// The launcher of "home" asks about window 1 without a window of its own, with window 5 in
    /// front.
    fn asking() -> (Asks, Instant) {
        let (mut asks, now) = (asks(), Instant::now());
        asks.expect_launcher(PLAY, "home".into(), 1, over(5), now);
        (asks, now)
    }

    fn plays(pid: u32) -> bool {
        pid == PLAY_PID
    }

    #[test]
    fn the_first_window_of_the_launcher_that_asks_comes_forward() {
        let (mut asks, now) = asking();
        let later = now + Duration::from_secs(4);
        let came = asks.launcher_came("home", Some(&5), &[], None, later, plays);
        assert_eq!(came, Some((1, Comes::InFront)));
        assert_eq!(
            asks.launcher_came("home", Some(&5), &[], None, later, plays),
            None
        );
    }

    #[test]
    fn a_window_that_only_names_itself_the_launcher_is_not_the_one_awaited() {
        let (mut asks, now) = asking();
        assert_eq!(
            asks.launcher_came("home", Some(&5), &[], None, now, |_| false),
            None
        );
        let came = asks.launcher_came("home", Some(&5), &[], None, now, plays);
        assert_eq!(
            came,
            Some((1, Comes::InFront)),
            "nor does it stand in its way"
        );
    }

    #[test]
    fn a_launcher_in_another_workspace_is_not_the_one_awaited() {
        let (mut asks, now) = asking();
        assert_eq!(
            asks.launcher_came("work", Some(&5), &[], None, now, plays),
            None
        );
        assert!(
            asks.launcher_came("home", Some(&5), &[], None, now, plays)
                .is_some()
        );
    }

    #[test]
    fn a_launcher_that_takes_too_long_is_an_ordinary_window() {
        let (mut asks, now) = asking();
        let late = now + Duration::from_secs(10);
        assert_eq!(
            asks.launcher_came("home", Some(&5), &[], None, late, plays),
            None
        );
    }

    #[test]
    fn a_launcher_is_not_awaited_once_the_game_is_gone() {
        let (mut asks, now) = asking();
        asks.retain(|window| *window != 1);
        assert_eq!(
            asks.launcher_came("home", Some(&5), &[], None, now, plays),
            None
        );
    }

    #[test]
    fn a_launcher_is_not_awaited_once_it_left_the_bus() {
        let (mut asks, now) = asking();
        asks.drop_asker(PLAY);
        assert_eq!(
            asks.launcher_came("home", Some(&5), &[], None, now, plays),
            None
        );
    }

    #[test]
    fn the_launcher_does_not_come_forward_when_the_person_works_on() {
        let (mut asks, now) = asking();
        asks.person_moved_on(Some(&5));
        let came = asks.launcher_came("home", Some(&5), &[], None, now, plays);
        assert_eq!(came, Some((1, Comes::Marked)));
    }

    /// How a launcher with a window comes, when the person goes on to `to` before its answer and
    /// has `front` in front then.
    fn after_going_on(to: Option<Option<u32>>, front: u32) -> Comes {
        let mut asks = asks();
        let request = request(asks.press(&1, one, even));
        asks.pressed_under(request, Vec::new(), Some(1));
        if let Some(to) = to {
            asks.person_moved_on(to.as_ref());
        }
        asks.at_press(request).comes(Some(&front), &[], None)
    }

    #[test]
    fn a_late_answer_does_not_take_the_keyboard_from_where_the_person_went() {
        assert_eq!(after_going_on(None, 1), Comes::InFront);
        assert_eq!(after_going_on(Some(Some(5)), 5), Comes::Marked);
        assert_eq!(after_going_on(None, 5), Comes::Marked);
        assert_eq!(after_going_on(Some(None), 1), Comes::Marked);
    }

    #[test]
    fn the_launcher_comes_forward_over_the_game_the_person_stays_in() {
        assert_eq!(after_going_on(Some(Some(1)), 1), Comes::InFront);
    }

    #[test]
    fn the_launcher_does_not_come_forward_over_another_window_than_before() {
        for front in [Some(6), None] {
            let (mut asks, now) = asking();
            let came = asks.launcher_came("home", front.as_ref(), &[], None, now, plays);
            assert_eq!(came, Some((1, Comes::Marked)));
        }
    }

    /// Close was pressed in the menu, which stays open or not; the launcher's window opens then.
    fn after_a_close_in_the_menu(holders: &[char], field: Option<char>) -> Comes {
        let (mut asks, now) = (asks(), Instant::now());
        let request = request(asks.press(&1, one, even));
        asks.pressed_under(request, vec!['m'], Some(5));
        let at_press = asks.at_press(request);
        assert_eq!(asks.answer(PLAY, request), Some(1));
        asks.expect_launcher(PLAY, "home".into(), 1, at_press, now);
        let came = asks.launcher_came("home", Some(&5), holders, field.as_ref(), now, plays);
        came.expect("it is awaited").1
    }

    #[test]
    fn the_menu_that_close_was_pressed_in_keeps_the_keyboard() {
        assert_eq!(after_a_close_in_the_menu(&['m'], None), Comes::Behind);
        assert_eq!(after_a_close_in_the_menu(&['m'], Some('m')), Comes::Behind);
        assert_eq!(after_a_close_in_the_menu(&[], None), Comes::InFront);
    }

    #[test]
    fn a_panel_that_is_typed_in_since_is_not_disturbed() {
        assert_eq!(after_a_close_in_the_menu(&[], Some('f')), Comes::Marked);
        assert_eq!(after_a_close_in_the_menu(&['m'], Some('f')), Comes::Marked);
    }

    /// The person was in its field before, and left it to press Close.
    #[test]
    fn a_panel_that_was_typed_in_before_gives_way() {
        assert_eq!(after_a_close_in_the_menu(&[], Some('m')), Comes::InFront);
    }

    #[test]
    fn a_prompt_that_opened_since_is_not_disturbed() {
        assert_eq!(after_a_close_in_the_menu(&['p'], None), Comes::Marked);
        assert_eq!(after_a_close_in_the_menu(&['m', 'p'], None), Comes::Marked);
    }

    #[test]
    fn a_press_beside_the_game_while_its_question_slides_in_keeps_the_person_there() {
        let (mut asks, now) = asking();
        let earlier = now - Duration::from_secs(1);
        assert!(!asks.stays_in(&5, now), "no question slid in");
        asks.slid = Some((now, 1));
        assert!(asks.stays_in(&5, now));
        assert!(
            !asks.stays_in(&1, now),
            "a double click on the game's Close"
        );
        assert!(!asks.stays_in(&5, earlier), "the person's own slide");
        asks.retain(|window| *window != 1);
        assert!(!asks.stays_in(&5, now), "the game is gone");
    }

    #[test]
    fn a_new_press_on_close_awaits_the_launcher_anew() {
        let (mut asks, now) = asking();
        asks.person_moved_on(None);
        asks.expect_launcher(PLAY, "home".into(), 1, over(6), now);
        let came = asks.launcher_came("home", Some(&6), &[], None, now, plays);
        assert_eq!(came, Some((1, Comes::InFront)));
        assert_eq!(
            asks.launcher_came("home", Some(&6), &[], None, now, plays),
            None
        );
    }
}
