// Native `inc.kora.GameMode` D-Bus interface for cosmic-comp.
//
// An app-centric gaming-control interface. Because cosmic-comp is a Wayland
// compositor that already tracks apps by app_id, the interface is compact: no
// X11 window enumeration, no XWayland topology, no per-window atom plumbing. It
// exposes the controls a game-mode client (the session/launcher manager) needs
// to drive game mode, with typed state instead of magic u32s + atoms.
//
// Architecture:
//   * A shared snapshot (`GameModeShared`) holds the readable state; the
//     interface getters serve straight from it.
//   * Control calls become `GameModeCommand`s pushed into the calloop event
//     loop, applied by `State::handle_game_mode_command`.
//   * The compositor pushes state changes + signals back out through
//     `GameModeBridge`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use calloop::{LoopHandle, channel::Sender};
use futures_executor::ThreadPool;
use smithay::backend::drm::VrrSupport;
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::space::SpaceElement as _;
use smithay::desktop::utils::surface_primary_scanout_output;
use smithay::output::Output;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{IsAlive, Logical, Point, Rectangle, Size};
use smithay::wayland::alpha_modifier::AlphaModifierSurfaceCachedState;
use smithay::wayland::compositor::{
    SurfaceAttributes, TraversalAction, with_states, with_surface_tree_downward,
};
use smithay::wayland::seat::WaylandFocus;
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;
use smithay::xwayland::X11Surface;
use tracing::{debug, info, trace, warn};
use zbus::{interface, object_server::SignalEmitter};

use crate::logger::GAMING_TARGET;
use crate::shell::focus::FocusTarget;
use crate::shell::focus::target::KeyboardFocusTarget;
use crate::shell::{AwaitedGame, CosmicSurface, GameMode, SeatExt, Shell, WorkspaceDelta};
use crate::state::State;
use crate::utils::prelude::{Local, OutputExt};
use crate::wayland::protocols::{
    toplevel_management::ToplevelManagementHandler, workspace::WorkspaceHandle,
};

// The contract's names, shared with its readers in `game-mode-client`.
pub use kora_game_mode_client::{BUS_NAME, LAUNCHER_APP_ID, OBJECT_PATH};

#[derive(Debug)]
pub struct RegisteredGameProcess {
    pub app_id: u32,
    pub pid: u32,
    pidfd: Arc<std::os::fd::OwnedFd>,
    /// The Kora workspace the game runs in, read from its cgroup at registration.
    pub workspace: Option<String>,
    /// Game mode has shown it.
    shown: AtomicBool,
    /// The person or its launcher made it an ordinary window after that.
    windowed: AtomicBool,
}

struct RegisteredGameTag(Mutex<std::sync::Weak<RegisteredGameProcess>>);

impl RegisteredGameProcess {
    pub fn alive(&self) -> bool {
        pid_of_pidfd(&self.pidfd) == Some(self.pid)
    }

    pub fn tag(self: &Arc<Self>, surface: &CosmicSurface) {
        let tag = surface
            .user_data()
            .get_or_insert(|| RegisteredGameTag(Mutex::default()));
        *tag.0.lock().unwrap() = Arc::downgrade(self);
        // A game on the session's X server belongs to the workspace it runs in, not to
        // the server's client, which serves every workspace.
        if let (Some(x11), Some(workspace)) = (surface.x11_surface(), &self.workspace) {
            x11.user_data()
                .insert_if_missing_threadsafe(|| crate::xwayland::XwaylandRealm(workspace.clone()));
        }
    }
}

fn registered_game(surface: &CosmicSurface) -> Option<Arc<RegisteredGameProcess>> {
    let tag = surface.user_data().get::<RegisteredGameTag>()?;
    tag.0.lock().unwrap().upgrade()
}

/// Notes that game mode shows the game of `surface`.
fn note_shown(surface: &CosmicSurface) {
    if let Some(process) = registered_game(surface) {
        process.shown.store(true, Ordering::Relaxed);
        process.windowed.store(false, Ordering::Relaxed);
    }
}

/// Notes that the game of `surface` is to be an ordinary window. One that left full screen by
/// itself, as some do without the keyboard, is not: it fills the screen again with game mode.
pub fn note_windowed(surface: &CosmicSurface) {
    if let Some(process) = registered_game(surface) {
        process.windowed.store(true, Ordering::Relaxed);
    }
}

/// Notes that `surface` fills the screen. If its game was an ordinary window until now, game mode
/// comes back with it.
pub fn note_filled(surface: &CosmicSurface, loop_handle: &LoopHandle<'static, State>) {
    let was_windowed = registered_game(surface)
        .is_some_and(|process| process.windowed.swap(false, Ordering::Relaxed));
    if was_windowed {
        let game = surface.clone();
        loop_handle.insert_idle(move |state| state.game_fills_again(&game));
    }
}

/// Whether the game of `surface` was made an ordinary window since game mode last showed it.
fn is_windowed(surface: &CosmicSurface) -> bool {
    registered_game(surface).is_some_and(|process| process.windowed.load(Ordering::Relaxed))
}

/// The process id of the registered game `surface` belongs to, while it runs.
pub fn registered_game_pid(surface: &CosmicSurface) -> Option<u32> {
    let process = registered_game(surface)?;
    process.alive().then_some(process.pid)
}

/// Whether the windows are two registered games'. Every game from outside Steam has the same id.
pub fn are_two_games(a: &CosmicSurface, b: &CosmicSurface) -> bool {
    matches!(
        (registered_game_pid(a), registered_game_pid(b)),
        (Some(a), Some(b)) if a != b
    )
}

/// The game that last had the keyboard: `focused` now, else the one `before` while it `runs`.
fn last_game(focused: Option<u32>, before: u32, runs: impl Fn(u32) -> bool) -> u32 {
    focused.unwrap_or(if runs(before) { before } else { 0 })
}

fn runs(processes: &[Arc<RegisteredGameProcess>], pid: u32) -> bool {
    processes.iter().any(|game| game.pid == pid && game.alive())
}

/// The registered process that is `pid` or its nearest ancestor and still runs.
pub fn nearest_registered(
    processes: &[Arc<RegisteredGameProcess>],
    pid: u32,
) -> Option<&Arc<RegisteredGameProcess>> {
    Shell::process_and_ancestors(pid)
        .find_map(|pid| processes.iter().find(|p| p.pid == pid && p.alive()))
}

/// Whether `surface` was adopted as a registered game's window.
pub fn is_registered_game(surface: &CosmicSurface) -> bool {
    surface.user_data().get::<RegisteredGameTag>().is_some()
}

/// Whether the process registered for `surface`'s game still runs; `None` when none was.
fn registered_game_running(surface: &CosmicSurface) -> Option<bool> {
    let tag = surface.user_data().get::<RegisteredGameTag>()?;
    Some(
        tag.0
            .lock()
            .unwrap()
            .upgrade()
            .is_some_and(|process| process.alive()),
    )
}

struct ClientFullscreen(AtomicBool);

pub fn note_client_fullscreen(window: &X11Surface, fullscreen: bool) {
    window
        .user_data()
        .get_or_insert(|| ClientFullscreen(AtomicBool::new(fullscreen)))
        .0
        .store(fullscreen, Ordering::Relaxed);
}

fn client_fullscreen(window: &X11Surface) -> bool {
    window
        .user_data()
        .get_or_insert(|| ClientFullscreen(AtomicBool::new(window.is_fullscreen())))
        .0
        .load(Ordering::Relaxed)
}

#[derive(Debug)]
pub struct RenderSizeRequest {
    pub surface: CosmicSurface,
    pub size: (i32, i32),
    pub sent_at: Instant,
    pub reconciled: bool,
}

/// Wayland `app_id`s recognized as the launcher shell, matched
/// case-insensitively as a fallback when a focused window has no `STEAM_GAME`
/// atom. This keeps `FocusedAppId == LAUNCHER_APP_ID`
/// working for a native-Wayland launcher (which can't carry `STEAM_GAME`).
/// Add the launcher's `app_id` here if it ships under a different one.
/// The `one.playtron.*` ids stay until every image ships the grid with its new id.
const LAUNCHER_APP_IDS: &[&str] = &["inc.kora.grid", "one.playtron.grid", "grid"];

/// The launcher's quick-access menu in a window of its own: shown over the
/// game at the output's right edge, rather than the launcher's whole window
/// blended over it.
const QUICK_ACCESS_APP_IDS: &[&str] = &["inc.kora.grid.qam", "one.playtron.grid.qam"];
/// How long game mode waits for a replacement once the game's window is gone,
/// before giving the screen back to the launcher or the desktop.
const REPLACEMENT_WAIT: Duration = Duration::from_secs(8);
/// How long a session waits for the first window of a game that is not running, as for a
/// request sent just as its game quit, or one from a client that registers no process.
const FIRST_WINDOW_WAIT: Duration = Duration::from_secs(30);

/// Whether `window` is the launcher's own.
pub fn is_launcher_window(window: &CosmicSurface) -> bool {
    names_launcher(window.x11_surface().is_some(), &window.app_id())
}

/// Whether a window named `app_id` is the launcher by that name. The launcher is a Wayland
/// app, so an X11 window's class never names it.
fn names_launcher(x11: bool, app_id: &str) -> bool {
    !x11 && LAUNCHER_APP_IDS.contains(&app_id.to_lowercase().as_str())
}

/// Whether `window` is the launcher's quick-access menu.
pub fn is_quick_access_window(window: &CosmicSurface) -> bool {
    QUICK_ACCESS_APP_IDS.contains(&window.app_id().to_lowercase().as_str())
}

/// Whether `window` may be drawn over the game as the session's quick access: only the
/// launcher's own client may, from the session's workspace. Anyone else's window by that
/// name stays an ordinary window.
pub fn is_session_quick_access(shell: &Shell, window: &CosmicSurface) -> bool {
    is_quick_access_window(window)
        && quick_access_from_launcher(
            window
                .wl_surface()
                .and_then(|surface| surface.client())
                .as_ref(),
            launcher_client(shell).as_ref(),
            shell.in_game_mode_workspace(window),
        )
}

/// The session's quick-access windows that are open.
fn session_quick_access(shell: &Shell) -> Vec<CosmicSurface> {
    shell
        .workspaces()
        .spaces()
        .flat_map(|ws| ws.mapped())
        .flat_map(|m| m.windows().map(|(s, _)| s))
        .filter(|w| is_session_quick_access(shell, w))
        .collect()
}

/// The output a game is adopted on. A first game goes to the output its session was
/// started for, the launcher's, even when it mapped under the pointer on another one; the
/// launcher itself stays where its window is.
fn adoption_output<O>(
    active: bool,
    launcher: bool,
    game_mode_output: Option<O>,
    session_output: Option<O>,
) -> Option<O> {
    match (active, launcher) {
        (true, _) => game_mode_output,
        (false, true) => None,
        (false, false) => session_output,
    }
}

/// Whether a session showing `shown` that now shows `next` has lost its game: quick
/// access over the game has nothing to stand over once the launcher is back.
fn game_left_session(active: bool, shown: Option<u32>, next: u32) -> bool {
    active && next == LAUNCHER_APP_ID && shown.is_some_and(|shown| shown != LAUNCHER_APP_ID)
}

/// Where Play comes forward when asked for during a game on `game_output`: on the screen it
/// is on, given as that screen and Play's desktop. Taking the game's screen when Play was on
/// another left focus on an empty desktop there, so the next Super opened the desktop launcher.
/// With no Play window, the game's screen goes to a desktop without a game.
pub(crate) fn launcher_destination<W>(
    game_output: &Output,
    launcher: Option<(&Output, W)>,
) -> (Output, Option<W>) {
    match launcher {
        Some((on, desktop)) => (on.clone(), Some(desktop)),
        None => (game_output.clone(), None),
    }
}

/// Whether a layer armed to go on a click elsewhere goes as the game comes back on its
/// screen: the desktop launcher held the keyboard and stayed drawn over the game.
pub(crate) fn dismissed_when_game_returns(
    armed: bool,
    on_output: bool,
    from_launcher: bool,
) -> bool {
    armed && on_output && !from_launcher
}

/// The rule behind [`is_session_quick_access`] for a window named as quick access.
fn quick_access_from_launcher<C: PartialEq>(
    window_client: Option<&C>,
    launcher_client: Option<&C>,
    in_session_workspace: bool,
) -> bool {
    in_session_workspace && window_client.is_some() && window_client == launcher_client
}

/// Whether `window` is the launcher's own, from a client that may be the launcher in the
/// session's workspace.
pub fn is_session_launcher_window(shell: &Shell, window: &CosmicSurface) -> bool {
    is_launcher_window(window)
        && shell.in_game_mode_workspace(window)
        && launcher_client_of(window).is_some()
}

/// The client of `window`, if it may draw the launcher.
pub fn launcher_client_of(
    window: &CosmicSurface,
) -> Option<smithay::reexports::wayland_server::Client> {
    (window.wl_surface()?.client()).filter(client_may_be_launcher)
}

/// Whether `client` is the launcher itself: boxed by the registry as the launcher app, or outside
/// a box the process `asker` or one started as that app.
pub fn is_launchers_own(client: &smithay::reexports::wayland_server::Client, asker: u32) -> bool {
    client_may_be_launcher(client)
        && (client.get_data::<crate::state::ClientState>()).is_some_and(|state| {
            state.security_context.is_some()
                || state.pid == Some(asker)
                || (state.launched_app.as_deref()).is_some_and(|app| names_launcher(false, app))
        })
}

/// Whether `client` may draw the launcher: unboxed, or boxed by the workspace registry as
/// the launcher app.
fn client_may_be_launcher(client: &smithay::reexports::wayland_server::Client) -> bool {
    let Some(state) = client.get_data::<crate::state::ClientState>() else {
        return false;
    };
    (state.security_context.as_ref()).is_none_or(|context| {
        launcher_sandbox_allowed(Some((
            context.sandbox_engine.as_deref(),
            context.app_id.as_deref(),
        ))) && started_as_itself(context.app_id.as_deref(), context.instance_id.as_deref())
    })
}

/// Whether `instance`, the unit a boxed client was started in, is the scope of app `tag`'s own
/// start.
fn started_as_itself(tag: Option<&str>, instance: Option<&str>) -> bool {
    tag.is_some()
        && instance
            .and_then(crate::launch_scope::of_app_scope)
            .as_deref()
            == tag
}

/// The rule behind [`client_may_be_launcher`]. The registry sets the tag, so an app cannot
/// claim to be the launcher by naming its windows.
fn launcher_sandbox_allowed(sandbox: Option<(Option<&str>, Option<&str>)>) -> bool {
    sandbox.is_none_or(|(engine, tag)| {
        engine == Some(crate::display_grants::APP_ENGINE)
            && tag.is_some_and(|tag| {
                let tag = tag.strip_suffix(".desktop").unwrap_or(tag).to_lowercase();
                LAUNCHER_APP_IDS.contains(&tag.as_str())
            })
    })
}

/// What a session's overlay refresh publishes as `OverlayVisible`, a property of the
/// focused session only: nothing while another session is kept up on the refresh tick
/// (`parked_tick`) or swapped in for a request (`busy`).
fn published_overlay(overlay_active: bool, parked_tick: bool, busy: bool) -> Option<bool> {
    (!parked_tick && !busy).then_some(overlay_active)
}

/// The size quick access is given over a game on `output`: its own width, the output's
/// whole logical height, as a side panel down the right edge.
pub fn quick_access_size(width: i32, output: &Output) -> Size<i32, Logical> {
    Size::from((width, output.geometry().size.h))
}

/// Where quick access maps on `output` as a window, at the right edge, as game mode
/// draws it: over Play with its game off screen it stays an ordinary window there.
pub fn quick_access_position(width: i32, output: &Output) -> Point<i32, Local> {
    Point::from(((output.geometry().size.w - width).max(0), 0))
}

/// Where the game-mode overlay sits on its output: the launcher covers it
/// from the origin, the quick-access menu is anchored to the right edge.
pub fn overlay_offset(surface: &CosmicSurface, output: &Output) -> Point<i32, Logical> {
    if !is_quick_access_window(surface) {
        return Point::default();
    }
    let width = output.geometry().size.w;
    Point::from(((width - surface.geometry().size.w).max(0), 0))
}

/// Super in game mode. The launcher acts on release, so a tap is forwarded only once
/// Super comes back up without having started a chord.
#[derive(Debug, Default)]
pub struct LauncherKey {
    held: bool,
    chorded: bool,
    /// When a tap was forwarded that nobody has said they did not hear.
    tapped: Option<Instant>,
}

/// How long after a tap somebody may still say that no launcher heard it.
const UNHEARD: Duration = Duration::from_secs(3);

impl LauncherKey {
    /// Super went down or up. True when the release completes a tap.
    pub fn update(&mut self, pressed: bool) -> bool {
        let tap = !pressed && self.held && !self.chorded;
        *self = Self {
            held: pressed,
            chorded: false,
            tapped: tap.then(Instant::now),
        };
        tap
    }

    /// No launcher heard the last tap. True once for each, and soon after it.
    pub fn unheard(&mut self) -> bool {
        self.tapped.take().is_some_and(|at| at.elapsed() < UNHEARD)
    }

    /// Another key went down while Super was held.
    pub fn chord(&mut self) {
        self.chorded = true;
    }

    pub fn is_held(&self) -> bool {
        self.held
    }
}

/// Variable-refresh-rate policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VrrMode {
    /// Enable VRR automatically for a fullscreen game (the default).
    #[default]
    Auto,
    /// Always on.
    On,
    /// Always off.
    Off,
}

impl VrrMode {
    pub fn as_str(self) -> &'static str {
        match self {
            VrrMode::Auto => "auto",
            VrrMode::On => "on",
            VrrMode::Off => "off",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(VrrMode::Auto),
            "on" => Some(VrrMode::On),
            "off" => Some(VrrMode::Off),
            _ => None,
        }
    }
}

/// How the game's render resolution is scaled to the physical output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScalingMode {
    /// Present at native resolution, no scaling.
    Native,
    /// Integer (pixel-perfect) scaling.
    Integer,
    /// FSR spatial upscaling.
    Fsr,
    /// NVIDIA Image Scaling: edge-directed upscaling with adaptive sharpening,
    /// as a compute pass. Letterboxes like [`ScalingMode::Fit`] and falls back
    /// to it on a pre-GLES-3.1 context or a ratio beyond 1x..2x.
    Nis,
    /// Aspect-preserving fit (letterbox).
    #[default]
    Fit,
    /// Aspect-preserving fill (pillarbox / crop).
    Fill,
    /// Non-uniform stretch to fill.
    Stretch,
}

impl ScalingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ScalingMode::Native => "native",
            ScalingMode::Integer => "integer",
            ScalingMode::Fsr => "fsr",
            ScalingMode::Nis => "nis",
            ScalingMode::Fit => "fit",
            ScalingMode::Fill => "fill",
            ScalingMode::Stretch => "stretch",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "native" => Some(ScalingMode::Native),
            "integer" => Some(ScalingMode::Integer),
            "fsr" => Some(ScalingMode::Fsr),
            "nis" => Some(ScalingMode::Nis),
            "fit" => Some(ScalingMode::Fit),
            "fill" => Some(ScalingMode::Fill),
            "stretch" => Some(ScalingMode::Stretch),
            _ => None,
        }
    }

    /// Whether this mode runs a shader upscale. Such a frame must be
    /// composited, so it can never take direct scanout.
    pub fn is_filtered(self) -> bool {
        matches!(self, ScalingMode::Nis | ScalingMode::Fsr)
    }
}

/// Filtering is independent of destination sizing; Auto preserves the legacy modes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScalingFilter {
    #[default]
    Auto,
    Linear,
    Nearest,
    Fsr,
    Nis,
}

impl ScalingFilter {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Linear => "linear",
            Self::Nearest => "nearest",
            Self::Fsr => "fsr",
            Self::Nis => "nis",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "linear" => Some(Self::Linear),
            "nearest" => Some(Self::Nearest),
            "fsr" => Some(Self::Fsr),
            "nis" => Some(Self::Nis),
            _ => None,
        }
    }
    pub fn resolve(self, sizing: ScalingMode) -> ScalingMode {
        match self {
            Self::Auto => sizing,
            Self::Linear => ScalingMode::Fit,
            Self::Nearest => ScalingMode::Integer,
            Self::Fsr => ScalingMode::Fsr,
            Self::Nis => ScalingMode::Nis,
        }
    }
}

/// The readable snapshot of game-mode state, served to clients. Minimal — no
/// window registry, no atoms.
#[derive(Debug, Default)]
pub struct GameModeShared {
    // State
    pub active: bool,
    /// The app currently in exclusive game mode (0 if none).
    pub active_app_id: u32,
    /// The app currently focused (the game, the launcher shell, or 0).
    pub focused_app_id: u32,
    /// The registered process of the game whose window last had the keyboard, for `LastGameProcess`.
    pub last_game_process: u32,
    /// Whether game mode's desktop is the one its output shows.
    pub on_screen: bool,
    pub overlay_visible: bool,
    /// Unix seconds the engine started a recording; 0 for none.
    pub recording_since: u64,
    /// The engine's recordings, for [`GameModeCommand::StopRecording`].
    pub recording_ids: Vec<String>,

    // Tunables
    pub fps_limit: u32,
    pub tearing: bool,
    pub vrr_mode: VrrMode,
    pub hdr_enabled: bool,
    pub scale_width: u32,
    pub scale_height: u32,
    pub scale_mode: ScalingMode,
    pub scale_filter: ScalingFilter,
    pub applied_scaling: (String, String),
    /// Sharpening strength for the filtered scaling modes, 0.0..=1.0.
    pub sharpness: f32,

    // Capabilities / display
    pub vrr_supported: bool,
    pub hdr_supported: bool,
    pub tearing_supported: bool,
    pub refresh_rates: Vec<u32>,
    /// Current refresh rate of the game's output, in Hz.
    pub display_refresh_rate: u32,
    /// Whether the game's output is an external display (vs the internal panel).
    pub display_external: bool,

    /// Every game session, for `Games`.
    pub games: Vec<GameSessionRow>,
    /// Every launcher window that is not minimized, for `Launchers`.
    pub launchers: Vec<LauncherRow>,
    /// Every registered game with a window, for `RunningGames`.
    pub running_games: Vec<RunningGameRow>,
}

/// A `Games` entry: session id, workspace ("" for none), app id, output name, whether its
/// output shows it, and whether it is the focused one the other properties describe.
pub type GameSessionRow = (u32, String, u32, String, bool, bool);

/// A `Launchers` entry: workspace ("" for none), output name, and whether that output shows
/// the desktop the window is on.
pub type LauncherRow = (String, String, bool);

/// A `RunningGames` entry: registered process, app id, the id in `Games` of the session that is
/// on it (0 for none), workspace ("" for none), output name, and whether that shows a window of it.
pub type RunningGameRow = (u32, u32, u32, String, String, bool);

fn running_game_rows(shell: &Shell) -> Vec<RunningGameRow> {
    if shell.game_processes.is_empty() {
        return Vec::new();
    }
    let sessions: Vec<_> = std::iter::once(&shell.game_mode)
        .chain(shell.game_sessions.parked.iter().map(|parked| &parked.mode))
        .filter(|mode| mode.active)
        .collect();
    one_row_a_game(shell.every_window().filter_map(|(window, output)| {
        let process = registered_game_pid(&window)?;
        let game = (shell.game_processes.iter()).find(|game| game.pid == process)?;
        let session = (sessions.iter()).find(|mode| mode.game_surface.as_ref() == Some(&window));
        let seen = shell.toplevel_visibility(&window);
        Some((
            process,
            game.app_id,
            session.map_or(0, |mode| mode.session_id),
            (game.workspace.clone())
                .or_else(|| shell.client_workspace(&window))
                .unwrap_or_default(),
            output.name(),
            // Another game's window can be on a game's desktop, where nobody sees it.
            seen.active_workspace && !seen.minimized && shell.game_mode_covering(&window).is_none(),
        ))
    }))
}

/// Of a game's windows, the one game mode is on says where the game is, else one that shows.
fn one_row_a_game(windows: impl Iterator<Item = RunningGameRow>) -> Vec<RunningGameRow> {
    let mut games = std::collections::BTreeMap::<u32, RunningGameRow>::new();
    for window in windows {
        let game = games.entry(window.0).or_insert_with(|| window.clone());
        let shown = game.5 || window.5;
        if (window.2 != 0, window.5) > (game.2 != 0, game.5) {
            *game = window;
        }
        game.5 = shown;
    }
    games.into_values().collect()
}

fn launcher_rows(shell: &Shell) -> Vec<LauncherRow> {
    let mut rows = Vec::new();
    for space in shell.every_space() {
        let fullscreen = space.get_fullscreen_surfaces().map(|f| f.surface.clone());
        let windows =
            (space.mapped()).flat_map(|mapped| mapped.windows().map(|(window, _)| window));
        for window in fullscreen.chain(windows) {
            if is_launcher_window(&window) && launcher_client_of(&window).is_some() {
                let on = shell.active_space(space.output()).map(|ws| ws.handle);
                rows.push(launcher_row(
                    shell.client_workspace(&window),
                    space.output().name(),
                    space.handle,
                    on,
                ));
            }
        }
    }
    // A new stacking order alone is no change to announce.
    rows.sort();
    rows
}

fn launcher_row<H: PartialEq>(
    workspace: Option<String>,
    output: String,
    desktop: H,
    on_output: Option<H>,
) -> LauncherRow {
    (
        workspace.unwrap_or_default(),
        output,
        on_output == Some(desktop),
    )
}

fn game_session_rows(shell: &Shell) -> Vec<GameSessionRow> {
    let row = |mode: &GameMode, focused: bool| {
        let output = mode.output.as_ref();
        (
            mode.session_id,
            mode.controller_workspace.clone().unwrap_or_default(),
            mode.app_id.or(mode.pending_app_id).unwrap_or(0),
            output.map(|output| output.name()).unwrap_or_default(),
            output.is_some_and(|output| shell.game_session_shown(mode, output)),
            focused,
        )
    };
    std::iter::once(row(&shell.game_mode, true))
        .chain(
            shell
                .game_sessions
                .parked
                .iter()
                .map(|parked| row(&parked.mode, false)),
        )
        .filter(|(id, ..)| *id != 0)
        .filter(|(.., app_id, _, _, _)| *app_id != 0)
        .collect()
}

/// Shared I/O the interface uses: read state + send control commands.
#[derive(Debug)]
pub struct GameModeIo {
    pub shared: Mutex<GameModeShared>,
    cmd: Mutex<Sender<GameModeCommand>>,
    /// Runs the caller-authorization lookups off the interface's own task.
    executor: Option<ThreadPool>,
    /// Authorization verdict per unique bus name. dbus-daemon never reuses a
    /// unique name, so a verdict stays valid for the life of that connection.
    /// The pid and workspace of an authorized caller, read while it is surely alive.
    authorized: Mutex<std::collections::HashMap<String, Option<(u32, Option<String>)>>>,
    /// The process a Kora workspace's bus bridge vouched for, per unique bus
    /// name: from here every call on such a connection is the bridge's.
    attested: Mutex<std::collections::HashMap<String, Arc<std::os::fd::OwnedFd>>>,
    /// Live recent frame time (ns) of the output showing the game, written by the
    /// KMS surface thread (via [`Shell`]) and read by `AppFrametimeNs` for Auto-TDP.
    /// 0 when no game is fullscreen.
    frametime_ns: Arc<AtomicU64>,
}

/// The entry in `COSMIC_GAME_MODE_ALLOW` that drops the check entirely.
const ALLOW_ANY: &str = "*";

/// Binaries permitted to drive game mode. Anything else on the session bus is
/// refused, so a random app cannot fullscreen or minimize windows behind the
/// user's back.
///
/// `playserve` is located through `PATH` rather than assumed to be at
/// `/usr/bin/playserve`: the same compositor binary has to authorize it where
/// programs live in `/usr/bin` and where each package lives in its own prefix.
/// This does not loosen the check -- every hit still has to match the caller by
/// (device, inode) in [`client_binary_allowed`], so an unrelated file that
/// happens to share the name is not accepted.
///
/// `COSMIC_GAME_MODE_ALLOW` appends `:`-separated entries. A path is that file,
/// for development builds running outside the installed location. A program name,
/// or a `/nix/store/<package>/bin/<program>` path, is also the root-owned program
/// of that name on the running system (see [`crate::dbus::client_allow`]). The
/// list is read on every call, so an update of the package, which moves the
/// program to a new store path while the session stays up, does not lock it out.
/// Setting the variable requires control of the compositor's own environment,
/// which already implies control of the session.
fn allowed_client_binaries() -> Vec<std::path::PathBuf> {
    let mut allowed = crate::utils::process::which("playserve");
    if let Ok(extra) = std::env::var("COSMIC_GAME_MODE_ALLOW") {
        for entry in extra
            .split(':')
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != ALLOW_ANY)
        {
            allowed.extend(crate::dbus::client_allow::expand_system_entry(entry));
        }
    }
    allowed
}

/// Whether `value` opens the allowlist to every client.
///
/// Split out from the environment lookup so it can be tested without mutating
/// process-global state.
fn allowlist_is_open(value: &str) -> bool {
    value
        .split(':')
        .map(str::trim)
        .any(|entry| entry == ALLOW_ANY)
}

/// Whether `COSMIC_GAME_MODE_ALLOW` contains `*`, which accepts any client.
///
/// Development only: it removes the guard that stops an arbitrary session
/// client from fullscreening windows and taking over an output. Setting it
/// already requires control of the compositor's environment -- and so of the
/// session -- but it is worth a line in the log either way, because a stray one
/// left in a unit file is invisible otherwise.
fn allow_any_client() -> bool {
    static OPEN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OPEN.get_or_init(|| {
        let open =
            std::env::var("COSMIC_GAME_MODE_ALLOW").is_ok_and(|value| allowlist_is_open(&value));
        if open {
            warn!(
                target: GAMING_TARGET,
                "COSMIC_GAME_MODE_ALLOW=* -- game-mode authorization is DISABLED and any \
                 session client can drive it. Development only."
            );
        }
        open
    })
}

/// Whether `pid`'s executable is one of the allowed binaries.
///
/// Compares the (device, inode) of `/proc/<pid>/exe` rather than its path: a
/// path string can be pointed at an impostor via a symlink or a bind-mount in a
/// private mount namespace, whereas the identity of the file cannot be forged
/// without write access to the real binary.
pub(crate) fn client_binary_allowed(pid: u32) -> bool {
    if allow_any_client() {
        return true;
    }

    let Ok(caller) = std::fs::metadata(format!("/proc/{pid}/exe")) else {
        return false;
    };
    crate::dbus::client_allow::same_file_as_any(&caller, &allowed_client_binaries())
}

/// The pid a pidfd names, or `None` once that process has exited.
fn pid_of_pidfd(pidfd: &std::os::fd::OwnedFd) -> Option<u32> {
    use std::os::fd::AsRawFd;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", pidfd.as_raw_fd())).ok()?;
    pid_in_fdinfo(&info)
}

/// A pidfd's fdinfo names its process, or `-1` once it has exited.
pub(crate) fn pid_in_fdinfo(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|line| line.strip_prefix("Pid:"))
        .and_then(|pid| pid.trim().parse().ok())
}

fn uid_of(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// The unit a cgroup file's process runs in: its innermost path segment.
fn unit_of_cgroup(cgroup: &str) -> Option<&str> {
    cgroup.lines().next()?.rsplit('/').next()
}

/// Whether `pid` is a Kora workspace's bus bridge, and if so which workspace's.
///
/// Inside a workspace every call reaches the session bus from the bridge, so
/// only the bridge can say which app it relays. It is matched as the binary is
/// in [`client_binary_allowed`], and must run as its workspace's bridge unit.
fn workspace_of_bridge(pid: u32) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    let is_bridge = crate::utils::process::which("kora-ws-bridge")
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok())
        .any(|bridge| bridge.dev() == exe.dev() && bridge.ino() == exe.ino());
    if !is_bridge {
        return None;
    }
    let cgroup = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let workspace = crate::workspace_tag::of_cgroup(&cgroup)?;
    (unit_of_cgroup(&cgroup)? == format!("kora-ws-{workspace}-bridge.service")).then_some(workspace)
}

/// Check that the process behind `pidfd` may be vouched for by `bridge`: alive,
/// in the bridge's workspace and owned by the same user. Its pid, if so.
fn attested_pid(bridge: u32, pidfd: &std::os::fd::OwnedFd) -> Result<u32, &'static str> {
    let workspace =
        workspace_of_bridge(bridge).ok_or("the sender is not a workspace's bus bridge")?;
    let pid = pid_of_pidfd(pidfd).ok_or("not a pidfd of a live process")?;
    if crate::workspace_tag::of_pid(pid).as_deref() != Some(workspace.as_str()) {
        return Err("the caller is not in the bridge's workspace");
    }
    if uid_of(pid).is_none() || uid_of(pid) != uid_of(bridge) {
        return Err("the caller belongs to another user");
    }
    // Everything above was read through the pid; the pidfd says whether it
    // still names the process it was handed over for.
    if pid_of_pidfd(pidfd) != Some(pid) {
        return Err("the caller exited");
    }
    Ok(pid)
}

impl GameModeIo {
    /// Record the process a workspace's bus bridge vouches for on `sender`'s
    /// connection, so its calls are judged by that process instead.
    async fn attest(
        self: &Arc<Self>,
        sender: String,
        pidfd: std::os::fd::OwnedFd,
    ) -> Result<(), &'static str> {
        let executor = self.executor.clone().ok_or("no executor")?;
        let (done, verdict) = futures_channel::oneshot::channel();
        let io = self.clone();
        // Off this task, on a connection of its own: see `send_from`.
        executor.spawn_ok(async move {
            let bridge = async {
                let conn = zbus::Connection::session().await.ok()?;
                let proxy = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
                let name = zbus::names::BusName::try_from(sender.clone()).ok()?;
                proxy.get_connection_unix_process_id(name).await.ok()
            }
            .await;
            let result = bridge
                .ok_or("the sender has no process")
                .and_then(|bridge| attested_pid(bridge, &pidfd));
            match result {
                Ok(pid) => {
                    info!(target: GAMING_TARGET, %sender, pid, "game-mode caller attested");
                    io.authorized.lock().unwrap().remove(&sender);
                    io.attested.lock().unwrap().insert(sender, Arc::new(pidfd));
                }
                Err(why) => warn!(target: GAMING_TARGET, %sender, why, "refused an attestation"),
            }
            let _ = done.send(result.map(|_| ()));
        });
        verdict.await.unwrap_or(Err("the attestation was dropped"))
    }

    /// Forward a control request, but only from an authorized client.
    ///
    /// The caller is identified by the pid the BUS reports for its connection, so
    /// it cannot present itself as another process. The verdict is resolved off
    /// this task (asking the bus from inside a method handler deadlocks the
    /// interface) and cached per unique bus name; the request is applied once the
    /// answer arrives, or dropped if it is refused.
    ///
    /// The reply waits for the verdict: a client that exits on the reply, as `busctl`
    /// does, would otherwise be gone before its process could be looked up.
    fn send_from(
        self: &Arc<Self>,
        cmd: GameModeCommand,
        sender: Option<String>,
    ) -> impl std::future::Future<Output = ()> + use<> {
        let (done, verdict) = futures_channel::oneshot::channel::<()>();
        self.forward_from(cmd, sender, done);
        async move {
            let _ = verdict.await;
        }
    }

    fn forward_from(
        self: &Arc<Self>,
        cmd: GameModeCommand,
        sender: Option<String>,
        done: futures_channel::oneshot::Sender<()>,
    ) {
        let Some(sender) = sender else {
            warn!(target: GAMING_TARGET, "refusing a game-mode request with no sender");
            return;
        };
        if let Some(verdict) = self.authorized.lock().unwrap().get(&sender).cloned() {
            if let Some((pid, workspace)) = verdict {
                self.send(GameModeCommand::Caller {
                    pid,
                    workspace,
                    first: false,
                    cmd: Box::new(cmd),
                });
            }
            return;
        }
        let Some(executor) = self.executor.clone() else {
            return;
        };
        let io = self.clone();
        let attested = self.attested.lock().unwrap().get(&sender).cloned();
        executor.spawn_ok(async move {
            let _done = done;
            let pid = match attested {
                Some(pidfd) => pid_of_pidfd(&pidfd),
                None => async {
                    let conn = zbus::Connection::session().await.ok()?;
                    let proxy = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
                    let name = zbus::names::BusName::try_from(sender.clone()).ok()?;
                    proxy.get_connection_unix_process_id(name).await.ok()
                }
                .await,
            };
            let authorized = pid
                .filter(|pid| client_binary_allowed(*pid))
                .map(|pid| (pid, crate::workspace_tag::of_pid(pid)));
            io.authorized
                .lock()
                .unwrap()
                .insert(sender.clone(), authorized.clone());
            let Some((pid, workspace)) = authorized else {
                warn!(target: GAMING_TARGET, %sender, ?pid, "refused a game-mode request from an unauthorized client");
                return;
            };
            io.send(GameModeCommand::Caller {
                pid,
                workspace,
                first: true,
                cmd: Box::new(cmd),
            });
        });
    }

    /// Forward a recording request only from the launcher's own process: the
    /// one drawing its window, not any client the allow-list above admits.
    fn send_from_launcher(self: &Arc<Self>, cmd: GameModeCommand, sender: Option<String>) {
        let Some(sender) = sender else {
            warn!(target: GAMING_TARGET, "refusing a recording request with no sender");
            return;
        };
        let Some(executor) = self.executor.clone() else {
            return;
        };
        let io = self.clone();
        let attested = self.attested.lock().unwrap().get(&sender).cloned();
        executor.spawn_ok(async move {
            let pid = match attested {
                Some(pidfd) => pid_of_pidfd(&pidfd),
                None => async {
                    let conn = zbus::Connection::session().await.ok()?;
                    let proxy = zbus::fdo::DBusProxy::new(&conn).await.ok()?;
                    let name = zbus::names::BusName::try_from(sender.clone()).ok()?;
                    proxy.get_connection_unix_process_id(name).await.ok()
                }
                .await,
            };
            match pid {
                Some(pid) => io.send(GameModeCommand::Launcher {
                    pid,
                    cmd: Box::new(cmd),
                }),
                None => warn!(target: GAMING_TARGET, %sender, "refused a recording request from an unknown process"),
            }
        });
    }

    fn send(&self, cmd: GameModeCommand) {
        if let Ok(tx) = self.cmd.lock()
            && let Err(err) = tx.send(cmd)
        {
            warn!(?err, "Failed to forward game-mode command into event loop");
        }
    }

    fn with_shared<R>(&self, f: impl FnOnce(&GameModeShared) -> R) -> R {
        f(&self.shared.lock().unwrap())
    }
}

/// Control requests, applied on the compositor event loop.
#[derive(Debug, Clone)]
pub enum GameModeCommand {
    Enter {
        app_id: u32,
    },
    /// A request from an authorized client, by its bus-reported pid; `first` on the
    /// first request of its connection.
    Caller {
        pid: u32,
        workspace: Option<String>,
        first: bool,
        cmd: Box<GameModeCommand>,
    },
    /// Leave game mode in one session (`ExitGameSession`).
    ExitSession(u32),
    RegisterGameProcess {
        app_id: u32,
        pidfd: Arc<std::os::fd::OwnedFd>,
    },
    Exit,
    SetFpsLimit(u32),
    SetScaling {
        width: u32,
        height: u32,
        mode: ScalingMode,
    },
    SetSharpness(f32),
    SetScalingFilter(ScalingFilter),
    SetTearing(bool),
    SetVrr(VrrMode),
    SetHdr(bool),
    SetOverlay {
        visible: bool,
        blocking: bool,
    },
    /// The overlay up is an on-screen keyboard typing into the game.
    SetOverlayKeyboard(bool),
    /// Write the window game mode shows into the client's file as a PNG.
    Screenshot(ScreenshotRequest),
    /// A request only the launcher's own process may make.
    Launcher {
        pid: u32,
        cmd: Box<GameModeCommand>,
    },
    /// Record the game on screen.
    StartRecording(RecordingReply),
    /// Finish every recording running.
    StopRecording(RecordingReply),
    /// Ask this connection before a game's window closes, or no longer; its `pid` and `workspace`
    /// are the authorized caller's.
    SetCloseAsker {
        name: String,
        pid: u32,
        workspace: Option<String>,
        on: bool,
    },
    AnswerAppClose {
        name: String,
        request: u32,
        taken: bool,
    },
    /// The connection asked before a close left the bus.
    CloseAskerGone(String),
    /// Bring the game of this registered process to the front.
    ShowGame {
        process: u32,
        reply: Reply<bool>,
    },
    /// No launcher runs that hears the launcher key.
    LauncherKeyUnheard,
}

/// Where a request is answered.
#[derive(Debug, Clone)]
pub struct Reply<T>(Arc<std::sync::Mutex<Option<futures_channel::oneshot::Sender<T>>>>);

/// `Err` carries a failure code.
pub type RecordingReply = Reply<Result<(), String>>;

impl<T> Reply<T> {
    fn new() -> (Self, futures_channel::oneshot::Receiver<T>) {
        let (tx, rx) = futures_channel::oneshot::channel();
        (Self(Arc::new(std::sync::Mutex::new(Some(tx)))), rx)
    }

    fn send(&self, answer: T) {
        if let Some(reply) = self.0.lock().unwrap().take() {
            let _ = reply.send(answer);
        }
    }
}

async fn recording_answer(
    rx: futures_channel::oneshot::Receiver<Result<(), String>>,
) -> zbus::fdo::Result<()> {
    match rx.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(code)) if code == "no-permission" => Err(zbus::fdo::Error::AccessDenied(code)),
        Ok(Err(code)) => Err(zbus::fdo::Error::Failed(code)),
        Err(_) => Err(zbus::fdo::Error::AccessDenied(
            "the recording was refused".into(),
        )),
    }
}

/// The file a screenshot goes into and where its outcome is answered. Shared
/// so the command stays `Clone`: one handler takes it, and a request refused
/// unhandled drops it, which the caller hears as a refusal.
#[derive(Debug, Clone)]
pub struct ScreenshotRequest(Arc<std::sync::Mutex<Option<ScreenshotParts>>>);

type ScreenshotParts = (
    std::fs::File,
    futures_channel::oneshot::Sender<Result<(), String>>,
);

impl ScreenshotRequest {
    fn take(&self) -> Option<ScreenshotParts> {
        self.0.lock().unwrap().take()
    }
}

/// Compositor-side handle: mutate the snapshot and emit signals. Stored on
/// [`Common`](crate::state::Common); the connection is wired in asynchronously
/// once `serve` connects.
#[derive(Clone)]
pub struct GameModeBridge {
    io: Arc<GameModeIo>,
    conn: Arc<OnceLock<zbus::Connection>>,
    executor: ThreadPool,
}

impl std::fmt::Debug for GameModeBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameModeBridge")
            .field("connected", &self.conn.get().is_some())
            .finish()
    }
}

impl GameModeBridge {
    pub fn shared(&self) -> &Mutex<GameModeShared> {
        &self.io.shared
    }

    /// Shared handle the KMS surface thread writes the game's live frame time into
    /// (ns). Wired into [`Shell`] at startup so `AppFrametimeNs` reads live values.
    pub fn frametime_handle(&self) -> Arc<AtomicU64> {
        self.io.frametime_ns.clone()
    }

    fn spawn(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        self.executor.spawn_ok(fut);
    }

    fn with<R>(&self, f: impl FnOnce(&GameModeShared) -> R) -> R {
        f(&self.io.shared.lock().unwrap())
    }

    /// `StateChanged` + the Active/ActiveAppId property changes.
    pub fn notify_state_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        let (active, app_id) = self.with(|s| (s.active, s.active_app_id));
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = GameModeInterface::state_changed(&emitter, active, app_id).await;
            }
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let iface = iref.get().await;
                let _ = iface.active_changed(&e).await;
                let _ = iface.active_app_id_changed(&e).await;
            }
        });
    }

    /// The engine's recordings, as it lists them.
    pub fn set_recordings(&self, since: u64, ids: Vec<String>) {
        let changed = {
            let mut s = self.io.shared.lock().unwrap();
            s.recording_ids = ids;
            let changed = s.recording_since != since;
            s.recording_since = since;
            changed
        };
        if !changed {
            return;
        }
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let _ = iref.get().await.recording_since_changed(&e).await;
            }
        });
    }

    pub fn recording_ids(&self) -> Vec<String> {
        self.with(|s| s.recording_ids.clone())
    }

    /// `RecordingEnded`, with empty or a failure code.
    pub fn notify_recording_ended(&self, path: String, error: String) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = GameModeInterface::recording_ended(&emitter, &path, &error).await;
            }
        });
    }

    /// `FocusChanged` + the FocusedAppId/OverlayVisible property changes.
    pub fn notify_focus_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        let (app_id, overlay) = self.with(|s| (s.focused_app_id, s.overlay_visible));
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = GameModeInterface::focus_changed(&emitter, app_id, overlay).await;
            }
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let iface = iref.get().await;
                let _ = iface.focused_app_id_changed(&e).await;
                let _ = iface.overlay_visible_changed(&e).await;
                let _ = iface.on_screen_changed(&e).await;
            }
        });
    }

    /// `CapabilitiesChanged` + the capability property changes.
    pub fn notify_capabilities_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = GameModeInterface::capabilities_changed(&emitter).await;
            }
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let iface = iref.get().await;
                let _ = iface.vrr_supported_changed(&e).await;
                let _ = iface.hdr_supported_changed(&e).await;
                let _ = iface.tearing_supported_changed(&e).await;
                let _ = iface.refresh_rates_changed(&e).await;
                let _ = iface.display_refresh_rate_changed(&e).await;
                let _ = iface.display_external_changed(&e).await;
            }
        });
    }

    /// Signals a bare Super tap in game mode: the press, then the release, from one task
    /// so they cannot be reordered.
    pub fn notify_launcher_tap(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                for pressed in [true, false] {
                    let _ = GameModeInterface::launcher_key_pressed(&emitter, pressed).await;
                }
            }
        });
    }

    /// `AppForceQuit` — see the signal.
    pub fn notify_app_force_quit(&self, app_id: u32) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) {
                let _ = GameModeInterface::app_force_quit(&emitter, app_id).await;
            }
        });
    }

    /// `AppCloseRequested`, to the one connection that asked for it.
    pub fn notify_app_close_requested(&self, ask: crate::shell::close_asks::Ask) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            let workspace = ask.workspace.unwrap_or_default();
            let sent = async {
                let emitter = SignalEmitter::new(&conn, OBJECT_PATH)?
                    .set_destination(zbus::names::BusName::try_from(ask.asker)?);
                GameModeInterface::app_close_requested(
                    &emitter,
                    ask.request,
                    &workspace,
                    ask.app_id,
                    ask.process.unwrap_or_default(),
                )
                .await
            };
            if let Err(err) = sent.await {
                warn!(target: GAMING_TARGET, ?err, "Cannot ask before closing a game");
            }
        });
    }

    /// Tells the event loop once `name` has left the bus.
    pub fn watch_close_asker(&self, name: String) {
        let io = self.io.clone();
        self.spawn(async move {
            if let Err(err) = super::stream_output::owner_left(&name).await {
                warn!(target: GAMING_TARGET, %name, ?err, "Cannot follow the launcher's connection");
            }
            io.send(GameModeCommand::CloseAskerGone(name));
        });
    }

    /// `Games` changed.
    pub fn notify_games_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let _ = iref.get().await.games_changed(&e).await;
            }
        });
    }

    /// `Launchers` changed.
    pub fn notify_launchers_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let _ = iref.get().await.launchers_changed(&e).await;
            }
        });
    }

    /// `RunningGames` changed.
    pub fn notify_running_games_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let _ = iref.get().await.running_games_changed(&e).await;
            }
        });
    }

    pub fn notify_last_game_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let _ = iref.get().await.last_game_process_changed(&e).await;
            }
        });
    }

    /// Property changes for the tunables (fps limit / tearing / vrr / scaling).
    pub fn notify_tunables_changed(&self) {
        let Some(conn) = self.conn.get().cloned() else {
            return;
        };
        self.spawn(async move {
            if let Ok(iref) = conn
                .object_server()
                .interface::<_, GameModeInterface>(OBJECT_PATH)
                .await
            {
                let e = iref.signal_emitter().clone();
                let iface = iref.get().await;
                let _ = iface.fps_limit_changed(&e).await;
                let _ = iface.tearing_changed(&e).await;
                let _ = iface.vrr_changed(&e).await;
                let _ = iface.hdr_enabled_changed(&e).await;
                let _ = iface.scaling_changed(&e).await;
                let _ = iface.scaling_filter_changed(&e).await;
                let _ = iface.applied_scaling_changed(&e).await;
                let _ = iface.sharpness_changed(&e).await;
            }
        });
    }
}

// ───────────────────────────── the interface ───────────────────────────────

/// `inc.kora.GameMode` — cosmic-comp's gaming-control interface.
pub struct GameModeInterface {
    io: Arc<GameModeIo>,
}

#[interface(name = "inc.kora.GameMode")]
impl GameModeInterface {
    /// Enter exclusive game mode for `app_id`: make that app the fullscreen game
    /// (engaging the direct-scanout + VRR + tearing fast paths) and clear the
    /// rest with an animated transition.
    async fn enter_game_mode(
        &self,
        app_id: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        // Only READ the sender name here. Asking the bus to resolve it would be a
        // round-trip on THIS connection whose reply could only be processed by the
        // task making it, which deadlocks the whole interface; the resolution is
        // done off-thread on a separate connection instead.
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::Enter { app_id }, sender)
            .await;
    }

    /// Vouch for the process behind this connection: only a Kora workspace's
    /// bus bridge may, for the app whose connection it relays.
    async fn attest_peer(
        &self,
        pidfd: zbus::zvariant::OwnedFd,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AuthFailed("no sender".into()))?
            .to_string();
        self.io
            .attest(sender, pidfd.into())
            .await
            .map_err(|why| zbus::fdo::Error::AccessDenied(why.into()))
    }

    /// Leave game mode and return to the launcher.
    async fn exit_game_mode(&self, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io.send_from(GameModeCommand::Exit, sender).await;
    }

    /// Send this connection `AppCloseRequested` when a person closes a game's window, until it
    /// says no or leaves the bus. The newest connection of a workspace is asked.
    async fn set_close_asker(&self, on: bool, #[zbus(header)] header: zbus::message::Header<'_>) {
        let Some(name) = header.sender().map(|name| name.to_string()) else {
            return;
        };
        let cmd = GameModeCommand::SetCloseAsker {
            name: name.clone(),
            pid: 0,
            workspace: None,
            on,
        };
        self.io.send_from(cmd, Some(name)).await;
    }

    /// Answer `AppCloseRequested`: with `taken` the launcher asks the person and the window
    /// stays, else it closes now. A late or unknown answer does nothing. `false` after `true` says
    /// that the question is over, whatever the person chose: until then the launcher's window is
    /// also above a game that is kept on every desktop.
    async fn answer_app_close(
        &self,
        request: u32,
        taken: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        let Some(name) = header.sender().map(|name| name.to_string()) else {
            return;
        };
        let cmd = GameModeCommand::AnswerAppClose {
            name: name.clone(),
            request,
            taken,
        };
        self.io.send_from(cmd, Some(name)).await;
    }

    /// Every registered game with a window: (process, app id, the session in `Games` that is on it
    /// or 0, workspace, output, whether that shows it). Games of one workspace share its session,
    /// and one in an ordinary window has none.
    #[zbus(property)]
    async fn running_games(&self) -> Vec<RunningGameRow> {
        self.io.with_shared(|s| s.running_games.clone())
    }

    /// Bring the game registered with `process` to the front: game mode shows it, unless it was
    /// made an ordinary window, which then gets the keyboard. A game in a workspace off screen
    /// comes once the switch there lands. `EnterGameMode` cannot tell games apart that share an
    /// app id. Whether the game has a window; without one nothing happens.
    async fn show_game(
        &self,
        process: u32,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> bool {
        let sender = header.sender().map(|name| name.to_string());
        let (reply, answer) = Reply::new();
        self.io
            .send_from(GameModeCommand::ShowGame { process, reply }, sender)
            .await;
        answer.await.unwrap_or(false)
    }

    /// `LauncherKeyPressed` reached no launcher: the tap opens over the game what it opens on the
    /// desktop.
    async fn launcher_key_unheard(&self, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::LauncherKeyUnheard, sender)
            .await;
    }

    /// Leave game mode in one session of `Games`.
    async fn exit_game_session(&self, id: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::ExitSession(id), sender)
            .await;
    }

    /// Every game session: (id, workspace, app id, output, shown on its output, focused).
    /// The other properties describe the focused one.
    #[zbus(property)]
    async fn games(&self) -> Vec<GameSessionRow> {
        self.io.with_shared(|s| s.games.clone())
    }

    /// Every launcher window that is not minimized: (workspace, output, whether that output
    /// shows its desktop). The launcher has no session in `Games`.
    #[zbus(property)]
    async fn launchers(&self) -> Vec<LauncherRow> {
        self.io.with_shared(|s| s.launchers.clone())
    }

    /// Register a launch root without depending on the client's window protocol or PID namespace.
    async fn register_game_process(
        &self,
        app_id: u32,
        pidfd: zbus::zvariant::OwnedFd,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let pidfd: std::os::fd::OwnedFd = pidfd.into();
        let pid = pid_of_pidfd(&pidfd).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs("expected a live process descriptor".into())
        })?;
        use std::os::unix::fs::MetadataExt;
        let owned = std::fs::metadata(format!("/proc/{pid}"))
            .is_ok_and(|m| m.uid() == rustix::process::getuid().as_raw());
        if app_id == 0 || app_id == LAUNCHER_APP_ID || !owned {
            return Err(zbus::fdo::Error::InvalidArgs(
                "expected a game id and a process owned by this user".into(),
            ));
        }
        self.io
            .send_from(
                GameModeCommand::RegisterGameProcess {
                    app_id,
                    pidfd: Arc::new(pidfd),
                },
                header.sender().map(|name| name.to_string()),
            )
            .await;
        Ok(())
    }

    /// Cap the in-game frame rate (0 = uncapped).
    async fn set_fps_limit(&self, fps: u32, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetFpsLimit(fps), sender)
            .await;
    }

    /// Set the game's render resolution + how it scales to the output.
    /// `mode` is one of `native|integer|fsr|nis|fit|fill|stretch`.
    async fn set_scaling(
        &self,
        width: u32,
        height: u32,
        mode: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if (width == 0) != (height == 0) || width > i32::MAX as u32 || height > i32::MAX as u32 {
            return Err(zbus::fdo::Error::InvalidArgs(
                "render size must be two positive i32 dimensions, or 0x0".into(),
            ));
        }
        let mode = ScalingMode::parse(mode).ok_or_else(|| {
            zbus::fdo::Error::InvalidArgs(format!("unknown scaling mode {mode:?}"))
        })?;
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(
                GameModeCommand::SetScaling {
                    width,
                    height,
                    mode,
                },
                sender,
            )
            .await;
        Ok(())
    }

    /// Override the sampler independently of sizing; Auto uses the legacy mode's filter.
    async fn set_scaling_filter(
        &self,
        filter: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let filter = ScalingFilter::parse(filter)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs("unknown scaling filter".into()))?;
        self.io
            .send_from(
                GameModeCommand::SetScalingFilter(filter),
                header.sender().map(|name| name.to_string()),
            )
            .await;
        Ok(())
    }

    /// Sharpening strength for the filtered scaling modes (`nis`, `fsr`),
    /// clamped to `0.0..=1.0`. Ignored by the unfiltered modes.
    async fn set_sharpness(
        &self,
        sharpness: f64,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        if !sharpness.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "sharpness must be finite".into(),
            ));
        }
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(
                GameModeCommand::SetSharpness(sharpness.clamp(0.0, 1.0) as f32),
                sender,
            )
            .await;
        Ok(())
    }

    /// Allow tearing (immediate / non-vblank-latched flips) for the game.
    async fn set_tearing(&self, enabled: bool, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetTearing(enabled), sender)
            .await;
    }

    /// Set the VRR policy: `off|on|auto`.
    async fn set_vrr(
        &self,
        mode: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let mode = VrrMode::parse(mode)
            .ok_or_else(|| zbus::fdo::Error::InvalidArgs(format!("unknown vrr mode {mode:?}")))?;
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetVrr(mode), sender)
            .await;
        Ok(())
    }

    /// Enable/disable HDR output. No-op while `HdrSupported` is false (cosmic-comp
    /// has no HDR pipeline yet) — present for interface completeness.
    async fn set_hdr(&self, enabled: bool, #[zbus(header)] header: zbus::message::Header<'_>) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetHdr(enabled), sender)
            .await;
    }

    /// Show/hide the launcher overlay over the game. `blocking` routes pointer
    /// input to the overlay while the game keeps rendering (the QAM behaviour).
    async fn set_overlay(
        &self,
        visible: bool,
        blocking: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetOverlay { visible, blocking }, sender)
            .await;
    }

    /// Whether the overlay up is an on-screen keyboard typing into the game:
    /// it takes the pointer as a blocking overlay does, but the game keeps
    /// keyboard focus, so the keys it injects reach the game.
    async fn set_overlay_keyboard(
        &self,
        on: bool,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        let sender = header.sender().map(|name| name.to_string());
        self.io
            .send_from(GameModeCommand::SetOverlayKeyboard(on), sender)
            .await;
    }

    /// Write the window game mode shows, the game or the launcher, into `file`
    /// as a PNG at the output's scale. Only that window: nothing an overlay
    /// draws over it is in the picture, as gamescope's base-plane capture.
    /// A file, not a path: the client may sit in a sandbox with its own `$HOME`.
    async fn screenshot(
        &self,
        file: zbus::zvariant::OwnedFd,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|name| name.to_string());
        let file = std::fs::File::from(std::os::fd::OwnedFd::from(file));
        let (tx, rx) = futures_channel::oneshot::channel();
        let request = ScreenshotRequest(Arc::new(std::sync::Mutex::new(Some((file, tx)))));
        self.io
            .send_from(GameModeCommand::Screenshot(request), sender)
            .await;
        match rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(zbus::fdo::Error::Failed(error)),
            Err(_) => Err(zbus::fdo::Error::AccessDenied(
                "the screenshot was refused".into(),
            )),
        }
    }

    /// Record the game on screen, its window alone, through the halo's path.
    /// Answers once recording has begun; an error's text is a failure code.
    async fn start_recording(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|name| name.to_string());
        let (reply, answer) = RecordingReply::new();
        self.io
            .send_from_launcher(GameModeCommand::StartRecording(reply), sender);
        recording_answer(answer).await
    }

    /// Finish every recording `RecordingSince` shows.
    async fn stop_recording(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|name| name.to_string());
        let (reply, answer) = RecordingReply::new();
        self.io
            .send_from_launcher(GameModeCommand::StopRecording(reply), sender);
        recording_answer(answer).await
    }

    // ── state ──
    #[zbus(property)]
    async fn active(&self) -> bool {
        self.io.with_shared(|s| s.active)
    }

    #[zbus(property)]
    async fn active_app_id(&self) -> u32 {
        self.io.with_shared(|s| s.active_app_id)
    }

    #[zbus(property)]
    async fn focused_app_id(&self) -> u32 {
        self.io.with_shared(|s| s.focused_app_id)
    }

    /// The registered process of the game whose window last had the keyboard, 0 once it ended.
    /// Tells games apart that share an app id, as those of most stores do.
    #[zbus(property)]
    async fn last_game_process(&self) -> u32 {
        self.io.with_shared(|s| s.last_game_process)
    }

    /// Whether a session's launcher may put quick access over its game in a window named for
    /// it: the only window of an app in a workspace drawn over the game.
    #[zbus(property)]
    async fn quick_access_window(&self) -> bool {
        true
    }

    /// Whether the launcher's layer surfaces show over its game with its window closed.
    #[zbus(property)]
    async fn launcher_without_window(&self) -> bool {
        true
    }

    #[zbus(property)]
    async fn overlay_visible(&self) -> bool {
        self.io.with_shared(|s| s.overlay_visible)
    }

    /// False while another desktop or Kora workspace is in front, without leaving game mode.
    /// Unix seconds the engine started a recording; 0 for none.
    #[zbus(property)]
    async fn recording_since(&self) -> u64 {
        self.io.with_shared(|s| s.recording_since)
    }

    #[zbus(property)]
    async fn on_screen(&self) -> bool {
        self.io.with_shared(|s| s.on_screen)
    }

    // ── tunables (read; set via the methods above) ──
    #[zbus(property)]
    async fn fps_limit(&self) -> u32 {
        self.io.with_shared(|s| s.fps_limit)
    }

    #[zbus(property)]
    async fn tearing(&self) -> bool {
        self.io.with_shared(|s| s.tearing)
    }

    #[zbus(property)]
    async fn vrr(&self) -> String {
        self.io.with_shared(|s| s.vrr_mode.as_str().to_string())
    }

    #[zbus(property)]
    async fn hdr_enabled(&self) -> bool {
        self.io.with_shared(|s| s.hdr_enabled)
    }

    /// `(width, height, mode)` of the current game-mode scaling.
    #[zbus(property)]
    async fn scaling(&self) -> (u32, u32, String) {
        self.io.with_shared(|s| {
            (
                s.scale_width,
                s.scale_height,
                s.scale_mode.as_str().to_string(),
            )
        })
    }

    /// Sharpening strength used by the filtered scaling modes.
    #[zbus(property)]
    async fn sharpness(&self) -> f64 {
        self.io.with_shared(|s| s.sharpness as f64)
    }

    #[zbus(property)]
    async fn scaling_filter(&self) -> String {
        self.io.with_shared(|s| s.scale_filter.as_str().to_string())
    }

    /// Actual filter and the reason for falling back, or an empty reason.
    #[zbus(property)]
    async fn applied_scaling(&self) -> (String, String) {
        self.io.with_shared(|s| s.applied_scaling.clone())
    }

    // ── capabilities ──
    #[zbus(property)]
    async fn vrr_supported(&self) -> bool {
        self.io.with_shared(|s| s.vrr_supported)
    }

    #[zbus(property)]
    async fn hdr_supported(&self) -> bool {
        self.io.with_shared(|s| s.hdr_supported)
    }

    #[zbus(property)]
    async fn tearing_supported(&self) -> bool {
        self.io.with_shared(|s| s.tearing_supported)
    }

    #[zbus(property)]
    async fn refresh_rates(&self) -> Vec<u32> {
        self.io.with_shared(|s| s.refresh_rates.clone())
    }

    /// Current refresh rate of the game's output, in Hz.
    #[zbus(property)]
    async fn display_refresh_rate(&self) -> u32 {
        self.io.with_shared(|s| s.display_refresh_rate)
    }

    /// Whether the game's output is an external display (vs the internal panel).
    #[zbus(property)]
    async fn display_external(&self) -> bool {
        self.io.with_shared(|s| s.display_external)
    }

    // ── metrics ──
    /// Recent frame time (ns) of `app_id` if it's the active fullscreen game, else
    /// 0. The per-app frame-timing source for Auto-TDP.
    async fn app_frametime_ns(&self, app_id: u32) -> u64 {
        if self
            .io
            .with_shared(|s| s.active && s.active_app_id == app_id)
        {
            self.io.frametime_ns.load(Ordering::Relaxed)
        } else {
            0
        }
    }

    // ── signals ──
    #[zbus(signal)]
    async fn state_changed(
        emitter: &SignalEmitter<'_>,
        active: bool,
        app_id: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn focus_changed(
        emitter: &SignalEmitter<'_>,
        app_id: u32,
        overlay_visible: bool,
    ) -> zbus::Result<()>;

    /// A recording ended: its file, and empty or a failure code.
    #[zbus(signal)]
    async fn recording_ended(
        emitter: &SignalEmitter<'_>,
        path: &str,
        error: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn capabilities_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// Bare Super was tapped in game mode; `pressed` gives the edge, and both are sent on
    /// release. For the launcher (`LAUNCHER_APP_IDS`); the compositor does nothing else, unless
    /// `LauncherKeyUnheard` says that none is there.
    #[zbus(signal)]
    async fn launcher_key_pressed(emitter: &SignalEmitter<'_>, pressed: bool) -> zbus::Result<()>;

    /// Super+Esc killed the process behind `app_id`'s window. Its launcher ends the rest of
    /// the session, such as helpers or a crash reporter.
    #[zbus(signal)]
    async fn app_force_quit(emitter: &SignalEmitter<'_>, app_id: u32) -> zbus::Result<()>;

    /// A person closes the window of `app_id`, a game of `workspace` as in `Games`; `process` is
    /// the one given to `RegisterGameProcess` that is the window's or its nearest ancestor and
    /// still runs, 0 if none. Sent only to the connection that called `SetCloseAsker`; without
    /// its answer in 2 s the window closes.
    #[zbus(signal)]
    async fn app_close_requested(
        emitter: &SignalEmitter<'_>,
        request: u32,
        workspace: &str,
        app_id: u32,
        process: u32,
    ) -> zbus::Result<()>;
}

// ──────────────────────────── lifecycle / wiring ───────────────────────────

/// Set up the game-mode control bridge: shared snapshot, a command channel into
/// the event loop, and the D-Bus server on the executor.
pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool) -> GameModeBridge {
    let (cmd_tx, cmd_rx) = calloop::channel::channel::<GameModeCommand>();

    let io = Arc::new(GameModeIo {
        shared: Mutex::new(GameModeShared {
            sharpness: crate::backend::render::nis::DEFAULT_SHARPNESS,
            ..Default::default()
        }),
        cmd: Mutex::new(cmd_tx),
        executor: Some(executor.clone()),
        authorized: Mutex::new(std::collections::HashMap::new()),
        attested: Mutex::new(std::collections::HashMap::new()),
        frametime_ns: Arc::new(AtomicU64::new(0)),
    });

    if let Err(err) = handle.insert_source(cmd_rx, |event, _, state| {
        if let calloop::channel::Event::Msg(cmd) = event {
            // Defer to an idle callback rather than running inline: handling a
            // command can enter/exit game mode, which fullscreens/minimizes windows
            // and drops their decoration iced elements — and an iced element's Drop
            // unregisters a calloop source. Doing that here, while this channel
            // source is mid-dispatch and the loop's source registry is borrowed,
            // panics ("RefCell already borrowed"). The idle runs once dispatch has
            // released the loop. (This mirrors how the input path defers window ops.)
            state
                .common
                .event_loop_handle
                .insert_idle(move |state| state.handle_game_mode_command(cmd));
        }
    }) {
        warn!(?err, "Failed to register game-mode command channel");
    }

    let conn = Arc::new(OnceLock::new());

    let serve_io = io.clone();
    let serve_conn = conn.clone();
    executor.spawn_ok(async move {
        match serve(serve_io).await {
            Ok(connection) => {
                let _ = serve_conn.set(connection);
                debug!("Serving {BUS_NAME}");
            }
            Err(err) => {
                warn!(
                    ?err,
                    "Failed to serve {BUS_NAME}; gaming control unavailable"
                );
            }
        }
    });

    GameModeBridge {
        io,
        conn,
        executor: executor.clone(),
    }
}

async fn serve(io: Arc<GameModeIo>) -> zbus::Result<zbus::Connection> {
    let conn = zbus::Connection::session().await?;
    conn.object_server()
        .at(OBJECT_PATH, GameModeInterface { io })
        .await?;
    conn.request_name(BUS_NAME).await?;
    Ok(conn)
}

// ─────────────────────────── compositor side ───────────────────────────────

impl State {
    /// Apply a control request that arrived over the game-mode D-Bus interface.
    pub fn handle_game_mode_command(&mut self, cmd: GameModeCommand) {
        let bridge = self.common.game_mode_bridge.clone();
        match cmd {
            GameModeCommand::RegisterGameProcess { app_id, pidfd } => {
                if let Some(pid) = pid_of_pidfd(&pidfd) {
                    let entry = {
                        let mut shell = self.common.shell.write();
                        // One that registers again, as after its controller's restart, is up.
                        let known = (shell.game_processes.iter())
                            .find(|entry| entry.pid == pid && entry.alive())
                            .cloned();
                        let was = |flag: fn(&RegisteredGameProcess) -> &AtomicBool| {
                            let known = known.as_deref().map(flag);
                            AtomicBool::new(known.is_some_and(|flag| flag.load(Ordering::Relaxed)))
                        };
                        shell
                            .game_processes
                            .retain(|entry| entry.pid != pid && entry.alive());
                        shell.game_processes.push(Arc::new(RegisteredGameProcess {
                            app_id,
                            pid,
                            pidfd,
                            workspace: crate::workspace_tag::of_pid(pid),
                            shown: was(|entry| &entry.shown),
                            windowed: was(|entry| &entry.windowed),
                        }));
                        shell.refresh_game_processes();
                        if known.is_some() {
                            Entry::Asked
                        } else {
                            Entry::Game(pid)
                        }
                    };
                    if entry != Entry::Asked || self.windowed_game(app_id).is_none() {
                        self.enter_game_mode_by(app_id, entry);
                    }
                    self.refresh_game_mode_state();
                }
            }
            GameModeCommand::Caller {
                pid,
                workspace: caller,
                first,
                mut cmd,
            } => {
                // Asking before a close is no session's.
                if let GameModeCommand::SetCloseAsker {
                    pid: asker,
                    workspace,
                    ..
                } = &mut *cmd
                {
                    *asker = pid;
                    *workspace = caller.clone();
                }
                if matches!(
                    *cmd,
                    GameModeCommand::SetCloseAsker { .. }
                        | GameModeCommand::AnswerAppClose { .. }
                        | GameModeCommand::ShowGame { .. }
                        | GameModeCommand::LauncherKeyUnheard
                ) {
                    self.handle_game_mode_command(*cmd);
                    return;
                }
                // A game belongs to the workspace it runs in, whoever registers it.
                let shows = match &*cmd {
                    GameModeCommand::Enter { app_id } => Some(*app_id),
                    _ => None,
                };
                let (workspace, starts_game) = match &*cmd {
                    GameModeCommand::RegisterGameProcess { pidfd, .. } => (
                        pid_of_pidfd(pidfd)
                            .and_then(crate::workspace_tag::of_pid)
                            .or_else(|| caller.clone()),
                        true,
                    ),
                    GameModeCommand::Enter { app_id } => {
                        (caller.clone(), *app_id != LAUNCHER_APP_ID)
                    }
                    _ => (caller.clone(), false),
                };
                if let GameModeCommand::ExitSession(id) = *cmd {
                    self.with_game_session(
                        |shell, _| shell.game_session_by_id(id),
                        |state| state.exit_game_mode_asked_for(),
                    );
                    return;
                }
                let route_workspace = workspace.clone();
                self.with_game_session(
                    move |shell, focused| {
                        shell.route_game_session(route_workspace, focused, starts_game, shows)
                    },
                    move |state| {
                        // Games it launches are the controller's descendants, which is how
                        // their windows are recognized the moment they map.
                        let mut shell = state.common.shell.write();
                        if caller == workspace
                            && (first || shell.game_mode.controller_pid.is_none())
                            && crate::shell::game_sessions::takes_controller(
                                caller.as_deref(),
                                shell.game_mode.controller_workspace.as_deref(),
                            )
                        {
                            debug!(target: GAMING_TARGET, pid, "cmd: controller pid resolved");
                            shell.game_mode.controller_pid = Some(pid);
                            shell.game_mode.controller_workspace = caller;
                        }
                        drop(shell);
                        state.handle_game_mode_command(*cmd);
                    },
                );
            }
            GameModeCommand::SetCloseAsker {
                name,
                pid,
                workspace,
                on,
            } => self.set_close_asker(name, pid, workspace, on),
            GameModeCommand::AnswerAppClose {
                name,
                request,
                taken,
            } => self.answer_app_close(&name, request, taken),
            GameModeCommand::CloseAskerGone(name) => self.drop_close_asker(&name),
            GameModeCommand::ShowGame { process, reply } => reply.send(self.show_game(process)),
            GameModeCommand::LauncherKeyUnheard => {
                if self.common.launcher_key.unheard() {
                    self.tap_super_on_desktop();
                }
            }
            GameModeCommand::ExitSession(id) => {
                self.with_game_session(
                    |shell, _| shell.game_session_by_id(id),
                    |state| state.exit_game_mode_asked_for(),
                );
            }
            GameModeCommand::Enter { app_id } => {
                debug!(target: GAMING_TARGET, app_id, launcher = app_id == LAUNCHER_APP_ID, "cmd: enter game mode");
                if let Some((game, is_in_front)) = self.windowed_game(app_id) {
                    if !is_in_front {
                        self.show_game(game);
                    }
                    return;
                }
                self.enter_game_mode(app_id);
                self.refresh_game_mode_state();
            }
            GameModeCommand::Exit => {
                debug!(target: GAMING_TARGET, "cmd: exit game mode");
                self.exit_game_mode_asked_for();
            }
            GameModeCommand::SetFpsLimit(fps) => {
                bridge.shared().lock().unwrap().fps_limit = fps;
                // The KMS surface thread reads this and caps the presentation
                // rate for the output showing the fullscreen game.
                self.common.shell.write().game_mode_fps_limit = fps;
                debug!(fps, "game-mode: set fps limit");
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetTearing(enabled) => {
                bridge.shared().lock().unwrap().tearing = enabled;
                self.common.shell.write().tearing_allowed = enabled;
                debug!(enabled, "game-mode: set tearing");
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetVrr(mode) => {
                bridge.shared().lock().unwrap().vrr_mode = mode;
                // The KMS surface thread reads this and overrides the output's
                // adaptive-sync policy while a game is fullscreen.
                self.common.shell.write().game_mode_vrr = mode;
                debug!(mode = mode.as_str(), "game-mode: set vrr");
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetHdr(enabled) => {
                bridge.shared().lock().unwrap().hdr_enabled = enabled;
                // No-op until cosmic-comp grows an HDR output pipeline; the state
                // is tracked so clients read back what they set.
                debug!(enabled, "game-mode: set hdr (no-op, HDR unsupported)");
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetScaling {
                width,
                height,
                mode,
            } => {
                {
                    let mut s = bridge.shared().lock().unwrap();
                    s.scale_width = width;
                    s.scale_height = height;
                    s.scale_mode = mode;
                }
                {
                    let mut shell = self.common.shell.write();
                    shell.game_mode_scaling = (width, height, mode);
                    shell.refresh_game_scaling();
                }
                if let Some(output) = self.common.shell.read().game_mode.output.clone() {
                    self.backend.schedule_render(&output);
                }
                debug!(
                    width,
                    height,
                    mode = mode.as_str(),
                    "game-mode: set scaling"
                );
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetScalingFilter(filter) => {
                bridge.shared().lock().unwrap().scale_filter = filter;
                {
                    let mut shell = self.common.shell.write();
                    shell.game_mode_filter = filter;
                    shell.refresh_game_scaling();
                }
                if let Some(output) = self.common.shell.read().game_mode.output.clone() {
                    self.backend.schedule_render(&output);
                }
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetSharpness(sharpness) => {
                let sharpness = sharpness.clamp(0.0, 1.0);
                bridge.shared().lock().unwrap().sharpness = sharpness;
                {
                    let mut shell = self.common.shell.write();
                    shell.game_mode_sharpness = sharpness;
                    shell.refresh_game_scaling();
                }
                if let Some(output) = self.common.shell.read().game_mode.output.clone() {
                    self.backend.schedule_render(&output);
                }
                debug!(sharpness, "game-mode: set sharpness");
                bridge.notify_tunables_changed();
            }
            GameModeCommand::SetOverlay { visible, blocking } => {
                // The native QAM can't set the X11 overlay marker, so it asserts
                // visibility over D-Bus; OR'd with real overlay-window presence.
                self.common
                    .shell
                    .write()
                    .game_mode
                    .assert_overlay(visible, blocking);
                self.refresh_overlay_visible();
                // `blocking` routes input to the QAM over the game (best-effort:
                // grab a present overlay/launcher window; restore on release).
                if visible && blocking && !self.common.shell.read().game_mode.overlay_keyboard {
                    self.grab_overlay_input();
                } else {
                    self.release_game_mode_input_grab();
                }
                debug!(target: GAMING_TARGET, visible, blocking, "cmd: set overlay");
            }
            GameModeCommand::SetOverlayKeyboard(on) => {
                let blocking = {
                    let mut shell = self.common.shell.write();
                    shell.game_mode.overlay_keyboard = on;
                    shell.game_mode.overlay_blocking
                };
                // The game takes the keyboard back for the keys the board injects.
                if on {
                    self.release_game_mode_input_grab();
                } else if blocking {
                    self.grab_overlay_input();
                }
                debug!(target: GAMING_TARGET, on, "cmd: set overlay keyboard");
            }
            GameModeCommand::Launcher { pid, cmd } => {
                if self.is_launcher_process(pid) {
                    self.handle_game_mode_command(*cmd);
                } else {
                    // Dropping a request answers it as refused.
                    warn!(target: GAMING_TARGET, pid, "refused a recording request from outside the launcher");
                }
            }
            GameModeCommand::StartRecording(reply) => {
                let game = {
                    let shell = self.common.shell.read();
                    shell
                        .game_mode
                        .game_surface
                        .clone()
                        .filter(|surface| app_id_of(surface) != LAUNCHER_APP_ID)
                };
                match game {
                    Some(surface) => {
                        crate::utils::recording::start_game(self, &surface, move |_, result| {
                            reply.send(result);
                        });
                    }
                    None => reply.send(Err("failed".into())),
                }
            }
            GameModeCommand::StopRecording(reply) => {
                crate::utils::recording::stop_all(self, move |result| reply.send(result));
            }
            GameModeCommand::Screenshot(request) => {
                let Some((file, reply)) = request.take() else {
                    return;
                };
                let (surface, scale) = {
                    let shell = self.common.shell.read();
                    let scale = shell
                        .game_mode
                        .output
                        .as_ref()
                        .map_or(1.0, |output| output.current_scale().fractional_scale());
                    (shell.game_mode.game_surface.clone(), scale)
                };
                debug!(target: GAMING_TARGET, "cmd: screenshot");
                match surface {
                    Some(surface) => crate::utils::screenshot::write_window(
                        self,
                        &surface,
                        scale,
                        file,
                        move |result| {
                            let _ = reply.send(result);
                        },
                    ),
                    None => {
                        let _ = reply.send(Err("game mode shows no window".into()));
                    }
                }
            }
        }
    }

    /// Rebuild the game-mode snapshot (focus, display caps) from current
    /// compositor state and emit change notifications.
    pub fn refresh_game_mode_state(&mut self) {
        {
            let mut shell = self.common.shell.write();
            shell.game_processes.retain(|process| process.alive());
            shell.close_asks.retain(|window| window.alive());
            // Any other move of a game's desktop, as to another output by hand.
            shell.follow_game_desktops();
        }
        if !self.common.shell.read().game_sessions.busy {
            self.follow_focused_game_session();
            let parked: Vec<u32> = (self.common.shell.read().game_sessions.parked.iter())
                .map(|parked| parked.mode.session_id)
                .collect();
            for id in parked {
                self.with_game_session(
                    |shell, _| shell.game_session_by_id(id),
                    |state| {
                        state.common.shell.write().game_sessions.parked_tick = true;
                        state.refresh_game_session();
                        state.common.shell.write().game_sessions.parked_tick = false;
                    },
                );
            }
            self.common.shell.write().game_sessions.drop_unused();
        }
        self.refresh_game_session();
        self.publish_game_mode_state();
    }

    /// Keep one session going: its app's window, fullscreen and focus.
    fn refresh_game_session(&mut self) {
        let failed = {
            let shell = self.common.shell.read();
            shell.game_mode.active && shell.game_mode.presentation.timed_out()
        };
        if failed {
            warn!(target: GAMING_TARGET, "game presentation did not become ready; leaving game mode");
            self.exit_game_mode();
        }
        self.follow_shown_desktop();
        self.follow_game_on_screen();
        // What the overlay composites changes without a new assertion, as when
        // the launcher's quick-settings layer goes away under a raised keyboard.
        if self.common.shell.read().game_mode.overlay_asserted {
            self.refresh_overlay_visible();
        }
        self.refresh_missing_game_app();
        self.end_unanswered_game_request();
    }

    /// A session never shown a window ends when the game it waits for does not run.
    fn end_unanswered_game_request(&mut self) {
        let ends = {
            let mut shell = self.common.shell.write();
            let shell = &mut *shell;
            let gm = &mut shell.game_mode;
            match gm.pending_app_id {
                Some(app_id) if !gm.active => {
                    let running = match gm.pending_game {
                        Some(game) => runs(&shell.game_processes, game),
                        None => crate::shell::game_sessions::requested_game_runs(
                            (shell.game_processes.iter())
                                .filter(|process| process.alive())
                                .map(|process| (process.app_id, process.workspace.as_deref())),
                            app_id,
                            gm.controller_workspace.as_deref(),
                        ),
                    };
                    let waited = gm.asked_at.get_or_insert_with(Instant::now).elapsed();
                    (!crate::shell::game_sessions::keeps_waiting(
                        running,
                        waited,
                        FIRST_WINDOW_WAIT,
                    ))
                    .then_some(app_id)
                }
                _ => None,
            }
        };
        if let Some(app_id) = ends {
            info!(target: GAMING_TARGET, app_id, "no window came and the game does not run; its game session ends");
            self.exit_game_mode();
        }
    }

    /// Publish the live session, the one on the focused output, for single-session
    /// clients, and every session in `Games`.
    fn publish_game_mode_state(&mut self) {
        // Mid-request another session may be live; `with_game_session` publishes after.
        if self.common.shell.read().game_sessions.busy {
            return;
        }
        let bridge = self.common.game_mode_bridge.clone();
        let shell = self.common.shell.read();

        let active = shell.game_mode.active;
        let active_app_id = shell.game_mode.app_id.unwrap_or(0);

        // Focused app id: the `STEAM_GAME` app id of the focused window (0 if it
        // is untagged — e.g. a native Wayland toplevel; see `LAUNCHER_APP_ID`).
        let focused = focused_window(&shell);
        let focused_app_id = focused.as_ref().map_or(0, app_id_of);
        let last_game_process = last_game(
            focused.as_ref().and_then(registered_game_pid),
            bridge.with(|s| s.last_game_process),
            |pid| shell.game_processes.iter().any(|game| game.pid == pid),
        );
        let overlay_visible = shell.game_mode.overlay_active;
        let on_screen = active
            && shell
                .game_mode
                .output
                .as_ref()
                .is_some_and(|output| shell.game_session_shown(&shell.game_mode, output));
        let games = game_session_rows(&shell);
        let launchers = launcher_rows(&shell);
        let running_games = running_game_rows(&shell);
        let shown_app_id = shell
            .game_mode
            .input_grab
            .as_ref()
            .map(app_id_of)
            .unwrap_or(active_app_id);
        let focused_app_id = reported_focus(focused_app_id, on_screen, shown_app_id);

        // Report caps for the output the GAME is on (not just the first output),
        // so refresh rate / VRR / external are correct on multi-monitor setups.
        let output = shell
            .game_mode
            .output
            .clone()
            .or_else(|| shell.outputs().next().cloned());
        // Tearing support is a device cap the game's KMS surface thread probes and
        // publishes (see `surface_thread`); read what it last wrote.
        let tearing_supported = shell
            .game_mode_tearing_supported
            .load(std::sync::atomic::Ordering::Relaxed);
        drop(shell);

        let display_refresh_rate = output
            .as_ref()
            .and_then(|o| o.current_mode())
            .map(|mode| (mode.refresh as f64 / 1000.0).round() as u32)
            .unwrap_or(0);
        let refresh_rates = if display_refresh_rate > 0 {
            vec![display_refresh_rate]
        } else {
            Vec::new()
        };
        let display_external = output.as_ref().map(|o| !o.is_internal()).unwrap_or(false);
        // VRR support: probed from the game's output connector (adaptive sync).
        let vrr_supported = matches!(
            output.as_ref().and_then(|o| o.adaptive_sync_support()),
            Some(VrrSupport::Supported | VrrSupport::RequiresModeset)
        );
        // HDR has no output pipeline yet, so it is never supported.
        let hdr_supported = false;

        let (
            state_changed,
            focus_changed,
            caps_changed,
            games_changed,
            launchers_changed,
            last_game_changed,
            running_games_changed,
        ) = {
            let mut s = bridge.shared().lock().unwrap();
            let state_changed = s.active != active || s.active_app_id != active_app_id;
            let focus_changed = s.focused_app_id != focused_app_id
                || s.on_screen != on_screen
                || s.overlay_visible != overlay_visible;
            let caps_changed = s.refresh_rates != refresh_rates
                || s.display_refresh_rate != display_refresh_rate
                || s.display_external != display_external
                || s.vrr_supported != vrr_supported
                || s.hdr_supported != hdr_supported
                || s.tearing_supported != tearing_supported;

            s.active = active;
            s.active_app_id = active_app_id;
            s.focused_app_id = focused_app_id;
            s.on_screen = on_screen;
            s.overlay_visible = overlay_visible;
            s.refresh_rates = refresh_rates;
            s.display_refresh_rate = display_refresh_rate;
            s.display_external = display_external;
            s.vrr_supported = vrr_supported;
            s.hdr_supported = hdr_supported;
            s.tearing_supported = tearing_supported;
            let games_changed = s.games != games;
            s.games = games;
            let launchers_changed = s.launchers != launchers;
            s.launchers = launchers;
            let last_game_changed = s.last_game_process != last_game_process;
            s.last_game_process = last_game_process;
            let running_games_changed = s.running_games != running_games;
            s.running_games = running_games;

            (
                state_changed,
                focus_changed,
                caps_changed,
                games_changed,
                launchers_changed,
                last_game_changed,
                running_games_changed,
            )
        };

        if state_changed {
            bridge.notify_state_changed();
        }
        if focus_changed {
            bridge.notify_focus_changed();
        }
        if caps_changed {
            bridge.notify_capabilities_changed();
        }
        if games_changed {
            bridge.notify_games_changed();
        }
        if launchers_changed {
            bridge.notify_launchers_changed();
        }
        if last_game_changed {
            bridge.notify_last_game_changed();
        }
        if running_games_changed {
            bridge.notify_running_games_changed();
        }
    }

    fn refresh_missing_game_app(&mut self) {
        // Window replacement is not an app exit; keep the requested app until
        // the controller switches back to the launcher or explicitly exits.
        let missing_app = {
            let shell = self.common.shell.read();
            let gm = &shell.game_mode;
            (gm.active && shown_game_lost_its_window(&shell))
                .then_some((gm.app_id, gm.pending_app_id))
        };
        if let Some((Some(app_id), pending)) = missing_app
            && pending.is_none_or(|pending| pending == app_id)
            && self.common.shell.read().game_mode.pending_game.is_none()
        {
            let gone = {
                let shell = self.common.shell.read();
                let gm = &shell.game_mode;
                let running = gm.game_surface.as_ref().and_then(registered_game_running);
                let client_gone = gm.game_client.clone().is_some_and(|client| {
                    (self.common.display_handle.backend_handle())
                        .get_client_data(client)
                        .is_err()
                });
                let waited = pending.and(gm.missing_since).map(|since| since.elapsed());
                crate::shell::game_sessions::game_gone(
                    running,
                    client_gone,
                    waited,
                    REPLACEMENT_WAIT,
                )
            };
            match gone {
                crate::shell::game_sessions::GameGone::Wait => {
                    info!(target: GAMING_TARGET, app_id, "waiting for the app's replacement window");
                    let mut shell = self.common.shell.write();
                    shell.game_mode.pending_app_id = Some(app_id);
                    shell.game_mode.missing_since = Some(Instant::now());
                }
                crate::shell::game_sessions::GameGone::Waiting => {}
                crate::shell::game_sessions::GameGone::End => {
                    info!(target: GAMING_TARGET, app_id, "app gone; its game session ends");
                    self.exit_game_mode();
                }
            }
        }
        self.try_resolve_pending_game_mode();
        self.refresh_active_game_surface();

        // The game-mode window must stay fullscreen while active. Something else
        // (e.g. an exclusive layer-shell surface like the start menu taking focus
        // on another output) can drop its fullscreen out from under us; restore it
        // on its output WITHOUT stealing keyboard focus, so game mode is exclusive
        // and inviolable but the panel/menu the user opened still works. A person who takes the
        // game out of fullscreen wants a window: game mode ends.
        let left_fullscreen = {
            let shell = self.common.shell.read();
            let gm = &shell.game_mode;
            let alive_surface = gm
                .game_surface
                .as_ref()
                .filter(|s| gm.active && s.alive() && shell.is_surface_mapped(*s))
                .cloned();
            alive_surface.and_then(|game| {
                let still_fullscreen = shell
                    .workspaces()
                    .spaces()
                    .any(|ws| ws.get_fullscreen_surfaces().any(|f| f.surface == game));
                (!still_fullscreen)
                    .then(|| gm.output.clone().map(|output| (game, output)))
                    .flatten()
            })
        };
        match left_fullscreen {
            Some((game, _)) if is_windowed(&game) => {
                info!(target: GAMING_TARGET, "the game was made a window; game mode ends");
                self.leave_game_mode(true);
            }
            Some((game, output)) => {
                warn!(target: GAMING_TARGET, "game surface lost fullscreen; restoring");
                let loop_handle = self.common.event_loop_handle.clone();
                let mut shell = self.common.shell.write();
                let _ = shell.fullscreen_request(&game, output, &loop_handle);
                note_shown(&game);
                // Fullscreening configures the output's size, so the spoof has to be sent again.
                shell.game_mode.spoof_requested = None;
            }
            None => {}
        }

        // Resize requests are separate from the destination used to present the buffer.
        {
            let game = {
                let shell = self.common.shell.read();
                shell
                    .game_mode
                    .active
                    .then(|| shell.game_mode.game_surface.clone())
                    .flatten()
            };
            if let Some(game) = game {
                // Launcher resolution is managed by its normal fullscreen configure.
                let game_app_id = app_id_of(&game);
                let want_scale = scales_to_output(&game);
                let mut shell = self.common.shell.write();
                let (spoof_w, spoof_h, mode) = shell.game_mode_scaling;
                let sharpness = shell.game_mode_sharpness;
                let filter = shell.game_mode_filter;

                // Render at the requested size and let the presentation rect scale it up. Sent
                // once per surface and size, or a client keeping its own size never settles.
                if (spoof_w > 0 || shell.game_mode.spoof_requested.is_some())
                    && takes_render_size(&game)
                    && game.x11_surface().is_none_or(client_fullscreen)
                {
                    // The request is in pixels and the geometry is logical, so divide by the
                    // scale the game renders at.
                    let render_scale = if game.x11_surface().is_some() {
                        self.common.xwayland_scale.unwrap_or(1.)
                    } else {
                        shell
                            .game_mode
                            .output
                            .as_ref()
                            .map(|o| o.current_scale().fractional_scale())
                            .unwrap_or(1.)
                    };
                    let wanted = if spoof_w == 0 {
                        let Some(output) = shell.game_mode.output.as_ref() else {
                            return;
                        };
                        let size = output.geometry().size;
                        (size.w, size.h)
                    } else {
                        (
                            (spoof_w as f64 / render_scale).round() as i32,
                            (spoof_h as f64 / render_scale).round() as i32,
                        )
                    };
                    let already_requested = shell
                        .game_mode
                        .spoof_requested
                        .as_ref()
                        .is_some_and(|request| request.surface == game && request.size == wanted);
                    if !already_requested {
                        shell.game_mode.spoof_requested = Some(RenderSizeRequest {
                            surface: game.clone(),
                            size: wanted,
                            sent_at: Instant::now(),
                            reconciled: false,
                        });
                        let loc = shell
                            .game_mode
                            .output
                            .as_ref()
                            .map(|o| o.geometry().loc)
                            .unwrap_or_default();
                        info!(
                            target: GAMING_TARGET,
                            width = spoof_w,
                            height = spoof_h,
                            mode = mode.as_str(),
                            "configuring the game to render at the requested resolution"
                        );
                        game.set_geometry(Rectangle::new(loc, Size::from(wanted)), 0);
                        game.send_configure();
                    }
                }
                // Some fullscreen clients keep their own swapchain size. Match the X11
                // parent to that buffer so redirection cannot clip live updates to a corner.
                if let Some(request) = shell.game_mode.spoof_requested.as_mut()
                    && request.surface == game
                    && !request.reconciled
                    && request.sent_at.elapsed() >= Duration::from_millis(500)
                    && game.pending_configure_count() == 0
                    && let Some(window) = game.x11_surface()
                    && let Some(size) = game.wl_surface().and_then(|surface| {
                        with_renderer_surface_state(&surface, |state| state.surface_size())
                            .flatten()
                    })
                    && size.w > 1
                    && size.h > 1
                    && window.last_configure().size != size
                {
                    let geometry = Rectangle::new(window.last_configure().loc, size);
                    match window.configure(geometry) {
                        Ok(()) => {
                            request.reconciled = true;
                            info!(target: GAMING_TARGET, ?size, "matched game window to the client's committed buffer");
                        }
                        Err(error) => {
                            warn!(target: GAMING_TARGET, ?error, "could not reconcile game window size")
                        }
                    }
                }
                let matched_ws = if let Some(ws) = shell
                    .workspaces_mut()
                    .spaces_mut()
                    .find(|ws| ws.get_fullscreen_surfaces().any(|f| f.surface == game))
                {
                    ws.set_fullscreen_scale_to(&game, want_scale, mode, filter, sharpness);
                    true
                } else {
                    false
                };
                drop(shell);
                trace!(
                    target: GAMING_TARGET,
                    app_id = game_app_id,
                    want_scale,
                    matched_ws,
                    "upscale reconciled"
                );
            }
        }

        // Safety-net retry for a deferred enter (e.g. the game window mapped
        // since the last tick) and for a game surface retagged onto another window.
        self.try_resolve_pending_game_mode();
        self.refresh_active_game_surface();
        let applied_scaling = {
            let shell = self.common.shell.read();
            shell
                .game_mode
                .game_surface
                .as_ref()
                .and_then(|game| {
                    shell
                        .workspaces()
                        .spaces()
                        .flat_map(|ws| ws.get_fullscreen_surfaces())
                        .find(|f| &f.surface == game)
                        .map(|f| f.applied_scaling())
                })
                .unwrap_or_else(|| ("none".into(), String::new()))
        };
        let bridge = self.common.game_mode_bridge.clone();
        // `AppliedScaling` describes the focused session only.
        let changed = !self.common.shell.read().game_sessions.parked_tick && {
            let mut shared = bridge.shared().lock().unwrap();
            let changed = shared.applied_scaling != applied_scaling;
            shared.applied_scaling = applied_scaling;
            changed
        };
        if changed {
            bridge.notify_tunables_changed();
        }

        let strays = self.common.shell.read().strays_on_game_desktop();
        if !strays.is_empty() {
            self.common.shell.write().clear_game_desktop(
                &strays,
                &mut self.common.workspace_state.update(),
                &self.common.event_loop_handle,
            );
        }

        // Recompute the game's controlled children (its own dialogs / login
        // windows), which the render + input paths use to decide what may appear
        // above the game. Cheap: one workspace scan, and only while game mode is up.
        {
            let mut shell = self.common.shell.write();
            let base = shell
                .game_mode
                .active
                .then(|| shell.game_mode.game_surface.clone())
                .flatten();
            let children = match (base, shell.game_mode.app_id) {
                (Some(base), Some(app_id)) => resolve_game_children(&shell, &base, app_id),
                _ => Vec::new(),
            };
            if shell.game_mode.children != children {
                debug!(
                    target: GAMING_TARGET,
                    count = children.len(),
                    "game-mode controlled children changed"
                );
                shell.game_mode.children = children;
            }
            // The game's scale or its helpers may have changed since they were placed.
            if !shell.game_mode.children.is_empty() || !shell.game_mode.helpers.is_empty() {
                shell.place_game_helpers();
            }
        }

        // Focus reconciliation: nothing INVISIBLE may hold the keyboard. A window
        // can leave the controlled set while focused — most easily by fullscreening
        // itself, which moves it out of the workspace's mapped elements — and it
        // then renders nothing while still receiving keystrokes, which is
        // indistinguishable from a hung game. Hand the keyboard back to the game.
        let restore_focus = {
            let shell = self.common.shell.read();
            let seat = shell.seats.last_active().clone();
            let focused = seat
                .get_keyboard()
                .and_then(|kbd| kbd.current_focus())
                .and_then(|target| target.active_window());
            let base = shell
                .game_mode
                .active
                .then(|| shell.game_mode.game_surface.clone())
                .flatten();
            match (base, focused) {
                (Some(base), Some(focused))
                    if !shell.game_sessions.parked_tick
                        && focused != base
                        && !shell.game_mode.children.contains(&focused)
                        && shell.game_mode.overlay_surface.as_ref() != Some(&focused)
                        && shell.game_mode.input_grab.as_ref() != Some(&focused)
                        && shell.game_mode_hides(&focused) =>
                {
                    Some((base, seat))
                }
                _ => None,
            }
        };
        if let Some((base, seat)) = restore_focus {
            debug!(target: GAMING_TARGET, "focus was on a window game mode does not render; restoring it to the game");
            Shell::set_focus(
                self,
                Some(&KeyboardFocusTarget::Fullscreen(base)),
                &seat,
                None,
                false,
            );
        }

        // Safety net for overlay presence (an overlay window mapped/unmapped) and
        // for an input grab whose window has gone away — the low-latency paths are
        // the property/map hooks, this catches anything they miss.
        self.refresh_overlay_visible();
        let stale_grab = {
            let shell = self.common.shell.read();
            shell
                .game_mode
                .input_grab
                .as_ref()
                .is_some_and(|w| !w.alive() || !shell.is_surface_mapped(w))
        };
        if stale_grab {
            self.release_game_mode_input_grab();
        }
        self.trace_game_mode_surface();
    }

    /// Run `f` with the session `pick` makes live, then give the focused output's session
    /// back its place.
    pub fn with_game_session(
        &mut self,
        pick: impl FnOnce(&mut Shell, &Output) -> bool,
        f: impl FnOnce(&mut State),
    ) {
        let (previous, was_busy) = {
            let mut shell = self.common.shell.write();
            if shell.game_mode.session_id == 0 {
                shell.game_mode.session_id = shell.game_sessions.next_id();
            }
            let focused = shell.seats.last_active().focused_or_active_output();
            let previous = shell.game_mode.session_id;
            if !pick(&mut shell, &focused) {
                return;
            }
            let was_busy = std::mem::replace(&mut shell.game_sessions.busy, true);
            (previous, was_busy)
        };
        f(self);
        {
            let mut shell = self.common.shell.write();
            shell.game_sessions.busy = was_busy;
            let focused = shell.seats.last_active().focused_or_active_output();
            if shell.game_mode.session_id != previous
                && !shell.game_session_shown(&shell.game_mode, &focused)
            {
                shell.game_session_by_id(previous);
            }
        }
        if !was_busy {
            self.follow_focused_game_session();
            self.publish_game_mode_state();
        }
    }

    /// The focused output's session becomes the live one, which the single-session
    /// properties describe.
    pub fn follow_focused_game_session(&mut self) {
        {
            let mut shell = self.common.shell.write();
            let focused = shell.seats.last_active().focused_or_active_output();
            let view = |mode: &GameMode| {
                (
                    shell.game_session_shown(mode, &focused),
                    crate::shell::game_sessions::SessionView::of(mode).in_use,
                )
            };
            let live = view(&shell.game_mode);
            let parked: Vec<(bool, bool)> = (shell.game_sessions.parked.iter())
                .map(|parked| view(&parked.mode))
                .collect();
            if let Some(idx) = crate::shell::game_sessions::follow_focus(live, &parked) {
                debug!(target: GAMING_TARGET, output = %focused.name(), "game mode follows focus to another session");
                shell.swap_game_session(idx);
            }
        }
        self.sync_shared_tunables();
    }

    fn sync_shared_tunables(&mut self) {
        let tunables = self.common.shell.read().game_tunables();
        let bridge = self.common.game_mode_bridge.clone();
        let changed = {
            let mut s = bridge.shared().lock().unwrap();
            let (width, height, mode) = tunables.scaling;
            let changed = s.fps_limit != tunables.fps_limit
                || s.tearing != tunables.tearing
                || s.vrr_mode != tunables.vrr
                || (s.scale_width, s.scale_height, s.scale_mode) != (width, height, mode)
                || s.scale_filter != tunables.filter
                || s.sharpness != tunables.sharpness;
            s.fps_limit = tunables.fps_limit;
            s.tearing = tunables.tearing;
            s.vrr_mode = tunables.vrr;
            (s.scale_width, s.scale_height, s.scale_mode) = (width, height, mode);
            s.scale_filter = tunables.filter;
            s.sharpness = tunables.sharpness;
            changed
        };
        if changed {
            bridge.notify_tunables_changed();
        }
    }

    fn trace_game_mode_surface(&self) {
        // A full snapshot every second: only with COSMIC_GAME_TRACE=trace.
        if !tracing::enabled!(target: GAMING_TARGET, tracing::Level::TRACE) {
            return;
        }
        let mut shell = self.common.shell.write();
        if !shell.game_mode.active
            || shell
                .game_mode
                .diagnostic_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        shell.game_mode.diagnostic_at = Some(Instant::now());
        let gm = &shell.game_mode;
        let Some(game) = gm.game_surface.as_ref() else {
            return;
        };
        let mapped_workspace = shell.workspaces().spaces().find(|ws| {
            ws.get_fullscreen_surfaces().any(|f| f.surface == *game)
                || ws.mapped().any(|mapped| mapped.active_window() == *game)
        });
        let active_workspace = gm
            .output
            .as_ref()
            .and_then(|output| shell.active_space(output));
        let seat = shell.seats.last_active();
        let pointer = seat.get_pointer();
        let pointer_focus = pointer.as_ref().and_then(|p| p.current_focus());
        let pointer_constraint = pointer.as_ref().and_then(|p| {
            let surface = pointer_focus.as_ref()?.wl_surface()?;
            smithay::wayland::pointer_constraints::with_pointer_constraint(
                &surface,
                p,
                |constraint| constraint.map(|constraint| constraint.is_active()),
            )
        });
        let mut surfaces = Vec::new();
        if let Some(root) = game.wl_surface() {
            with_surface_tree_downward(
                &root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, _, _| surfaces.push(surface.clone()),
                |_, _, _| true,
            );
        }
        let surfaces: Vec<_> = surfaces.into_iter().map(|surface| {
            let buffer = with_renderer_surface_state(&surface, |state| serde_json::json!({
                "attached": state.buffer().is_some(),
                "commit": format!("{:?}", state.current_commit()),
                "buffer_size": format!("{:?}", state.buffer_size()),
                "surface_size": format!("{:?}", state.surface_size()),
                "scale": state.buffer_scale(),
                "view": format!("{:?}", state.view()),
                "opaque_regions": format!("{:?}", state.opaque_regions()),
            }));
            with_states(&surface, |data| serde_json::json!({
                "id": surface.id().protocol_id(),
                "buffer": buffer,
                "primary_output": surface_primary_scanout_output(&surface, data).map(|o| o.name()),
                "frame_callbacks": data.cached_state.get::<SurfaceAttributes>().current().frame_callbacks.len(),
                "alpha": data.cached_state.get::<AlphaModifierSurfaceCachedState>().current().multiplier_f32().unwrap_or(1.0),
            }))
        }).collect();
        let snapshot = serde_json::json!({
            "app_id": gm.app_id,
            "pending_app_id": gm.pending_app_id,
            "class": game.app_id(),
            "pid": game.pid(),
            "x11_window": game.x11_window_id(),
            "alive": game.alive(),
            "mapped": shell.is_surface_mapped(game),
            "fullscreen": game.is_fullscreen(false),
            "pending_configures": game.pending_configure_count(),
            "input_grab": gm.input_grab.as_ref().map(|s| s.app_id()),
            "pointer_focus": pointer_focus.and_then(|f| f.toplevel(&shell)).map(|s| s.app_id()),
            "pointer_constraint_active": pointer_constraint,
            "cursor": format!("{:?}", seat.cursor_image_status()),
            "geometry": format!("{:?}", game.geometry()),
            "bbox": format!("{:?}", game.bbox()),
            "presentation": mapped_workspace.and_then(|ws| ws.get_fullscreen_surfaces().find(|f| f.surface == *game).map(|f| serde_json::json!({
                "geometry": format!("{:?}", ws.fullscreen_geometry_for(f)),
                "scale_to": format!("{:?}", f.scale_to),
                "mode": f.scale_mode.as_str(),
                "animating": f.is_animating(),
                "output_scale": ws.output().current_scale().fractional_scale(),
            }))),
            "overlay": gm.overlay_surface.as_ref().map(|s| serde_json::json!({
                "geometry": format!("{:?}", s.geometry()),
                "bbox": format!("{:?}", s.bbox()),
            })),
            "controlled_workspace": format!("{:?}", gm.workspace),
            "surface_workspace": mapped_workspace.map(|ws| format!("{:?}", ws.handle)),
            "active_workspace": active_workspace.map(|ws| format!("{:?}", ws.handle)),
            "surfaces": surfaces,
        });
        trace!(target: GAMING_TARGET, %snapshot, "game-mode surface diagnostic");
    }

    /// Fullscreen the app on an exclusive workspace, deferring until it maps.
    pub fn enter_game_mode(&mut self, app_id: u32) {
        self.enter_game_mode_by(app_id, Entry::Asked);
    }

    fn enter_game_mode_by(&mut self, app_id: u32, entry: Entry) {
        self.enter_game_mode_with(app_id, entry, None);
    }

    /// The game with `app_id` that a request for the app alone means, if it was made an ordinary
    /// window: it stays one. With whether one of its windows has the keyboard already.
    fn windowed_game(&self, app_id: u32) -> Option<(u32, bool)> {
        let shell = self.common.shell.read();
        let game = wanted_game(&shell, app_id, Entry::Asked);
        let (window, ..) = find_game_surface_where(&shell, app_id, |surface| {
            crate::shell::game_sessions::may_be_game(game, registered_game_pid(surface))
        })?;
        if !is_windowed(&window) || window.is_fullscreen(false) {
            return None;
        }
        let game = registered_game_pid(&window)?;
        let focused = focused_window(&shell);
        let in_front = focused.as_ref().and_then(registered_game_pid) == Some(game);
        Some((game, in_front))
    }

    /// The game of `window`, an ordinary one until now, fills the screen with it again.
    fn game_fills_again(&mut self, window: &CosmicSurface) {
        let Some(process) = registered_game_pid(window) else {
            return;
        };
        let app_id = app_id_of(window);
        let workspace = {
            let shell = self.common.shell.read();
            (shell.game_processes.iter())
                .find(|game| game.pid == process)
                .and_then(|game| game.workspace.clone())
                .or_else(|| shell.client_workspace(window))
        };
        info!(target: GAMING_TARGET, app_id, process, "the game fills the screen again, with game mode");
        self.with_game_session(
            |shell, focused| shell.route_game_session(workspace, focused, true, Some(app_id)),
            |state| {
                state.enter_game_mode_with(app_id, Entry::Game(process), Some(window));
                state.refresh_game_mode_state();
            },
        );
    }

    /// Enters game mode with `chosen` if the person, or the game after them, filled the screen
    /// with that window, else with the app's most likely one.
    fn enter_game_mode_with(&mut self, app_id: u32, entry: Entry, chosen: Option<&CosmicSurface>) {
        if !crate::shell::game_sessions::starts_session(app_id) {
            if !matches!(entry, Entry::Shown(_)) {
                self.show_launcher();
            }
            return;
        }
        let loop_handle = self.common.event_loop_handle.clone();
        // Preserve any client overlay assertion across a cross-app rebuild (the
        // GameMode literal below would otherwise reset it via `..Default`).
        // Quick access is the game's: when the session goes back to the launcher, as when
        // the game quits, it closes and its assertion goes with it.
        let ended = {
            let shell = self.common.shell.read();
            game_left_session(shell.game_mode.active, shell.game_mode.app_id, app_id)
                .then(|| session_quick_access(&shell))
        };
        if let Some(quick_access) = &ended {
            for window in quick_access {
                window.close();
            }
            self.common
                .shell
                .write()
                .game_mode
                .assert_overlay(false, false);
        }
        let (prev_overlay_asserted, prev_overlay_blocking, prev_overlay_keyboard) = {
            let gm = &self.common.shell.read().game_mode;
            (
                gm.overlay_asserted,
                gm.overlay_blocking,
                gm.overlay_keyboard,
            )
        };

        // Already active on this app id AND still tracking a LIVE, correctly-tagged
        // surface for it — clear any pending marker and return. The liveness check
        // is essential for a relaunch: a native-Wayland launcher (Grid) has no map
        // hook, so the old session's dead surface is only reaped on the throttled
        // refresh tick. Without it, a relaunch's Enter(769) races that tick, sees
        // the stale `active && app_id==769`, and returns WITHOUT fullscreening the
        // NEW window — leaving it a small un-configured window (black). Falling
        // through re-resolves via find_game_surface and re-fullscreens the current
        // window with a fresh output-size configure.
        //
        // The early return is ALSO conditional on the adopted surface still being
        // the best candidate. A game maps a loading banner before its real window,
        // so we can legitimately adopt the banner first; without this check the
        // early return would pin game mode to that banner for the rest of the
        // session (the real window maps later and would never be adopted, since the
        // banner stays alive and correctly tagged). Falling through re-resolves and
        // upgrades to the real window; once it IS the best, this early-returns again.
        let game = wanted_game(&self.common.shell.read(), app_id, entry);
        let is_wanted = |surface: &CosmicSurface| {
            chosen.is_none_or(|chosen| chosen == surface)
                && crate::shell::game_sessions::may_be_game(game, registered_game_pid(surface))
        };
        {
            let shell = self.common.shell.read();
            let current = shell.game_mode.game_surface.as_ref().filter(|s| {
                s.alive() && shell.is_surface_mapped(*s) && app_id_of(s) == app_id && is_wanted(s)
            });
            if shell.game_mode.active
                && shell.game_mode.app_id == Some(app_id)
                && let Some(current) = current
                && find_game_surface_where(&shell, app_id, is_wanted)
                    .is_none_or(|(best, ..)| &best == current)
            {
                let shown = registered_game_pid(current);
                drop(shell);
                debug!(target: GAMING_TARGET, app_id, "enter no-op: already active on the best-ranked surface for this app id");
                {
                    let gm = &mut self.common.shell.write().game_mode;
                    gm.is_chosen |= chosen.is_some();
                    if crate::shell::game_sessions::is_waited_for(gm.pending_game, shown) {
                        gm.pending_app_id = None;
                        gm.pending_game = None;
                    }
                }
                // Entering the active app again brings it back from the desktop.
                self.show_game_mode_workspace();
                if !matches!(entry, Entry::Shown(_)) {
                    self.show_game_after_realm_switch();
                }
                return;
            }
        }

        // Resolve the app's window anywhere: already fullscreen on its own
        // game-mode workspace, or a normal window on the desktop. Defer if it
        // isn't mapped yet (resolved later from the refresh tick / property hook).
        let resolved = find_game_surface_where(&self.common.shell.read(), app_id, is_wanted);
        let Some((game, source_ws, output, is_fullscreen)) = resolved else {
            if matches!(entry, Entry::Shown(_)) {
                return;
            }
            let waits_already = {
                let mut shell = self.common.shell.write();
                let gm = &mut shell.game_mode;
                let before = (gm.pending_app_id, gm.pending_game);
                // Asking again for a game that does not run never extends the wait.
                if gm.pending_app_id != Some(app_id) {
                    gm.asked_at = Some(Instant::now());
                    gm.pending_game = None;
                }
                gm.pending_app_id = Some(app_id);
                if let Entry::Game(process) = entry {
                    gm.pending_game = Some(process);
                }
                (gm.pending_app_id, gm.pending_game) == before
            };
            if waits_already {
                return;
            }
            info!(target: GAMING_TARGET, app_id, "game mode deferred: no window with this app id yet");
            // Look again once the wait is over, even if nothing else wakes the loop.
            let _ = self.common.event_loop_handle.insert_source(
                calloop::timer::Timer::from_duration(FIRST_WINDOW_WAIT),
                |_, _, state| {
                    state.refresh_game_mode_state();
                    calloop::timer::TimeoutAction::Drop
                },
            );
            return;
        };
        if let Entry::Shown(shown) = entry
            && (shown != source_ws || !is_fullscreen)
        {
            return;
        }
        note_shown(&game);
        // Remember client intent before compositor-owned fullscreen changes the X11 state.
        if let Some(window) = game.x11_surface() {
            client_fullscreen(window);
        }

        // Game mode owns a display, so a game must appear THERE regardless of where
        // its window happened to map. A window with no placement of its own lands on
        // the seat's active output (`map_window`), i.e. wherever the cursor is — so
        // launching a game while the cursor sits on another output would otherwise
        // drag game mode along with it. Adopt onto the output game mode already
        // owns, and treat the window as needing a move even if it managed to
        // fullscreen itself on the wrong one.
        let (output, is_fullscreen, relocate_fullscreen) = {
            let shell = self.common.shell.read();
            let session_output = (shell.game_mode.session_output.as_deref())
                .and_then(|name| shell.outputs().find(|o| o.name() == name).cloned());
            match adoption_output(
                shell.game_mode.active,
                app_id == LAUNCHER_APP_ID,
                shell.game_mode.output.clone(),
                session_output,
            ) {
                // A game placed on a stream output stays there; game mode comes to it.
                Some(current) if current != output && shell.stream_output_for(&game).is_none() => {
                    info!(
                        target: GAMING_TARGET,
                        app_id,
                        from = %output.name(),
                        to = %current.name(),
                        "app mapped on another output; moving it to the game-mode output"
                    );
                    (current, false, is_fullscreen)
                }
                _ => (output, is_fullscreen, false),
            }
        };

        // Each game gets a desktop of its own. One that fullscreened itself did so
        // on whatever desktop was showing, usually the launcher's, so it moves
        // like a windowed game does.
        let shared = is_fullscreen && app_id != LAUNCHER_APP_ID && {
            let shell = self.common.shell.read();
            let id_of = |window: &CosmicSurface| {
                if are_two_games(&game, window) {
                    0
                } else {
                    app_id_of(window)
                }
            };
            shell
                .workspaces()
                .space_for_handle(&source_ws)
                .is_some_and(|ws| {
                    desktop_is_shared(
                        app_id,
                        ws.get_fullscreen_surfaces()
                            .map(|f| id_of(&f.surface))
                            .chain(
                                ws.mapped()
                                    .flat_map(|m| m.windows().map(|(w, _)| id_of(&w))),
                            )
                            .chain(
                                (ws.minimized_windows.iter())
                                    .flat_map(|m| m.windows())
                                    .map(|w| id_of(&w)),
                            ),
                    )
                })
        };
        if shared {
            info!(target: GAMING_TARGET, app_id, "app fullscreened on a shared desktop");
        }
        let (is_fullscreen, relocate_fullscreen) = if shared {
            (false, true)
        } else {
            (is_fullscreen, relocate_fullscreen)
        };

        let seat = self.common.shell.read().seats.last_active().clone();
        // Record the normal-desktop workspace only on the first entry into game
        // mode, so a full exit can return there; app switches keep that origin.
        let first_entry = !self.common.shell.read().game_mode.active;
        let dbg_output = output.name();

        let focus_target = {
            let mut shell = self.common.shell.write();

            let home_workspace = if first_entry {
                let shown = shell.active_space(&output).map(|ws| ws.handle);
                // The launcher's own desktop is where its games go back to.
                if app_id == LAUNCHER_APP_ID {
                    shown
                } else {
                    shown.map(|shown| shell.desktop_before_game(&game, shown))
                }
            } else {
                shell.game_mode.home_workspace
            };

            let focus = if is_fullscreen {
                // Already fullscreen on its own workspace — switch to it with a
                // cross-fade (each game-mode workspace is a single fullscreen
                // surface, so this dissolves launcher<->game, no
                // slide).
                info!(target: GAMING_TARGET, app_id, "cross-fading to game-mode workspace");
                if let Some(idx) = shell.workspaces().idx_for_handle(&output, &source_ws) {
                    let _ = shell.activate(
                        &output,
                        idx,
                        WorkspaceDelta::new_crossfade(),
                        &mut self.common.workspace_state.update(),
                    );
                }
                Some(KeyboardFocusTarget::Fullscreen(game.clone()))
            } else {
                // A separate workspace keeps the desktop intact on exit. One
                // the app has to itself has nothing to keep: moving would
                // only leave it empty behind.
                let alone = shell
                    .workspaces()
                    .spaces_for_output(&output)
                    .find(|ws| ws.handle == source_ws)
                    .is_some_and(|ws| ws.len() == 1);
                let target = if alone {
                    Some(source_ws)
                } else {
                    // Never one with windows on it: game mode would hide them.
                    shell.free_desktop_for_game(&output).or_else(|| {
                        let mut state = self.common.workspace_state.update();
                        shell.add_desktop(&output, &mut state)
                    })
                };
                if relocate_fullscreen {
                    // It fullscreened itself on the output we are moving it AWAY
                    // from. A fullscreen surface is not a mapped element, so
                    // move_window cannot relocate it — drop fullscreen first and
                    // let the fullscreen_request below re-apply it on the target.
                    let _ = shell.unfullscreen_request(&game, &loop_handle);
                }
                if let Some(target) = target {
                    if target != source_ws {
                        info!(target: GAMING_TARGET, app_id, "moving app onto a clean game-mode workspace");
                        let _ = shell.move_window(
                            Some(&seat),
                            &game,
                            &source_ws,
                            &target,
                            false,
                            None,
                            &mut self.common.workspace_state.update(),
                            &loop_handle,
                        );
                    }
                    if let Some(idx) = shell.workspaces().idx_for_handle(&output, &target) {
                        let delta = WorkspaceDelta::new_crossfade();
                        let _ = shell.activate(
                            &output,
                            idx,
                            delta,
                            &mut self.common.workspace_state.update(),
                        );
                    }
                }
                shell.fullscreen_request(&game, output.clone(), &loop_handle)
            };

            let workspace = shell.active_space(&output).map(|ws| ws.handle);
            // Already on screen when the user switched to it themselves.
            let asked = !matches!(entry, Entry::Shown(_));
            if asked && let Some(ws) = shell.active_space_mut(&output) {
                for fullscreen in &mut ws.fullscreen_surfaces {
                    if fullscreen.surface == game {
                        fullscreen.animate_game_mode_entry(true);
                    }
                }
            }
            if app_id != LAUNCHER_APP_ID {
                let workspace = shell.game_mode.controller_workspace.clone();
                shell.close_asks.add_game(game.clone(), workspace, app_id);
            }
            let presentation = shell.game_mode.presentation.clone();
            if asked {
                presentation.begin(shell.theme().motion.game_crossfade);
            }
            shell.game_mode = GameMode {
                presentation,
                controller_pid: shell.game_mode.controller_pid,
                controller_workspace: shell.game_mode.controller_workspace.take(),
                baselayer_appids: std::mem::take(&mut shell.game_mode.baselayer_appids),
                session_id: match shell.game_mode.session_id {
                    0 => shell.game_sessions.next_id(),
                    id => id,
                },
                session_output: shell
                    .game_mode
                    .session_output
                    .take()
                    .or_else(|| Some(output.name())),
                workspace,
                active: true,
                app_id: Some(app_id),
                game_client: game.wl_surface().and_then(|s| s.client()).map(|c| c.id()),
                game_surface: Some(game),
                is_chosen: chosen.is_some(),
                output: Some(output),
                home_workspace,
                came_from: shell.game_mode.came_from,
                pending_app_id: None,
                overlay_asserted: prev_overlay_asserted,
                overlay_blocking: prev_overlay_blocking,
                overlay_keyboard: prev_overlay_keyboard,
                ..Default::default()
            };
            shell.refresh_game_scaling();
            set_shown_game(shell.game_mode.session_id, app_id);

            focus
        };

        // The single state write that flips game mode on and latches which
        // surface/output/workspace it targets — the anchor for diagnosing the grey
        // entrance slide (bug 1) and the stuck-frame-on-return (bug 3).
        info!(
            target: GAMING_TARGET,
            app_id,
            launcher = app_id == LAUNCHER_APP_ID,
            is_fullscreen,
            first_entry,
            output = %dbg_output,
            "game mode engaged: latched game surface"
        );

        // Give the game keyboard focus so it receives input immediately.
        if let Some(target) = focus_target {
            Shell::set_focus(self, Some(&target), &seat, None, true);
        }
    }

    /// If a deferred [`State::enter_game_mode`] is pending and a window resolving
    /// to that app id now exists, enter game mode for it. Called from the
    /// `map_window_notify` and `STEAM_GAME` property hooks (X11) and the refresh
    /// tick — the latter is what resolves a native-Wayland target like the launcher
    /// (which hits neither X11 hook), driven by its own map/commit activity.
    pub fn try_resolve_pending_game_mode(&mut self) {
        let pending = {
            let shell = self.common.shell.read();
            let gm = &shell.game_mode;
            let ended = match gm.pending_game {
                Some(game) => !runs(&shell.game_processes, game),
                // The one shown, whose next window is waited for.
                None => {
                    gm.missing_since.is_some()
                        && gm.pending_app_id == gm.app_id
                        && gm.game_surface.as_ref().and_then(registered_game_running) == Some(false)
                }
            };
            gm.pending_app_id.map(|app_id| (app_id, ended))
        };
        if let Some((app_id, ended)) = pending {
            if ended {
                let gm = &mut self.common.shell.write().game_mode;
                // The game shown goes on, or ends if it is the one. Without one, what the game
                // left running can still open its window until the wait is over.
                if gm.active {
                    gm.pending_app_id = None;
                    gm.pending_game = None;
                    return;
                }
            }
            let found = {
                let shell = self.common.shell.read();
                let gm = &shell.game_mode;
                let game = wanted_game(&shell, app_id, Entry::Asked);
                find_game_surface_where(&shell, app_id, |surface| {
                    let candidate = registered_game_pid(surface);
                    let is_shown = gm.active && gm.game_surface.as_ref() == Some(surface);
                    crate::shell::game_sessions::may_be_game(game, candidate)
                        && (!is_shown
                            || crate::shell::game_sessions::is_waited_for(
                                gm.pending_game,
                                candidate,
                            ))
                })
                .is_some()
            };
            if found {
                self.enter_game_mode(app_id);
                // Reconcile overlay_active + the D-Bus OverlayVisible mirror now,
                // matching the explicit Enter-command path (which refreshes after).
                self.refresh_overlay_visible();
            }
        }
    }

    /// Follow replacement windows without dropping exclusive workspace ownership.
    pub fn refresh_active_game_surface(&mut self) {
        let replacement = {
            let shell = self.common.shell.read();
            let gm = &shell.game_mode;
            if !gm.active || gm.pending_app_id.is_some() {
                return;
            }
            // With its process gone too no window of it comes: the next refresh ends the session.
            if shown_game_lost_its_window(&shell)
                && gm.game_surface.as_ref().and_then(registered_game_running) == Some(false)
            {
                return;
            }
            let shown = (gm.game_surface.as_ref())
                .filter(|game| game.alive() && shell.is_surface_mapped(*game));
            // The window a person took out of full screen gives way to none.
            if shown.is_some_and(is_windowed) {
                return;
            }
            // The one they filled the screen with gives way only to one that fills it too: game
            // mode draws no other.
            let chosen = shown.filter(|game| gm.is_chosen && !game.is_minimized());
            // Another game with the same app id maps its own window, not this one's.
            let current = gm.game_surface.as_ref().and_then(registered_game_pid);
            let may_replace = |surface: &CosmicSurface| {
                crate::shell::game_sessions::same_game(current, registered_game_pid(surface))
                    && chosen.is_none_or(|chosen| chosen == surface || surface.is_fullscreen(false))
            };
            gm.app_id.and_then(|app_id| {
                let (best, ..) = find_game_surface_where(&shell, app_id, may_replace)?;
                (gm.game_surface.as_ref() != Some(&best))
                    .then(|| (app_id, chosen.is_some().then_some(best)))
            })
        };
        if let Some((app_id, chosen)) = replacement {
            info!(target: GAMING_TARGET, app_id, "adopting the app's replacement window");
            self.enter_game_mode_with(app_id, Entry::Asked, chosen.as_ref());
            self.refresh_overlay_visible();
        }
    }

    /// The controller ends game mode and lets its game go on as an ordinary window.
    fn exit_game_mode_asked_for(&mut self) {
        if let Some(game) = &self.common.shell.read().game_mode.game_surface {
            note_windowed(game);
        }
        self.exit_game_mode();
        self.refresh_game_mode_state();
    }

    /// Fully leave game mode: un-fullscreen the current app (so its clean
    /// game-mode workspace empties and auto-reaps) and return to the normal
    /// desktop workspace we entered from. Nothing was minimized, so there is
    /// nothing to restore.
    pub fn exit_game_mode(&mut self) {
        self.leave_game_mode(false);
    }

    /// `in_place`: the game is a window already, and the person stays with it where it is.
    fn leave_game_mode(&mut self, in_place: bool) {
        let loop_handle = self.common.event_loop_handle.clone();
        let mut shell = self.common.shell.write();
        if !shell.game_mode.active {
            shell.game_mode.pending_app_id = None;
            shell.game_mode.pending_game = None;
            return;
        }

        // Read before the game's window leaves its desktop.
        let game_shown = !in_place
            && (shell.game_mode.output.as_ref())
                .is_some_and(|output| shell.game_session_shown(&shell.game_mode, output));

        // Quick access belongs to the session, so it closes with it.
        for window in &session_quick_access(&shell) {
            window.close();
        }
        let mut game_mode = std::mem::take(&mut shell.game_mode);
        set_shown_game(game_mode.session_id, 0);
        shell.game_mode.session_id = game_mode.session_id;
        shell.game_mode.session_output = game_mode.session_output.take();
        // Learned once per client and per root-window change, so the next game
        // still needs them.
        shell.game_mode.controller_pid = game_mode.controller_pid;
        shell.game_mode.controller_workspace = game_mode.controller_workspace.take();
        shell.game_mode.baselayer_appids = std::mem::take(&mut game_mode.baselayer_appids);
        // Un-fullscreen the game so its now-empty game-mode workspace auto-reaps.
        let dbg_game_app_id = game_mode.game_surface.as_ref().map(app_id_of);
        if let Some(game) = &game_mode.game_surface {
            let _ = shell.unfullscreen_request(game, &loop_handle);
        }

        // Exit must never strand anyone on the game's desktop, which goes with the game, nor bring
        // another game on screen.
        let games = shell.game_desktops();
        let target = game_mode.output.clone().and_then(|output| {
            let desktops: Vec<_> = shell
                .workspaces()
                .spaces_for_output(&output)
                .filter(|desktop| games.iter().all(|(game, _)| *game != desktop.handle))
                .map(|desktop| (desktop.handle, desktop.is_empty()))
                .collect();
            let idx = crate::shell::desktop_after_game(
                game_shown,
                &desktops,
                game_mode.home_workspace,
                game_mode.came_from,
            )?;
            let idx = shell
                .workspaces()
                .idx_for_handle(&output, &desktops[idx].0)?;
            Some((output, idx))
        });
        if let Some((output, idx)) = target {
            let dbg_target_output = output.name();
            let _ = shell.activate(
                &output,
                idx,
                WorkspaceDelta::new_shortcut(),
                &mut self.common.workspace_state.update(),
            );
            drop(shell);
            // Bug 3: if the launcher/desktop doesn't take over here, the paused
            // game's last frame stays the scanned-out primary. Correlate this with
            // the KMS "primary-plane surface changed" trace on the same output.
            info!(
                target: GAMING_TARGET,
                game_app_id = ?dbg_game_app_id,
                target_output = %dbg_target_output,
                target_idx = idx,
                "exited game mode: returned to desktop/launcher workspace"
            );
        } else if !game_shown {
            info!(target: GAMING_TARGET, game_app_id = ?dbg_game_app_id, "exited game mode: its screen stays as it is");
        } else {
            drop(shell);
            warn!(
                target: GAMING_TARGET,
                game_app_id = ?dbg_game_app_id,
                "exited game mode: NO target workspace resolved (stranded on game-mode workspace)"
            );
        }
    }

    /// Super+Tab: switch between game mode and the desktop without leaving game mode. The
    /// app stays fullscreen on its own workspace.
    pub fn toggle_game_mode_desktop(&mut self) {
        let mut shell = self.common.shell.write();
        let (Some(output), Some(_)) = (shell.game_mode.output.clone(), shell.game_mode.workspace)
        else {
            return;
        };
        if !shell.game_mode_on_screen(&output) {
            drop(shell);
            self.show_game_mode_workspace();
            return;
        }

        let desktop = {
            let mut state = self.common.workspace_state.update();
            shell.desktop_beside_games(&output, &mut state)
        };
        let Some(idx) = desktop else {
            warn!(target: GAMING_TARGET, "no desktop workspace to switch to from game mode");
            return;
        };
        let _ = shell.activate(
            &output,
            idx,
            WorkspaceDelta::new_shortcut(),
            &mut self.common.workspace_state.update(),
        );
        info!(target: GAMING_TARGET, "switched from game mode to the desktop");
    }

    /// Quick access stands over the game on screen. Once the game leaves the screen, as when
    /// Play comes forward over it, the session's quick access closes and its assertion goes.
    /// When it comes back, what that screen's desktop called up goes as for a click on the game.
    fn follow_game_on_screen(&mut self) {
        let quick_access = {
            let mut shell = self.common.shell.write();
            let output = shell.game_mode.output.clone();
            let shown = (output.as_ref())
                .is_some_and(|output| shell.game_session_shown(&shell.game_mode, output));
            let change = shell.game_mode.screen_changed(shown);
            match (change, output) {
                (Some(true), Some(output)) => {
                    let launcher = Launcher::of(&shell, &shell.game_mode);
                    drop(shell);
                    self.dismiss_desktop_layers(&output, &launcher);
                    return;
                }
                (Some(false), _) => session_quick_access(&shell),
                _ => return,
            }
        };
        if quick_access.is_empty() {
            return;
        }
        info!(target: GAMING_TARGET, "the game left the screen; quick access closes");
        for window in &quick_access {
            window.close();
        }
        self.common
            .shell
            .write()
            .game_mode
            .assert_overlay(false, false);
        self.refresh_overlay_visible();
    }

    /// Whether process `pid` draws the launcher of the live game session, asked of the
    /// clients connected now.
    fn is_launcher_process(&self, pid: u32) -> bool {
        let launcher = {
            let shell = self.common.shell.read();
            Launcher::of(&shell, &shell.game_mode)
        };
        if let Some(client) = &launcher.window {
            return client
                .get_credentials(&self.common.display_handle)
                .is_ok_and(|credentials| u32::try_from(credentials.pid) == Ok(pid));
        }
        let handle = self.common.display_handle.backend_handle();
        let mut clients = Vec::new();
        handle.with_all_clients(|id| clients.push(id));
        clients.into_iter().any(|id| {
            handle.get_client_data(id).is_ok_and(|data| {
                data.downcast_ref::<crate::state::ClientState>()
                    .is_some_and(|state| state.pid == Some(pid) && launcher.without_window(state))
            })
        })
    }

    /// Dismisses the layers on `output` armed to go on a click elsewhere, as the desktop
    /// launcher is: holding the keyboard, it stayed drawn over the game. Play's own stay.
    fn dismiss_desktop_layers(&mut self, output: &Output, launcher: &Launcher) {
        use crate::wayland::protocols::layer_surface_dismiss::LayerSurfaceDismissControllerData;
        let to_dismiss: Vec<_> = (self.common.dismiss_controller_registry.get_all())
            .into_iter()
            .filter(|controller| {
                let Some(data) = controller.data::<LayerSurfaceDismissControllerData>() else {
                    return false;
                };
                let Ok(surface) = data.surface.upgrade() else {
                    return false;
                };
                let on_output = smithay::desktop::layer_map_for_output(output)
                    .layer_for_surface(&surface, smithay::desktop::WindowSurfaceType::TOPLEVEL)
                    .is_some();
                let from_launcher = (surface.client()).is_some_and(|client| launcher.is(&client));
                dismissed_when_game_returns(*data.armed.lock().unwrap(), on_output, from_launcher)
            })
            .collect();
        if !to_dismiss.is_empty() {
            info!(target: GAMING_TARGET, count = to_dismiss.len(), "the game is back on screen; the desktop's popovers go");
            crate::wayland::protocols::layer_surface_dismiss::fire_dismiss(to_dismiss);
        }
    }

    /// Brings the game-mode workspace back on screen and focuses its app, if the
    /// user had switched to the desktop.
    /// Play's launcher has no session: asking for it drops a game still waiting for its
    /// window, or takes the game off screen as a desktop switch would. On another screen, Play
    /// comes forward there and the game stays. The game keeps its session.
    fn show_launcher(&mut self) {
        if !self.common.shell.read().game_mode.active {
            self.exit_game_mode();
            return;
        }
        let (seat, launcher) = {
            let mut shell = self.common.shell.write();
            let gm = &mut shell.game_mode;
            if gm.pending_app_id != gm.app_id || gm.pending_game.take().is_some() {
                gm.pending_app_id = None;
                gm.pending_game = None;
            }
            let (Some(output), Some(game_ws)) = (gm.output.clone(), gm.workspace) else {
                return;
            };
            if !shell.game_session_shown(&shell.game_mode, &output) {
                return;
            }
            let launcher =
                find_game_surface(&shell, LAUNCHER_APP_ID).filter(|(_, ws, ..)| *ws != game_ws);
            let (on, desktop) =
                launcher_destination(&output, launcher.as_ref().map(|(_, ws, on, _)| (on, *ws)));
            let target = desktop
                .and_then(|ws| shell.workspaces().idx_for_handle(&on, &ws))
                .or_else(|| {
                    let mut state = self.common.workspace_state.update();
                    shell.desktop_beside_games(&on, &mut state)
                });
            let Some(idx) = target else {
                return;
            };
            let _ = shell.activate(
                &on,
                idx,
                WorkspaceDelta::new_shortcut(),
                &mut self.common.workspace_state.update(),
            );
            if on == output {
                info!(target: GAMING_TARGET, "launcher asked for; the game leaves the screen");
            } else {
                info!(target: GAMING_TARGET, "launcher asked for on its own screen; the game stays");
            }
            let launcher = launcher
                .and_then(|(surface, ..)| shell.element_for_surface(&surface).cloned())
                .map(KeyboardFocusTarget::Element);
            (shell.seats.last_active().clone(), launcher)
        };
        if let Some(target) = launcher {
            Shell::set_focus(self, Some(&target), &seat, None, true);
        }
    }

    fn show_game_mode_workspace(&mut self) {
        let (seat, game) = {
            let mut shell = self.common.shell.write();
            let gm = &shell.game_mode;
            let (Some(output), Some(ws), Some(game)) =
                (gm.output.clone(), gm.workspace, gm.game_surface.clone())
            else {
                return;
            };
            if !gm.active || shell.game_mode_on_screen(&output) {
                return;
            }
            let Some(idx) = shell.workspaces().idx_for_handle(&output, &ws) else {
                return;
            };
            let _ = shell.activate(
                &output,
                idx,
                WorkspaceDelta::new_shortcut(),
                &mut self.common.workspace_state.update(),
            );
            (shell.seats.last_active().clone(), game)
        };
        Shell::set_focus(
            self,
            Some(&KeyboardFocusTarget::Fullscreen(game)),
            &seat,
            None,
            true,
        );
        info!(target: GAMING_TARGET, "switched from the desktop back to game mode");
    }

    /// An Enter can arrive before the switch to the game's workspace lands, as when a launcher
    /// in another workspace switches there and asks for the game: show it once it does.
    fn show_game_after_realm_switch(&mut self) {
        let mut shell = self.common.shell.write();
        let (id, Some(ws)) = (shell.game_mode.session_id, shell.game_mode.workspace) else {
            return;
        };
        if shell.game_mode.active && shell.show_after_realm_switch(AwaitedGame::Session(id), &ws) {
            info!(target: GAMING_TARGET, id, "game shown once its workspace is on screen");
        }
    }

    /// Bring the game registered with `process` to the front, in game mode. One the person made an
    /// ordinary window stays one, and comes as with a press in the taskbar. Whether it has a window.
    pub fn show_game(&mut self, process: u32) -> bool {
        let (window, session, workspace, windowed) = {
            let shell = self.common.shell.read();
            let windows = (shell.every_window().map(|(window, _)| window))
                .filter(|window| registered_game_pid(window) == Some(process))
                .filter(|window| !window.has_parent());
            let Some(window) = windows.max_by_key(base_candidate_rank) else {
                debug!(target: GAMING_TARGET, process, "no window of the game to show");
                return false;
            };
            let session = running_game_rows(&shell)
                .into_iter()
                .find(|(game, ..)| *game == process)
                .map_or(0, |(_, _, session, ..)| session);
            let game = (shell.game_processes.iter()).find(|game| game.pid == process);
            let windowed = game.is_some_and(|game| game.windowed.load(Ordering::Relaxed));
            let workspace = (game.and_then(|game| game.workspace.clone()))
                .or_else(|| shell.client_workspace(&window));
            (window, session, workspace, windowed)
        };
        info!(target: GAMING_TARGET, process, session, "showing the game asked for");
        if session != 0 {
            self.with_game_session(
                |shell, _| shell.game_session_by_id(session),
                |state| {
                    state.show_game_mode_workspace();
                    state.show_game_after_realm_switch();
                },
            );
            return true;
        }
        let comes_later = {
            let mut shell = self.common.shell.write();
            let desktop = shell.desktop_of(&window);
            desktop.is_some_and(|desktop| {
                shell.show_after_realm_switch(AwaitedGame::Process(process), &desktop)
            })
        };
        if comes_later {
            info!(target: GAMING_TARGET, process, "game shown once its workspace is on screen");
            return true;
        }
        let dh = self.common.display_handle.clone();
        ToplevelManagementHandler::unminimize(self, &dh, &window);
        if windowed && !window.is_fullscreen(false) {
            ToplevelManagementHandler::activate(self, &dh, &window, None);
            return true;
        }
        let app_id = app_id_of(&window);
        self.with_game_session(
            move |shell, focused| shell.route_game_session(workspace, focused, true, Some(app_id)),
            move |state| {
                state.enter_game_mode_by(app_id, Entry::Game(process));
                state.refresh_game_mode_state();
            },
        );
        true
    }

    /// Bring game session `id`'s desktop on screen, now that its workspace is.
    pub fn show_game_session(&mut self, id: u32) {
        self.with_game_session(
            |shell, _| shell.game_session_by_id(id),
            |state| state.show_game_mode_workspace(),
        );
    }

    /// Follow the user to another game-mode app's desktop, picked from a
    /// workspace switcher rather than asked for by the controller, so that
    /// app is the one game mode reports and gives input to.
    pub fn follow_shown_desktop(&mut self) {
        let Some((app_id, shown)) = shown_desktop_app(&self.common.shell.read()) else {
            return;
        };
        // Another session's game is that session's to show.
        if (self.common.shell.read().game_sessions.parked.iter())
            .any(|parked| parked.mode.active && parked.mode.workspace == Some(shown))
        {
            return;
        }
        info!(target: GAMING_TARGET, app_id, "switched to the app's desktop; game mode follows");
        self.enter_game_mode_by(app_id, Entry::Shown(shown));
        self.refresh_overlay_visible();
    }

    /// Super+Esc: kill the running game, even behind the launcher, or the launcher when no
    /// game runs. Game mode then moves on as it does when any app exits.
    pub fn force_quit_game_mode_app(&mut self) {
        let surface = {
            let shell = self.common.shell.read();
            let Some(output) = shell.game_mode.output.clone() else {
                return;
            };
            if !shell.game_mode_on_screen(&output) {
                return;
            }
            let game = shell
                .workspaces()
                .spaces_for_output(&output)
                .flat_map(|ws| ws.get_fullscreen_surfaces())
                .map(|f| f.surface.clone())
                .find(is_game_surface)
                .or_else(|| any_game_surface(&shell));
            let Some(surface) = game.or_else(|| shell.game_mode.game_surface.clone()) else {
                return;
            };
            surface
        };

        // An X11 window's client is Xwayland, so its pid comes from `_NET_WM_PID`.
        let pid = match surface.x11_surface() {
            Some(window) => window.pid(),
            None => surface
                .wl_surface()
                .and_then(|wl| self.common.display_handle.get_client(wl.id()).ok())
                .and_then(|client| client.get_credentials(&self.common.display_handle).ok())
                .and_then(|creds| u32::try_from(creds.pid).ok()),
        };
        let app_id = app_id_of(&surface);
        match pid.filter(|&pid| pid > 1 && pid != std::process::id()) {
            Some(pid) => {
                info!(target: GAMING_TARGET, pid, app_id, "force quitting the game-mode app");
                // SAFETY: kill(2) takes no pointers.
                if unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) } != 0 {
                    warn!(target: GAMING_TARGET, pid, error = %std::io::Error::last_os_error(), "force quit failed");
                }
            }
            None => {
                warn!(target: GAMING_TARGET, app_id, "force quit: no pid for the game-mode app")
            }
        }
        self.common.game_mode_bridge.notify_app_force_quit(app_id);
    }

    /// Recompute whether a gaming overlay is up over the game — a real
    /// `STEAM_OVERLAY`/`GAMESCOPE_EXTERNAL_OVERLAY` window or a client
    /// `SetOverlay(true)` assertion. Updates the render-path flag
    /// (`game_mode.overlay_active`, which drops the tearing/scanout fast path so
    /// the overlay composites) and the D-Bus `OverlayVisible`/`FocusChanged`.
    pub fn refresh_overlay_visible(&mut self) {
        let bridge = self.common.game_mode_bridge.clone();
        let (overlay_active, dbg_asserted, dbg_window_present, dbg_surface_app_id, parked, busy) = {
            let mut shell = self.common.shell.write();
            let (parked, busy) = (shell.game_sessions.parked_tick, shell.game_sessions.busy);
            let asserted = shell.game_mode.overlay_asserted;
            let window_present = overlay_window_present(&shell);
            let active = shell.game_mode.overlay_up(window_present);
            shell.game_mode.overlay_active = active;
            // Resolve the surface the OverlaySurface render path composites over
            // the game — ONLY for the D-Bus-asserted (Wayland launcher) overlay.
            // A real X11 STEAM_OVERLAY/GAMESCOPE_EXTERNAL_OVERLAY window composites
            // via its own override-redirect render path, so don't stack a launcher
            // for it (that would wrongly show Grid over the game on Shift+Tab).
            // Never the launcher's own window: what it shows over a game is on overlay layers.
            let is_overlay_window = |w: &CosmicSurface| w.is_overlay();
            let find = |wanted: &dyn Fn(&CosmicSurface) -> bool| {
                shell.workspaces().spaces().find_map(|ws| {
                    // Normal mapped windows first, then fullscreen surfaces: when
                    // game mode has latched the launcher it is FULLSCREEN, so it
                    // lives in `fullscreen_surfaces`, not `mapped()` — scanning
                    // only `mapped()` here is why the QAM resolved to None.
                    ws.mapped()
                        .flat_map(|m| m.windows().map(|(s, _)| s))
                        .find(|w| wanted(w))
                        .or_else(|| {
                            ws.get_fullscreen_surfaces()
                                .map(|f| f.surface.clone())
                                .find(|w| wanted(w))
                        })
                })
            };
            // The quick-access menu's own window while it is open, else an X11 overlay
            // window; nothing when the menu is a layer surface.
            let surface = (active && asserted && !launcher_has_overlay_layer(&shell))
                .then(|| {
                    find(&|w| is_session_quick_access(&shell, w))
                        .or_else(|| find(&is_overlay_window))
                })
                .flatten();
            let surface_app_id = surface.as_ref().map(app_id_of);
            if surface != shell.game_mode.overlay_surface {
                shell.game_mode.overlay_shown_at_commit = surface.as_ref().and_then(surface_commit);
            }
            if let Some((qam, output)) = surface
                .as_ref()
                .filter(|w| is_session_quick_access(&shell, w))
                .zip(shell.game_mode.output.clone())
            {
                shell.fit_quick_access(qam, &output);
            }
            shell.game_mode.overlay_surface = surface;
            (
                active,
                asserted,
                window_present,
                surface_app_id,
                parked,
                busy,
            )
        };
        // The X server, `OverlayVisible` and the input grab follow the live session only.
        // A parked session is refreshed on the same tick, and publishing its state would
        // flip them every tick.
        if parked {
            return;
        }
        // The overlay takes X input focus, but the game must stay the active X window, or an
        // exclusive-fullscreen game takes itself as deactivated and minimizes.
        let game = overlay_active
            .then(|| {
                let shell = self.common.shell.read();
                shell
                    .game_mode
                    .game_surface
                    .as_ref()?
                    .x11_surface()
                    .cloned()
            })
            .flatten();
        // On the game's own server; every other one is left to its focus.
        for xstate in self.common.xwayland_states_mut() {
            let Some(xwm) = xstate.xwm.as_mut() else {
                continue;
            };
            let id = xwm.id();
            let game = game.as_ref().filter(|game| game.xwm_id() == Some(id));
            if let Err(err) = xwm.set_active_window_override(game) {
                warn!(target: GAMING_TARGET, ?err, "failed to keep the game the active X window");
            }
        }
        // Mid-request the session may not be the focused one: `with_game_session`
        // publishes the focused one's after.
        let changed = published_overlay(overlay_active, parked, busy).is_some_and(|visible| {
            let mut s = bridge.shared().lock().unwrap();
            let changed = s.overlay_visible != visible;
            s.overlay_visible = visible;
            changed
        });
        if changed {
            // Edge-triggered (only when overlay_active flips) so it's info-safe on
            // release builds. BUG-2 signature: asserted=true with surface_app_id=None
            // means the QAM was requested but no launcher/overlay window resolved to
            // composite over the game (overlay_active gates dropping direct scanout;
            // overlay_surface is what the OverlaySurface render stage stacks on top).
            debug!(
                target: GAMING_TARGET,
                overlay_active,
                asserted = dbg_asserted,
                window_present = dbg_window_present,
                surface_app_id = ?dbg_surface_app_id,
                "overlay visibility changed"
            );
            bridge.notify_focus_changed();
        }
        // The input grab follows the overlay onto the quick-access window, which
        // maps after the launcher has already asserted a blocking overlay.
        // So does a blocking overlay whose surface resolves late.
        let regrab = {
            let gm = &self.common.shell.read().game_mode;
            match (&gm.input_grab, &gm.overlay_surface) {
                (grab, Some(overlay)) if gm.overlay_blocking && !gm.overlay_keyboard => {
                    grab.as_ref() != Some(overlay)
                }
                (Some(grab), Some(overlay)) => grab != overlay && is_quick_access_window(overlay),
                _ => false,
            }
        };
        if regrab {
            self.grab_overlay_input();
        }
    }

    /// Grant or release the per-window input grab from `window`'s
    /// `STEAM_INPUT_FOCUS` (non-zero = grab). Only redirects seat focus — never
    /// changes fullscreen/minimize, so the scanout/VRR fast path stays engaged.
    /// Override-redirect overlays (which can't be element-focused) are left to
    /// grab input themselves; this is a no-op for them.
    pub fn update_game_mode_input_grab(&mut self, x11: &X11Surface) {
        if !self.common.shell.read().game_mode.active {
            return;
        }
        // Resolve the CANONICAL mapped surface for this X11 window (stable Window
        // id — building a fresh `CosmicSurface::from` would never compare equal).
        // `None` for override-redirect windows: they aren't in the workspace and
        // self-grab via X, so there is nothing for the compositor to do.
        let canonical = {
            let shell = self.common.shell.read();
            shell
                .element_for_x11_window(crate::shell::X11Key::of(x11))
                .map(|m| m.active_window())
        };
        let Some(window) = canonical else { return };
        if x11.steam_input_focus().is_some_and(|v| v != 0) {
            self.set_game_mode_input_grab(Some(window));
        } else if self.common.shell.read().game_mode.input_grab.as_ref() == Some(&window) {
            self.set_game_mode_input_grab(None);
        }
    }

    /// Release any active input grab (restore focus to the game). Called on exit
    /// and when the grab window goes away.
    pub fn release_game_mode_input_grab(&mut self) {
        if self.common.shell.read().game_mode.input_grab.is_some() {
            self.set_game_mode_input_grab(None);
        }
    }

    /// Best-effort input grab for the native QAM (`SetOverlay(blocking)`): route
    /// focus to a present overlay window. The launcher's pieces over a game are layer
    /// surfaces that ask for the keyboard themselves.
    fn grab_overlay_input(&mut self) {
        if !self.common.shell.read().game_mode.active {
            return;
        }
        let target = {
            let shell = self.common.shell.read();
            shell.game_mode.overlay_surface.clone().or_else(|| {
                shell
                    .workspaces()
                    .spaces()
                    .flat_map(|ws| ws.mapped())
                    .flat_map(|m| m.windows().map(|(s, _)| s))
                    .find(CosmicSurface::is_overlay)
            })
        };
        if let Some(window) = target {
            self.set_game_mode_input_grab(Some(window));
        }
    }

    /// Redirect seat keyboard focus to `target` over the game (or back to the
    /// game when `None`), tracking it in `game_mode.input_grab`. Only records a
    /// grab for a window the compositor can actually focus — override-redirect
    /// overlays self-grab via X and are left untouched (no grab recorded), so the
    /// stale-grab tick never thrashes them.
    fn set_game_mode_input_grab(&mut self, target: Option<CosmicSurface>) {
        let seat = self.common.shell.read().seats.last_active().clone();
        // (store, do_focus, focus_arg): `do_focus=false` means leave focus alone
        // (an override-redirect grab); `focus_arg=None` with `do_focus=true` means
        // let normal focus management re-derive a target.
        let (store, do_focus, focus_arg): (
            Option<CosmicSurface>,
            bool,
            Option<KeyboardFocusTarget>,
        ) = {
            let shell = self.common.shell.read();
            match &target {
                Some(window) => match focus_target_for(&shell, window) {
                    Some(f) => (target.clone(), true, Some(f)),
                    None => (None, false, None),
                },
                None => (
                    None,
                    true,
                    shell
                        .game_mode
                        .game_surface
                        .clone()
                        .map(KeyboardFocusTarget::Fullscreen),
                ),
            }
        };
        self.common.shell.write().game_mode.input_grab = store;
        if do_focus {
            Shell::set_focus(self, focus_arg.as_ref(), &seat, None, true);
        }
    }
}

/// App id for a surface: its `STEAM_GAME` atom if tagged (games carry their own),
/// else the launcher id if its Wayland `app_id` is a known launcher (see
/// [`LAUNCHER_APP_IDS`] — the launcher is native Wayland and can't carry the X11
/// atom), else 0.
pub fn app_id_of(surface: &CosmicSurface) -> u32 {
    if let Some(appid) = surface.steam_appid() {
        return appid;
    }
    if let Some(tag) = surface.user_data().get::<RegisteredGameTag>()
        && let Some(process) = tag.0.lock().unwrap().upgrade()
    {
        return process.app_id;
    }
    if is_big_picture(surface.is_steam_client(), surface.fixed_size()) {
        return LAUNCHER_APP_ID;
    }
    if is_launcher_window(surface) {
        return LAUNCHER_APP_ID;
    }
    0
}

/// Whether a window marked as the Steam client is Big Picture, the base-layer launcher.
/// Steam's updater carries the same mark at a fixed size.
fn is_big_picture(steam_client: bool, fixed_size: Option<Size<i32, Logical>>) -> bool {
    steam_client && fixed_size.is_none()
}

/// Whether a window of workspace `window` may be game mode's, its controller running in
/// `controller`. A side in no workspace, or a session without them, leaves it open.
pub fn same_workspace(window: Option<&str>, controller: Option<&str>) -> bool {
    match (window, controller) {
        (Some(window), Some(controller)) => window == controller,
        _ => true,
    }
}

fn is_game_surface(surface: &CosmicSurface) -> bool {
    surface.alive() && is_game_window(surface)
}

/// Whether `surface` carries a game's id, not the launcher's.
pub fn is_game_window(surface: &CosmicSurface) -> bool {
    !matches!(app_id_of(surface), 0 | LAUNCHER_APP_ID)
}

/// Whether game mode may scale `surface` to the output. The launcher shows 1:1; a
/// window held to a fixed size scales with its popups as one group (`shell::game_group`).
pub fn scales_to_output(surface: &CosmicSurface) -> bool {
    app_id_of(surface) != LAUNCHER_APP_ID
}

/// Whether game mode may configure `surface` to a render size. A fixed-size window keeps
/// its size: it would stretch its own chrome and leave its content where it was.
fn takes_render_size(surface: &CosmicSurface) -> bool {
    scales_to_output(surface) && surface.fixed_size().is_none()
}

/// The game game mode shows (0 for none), for decoration checks that run without the shell.
/// The app each game session shows, by session id.
static SHOWN_GAMES: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

fn set_shown_game(session: u32, app_id: u32) {
    let mut shown = SHOWN_GAMES.lock().unwrap();
    shown.retain(|(id, _)| *id != session);
    if app_id != 0 {
        shown.push((session, app_id));
    }
}

/// Whether `surface` is a window of a game that game mode is showing.
pub fn shows_game(surface: &CosmicSurface) -> bool {
    let shown = SHOWN_GAMES.lock().unwrap();
    if shown.iter().all(|(_, app_id)| *app_id == LAUNCHER_APP_ID) {
        return false;
    }
    let app_id = app_id_of(surface);
    app_id != LAUNCHER_APP_ID && shown.iter().any(|(_, shown)| *shown == app_id)
}

/// The launcher of one game session: the client of its window or, with that window closed, one
/// the workspace registry tagged as the launcher in the session's own workspace. Of a boxed
/// app's surfaces, only its overlay-layer ones are drawn over a game.
#[derive(Debug, Clone, Default)]
pub struct Launcher {
    window: Option<smithay::reexports::wayland_server::Client>,
    /// The workspace of the session's game, while it runs one.
    workspace: Option<String>,
}

impl Launcher {
    pub fn of(shell: &Shell, session: &crate::shell::GameMode) -> Self {
        let workspace = (session.active && session.app_id != Some(LAUNCHER_APP_ID))
            .then(|| session.controller_workspace.clone())
            .flatten();
        let window = launcher_client(shell).filter(|client| {
            let own = client.get_data::<crate::state::ClientState>();
            may_be_launcher_of(
                own.and_then(|state| state.workspace.as_deref()),
                workspace.as_deref(),
            )
        });
        Self { window, workspace }
    }

    pub fn is(&self, client: &smithay::reexports::wayland_server::Client) -> bool {
        match &self.window {
            Some(launcher) => launcher == client,
            None => client
                .get_data::<crate::state::ClientState>()
                .is_some_and(|state| self.without_window(state)),
        }
    }

    /// Whether `client`, a connected one, is the launcher with its window closed.
    fn without_window(&self, client: &crate::state::ClientState) -> bool {
        self.window.is_none()
            && client.security_context.as_ref().is_some_and(|context| {
                launcher_by_tag(
                    Some((context.sandbox_engine.as_deref(), context.app_id.as_deref())),
                    context.instance_id.as_deref(),
                    client.workspace.as_deref(),
                    self.workspace.as_deref(),
                )
            })
            && (client.peer.as_ref()).is_some_and(crate::workspace_tag::still_runs)
    }
}

/// Whether a launcher window's client in `workspace` can be the launcher of the game in
/// `session_workspace`: each workspace runs its own. Unknown on either side, it can.
fn may_be_launcher_of(workspace: Option<&str>, session_workspace: Option<&str>) -> bool {
    workspace.is_none() || session_workspace.is_none() || workspace == session_workspace
}

/// The rule behind [`Launcher::without_window`]. With no window to go by, an untagged client
/// is not the launcher, and a side in no workspace matches nothing. `instance`, the unit the
/// client was started in, has to be the scope of that app's own start.
fn launcher_by_tag(
    sandbox: Option<(Option<&str>, Option<&str>)>,
    instance: Option<&str>,
    workspace: Option<&str>,
    session_workspace: Option<&str>,
) -> bool {
    launcher_sandbox_allowed(sandbox)
        && started_as_itself(sandbox.and_then(|(_, tag)| tag), instance)
        && workspace.is_some()
        && workspace == session_workspace
}

/// The client of the launcher's window, looked for among its own windows only: another app's
/// window by that name neither is it nor stands in its way.
fn launcher_client(shell: &Shell) -> Option<smithay::reexports::wayland_server::Client> {
    let own = |window: &CosmicSurface| launcher_client_of(window).is_some();
    let (launcher, ..) = find_game_surface_where(shell, LAUNCHER_APP_ID, own)?;
    launcher_client_of(&launcher)
}

/// Whether the launcher has quick settings up on a layer surface of its own,
/// hidden or sliding included. The layer stage draws that over the game, so
/// there is no window of the launcher's to stack there.
fn launcher_has_overlay_layer(shell: &Shell) -> bool {
    let Some(output) = shell.game_mode.output.as_ref() else {
        return false;
    };
    let launcher = Launcher::of(shell, &shell.game_mode);
    smithay::desktop::layer_map_for_output(output)
        .layers_on(smithay::wayland::shell::wlr_layer::Layer::Overlay)
        .any(|layer| {
            (layer.wl_surface().client()).is_some_and(|client| launcher.is(&client))
                // Quick settings take the keyboard; a recording indicator never does.
                && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::None
        })
}

/// Whether `surface` is still on game mode's desktop in a realm that is not
/// showing. Switching away from that Kora workspace puts its windows away with
/// it; game mode stays on them and is back on screen when the realm is.
fn parked_in_realm(shell: &Shell, surface: &CosmicSurface) -> bool {
    shell.game_mode.workspace.is_some_and(|handle| {
        shell.workspaces().space_for_handle(&handle).is_none()
            && shell
                .space_for_handle_any_realm(&handle)
                .is_some_and(|ws| ws.get_fullscreen_surfaces().any(|f| &f.surface == surface))
    })
}

/// Whether a desktop holding windows of these app ids is not `app_id`'s own:
/// any window of another app, the launcher included, makes it shared. The
/// app's own dialogs and helpers carry its id and do not.
fn desktop_is_shared(app_id: u32, windows: impl IntoIterator<Item = u32>) -> bool {
    windows.into_iter().any(|window| window != app_id)
}

/// How an app comes to be the one game mode shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    /// The controller asked for it.
    Asked,
    /// This registered process, which just started or is asked for.
    Game(u32),
    /// The user already switched to its desktop, this one.
    Shown(WorkspaceHandle),
}

/// The game-mode app the user switched to, and its desktop, when that is not
/// the one game mode shows. Only within game mode's own Kora workspace.
fn shown_desktop_app(shell: &Shell) -> Option<(u32, WorkspaceHandle)> {
    let gm = &shell.game_mode;
    if !gm.active || gm.pending_app_id.is_some() {
        return None;
    }
    let own = gm.workspace?;
    shell.workspaces().space_for_handle(&own)?;
    let shown = shell.active_space(gm.output.as_ref()?)?;
    if shown.handle == own {
        return None;
    }
    let app_id = followed_app(
        gm.app_id,
        shown
            .get_fullscreen_surfaces()
            .filter(|f| f.surface.alive())
            .map(|f| {
                let other =
                    (gm.game_surface.as_ref()).is_some_and(|game| are_two_games(game, &f.surface));
                (app_id_of(&f.surface), other)
            }),
    )?;
    Some((app_id, shown.handle))
}

/// Which of a desktop's fullscreen apps game mode should follow to: the first
/// game, unless it is already the one shown. The launcher's desktop is any desktop.
/// Each app comes with whether it is another game than the one shown, whatever its id.
fn followed_app(
    shown_app_id: Option<u32>,
    fullscreen: impl IntoIterator<Item = (u32, bool)>,
) -> Option<u32> {
    fullscreen
        .into_iter()
        .find(|&(app_id, _)| crate::shell::game_sessions::starts_session(app_id) && app_id != 0)
        .filter(|&(app_id, other)| other || Some(app_id) != shown_app_id)
        .map(|(app_id, _)| app_id)
}

/// The window with the keyboard.
fn focused_window(shell: &Shell) -> Option<CosmicSurface> {
    let keyboard = shell.seats.last_active().get_keyboard()?;
    match keyboard.current_focus()? {
        // A fullscreen game's focus target is `Fullscreen`, which `focused_element` can't resolve.
        KeyboardFocusTarget::Fullscreen(surface) => Some(surface),
        KeyboardFocusTarget::Element(mapped) => Some(mapped.active_window()),
        _ => None,
    }
}

/// Which registered game with `app_id` is asked for: several can share the id.
fn wanted_game(shell: &Shell, app_id: u32, entry: Entry) -> Option<u32> {
    let gm = &shell.game_mode;
    match entry {
        Entry::Game(process) => Some(process),
        Entry::Shown(desktop) => last_used_game(shell, desktop, app_id),
        Entry::Asked if gm.pending_app_id == Some(app_id) && gm.pending_game.is_some() => {
            gm.pending_game
        }
        // One that has just started goes first. Else the one shown stays: a request for another
        // names its process.
        Entry::Asked if gm.active && gm.app_id == Some(app_id) => {
            let current = gm.game_surface.as_ref().and_then(registered_game_pid);
            unseen_game(shell, app_id).or(current)
        }
        Entry::Asked => None,
    }
}

/// Whether the window that game mode showed last is closed.
fn shown_game_lost_its_window(shell: &Shell) -> bool {
    shell
        .game_mode
        .game_surface
        .as_ref()
        .is_some_and(|surface| {
            !surface.alive()
                || !(shell.is_surface_mapped(surface) || parked_in_realm(shell, surface))
        })
}

/// The game with `app_id` started last that has a window and that game mode has not shown.
fn unseen_game(shell: &Shell, app_id: u32) -> Option<u32> {
    (shell.game_processes.iter().rev())
        .filter(|process| process.app_id == app_id && !process.shown.load(Ordering::Relaxed))
        .map(|process| process.pid)
        .find(|&pid| {
            find_game_surface_where(shell, app_id, |surface| {
                registered_game_pid(surface) == Some(pid)
            })
            .is_some()
        })
}

/// The registered process of the game with `app_id` the person was in last on `desktop`.
fn last_used_game(shell: &Shell, desktop: WorkspaceHandle, app_id: u32) -> Option<u32> {
    let desktop = shell.workspaces().space_for_handle(&desktop)?;
    let stack = desktop.focus_stack.get(shell.seats.last_active());
    let game = stack
        .iter()
        .map(|target| match target {
            FocusTarget::Fullscreen(surface) => surface.clone(),
            FocusTarget::Window(mapped) => mapped.active_window(),
        })
        .find(|surface| app_id_of(surface) == app_id)?;
    registered_game_pid(&game)
}

/// A live game window anywhere, including one minimized or left behind the launcher.
fn any_game_surface(shell: &Shell) -> Option<CosmicSurface> {
    shell.workspaces().spaces().find_map(|ws| {
        ws.get_fullscreen_surfaces()
            .map(|f| f.surface.clone())
            .chain(ws.mapped().map(|m| m.active_window()))
            .chain(ws.minimized_windows.iter().flat_map(|m| m.windows()))
            .find(is_game_surface)
    })
}

/// Find the mapped window tagged with `app_id` (`STEAM_GAME`), searching every
/// workspace on every output. Returns the window, the output it currently lives
/// on, and its co-workspace peers (everything else on that workspace, to be
/// minimized). `None` if no mapped window carries that app id yet.
/// Locate the window carrying `app_id` anywhere, returning it with its workspace
/// handle, output, and whether it is ALREADY fullscreen (i.e. already in game mode
/// on that workspace) rather than a normal window on the desktop. Matches on
/// `app_id_of` (not the raw `STEAM_GAME` atom) so the native-Wayland launcher —
/// which can't carry the atom and is recognized by its Wayland `app_id` (see
/// `LAUNCHER_APP_IDS`) — resolves too.
fn find_game_surface(
    shell: &Shell,
    app_id: u32,
) -> Option<(CosmicSurface, WorkspaceHandle, Output, bool)> {
    find_game_surface_where(shell, app_id, |_| true)
}

fn find_game_surface_where(
    shell: &Shell,
    app_id: u32,
    also: impl Fn(&CosmicSurface) -> bool,
) -> Option<(CosmicSurface, WorkspaceHandle, Output, bool)> {
    let candidate = |surface: &CosmicSurface| {
        use smithay::xwayland::xwm::WmWindowType;
        surface.alive()
            && also(surface)
            && !shell.another_sessions_game(surface)
            && !surface.is_useless()
            && app_id_of(surface) == app_id
            && shell.in_game_mode_workspace(surface)
            && !matches!(
                surface.window_type(),
                Some(
                    WmWindowType::Splash
                        | WmWindowType::DropdownMenu
                        | WmWindowType::PopupMenu
                        | WmWindowType::Menu
                        | WmWindowType::Tooltip
                        | WmWindowType::Combo
                        | WmWindowType::Notification
                        | WmWindowType::Dnd
                )
            )
    };
    // 0 is `app_id_of`'s "unknown" sentinel (any untagged, non-launcher window),
    // never a valid game-mode target. Guard against it so an accidental
    // `enter_game(0)` can't fullscreen an arbitrary window.
    if app_id == 0 {
        return None;
    }
    // A launching game spawns MANY windows all carrying its STEAM_GAME id (1x1
    // IME/input helpers, a loading banner/splash, then the real game window, which
    // maps LATE). Collect every LIVE match and take the best-ranked one; skipping
    // dead surfaces means a just-closed transient is never re-adopted.
    let mut candidates: Vec<(CosmicSurface, WorkspaceHandle, Output, bool)> = Vec::new();
    for ws in shell.workspaces().spaces() {
        for f in ws.get_fullscreen_surfaces() {
            if candidate(&f.surface) {
                candidates.push((f.surface.clone(), ws.handle, ws.output().clone(), true));
            }
        }
        for mapped in ws.mapped() {
            let surface = mapped.active_window();
            if candidate(&surface) {
                candidates.push((surface, ws.handle, ws.output().clone(), false));
            }
        }
    }
    // Ascending sort, then pop the max = best candidate.
    candidates.sort_by_key(|(surface, _, _, is_fullscreen)| {
        (base_candidate_rank(surface), *is_fullscreen)
    });
    candidates.pop()
}

/// The windows that belong WITH the adopted game — its own dialogs, EULA /
/// launcher windows and in-prefix login/browser windows — and may therefore
/// render above it under strict control.
///
/// Membership is an ALLOWLIST rooted at `base`, which is what keeps strict
/// control intact: a window unrelated to the adopted game (notably a Proton game
/// that raw-fullscreens itself before playserve tags it) matches none of these
/// and stays invisible.
///
///   * same `STEAM_GAME` id — playserve tags every window in the app's reaper pid
///     tree, so a game's dialogs and its in-prefix CEF login window already carry
///     the game's id;
///   * same pid — only same-process windows may composite over the game;
///   * `WM_TRANSIENT_FOR` pointing at the base.
///
/// 1x1/zero-area stubs are excluded: games map those as IME/input helpers and
/// offscreen login stubs, and they must never be presented.
///
/// Whether `surface` belongs with the game adopted as `base`.
///
/// The single source of truth for controlled-set membership: the render path
/// (via `resolve_game_children`) and the focus path (`Shell::game_mode_hides`)
/// must agree, or a window renders without being focusable — or worse, takes the
/// keyboard while invisible. Evaluated directly against `base` so it is also
/// correct for a window that just mapped, before the refresh tick has rebuilt
/// `GameMode::children`.
pub fn is_game_child(base: &CosmicSurface, app_id: u32, surface: &CosmicSurface) -> bool {
    if surface == base || !surface.alive() || surface.is_useless() {
        return false;
    }
    let base_pid = base.pid();
    let base_window = base.x11_key();
    (app_id_of(surface) == app_id && !are_two_games(base, surface))
        || (base_pid.is_some() && surface.pid() == base_pid)
        || (base_window.is_some() && surface.transient_for() == base_window)
}

/// Whether a window on the game's desktop draws over the game. The game's own windows always do.
/// An app opened over the launcher does until the launcher is focused after it, as a click on
/// it or a request to bring it forward does; one carried onto the desktop and never focused
/// there stays behind. Positions count back from the latest focus on that desktop.
fn draws_over_game(
    own: bool,
    opened_over_launcher: bool,
    launcher_at: Option<usize>,
    window_at: Option<usize>,
) -> bool {
    own || opened_over_launcher
        && match (launcher_at, window_at) {
            (None, _) => true,
            (Some(launcher), window) => window.is_some_and(|window| window < launcher),
        }
}

fn resolve_game_children(shell: &Shell, base: &CosmicSurface, app_id: u32) -> Vec<CosmicSurface> {
    let Some(ws) = shell
        .workspaces()
        .spaces()
        .find(|ws| ws.get_fullscreen_surfaces().any(|f| &f.surface == base))
    else {
        return Vec::new();
    };
    let stack = ws.focus_stack.get(shell.seats.last_active());
    let focused_at = |surface: &CosmicSurface| {
        stack.iter().position(|target| match target {
            FocusTarget::Fullscreen(fullscreen) => fullscreen == surface,
            FocusTarget::Window(mapped) => mapped.windows().any(|(window, _)| &window == surface),
        })
    };
    let launcher_at = focused_at(base);
    let mut children: Vec<CosmicSurface> = ws
        .mapped()
        .map(|mapped| mapped.active_window())
        .filter(|surface| {
            draws_over_game(
                is_game_child(base, app_id, surface),
                shell.shows_over_launcher(surface),
                launcher_at,
                focused_at(surface),
            )
        })
        .collect();
    // Apply the session manager's base-layer priority: a window whose app id
    // appears EARLIER in the list stacks above one that appears later, which is
    // how a custom webview is put over a still-running game without focusing it.
    // Windows the list doesn't mention keep their existing relative order behind
    // the ones it does (stable sort, unlisted sorts last).
    let priority = |surface: &CosmicSurface| {
        let id = app_id_of(surface);
        shell
            .game_mode
            .baselayer_appids
            .iter()
            .position(|listed| *listed == id)
            .unwrap_or(usize::MAX)
    };
    if !shell.game_mode.baselayer_appids.is_empty() {
        children.sort_by_key(priority);
    }
    children
}

/// How suitable `surface` is to be game mode's fullscreen base, ordered so that
/// GREATER is better: prefer a real toplevel over a menu/splash artifact, and
/// among equals prefer the one with the most committed content.
///
/// This is what keeps a game's loading banner from being adopted (and then
/// fullscreened) in place of the real game window that maps a moment later.
pub fn base_candidate_rank(surface: &CosmicSurface) -> (u8, u8, i64) {
    use smithay::desktop::space::SpaceElement as _;

    let substantial = u8::from(!surface.is_useless());
    let real_toplevel = u8::from(!surface.maybe_a_dropdown());
    let size = surface.bbox().size;
    let area = i64::from(size.w.max(0)) * i64::from(size.h.max(0));
    (substantial, real_toplevel, area)
}

/// Whether any `STEAM_OVERLAY`/`GAMESCOPE_EXTERNAL_OVERLAY` window is currently
/// mapped — a normal toplevel or an override-redirect window (the Steam overlay
/// is typically override-redirect).
fn overlay_window_present(shell: &Shell) -> bool {
    shell
        .workspaces()
        .spaces()
        .any(|ws| ws.mapped().any(|m| m.active_window().is_overlay()))
        || shell.override_redirect_windows.iter().any(|s| {
            shell.x11_in_active_workspace(s)
                && (s.steam_overlay().is_some_and(|v| v != 0)
                    || s.external_overlay().is_some_and(|v| v != 0))
        })
}

/// The commit `surface`'s current buffer came from, if it has one.
pub(crate) fn surface_commit(
    surface: &CosmicSurface,
) -> Option<smithay::backend::renderer::utils::CommitCounter> {
    let surface = surface.wl_surface()?;
    with_renderer_surface_state(&surface, |state| state.current_commit())
}

/// The keyboard-focus target for `window` if it is a mapped element. Returns
/// `None` for override-redirect windows (which grab input themselves and can't
/// be element-focused).
pub(crate) fn focus_target_for(
    shell: &Shell,
    window: &CosmicSurface,
) -> Option<KeyboardFocusTarget> {
    if shell.workspaces().spaces().any(|ws| {
        ws.get_fullscreen_surfaces()
            .any(|fullscreen| &fullscreen.surface == window)
    }) {
        return Some(KeyboardFocusTarget::Fullscreen(window.clone()));
    }
    shell
        .workspaces()
        .spaces()
        .flat_map(|ws| ws.mapped())
        .find(|m| m.windows().any(|(s, _)| s == *window))
        .map(|m| KeyboardFocusTarget::from(m.clone()))
}

/// `FocusedAppId`: the focused window's app id, 0 when untagged. Only while game mode is on
/// screen does a focus that resolves to nothing (the VT in the background) mean its app.
fn reported_focus(focused: u32, on_screen: bool, shown: u32) -> u32 {
    if on_screen && focused == 0 {
        shown
    } else {
        focused
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_belongs_to_the_nearest_registered_process() {
        let launcher = std::process::id();
        let mut child = (std::process::Command::new("sleep").arg("60").spawn()).unwrap();
        let game = child.id();
        let register = |pid: u32| {
            let process = rustix::process::Pid::from_raw(pid as i32).unwrap();
            let flags = rustix::process::PidfdFlags::empty();
            Arc::new(RegisteredGameProcess {
                app_id: 2,
                pid,
                pidfd: Arc::new(rustix::process::pidfd_open(process, flags).unwrap()),
                workspace: None,
                shown: AtomicBool::default(),
                windowed: AtomicBool::default(),
            })
        };
        let found = |processes: &[_], pid| nearest_registered(processes, pid).map(|p| p.pid);
        // A game started by a registered launcher, and the launcher's own window.
        let both = [register(launcher), register(game)];
        let game_only = [both[1].clone()];
        assert_eq!(found(&both, game), Some(game));
        assert_eq!(found(&both, launcher), Some(launcher));
        assert_eq!(found(&game_only, launcher), None);
        // The launcher registered again after the game.
        assert_eq!(found(&[both[1].clone(), both[0].clone()], game), Some(game));
        assert_eq!(found(&both[..1], game), Some(launcher));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found(&game_only, game), None);
    }
    use crate::state::ClientState;
    use smithay::{
        reexports::{
            calloop::EventLoop,
            wayland_server::{Client, Display},
        },
        wayland::security_context::SecurityContext,
    };
    use std::os::unix::net::UnixStream;

    // Play on the external screen launched it while the pointer rested on the internal one.
    #[test]
    fn a_first_game_is_adopted_on_its_sessions_output() {
        assert_eq!(
            adoption_output(false, false, None, Some("HDMI-A-1")),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn a_running_session_adopts_on_the_output_it_owns() {
        assert_eq!(
            adoption_output(true, false, Some("HDMI-A-1"), Some("eDP-1")),
            Some("HDMI-A-1")
        );
    }

    #[test]
    fn the_launcher_entering_first_stays_on_its_own_output() {
        assert_eq!(adoption_output(false, true, None, Some("eDP-1")), None);
    }

    #[test]
    fn only_the_launcher_app_may_draw_over_a_game_from_a_workspace() {
        use crate::display_grants::{AGENT_ENGINE, APP_ENGINE};
        // The desktop session's own launcher, outside any box.
        assert!(launcher_sandbox_allowed(None));
        assert!(launcher_sandbox_allowed(Some((
            Some(APP_ENGINE),
            Some("inc.kora.grid")
        ))));
        assert!(launcher_sandbox_allowed(Some((
            Some(APP_ENGINE),
            Some("inc.kora.grid.desktop")
        ))));
        // Another app naming its windows after the launcher's is still another app.
        assert!(!launcher_sandbox_allowed(Some((
            Some(APP_ENGINE),
            Some("org.example.Notes")
        ))));
        assert!(!launcher_sandbox_allowed(Some((
            Some(AGENT_ENGINE),
            Some("inc.kora.grid")
        ))));
        assert!(!launcher_sandbox_allowed(Some((
            Some("org.example.Sandbox"),
            Some("inc.kora.grid")
        ))));
        assert!(!launcher_sandbox_allowed(Some((Some(APP_ENGINE), None))));
    }

    /// Clients connected to a display, for as long as it lives.
    struct Clients {
        display: Display<State>,
        event_loop: EventLoop<'static, State>,
        sockets: Vec<UnixStream>,
    }

    impl Clients {
        fn connect(&mut self, context: Option<SecurityContext>, workspace: &str) -> Client {
            let (server, socket) = UnixStream::pair().unwrap();
            self.sockets.push(socket);
            let state = ClientState {
                pid: None,
                peer: crate::workspace_tag::peer_pidfd(&server),
                compositor_client_state: Default::default(),
                advertised_drm_node: None,
                evlh: self.event_loop.handle(),
                evls: self.event_loop.get_signal(),
                security_context: context,
                workspace: Some(workspace.into()),
                on_machine: false,
                launched_app: None,
                socket: Default::default(),
            };
            (self.display.handle())
                .insert_client(server, Arc::new(state))
                .unwrap()
        }

        /// A client boxed as `app_id`, started in the unit `instance`.
        fn boxed(
            &mut self,
            creator: &Client,
            app_id: &str,
            instance: Option<&str>,
            workspace: &str,
        ) -> Client {
            let context = SecurityContext {
                sandbox_engine: Some(crate::display_grants::APP_ENGINE.into()),
                app_id: Some(app_id.into()),
                instance_id: instance.map(Into::into),
                creator_client_id: creator.id(),
            };
            self.connect(Some(context), workspace)
        }
    }

    /// Its window closed while the game went on, and its menu stayed behind the game.
    #[test]
    fn the_launcher_shows_over_its_game_with_its_window_closed() {
        let mut clients = Clients {
            display: Display::new().unwrap(),
            event_loop: EventLoop::try_new().unwrap(),
            sockets: Vec::new(),
        };
        let untagged = clients.connect(None, "work");
        let start = Some("app-kora-inc.kora.grid-1a2b.scope");
        let launcher = clients.boxed(&untagged, "inc.kora.grid", start, "work");
        let restarted = clients.boxed(&untagged, "inc.kora.grid", start, "work");
        let elsewhere = clients.boxed(&untagged, "inc.kora.grid", start, "home");
        let notes = Some("app-kora-org.example.Notes-1a2b.scope");
        let other_app = clients.boxed(&untagged, "org.example.Notes", notes, "work");
        let mut game = |unit| clients.boxed(&untagged, "inc.kora.grid", unit, "work");
        let games = [
            game(Some("play-game-3.scope")),
            game(Some("play-game-install-3.scope")),
            game(Some("play-game-stream-0a1b.scope")),
            game(None),
        ];

        let closed = Launcher {
            window: None,
            workspace: Some("work".into()),
        };
        assert!(closed.is(&launcher));
        assert!(closed.is(&restarted), "two of them are both the launcher");
        for client in [&elsewhere, &other_app, &untagged]
            .into_iter()
            .chain(&games)
        {
            assert!(!closed.is(client));
        }

        // Whose windows can be the launcher's; an untagged client is one outside any box.
        for client in [&launcher, &elsewhere, &untagged] {
            assert!(client_may_be_launcher(client));
        }
        for client in games.iter().chain([&other_app]) {
            assert!(!client_may_be_launcher(client));
        }

        // Whose window it opens itself, asked for the launcher that runs as process 7.
        assert!(is_launchers_own(&launcher, 7));
        for client in games.iter().chain([&other_app, &untagged]) {
            assert!(!is_launchers_own(client, 7));
        }

        // Xwayland's client, behind every X11 window, carries no app's state.
        let (_socket, server) = UnixStream::pair().unwrap();
        let x11 = (clients.display.handle())
            .insert_client(server, Arc::new(()))
            .unwrap();
        assert!(!client_may_be_launcher(&x11));

        // With its window open, only that window's client is.
        let open = Launcher {
            window: Some(launcher.clone()),
            ..closed
        };
        assert!(open.is(&launcher));
        assert!(!open.is(&restarted));

        // No game is up.
        assert!(!Launcher::default().is(&launcher));
    }

    #[test]
    fn another_workspace_s_launcher_window_is_not_this_game_s() {
        assert!(may_be_launcher_of(Some("work"), Some("work")));
        assert!(!may_be_launcher_of(Some("home"), Some("work")));
        // Outside workspaces there is one launcher.
        assert!(may_be_launcher_of(None, Some("work")));
        assert!(may_be_launcher_of(Some("home"), None));
    }

    #[test]
    fn a_closed_launcher_is_told_by_the_registry_s_tag_in_the_game_s_workspace() {
        use crate::display_grants::{AGENT_ENGINE, APP_ENGINE};
        let tag = Some((Some(APP_ENGINE), Some("inc.kora.grid")));
        let start = Some("app-kora-inc.kora.grid-1a2b.scope");
        assert!(launcher_by_tag(tag, start, Some("work"), Some("work")));
        assert!(!launcher_by_tag(tag, start, Some("home"), Some("work")));
        assert!(!launcher_by_tag(tag, start, None, Some("work")));
        assert!(!launcher_by_tag(tag, start, Some("work"), None));
        assert!(!launcher_by_tag(tag, start, None, None));
        for unit in [
            None,
            Some(""),
            Some("play-game-3.scope"),
            Some("kora-launch-42"),
            Some("app-kora-org.example.Notes-1a2b.scope"),
        ] {
            assert!(
                !launcher_by_tag(tag, unit, Some("work"), Some("work")),
                "{unit:?}"
            );
        }
        for other in [
            None,
            Some((None, None)),
            Some((Some(APP_ENGINE), None)),
            Some((Some(APP_ENGINE), Some("org.example.Notes"))),
            Some((Some(AGENT_ENGINE), Some("inc.kora.grid"))),
            Some((Some("org.example.Sandbox"), Some("inc.kora.grid"))),
        ] {
            assert!(
                !launcher_by_tag(other, start, Some("work"), Some("work")),
                "{other:?}"
            );
        }
    }

    #[test]
    fn a_launcher_is_shown_while_its_output_shows_its_desktop() {
        let row = |workspace: Option<&str>, on_output| {
            launcher_row(workspace.map(Into::into), "eDP-1".into(), 1, on_output)
        };
        assert_eq!(
            row(Some("w1"), Some(1)),
            ("w1".into(), "eDP-1".into(), true)
        );
        assert_eq!(
            row(Some("w1"), Some(2)),
            ("w1".into(), "eDP-1".into(), false)
        );
        assert_eq!(row(None, Some(1)), (String::new(), "eDP-1".into(), true));
        assert_eq!(row(None, None), (String::new(), "eDP-1".into(), false));
    }

    #[test]
    fn another_apps_quick_access_window_is_not_drawn_over_the_game() {
        let (launcher, notes) = (1, 2);
        assert!(quick_access_from_launcher(
            Some(&launcher),
            Some(&launcher),
            true
        ));
        // Another app in the session's workspace naming its window as quick access.
        assert!(!quick_access_from_launcher(
            Some(&notes),
            Some(&launcher),
            true
        ));
        // A boxed app posing as the launcher is no launcher, so nobody's menu is drawn.
        assert!(!quick_access_from_launcher(Some(&notes), None, true));
        assert!(!quick_access_from_launcher::<i32>(None, None, true));
        // The launcher's client, but the window is from another workspace's session.
        assert!(!quick_access_from_launcher(
            Some(&launcher),
            Some(&launcher),
            false
        ));
    }

    fn output_at(mode: (i32, i32), scale: f64) -> Output {
        let output = Output::new(
            "qam-test".into(),
            smithay::output::PhysicalProperties {
                size: (300, 200).into(),
                subpixel: smithay::output::Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: String::new(),
            },
        );
        let mode = smithay::output::Mode {
            size: mode.into(),
            refresh: 60_000,
        };
        output.change_current_state(
            Some(mode),
            None,
            Some(smithay::output::Scale::Fractional(scale)),
            Some((0, 0).into()),
        );
        output
    }

    #[test]
    fn quick_access_takes_the_full_height_of_its_output() {
        let full_hd = output_at((1920, 1080), 1.0);
        assert_eq!(quick_access_size(640, &full_hd), Size::from((640, 1080)));
        // The laptop's panel at 150%: 1600 physical rows are 1067 logical ones.
        let laptop = output_at((2560, 1600), 1.5);
        assert_eq!(quick_access_size(720, &laptop), Size::from((720, 1067)));
    }

    #[test]
    fn quick_access_maps_at_the_right_edge_of_its_output() {
        // Over Play's own window it is an ordinary window: not centred, not letterboxed.
        let laptop = output_at((1280, 720), 1.0);
        assert_eq!(quick_access_position(530, &laptop), Point::from((750, 0)));
        let scaled = output_at((2560, 1600), 1.5);
        assert_eq!(quick_access_position(720, &scaled), Point::from((987, 0)));
        // Wider than the output: pinned to its left edge, never off it.
        assert_eq!(quick_access_position(2000, &laptop), Point::from((0, 0)));
    }

    #[test]
    fn overlay_visible_holds_while_parked_sessions_refresh() {
        // One refresh tick with quick access open over the live game and a launcher
        // session parked: the parked one refreshes first, then the live one.
        let mut published = false;
        let mut flips = 0;
        for _ in 0..10 {
            for (overlay_active, parked_tick, busy) in [(false, true, true), (true, false, false)] {
                if let Some(visible) = published_overlay(overlay_active, parked_tick, busy) {
                    flips += usize::from(visible != published);
                    published = visible;
                }
            }
        }
        assert!(published);
        assert_eq!(flips, 1);
        // A request swapped another session in leaves it to the publish that follows.
        assert_eq!(published_overlay(false, false, true), None);
    }

    #[test]
    fn quick_access_closes_when_the_game_leaves_the_session() {
        let game = 2;
        // The game quit, or the person went Home: the launcher is back.
        assert!(game_left_session(true, Some(game), LAUNCHER_APP_ID));
        // The launcher alone, a game following another, or no session: nothing to close.
        assert!(!game_left_session(
            true,
            Some(LAUNCHER_APP_ID),
            LAUNCHER_APP_ID
        ));
        assert!(!game_left_session(true, Some(game), 3));
        assert!(!game_left_session(true, Some(game), game));
        assert!(!game_left_session(false, Some(game), LAUNCHER_APP_ID));
        assert!(!game_left_session(true, None, LAUNCHER_APP_ID));
    }

    #[test]
    fn tearing_comes_back_once_quick_access_closes() {
        let mut gm = crate::shell::GameMode {
            active: true,
            ..Default::default()
        };
        assert!(gm.tears(true));
        gm.assert_overlay(true, true);
        gm.overlay_active = gm.overlay_up(false);
        assert!(gm.overlay_active && gm.overlay_blocking);
        assert!(!gm.tears(true));
        gm.assert_overlay(false, true);
        gm.overlay_active = gm.overlay_up(false);
        assert!(!gm.overlay_active && !gm.overlay_blocking);
        assert!(gm.tears(true));
        // Tearing the person turned off stays off.
        assert!(!gm.tears(false));
    }

    #[test]
    fn quick_access_closes_once_the_game_leaves_the_screen() {
        let mut gm = crate::shell::GameMode {
            active: true,
            ..Default::default()
        };
        // The game comes up, and quick access opens over it.
        assert_eq!(gm.screen_changed(false), None);
        assert_eq!(gm.screen_changed(true), Some(true));
        assert_eq!(gm.screen_changed(true), None);
        // Play comes forward over the game, which keeps its session: once.
        assert_eq!(gm.screen_changed(false), Some(false));
        assert_eq!(gm.screen_changed(false), None);
        // Back to the game: quick access over Play's Home stays, the desktop's popovers go.
        assert_eq!(gm.screen_changed(true), Some(true));
        // A session started anew has shown nothing yet.
        assert_eq!(
            crate::shell::GameMode::default().screen_changed(false),
            None
        );
    }

    /// Spotlight, opened on the game's screen while another desktop showed there, stayed over
    /// the game once its desktop came back. Play's own and other screens' layers stay.
    #[test]
    fn the_desktop_launcher_goes_when_the_game_comes_back() {
        assert!(super::dismissed_when_game_returns(true, true, false));
        assert!(
            !super::dismissed_when_game_returns(true, true, true),
            "Play's own"
        );
        assert!(
            !super::dismissed_when_game_returns(true, false, false),
            "another screen"
        );
        assert!(
            !super::dismissed_when_game_returns(false, true, false),
            "a docked bar"
        );
    }

    #[test]
    fn a_click_on_the_launcher_puts_it_over_the_apps_carried_onto_its_desktop() {
        // Apps carried in by the switch, never focused there; the launcher then asked forward.
        assert!(!draws_over_game(false, true, Some(0), None));
        // An app focused, then the launcher clicked.
        assert!(!draws_over_game(false, true, Some(0), Some(1)));
    }

    #[test]
    fn an_app_opened_over_the_launcher_draws_over_it_while_it_is_the_later_focus() {
        assert!(draws_over_game(false, true, Some(1), Some(0)));
        assert!(
            draws_over_game(false, true, None, None),
            "the launcher never focused"
        );
    }

    #[test]
    fn the_game_s_own_windows_draw_over_it_whatever_was_focused() {
        assert!(draws_over_game(true, false, Some(0), None));
        assert!(draws_over_game(true, false, Some(0), Some(3)));
        assert!(
            !draws_over_game(false, false, None, Some(0)),
            "an unrelated window"
        );
    }

    #[test]
    fn an_x11_class_never_names_the_launcher() {
        for id in LAUNCHER_APP_IDS {
            assert!(names_launcher(false, id));
            assert!(names_launcher(false, &id.to_uppercase()));
            assert!(!names_launcher(true, id), "{id}");
        }
        assert!(!names_launcher(false, "org.example.Notes"));
    }

    #[test]
    fn steam_s_fixed_size_updater_is_not_big_picture() {
        assert!(is_big_picture(true, None));
        assert!(!is_big_picture(true, Some((267, 86).into())), "the updater");
        assert!(!is_big_picture(false, None), "any other window");
    }

    #[test]
    fn a_window_of_another_workspace_is_never_game_mode_s() {
        assert!(!same_workspace(Some("default"), Some("gameframe")));
        assert!(same_workspace(Some("gameframe"), Some("gameframe")));
        assert!(same_workspace(None, Some("gameframe")), "a machine window");
        assert!(
            same_workspace(Some("default"), None),
            "a controller in none"
        );
    }

    #[test]
    fn a_game_shares_a_desktop_with_any_other_app() {
        assert!(
            !desktop_is_shared(105_600, [105_600, 105_600]),
            "its own dialogs"
        );
        assert!(
            desktop_is_shared(105_600, [LAUNCHER_APP_ID, 105_600]),
            "the launcher's"
        );
        assert!(
            desktop_is_shared(105_600, [0, 105_600]),
            "an untagged window"
        );
        assert!(!desktop_is_shared(105_600, []), "alone");
    }

    #[test]
    fn game_mode_follows_to_another_app_s_desktop_only() {
        let follows = |shown, desktop: &[u32]| {
            followed_app(Some(shown), desktop.iter().map(|&app_id| (app_id, false)))
        };
        assert_eq!(
            follows(105_600, &[LAUNCHER_APP_ID]),
            None,
            "the launcher's, from a game"
        );
        assert_eq!(
            follows(LAUNCHER_APP_ID, &[105_600]),
            Some(105_600),
            "a game's, from the launcher"
        );
        assert_eq!(
            follows(105_600, &[0, LAUNCHER_APP_ID, 2_000]),
            Some(2_000),
            "past an untagged window and the launcher"
        );
        assert_eq!(follows(105_600, &[105_600]), None, "the same app");
        assert_eq!(follows(105_600, &[0]), None, "a desktop app's");
        assert_eq!(follows(105_600, &[]), None, "an empty desktop");
        assert_eq!(
            followed_app(Some(2), [(0, false), (2, true)]),
            Some(2),
            "another game with the same id"
        );
    }

    #[test]
    fn a_pidfd_names_its_process_until_it_exits() {
        assert_eq!(
            pid_in_fdinfo("pos:\t0\nflags:\t02000002\nPid:\t4242\n"),
            Some(4242)
        );
        assert_eq!(pid_in_fdinfo("pos:\t0\nPid:\t-1\n"), None, "exited");
        assert_eq!(pid_in_fdinfo("pos:\t0\nflags:\t02\n"), None, "not a pidfd");
    }

    #[test]
    fn a_pidfd_of_this_process_reads_back() {
        let Ok(pidfd) = rustix::process::pidfd_open(
            rustix::process::getpid(),
            rustix::process::PidfdFlags::empty(),
        ) else {
            return;
        };
        assert_eq!(pid_of_pidfd(&pidfd), Some(std::process::id()));
        assert_eq!(
            uid_of(std::process::id()),
            Some(rustix::process::getuid().as_raw())
        );
    }

    #[test]
    fn the_unit_is_the_innermost_cgroup() {
        let bridge = "0::/user.slice/user-1000.slice/user@1000.service/workspace.slice/workspace-gameframe.slice/kora-ws-gameframe-bridge.service\n";
        assert_eq!(
            unit_of_cgroup(bridge),
            Some("kora-ws-gameframe-bridge.service")
        );
        assert_eq!(
            crate::workspace_tag::of_cgroup(bridge).as_deref(),
            Some("gameframe")
        );
    }

    /// `*` anywhere in the list opens it, including alongside real paths and
    /// with the whitespace a hand-written unit file tends to pick up.
    #[test]
    fn wildcard_opens_the_allowlist() {
        assert!(allowlist_is_open("*"));
        assert!(allowlist_is_open("/usr/bin/busctl:*"));
        assert!(allowlist_is_open("*:/usr/bin/busctl"));
        assert!(allowlist_is_open(" * "));
    }

    /// Only a bare `*` opens it. A path that merely contains one is a glob the
    /// caller expected the shell to expand, not a request to disable the check.
    #[test]
    fn only_a_bare_wildcard_opens_the_allowlist() {
        assert!(!allowlist_is_open(""));
        assert!(!allowlist_is_open("/usr/bin/busctl"));
        assert!(!allowlist_is_open("/usr/bin/*"));
        assert!(!allowlist_is_open("/opt/*/bin/playserve"));
        assert!(!allowlist_is_open("**"));
    }

    /// The wildcard is a mode, not a path: leaving it in the list would have
    /// the matcher stat a file called `*`.
    #[test]
    fn wildcard_is_not_kept_as_a_path() {
        assert!(
            !allowed_client_binaries()
                .iter()
                .any(|p| p.as_os_str() == ALLOW_ANY)
        );
    }

    /// `SetScaling` takes a string, so a mode that does not round-trip would
    /// silently present as something else.
    #[test]
    fn scaling_modes_round_trip() {
        for mode in [
            ScalingMode::Native,
            ScalingMode::Integer,
            ScalingMode::Fsr,
            ScalingMode::Nis,
            ScalingMode::Fit,
            ScalingMode::Fill,
            ScalingMode::Stretch,
        ] {
            assert_eq!(ScalingMode::parse(mode.as_str()), Some(mode));
        }
        assert_eq!(ScalingMode::parse("bogus"), None);
    }

    /// A mode wrongly listed here has the KMS thread read its composited frame
    /// as a plane scale-reject, permanently letterboxing it. One wrongly left
    /// out keeps its buffer on the scanout path, where the shader never runs.
    #[test]
    fn only_shader_upscalers_are_filtered() {
        assert!(ScalingMode::Nis.is_filtered());
        assert!(ScalingMode::Fsr.is_filtered());
        for mode in [
            ScalingMode::Native,
            ScalingMode::Integer,
            ScalingMode::Fit,
            ScalingMode::Fill,
            ScalingMode::Stretch,
        ] {
            assert!(
                !mode.is_filtered(),
                "{} must not be filtered",
                mode.as_str()
            );
        }
    }

    /// Another desktop in front must not read as the game: Playserve routes the pad by it.
    #[test]
    fn focus_off_screen_is_the_focused_window() {
        assert_eq!(reported_focus(0, true, LAUNCHER_APP_ID), LAUNCHER_APP_ID);
        assert_eq!(reported_focus(1234, true, LAUNCHER_APP_ID), 1234);
        assert_eq!(reported_focus(0, false, LAUNCHER_APP_ID), 0);
        assert_eq!(reported_focus(5678, false, LAUNCHER_APP_ID), 5678);
    }

    #[test]
    fn launcher_key_taps_only_without_a_chord() {
        let mut key = LauncherKey::default();
        assert!(!key.update(true));
        assert!(key.update(false));

        assert!(!key.update(true));
        key.chord();
        assert!(!key.update(false));

        // A release whose press went elsewhere, e.g. to the desktop.
        assert!(!key.update(false));
        // A chord key with Super up does not taint the next tap.
        key.chord();
        assert!(!key.update(true));
        assert!(key.update(false));
    }

    #[test]
    fn the_last_game_is_the_one_the_person_came_from() {
        let runs = |pid| [700, 800].contains(&pid);
        assert_eq!(last_game(Some(800), 700, runs), 800);
        assert_eq!(last_game(None, 800, runs), 800, "another app is in front");
        assert_eq!(last_game(None, 900, runs), 0, "it ended");
    }

    #[test]
    fn a_game_with_several_windows_is_listed_once() {
        let window = |process, session, output: &str, shown| -> RunningGameRow {
            (process, 2, session, "atlas".into(), output.into(), shown)
        };
        let rows = one_row_a_game(
            [
                window(800, 0, "eDP-1", false),
                window(700, 0, "eDP-1", false),
                window(700, 3, "DP-1", false),
                window(700, 0, "eDP-1", true),
            ]
            .into_iter(),
        );
        // Where game mode is on it, and on screen through any window of its.
        let expected = [window(700, 3, "DP-1", true), window(800, 0, "eDP-1", false)];
        assert_eq!(rows, expected);
    }

    #[test]
    fn only_a_tap_can_be_unheard_and_only_once() {
        let mut key = LauncherKey::default();
        assert!(!key.unheard(), "never tapped");
        key.update(true);
        assert!(!key.unheard(), "still down");
        key.update(false);
        assert!(key.unheard());
        assert!(!key.unheard(), "said twice");

        key.update(true);
        key.chord();
        key.update(false);
        assert!(!key.unheard(), "a chord");

        key.update(true);
        key.update(false);
        key.tapped = Instant::now().checked_sub(UNHEARD);
        assert!(!key.unheard(), "too late to open anything");
    }

    /// Address the test server directly so it cannot replace a live compositor's bus name.
    #[test]
    fn interface_over_bus() {
        zbus::block_on(async {
            let (tx, rx) = calloop::channel::channel::<GameModeCommand>();
            std::mem::forget(rx);
            let io = Arc::new(GameModeIo {
                executor: None,
                authorized: Mutex::new(std::collections::HashMap::new()),
                attested: Mutex::new(std::collections::HashMap::new()),
                shared: Mutex::new(GameModeShared {
                    active: true,
                    active_app_id: 1234,
                    focused_app_id: LAUNCHER_APP_ID,
                    ..Default::default()
                }),
                cmd: Mutex::new(tx),
                frametime_ns: Arc::new(AtomicU64::new(0)),
            });
            let conn = match zbus::connection::Builder::session()
                .unwrap()
                .serve_at(OBJECT_PATH, GameModeInterface { io })
                .unwrap()
                .build()
                .await
            {
                Ok(c) => c,
                Err(_) => {
                    eprintln!("no session bus; skipping");
                    return;
                }
            };
            let destination = conn.unique_name().unwrap().as_str();

            let client = zbus::Connection::session().await.unwrap();

            // Introspect the member surface.
            let xml: String = client
                .call_method(
                    Some(destination),
                    OBJECT_PATH,
                    Some("org.freedesktop.DBus.Introspectable"),
                    "Introspect",
                    &(),
                )
                .await
                .unwrap()
                .body()
                .deserialize()
                .unwrap();
            for member in [
                "inc.kora.GameMode",
                "EnterGameMode",
                "ExitGameMode",
                "SetFpsLimit",
                "SetScaling",
                "SetTearing",
                "SetVrr",
                "SetOverlay",
                "Active",
                "ActiveAppId",
                "FocusedAppId",
                "LastGameProcess",
                "OnScreen",
                "FpsLimit",
                "Tearing",
                "Vrr",
                "Scaling",
                "VrrSupported",
                "TearingSupported",
                "RefreshRates",
                "StateChanged",
                "FocusChanged",
                "CapabilitiesChanged",
                "<property name=\"Launchers\" type=\"a(ssb)\"",
                "<property name=\"RunningGames\" type=\"a(uuussb)\"",
                "ShowGame",
            ] {
                assert!(xml.contains(member), "interface missing `{member}`:\n{xml}");
            }

            // Read a property.
            let reply = client
                .call_method(
                    Some(destination),
                    OBJECT_PATH,
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("inc.kora.GameMode", "ActiveAppId"),
                )
                .await
                .unwrap();
            let value: zbus::zvariant::OwnedValue = reply.body().deserialize().unwrap();
            assert_eq!(u32::try_from(value).unwrap(), 1234);

            // Drive a control method.
            client
                .call_method(
                    Some(destination),
                    OBJECT_PATH,
                    Some("inc.kora.GameMode"),
                    "SetFpsLimit",
                    &60u32,
                )
                .await
                .expect("SetFpsLimit over the bus");
        });
    }
}
