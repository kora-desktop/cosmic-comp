use calloop::LoopHandle;
use focus::target::WindowGroup;
use grabs::{MenuAlignment, SeatMoveGrabState};
use indexmap::IndexMap;
use smithay::backend::renderer::element::Id;

/// The realm every session starts in, and the one everything lives in until a
/// workspace registry says otherwise.
pub const DEFAULT_REALM: &str = "default";
use layout::TilingExceptions;
use std::{
    collections::HashMap,
    sync::{Mutex, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};
use wayland_backend::server::{ClientId, ObjectId};

use crate::backend::virtual_output::is_virtual;
use crate::wayland::protocols::layer_size_transition;
use crate::{
    shell::{
        element::CosmicStack, focus::FocusTarget, grabs::fullscreen_items,
        layout::tiling::PlaceholderType,
    },
    utils,
    wayland::{
        handlers::data_device::{self, get_dnd_icon},
        protocols::workspace::{State as WState, WorkspaceCapabilities},
    },
};
use cosmic_comp_config::{
    AppearanceConfig, TileBehavior, WorkspaceTransition, ZoomConfig, ZoomMovement,
    workspace::{PinnedWorkspace, WorkspaceLayout, WorkspaceMode},
};
use cosmic_config::ConfigSet;
use cosmic_protocols::workspace::v2::server::zcosmic_workspace_handle_v2::TilingState;
use cosmic_settings_config::shortcuts::action::{Direction, FocusDirection, ResizeDirection};
use cosmic_settings_config::{shortcuts, window_rules::ApplicationException};
use keyframe::{ease, functions::EaseInOutCubic};
use smithay::{
    backend::{input::TouchSlot, renderer::element::RenderElementStates},
    desktop::{
        LayerSurface, PopupKind, WindowSurface, WindowSurfaceType, layer_map_for_output,
        space::SpaceElement,
        utils::{
            OutputPresentationFeedback, surface_presentation_feedback_flags_from_states,
            surface_primary_scanout_output, take_presentation_feedback_surface_tree,
        },
    },
    input::{
        Seat,
        pointer::{
            CursorImageStatus, CursorImageSurfaceData, Focus, GrabStartData as PointerGrabStartData,
        },
    },
    output::{Output, WeakOutput},
    reexports::{
        wayland_protocols::ext::session_lock::v1::server::ext_session_lock_v1::ExtSessionLockV1,
        wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    },
    utils::{IsAlive, Logical, Point, Rectangle, Serial, Size},
    wayland::{
        compositor::{SurfaceAttributes, get_parent, with_states},
        seat::WaylandFocus,
        session_lock::LockSurface,
        shell::{
            wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerSurfaceCachedState},
            xdg::{XDG_POPUP_ROLE, XdgPopupSurfaceData},
        },
        xdg_activation::XdgActivationState,
        xwayland_keyboard_grab::XWaylandKeyboardGrab,
    },
    xwayland::X11Surface,
};
use tracing::error;

use self::game_group::Helper;

use crate::{
    backend::render::animations::{
        motion::Motion,
        spring::{Spring, SpringParams},
    },
    config::Config,
    input::press,
    utils::{prelude::*, process::workspaces_enabled, quirks::WORKSPACE_OVERVIEW_NAMESPACE},
    wayland::{
        handlers::{
            toplevel_management::minimize_rectangle,
            xdg_activation::{ActivationContext, asked_from_shell},
            xdg_shell::popup::get_popup_toplevel,
        },
        protocols::{
            toplevel_info::{
                ToplevelInfoState, toplevel_enter_output, toplevel_enter_workspace,
                toplevel_leave_output, toplevel_leave_workspace,
            },
            workspace::{
                WorkspaceGroupHandle, WorkspaceHandle, WorkspaceState, WorkspaceUpdateGuard,
            },
        },
    },
};

pub mod auto_hide;
pub mod close_asks;
pub mod edge_reveal;
pub mod element;
pub mod focus;
pub mod game_group;
pub mod game_sessions;
pub mod grabs;
pub mod ground;
pub mod last_wallpaper;
pub mod layer_cover;
pub mod layer_open;
pub mod layer_resize_anim;
pub mod layer_slide;
pub mod layout;
pub mod notification_banners;
pub mod off_game;
pub mod overview;
pub mod pip;
mod seats;
pub mod show_desktop;
pub mod summon;
pub mod window_motion;
mod workspace;
pub mod zoom;
use self::close_asks::CloseTarget;
pub use self::element::{CosmicMapped, CosmicMappedRenderElement, CosmicSurface, X11Key};
pub use self::seats::*;
pub use self::workspace::*;
use self::zoom::{OutputZoomState, ZoomState};

use self::{
    element::{
        CosmicWindow, MaximizedState, resize_indicator::ResizeIndicator,
        swap_indicator::SwapIndicator,
    },
    focus::target::{KeyboardFocusTarget, PointerFocusTarget},
    grabs::{
        GrabStartData, Item, MenuGrab, MoveGrab, ReleaseMode, ResizeEdge, ResizeGrab, tab_items,
        window_items,
    },
    layout::{
        floating::{FloatingLayout, ResizeState},
        tiling::{NodeDesc, ResizeForkGrab, TilingLayout},
    },
};

const GESTURE_MAX_LENGTH: f64 = 150.0;
const GESTURE_POSITION_THRESHOLD: f64 = 0.5;
const GESTURE_VELOCITY_THRESHOLD: f64 = 0.02;
const MOVE_GRAB_Y_OFFSET: f64 = 16.;
/// When dragging a zone-filling window, shrink it to this fraction of the zone.
const DRAG_UNMAXIMIZE_FRACTION: (i32, i32) = (2, 3);
/// A click's token often reaches its window through a new process started in a workspace, which
/// takes seconds on a loaded machine; one that expired first leaves the window behind.
const ACTIVATION_TOKEN_EXPIRE_TIME: Duration = Duration::from_secs(30);

/// Compositor-owned ext-session-lock fade durations (desktop <-> lock cover).
const UNLOCK_FADE_DURATION: Duration = Duration::from_millis(250);
/// Fade to black before a reboot/poweroff. Kept short — it is added to shutdown.
pub const SHUTDOWN_FADE: Duration = Duration::from_millis(300);
const LOCK_FADE_IN_DURATION: Duration = Duration::from_millis(250);
/// How many entrance-animation durations a layer surface may wait for real
/// content before it animates in over whatever it has. Expressed against the
/// animation's own duration so it tracks the motion token, and generous enough
/// that a client rendering its first real frame (~220ms in practice) is never
/// cut short.
const PENDING_CONTENT_TIMEOUT_FACTOR: u32 = 4;

#[derive(Debug, Clone)]
pub enum Trigger {
    KeyboardSwap(shortcuts::Binding, NodeDesc),
    KeyboardMove(shortcuts::Modifiers),
    Pointer(u32),
    Touch(TouchSlot),
}

/// When the opposite fade has to have begun to carry on from where the one begun at `since`,
/// `run` long, is `now`.
fn turned_around(since: Instant, run: Duration, now: Instant) -> Instant {
    let left = run.saturating_sub(now.saturating_duration_since(since));
    now.checked_sub(left).unwrap_or(now)
}

#[derive(Debug, Clone)]
pub enum OverviewMode {
    None,
    Started(Trigger, Instant),
    Active(Trigger),
    Ended(Option<Trigger>, Instant),
}

impl OverviewMode {
    pub fn alpha(&self, animation: Duration) -> Option<f32> {
        match self {
            OverviewMode::Started(_, start) => {
                let percentage = Instant::now().duration_since(*start).as_millis() as f32
                    / animation.as_millis() as f32;
                Some(ease(EaseInOutCubic, 0.0, 1.0, percentage))
            }
            OverviewMode::Active(_) => Some(1.0),
            OverviewMode::Ended(_, end) => {
                let percentage = Instant::now().duration_since(*end).as_millis() as f32
                    / animation.as_millis() as f32;
                if percentage < 1.0 {
                    Some(ease(EaseInOutCubic, 1.0, 0.0, percentage))
                } else {
                    None
                }
            }
            OverviewMode::None => None,
        }
    }

    /// Brightness of the windows behind a tiling move or swap: 1.0 at rest, 0.6 while it
    /// runs, fading between the two over `animation`.
    pub fn dim(&self, animation: Duration) -> f32 {
        let progress = |since: &Instant| {
            if animation.is_zero() {
                return 1.0;
            }
            (Instant::now().duration_since(*since).as_secs_f32() / animation.as_secs_f32())
                .clamp(0.0, 1.0)
        };
        match self {
            OverviewMode::Started(_, start) => 1.0 - 0.4 * progress(start),
            OverviewMode::Active(_) => 0.6,
            OverviewMode::Ended(_, end) => 0.6 + 0.4 * progress(end),
            OverviewMode::None => 1.0,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, OverviewMode::Started(_, _) | OverviewMode::Active(_))
    }

    pub fn active_trigger(&self) -> Option<&Trigger> {
        if let OverviewMode::Started(trigger, _) | OverviewMode::Active(trigger) = self {
            Some(trigger)
        } else {
            None
        }
    }

    pub fn trigger(&self) -> Option<&Trigger> {
        self.active_trigger().or({
            if let OverviewMode::Ended(trigger, _) = self {
                trigger.as_ref()
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Clone)]
pub enum ResizeMode {
    None,
    Started(shortcuts::Binding, Instant, ResizeDirection),
    Active(shortcuts::Binding, ResizeDirection),
    Ended(Instant, ResizeDirection),
}

impl ResizeMode {
    pub fn alpha(&self, animation: Duration) -> Option<f32> {
        match self {
            ResizeMode::Started(_, start, _) => {
                let percentage = Instant::now().duration_since(*start).as_millis() as f32
                    / animation.as_millis() as f32;
                Some(ease(EaseInOutCubic, 0.0, 1.0, percentage))
            }
            ResizeMode::Active(_, _) => Some(1.0),
            ResizeMode::Ended(end, _) => {
                let percentage = Instant::now().duration_since(*end).as_millis() as f32
                    / animation.as_millis() as f32;
                if percentage < 1.0 {
                    Some(ease(EaseInOutCubic, 1.0, 0.0, percentage))
                } else {
                    None
                }
            }
            ResizeMode::None => None,
        }
    }

    pub fn active_binding(&self) -> Option<&shortcuts::Binding> {
        if let ResizeMode::Started(binding, _, _) | ResizeMode::Active(binding, _) = self {
            Some(binding)
        } else {
            None
        }
    }

    pub fn active_direction(&self) -> Option<ResizeDirection> {
        if let ResizeMode::Started(_, _, direction) | ResizeMode::Active(_, direction) = self {
            Some(*direction)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ActivationKey {
    Wayland(WlSurface),
    X11(X11Key),
}

fn suspend(window: &CosmicSurface, hidden: bool) {
    if window.set_suspended(hidden) {
        window.send_configure();
    }
}

fn suspend_mapped(mapped: &CosmicMapped, hidden: bool) {
    let active = mapped.active_window();
    for (window, _) in mapped.windows() {
        suspend(&window, hidden || window != active);
    }
}

fn suspend_minimized(minimized: &MinimizedWindow) {
    match minimized {
        MinimizedWindow::Fullscreen { surface, .. } => suspend(surface, true),
        MinimizedWindow::Floating { window, .. } | MinimizedWindow::Tiling { window, .. } => {
            suspend_mapped(window, true)
        }
    }
}

impl From<&CosmicSurface> for ActivationKey {
    fn from(value: &CosmicSurface) -> Self {
        match value.0.underlying_surface() {
            WindowSurface::Wayland(toplevel) => {
                ActivationKey::Wayland(toplevel.wl_surface().clone())
            }
            WindowSurface::X11(s) => ActivationKey::X11(X11Key::of(s)),
        }
    }
}

#[derive(Debug)]
pub struct PendingWindow {
    pub surface: CosmicSurface,
    pub seat: Seat<State>,
    pub fullscreen: Option<Output>,
    pub maximized: bool,
    pub sticky: bool,
    pub frame_notified: bool,
}

#[derive(Debug)]
pub struct PendingLayer {
    pub surface: LayerSurface,
    pub seat: Seat<State>,
    pub output: Output,
}

/// Keyboard focus moves the active output too, so a surface that follows the
/// pointer takes the output under it instead.
/// What an output-agnostic layer surface asked to show beside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerFollows {
    /// Nothing: the seat's active output, which the pointer moves.
    Active,
    Pointer,
    /// The window with keyboard focus.
    Focus,
}

fn agnostic_layer_output<'a>(
    follows: LayerFollows,
    pointer: Option<Point<f64, Global>>,
    window_output: Option<Output>,
    outputs: impl Iterator<Item = &'a Output>,
    active: Output,
) -> Output {
    let outputs = outputs.collect::<Vec<_>>();
    let picked = match pointer {
        _ if follows == LayerFollows::Focus => window_output.unwrap_or_else(|| active.clone()),
        Some(pointer) if follows == LayerFollows::Pointer => outputs
            .iter()
            .find(|output| output.geometry().to_f64().contains(pointer))
            .map_or_else(|| active.clone(), |output| (*output).clone()),
        _ => active.clone(),
    };
    // The streamed game's focus and touch put it on its stream output: prefer the screen.
    if !is_virtual(&picked) {
        return picked;
    }
    layer_screen(active, outputs.into_iter()).unwrap_or(picked)
}

/// `chosen` unless it is a stream output, which shows its game or nothing; then a screen,
/// none when there is no screen.
pub fn layer_screen<'a>(
    chosen: Output,
    mut outputs: impl Iterator<Item = &'a Output>,
) -> Option<Output> {
    if !is_virtual(&chosen) {
        return Some(chosen);
    }
    outputs.find(|output| !is_virtual(output)).cloned()
}

/// The screen the launcher answers Super on: the focused one when Super goes to it there,
/// else the first that would send Super to it, as the screen showing Play.
fn launcher_screen<'a>(
    focused: &Output,
    mut outputs: impl Iterator<Item = &'a Output>,
    goes_to_launcher: impl Fn(&Output) -> bool,
) -> Option<Output> {
    if goes_to_launcher(focused) {
        return Some(focused.clone());
    }
    outputs.find(|output| goes_to_launcher(output)).cloned()
}

/// A surface taking the keyboard opens where the person works, never over a game on another
/// screen: placed by the pointer, the desktop launcher covered the game.
fn keep_off_game(
    chosen: Output,
    focus: Option<Output>,
    takes_keyboard: bool,
    game_shown: impl Fn(&Output) -> bool,
) -> Output {
    match focus {
        Some(focus) if takes_keyboard && focus != chosen && game_shown(&chosen) => focus,
        _ => chosen,
    }
}

/// Smallest the desktop/windows area may be reserved at while resizing the side
/// panel. Once the panel would shrink the windows below this, its exclusive zone is
/// capped here and the panel surface grows *over* the windows instead, so app
/// layouts don't get squished and break. (Logical px.)
const MIN_VIEWPORT_WIDTH: i32 = 500;

/// Smallest width the side panel may be resized to (logical px). Mirrors the client's
/// own `MIN_PANEL_WIDTH` — the client is a separate process, so the value is duplicated
/// here rather than shared.
const MIN_PANEL_WIDTH: i32 = 320;

/// Fraction of the output width at/above which the side panel counts as "maximized": an
/// edge double-click then restores it to its previous width instead of maximizing.
const MAXIMIZE_FRACTION: f32 = 0.99;

/// The side panel's current resize target. While a spring resize animation
/// ([`layer_resize_anim::LayerResizeAnim`]) plays, this is updated each frame to the
/// eased `width` and forced onto the surface (see [`Shell::override_active_layer_resize`]).
#[derive(Debug, Clone)]
pub struct LayerResize {
    /// The layer surface being resized.
    pub surface_id: ObjectId,
    /// The output the panel is on (its right/left edge is the fixed anchor edge).
    pub output: Output,
    /// `true` if anchored to the right edge (dragged edge is the left), `false` for
    /// a left-anchored panel.
    pub anchor_right: bool,
    /// Current target width in logical pixels.
    pub width: i32,
    /// Smallest allowed width.
    pub min: i32,
    /// Largest allowed width (the output's logical width).
    pub max: i32,
}

/// Edge double-click maximize/restore bookkeeping for the side panel. Persists across
/// resize animations (unlike [`LayerResize`], which is transient), so the two clicks of a
/// double-click can be timed and the pre-maximize width can be restored on the second toggle.
#[derive(Debug, Clone)]
pub struct LayerMaximizeState {
    /// The surface the toggle applies to.
    pub surface_id: ObjectId,
    /// Width to restore to when un-maximizing (captured at the last maximize).
    pub restore_width: i32,
    /// Timestamp + global X of the last edge press, for double-click detection.
    pub last_click: Option<(std::time::Instant, f64)>,
}

/// The side-panel edge currently hovered (pointer within the grab zone, no drag
/// in progress). Drives the hover sash indicator + the EW-resize cursor.
#[derive(Debug, Clone)]
pub struct EdgeHover {
    pub surface_id: ObjectId,
    /// Whether the panel is right-anchored (its draggable edge is on the left).
    pub anchor_right: bool,
}

/// An in-progress edge drag. The panel does **not** resize while dragging — only
/// this ghost `width` follows the pointer; on release the panel springs to it via
/// [`Shell::set_layer_resize_width`] (see [`grabs::EdgeResizeGrab`]).
#[derive(Debug, Clone)]
pub struct EdgeDragGhost {
    pub surface_id: ObjectId,
    pub output: Output,
    pub anchor_right: bool,
    /// Ghost width in logical px (clamped to the surface's `[min, max]`).
    pub width: i32,
}

/// What the render path should draw for a surface's edge sash, if anything.
pub enum EdgeIndicator {
    /// Subtle bar at the resting outer edge (hover, pre-drag).
    Hover { anchor_right: bool },
    /// Brighter bar at the dragged ghost edge; `ghost_width` is the panel width
    /// the bar represents (measured from the anchored edge).
    Drag {
        anchor_right: bool,
        ghost_width: i32,
    },
}

/// Native exclusive gaming-mode state.
///
/// Entered when a game-mode client enters game mode for an app over the
/// `inc.kora.GameMode` D-Bus interface (see [`crate::dbus::game_mode`]). Game
/// mode makes the game an exclusive fullscreen surface — which on its own turns
/// on cosmic-comp's fullscreen fast path (direct scanout + VRR) — and minimizes
/// everything else, giving the macOS-style "the desktop clears and the game takes
/// over" feel.
#[derive(Debug, Default)]
pub struct GameMode {
    pub active: bool,
    /// The Steam app id (`STEAM_GAME`) currently in game mode.
    pub app_id: Option<u32>,
    /// Preserve the authorized controller's pid across app switches so untagged
    /// child windows can be placed on the gaming output before their first map.
    pub controller_pid: Option<u32>,
    /// The workspace the controller runs in. A window from any other workspace is never
    /// game mode's, whatever ids it carries.
    pub controller_workspace: Option<String>,
    /// Base-layer priority published by the session manager on the X11 root
    /// (`GAMESCOPECTRL_BASELAYER_APPID`), highest priority FIRST.
    ///
    /// This is how the session manager expresses stacking without focusing
    /// anything: a window whose app id appears earlier in the list is stacked
    /// above one that appears later, so e.g. a custom webview shown over a
    /// running game sorts ahead of the game while the game keeps rendering
    /// behind it. Empty when the property is unset, in which case adoption
    /// order alone decides.
    pub baselayer_appids: Vec<u32>,
    /// The game surface we fullscreened, so we can un-fullscreen it on exit.
    pub game_surface: Option<CosmicSurface>,
    /// Whether the person filled the screen with that window: only one that fills it too takes
    /// its place.
    pub is_chosen: bool,
    pub presentation: std::sync::Arc<crate::backend::render::game::GamePresentation>,
    /// Windows that belong WITH the adopted game and are therefore allowed to
    /// render above it under strict control: its own dialogs, launcher/EULA
    /// windows and in-prefix login/browser windows. Membership is an allowlist
    /// rooted at `game_surface` (same `STEAM_GAME` id, same pid, or a
    /// direct `WM_TRANSIENT_FOR` pointing at it), so an unrelated window —
    /// including a game that raw-fullscreens itself before being adopted — stays
    /// hidden. FRONT-TO-BACK (topmost first), matching `Workspace::mapped()`;
    /// recomputed by `refresh_game_mode_state`.
    pub children: Vec<CosmicSurface>,
    /// Helper windows X11 has beside a scaled game rather than where they asked
    /// (`Shell::place_game_helpers`).
    pub helpers: Vec<X11Surface>,
    /// The output the game is fullscreened on — display caps (refresh rate, VRR
    /// / tearing support, external) are reported for THIS output, not just the
    /// first one, so they're correct on multi-monitor setups.
    pub output: Option<Output>,
    /// Keep the gaming workspace exclusive while its client replaces a window.
    pub workspace: Option<WorkspaceHandle>,
    /// The desktop workspace game mode was first entered from, restored on a full
    /// exit. Each game-mode app is fullscreened on its own (clean, auto-reaped)
    /// workspace and switching between apps is a workspace switch, so nothing is
    /// minimized; this only records where "normal desktop" was.
    pub home_workspace: Option<WorkspaceHandle>,
    /// The desktop its screen showed when the game last came on it.
    pub came_from: Option<WorkspaceHandle>,
    /// Set when entry was requested but no window carrying that app id was mapped
    /// yet; resolved by `try_resolve_pending_game_mode` (the refresh tick and the
    /// `STEAM_GAME` property hook) once a matching window appears.
    pub pending_app_id: Option<u32>,
    /// The process of the game entry was requested for, where that is known: another game can
    /// have the same app id.
    pub pending_game: Option<u32>,
    /// Since when the game's window has been gone, waiting for a replacement.
    pub missing_since: Option<Instant>,
    /// When the game still waiting for its first window was first asked for.
    pub asked_at: Option<Instant>,
    /// The Wayland client of the game's window, to tell a closed game from a replaced window.
    pub game_client: Option<smithay::reexports::wayland_server::backend::ClientId>,
    /// Whether a gaming overlay is currently up over the game — either a real
    /// overlay window (`STEAM_OVERLAY`/`GAMESCOPE_EXTERNAL_OVERLAY`) or a client
    /// `SetOverlay(true)` assertion. Maintained by `refresh_overlay_visible`;
    /// read by the render path to drop the tearing/scanout fast path so the
    /// overlay composites cleanly.
    pub overlay_active: bool,
    /// The last `SetOverlay(visible)` assertion from a D-Bus client (the native
    /// QAM, which can't set the X11 overlay marker). OR'd with real overlay
    /// presence into `overlay_active`.
    pub overlay_asserted: bool,
    /// Whether the session's game was on screen at the last refresh; see [`GameMode::screen_changed`].
    pub game_shown: bool,
    /// Whether that assertion takes input (`SetOverlay(_, blocking)`): the
    /// overlay gets the pointer and the keyboard, not the game behind it.
    pub overlay_blocking: bool,
    /// Whether that overlay is an on-screen keyboard typing into the game
    /// (`SetOverlayKeyboard`): it still gets the pointer, but the game keeps
    /// keyboard focus.
    pub overlay_keyboard: bool,
    /// The window currently holding the input grab over the game (via
    /// `STEAM_INPUT_FOCUS` or `SetOverlay(blocking)`), so it can be released
    /// cleanly. Reset by `GameMode::default()` on exit.
    pub input_grab: Option<CosmicSurface>,
    /// While an overlay is up (`SetOverlay(true)`), the surface to composite
    /// over the game — the launcher (or a client overlay) window, resolved in
    /// `refresh_overlay_visible`. The render path stacks it above the game with
    /// its own per-pixel alpha (transparent except its panel), so the game shows
    /// through. Keyboard input to a blocking overlay is handled separately by the
    /// input grab; a non-blocking overlay just renders.
    pub overlay_surface: Option<CosmicSurface>,
    /// `overlay_surface`'s commit when it was shown. It is drawn only after it commits
    /// past this, so its stale buffer from before it was hidden never flashes over the game.
    pub overlay_shown_at_commit: Option<smithay::backend::renderer::utils::CommitCounter>,
    /// Avoid repeatedly resizing clients that keep their own window size.
    pub spoof_requested: Option<crate::dbus::game_mode::RenderSizeRequest>,
    pub diagnostic_at: Option<Instant>,
    /// Names the session in `Games`; 0 until it is first used.
    pub session_id: u32,
    /// The output the session was started for: a workspace has one session per output.
    pub session_output: Option<String>,
}

impl GameMode {
    /// Records a `SetOverlay` assertion.
    pub fn assert_overlay(&mut self, visible: bool, blocking: bool) {
        self.overlay_asserted = visible;
        self.overlay_blocking = visible && blocking;
    }

    /// Whether an overlay is up over the game, given whether an overlay window is present.
    pub fn overlay_up(&self, window_present: bool) -> bool {
        self.active && (window_present || self.overlay_asserted)
    }

    /// Records whether the game is on screen now, and says so if that changed: quick access
    /// closes as the game leaves, and the desktop's popovers there as it comes back.
    pub fn screen_changed(&mut self, shown: bool) -> Option<bool> {
        (std::mem::replace(&mut self.game_shown, shown) != shown).then_some(shown)
    }

    /// Whether the game may tear: never under an overlay, which must composite above it.
    pub fn tears(&self, tearing: bool) -> bool {
        tearing && !self.overlay_active
    }

    /// Moves the session to `output`, the one now holding its desktop. Says whether it moved.
    pub fn follow_desktop_to(&mut self, output: Option<&Output>) -> bool {
        let Some(output) = output.filter(|output| self.output.as_ref() != Some(*output)) else {
            return false;
        };
        self.output = Some(output.clone());
        // The render size the game was sent fit the output it left.
        self.spoof_requested = None;
        // Requests are routed by output: keyed by the old one, resuming the game made it a
        // second session.
        if self.session_output.is_some() {
            self.session_output = Some(output.name());
        }
        true
    }

    /// Moves the session with its game to `workspace` on `output`. Left behind, the old
    /// desktop would still draw as the game's, showing its last frame as "missing".
    pub fn follow_to(&mut self, workspace: WorkspaceHandle, output: &Output) {
        let new_output = self.output.as_ref() != Some(output);
        self.workspace = Some(workspace);
        if new_output {
            self.output = Some(output.clone());
            self.presentation.forget();
            // The render size it was told was the old output's.
            self.spoof_requested = None;
            // Routing keys a workspace's sessions by output: a game started on the old one
            // must get a session of its own, not this one.
            if self.session_output.is_some() {
                self.session_output = Some(output.name());
            }
        }
    }
}

#[derive(Debug)]
pub struct Shell {
    /// Private on purpose. A *realm* — the user-facing "workspace", the vertical
    /// axis and the context boundary — will own a whole `Workspaces` (every
    /// output's desktop set), and `Shell` will hold one per realm. Going through
    /// an accessor now means that change edits this file rather than every
    /// caller in the tree.
    ///
    /// Naming, because three vocabularies disagree here: what the user calls a
    /// *Workspace* is a realm; what this type calls a `Workspace` is what the
    /// user calls a *Desktop*, a window arrangement inside one realm. The type
    /// keeps its name so upstream rebases stay clean; nothing named "realm"
    /// reaches a user or an IPC surface.
    /// One `Workspaces` — every output's set of desktops — per realm.
    ///
    /// A *realm* is the user-facing Workspace: the vertical axis, the context
    /// boundary. Switching realms swaps the whole visible window set at once.
    /// The horizontal axis lives inside a realm, where `Workspace` means what
    /// the user calls a Desktop.
    ///
    /// Invariant: `active_realm` always names a realm in here, so the
    /// accessors below never have to decide what to do when it does not.
    realms: IndexMap<String, Workspaces>,
    /// Key into `realms`. Always valid.
    active_realm: String,
    /// A realm switch still playing, if any.
    realm_transition: Option<RealmTransition>,
    /// The first registry-selected realm is startup state, not a user switch.
    realm_initialized: bool,

    /// The workspace on screen, as the registry named it.
    ///
    /// Owned by the workspace registry (`inc.kora.Workspaces1`), not here:
    /// the compositor is a consumer that learns about switches from
    /// `ActiveChanged`. `None` means no registry workspace is active right now.
    /// It is distinct from `active_realm`, which is a map key and is never empty.
    active_workspace: Option<String>,
    active_workspace_name: Option<String>,
    active_workspace_icon: Option<String>,
    /// Every workspace's colour as the registry keeps it, one value for both modes.
    workspace_accents: HashMap<String, iced_core::Color>,
    /// The colour wash of the realm switch playing, if any.
    switch_wash: Option<element::switch_banner::SwitchWash>,
    /// The destination workspace's name, until it fades or input dismisses it.
    arrival_cue: Option<element::switch_banner::ArrivalCue>,

    /// Whether a workspace registry is answering right now.
    ///
    /// The switch gesture keys off this rather than off the environment, so
    /// enabling workspaces without a registry running claims no shortcut.
    workspace_registry: bool,

    // Can't make this into a HashSet. See https://github.com/pop-os/cosmic-comp/pull/1902
    pub pending_windows: Vec<PendingWindow>,
    pub pending_layers: Vec<PendingLayer>,
    pub pending_activations: HashMap<ActivationKey, ActivationContext>,
    pub realm_activation: RealmActivation<WlSurface>,
    pub game_realm_activation: RealmActivation<AwaitedGame>,
    pub override_redirect_windows: Vec<X11Surface>,
    pub pip: pip::PictureInPicture,
    /// The stream outputs whose stream clients claimed a game's windows.
    pub stream_places: crate::stream_place::StreamPlaces,
    /// Stream outputs showing a realm other than the screens': each one's set is kept in the
    /// active realm's map, swapped with the bound realm's, so drawing and input find it.
    stream_realms: Vec<(Output, String)>,
    /// Override-redirect windows of a placed game, with the stream output they draw on.
    pub stream_overrides: Vec<(X11Surface, Output)>,
    /// The pointers stream clients point with, by stream output.
    pub stream_pointers: HashMap<String, crate::shell::focus::stream_pointer::StreamPointer>,
    pub session_lock: Option<SessionLock>,
    pub seats: Seats,
    pub previous_workspace_idx: Option<(Serial, WeakOutput, usize)>,
    pub xwayland_keyboard_grab: Option<XWaylandKeyboardGrab<State>>,

    theme: crate::comp_theme::CompTheme,
    pub active_hint: bool,
    overview_mode: OverviewMode,
    swap_indicator: Option<SwapIndicator>,
    /// Performance-capture badge, present only while an F12 capture is running.
    pub perf_badge: Option<crate::backend::render::perf_badge::PerfBadge>,
    resize_mode: ResizeMode,
    resize_state: Option<(
        KeyboardFocusTarget,
        ResizeDirection,
        ResizeEdge,
        i32,
        usize,
        Output,
    )>,
    resize_indicator: Option<ResizeIndicator>,
    zoom_state: Option<ZoomState>,
    pub game_mode: GameMode,
    /// The game sessions not on the focused output (`game_sessions`).
    pub game_sessions: game_sessions::GameSessions,
    /// Closes a game's launcher is asked about first (`close_asks`).
    pub close_asks: close_asks::CloseAsks<CosmicSurface, ObjectId>,
    /// Where windows an app closed to reopen come back (`inc.kora.WindowPlaces1`).
    pub expected_places: crate::dbus::window_places::Expected,
    pub game_processes: Vec<std::sync::Arc<crate::dbus::game_mode::RegisteredGameProcess>>,
    /// Whether tearing (immediate/async page flips) is permitted while in game
    /// mode. Driven by the `inc.kora.GameMode` `SetTearing` D-Bus call; kept
    /// on `Shell` (not `GameMode`) so it persists across game-mode enter/exit.
    pub tearing_allowed: bool,
    /// Game-mode frame-rate cap (0 = uncapped). Read by the KMS surface thread
    /// for the output showing the fullscreen game, which caps its presentation
    /// rate. Driven by `inc.kora.GameMode.SetFpsLimit`.
    pub game_mode_fps_limit: u32,
    /// Game-mode VRR policy. Read by the KMS surface thread to override the
    /// output's adaptive-sync setting while a game is fullscreen. Driven by
    /// `inc.kora.GameMode.SetVrr`.
    pub game_mode_vrr: crate::dbus::game_mode::VrrMode,
    /// Live recent frame time (ns) of the output showing the fullscreen game,
    /// written each frame by the KMS surface thread. Shares its `Arc` with the
    /// game-mode D-Bus bridge so `AppFrametimeNs` (Auto-TDP) reads live values.
    /// Wired in `State::new` after the bridge is created; 0 when no game runs.
    pub game_mode_frametime_ns: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Whether the game's output supports async-flip tearing — a device cap only
    /// the KMS surface thread can probe (`c.supports_tearing()`); it writes this
    /// each frame for the game's output, read back for `TearingSupported`.
    pub game_mode_tearing_supported: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Render resolution + scaling mode requested for the game (`SetScaling`).
    ///
    /// A non-zero size is a RESOLUTION SPOOF: the game is configured to render at
    /// that size rather than the output's, and the result is scaled up to the
    /// output using `mode`. Zero size keeps the game at output resolution and only
    /// the mode applies (to a game that renders smaller by itself).
    pub game_mode_scaling: (u32, u32, crate::dbus::game_mode::ScalingMode),
    /// Sharpening strength for the filtered scaling modes, 0.0..=1.0.
    pub game_mode_sharpness: f32,
    pub game_mode_filter: crate::dbus::game_mode::ScalingFilter,
    appearance_conf: AppearanceConfig,
    tiling_exceptions: TilingExceptions,
    /// Home mode state for animation (fading in/out of home screen)
    /// Surface IDs that should only be visible when in home mode
    /// Surface IDs that are explicitly hidden by client (layer_surface_visibility protocol)
    hidden_surfaces: std::collections::HashSet<ObjectId>,
    /// The workspace each layer surface belongs to, for the ones that belong
    /// to one: a workspace client's, from its cgroup when it is mapped, or
    /// what a machine-plane client assigned (`kora_workspace_realm_v1`). A
    /// surface in here is drawn, hit-tested and captured only while its
    /// workspace is on screen — the way the workspace's windows are. Absent
    /// means machine-plane: the panel, the dock, visible from everywhere.
    layer_realms: std::collections::HashMap<ObjectId, String>,
    /// The last exclusive zone each layer surface's client actually committed,
    /// recorded before any compositor override. The slide animation scribbles
    /// animated values into `LayerSurfaceCachedState`, so this map is the only
    /// reliable record of the client's intent (e.g. for `detect_layer_slide_edge`
    /// when showing a hidden surface, or for restoring the zone after a slide).
    client_exclusive_zones:
        std::collections::HashMap<ObjectId, smithay::wayland::shell::wlr_layer::ExclusiveZone>,
    /// Surfaces minimized by home mode (to restore when exiting)

    /// Layer surfaces currently fading in (surface ObjectId -> map instant)
    /// Stop presenting once the outgoing session's UI dies, so the last real frame stays
    /// latched for the exit freeze. Armed in `layer_destroyed`, released by a fresh
    /// wallpaper map or a 5s timer.
    /// Per-output capture of the lock cover; what the unlock fade dissolves.
    unlock_snapshot: Mutex<HashMap<Output, crate::backend::render::UnlockSnapshot>>,
    /// Start of the unlock fade-out.
    unlock_fade: Option<Instant>,
    /// Start of the lock fade-in (desktop -> lock); `started` latches it per lock.
    lock_fade_in: Option<Instant>,
    lock_fade_in_started: bool,
    pub logout_hold: bool,
    /// What a desktop stands on until its own wallpaper is up.
    pub grounds: ground::Grounds,
    /// Start of the fade to black for a pending reboot/poweroff. The exit freeze then
    /// latches that black plate instead of the user's desktop. `None` for a logout,
    /// which keeps the live frame so the greeter can cross-fade from it.
    pub shutdown_fade: Option<Instant>,
    layer_fade_in: std::collections::HashMap<ObjectId, Instant>,
    /// Outstanding `cosmic_session_hold_v1` objects. While any exist, the
    /// session-handoff cross-fade waits — see [`Shell::handoff_hold_active`].
    handoff_holds: usize,
    /// Whether any client has ever claimed a hold this session. Once one has,
    /// the arming grace stops mattering: the question it exists to answer —
    /// "is anything going to claim?" — has been answered.
    handoff_hold_seen: bool,
    /// Layer surfaces waiting for a buffer commit before starting their fade-in,
    /// with the instant they started waiting. Moved to `layer_fade_in` when the
    /// surface commits a buffer with real content (see
    /// [`Shell::activate_pending_fade_in`]).
    pending_layer_fade_in: std::collections::HashMap<ObjectId, Instant>,
    /// Layer surfaces currently fading out (surface ObjectId -> start instant).
    /// While fading out, the surface remains visible with decreasing alpha.
    /// When the animation completes, moved to `hidden_surfaces`.
    layer_fade_out: std::collections::HashMap<ObjectId, Instant>,

    /// Layer surfaces created without a specific wl_output. When these become
    /// visible via the visibility protocol, the compositor moves them to [`Shell::agnostic_layer_output`].
    pub output_agnostic_layers: std::collections::HashSet<ObjectId>,
    /// Output-agnostic layer surfaces that asked to show under the pointer.
    pub pointer_following_layers: std::collections::HashSet<ObjectId>,
    /// Output-agnostic layer surfaces that asked to show beside the focused window.
    pub focus_following_layers: std::collections::HashSet<ObjectId>,

    /// Layer surfaces that have already been granted Exclusive keyboard
    /// focus in the commit handler.  Cleared when interactivity drops
    /// below Exclusive or the surface is hidden/destroyed.
    pub exclusive_focus_granted: std::collections::HashSet<ObjectId>,

    /// Capture overlays that kept the keyboard too long and take it no more.
    pub given_up_overlays: std::collections::HashSet<ObjectId>,

    /// Surfaces registered for compositor-driven auto-hide.
    pub auto_hide_surfaces: Vec<auto_hide::AutoHideSurface>,

    /// Layer surfaces with active slide animations (visibility-protocol triggered).
    pub layer_slides: Vec<layer_slide::LayerSlide>,
    /// Desktops whose windows Show desktop set aside.
    asides: Vec<show_desktop::Aside>,
    /// Neighbours held at one size while a slide animates around them.
    pub slide_held: std::collections::HashSet<ObjectId>,
    /// The sliding panel's zone the held neighbours were arranged under.
    pub slide_hold_ez: Option<i32>,

    /// The width the side panel is currently being forced to, set each frame while a
    /// spring resize animation ([`layer_resize_anim::LayerResizeAnim`]) plays. While
    /// set, [`Shell::override_active_layer_resize`] forces the surface's cached size +
    /// exclusive zone to `width` before every `arrange()`, so the compositor — not the
    /// client — owns the resize and windows reflow in lockstep.
    pub active_layer_resize: Option<LayerResize>,

    /// The final state of a *just-ended* resize grab, held until the client's buffer
    /// catches up to the committed width. While set, [`Shell::override_active_layer_resize`]
    /// keeps forcing the size + zone and [`Shell::get_layer_resize_offset`] keeps the
    /// anchored edge pinned — so a fast release never blinks to the trailing (lagging)
    /// width before the final buffer lands. Cleared by
    /// [`Shell::clear_layer_resize_settle_if_caught_up`] once the buffer matches.
    pub layer_resize_settle: Option<LayerResize>,

    /// The active spring resize animation for the side panel, if any (maximize /
    /// restore today, width presets later). Ticked in [`Shell::update_animations`];
    /// each tick sets [`Self::active_layer_resize`] to the eased width and on
    /// completion hands off to [`Self::layer_resize_settle`].
    pub active_layer_resize_anim: Option<layer_resize_anim::LayerResizeAnim>,

    /// The side-panel edge the pointer is currently hovering (no drag), if any —
    /// drives the hover sash indicator. Set/cleared by the input motion handler.
    pub edge_hover: Option<EdgeHover>,

    /// An in-progress edge drag (ghost-only; the panel resizes on release). Set by
    /// the input press handler, updated by [`grabs::EdgeResizeGrab`], drawn by the
    /// render path, cleared on release.
    pub edge_drag_ghost: Option<EdgeDragGhost>,

    /// Edge double-click maximize/restore state for the side panel. Persists across
    /// grabs so two separate clicks can be timed into a double-click and the
    /// pre-maximize width can be restored. See [`Shell::toggle_layer_resize_maximize`].
    pub layer_maximize: Option<LayerMaximizeState>,

    /// Layer surfaces currently playing the compositor-side OPEN animation
    /// (160ms easeInOut slide-up + scale + fade). This is the DEFAULT entrance
    /// for every surface that isn't edge-sliding (see [`Shell::map_layer`]).
    pub layer_opens: Vec<layer_open::LayerOpen>,
    /// Surfaces that will play the open animation but are waiting for their first
    /// buffer commit (auto_size geometry is 0 until then, and a re-shown surface
    /// must render its first frame before it fades in), with the instant they
    /// started waiting. Moved to `layer_opens` when the surface commits a buffer
    /// with real content (see `activate_pending_fade_in`).
    pending_layer_opens: std::collections::HashMap<ObjectId, Instant>,
    /// Surfaces that have completed an entrance at least once.
    ///
    /// A first show is deferred until the client commits real content, because
    /// layer-shell toolkits map with a buffer-less commit and a 1-2px
    /// placeholder while they resolve auto-size — animating those spends the
    /// entrance on nothing. But the deferral is only ever resolved from the
    /// commit handler, so a surface that is shown again and has nothing new to
    /// draw never commits, never activates, and stays held at alpha 0 forever:
    /// hidden for good, from the client's point of view, with no way back.
    ///
    /// Once a surface has opened once we know it renders real content, so every
    /// later show animates immediately and no longer depends on the client
    /// happening to produce a frame.
    layer_opened_once: std::collections::HashSet<ObjectId>,

    /// Layer surfaces currently playing the compositor-side CLOSE animation (the
    /// reverse of the open: 160ms easeInOut slide-down + scale-down + fade-out).
    /// The DEFAULT exit for every non-edge-sliding surface, triggered when it is
    /// hidden via the `layer_surface_visibility` protocol; the surface stays
    /// alive and rendered until the animation completes (then it's hidden, and
    /// the client typically destroys it shortly after).
    pub layer_closes: Vec<layer_open::LayerClose>,
    /// All currently-mapped surface IDs using the fade+rise (open/close)
    /// transition — i.e. every non-edge-sliding surface — so the
    /// visibility-protocol hide path plays the close (slide-down) animation
    /// instead of a plain cross-fade. Edge-sliding side panels (the chat panel,
    /// the dock) are NOT in this set; they animate via `layer_slides`.
    rise_surfaces: std::collections::HashSet<ObjectId>,

    /// Per-surface show/hide transition requested via the
    /// `layer_surface_visibility` protocol (`set_transition`). `Fade` forces the
    /// fade+rise animation even on an edge-anchored surface that would otherwise
    /// slide; `Slide` forces the edge slide (the dock). Surfaces absent from this
    /// map get the default: a left/right edge-anchored surface slides, everything
    /// else fades + rises.
    layer_transitions: std::collections::HashMap<
        ObjectId,
        crate::wayland::protocols::layer_surface_visibility::LayerTransition,
    >,

    /// Original X11 geometry at map time (before compositor configuration).
    /// Used to compute correct relative offsets for transient children.
    original_x11_positions: HashMap<X11Key, Rectangle<i32, Logical>>,

    #[cfg(feature = "debug")]
    pub debug_active: bool,
}

#[derive(Debug)]
pub struct SessionLock {
    pub ext_session_lock: ExtSessionLockV1,
    pub surfaces: HashMap<Output, LockSurface>,
    /// Outputs that still show the desktop, for the lock screen to fade in over.
    pub opening: Vec<Output>,
    /// Since when no output has a lock screen drawn on it.
    pub blank_since: Option<Instant>,
}

/// A lock screen that has drawn nothing for this long is taken for hung.
const LOCK_SCREEN_HUNG: Duration = Duration::from_secs(5);

/// What an output shows while the session is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockCover {
    LockScreen,
    Plain,
    Desktop,
}

impl SessionLock {
    pub fn drawn(surface: &LockSurface) -> bool {
        smithay::backend::renderer::utils::with_renderer_surface_state(
            surface.wl_surface(),
            |state| state.buffer().is_some(),
        )
        .unwrap_or(false)
    }

    pub fn cover(&self, output: &Output, fading_in: bool) -> LockCover {
        let drawn = self.surfaces.get(output).is_some_and(Self::drawn);
        lock_cover(drawn, fading_in, self.opening.contains(output))
    }

    /// Gives each lock screen the size its output has now, and notes when none is drawn.
    pub fn refresh(&mut self) {
        for (output, surface) in self.surfaces.iter().filter(|(_, s)| s.alive()) {
            surface.with_pending_state(|state| {
                let size = output.geometry().size;
                state.size = Some(Size::from((size.w as u32, size.h as u32)));
            });
            // Sends nothing when the size is the same.
            surface.send_configure();
        }
        if self.surfaces.values().any(Self::drawn) {
            self.blank_since = None;
        } else {
            self.blank_since.get_or_insert_with(Instant::now);
        }
    }

    pub fn is_hung(&self) -> bool {
        self.blank_since
            .is_some_and(|since| since.elapsed() >= LOCK_SCREEN_HUNG)
    }
}

fn lock_cover(drawn: bool, fading_in: bool, opening: bool) -> LockCover {
    if drawn && !fading_in {
        LockCover::LockScreen
    } else if opening {
        LockCover::Desktop
    } else {
        LockCover::Plain
    }
}

#[derive(Debug, Clone, Copy)]
pub enum WorkspaceDelta {
    Shortcut(Instant),
    Gesture {
        percentage: f64,
        forward: bool,
    },
    GestureEnd {
        start: Instant,
        spring: Spring,
        forward: bool,
    },
    /// A user-facing Workspace switch; desktops keep their spatial animation.
    Realm {
        start: Instant,
        animation: WorkspaceTransition,
        captured: bool,
    },
    /// Time-driven cross-fade (no slide): the outgoing workspace stays opaque and
    /// the incoming one fades in over it. Used for the game-mode launcher<->game
    /// switch, where each workspace is a single fullscreen surface (so alpha
    /// blending is exact, with no overlapping-window double-exposure).
    Crossfade(Instant),
    /// A window going to or leaving a desktop of its own for fullscreen. Nothing slides: both
    /// desktops stay in place, the fullscreen one on top, while the window grows from or
    /// shrinks back to its own rectangle.
    Fullscreen {
        start: Instant,
        entering: bool,
    },
    // InvalidGesture(f64), TODO
    // InvalidGestureEnd(Instant, Spring), TODO
}

impl WorkspaceDelta {
    pub fn new_gesture(forward: bool) -> Self {
        WorkspaceDelta::Gesture {
            percentage: 0.0,
            forward,
        }
    }

    pub fn new_gesture_end(delta: f64, velocity: f64, forward: bool, params: SpringParams) -> Self {
        WorkspaceDelta::GestureEnd {
            start: Instant::now(),
            forward,
            spring: Spring {
                from: delta,
                to: 1.0,
                initial_velocity: velocity,
                params,
            },
        }
    }

    pub fn new_shortcut() -> Self {
        WorkspaceDelta::Shortcut(Instant::now())
    }

    /// A shortcut back to the desktop a shortcut slide is leaving starts at the mirrored
    /// time, so both desktops turn around where they are instead of jumping.
    pub fn reversing(self, cut: Option<(usize, WorkspaceDelta)>, to: usize, run: Duration) -> Self {
        match (cut, self) {
            (Some((from, WorkspaceDelta::Shortcut(started))), WorkspaceDelta::Shortcut(now))
                if from == to =>
            {
                let left = run.saturating_sub(now.saturating_duration_since(started));
                WorkspaceDelta::Shortcut(now.checked_sub(left).unwrap_or(now))
            }
            _ => self,
        }
    }

    pub fn new_crossfade() -> Self {
        WorkspaceDelta::Crossfade(Instant::now())
    }

    pub fn new_fullscreen(entering: bool) -> Self {
        WorkspaceDelta::Fullscreen {
            start: Instant::now(),
            entering,
        }
    }

    pub fn is_animating(&self) -> bool {
        matches!(
            self,
            WorkspaceDelta::Shortcut(_)
                | WorkspaceDelta::GestureEnd { .. }
                | WorkspaceDelta::Crossfade(_)
                | WorkspaceDelta::Realm { .. }
                | WorkspaceDelta::Fullscreen { .. }
        )
    }

    /// Whether the switch moves desktops sideways rather than fading.
    pub fn slides(&self) -> bool {
        matches!(
            self,
            WorkspaceDelta::Shortcut(_) | WorkspaceDelta::GestureEnd { .. }
        )
    }

    /// Whether the desktop being left is drawn over the one being shown.
    pub fn outgoing_on_top(&self) -> bool {
        matches!(
            self,
            WorkspaceDelta::Fullscreen {
                entering: false,
                ..
            }
        )
    }
}

pub(crate) fn realm_transition_duration(
    animation: WorkspaceTransition,
    motion: Motion,
) -> Duration {
    match animation {
        WorkspaceTransition::Fade => motion.realm_fade,
        WorkspaceTransition::Shatter => motion.realm_shatter,
    }
}

pub(crate) fn realm_window_alphas(
    animation: WorkspaceTransition,
    progress: f32,
    captured: bool,
) -> (f32, f32) {
    let progress = if progress.is_finite() {
        progress.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if animation == WorkspaceTransition::Shatter {
        return if captured { (0.0, 1.0) } else { (1.0, 0.0) };
    }
    let reveal = progress.clamp(0.0, 1.0);
    let reveal = ease(EaseInOutCubic, 0.0, 1.0, reveal);
    (1.0 - reveal, reveal)
}

fn realm_transition_seed(from: &str, to: &str) -> f32 {
    let mut hash = 2_166_136_261u32;
    for byte in from.bytes().chain([0xff]).chain(to.bytes()) {
        hash = (hash ^ u32::from(byte)).wrapping_mul(16_777_619);
    }
    hash as f32 / u32::MAX as f32
}

/// A realm switch in flight.
///
/// Kept on `Shell` rather than on a `WorkspaceSet`, because the two sides of
/// this transition live in *different* realms — a set only knows about its own
/// desktops, so it has nowhere to record that the screen came from elsewhere.
#[derive(Debug, Clone)]
pub struct RealmTransition {
    /// The realm being left, still on screen while the slide plays.
    pub from: String,
    pub started: Instant,
    /// Collection direction, used to move the shatter's impact point.
    pub forward: bool,
    pub animation: WorkspaceTransition,
    effects: HashMap<Output, RealmEffect>,
    seed: f32,
}

#[derive(Debug, Clone)]
struct RealmEffect {
    id: Id,
    captured: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Debug)]
pub struct WorkspaceSet {
    previously_active: Option<(usize, WorkspaceDelta)>,
    /// A shortcut on past the desktop a shortcut slide heads to: that desktop and the
    /// slide's start. The slide arrives there, then carries on to `active`.
    onward: Option<(usize, Instant)>,
    pub active: usize,
    pub group: WorkspaceGroupHandle,
    tiling_enabled: bool,
    output: Output,
    theme: crate::comp_theme::CompTheme,
    appearance: AppearanceConfig,
    pub sticky_layer: FloatingLayout,
    pub minimized_windows: Vec<MinimizedWindow>,
    pub workspaces: Vec<Workspace>,
}

fn create_workspace(
    state: &mut WorkspaceUpdateGuard<'_, State>,
    output: &Output,
    group_handle: &WorkspaceGroupHandle,
    active: bool,
    tiling: bool,
    theme: crate::comp_theme::CompTheme,
    appearance: AppearanceConfig,
) -> Workspace {
    let workspace_handle = state
        .create_workspace(
            group_handle,
            if tiling {
                TilingState::TilingEnabled
            } else {
                TilingState::FloatingOnly
            },
            // TODO Set id for persistent workspaces
            None,
        )
        .unwrap();
    if active {
        state.add_workspace_state(&workspace_handle, WState::Active);
    }
    state.set_workspace_capabilities(&workspace_handle, desktop_capabilities(false, false));
    Workspace::new(
        workspace_handle,
        output.clone(),
        tiling,
        theme.clone(),
        appearance,
    )
}

fn create_workspace_from_pinned(
    pinned: &PinnedWorkspace,
    state: &mut WorkspaceUpdateGuard<'_, State>,
    output: &Output,
    group_handle: &WorkspaceGroupHandle,
    active: bool,
    theme: crate::comp_theme::CompTheme,
    appearance: AppearanceConfig,
) -> Workspace {
    let workspace_handle = state
        .create_workspace(
            group_handle,
            if pinned.tiling_enabled {
                TilingState::TilingEnabled
            } else {
                TilingState::FloatingOnly
            },
            pinned.id.clone(),
        )
        .unwrap();
    state.add_workspace_state(&workspace_handle, WState::Pinned);
    if active {
        state.add_workspace_state(&workspace_handle, WState::Active);
    }
    state.set_workspace_capabilities(&workspace_handle, desktop_capabilities(false, false));

    if let Some(ref name) = pinned.name {
        state.set_workspace_name(&workspace_handle, name);
    }

    Workspace::from_pinned(
        pinned,
        workspace_handle,
        output.clone(),
        theme.clone(),
        appearance,
    )
}

/// What clients may do with a desktop. Removal and moving to another output
/// are only offered where they can happen, so a switcher offers them only there.
fn desktop_capabilities(removable: bool, assignable: bool) -> WorkspaceCapabilities {
    let mut capabilities = WorkspaceCapabilities::Activate
        | WorkspaceCapabilities::SetTilingState
        | WorkspaceCapabilities::Pin
        | WorkspaceCapabilities::Move
        | WorkspaceCapabilities::Rename;
    if removable {
        capabilities |= WorkspaceCapabilities::Remove;
    }
    if assignable {
        capabilities |= WorkspaceCapabilities::Assign;
    }
    capabilities
}

/// Move `handle` into the set that is `group`, on another output: the user
/// choosing a monitor for a desktop. Refused where desktops span outputs, for
/// a group that is not one of these sets, and for the set it is already in.
#[cfg(test)]
fn assign_desktop(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    mode: WorkspaceMode,
    handle: &WorkspaceHandle,
    group: &WorkspaceGroupHandle,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
) -> bool {
    assign_desktop_back(sets, mode, handle, group, None, workspace_state)
}

/// [`assign_desktop`], its old output showing `back` where it was on screen there.
fn assign_desktop_back(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    mode: WorkspaceMode,
    handle: &WorkspaceHandle,
    group: &WorkspaceGroupHandle,
    back: Option<&WorkspaceHandle>,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
) -> bool {
    if mode == WorkspaceMode::Global {
        return false;
    }
    let output_of = |found: &dyn Fn(&WorkspaceSet) -> bool| {
        sets.iter()
            .find(|(_, set)| found(set))
            .map(|(output, _)| output.clone())
    };
    let Some(from) = output_of(&|set| set.workspaces.iter().any(|w| w.handle == *handle)) else {
        return false;
    };
    let Some(to) = output_of(&|set| set.group == *group) else {
        return false;
    };
    migrate_desktop(sets, &from, &to, handle, back, workspace_state)
}

/// Move `handle` from `from`'s set to `to`'s, after the desktop on screen there. Where it
/// was on screen, `from` shows `back` if that is one of its desktops, else lands as
/// [`desktop_landing`] says rather than on the empty spare.
fn migrate_desktop(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    from: &Output,
    to: &Output,
    handle: &WorkspaceHandle,
    back: Option<&WorkspaceHandle>,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
) -> bool {
    if !sets.contains_key(to) || from == to {
        return false;
    }
    let Some(old_set) = sets.get_mut(from) else {
        return false;
    };
    let Some(at) = old_set.workspaces.iter().position(|w| w.handle == *handle) else {
        return false;
    };
    let shown = old_set.active == at;
    let Some(mut workspace) = old_set.remove_workspace(workspace_state, handle) else {
        return false;
    };
    if shown {
        let last_is_spare = old_set
            .workspaces
            .last()
            .is_some_and(|w| w.is_empty() && !w.pinned);
        let landing = back
            .and_then(|back| old_set.workspaces.iter().position(|w| w.handle == *back))
            .unwrap_or_else(|| desktop_landing(old_set.workspaces.len(), at, last_is_spare));
        old_set.land_on(landing, workspace_state);
    }
    let new_set = sets.get_mut(to).unwrap();
    workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
    workspace_state.move_workspace_to_group(new_set.group, workspace.handle);
    workspace.set_output(to, true);
    workspace.refresh();
    new_set.workspaces.insert(new_set.active + 1, workspace);
    new_set.update_workspace_idxs(workspace_state);
    true
}

/// Exchange `a` and `b`, desktops on two outputs: each takes the other's place
/// and, where it was on screen, shows there. One step, so neither output passes
/// through another desktop or gains a spare.
fn swap_desktops(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    mode: WorkspaceMode,
    a: &WorkspaceHandle,
    b: &WorkspaceHandle,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
) -> bool {
    if mode == WorkspaceMode::Global {
        return false;
    }
    let place = |handle: &WorkspaceHandle| {
        sets.iter().enumerate().find_map(|(set_idx, (_, set))| {
            let idx = set.workspaces.iter().position(|w| w.handle == *handle)?;
            Some((set_idx, idx))
        })
    };
    let (Some((set_a, idx_a)), Some((set_b, idx_b))) = (place(a), place(b)) else {
        return false;
    };
    if set_a == set_b {
        return false;
    }
    let (out_a, out_b) = (
        sets.get_index(set_a).unwrap().0.clone(),
        sets.get_index(set_b).unwrap().0.clone(),
    );
    let (group_a, group_b) = (sets[set_a].group, sets[set_b].group);
    let mut from_a = sets[set_a].workspaces.remove(idx_a);
    let mut from_b = sets[set_b].workspaces.remove(idx_b);
    for (workspace, output, group, active) in [
        (&mut from_a, &out_b, group_b, sets[set_b].active == idx_b),
        (&mut from_b, &out_a, group_a, sets[set_a].active == idx_a),
    ] {
        workspace_state.move_workspace_to_group(group, workspace.handle);
        if active {
            workspace_state.add_workspace_state(&workspace.handle, WState::Active);
        } else {
            workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
        }
        workspace.set_output(output, true);
        workspace.refresh();
    }
    sets[set_a].workspaces.insert(idx_a, from_b);
    sets[set_b].workspaces.insert(idx_b, from_a);
    sets[set_a].update_workspace_idxs(workspace_state);
    sets[set_b].update_workspace_idxs(workspace_state);
    true
}

/// Where desktop `on`, shown on `was` before desktops moved, is now: its output and index
/// there, when it went to another output.
fn moved_desktop_place(
    sets: &IndexMap<Output, WorkspaceSet>,
    on: &WorkspaceHandle,
    was: &Output,
) -> Option<(Output, usize)> {
    sets.iter().find_map(|(output, set)| {
        let idx = set.workspaces.iter().position(|w| w.handle == *on)?;
        (output != was).then(|| (output.clone(), idx))
    })
}

/// Re-home the fullscreen desktops in `homes` (desktop, home) that are among `moved` and
/// whose home stayed on another output: the desktop before it there (after it, for the
/// first), or that one's own home when it is a fullscreen desktop too. Returns those left
/// alone on their output, which have no home.
fn rehome_moved_desktops(
    sets: &IndexMap<Output, WorkspaceSet>,
    moved: &[WorkspaceHandle],
    homes: &mut [(WorkspaceHandle, WorkspaceHandle)],
) -> Vec<WorkspaceHandle> {
    let mut orphans = Vec::new();
    for i in 0..homes.len() {
        let (desktop, home) = homes[i];
        if !moved.contains(&desktop) {
            continue;
        }
        let Some(set) = sets
            .values()
            .find(|set| set.workspaces.iter().any(|w| w.handle == desktop))
        else {
            continue;
        };
        let in_set = |handle: &WorkspaceHandle| set.workspaces.iter().any(|w| w.handle == *handle);
        if in_set(&home) {
            continue;
        }
        let at = set
            .workspaces
            .iter()
            .position(|w| w.handle == desktop)
            .unwrap();
        let neighbour = at
            .checked_sub(1)
            .or_else(|| (at + 1 < set.workspaces.len()).then_some(at + 1))
            .map(|idx| set.workspaces[idx].handle);
        match neighbour {
            Some(neighbour) => {
                let shared = homes
                    .iter()
                    .find(|(d, _)| *d == neighbour)
                    .map(|(_, h)| *h)
                    .filter(|h| *h != desktop && in_set(h));
                homes[i].1 = shared.unwrap_or(neighbour);
            }
            None => orphans.push(desktop),
        }
    }
    orphans
}

/// Where a window leaving fullscreen on its own `desktop` goes: `home` while it shares the
/// desktop's output, else the desktop beside it there, so a moved window stays where it went.
fn own_desktop_return(
    sets: &IndexMap<Output, WorkspaceSet>,
    desktop: &WorkspaceHandle,
    home: &WorkspaceHandle,
) -> Option<WorkspaceHandle> {
    let holds = |set: &WorkspaceSet, handle: &WorkspaceHandle| {
        set.workspaces.iter().position(|w| w.handle == *handle)
    };
    let Some((set, at)) = sets
        .values()
        .find_map(|set| holds(set, desktop).map(|at| (set, at)))
    else {
        return sets
            .values()
            .any(|set| holds(set, home).is_some())
            .then_some(*home);
    };
    if holds(set, home).is_some() {
        return Some(*home);
    }
    let beside = at
        .checked_sub(1)
        .or_else(|| (at + 1 < set.workspaces.len()).then_some(at + 1))
        .unwrap_or(at);
    Some(set.workspaces[beside].handle)
}

/// Of a crossing pair, the fullscreen window's own desktop to move alone, and the other one
/// that stays: an empty desktop traded for it would be left on screen where it was.
fn own_desktop_moves_alone(
    a: &WorkspaceHandle,
    b: &WorkspaceHandle,
    own: impl Fn(&WorkspaceHandle) -> bool,
    empty: impl Fn(&WorkspaceHandle) -> bool,
) -> Option<(WorkspaceHandle, WorkspaceHandle)> {
    [(a, b), (b, a)]
        .into_iter()
        .find(|(moving, stays)| own(moving) && !own(stays) && empty(stays))
        .map(|(moving, stays)| (*moving, *stays))
}

/// Pairs of `assigns` (desktop, group it is given) where each desktop goes to
/// the other's group: a client's swap, kept whole rather than run as two moves.
pub fn crossing_assigns<G: PartialEq + Copy>(
    assigns: &[(WorkspaceHandle, G)],
    group_of: impl Fn(&WorkspaceHandle) -> Option<G>,
) -> Vec<(WorkspaceHandle, WorkspaceHandle)> {
    let mut pairs = Vec::new();
    let mut used = vec![false; assigns.len()];
    for i in 0..assigns.len() {
        for j in i + 1..assigns.len() {
            if used[i] || used[j] {
                continue;
            }
            let ((a, to_a), (b, to_b)) = (assigns[i], assigns[j]);
            if group_of(&a) == Some(to_b) && group_of(&b) == Some(to_a) && to_a != to_b {
                used[i] = true;
                used[j] = true;
                pairs.push((a, b));
            }
        }
    }
    pairs
}

/// A desktop's name: its own, else "Main" for the first and "Desktop N" after it.
pub fn desktop_label(idx: usize, name: Option<&str>) -> String {
    match name.filter(|name| !name.is_empty()) {
        Some(name) => name.to_owned(),
        None if idx == 0 => crate::fl!("desktop-main"),
        None => {
            let number = idx as u64 + 1;
            crate::dbus::notifications::plain(crate::fl!("desktop-numbered", number = number))
        }
    }
}

/// One desktop the Move to Desktop chooser offers.
#[derive(Debug, Clone, PartialEq)]
pub struct DesktopChoice {
    pub handle: WorkspaceHandle,
    pub label: String,
    pub windows: usize,
    pub current: bool,
}

/// The chooser's rows for desktops `(handle, name, windows)`, the window being on
/// `current`. The empty spare that dynamic desktops keep is "New desktop" instead.
fn desktop_choices(
    desktops: &[(WorkspaceHandle, Option<String>, usize)],
    current: &WorkspaceHandle,
    dynamic: bool,
) -> Vec<DesktopChoice> {
    let spare = dynamic && desktops.len() > 1 && desktops.last().is_some_and(|d| d.2 == 0);
    let listed = if spare {
        &desktops[..desktops.len() - 1]
    } else {
        desktops
    };
    listed
        .iter()
        .enumerate()
        .map(|(idx, (handle, name, windows))| DesktopChoice {
            handle: *handle,
            label: desktop_label(idx, name.as_deref()),
            windows: *windows,
            current: handle == current,
        })
        .collect()
}

/// Whether the desktop an output showed comes on screen where it moves when the output goes:
/// in place of an empty desktop, or when it holds a fullscreen window the user was looking at.
fn moved_desktop_comes_on_screen(was_shown: bool, shown_is_empty: bool, fullscreen: bool) -> bool {
    was_shown && (shown_is_empty || fullscreen)
}

/// Put `workspace`'s fullscreen window on top for `seat`, so the focus fixup hands it the
/// keyboard and nothing of the shell is drawn over it.
fn raise_fullscreen_for(workspace: &mut Workspace, seat: &Seat<State>, output: &Output) {
    if let Some(surface) = workspace.get_fullscreen(seat).map(|f| f.surface.clone()) {
        workspace.focus_stack.get_mut(seat).append(surface);
    }
    // A seat on another screen keeps it.
    if &seat.active_output() == output {
        seat.set_focused_output(Some(output));
        seat.set_window_output(Some(output));
    }
}

/// Whether `workspace`'s fullscreen window owns `output`'s screen, for the Top layer and
/// for auto-hide alike, so the shell is never drawn over a window that hides the panel.
pub(crate) fn fullscreen_holds_screen(
    workspace: &Workspace,
    seat: &Seat<State>,
    output: &Output,
    game_mode_exclusive: bool,
) -> bool {
    let Some(fullscreen) = workspace.get_fullscreen(seat) else {
        return game_mode_exclusive;
    };
    let focus = seat
        .get_keyboard()
        .and_then(|keyboard| keyboard.current_focus());
    let focus_held = matches!(
        &focus,
        Some(KeyboardFocusTarget::Fullscreen(surface)) if surface == &fullscreen.surface
    );
    let shell_grabs_keyboard = matches!(&focus, Some(KeyboardFocusTarget::LayerSurface(layer)) if {
        let data = layer.cached_state();
        data.layer != Layer::Overlay
            && data.keyboard_interactivity == KeyboardInteractivity::Exclusive
            && layer_map_for_output(output).layers().any(|l| l == layer)
    });
    auto_hide::ScreenOwnership {
        game_mode_exclusive,
        focus_held,
        fullscreen_on_top: workspace.fullscreen_on_top(seat),
        shell_grabs_keyboard,
        overview_is_open: crate::utils::quirks::workspace_overview_is_open(output),
    }
    .fullscreen_holds_screen()
}

/// Only sessions that run workspaces give fullscreen a desktop of its own.
fn fullscreen_moves_to_own_desktop(workspaces: bool, game_here: bool) -> bool {
    workspaces && !game_here
}

/// A window opening straight into fullscreen keeps an empty desktop, and
/// otherwise gets one of its own as if it went fullscreen later.
fn opens_on_own_desktop(moves: bool, others_there: bool) -> bool {
    moves && others_there
}

/// The fullscreen window a desktop moving off a removed output becomes the own desktop of:
/// one it holds alone, so the desktop goes when the window closes or leaves fullscreen.
fn moved_fullscreen_owner(workspace: &Workspace) -> Option<CosmicSurface> {
    let fullscreen: Vec<_> = workspace
        .get_fullscreen_surfaces()
        .map(|f| f.surface.clone())
        .collect();
    let others = workspace.mapped().count() + workspace.minimized_windows.len();
    fullscreen_owns_moved_desktop(others, fullscreen.len())
        .then(|| fullscreen.into_iter().next())
        .flatten()
}

fn fullscreen_owns_moved_desktop(other_windows: usize, fullscreen_windows: usize) -> bool {
    other_windows == 0 && fullscreen_windows == 1
}

/// What a fullscreen window's own desktop is called: the window's title, or its app's name
/// until the title arrives.
fn fullscreen_desktop_name(title: String, app_name: impl FnOnce() -> Option<String>) -> String {
    if title.trim().is_empty() {
        app_name().unwrap_or(title)
    } else {
        title
    }
}

/// The window a new one belongs with: a dialog's parent, the X11 window it is transient for,
/// or the surface it is embedded in, with the desktop that holds it when one does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parent {
    None,
    On(WorkspaceHandle),
    Elsewhere,
}

/// Where a window that would open on the game's desktop goes while a game has the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverGame {
    Stays,
    /// With its parent on another desktop, which is not brought on screen.
    WithParent(WorkspaceHandle),
    /// An empty desktop beside the game's, brought on screen.
    Beside,
}

/// Only an app's own new window leaves the game: a window with a parent goes with that parent,
/// so a dialog never takes the screen from the game.
fn over_game(app: bool, parent: Parent, game: WorkspaceHandle) -> OverGame {
    match parent {
        Parent::On(desktop) if desktop != game => OverGame::WithParent(desktop),
        Parent::On(_) | Parent::Elsewhere => OverGame::Stays,
        Parent::None if app => OverGame::Beside,
        Parent::None => OverGame::Stays,
    }
}

/// Where an app's new window that would open on another app's fullscreen desktop goes: the
/// desktop that one came from. Its own app's windows and dialogs stay with it.
fn off_fullscreen_desktop(
    app: bool,
    parent: Parent,
    same_app: bool,
    home: WorkspaceHandle,
) -> Option<WorkspaceHandle> {
    (app && parent == Parent::None && !same_app).then_some(home)
}

/// The empty desktop of `desktops` (each with whether it is empty) that an app opening over
/// the game on `game` takes: the nearest after the game's, else the nearest before it.
fn empty_desktop_beside(
    desktops: &[(WorkspaceHandle, bool)],
    game: &WorkspaceHandle,
) -> Option<WorkspaceHandle> {
    let at = desktops.iter().position(|(handle, _)| handle == game)?;
    desktops[at + 1..]
        .iter()
        .chain(desktops[..at].iter().rev())
        .find(|(_, empty)| *empty)
        .map(|(handle, _)| *handle)
}

/// Whether an output switches to the desktop a window opening fullscreen was
/// given: when the desktop it opened over is the one that output shows, whichever
/// output the pointer is on.
fn shows_its_fullscreen_desktop(showing: WorkspaceHandle, opened_over: WorkspaceHandle) -> bool {
    showing == opened_over
}

/// Insert a desktop named `name` at `idx` of `output`'s set. Desktops that span
/// outputs get it on every output, so their sets stay index-aligned.
fn insert_desktop(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    mode: WorkspaceMode,
    output: &Output,
    idx: usize,
    name: &str,
    state: &mut WorkspaceUpdateGuard<State>,
) -> Option<WorkspaceHandle> {
    let handle = sets
        .get_mut(output)?
        .insert_workspace(idx, name.to_owned(), state);
    if mode == WorkspaceMode::Global {
        for (_, set) in sets.iter_mut().filter(|(other, _)| *other != output) {
            set.insert_workspace(idx, name.to_owned(), state);
        }
    }
    Some(handle)
}

/// Remove the desktop at `idx`, its windows going to `home`, or to `fallback`
/// when the home is gone. Returns where they went.
fn fold_desktop(
    set: &mut WorkspaceSet,
    idx: usize,
    home: Option<&WorkspaceHandle>,
    fallback: usize,
    state: &mut WorkspaceUpdateGuard<State>,
    seats: &[Seat<State>],
) -> Option<usize> {
    let handle = set.workspaces.get(idx)?.handle;
    let workspace = set.remove_workspace(state, &handle)?;
    let into = home
        .and_then(|home| set.workspaces.iter().position(|w| &w.handle == home))
        .unwrap_or(fallback.min(set.workspaces.len().saturating_sub(1)));
    if workspace.is_empty() {
        state.remove_workspace(workspace.handle);
    } else {
        merge_workspaces(workspace, &mut set.workspaces[into], state, seats);
        set.workspaces[into].refresh();
    }
    Some(into)
}

/// Remove `handle` from the set holding it, or `None` when no set does. A
/// desktop with windows hands them to the one before it (after it, for the
/// first) and an output showing it follows them there; an empty one's output
/// lands as [`desktop_landing`] says.
fn remove_desktop_in(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    dynamic: bool,
    handle: &WorkspaceHandle,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    seats: &[Seat<State>],
) -> Option<bool> {
    let set = sets
        .values_mut()
        .find(|set| set.workspaces.iter().any(|w| w.handle == *handle))?;
    let idx = set.workspaces.iter().position(|w| w.handle == *handle)?;
    if set.workspaces.len() == 1 {
        return Some(false);
    }
    let shown = set.active == idx;
    let Some(workspace) = set.remove_workspace(workspace_state, handle) else {
        return Some(false);
    };
    let landing = if workspace.is_empty() {
        // The set's removal only moves a desktop between sets; the
        // protocol object is retired here, or clients keep listing it.
        workspace_state.remove_workspace(workspace.handle);
        let last_is_spare = dynamic
            && set
                .workspaces
                .last()
                .is_some_and(|w| w.is_empty() && !w.pinned);
        desktop_landing(set.workspaces.len(), idx, last_is_spare)
    } else {
        let into = idx.saturating_sub(1);
        merge_workspaces(workspace, &mut set.workspaces[into], workspace_state, seats);
        set.workspaces[into].refresh();
        into
    };
    if shown {
        set.land_on(landing, workspace_state);
    }
    Some(true)
}

/// After a window moved from `from` to `to`: when that emptied the desktop on
/// screen, show `to` at once, so the set's pruning takes the empty one away as
/// it does any it is not showing. `true` when it landed.
fn leave_emptied_desktop(
    sets: &mut IndexMap<Output, WorkspaceSet>,
    global: bool,
    from: &WorkspaceHandle,
    to: &WorkspaceHandle,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    xdg_activation_state: &XdgActivationState,
) -> bool {
    let Some(set) = sets
        .values()
        .find(|set| set.workspaces.iter().any(|w| w.handle == *from))
    else {
        return false;
    };
    let (Some(idx), Some(into)) = (
        set.workspaces.iter().position(|w| w.handle == *from),
        set.workspaces.iter().position(|w| w.handle == *to),
    ) else {
        return false;
    };
    if set.active != idx || !set.workspaces[idx].can_auto_remove(xdg_activation_state) {
        return false;
    }
    // Global desktops move together: every output shows the same index.
    for set in sets.values_mut() {
        if global || set.workspaces.get(idx).is_some_and(|w| w.handle == *from) {
            set.land_on(into, workspace_state);
        }
    }
    true
}

/// Where an output lands when the desktop it showed, at `removed`, is gone
/// and `len` are left: the next desktop, else the one before, and the empty
/// spare that ends a dynamic set only when there is no other.
fn desktop_landing(len: usize, removed: usize, last_is_spare: bool) -> usize {
    let spare = last_is_spare.then(|| len - 1);
    if removed < len && Some(removed) != spare {
        removed
    } else if removed > 0 {
        removed - 1
    } else {
        len - 1
    }
}

/// What a fullscreen desktop's set looks like, for [`fullscreen_desktop_step`].
#[derive(Debug, Clone, Copy)]
struct FullscreenDesktopFacts {
    /// Its window is alive and still fullscreen on it.
    owner_here: bool,
    /// A window on it is still animating out of fullscreen.
    leaving: bool,
    desktop: usize,
    home: Option<usize>,
    /// How many desktops its set has.
    len: usize,
    active: usize,
    previously_active: Option<usize>,
    /// Its realm is the one on screen.
    on_screen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FullscreenDesktopStep {
    Keep,
    /// Switch to the desktop at this index.
    Show(usize),
    /// Let an animation finish first.
    Wait,
    /// Remove it, its windows going to the desktop at this index when the home is gone.
    Fold(usize),
    /// Keep it as an ordinary desktop: it is its own home, alone on the output it was moved to.
    Release,
}

/// The desktop beside the one at `idx`: the one before, or after the first.
fn desktop_beside(idx: usize) -> usize {
    idx.checked_sub(1).unwrap_or(1)
}

fn fullscreen_desktop_step(facts: FullscreenDesktopFacts) -> FullscreenDesktopStep {
    let neighbour = facts.desktop.saturating_sub(1);
    if facts.owner_here {
        FullscreenDesktopStep::Keep
    } else if facts.home == Some(facts.desktop) {
        FullscreenDesktopStep::Release
    } else if facts.on_screen && facts.active == facts.desktop && facts.len > 1 {
        FullscreenDesktopStep::Show(facts.home.unwrap_or(desktop_beside(facts.desktop)))
    } else if facts.leaving || facts.previously_active == Some(facts.desktop) {
        FullscreenDesktopStep::Wait
    } else {
        FullscreenDesktopStep::Fold(neighbour)
    }
}

/// Which of an output's `desktops` to show when it returns: the one it showed when it left.
fn returning_desktop(desktops: &[Workspace], left_on_screen: &[WorkspaceHandle]) -> Option<usize> {
    desktops
        .iter()
        .position(|w| left_on_screen.contains(&w.handle))
}

/// Fold `workspace` into `into`, moving every window across and dropping the now-empty
/// workspace from the protocol.
///
/// Both workspaces must already sit on the same output: call [`Workspace::set_output`] on
/// `workspace` first, so the per-output toplevel bookkeeping is already correct by the time
/// we get here.
fn merge_workspaces(
    mut workspace: Workspace,
    into: &mut Workspace,
    workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    seats: &[Seat<State>],
) {
    // Re-parent the toplevel -> workspace association for everything we are about to move.
    // Collect first and de-duplicate: a maximized tiled window is mapped in both layers, and a
    // surface part-way through un-fullscreening is in `fullscreen_surfaces` as well as its
    // layer. `toplevel_enter_workspace` is a bare `Vec::push` with no dedup of its own, so
    // visiting a surface twice would emit `ext_workspace_enter` twice for it.
    let mut moving = Vec::new();
    let note = |toplevel: CosmicSurface, moving: &mut Vec<CosmicSurface>| {
        if !moving.contains(&toplevel) {
            moving.push(toplevel);
        }
    };
    for element in workspace.mapped() {
        for (toplevel, _) in element.windows() {
            note(toplevel, &mut moving);
        }
    }
    for minimized in &workspace.minimized_windows {
        for toplevel in minimized.windows() {
            note(toplevel, &mut moving);
        }
    }
    for fullscreen in &workspace.fullscreen_surfaces {
        note(fullscreen.surface.clone(), &mut moving);
    }
    for toplevel in &moving {
        toplevel_leave_workspace(toplevel, &workspace.handle);
        toplevel_enter_workspace(toplevel, &into.handle);
    }

    // Carry the per-seat focus history across. Without this the moved windows are absent from
    // `into`'s focus stack, and every lookup that resolves through it - `get_fullscreen` most
    // notably - stops finding them. `FocusStack::iter` yields newest-first and `append` pushes
    // onto the top, so walk it in reverse to preserve the relative order.
    for seat in seats {
        let previous = workspace
            .focus_stack
            .get(seat)
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        // Whatever held the top of `into`'s stack keeps it. `Workspace::render` gates the
        // fullscreen render path on `focus_stack.last()`, so letting the departing output's
        // most-recent window win would drop a live fullscreen - a game, in practice - behind
        // the windows we just merged in.
        let keep_on_top = into.focus_stack.get(seat).last().cloned();
        let mut stack = into.focus_stack.get_mut(seat);
        for target in previous.into_iter().rev() {
            stack.append(target);
        }
        if let Some(target) = keep_on_top {
            stack.append(target);
        }
    }

    into.minimized_windows
        .append(&mut workspace.minimized_windows);
    into.fullscreen_surfaces
        .append(&mut workspace.fullscreen_surfaces);
    into.tiling_layer.merge(workspace.tiling_layer);
    into.floating_layer.merge(workspace.floating_layer);
    workspace_state.remove_workspace(workspace.handle);
}

impl WorkspaceSet {
    fn new(
        state: &mut WorkspaceUpdateGuard<'_, State>,
        output: &Output,
        tiling_enabled: bool,
        theme: &crate::comp_theme::CompTheme,
        appearance: AppearanceConfig,
    ) -> WorkspaceSet {
        let group_handle = state.create_workspace_group();
        let sticky_layer = FloatingLayout::new(theme.clone(), appearance, output);

        WorkspaceSet {
            previously_active: None,
            onward: None,
            active: 0,
            group: group_handle,
            tiling_enabled,
            theme: theme.clone(),
            sticky_layer,
            minimized_windows: Vec::new(),
            workspaces: Vec::new(),
            output: output.clone(),
            appearance,
        }
    }

    fn activate(
        &mut self,
        idx: usize,
        workspace_delta: WorkspaceDelta,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<bool, InvalidWorkspaceIndex> {
        if idx >= self.workspaces.len() {
            return Err(InvalidWorkspaceIndex);
        }

        // Animate if workspaces overview isn't open; reduced motion cuts a slide.
        let layer_map = layer_map_for_output(&self.output);
        let animate = !(layer_map
            .layers()
            .any(|l| l.namespace() == WORKSPACE_OVERVIEW_NAMESPACE)
            || (self.theme.reduced_motion && workspace_delta.slides()));

        if self.active != idx {
            let old_active = self.active;
            state.remove_workspace_state(&self.workspaces[old_active].handle, WState::Active);
            state.remove_workspace_state(&self.workspaces[old_active].handle, WState::Urgent);
            state.remove_workspace_state(&self.workspaces[idx].handle, WState::Urgent);
            state.add_workspace_state(&self.workspaces[idx].handle, WState::Active);
            let dbg_crossfade = matches!(workspace_delta, WorkspaceDelta::Crossfade(_));
            let shown = self.shown();
            self.onward = None;
            let run = self.theme.motion.animation;
            self.previously_active = if animate {
                match (self.previously_active, workspace_delta) {
                    (
                        Some((previous, delta @ WorkspaceDelta::Crossfade(start))),
                        WorkspaceDelta::Crossfade(_),
                    ) if previous != idx && start.elapsed() < self.theme.motion.game_crossfade => {
                        // Replacement windows must keep the original outgoing scene.
                        Some((previous, delta))
                    }
                    // Back to the desktop the slide heads to: it just carries on.
                    (
                        Some((from, slide @ WorkspaceDelta::Shortcut(_))),
                        WorkspaceDelta::Shortcut(_),
                    ) if idx == shown => Some((from, slide)),
                    // On past it, the same way: let the slide arrive, then go on from there.
                    (
                        Some((from, slide @ WorkspaceDelta::Shortcut(start))),
                        WorkspaceDelta::Shortcut(_),
                    ) if (from < shown) == (shown < idx) && start.elapsed() < run => {
                        self.onward = Some((shown, start));
                        Some((from, slide))
                    }
                    (cut, delta) => Some((shown, delta.reversing(cut, idx, run))),
                }
            } else {
                None
            };
            self.active = idx;
            // Grey-slide anchor (bug 1): the moment a slide/crossfade to another
            // workspace begins. If the incoming workspace's game surface has no first
            // frame yet, this is when the empty grey workspace starts animating in.
            tracing::debug!(
                target: crate::logger::GAMING_TARGET,
                output = %self.output.name(),
                from = old_active,
                to = idx,
                crossfade = dbg_crossfade,
                animate,
                "workspace transition start"
            );
            Ok(true)
        } else {
            // snap to workspace, when in between workspaces due to swipe gesture
            if let Some((p_idx, p_delta)) = self.previously_active {
                if matches!(
                    (p_delta, workspace_delta),
                    (WorkspaceDelta::Crossfade(_), WorkspaceDelta::Crossfade(_))
                ) {
                    return Ok(false);
                }
                if matches!(p_delta, WorkspaceDelta::Gesture { .. })
                    && matches!(workspace_delta, WorkspaceDelta::GestureEnd { .. })
                {
                    self.previously_active = Some((p_idx, workspace_delta));
                } else {
                    self.previously_active = None;
                }
                return Ok(true);
            }
            Ok(false)
        }
    }

    /// The desktop a running slide brings in: the one it passes on the way, else `active`.
    fn shown(&self) -> usize {
        match (self.onward, self.previously_active) {
            (Some((via, leg)), Some((_, WorkspaceDelta::Shortcut(start)))) if leg == start => via,
            _ => self.active,
        }
    }

    /// Show the desktop at `idx` at once: the one on screen is gone, so
    /// there is nothing to slide from.
    fn land_on(&mut self, idx: usize, state: &mut WorkspaceUpdateGuard<'_, State>) {
        if idx >= self.workspaces.len() {
            return;
        }
        if idx != self.active {
            state.remove_workspace_state(&self.workspaces[self.active].handle, WState::Active);
            state.remove_workspace_state(&self.workspaces[idx].handle, WState::Urgent);
            state.add_workspace_state(&self.workspaces[idx].handle, WState::Active);
            self.active = idx;
        }
        self.previously_active = None;
    }

    fn activate_previous(
        &mut self,
        workspace_delta: WorkspaceDelta,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<bool, InvalidWorkspaceIndex> {
        if let Some((idx, _)) = self.previously_active {
            return self.activate(idx, workspace_delta, state);
        }
        Err(InvalidWorkspaceIndex)
    }

    fn update_workspace_delta(&mut self, delta: f64, forward: bool) {
        let easing = delta.clamp(0.0, GESTURE_MAX_LENGTH).abs() / GESTURE_MAX_LENGTH;
        if let Some((idx, _)) = self.previously_active {
            self.previously_active = Some((
                idx,
                WorkspaceDelta::Gesture {
                    percentage: easing,
                    forward,
                },
            ));
        }
    }

    fn set_output(&mut self, new_output: &Output, explicit: bool) {
        self.sticky_layer.set_output(new_output);
        for window in self.sticky_layer.windows() {
            toplevel_leave_output(&window, &self.output);
            toplevel_enter_output(&window, new_output);
        }
        for workspace in &mut self.workspaces {
            workspace.set_output(new_output, explicit);
        }
        self.output = new_output.clone();
    }

    /// When a shortcut slide arrives, end it, or start the next leg of one going on
    /// past it. Runs every frame: the general refresh is throttled, and a leg started
    /// late would begin part-way through and jump.
    fn carry_on(&mut self) {
        let Some((_, WorkspaceDelta::Shortcut(st))) = self.previously_active else {
            return;
        };
        if st.elapsed() >= self.theme.motion.animation {
            self.previously_active = match self.onward.take() {
                Some((via, leg)) if leg == st => {
                    Some((via, WorkspaceDelta::Shortcut(Instant::now())))
                }
                _ => None,
            };
        }
    }

    fn refresh(&mut self) {
        if let Some((_, start)) = self.previously_active {
            match start {
                WorkspaceDelta::Shortcut(_) => self.carry_on(),
                WorkspaceDelta::GestureEnd { start, spring, .. } => {
                    if Instant::now().duration_since(start).as_millis()
                        > spring.duration().as_millis()
                    {
                        self.previously_active = None;
                    }
                }
                WorkspaceDelta::Crossfade(st) => {
                    if Instant::now().duration_since(st).as_millis() as f32
                        >= self.theme.motion.game_crossfade.as_millis() as f32
                    {
                        self.previously_active = None;
                    }
                }
                WorkspaceDelta::Fullscreen { start, .. } => {
                    if start.elapsed() >= self.theme.motion.fullscreen {
                        self.previously_active = None;
                    }
                }
                _ => {}
            }
        } else {
            self.workspaces[self.active].refresh();
        }
        self.sticky_layer.refresh();
    }

    fn add_empty_workspace(&mut self, state: &mut WorkspaceUpdateGuard<State>) {
        let workspace = create_workspace(
            state,
            &self.output,
            &self.group,
            false,
            self.tiling_enabled,
            self.theme.clone(),
            self.appearance,
        );
        workspace_set_idx(
            state,
            self.workspaces.len() as u8 + 1,
            &workspace.handle,
            workspace.name.as_deref(),
            // this method is only used by code paths related to dynamic workspaces, so this should be fine
        );
        self.workspaces.push(workspace);
    }

    /// A new desktop named `name` at `idx`, the desktops after it moving along one.
    fn insert_workspace(
        &mut self,
        idx: usize,
        name: String,
        state: &mut WorkspaceUpdateGuard<State>,
    ) -> WorkspaceHandle {
        let mut workspace = create_workspace(
            state,
            &self.output,
            &self.group,
            false,
            self.tiling_enabled,
            self.theme.clone(),
            self.appearance,
        );
        workspace.name = Some(name);
        let handle = workspace.handle;
        let idx = idx.min(self.workspaces.len());
        self.workspaces.insert(idx, workspace);
        let shift = |i: usize| if i >= idx { i + 1 } else { i };
        self.active = shift(self.active);
        self.previously_active = self
            .previously_active
            .map(|(previous, delta)| (shift(previous), delta));
        self.onward = self.onward.map(|(via, start)| (shift(via), start));
        self.update_workspace_idxs(state);
        handle
    }

    fn ensure_last_empty(
        &mut self,
        state: &mut WorkspaceUpdateGuard<State>,
        xdg_activation_state: &XdgActivationState,
        held: &[WorkspaceHandle],
    ) {
        // add empty at the end, if necessary
        if self
            .workspaces
            .last()
            .is_none_or(|last| !last.is_empty() || last.pinned)
        {
            self.add_empty_workspace(state);
        }

        // remove other empty workspaces
        let len = self.workspaces.len();
        let kept: Vec<bool> = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, workspace)| {
                let previous_is_empty = i > 0
                    && self
                        .workspaces
                        .get(i - 1)
                        .is_some_and(|w| w.is_empty() && !w.pinned);
                // A fullscreen window's home waits for it, empty or not.
                let keep = if workspace.can_auto_remove(xdg_activation_state)
                    && !held.contains(&workspace.handle)
                {
                    // Keep empty workspace if it's active, or it's the last workspace,
                    // and the previous worspace is not both active and empty.
                    i == self.active
                        || self
                            .previously_active
                            .is_some_and(|(previous, _)| i == previous)
                        || (i == len - 1 && !(i == self.active + 1 && previous_is_empty))
                } else {
                    true
                };
                if !keep {
                    state.remove_workspace(workspace.handle);
                }
                keep
            })
            .collect();

        self.retain_workspaces(&kept);

        if kept.iter().any(|val| !(*val)) {
            self.update_workspace_idxs(state);
        }
    }

    fn update_workspace_idxs(&self, state: &mut WorkspaceUpdateGuard<'_, State>) {
        for (i, workspace) in self.workspaces.iter().enumerate() {
            workspace_set_idx(
                state,
                i as u8 + 1,
                &workspace.handle,
                workspace.name.as_deref(),
            );
        }
    }

    fn retain_workspaces(&mut self, kept: &[bool]) {
        let remap = |idx| idx - kept.iter().take(idx).filter(|keep| !**keep).count();
        self.active = remap(self.active);
        self.previously_active = self.previously_active.and_then(|(idx, delta)| {
            kept.get(idx)
                .copied()
                .unwrap_or(false)
                .then(|| (remap(idx), delta))
        });
        self.onward = self.onward.and_then(|(via, start)| {
            kept.get(via)
                .copied()
                .unwrap_or(false)
                .then(|| (remap(via), start))
        });
        let mut iter = kept.iter();
        self.workspaces.retain(|_| *iter.next().unwrap());
    }

    fn post_remove_workspace(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        previous_active_handle: &WorkspaceHandle,
    ) {
        if self.workspaces.is_empty() {
            self.add_empty_workspace(workspace_state);
        }
        self.update_workspace_idxs(workspace_state);
        self.active = self
            .workspaces
            .iter()
            .position(|w| w.handle == *previous_active_handle)
            .unwrap_or_else(|| {
                let idx = self.workspaces.len() - 1;
                let workspace = &self.workspaces[idx];
                workspace_state.add_workspace_state(&workspace.handle, WState::Active);
                idx
            });
    }

    // Remove a workspace from the set, and return it, for adding to a different
    // workspace set
    fn remove_workspace(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        handle: &WorkspaceHandle,
    ) -> Option<Workspace> {
        let previous_active_handle = self.workspaces[self.active].handle;
        let idx = self.workspaces.iter().position(|w| w.handle == *handle)?;
        let workspace = self.workspaces.remove(idx);
        self.post_remove_workspace(workspace_state, &previous_active_handle);
        Some(workspace)
    }

    // Remove all workspaces matched by the callback from the set
    fn remove_workspaces(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        cb: impl Fn(&Workspace) -> bool,
    ) -> Vec<Workspace> {
        let previous_active_handle = self.workspaces[self.active].handle;
        let (prefers, doesnt) = self.workspaces.drain(..).partition(cb);
        self.workspaces = doesnt;
        self.post_remove_workspace(workspace_state, &previous_active_handle);
        prefers
    }

    pub fn surface_geometry_offset_from_toplevel(
        &self,
        surface: &WlSurface,
    ) -> Option<(Rectangle<i32, Local>, Point<i32, Logical>)> {
        let mut root = surface.clone();

        while let Some(parent) = get_parent(&root) {
            root = parent;
        }

        while smithay::wayland::compositor::get_role(&root) == Some(XDG_POPUP_ROLE) {
            let parent = with_states(&root, |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .and_then(|m| m.lock().unwrap().parent.as_ref().cloned())
            });
            if let Some(parent) = parent {
                root = parent;
            } else {
                break;
            }
        }

        self.sticky_layer
            .mapped()
            .find(|w| {
                w.windows()
                    .any(|(w, _)| w.wl_surface().as_deref() == Some(&root))
            })
            .and_then(|w| {
                self.sticky_layer
                    .element_geometry(w)
                    .zip(w.surface_offset(surface))
            })
            .or_else(|| {
                self.workspaces.iter().find_map(|workspace| {
                    workspace
                        .get_fullscreen_surfaces()
                        .find_map(|fs| {
                            (fs.surface.wl_surface().as_deref() == Some(&root))
                                .then(|| {
                                    fs.surface.surface_offset(surface).map(|offset| {
                                        (workspace.fullscreen_geometry_for(fs), offset)
                                    })
                                })
                                .flatten()
                        })
                        .or_else(|| {
                            workspace.mapped().find_map(|w| {
                                w.windows()
                                    .any(|(w, _)| w.wl_surface().as_deref() == Some(&root))
                                    .then(|| {
                                        workspace.element_geometry(w).zip(w.surface_offset(surface))
                                    })
                                    .flatten()
                            })
                        })
                })
            })
            .or_else(|| {
                layer_map_for_output(&self.output).layers().find_map(|l| {
                    (l.wl_surface() == &root)
                        .then(|| {
                            CosmicSurface::surface_tree_offset(l.wl_surface(), surface)
                                .map(|offset| (l.geometry().as_local(), offset))
                        })
                        .flatten()
                })
            })
    }
}

/// What comes forward once a realm switch lands.
#[derive(Debug, Default)]
pub struct RealmArrival {
    pub window: Option<WlSurface>,
    pub game: Option<AwaitedGame>,
}

/// A game asked for before the switch to its workspace landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AwaitedGame {
    /// The game session whose desktop comes on screen.
    Session(u32),
    /// The registered process of a game no session is on.
    Process(u32),
}

/// The realm holding desktop `ws` when it is not the one on screen. A bound stream output's
/// set lives in the realm on screen, so a streamed game's desktop never waits for a switch.
fn realm_waited_for(
    realms: &IndexMap<String, Workspaces>,
    active: &str,
    ws: &WorkspaceHandle,
) -> Option<String> {
    (realms.iter())
        .find(|(_, realm)| realm.space_for_handle(ws).is_some())
        .map(|(id, _)| id)
        .filter(|id| *id != active)
        .cloned()
}

/// Swap `output`'s desktop set between realms `a` and `b`, with the fullscreen desktops
/// minted in each.
fn swap_realm_sets(realms: &mut IndexMap<String, Workspaces>, output: &Output, a: &str, b: &str) {
    if a == b {
        return;
    }
    let mut pair = (realms.iter_mut())
        .filter(|(id, _)| id.as_str() == a || id.as_str() == b)
        .map(|(_, realm)| realm);
    let (Some(x), Some(y)) = (pair.next(), pair.next()) else {
        return;
    };
    let (Some(x_set), Some(y_set)) = (x.sets.get_mut(output), y.sets.get_mut(output)) else {
        return;
    };
    std::mem::swap(x_set, y_set);
    let in_set = |set: Option<&WorkspaceSet>, desktop: &FullscreenDesktop| {
        set.is_some_and(|set| set.workspaces.iter().any(|w| w.handle == desktop.desktop))
    };
    let (to_y, keep_x): (Vec<_>, Vec<_>) = std::mem::take(&mut x.fullscreen_desktops)
        .into_iter()
        .partition(|d| in_set(y.sets.get(output), d));
    let (to_x, keep_y): (Vec<_>, Vec<_>) = std::mem::take(&mut y.fullscreen_desktops)
        .into_iter()
        .partition(|d| in_set(x.sets.get(output), d));
    x.fullscreen_desktops = keep_x.into_iter().chain(to_x).collect();
    y.fullscreen_desktops = keep_y.into_iter().chain(to_y).collect();
}

#[derive(Debug)]
pub struct Workspaces {
    pub sets: IndexMap<Output, WorkspaceSet>,
    backup_set: Option<WorkspaceSet>,
    pub layout: WorkspaceLayout,
    mode: WorkspaceMode,
    tiling_enabled: bool,
    autotile: bool,
    autotile_behavior: TileBehavior,
    theme: crate::comp_theme::CompTheme,
    appearance: AppearanceConfig,
    // Persisted workspace to add on first `output_add`
    persisted_workspaces: Vec<PinnedWorkspace>,
    /// Whether desktops come and go on their own — a spare kept at the end,
    /// empties pruned — or only through the user.
    dynamic: bool,
    /// The desktops fullscreen windows were given, and where each came from.
    pub fullscreen_desktops: Vec<FullscreenDesktop>,
    /// Desktops that were on screen when their output went away, shown again when it returns.
    left_on_screen: Vec<WorkspaceHandle>,
}

/// A fullscreen window's own desktop, minted beside the one it left.
#[derive(Debug, Clone, PartialEq)]
pub struct FullscreenDesktop {
    pub window: CosmicSurface,
    pub desktop: WorkspaceHandle,
    /// Where the window goes back to, and where its desktop's other windows go.
    pub home: WorkspaceHandle,
}

/// A window that asked to come forward while its workspace was off screen.
///
/// The switch to that workspace can land after the request, and the carried
/// machine-plane windows would then keep focus and stay drawn over it.
#[derive(Debug)]
pub struct RealmActivation<S> {
    asked: Option<(S, String)>,
}

impl<S> Default for RealmActivation<S> {
    fn default() -> Self {
        Self { asked: None }
    }
}

impl<S> RealmActivation<S> {
    pub fn ask(&mut self, surface: S, realm: String) {
        self.asked = Some((surface, realm));
    }

    /// `active` came on screen: its window comes forward, and a switch anywhere else forgets it.
    pub fn switched(&mut self, active: &str) -> Option<S> {
        match self.asked.take() {
            Some((surface, realm)) if realm == active => Some(surface),
            _ => None,
        }
    }
}

/// Whether desktops come and go on their own. `COSMIC_STATIC_WORKSPACES=1` in
/// the compositor's environment leaves them to the user: no spare at the end,
/// no pruning, a new one on every request.
pub fn dynamic_desktops() -> bool {
    !static_workspaces_requested(std::env::var("COSMIC_STATIC_WORKSPACES").ok().as_deref())
}

fn static_workspaces_requested(value: Option<&str>) -> bool {
    matches!(value.map(str::trim), Some("1" | "true" | "yes" | "on"))
}

impl Workspaces {
    /// Name every desktop again: its own name, or its number.
    pub fn renumber(&self, workspace_state: &mut WorkspaceUpdateGuard<'_, State>) {
        for set in self.sets.values() {
            set.update_workspace_idxs(workspace_state);
        }
    }

    pub fn new(config: &Config, theme: crate::comp_theme::CompTheme) -> Workspaces {
        Workspaces {
            sets: IndexMap::new(),
            backup_set: None,
            layout: config.cosmic_conf.workspaces.workspace_layout,
            mode: config.cosmic_conf.workspaces.workspace_mode,
            tiling_enabled: config.cosmic_conf.tiling_enabled,
            autotile: config.cosmic_conf.autotile,
            autotile_behavior: config.cosmic_conf.autotile_behavior,
            theme,
            appearance: config.cosmic_conf.appearance_settings,
            persisted_workspaces: config.cosmic_conf.pinned_workspaces.clone(),
            dynamic: dynamic_desktops(),
            fullscreen_desktops: Vec::new(),
            left_on_screen: Vec::new(),
        }
    }

    /// A new, empty realm carrying the machine-wide settings of this one.
    ///
    /// Layout, tiling and theme are machine-wide, so a new realm inherits them.
    /// What it does not inherit is content: no outputs yet (the caller adds
    /// them), no backup set, and none of the pinned desktops — those belong to
    /// the realm that persisted them, and copying them would put another
    /// workspace's desktops in a brand new one.
    pub fn new_sibling(&self) -> Workspaces {
        Workspaces {
            sets: IndexMap::new(),
            backup_set: None,
            layout: self.layout,
            mode: self.mode,
            tiling_enabled: self.tiling_enabled,
            autotile: self.autotile,
            autotile_behavior: self.autotile_behavior,
            theme: self.theme.clone(),
            appearance: self.appearance,
            persisted_workspaces: Vec::new(),
            dynamic: self.dynamic,
            fullscreen_desktops: Vec::new(),
            left_on_screen: Vec::new(),
        }
    }

    /// Each fullscreen desktop's index in its set, and its home's.
    fn fullscreen_desktop_slots(&self) -> impl Iterator<Item = (usize, Option<usize>)> + '_ {
        self.fullscreen_desktops.iter().filter_map(|entry| {
            self.sets.values().find_map(|set| {
                let at = set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == entry.desktop)?;
                let home = set.workspaces.iter().position(|w| w.handle == entry.home);
                Some((at, home))
            })
        })
    }

    pub fn add_output(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        if self.sets.contains_key(output) {
            return;
        }

        let mut set = self
            .backup_set
            .take()
            .map(|mut set| {
                set.set_output(output, false);
                set
            })
            .unwrap_or_else(|| {
                WorkspaceSet::new(
                    workspace_state,
                    output,
                    self.effective_autotile(),
                    &self.theme,
                    self.appearance,
                )
            });
        workspace_state.add_group_output(&set.group, output);

        // If this is the first output added, create workspaces for pinned workspaces from config
        for pinned in std::mem::take(&mut self.persisted_workspaces) {
            let workspace = create_workspace_from_pinned(
                &pinned,
                workspace_state,
                output,
                &set.group,
                false,
                self.theme.clone(),
                self.appearance,
            );
            set.workspaces.push(workspace);
        }

        // Remove workspaces that prefer this output from other sets
        let mut moved_workspaces = self
            .sets
            .values_mut()
            .flat_map(|other_set| {
                other_set.remove_workspaces(workspace_state, |w| w.prefers_output(output))
            })
            .collect::<Vec<_>>();

        // Add `moved_workspaces` to set, and update output and index of workspaces
        for workspace in &mut moved_workspaces {
            workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
            workspace_state.move_workspace_to_group(set.group, workspace.handle);
        }
        set.workspaces.extend(moved_workspaces);
        if set.workspaces.is_empty() {
            set.add_empty_workspace(workspace_state);
        }
        set.update_workspace_idxs(workspace_state);
        // The returning output shows what it showed before, such as a fullscreen window's desktop.
        if let Some(idx) = returning_desktop(&set.workspaces, &self.left_on_screen) {
            set.active = idx;
        }
        // Forget it once back, and forget desktops removed meanwhile.
        let sets = &self.sets;
        self.left_on_screen.retain(|handle| {
            !set.workspaces.iter().any(|w| w.handle == *handle)
                && sets
                    .values()
                    .any(|s| s.workspaces.iter().any(|w| w.handle == *handle))
        });
        for (i, workspace) in set.workspaces.iter_mut().enumerate() {
            workspace.set_output(output, false);
            workspace.refresh();
            if i == set.active {
                workspace_state.add_workspace_state(&workspace.handle, WState::Active);
            }
        }
        self.sets.insert(output.clone(), set);
    }

    pub fn remove_output<'a>(
        &mut self,
        output: &Output,
        seats: impl Iterator<Item = &'a Seat<State>>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        self.remove_output_with(
            output,
            seats,
            workspace_state,
            xdg_activation_state,
            workspaces_enabled(),
        )
    }

    /// Without `desktops` the output's windows fold into the desktop on screen elsewhere.
    fn remove_output_with<'a>(
        &mut self,
        output: &Output,
        seats: impl Iterator<Item = &'a Seat<State>>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
        desktops: bool,
    ) {
        if !self.sets.contains_key(output) {
            return;
        }

        let seats = seats.cloned().collect::<Vec<_>>();
        let streamed = crate::backend::virtual_output::is_virtual(output);

        if let Some(set) = self.sets.shift_remove(output) {
            {
                // Unmap too: by the time a client destroys its layer, this output is no longer
                // searched for it, and the map would keep the surface and its textures.
                let mut map = layer_map_for_output(output);
                for layer in map.layers().cloned().collect::<Vec<_>>() {
                    layer.layer_surface().send_close();
                    map.unmap_layer(&layer);
                }
            }

            // TODO: Heuristic which output to move to.
            // It is supposed to be the *most* internal, we just pick the first one for now
            // and hope enumeration order works in our favor.
            let new_output = self.sets.get_index(0).map(|(o, _)| o.clone());
            if let Some(new_output) = new_output {
                for seat in &seats {
                    if &seat.active_output() == output {
                        seat.set_active_output(&new_output);
                    }
                    if seat.focused_output().as_ref() == Some(output) {
                        seat.set_focused_output(None);
                    }
                    if seat.window_output().as_ref() == Some(output) {
                        seat.set_window_output(None);
                    }
                }

                let new_set = self.sets.get_mut(&new_output).unwrap();
                let workspace_group = new_set.group;
                for (i, mut workspace) in set.workspaces.into_iter().enumerate() {
                    if workspace.can_auto_remove(xdg_activation_state) {
                        workspace_state.remove_workspace(workspace.handle);
                    } else if !desktops && !new_set.workspaces.is_empty() {
                        // Workspaces are disabled for this product (no `cosmic-workspaces`
                        // installed), so unplugging an output must not leave a second
                        // window-bearing workspace behind on the surviving one. Fold the
                        // windows into its active workspace instead of appending the whole
                        // workspace, which is what used to strand the user on "workspace 2"
                        // after a monitor round-trip.
                        workspace.set_output(&new_output, false);
                        let target = new_set.active.min(new_set.workspaces.len() - 1);
                        merge_workspaces(
                            workspace,
                            &mut new_set.workspaces[target],
                            workspace_state,
                            &seats,
                        );
                        new_set.workspaces[target].refresh();
                    } else {
                        // A desktop the output gave a lone fullscreen window is that window's
                        // own here too, or closing it would leave an empty desktop behind.
                        if desktops
                            && self.mode == WorkspaceMode::OutputBound
                            && !self
                                .fullscreen_desktops
                                .iter()
                                .any(|f| f.desktop == workspace.handle)
                            && let Some(window) = moved_fullscreen_owner(&workspace)
                            && let Some(home) = new_set.workspaces.get(new_set.active)
                        {
                            self.fullscreen_desktops.push(FullscreenDesktop {
                                window,
                                desktop: workspace.handle,
                                home: home.handle,
                            });
                        }
                        if i == set.active {
                            self.left_on_screen.push(workspace.handle);
                        }
                        // update workspace protocol state
                        workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
                        workspace_state.move_workspace_to_group(workspace_group, workspace.handle);

                        // update mapping
                        workspace.set_output(&new_output, false);
                        workspace.refresh();
                        let holds_fullscreen = workspace.get_fullscreen_surfaces().next().is_some();
                        new_set.workspaces.push(workspace);

                        if moved_desktop_comes_on_screen(
                            i == set.active,
                            // A stream output's desktop always comes to the screen: it holds the game the user
                            // just stopped streaming.
                            streamed || new_set.workspaces[new_set.active].is_empty(),
                            holds_fullscreen,
                        ) {
                            workspace_state.remove_workspace_state(
                                &new_set.workspaces[new_set.active].handle,
                                WState::Active,
                            );
                            new_set.active = new_set.workspaces.len() - 1;
                            workspace_state.add_workspace_state(
                                &new_set.workspaces[new_set.active].handle,
                                WState::Active,
                            );
                            if holds_fullscreen {
                                let shown = &mut new_set.workspaces[new_set.active];
                                for seat in &seats {
                                    raise_fullscreen_for(shown, seat, &new_output);
                                }
                            }
                        }
                    }
                }

                for window in set.sticky_layer.mapped() {
                    for (surface, _) in window.windows() {
                        toplevel_leave_output(&surface, output);
                        toplevel_enter_output(&surface, &new_output);
                    }
                }
                new_set.sticky_layer.merge(set.sticky_layer);
                for window in set.minimized_windows.iter() {
                    for surface in window.windows() {
                        toplevel_leave_output(&surface, output);
                        toplevel_enter_output(&surface, &new_output);
                    }
                }
                new_set.minimized_windows.extend(set.minimized_windows);

                if self.mode == WorkspaceMode::OutputBound {
                    workspace_state.remove_workspace_group(set.group);
                } else {
                    workspace_state.remove_group_output(&workspace_group, output);
                }
            } else {
                workspace_state.remove_group_output(&set.group, output);
                self.backup_set = Some(set);
            }

            self.refresh(workspace_state, xdg_activation_state)
        }
    }

    // Move workspace from one output to another, explicitly by the user
    pub fn migrate_workspace(
        &mut self,
        from: &Output,
        to: &Output,
        handle: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        // If workspaces span across outputs, they can't be moved to a different output
        if self.mode == WorkspaceMode::Global {
            return;
        }
        let back = self.fullscreen_home_of(handle);
        if migrate_desktop(
            &mut self.sets,
            from,
            to,
            handle,
            back.as_ref(),
            workspace_state,
        ) {
            self.rehome_fullscreen_desktops(&[*handle]);
        }
    }

    /// Move `handle` to the output whose set is `group`. A fullscreen window's
    /// own desktop goes too, its window with it.
    pub fn assign_desktop(
        &mut self,
        handle: &WorkspaceHandle,
        group: &WorkspaceGroupHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> bool {
        let back = self.fullscreen_home_of(handle);
        let moved = assign_desktop_back(
            &mut self.sets,
            self.mode,
            handle,
            group,
            back.as_ref(),
            workspace_state,
        );
        if moved {
            self.rehome_fullscreen_desktops(&[*handle]);
        }
        moved
    }

    /// The desktop a fullscreen window's own desktop `handle` folds back into.
    fn fullscreen_home_of(&self, handle: &WorkspaceHandle) -> Option<WorkspaceHandle> {
        self.fullscreen_desktops
            .iter()
            .find(|f| f.desktop == *handle)
            .map(|f| f.home)
    }

    /// Exchange two desktops on different outputs, fullscreen windows' own ones too.
    pub fn swap_desktops(
        &mut self,
        a: &WorkspaceHandle,
        b: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> bool {
        let swapped = swap_desktops(&mut self.sets, self.mode, a, b, workspace_state);
        if swapped {
            self.rehome_fullscreen_desktops(&[*a, *b]);
        }
        swapped
    }

    /// Give each fullscreen desktop among `moved` a home on the output it now sits on, so
    /// leaving fullscreen keeps the window there. One with no other desktop there is its
    /// own home: it stays, an ordinary desktop, once the window leaves fullscreen.
    fn rehome_fullscreen_desktops(&mut self, moved: &[WorkspaceHandle]) {
        let mut homes: Vec<(WorkspaceHandle, WorkspaceHandle)> = (self.fullscreen_desktops)
            .iter()
            .map(|f| (f.desktop, f.home))
            .collect();
        let orphans = rehome_moved_desktops(&self.sets, moved, &mut homes);
        for entry in &mut self.fullscreen_desktops {
            if orphans.contains(&entry.desktop) {
                // Alone there, the window stays on it as an ordinary desktop.
                entry.home = entry.desktop;
            } else if let Some((_, home)) =
                homes.iter().find(|(desktop, _)| *desktop == entry.desktop)
            {
                entry.home = *home;
            }
        }
    }

    /// Move the desktop `window` holds alone in fullscreen to `to`, after the desktop on
    /// screen there, which becomes its home. Returns the desktop and its index on `to`.
    /// `None` for any other window, a desktop already on `to`, or desktops that span outputs.
    pub fn move_own_desktop(
        &mut self,
        window: &CosmicSurface,
        to: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<(WorkspaceHandle, usize)> {
        if self.mode == WorkspaceMode::Global {
            return None;
        }
        let (from, at) = self.sets.iter().find_map(|(output, set)| {
            let at = set
                .workspaces
                .iter()
                .position(|w| w.get_fullscreen_surfaces().any(|f| f.surface == *window))?;
            Some((output.clone(), at))
        })?;
        let from_set = &self.sets[&from];
        let desktop = from_set.workspaces[at].handle;
        let entry = self
            .fullscreen_desktops
            .iter()
            .position(|f| f.desktop == desktop);
        let own = match entry {
            Some(i) => self.fullscreen_desktops[i].window == *window,
            None => moved_fullscreen_owner(&from_set.workspaces[at]).as_ref() == Some(window),
        };
        if !own {
            return None;
        }
        let (idx, home) = self.bring_own_desktop(&from, at, to, workspace_state)?;
        match entry {
            Some(i) => self.fullscreen_desktops[i].home = home,
            None => self.fullscreen_desktops.push(FullscreenDesktop {
                window: window.clone(),
                desktop,
                home,
            }),
        }
        Some((desktop, idx))
    }

    /// Move the own desktop at `at` of `from` to `to`; returns its index there and its new home.
    /// `None` while `from` shows it: the user sees the window there, so asking only focuses it.
    fn bring_own_desktop(
        &mut self,
        from: &Output,
        at: usize,
        to: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<(usize, WorkspaceHandle)> {
        let from_set = self.sets.get(from)?;
        if from == to || from_set.active == at {
            return None;
        }
        let desktop = from_set.workspaces.get(at)?.handle;
        let to_set = self.sets.get(to)?;
        let shown = to_set.workspaces.get(to_set.active)?.handle;
        // Over another window's own desktop, it shares that one's home.
        let home = self
            .fullscreen_desktops
            .iter()
            .find(|f| f.desktop == shown)
            .map_or(shown, |f| f.home);
        if !migrate_desktop(&mut self.sets, from, to, &desktop, None, workspace_state) {
            return None;
        }
        let idx = self.sets[to]
            .workspaces
            .iter()
            .position(|w| w.handle == desktop)?;
        Some((idx, home))
    }

    /// The group of the set holding `handle`.
    pub fn group_of(&self, handle: &WorkspaceHandle) -> Option<WorkspaceGroupHandle> {
        self.sets
            .values()
            .find(|set| set.workspaces.iter().any(|w| w.handle == *handle))
            .map(|set| set.group)
    }

    /// The output whose set holds `handle`, on screen or not.
    pub fn output_holding(&self, handle: &WorkspaceHandle) -> Option<&Output> {
        self.sets
            .iter()
            .find(|(_, set)| set.workspaces.iter().any(|w| w.handle == *handle))
            .map(|(output, _)| output)
    }

    // Move a workspace before/after a different workspace
    pub fn move_workspace(
        &mut self,
        handle: &WorkspaceHandle,
        other_handle: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        after: bool,
    ) {
        if handle == other_handle {
            return;
        }

        let (Some(old_output), Some(new_output)) = (
            self.space_for_handle(handle).map(|w| w.output.clone()),
            self.space_for_handle(other_handle)
                .map(|w| w.output.clone()),
        ) else {
            return;
        };

        match self.mode {
            WorkspaceMode::OutputBound => {
                // Check which workspace is active on the new set; before removing from the
                // old set in cause we're moving an active workspace within the same set.
                let new_set = &mut self.sets[&new_output];
                let previous_active_handle = new_set.workspaces[new_set.active].handle;

                // Remove workspace from old set
                let old_set = &mut self.sets[&old_output];
                let mut workspace = if new_output != old_output {
                    old_set.remove_workspace(workspace_state, handle).unwrap()
                } else {
                    // If set is the same, just remove it here without adding empty workspace,
                    // updating `active`, etc.
                    let idx = old_set
                        .workspaces
                        .iter()
                        .position(|w| w.handle == *handle)
                        .unwrap();
                    old_set.workspaces.remove(idx)
                };

                let new_set = &mut self.sets[&new_output];

                if new_output != old_output {
                    workspace_state.remove_workspace_state(&workspace.handle, WState::Active);
                    workspace_state.move_workspace_to_group(new_set.group, workspace.handle);
                    workspace.set_output(&new_output, true);
                    workspace.refresh();
                }

                // Insert workspace into new set, relative to `other_handle`
                let idx = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *other_handle)
                    .unwrap();
                let insert_idx = if after { idx + 1 } else { idx };
                new_set.workspaces.insert(insert_idx, workspace);

                new_set.active = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == previous_active_handle)
                    .unwrap();

                new_set.update_workspace_idxs(workspace_state);
                if new_output != old_output {
                    self.rehome_fullscreen_desktops(&[*handle]);
                }
            }
            WorkspaceMode::Global => {
                let old_set = &mut self.sets[&old_output];
                let old_idx = old_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *handle)
                    .unwrap();

                let new_set = &mut self.sets[&new_output];
                let other_idx = new_set
                    .workspaces
                    .iter()
                    .position(|w| w.handle == *other_handle)
                    .unwrap();

                // Move workspace at given index on every output
                for set in self.sets.values_mut() {
                    if old_idx < set.workspaces.len() && other_idx < set.workspaces.len() {
                        let previous_active_handle = set.workspaces[set.active].handle;

                        if other_idx > old_idx {
                            let insert_idx = if after { other_idx } else { other_idx - 1 };
                            set.workspaces[old_idx..=insert_idx].rotate_left(1);
                        } else {
                            let insert_idx = if after { other_idx + 1 } else { other_idx };
                            set.workspaces[insert_idx..=old_idx].rotate_right(1);
                        }

                        set.active = set
                            .workspaces
                            .iter()
                            .position(|w| w.handle == previous_active_handle)
                            .unwrap();

                        set.update_workspace_idxs(workspace_state);
                    }
                }
            }
        }
    }

    pub fn update_config(
        &mut self,
        config: &Config,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        let old_mode = self.mode;
        self.mode = config.cosmic_conf.workspaces.workspace_mode;
        self.layout = config.cosmic_conf.workspaces.workspace_layout;
        self.appearance = config.cosmic_conf.appearance_settings;

        for set in self.sets.values_mut() {
            set.appearance = self.appearance;
            set.sticky_layer.appearance = self.appearance;
            for workspace in set.workspaces.iter_mut() {
                workspace.floating_layer.appearance = self.appearance;
                workspace.tiling_layer.appearance = self.appearance;
            }
        }

        if self.sets.len() <= 1 {
            return;
        }

        match (old_mode, self.mode) {
            (WorkspaceMode::Global, WorkspaceMode::OutputBound) => {
                // We basically just unlink the existing spaces, so nothing needs to be updated
            }
            (WorkspaceMode::OutputBound, WorkspaceMode::Global) => {
                // lets construct an iterator of all the pairs of workspaces we have to "merge"
                let mut pairs = Vec::new();
                if let Some(max) = self.sets.values().map(|set| set.workspaces.len()).max() {
                    let offset = self.sets.values().map(|set| set.active).max().unwrap();
                    for i in 0..max {
                        pairs.push(
                            self.sets
                                .values()
                                .map(|set| {
                                    let idx = set.active as isize + i as isize - offset as isize;
                                    if idx < 0 || idx >= set.workspaces.len() as isize {
                                        None
                                    } else {
                                        Some(idx)
                                    }
                                })
                                .collect::<Vec<_>>(),
                        );
                    }
                }

                for (j, pair) in pairs.iter().enumerate() {
                    for (i, x) in pair.iter().enumerate() {
                        // Fill up sets, where necessary
                        if x.is_none() {
                            // create missing workspace
                            let (output, set) = self.sets.get_index_mut(i).unwrap();
                            set.workspaces.insert(
                                j,
                                create_workspace(
                                    workspace_state,
                                    output,
                                    &set.group,
                                    false,
                                    config.cosmic_conf.autotile,
                                    self.theme.clone(),
                                    self.appearance,
                                ),
                            );
                        }
                        // Otherwise we are fine
                    }
                }
            }
            _ => {}
        };

        self.refresh(workspace_state, xdg_activation_state)
    }

    pub fn recalculate(&mut self) {
        for set in self.sets.values_mut() {
            set.sticky_layer.recalculate();
            set.workspaces.iter_mut().for_each(|w| w.recalculate());
        }
    }

    /// Recalculate only the workspace set of a single output. Used by the
    /// per-frame slide animation path to avoid relayouting unrelated outputs.
    pub fn recalculate_output(&mut self, output: &Output) {
        if let Some(set) = self.sets.get_mut(output) {
            set.sticky_layer.recalculate();
            set.workspaces.iter_mut().for_each(|w| w.recalculate());
        }
    }

    pub fn refresh(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        match self.mode {
            WorkspaceMode::Global => {
                let Some(max) = self.sets.values().map(|set| set.workspaces.len()).max() else {
                    return;
                };

                for set in self
                    .sets
                    .values_mut()
                    .filter(|set| set.workspaces.len() < max)
                {
                    while set.workspaces.len() < max {
                        set.add_empty_workspace(workspace_state)
                    }
                }

                // With explicit desktops nothing is added or taken away
                // behind the user's back: no spare, no pruning.
                if self.dynamic {
                    // add empty at the end, if necessary
                    if self
                        .sets
                        .values()
                        .flat_map(|set| set.workspaces.last())
                        .any(|w| !w.is_empty() || w.pinned)
                    {
                        for set in self.sets.values_mut() {
                            set.add_empty_workspace(workspace_state);
                        }
                    }

                    // remove empty workspaces in between, if they are not active
                    let len = self.sets[0].workspaces.len();
                    let active = self.sets[0].active;
                    let held: Vec<usize> = self
                        .fullscreen_desktop_slots()
                        .filter_map(|(_, home)| home)
                        .collect();
                    let mut keep = vec![true; len];
                    // false-positive: we iterate over multiple sets
                    #[allow(clippy::needless_range_loop)]
                    for i in 0..len {
                        let has_windows = self.sets.values().any(|s| {
                            s.previously_active
                                .is_some_and(|(previous, _)| i == previous)
                                || !s.workspaces[i].can_auto_remove(xdg_activation_state)
                        });

                        if !has_windows && !held.contains(&i) && i != active && i != len - 1 {
                            for workspace in self.sets.values().map(|s| &s.workspaces[i]) {
                                workspace_state.remove_workspace(workspace.handle);
                            }
                            keep[i] = false;
                        }
                    }

                    self.sets
                        .values_mut()
                        .for_each(|s| s.retain_workspaces(&keep));

                    if keep.iter().any(|val| !(*val)) {
                        for set in self.sets.values_mut() {
                            set.update_workspace_idxs(workspace_state);
                        }
                    }
                }
            }
            WorkspaceMode::OutputBound if self.dynamic => {
                let held: Vec<WorkspaceHandle> =
                    self.fullscreen_desktops.iter().map(|f| f.home).collect();
                for set in self.sets.values_mut() {
                    set.ensure_last_empty(workspace_state, xdg_activation_state, &held);
                }
            }
            WorkspaceMode::OutputBound => {}
        }

        for set in self.sets.values_mut() {
            set.refresh()
        }
    }

    pub fn get(&self, num: usize, output: &Output) -> Option<&Workspace> {
        self.sets
            .get(output)
            .and_then(|set| set.workspaces.get(num))
    }

    pub fn get_mut(&mut self, num: usize, output: &Output) -> Option<&mut Workspace> {
        self.sets
            .get_mut(output)
            .and_then(|set| set.workspaces.get_mut(num))
    }

    pub fn active(
        &self,
        output: &Output,
    ) -> Option<(Option<(&Workspace, WorkspaceDelta)>, &Workspace)> {
        self.sets
            .get(output)
            .or(self.backup_set.as_ref())
            .map(|set| {
                (
                    set.previously_active.and_then(|(idx, start)| {
                        set.workspaces.get(idx).map(|previous| (previous, start))
                    }),
                    &set.workspaces[set.active],
                )
            })
    }

    /// Like [`Self::active`], with the desktop a running slide brings in as the current one.
    pub fn shown(
        &self,
        output: &Output,
    ) -> Option<(Option<(&Workspace, WorkspaceDelta)>, &Workspace)> {
        self.set_for(output).map(|set| {
            (
                set.previously_active.and_then(|(idx, start)| {
                    set.workspaces.get(idx).map(|previous| (previous, start))
                }),
                &set.workspaces[set.shown()],
            )
        })
    }

    /// Like [`Self::active_num`], for [`Self::shown`].
    pub fn shown_num(&self, output: &Output) -> (Option<usize>, usize) {
        let set = self.set_for(output).unwrap();
        (set.previously_active.map(|(idx, _)| idx), set.shown())
    }

    /// The output's set, or the one kept while no output has one, as `active` falls back to.
    pub fn set_for(&self, output: &Output) -> Option<&WorkspaceSet> {
        self.sets.get(output).or(self.backup_set.as_ref())
    }

    pub fn active_mut(&mut self, output: &Output) -> Option<&mut Workspace> {
        self.sets
            .get_mut(output)
            .or(self.backup_set.as_mut())
            .map(|set| &mut set.workspaces[set.active])
    }

    pub fn active_num(&self, output: &Output) -> (Option<usize>, usize) {
        self.set_for(output).map_or((None, 0), |set| {
            (set.previously_active.map(|(idx, _)| idx), set.active)
        })
    }

    pub fn idx_for_handle(&self, output: &Output, handle: &WorkspaceHandle) -> Option<usize> {
        self.set_for(output)?
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(i, w)| (&w.handle == handle).then_some(i))
    }

    pub fn len(&self, output: &Output) -> usize {
        self.set_for(output).map_or(0, |set| set.workspaces.len())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Output, &WorkspaceSet)> {
        self.sets.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&Output, &mut WorkspaceSet)> {
        self.sets.iter_mut()
    }

    pub fn spaces(&self) -> impl Iterator<Item = &Workspace> {
        self.sets.values().flat_map(|set| set.workspaces.iter())
    }

    pub fn space_for_handle(&self, handle: &WorkspaceHandle) -> Option<&Workspace> {
        self.spaces().find(|w| &w.handle == handle)
    }

    pub fn space_for_handle_mut(&mut self, handle: &WorkspaceHandle) -> Option<&mut Workspace> {
        self.spaces_mut().find(|w| &w.handle == handle)
    }

    /// The desktop holding `surface`'s window: mapped, fullscreen or minimized.
    /// The output with desktop `handle` on screen, if one has.
    pub fn output_showing(&self, handle: &WorkspaceHandle) -> Option<&Output> {
        self.sets
            .iter()
            .find(|(_, set)| set.workspaces.get(set.active).map(|w| &w.handle) == Some(handle))
            .map(|(output, _)| output)
    }

    pub fn space_holding(&self, surface: &WlSurface) -> Option<&Workspace> {
        self.spaces().find(|w| {
            w.get_fullscreen_surfaces()
                .any(|f| f.surface.has_surface(surface, WindowSurfaceType::ALL))
                || w.mapped()
                    .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                || w.minimized_windows.iter().any(|m| {
                    m.mapped()
                        .is_some_and(|m| m.has_surface(surface, WindowSurfaceType::ALL))
                })
        })
    }

    /// Whether this realm holds `surface`'s window anywhere, sticky or
    /// minimized out of a desktop included.
    pub fn holds(&self, surface: &WlSurface) -> bool {
        self.space_holding(surface).is_some()
            || self.sets.values().any(|set| {
                set.sticky_layer
                    .mapped()
                    .any(|m| m.has_surface(surface, WindowSurfaceType::ALL))
                    || set.minimized_windows.iter().any(|m| {
                        m.windows()
                            .any(|w| w.has_surface(surface, WindowSurfaceType::ALL))
                    })
            })
    }

    pub fn spaces_for_output(&self, output: &Output) -> impl Iterator<Item = &Workspace> {
        self.sets
            .get(output)
            .into_iter()
            .flat_map(|set| set.workspaces.iter())
    }

    pub fn spaces_mut(&mut self) -> impl Iterator<Item = &mut Workspace> {
        Box::new(
            self.sets
                .values_mut()
                .flat_map(|set| set.workspaces.iter_mut()),
        )
    }

    pub fn set_theme(&mut self, theme: crate::comp_theme::CompTheme) {
        for (_, s) in &mut self.sets {
            s.theme = theme.clone();

            s.sticky_layer.theme = theme.clone();
            s.sticky_layer.mapped().for_each(|m| {
                m.update_theme(theme.clone());
            });

            for w in &mut s.workspaces {
                w.tiling_layer.theme = theme.clone();
                w.floating_layer.theme = theme.clone();
                for fullscreen in &w.fullscreen_surfaces {
                    fullscreen.halo.set_theme(theme.clone());
                }

                w.mapped()
                    .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                    .for_each(|m| {
                        m.update_theme(theme.clone());
                    });
            }
        }

        self.force_redraw();
    }

    pub fn force_redraw(&mut self) {
        for (_, s) in &mut self.sets {
            s.sticky_layer.mapped().for_each(|m| {
                m.force_redraw();
            });
            s.sticky_layer.refresh();

            for w in &mut s.workspaces {
                w.mapped()
                    .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                    .for_each(|m| {
                        m.force_redraw();
                    });

                w.refresh();
                w.dirty.store(true, Ordering::Relaxed);
                w.recalculate();
            }
        }
    }

    pub fn update_autotile_behavior<'a>(
        &mut self,
        behavior: TileBehavior,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        self.autotile_behavior = behavior;
        self.apply_tile_change(guard, seats);
    }

    /// The effective tiling state: autotile is only active when the global
    /// tiling feature is enabled.
    fn effective_autotile(&self) -> bool {
        self.tiling_enabled && self.autotile
    }

    fn apply_tile_change<'a>(
        &mut self,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        let effective = self.effective_autotile();
        let seats = seats.cloned().collect::<Vec<_>>();
        for (_, set) in &mut self.sets {
            set.tiling_enabled = effective;

            if matches!(self.autotile_behavior, TileBehavior::Global) {
                // must apply change to all workspaces now
                for w in &mut set.workspaces {
                    if w.tiling_enabled == effective {
                        continue;
                    }
                    for s in &seats {
                        w.toggle_tiling(s, guard);
                    }
                }
            }
        }
    }

    pub fn update_autotile<'a>(
        &mut self,
        autotile: bool,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        self.autotile = autotile;
        self.apply_tile_change(guard, seats);
    }

    pub fn update_tiling_enabled<'a>(
        &mut self,
        enabled: bool,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
        seats: impl Iterator<Item = &'a Seat<State>>,
    ) {
        self.tiling_enabled = enabled;
        self.apply_tile_change(guard, seats);
    }

    pub fn persist(&self, config: &Config) {
        let pinned_workspaces: Vec<PinnedWorkspace> = self
            .sets
            .values()
            .flat_map(|set| &set.workspaces)
            .flat_map(|w| w.to_pinned())
            .collect();
        let config = config.cosmic_helper.clone();
        thread::spawn(move || {
            if let Err(err) = config.set("pinned_workspaces", pinned_workspaces) {
                error!(?err, "Failed to update pinned_workspaces key");
            }
        });
    }
}

#[derive(Debug)]
pub struct InvalidWorkspaceIndex;

utils::id_gen!(next_output_id, OUTPUT_ID, OUTPUT_IDS);
pub struct OutputId(usize);

impl OutputId {
    pub fn namespace_for_workspace(&self, idx: usize) -> usize {
        self.0 | (idx << 32)
    }
}

impl Drop for OutputId {
    fn drop(&mut self) {
        OUTPUT_IDS.lock().unwrap().remove(&self.0);
    }
}

impl Common {
    pub fn add_output(&mut self, output: &Output) {
        let mut shell = self.shell.write();
        // Every realm, as KMS does: a switch to a realm without the output panics in send_frames.
        shell.add_output(output, &mut self.workspace_state.update());

        output
            .user_data()
            .insert_if_missing_threadsafe(|| OutputId(next_output_id()));

        shell.prepare_zoom(output, &self.event_loop_handle);

        std::mem::drop(shell);
        self.refresh(); // fixes indicies of any moved workspaces
    }

    pub fn remove_output(&mut self, output: &Output) {
        // Every realm, not just the active one: an inactive realm otherwise keeps the dead
        // output and everything attached to it for good.
        self.shell.write().remove_output(
            output,
            &mut self.workspace_state.update(),
            &self.xdg_activation_state,
        );

        // MERGE: dropped the per-output blur-cache purge (clear_cached_layer_surfaces /
        // clear_blur_textures_for_output / clear_layer_blur_textures_for_output). Those
        // lived in our `backend::render::blur` module, which upstream's frosted-glass
        // implementation replaces — it blits from the live framebuffer per frame and
        // keeps no per-output texture cache, so there is nothing left to purge here.

        self.refresh(); // cleans up excess of workspaces and empty workspaces
    }

    pub fn update_config(&mut self) {
        let mut shell = self.shell.write();
        let shell_ref = &mut *shell;
        shell_ref.active_hint = self.config.cosmic_conf.active_hint;
        shell_ref.appearance_conf = self.config.cosmic_conf.appearance_settings;
        if let Some(zoom_state) = shell_ref.zoom_state.as_mut() {
            zoom_state.increment = self.config.cosmic_conf.accessibility_zoom.increment;
            zoom_state.movement = self.config.cosmic_conf.accessibility_zoom.view_moves;
            zoom_state.show_overlay = self.config.cosmic_conf.accessibility_zoom.show_overlay;

            for output in Shell::realm_mut(&mut shell_ref.realms, &shell_ref.active_realm)
                .sets
                .keys()
            {
                let output_state = output.user_data().get::<Mutex<OutputZoomState>>().unwrap();
                let mut output_state_ref = output_state.lock().unwrap();
                let level = output_state_ref.level;
                output_state_ref.update(level, false, zoom_state.movement, zoom_state.increment);
            }
        }

        let mut workspace_state = self.workspace_state.update();
        shell_ref.workspaces_mut().update_config(
            &self.config,
            &mut workspace_state,
            &self.xdg_activation_state,
        );

        for mapped in shell_ref.mapped() {
            mapped.update_appearance_conf(&self.config.cosmic_conf.appearance_settings);
        }
    }

    #[profiling::function]
    pub fn refresh(&mut self) {
        self.xdg_activation_state
            .retain_tokens(|_, data| data.timestamp.elapsed() < ACTIVATION_TOKEN_EXPIRE_TIME);
        self.shell.write().refresh(
            &self.xdg_activation_state,
            &mut self.workspace_state.update(),
        );
        self.shell.write().settle_asides();
        self.publish_desktop_shown();
        self.shell.read().update_suspended();
        self.popups.cleanup();
        // The transition is driven by the render clock and has no completion
        // callback, so it is noticed here. A no-op unless one is outstanding.
        if !self.shell.read().realm_transition_active() {
            self.workspace_transition_state.finished();
        }
        // A workspace is a context boundary, so windows belonging to another one
        // must not appear in any listing — the taskbar's running dot, alt-tab,
        // the dock. `surface_in_active_workspace` already answered this for
        // screen capture and its own doc named window listings as the other half;
        // this is that half. A machine-plane app's window is listed in the realm
        // holding it, see `listed_in_active_realm`.
        {
            let shell = self.shell.read();
            self.toplevel_info_state
                .set_visible(&self.workspace_state, |window| {
                    shell.listed_in_active_realm(window)
                });
        }
        // Sent by `refresh_live` in the same loop pass, within the frame limit.
        self.toplevel_info_state.request_refresh();
        self.refresh_idle_inhibit();
        if let Some(mut a11y_keyboard_monitor) = self.dbus_state.a11y_keyboard_monitor() {
            a11y_keyboard_monitor.refresh();
        }
        if let Some(mut a11y_pointer_locator) = self.dbus_state.a11y_pointer_locator() {
            a11y_pointer_locator.refresh();
        }
        self.image_copy_capture_state.cleanup();
    }

    pub fn refresh_idle_inhibit(&mut self) {
        self.idle_inhibiting_surfaces.retain(|s| s.alive());

        let is_inhibited = self.idle_inhibiting_surfaces.iter().any(|surface| {
            with_states(surface, |states| {
                surface_primary_scanout_output(surface, states).is_some()
            })
        });
        self.idle_notifier_state.set_is_inhibited(is_inhibited);
    }

    #[profiling::function]
    pub fn on_commit(&mut self, surface: &WlSurface) {
        {
            let shell = self.shell.read();

            for seat in shell.seats.iter() {
                if let Some(move_grab) = seat.user_data().get::<SeatMoveGrabState>()
                    && let Some(grab_state) = move_grab.lock().unwrap().as_ref()
                {
                    let mapped = grab_state.element();
                    if mapped.active_window().wl_surface().as_deref() == Some(surface) {
                        mapped.on_commit(surface);
                    }
                }

                data_device::on_commit(surface, seat);
            }

            let is_cursor_image = shell.seats.iter().any(|seat| {
                    matches!(seat.cursor_image_status(), CursorImageStatus::Surface(ref cursor_surface) if cursor_surface == surface)
            });

            if is_cursor_image {
                with_states(surface, |states| {
                    let cursor_image_attributes = states.data_map.get::<CursorImageSurfaceData>();

                    if let Some(mut cursor_image_attributes) =
                        cursor_image_attributes.map(|attrs| attrs.lock().unwrap())
                    {
                        let buffer_delta = states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .buffer_delta
                            .take();
                        if let Some(buffer_delta) = buffer_delta {
                            cursor_image_attributes.hotspot -= buffer_delta;
                        }
                    }
                });
            }

            if let Some(mapped) = shell.element_for_surface(surface) {
                mapped.on_commit(surface);

                // Check if this is an embedded surface with animation sync active
                let surface_id = surface.id().to_string();
                if crate::wayland::handlers::surface_embed::has_embed_animation_sync(&surface_id) {
                    // Get the committed buffer size from the window geometry
                    let committed_size = mapped.active_window().geometry().size;
                    crate::wayland::handlers::surface_embed::record_embed_commit(
                        &surface_id,
                        committed_size,
                    );
                }
            }
            if let Some(fs) = shell
                .workspaces()
                .spaces()
                .flat_map(|w| w.get_fullscreen_surfaces())
                .find(|f| f.surface == *surface)
            {
                fs.surface.on_commit()
            };
        }
        self.shell.write().refresh_game_scaling();
        self.popups.commit(surface);
    }
}

impl Shell {
    /// The desktop sets of the realm currently on screen.
    /// Suspends every window nobody can see — minimized, on a desktop or in a
    /// realm that is not shown, or a stack's hidden tab — and resumes it when
    /// it shows again, so its client can stop work nobody sees.
    pub fn update_suspended(&self) {
        for (realm, workspaces) in &self.realms {
            let realm_shown = *realm == self.active_realm;
            for (output, set) in &workspaces.sets {
                for mapped in set.sticky_layer.mapped() {
                    suspend_mapped(mapped, !realm_shown);
                }
                set.minimized_windows.iter().for_each(suspend_minimized);
                // The overview pictures every desktop of its output.
                let pictured = overview::keeps_awake(output);
                for (i, workspace) in set.workspaces.iter().enumerate() {
                    let hidden = !realm_shown || (i != set.active && !pictured);
                    for mapped in workspace.mapped() {
                        suspend_mapped(mapped, hidden);
                    }
                    for fullscreen in workspace.get_fullscreen_surfaces() {
                        suspend(&fullscreen.surface, hidden);
                    }
                    workspace
                        .minimized_windows
                        .iter()
                        .for_each(suspend_minimized);
                }
            }
        }
    }

    /// Configures fullscreen windows for their outputs' new size or scale, in every realm:
    /// one off screen would come back sized for the old output.
    pub fn refit_fullscreen(&self, pass: RefitPass<'_>) {
        let keep = self.game_mode.spoof_requested.as_ref().map(|r| &r.surface);
        for workspaces in self.realms.values() {
            for workspace in workspaces.spaces() {
                workspace.refit_fullscreen(keep, pass);
            }
        }
    }

    /// Every desktop, those of workspaces off screen included.
    pub fn every_space(&self) -> impl Iterator<Item = &Workspace> {
        self.realms.values().flat_map(|realm| realm.spaces())
    }

    /// Every window with its output, those of workspaces off screen included.
    pub fn every_window(&self) -> impl Iterator<Item = (CosmicSurface, &Output)> {
        (self.realms.values().flat_map(|realm| &realm.sets)).flat_map(|(output, set)| {
            close_asks::windows_of(set).map(move |(window, _)| (window, output))
        })
    }

    pub fn workspaces(&self) -> &Workspaces {
        self.realms
            .get(&self.active_realm)
            .expect("active_realm always names a realm")
    }

    pub fn workspaces_mut(&mut self) -> &mut Workspaces {
        self.realms
            .get_mut(&self.active_realm)
            .expect("active_realm always names a realm")
    }

    /// The active realm, borrowed from the map and the key **separately**.
    ///
    /// `workspaces_mut()` borrows all of `Shell`, which a `pub` field never
    /// did — so code that legitimately needs the desktops *and* another field
    /// at once (the theme, the overview mode, the seats) stops compiling. This
    /// takes the two fields it actually needs, leaving every other field free,
    /// and the returned borrow is tied only to `realms`.
    fn realm_mut<'a>(
        realms: &'a mut IndexMap<String, Workspaces>,
        active: &str,
    ) -> &'a mut Workspaces {
        realms
            .get_mut(active)
            .expect("active_realm always names a realm")
    }

    /// The realm on screen.
    pub fn active_realm(&self) -> &str {
        &self.active_realm
    }

    /// The outgoing realm's desktop while a transition still needs it.
    ///
    /// The renderer's usual "previous workspace" comes from the active set,
    /// which cannot see across a realm boundary — after a realm switch the
    /// screen you came from is in a different map entry entirely. This supplies
    /// it, and stops supplying it the moment the animation is over so the
    /// outgoing realm goes back to not being drawn.
    pub fn realm_transition_previous(
        &self,
        output: &Output,
    ) -> Option<(WorkspaceHandle, usize, WorkspaceDelta)> {
        let transition = self.realm_transition.as_ref()?;
        let duration = realm_transition_duration(transition.animation, self.theme().motion);
        if transition.started.elapsed() >= duration || self.stream_realm(output).is_some() {
            return None;
        }
        let realm = self.realms.get(&transition.from)?;
        let set = realm.sets.get(output)?;
        let workspace = set.workspaces.get(set.active)?;
        let captured = transition
            .effects
            .get(output)
            .is_some_and(|effect| effect.captured.load(Ordering::Acquire));
        Some((
            workspace.handle,
            set.active,
            WorkspaceDelta::Realm {
                start: transition.started,
                animation: transition.animation,
                captured,
            },
        ))
    }

    /// Parameters for the captured-scene shatter on this output.
    pub fn realm_shatter(
        &self,
        output: &Output,
    ) -> Option<(
        Id,
        bool,
        f32,
        f32,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )> {
        let transition = self.realm_transition.as_ref()?;
        if transition.animation != WorkspaceTransition::Shatter {
            return None;
        }
        let effect = transition.effects.get(output)?;
        let elapsed = transition.started.elapsed().as_secs_f32();
        let total =
            realm_transition_duration(transition.animation, self.theme().motion).as_secs_f32();
        if total <= 0.0 || elapsed >= total {
            return None;
        }
        Some((
            effect.id.clone(),
            transition.forward,
            transition.seed,
            elapsed / total,
            effect.captured.clone(),
        ))
    }

    /// Is a realm switch still animating? Drives the redraw loop.
    pub fn realm_transition_active(&self) -> bool {
        self.realm_transition.as_ref().is_some_and(|t| {
            t.started.elapsed() < realm_transition_duration(t.animation, self.theme().motion)
        })
    }

    /// A workspace by handle, in **any** realm.
    ///
    /// The renderer needs the outgoing realm's desktop during a switch, and by
    /// then it is no longer in the active realm.
    pub fn space_for_handle_any_realm(&self, handle: &WorkspaceHandle) -> Option<&Workspace> {
        self.realms
            .values()
            .find_map(|realm| realm.space_for_handle(handle))
    }

    /// As `space_for_handle_any_realm`, and the set kept while no output has one, which an
    /// output the backend enables before the shell adds it renders.
    pub fn space_to_render(&self, handle: &WorkspaceHandle) -> Option<&Workspace> {
        self.space_for_handle_any_realm(handle).or_else(|| {
            self.realms.values().find_map(|realm| {
                (realm.backup_set.as_ref()?.workspaces.iter()).find(|w| &w.handle == handle)
            })
        })
    }

    pub fn space_for_handle_any_realm_mut(
        &mut self,
        handle: &WorkspaceHandle,
    ) -> Option<&mut Workspace> {
        self.realms
            .values_mut()
            .find_map(|realm| realm.space_for_handle_mut(handle))
    }

    /// A fresh desktop in `group`, where it is so it can be shown: with
    /// dynamic desktops the trailing empty one the realm keeps (added first if
    /// the last is in use), with explicit desktops a new one every time.
    pub fn fresh_desktop_in_group(
        &mut self,
        group: &WorkspaceGroupHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<(Output, usize)> {
        let dynamic = self.workspaces().dynamic;
        let (output, set) = self
            .workspaces_mut()
            .sets
            .iter_mut()
            .find(|(_, set)| set.group == *group)?;
        if !dynamic || set.workspaces.last().is_none_or(|last| !last.is_empty()) {
            set.add_empty_workspace(workspace_state);
        }
        Some((output.clone(), set.workspaces.len() - 1))
    }

    /// Move `handle` to the output `group` is on, inside the realm on screen.
    pub fn assign_desktop(
        &mut self,
        handle: &WorkspaceHandle,
        group: &WorkspaceGroupHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> bool {
        let moved = self
            .workspaces_mut()
            .assign_desktop(handle, group, workspace_state);
        if moved {
            self.refit_moved_desktops(&[*handle]);
            self.refresh_removable(workspace_state);
            self.follow_game_desktops();
        }
        moved
    }

    /// Configure the fullscreen windows on desktops that changed output for the new one;
    /// they stay sized for the output they left until configured again.
    pub fn refit_moved_desktops(&self, moved: &[WorkspaceHandle]) {
        let keep = self.game_mode.spoof_requested.as_ref().map(|r| &r.surface);
        for space in moved
            .iter()
            .filter_map(|handle| self.workspaces().space_for_handle(handle))
        {
            space.refit_fullscreen(keep, RefitPass::Output);
            space.refit_fullscreen(keep, RefitPass::Xwayland { rescaled: &[] });
        }
    }

    /// Of `a` and `b`, desktops on two outputs to trade places, a fullscreen window's own
    /// desktop that goes over alone, and the empty one that stays where it is as its home.
    pub fn own_desktop_moves_alone(
        &self,
        a: &WorkspaceHandle,
        b: &WorkspaceHandle,
    ) -> Option<(WorkspaceHandle, WorkspaceHandle)> {
        let realm = self.workspaces();
        own_desktop_moves_alone(
            a,
            b,
            |handle| {
                realm
                    .fullscreen_desktops
                    .iter()
                    .any(|f| f.desktop == *handle)
            },
            |handle| {
                realm
                    .space_for_handle(handle)
                    .is_some_and(|w| w.is_empty() && !w.pinned)
            },
        )
    }

    /// Exchange two desktops on different outputs, inside the realm on screen.
    pub fn swap_desktops(
        &mut self,
        a: &WorkspaceHandle,
        b: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> bool {
        let swapped = self.workspaces_mut().swap_desktops(a, b, workspace_state);
        if swapped {
            self.refit_moved_desktops(&[*a, *b]);
            self.refresh_removable(workspace_state);
            self.follow_game_desktops();
        }
        swapped
    }

    /// The desktop each seat is on: the one on screen where its active window is.
    pub fn desktops_seats_are_on(&self) -> Vec<(Seat<State>, Output, WorkspaceHandle)> {
        self.seats
            .iter()
            .filter_map(|seat| {
                let output = seat.active_window_output();
                let handle = self.active_space(&output)?.handle;
                Some((seat.clone(), output, handle))
            })
            .collect()
    }

    /// Keep each seat in `on` with its desktop where that desktop moved to another output:
    /// show it there and make that output the seat's. Returns the window each such seat's
    /// keyboard goes to.
    pub fn follow_moved_desktops(
        &mut self,
        on: Vec<(Seat<State>, Output, WorkspaceHandle)>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Vec<(Seat<State>, Option<KeyboardFocusTarget>)> {
        let mut follows = Vec::new();
        for (seat, was, handle) in on {
            let Some((output, idx)) = moved_desktop_place(&self.workspaces().sets, &handle, &was)
            else {
                continue;
            };
            if self.workspaces().active_num(&output).1 != idx {
                let _ = self.activate(
                    &output,
                    idx,
                    WorkspaceDelta::new_shortcut(),
                    workspace_state,
                );
            }
            seat.set_active_output(&output);
            seat.set_focused_output(Some(&output));
            seat.set_window_output(Some(&output));
            let target = self
                .workspaces()
                .space_for_handle(&handle)
                .and_then(|workspace| workspace.focus_stack.get(&seat).last().cloned())
                .map(Into::<KeyboardFocusTarget>::into);
            follows.push((seat, target));
        }
        follows
    }

    /// Remove `handle`. A desktop with windows hands them to the one before it
    /// (after it, for the first); the last desktop of a set stays.
    pub fn remove_desktop(
        &mut self,
        handle: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> bool {
        let seats: Vec<Seat<State>> = self.seats.iter().cloned().collect();
        for realm in self.realms.values_mut() {
            if let Some(removed) = remove_desktop_in(
                &mut realm.sets,
                realm.dynamic,
                handle,
                workspace_state,
                &seats,
            ) {
                return removed;
            }
        }
        false
    }

    /// Prunes the desktop a moved window left empty, even the one on screen,
    /// which hands over to `to`. Explicit desktops are never taken away.
    pub fn drop_emptied_desktop(
        &mut self,
        from: &WorkspaceHandle,
        to: &WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) -> bool {
        let Some(realm) = self.realms.values_mut().find(|realm| {
            realm
                .sets
                .values()
                .any(|set| set.workspaces.iter().any(|w| w.handle == *from))
        }) else {
            return false;
        };
        if !realm.dynamic {
            return false;
        }
        let global = realm.mode == WorkspaceMode::Global;
        let landed = leave_emptied_desktop(
            &mut realm.sets,
            global,
            from,
            to,
            workspace_state,
            xdg_activation_state,
        );
        realm.refresh(workspace_state, xdg_activation_state);
        landed
    }

    /// The realm holding `handle`, active or not.
    pub fn realm_for_handle(&self, handle: &WorkspaceHandle) -> Option<&Workspaces> {
        // The set kept while no output has one is still rendered, on the output that takes it.
        self.realms.values().find(|realm| {
            realm.space_for_handle(handle).is_some()
                || realm
                    .backup_set
                    .as_ref()
                    .is_some_and(|set| set.workspaces.iter().any(|w| &w.handle == handle))
        })
    }

    /// Every workspace group with the realm it belongs to.
    pub fn realm_groups(&self) -> impl Iterator<Item = (&str, WorkspaceGroupHandle)> {
        self.realms
            .iter()
            .flat_map(|(id, realm)| realm.sets.values().map(move |set| (id.as_str(), set.group)))
    }

    pub fn realm_ids(&self) -> impl Iterator<Item = &str> {
        self.realms.keys().map(String::as_str)
    }

    /// Create a realm if it does not exist yet, giving it a desktop set for
    /// every connected output.
    ///
    /// Realms appear on demand rather than being provisioned up front: the
    /// registry can name one we have never seen — after a restart, or when a
    /// workspace is created while we are running — and the answer has to be a
    /// working realm rather than a failure.
    pub fn ensure_realm(
        &mut self,
        id: &str,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        if self.realms.contains_key(id) {
            return;
        }
        let mut realm = self
            .realms
            .get(&self.active_realm)
            .expect("active_realm always names a realm")
            .new_sibling();
        // Give it the outputs the machine actually has, or it would come up
        // with nowhere to put a window.
        let outputs: Vec<Output> = self.workspaces().sets.keys().cloned().collect();
        for output in &outputs {
            realm.add_output(output, workspace_state);
        }
        // Only the realm on screen advertises its groups on an output.
        if id != self.active_realm {
            for (output, set) in &realm.sets {
                workspace_state.remove_group_output(&set.group, output);
            }
        }
        tracing::info!(realm = id, outputs = outputs.len(), "realm created");
        self.realms.insert(id.to_string(), realm);
    }

    /// Which realms belong to a workspace that is gone.
    ///
    /// Keyed on every workspace the registry KNOWS, never on the ones it is
    /// running: a workspace the user disables goes dormant, drops out of the
    /// running set and keeps both its entry and its realm, so re-enabling it
    /// finds the desktops it had. Only a workspace the registry no longer lists
    /// at all has been deleted.
    ///
    /// The realm on screen is never doomed, whatever the registry says — the
    /// active realm is an invariant, and the switch that moves off a deleted one
    /// runs before this does.
    fn doomed_realms<'a>(
        realms: impl Iterator<Item = &'a String>,
        known: &[String],
        active: &str,
    ) -> Vec<String> {
        // A registry that lists nothing is one we failed to read, not a
        // machine with no workspaces: there is always at least the default
        // one, and `List` failing or failing to parse yields an empty set
        // exactly like a machine wiped clean. Closing every window on a bus
        // hiccup is not a trade worth making, so an empty list reaps nothing.
        if known.is_empty() {
            return Vec::new();
        }
        realms
            .filter(|id| id.as_str() != active && !known.iter().any(|k| k == *id))
            .cloned()
            .collect()
    }

    /// Drop every realm the registry no longer lists — a workspace that has
    /// been deleted — and take its windows with it.
    ///
    /// A workspace's own apps die with its slice, so what is left here is a
    /// machine-plane app whose window happened to be placed in that realm.
    /// Nothing would ever kill it: the realm is unreachable, so the window is
    /// never drawn, never focusable, and yet still advertised — a taskbar
    /// shows it running, and clicking does nothing, because the window it
    /// names is in a workspace that no longer exists.
    ///
    /// So each is asked to close, and its toplevel is retired here rather than
    /// waiting for a client that may never answer. Retiring the desktops and
    /// their group matters for the same reason: a protocol object outliving
    /// what it describes is a thing clients keep listing forever.
    ///
    /// The realm on screen is never removed, whatever the registry says: the
    /// active one is an invariant, and the switch that moves off it comes
    /// first.
    pub fn retain_realms(
        &mut self,
        known: &[String],
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        toplevel_info: &mut ToplevelInfoState<State, CosmicSurface>,
    ) {
        let doomed = Self::doomed_realms(self.realms.keys(), known, &self.active_realm);

        for id in doomed {
            let bound = (self.stream_realms.iter())
                .filter(|(_, realm)| *realm == id)
                .map(|(output, _)| output.clone())
                .collect::<Vec<_>>();
            for output in bound {
                self.unbind_stream_realm(&output, workspace_state);
            }
            let Some(realm) = self.realms.shift_remove(&id) else {
                continue;
            };
            let mut closed = 0usize;
            for (_output, set) in realm.sets {
                let leftovers = set
                    .minimized_windows
                    .iter()
                    .flat_map(|minimized| minimized.windows())
                    .chain(
                        set.sticky_layer
                            .mapped()
                            .flat_map(|m| m.windows().map(|(s, _)| s)),
                    );
                for surface in leftovers {
                    self.close_asks.retain(|window| *window != surface);
                    surface.close();
                    toplevel_info.remove_toplevel(&surface);
                    closed += 1;
                }
                for workspace in set.workspaces {
                    let surfaces = workspace
                        .mapped()
                        .flat_map(|m| m.windows().map(|(s, _)| s))
                        .chain(
                            workspace
                                .minimized_windows
                                .iter()
                                .flat_map(|minimized| minimized.windows()),
                        )
                        .chain(
                            workspace
                                .fullscreen_surfaces
                                .iter()
                                .map(|fullscreen| fullscreen.surface.clone()),
                        )
                        .collect::<Vec<_>>();
                    for surface in surfaces {
                        self.close_asks.retain(|window| *window != surface);
                        surface.close();
                        toplevel_info.remove_toplevel(&surface);
                        closed += 1;
                    }
                    workspace_state.remove_workspace(workspace.handle);
                }
                workspace_state.remove_workspace_group(set.group);
            }
            tracing::info!(
                realm = id,
                windows = closed,
                "realm removed with its workspace"
            );
        }
    }

    /// Put a realm on screen, and return the window that asked to come forward there.
    /// `None` adopts the login realm without presenting it as a user switch.
    ///
    /// Only the active realm's workspace groups carry outputs, so pagers and
    /// docks — which group by output — see one realm's desktops at a time. The
    /// handles themselves are left alone: destroying and recreating them on
    /// every switch would be protocol churn on the 300ms path (W-9), and
    /// clients that keep handles across a switch would see them all die.
    pub fn switch_realm(
        &mut self,
        id: &str,
        animation: Option<WorkspaceTransition>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> RealmArrival {
        if self.active_realm == id {
            return RealmArrival::default();
        }
        self.ensure_realm(id, workspace_state);
        if animation.is_some() {
            for screen in self.screens() {
                // A stream output stays in its own realm.
                if screen.realm == self.active_realm {
                    self.grounds
                        .leave(&screen.output, &screen.realm, screen.own);
                }
            }
        }

        let previous = std::mem::replace(&mut self.active_realm, id.to_string());
        self.realm_transition = animation.map(|animation| {
            let forward = self
                .realms
                .get_index_of(&previous)
                .zip(self.realms.get_index_of(&self.active_realm))
                .is_none_or(|(from, to)| from < to);
            RealmTransition {
                from: previous.clone(),
                started: Instant::now(),
                forward,
                animation,
                effects: self
                    .realms
                    .get(&self.active_realm)
                    .into_iter()
                    .flat_map(|realm| realm.sets.keys().cloned())
                    .filter(|output| self.stream_realm(output).is_none())
                    .map(|output| {
                        (
                            output,
                            RealmEffect {
                                id: Id::new(),
                                captured: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                                    false,
                                )),
                            },
                        )
                    })
                    .collect(),
                seed: realm_transition_seed(&previous, id),
            }
        });
        if let Some(realm) = self.realms.get(&previous) {
            for (output, set) in &realm.sets {
                workspace_state.remove_group_output(&set.group, output);
            }
        }
        // A bound stream output keeps its realm's set: back home, then into the new realm.
        for (output, realm) in &self.stream_realms {
            swap_realm_sets(&mut self.realms, output, &previous, realm);
            swap_realm_sets(&mut self.realms, output, &self.active_realm, realm);
        }
        if let Some(realm) = self.realms.get(&self.active_realm) {
            for (output, set) in &realm.sets {
                workspace_state.add_group_output(&set.group, output);
            }
        }
        self.carry_machine_windows(&previous, workspace_state, evlh);
        self.rearrange_sandboxed_zones(&previous);
        self.tend_grounds(true);
        tracing::info!(from = previous, to = id, "realm switched");
        RealmArrival {
            window: self.realm_activation.switched(id),
            game: self.game_realm_activation.switched(id),
        }
    }

    /// Show `game` on desktop `ws` once its realm comes on screen, when it is off screen now.
    /// False when there is nothing to wait for.
    pub fn show_after_realm_switch(&mut self, game: AwaitedGame, ws: &WorkspaceHandle) -> bool {
        let Some(realm) = realm_waited_for(&self.realms, &self.active_realm, ws) else {
            return false;
        };
        self.game_realm_activation.ask(game, realm);
        true
    }

    /// After a switch away from `previous`, give back the edges a sandboxed app reserves in the
    /// workspace now shown and take back those of `previous` ([`Self::sandboxed_off_realm`]).
    fn rearrange_sandboxed_zones(&mut self, previous: &str) {
        let outputs = self.outputs().cloned().collect::<Vec<_>>();
        let switched = |realm: Option<&String>| {
            realm.is_some_and(|realm| realm == previous || *realm == self.active_realm)
        };
        let moved = outputs.iter().any(|output| {
            layer_map_for_output(output).layers().any(|layer| {
                switched(self.layer_realms.get(&layer.wl_surface().id()))
                    && layer
                        .wl_surface()
                        .client()
                        .is_some_and(|client| crate::display_grants::sandboxed(&client))
            })
        });
        if !moved {
            return;
        }
        for output in &outputs {
            self.override_slide_exclusive_zones(output);
            layer_map_for_output(output).arrange();
        }
        self.workspaces_mut().recalculate();
    }

    /// Move the machine-plane windows in realm `from` into the one on screen,
    /// each onto the desktop showing on its output.
    ///
    /// They belong to no workspace, so they go wherever the user does: a
    /// window left behind in a realm off screen could neither be seen nor
    /// reached. A workspace app's window stays with its workspace.
    fn carry_machine_windows(
        &mut self,
        from: &str,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) {
        let Some(realm) = self.realms.get(from) else {
            return;
        };
        let carried = realm
            .spaces()
            .flat_map(|space| {
                space
                    .get_fullscreen_surfaces()
                    .map(|f| f.surface.clone())
                    .chain(space.mapped().flat_map(|m| m.windows().map(|(w, _)| w)))
                    .chain(space.minimized_windows.iter().flat_map(|m| m.windows()))
                    .map(move |window| (space.handle, space.output().clone(), window))
            })
            .filter(|(_, output, window)| {
                self.client_workspace(window).is_none() && self.stream_realm(output).is_none()
            })
            .collect::<Vec<_>>();
        for (from, output, window) in carried {
            let Some(to) = self.active_space(&output).map(|space| space.handle) else {
                continue;
            };
            // Not followed: the desktop it lands on is the one showing.
            let _ = self.move_window(
                None,
                &window,
                &from,
                &to,
                false,
                None,
                workspace_state,
                evlh,
            );
        }
    }

    /// Add an output to **every** realm, not just the one on screen.
    ///
    /// A realm that missed a hot-plug would have nowhere to put a window on
    /// that monitor the moment you switched to it.
    pub fn add_output(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let added = !self.workspaces().sets.contains_key(output);
        let active = self.active_realm.clone();
        for (id, realm) in &mut self.realms {
            realm.add_output(output, workspace_state);
            // Only the realm on screen advertises its groups on this output.
            if *id != active {
                for set in realm.sets.values() {
                    workspace_state.remove_group_output(&set.group, output);
                }
            }
        }
        self.follow_game_desktops();
        if added {
            // The first output after none may not be the one the seats were left on.
            for seat in self.seats.iter() {
                if !self.outputs().any(|o| *o == seat.active_output()) {
                    seat.set_active_output(output);
                    seat.set_focused_output(None);
                }
            }
            self.follow_focus_to_outputs();
        }
    }

    /// The realm stream output `output` is bound to, if any.
    pub fn stream_realm(&self, output: &Output) -> Option<&str> {
        (self.stream_realms.iter())
            .find(|(bound, _)| bound == output)
            .map(|(_, realm)| realm.as_str())
    }

    /// Show `realm`'s desktops on stream output `output` from now on, whatever realm the
    /// screens show; the realm on screen does not change.
    pub fn bind_stream_realm(
        &mut self,
        output: &Output,
        realm: &str,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        if self.stream_realm(output) == Some(realm) {
            return;
        }
        self.unbind_stream_realm(output, workspace_state);
        self.ensure_realm(realm, workspace_state);
        self.exchange_stream_set(output, realm, workspace_state);
        self.stream_realms.push((output.clone(), realm.to_owned()));
        tracing::info!(
            output = output.name(),
            realm,
            "stream output bound to realm"
        );
    }

    /// Give stream output `output` back to the realm on screen.
    pub fn unbind_stream_realm(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let Some(at) = self.stream_realms.iter().position(|(o, _)| o == output) else {
            return;
        };
        let (_, realm) = self.stream_realms.remove(at);
        self.exchange_stream_set(output, &realm, workspace_state);
    }

    /// Swap `output`'s set between the realm on screen and `realm`; only the active realm's
    /// groups carry outputs.
    fn exchange_stream_set(
        &mut self,
        output: &Output,
        realm: &str,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        if realm == self.active_realm {
            return;
        }
        if let Some(set) = self.workspaces().sets.get(output) {
            workspace_state.remove_group_output(&set.group, output);
        }
        swap_realm_sets(&mut self.realms, output, &self.active_realm, realm);
        if let Some(set) = self.workspaces().sets.get(output) {
            workspace_state.add_group_output(&set.group, output);
        }
    }

    pub fn active_workspace(&self) -> Option<&str> {
        self.active_workspace.as_deref()
    }

    pub fn set_active_workspace(&mut self, workspace: Option<String>) {
        self.active_workspace = workspace;
    }

    pub fn set_active_workspace_name(&mut self, name: Option<String>) {
        self.active_workspace_name = name.filter(|name| !name.is_empty());
    }

    pub fn set_active_workspace_icon(&mut self, icon: Option<String>) {
        self.active_workspace_icon = icon;
    }

    pub fn set_workspace_accents(&mut self, accents: HashMap<String, [f32; 3]>) {
        self.workspace_accents = accents
            .into_iter()
            .map(|(id, [r, g, b])| (id, iced_core::Color::from_rgb(r, g, b)))
            .collect();
    }

    /// The colour washed over `realm`'s wallpaper: its own, so a preview of a
    /// desktop elsewhere already looks as it will on arrival. None outside workspaces.
    pub fn desktop_wash(&self, realm: &str) -> Option<iced_core::Color> {
        self.workspace_accents
            .get(realm)
            .and_then(|accent| self.theme.workspace_color(*accent))
    }

    /// The Kora workspace on screen, named and marked as the bar shows it; None outside workspaces.
    pub fn overview_workspace(&self) -> Option<overview::chrome::WorkspaceMark> {
        let id = self.active_workspace.clone()?;
        Some(overview::chrome::WorkspaceMark {
            name: self
                .active_workspace_name
                .clone()
                .unwrap_or_else(|| crate::fl!("overview-title")),
            icon: self.active_workspace_icon.clone(),
            color: self.desktop_wash(&id),
            id,
        })
    }

    /// Name the workspace just arrived in, replacing any earlier name at once,
    /// and wash its colour in while the switch plays. Reduced motion skips the wash.
    pub fn announce_realm_switch(&mut self, evlh: &LoopHandle<'static, State>) {
        self.switch_wash = None;
        self.arrival_cue = None;
        let Some(id) = self.active_workspace.clone() else {
            return;
        };
        let max_width = self
            .outputs()
            .map(|output| output.geometry().size.w)
            .min()
            .unwrap_or(0) as f32;
        let banner = element::switch_banner::SwitchBanner::new(
            &id,
            self.active_workspace_name.clone().unwrap_or_default(),
            self.desktop_wash(&id),
            self.active_workspace_icon.as_deref(),
            max_width,
        );
        let banner = banner.into_element(self.outputs().cloned(), evlh.clone(), self.theme.clone());
        self.arrival_cue = Some(element::switch_banner::ArrivalCue::new(
            banner,
            Instant::now(),
            &self.theme,
        ));
        if self.theme.reduced_motion {
            return;
        }
        let Some(transition) = self.realm_transition.as_ref() else {
            return;
        };
        self.switch_wash = Some(element::switch_banner::SwitchWash::new(
            self.theme.halo_accent(),
            transition.forward,
            transition.started,
            realm_transition_duration(transition.animation, self.theme.motion),
        ));
    }

    /// The switch's wash while it plays, with how far through it is.
    pub fn switch_wash(&self) -> Option<(&element::switch_banner::SwitchWash, f32)> {
        let wash = self
            .switch_wash
            .as_ref()
            .filter(|_| self.session_lock.is_none())?;
        Some((wash, wash.progress()?))
    }

    /// The arrival cue while it shows, with its strength now.
    pub fn arrival_cue(&self) -> Option<(&element::switch_banner::ArrivalCue, f32)> {
        let cue = self.arrival_cue.as_ref()?;
        let locked = self.session_lock.is_some();
        Some((cue, cue.opacity(&self.theme.motion, locked)?))
    }

    /// Drop the cue and its wash: the lock screen covers what they named.
    pub fn clear_switch_cues(&mut self) {
        self.arrival_cue = None;
        self.switch_wash = None;
    }

    /// A key or click dismisses the cue; the input still goes where it was meant to.
    pub fn dismiss_arrival_cue(&mut self) -> bool {
        self.arrival_cue.take().is_some()
    }

    pub fn set_workspace_accent(&mut self, accent: Option<iced_core::Color>, realm_changed: bool) {
        if self.theme.workspace_accent == accent && !realm_changed {
            return;
        }
        self.theme.workspace_accent = accent;
        let theme = self.theme.clone();
        self.workspaces_mut().set_theme(theme);
    }

    pub fn set_halo_overview(&self, on: bool) {
        if element::window::set_halo_overview(on) {
            element::window::CosmicWindow::refresh_all_halos(self);
        }
    }

    /// Returns true exactly once, for adoption of the login workspace.
    pub fn take_initial_realm_activation(&mut self) -> bool {
        !std::mem::replace(&mut self.realm_initialized, true)
    }

    /// Whether workspaces are live — opted into, and a registry answering.
    ///
    /// Gates the switch gesture only; visibility keys off `active_workspace`.
    pub fn workspaces_live(&self) -> bool {
        self.workspace_registry
    }

    pub fn set_workspace_registry_present(&mut self, present: bool) {
        self.workspace_registry = present;
    }

    /// The workspace a window's client was launched into, if any.
    /// Where the windows of `apps` in Kora workspace `workspace` are, for `inc.kora.WindowPlaces1`.
    pub fn window_places(
        &self,
        workspace: Option<&str>,
        apps: &[String],
    ) -> Vec<kora_window_places_client::Place> {
        let mut places = Vec::new();
        for (output, set) in self.realms.values().flat_map(|realm| realm.sets.iter()) {
            for (desktop, space) in set.workspaces.iter().enumerate() {
                for mapped in space.mapped() {
                    let window = mapped.active_window();
                    let app = window.app_id();
                    if !apps.contains(&app)
                        || self.client_workspace(&window).as_deref() != workspace
                    {
                        continue;
                    }
                    let maximized = mapped.is_maximized(false);
                    // A maximized window keeps the rectangle it unmaximizes to.
                    let restored = maximized
                        .then(|| *mapped.last_geometry.lock().unwrap())
                        .flatten();
                    let Some(rect) = restored.or_else(|| space.element_geometry(mapped)) else {
                        continue;
                    };
                    places.push(kora_window_places_client::Place {
                        app,
                        output: output.name(),
                        desktop: u32::try_from(desktop).unwrap_or(u32::MAX),
                        x: rect.loc.x,
                        y: rect.loc.y,
                        width: rect.size.w,
                        height: rect.size.h,
                        maximized,
                    });
                }
            }
        }
        places
    }

    /// The desktop a placed window goes to, when its realm still has it.
    fn place_desktop(
        &self,
        window: &CosmicSurface,
        place: &kora_window_places_client::Place,
    ) -> Option<WorkspaceHandle> {
        let realm = crate::workspace_tag::realm_for(
            self.client_workspace(window).as_deref(),
            &self.active_realm,
        );
        let (_, set) = self
            .realms
            .get(&realm)?
            .sets
            .iter()
            .find(|(output, _)| output.name() == place.output)?;
        let desktop = usize::try_from(place.desktop).ok()?;
        set.workspaces.get(desktop).map(|space| space.handle)
    }

    pub fn client_workspace(&self, window: &CosmicSurface) -> Option<String> {
        if let Some(x11) = window.x11_surface() {
            return crate::workspace_tag::of_x11(x11);
        }
        crate::workspace_tag::of_client(&window.wl_surface()?.client()?)
    }

    /// Is an X11 window's server visible in the workspace on screen? A
    /// workspace's menus and tooltips are drawn, and take input, there only.
    pub fn x11_in_active_workspace(&self, surface: &X11Surface) -> bool {
        crate::workspace_tag::visible_in(
            crate::workspace_tag::of_x11(surface).as_deref(),
            self.active_workspace(),
        )
    }

    /// Is this surface's client visible in the workspace on screen?
    ///
    /// The gate for capture and for window listings. Machine-plane clients (the
    /// panel, dock, launcher) have no workspace and stay visible everywhere;
    /// with no registry running nothing is hidden at all.
    pub fn surface_in_active_workspace(&self, surface: &WlSurface) -> bool {
        let workspace = surface
            .client()
            .and_then(|client| crate::workspace_tag::of_client(&client));
        crate::workspace_tag::visible_in(workspace.as_deref(), self.active_workspace())
    }

    /// Is this window listed while the realm on screen is showing?
    ///
    /// A workspace app's window is listed in its own workspace, which its client
    /// answers. A machine-plane window has no workspace of its own, so it is
    /// listed where it is, which is the realm on screen: see
    /// `carry_machine_windows`. Listing it everywhere showed it running in
    /// every workspace while it could be reached in one.
    pub fn listed_in_active_realm(&self, window: &CosmicSurface) -> bool {
        let Some(surface) = window.wl_surface() else {
            return true;
        };
        if self.client_workspace(window).is_some() || self.active_workspace().is_none() {
            return self.surface_in_active_workspace(&surface);
        }
        machine_window_listed(self.workspaces().holds(&surface), || {
            self.dragging(&surface)
        })
    }

    /// Whether a seat is dragging `surface`'s window. A move takes the window off its
    /// desktop until the drop, so no desktop holds it meanwhile.
    fn dragging(&self, surface: &WlSurface) -> bool {
        self.seats.iter().any(|seat| {
            seat.user_data()
                .get::<SeatMoveGrabState>()
                .is_some_and(|state| {
                    state.lock().unwrap().as_ref().is_some_and(|grab| {
                        grab.element().has_surface(surface, WindowSurfaceType::ALL)
                    })
                })
        })
    }

    /// Whether `window` is on a desktop on screen, and whether a fullscreen window is
    /// drawn over it there.
    pub fn toplevel_visibility(
        &self,
        window: &CosmicSurface,
    ) -> crate::wayland::protocols::toplevel_visibility::Visibility {
        use crate::wayland::protocols::toplevel_visibility::Visibility;
        let minimized = window.is_minimized();
        let hidden = Visibility {
            minimized,
            ..Visibility::default()
        };
        let Some(surface) = window.wl_surface() else {
            return hidden;
        };
        if !self.listed_in_active_realm(window) {
            return hidden;
        }
        if self.dragging(&surface) {
            return Visibility {
                active_workspace: true,
                ..hidden
            };
        }
        let workspaces = self.workspaces();
        let desktop = match workspaces.space_holding(&surface) {
            Some(space) => workspaces.output_showing(&space.handle).map(|_| space),
            // A sticky window shows on whichever desktop its output shows.
            None => workspaces
                .iter()
                .find(|(_, set)| {
                    set.sticky_layer
                        .mapped()
                        .any(|m| m.has_surface(&surface, WindowSurfaceType::ALL))
                })
                .and_then(|(output, _)| workspaces.active(output))
                .map(|(_, space)| space),
        };
        let fullscreen_over = desktop.is_some_and(|space| {
            self.seats.last_active_checked().is_some_and(|seat| {
                space.fullscreen_on_top(seat)
                    && space
                        .get_fullscreen(seat)
                        .is_some_and(|fullscreen| &fullscreen.surface != window)
            })
        });
        placed_visibility(minimized, desktop.is_some(), fullscreen_over)
    }

    // These four take the seats, which Shell owns. Reaching them through
    // `workspaces_mut()` would borrow all of Shell and lock `seats` out for the
    // duration — the disjoint field borrow a `pub` field used to allow. Inside
    // this impl the disjoint borrow still works, so the operation lives here
    // and the callers stop needing both halves at once.

    pub fn update_tiling_enabled(
        &mut self,
        enabled: bool,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        // Machine-wide setting, so every realm follows it — not just the one
        // on screen, which would otherwise drift from the rest on a switch.
        for realm in self.realms.values_mut() {
            realm.update_tiling_enabled(enabled, guard, self.seats.iter());
        }
    }

    pub fn update_autotile(&mut self, autotile: bool, guard: &mut WorkspaceUpdateGuard<'_, State>) {
        // Machine-wide setting, so every realm follows it — not just the one
        // on screen, which would otherwise drift from the rest on a switch.
        for realm in self.realms.values_mut() {
            realm.update_autotile(autotile, guard, self.seats.iter());
        }
    }

    pub fn update_autotile_behavior(
        &mut self,
        behavior: TileBehavior,
        guard: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        // Machine-wide setting, so every realm follows it — not just the one
        // on screen, which would otherwise drift from the rest on a switch.
        for realm in self.realms.values_mut() {
            realm.update_autotile_behavior(behavior, guard, self.seats.iter());
        }
    }

    /// Remove an output from **every** realm — see `add_output`.
    pub fn remove_output(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        xdg_activation_state: &XdgActivationState,
    ) {
        // A bound set goes home first, so its windows stay in their own realm.
        self.unbind_stream_realm(output, workspace_state);
        self.stream_overrides.retain(|(_, stream)| stream != output);
        let present = self.workspaces().sets.contains_key(output);
        for realm in self.realms.values_mut() {
            realm.remove_output(
                output,
                self.seats.iter(),
                workspace_state,
                xdg_activation_state,
            );
        }
        self.follow_game_desktops();
        // A session with no desktop yet goes to the first remaining output.
        if self.game_mode.output.as_ref() == Some(output) {
            let next = self.outputs().next().cloned();
            self.game_mode.output = next;
        }
        if present {
            self.follow_focus_to_outputs();
        }
    }

    /// Focus is checked against the seat's focused output, which a leaving output clears and a
    /// returning one does not set: point it at the output now showing the focused window.
    fn follow_focus_to_outputs(&self) {
        for seat in self.seats.iter() {
            let Some(surface) = seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .filter(|target| {
                    matches!(
                        target,
                        KeyboardFocusTarget::Element(_) | KeyboardFocusTarget::Fullscreen(_)
                    )
                })
                .and_then(|target| target.wl_surface().map(|surface| surface.into_owned()))
            else {
                continue;
            };
            let Some(output) = self
                .workspace_for_surface(&surface)
                .and_then(|(handle, _)| self.workspaces().output_showing(&handle).cloned())
            else {
                continue;
            };
            seat.set_focused_output(Some(&output));
            seat.set_window_output(Some(&output));
        }
    }

    pub fn new(config: &Config) -> Self {
        let mut theme = crate::comp_theme::CompTheme::from_current();
        // The layers keep their own copy of the theme: give it the choice from the start.
        theme.set_reduced_motion(config.cosmic_conf.reduced_motion);

        let tiling_exceptions = layout::TilingExceptions::new(config.tiling_exceptions.iter());

        Shell {
            // One realm to begin with, holding everything as before. More
            // appear on demand when the registry names them.
            realms: IndexMap::from([(
                DEFAULT_REALM.to_string(),
                Workspaces::new(config, theme.clone()),
            )]),
            active_realm: DEFAULT_REALM.to_string(),
            realm_transition: None,
            realm_initialized: false,
            active_workspace: None,
            active_workspace_name: None,
            active_workspace_icon: None,
            workspace_accents: HashMap::new(),
            switch_wash: None,
            arrival_cue: None,
            workspace_registry: false,
            seats: Seats::new(),

            pending_windows: Vec::new(),
            pending_layers: Vec::new(),
            pending_activations: HashMap::new(),
            realm_activation: RealmActivation::default(),
            game_realm_activation: RealmActivation::default(),
            override_redirect_windows: Vec::new(),
            pip: Default::default(),
            stream_places: Default::default(),
            stream_realms: Vec::new(),
            stream_overrides: Vec::new(),
            stream_pointers: HashMap::new(),
            session_lock: None,
            previous_workspace_idx: None,
            xwayland_keyboard_grab: None,

            theme,
            active_hint: config.cosmic_conf.active_hint,
            overview_mode: OverviewMode::None,
            swap_indicator: None,
            perf_badge: None,
            resize_mode: ResizeMode::None,
            resize_state: None,
            resize_indicator: None,
            appearance_conf: config.cosmic_conf.appearance_settings,
            zoom_state: None,
            game_mode: GameMode::default(),
            game_sessions: Default::default(),
            close_asks: Default::default(),
            expected_places: Default::default(),
            game_processes: Vec::new(),
            tearing_allowed: false,
            game_mode_fps_limit: 0,
            game_mode_vrr: crate::dbus::game_mode::VrrMode::Auto,
            game_mode_frametime_ns: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            game_mode_tearing_supported: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )),
            game_mode_scaling: (0, 0, crate::dbus::game_mode::ScalingMode::Fit),
            game_mode_sharpness: crate::backend::render::nis::DEFAULT_SHARPNESS,
            game_mode_filter: crate::dbus::game_mode::ScalingFilter::Auto,
            tiling_exceptions,
            hidden_surfaces: std::collections::HashSet::new(),
            layer_realms: std::collections::HashMap::new(),
            client_exclusive_zones: std::collections::HashMap::new(),

            // Layer surface fade-in tracking
            layer_fade_in: std::collections::HashMap::new(),
            unlock_snapshot: Mutex::new(HashMap::new()),
            unlock_fade: None,
            lock_fade_in: None,
            lock_fade_in_started: false,
            logout_hold: false,
            grounds: ground::Grounds::default(),
            shutdown_fade: None,
            handoff_holds: 0,
            handoff_hold_seen: false,
            pending_layer_fade_in: std::collections::HashMap::new(),
            layer_fade_out: std::collections::HashMap::new(),

            // Layer surfaces that follow the cursor to whichever output
            output_agnostic_layers: std::collections::HashSet::new(),
            pointer_following_layers: std::collections::HashSet::new(),
            focus_following_layers: std::collections::HashSet::new(),

            // Exclusive keyboard focus already granted (avoid re-granting every frame)
            exclusive_focus_granted: std::collections::HashSet::new(),
            given_up_overlays: std::collections::HashSet::new(),

            // Compositor-driven auto-hide surfaces
            auto_hide_surfaces: Vec::new(),

            // Layer slide animations (visibility-protocol triggered)
            layer_slides: Vec::new(),
            asides: Vec::new(),
            slide_held: std::collections::HashSet::new(),
            slide_hold_ez: None,

            // No interactive side-panel resize in progress
            active_layer_resize: None,
            layer_resize_settle: None,
            active_layer_resize_anim: None,
            edge_hover: None,
            edge_drag_ghost: None,
            layer_maximize: None,

            // Fade+rise open/close animations (the default layer transition)
            layer_opens: Vec::new(),
            pending_layer_opens: std::collections::HashMap::new(),
            layer_opened_once: std::collections::HashSet::new(),
            layer_closes: Vec::new(),
            rise_surfaces: std::collections::HashSet::new(),

            // Per-surface show/hide transition overrides
            layer_transitions: std::collections::HashMap::new(),

            // Original X11 geometry at map time
            original_x11_positions: HashMap::new(),

            #[cfg(feature = "debug")]
            debug_active: false,
        }
    }

    pub fn activate(
        &mut self,
        output: &Output,
        idx: usize,
        workspace_delta: WorkspaceDelta,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<Point<i32, Global>, InvalidWorkspaceIndex> {
        let left = self.active_space(output).map(|ws| ws.handle);
        let result = match &mut Shell::realm_mut(&mut self.realms, &self.active_realm).mode {
            WorkspaceMode::OutputBound => {
                if let Some(set) = Shell::realm_mut(&mut self.realms, &self.active_realm)
                    .sets
                    .get_mut(output)
                {
                    if matches!(
                        self.overview_mode.active_trigger(),
                        Some(Trigger::Pointer(_) | Trigger::Touch(_))
                    ) {
                        set.workspaces[set.active].tiling_layer.cleanup_drag();
                    }
                    set.activate(idx, workspace_delta, workspace_state)?;

                    let output_geo = output.geometry();
                    Ok(
                        output_geo.loc
                            + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)),
                    )
                } else {
                    Err(InvalidWorkspaceIndex)
                }
            }
            WorkspaceMode::Global => {
                for set in self.workspaces_mut().sets.values_mut() {
                    set.activate(idx, workspace_delta, workspace_state)?;
                }
                let output_geo = output.geometry();
                Ok(output_geo.loc + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)))
            }
        };

        let shown = self.active_space(output).map(|ws| ws.handle);
        if left != shown {
            let parked = self.game_sessions.parked.iter_mut();
            for game in std::iter::once(&mut self.game_mode).chain(parked.map(|p| &mut p.mode)) {
                if game.active && game.workspace.is_some() && game.workspace == shown {
                    game.came_from = left;
                }
            }
        }

        // Re-evaluate auto-hide state after workspace switch — the new
        // workspace may or may not have maximized/fullscreen windows.
        if result.is_ok() {
            self.refresh_auto_hide();
        }

        result
    }

    pub fn update_workspace_delta(&mut self, output: &Output, delta: f64, forward: bool) {
        match &mut self.workspaces_mut().mode {
            WorkspaceMode::OutputBound => {
                if let Some(set) = self.workspaces_mut().sets.get_mut(output) {
                    set.update_workspace_delta(delta, forward);
                }
            }
            WorkspaceMode::Global => {
                for set in self.workspaces_mut().sets.values_mut() {
                    set.update_workspace_delta(delta, forward);
                }
            }
        }
    }

    pub fn end_workspace_swipe(
        &mut self,
        output: &Output,
        velocity: f64,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Result<Point<i32, Global>, InvalidWorkspaceIndex> {
        // Snapshot the theme's window spring for the velocity-seeded release.
        let window_spring = self.theme.motion.window_spring;
        let result =
            match &mut Shell::realm_mut(&mut self.realms, &self.active_realm).mode {
                WorkspaceMode::OutputBound => {
                    if let Some(set) = Shell::realm_mut(&mut self.realms, &self.active_realm)
                        .sets
                        .get_mut(output)
                    {
                        if matches!(
                            self.overview_mode.active_trigger(),
                            Some(Trigger::Pointer(_) | Trigger::Touch(_))
                        ) {
                            set.workspaces[set.active].tiling_layer.cleanup_drag();
                        }
                        if let Some((
                            _,
                            WorkspaceDelta::Gesture {
                                percentage: delta,
                                forward,
                            },
                        )) = set.previously_active
                        {
                            if (velocity > 0.0 && velocity.abs() >= GESTURE_VELOCITY_THRESHOLD)
                                || (velocity.abs() < GESTURE_VELOCITY_THRESHOLD
                                    && delta.abs() > GESTURE_POSITION_THRESHOLD)
                            {
                                set.activate(
                                    set.active,
                                    WorkspaceDelta::new_gesture_end(
                                        delta.abs(),
                                        velocity.abs(),
                                        forward,
                                        window_spring,
                                    ),
                                    workspace_state,
                                )?;
                            } else {
                                set.activate_previous(
                                    WorkspaceDelta::new_gesture_end(
                                        1.0 - delta.abs(),
                                        velocity.abs(),
                                        !forward,
                                        window_spring,
                                    ),
                                    workspace_state,
                                )?;
                            }
                        }

                        let output_geo = output.geometry();
                        Ok(output_geo.loc
                            + Point::from((output_geo.size.w / 2, output_geo.size.h / 2)))
                    } else {
                        Err(InvalidWorkspaceIndex)
                    }
                }
                WorkspaceMode::Global => {
                    for set in self.workspaces_mut().sets.values_mut() {
                        if let Some((
                            _,
                            WorkspaceDelta::Gesture {
                                percentage: delta,
                                forward,
                            },
                        )) = set.previously_active
                        {
                            if (velocity > 0.0 && velocity.abs() >= GESTURE_VELOCITY_THRESHOLD)
                                || (velocity.abs() < GESTURE_VELOCITY_THRESHOLD
                                    && delta.abs() > GESTURE_POSITION_THRESHOLD)
                            {
                                set.activate(
                                    set.active,
                                    WorkspaceDelta::new_gesture_end(
                                        delta.abs(),
                                        velocity.abs(),
                                        forward,
                                        window_spring,
                                    ),
                                    workspace_state,
                                )?;
                            } else {
                                set.activate_previous(
                                    WorkspaceDelta::new_gesture_end(
                                        1.0 - delta.abs(),
                                        velocity.abs(),
                                        !forward,
                                        window_spring,
                                    ),
                                    workspace_state,
                                )?;
                            }
                        }
                    }
                    Err(InvalidWorkspaceIndex)
                }
            };

        // Re-evaluate auto-hide state after workspace swipe completes.
        if result.is_ok() {
            self.refresh_auto_hide();
        }

        result
    }

    /// Whether `pid` is `ancestor`, or descends from it.
    fn process_descends_from(pid: u32, ancestor: u32) -> bool {
        Self::process_and_ancestors(pid).any(|process| process == ancestor)
    }

    /// `pid`, its parent and so on upwards.
    ///
    /// Walks `/proc/<pid>/stat`'s parent field upward. Bounded so a malformed or
    /// cyclic chain cannot spin.
    pub(crate) fn process_and_ancestors(pid: u32) -> impl Iterator<Item = u32> {
        std::iter::successors(Some(pid), |&current| {
            if current <= 1 {
                return None;
            }
            // Field 4 of /proc/<pid>/stat is the parent pid. The comm field (2) can
            // contain spaces and parentheses, so parse after the final ')'.
            let stat = std::fs::read_to_string(format!("/proc/{current}/stat")).ok()?;
            let (_, rest) = stat.rsplit_once(')')?;
            rest.split_whitespace().nth(1)?.parse().ok()
        })
        .take(32)
    }

    /// Whether `output` shows game mode, rather than a desktop workspace the user
    /// switched to while the game-mode app keeps running.
    pub fn game_mode_on_screen(&self, output: &Output) -> bool {
        self.game_session_shown(&self.game_mode, output)
            || self
                .game_sessions
                .parked
                .iter()
                .any(|parked| self.game_session_shown(&parked.mode, output))
    }

    /// Points every game session at the output holding its desktop, which a swap, an unplug and
    /// a replug move: drawing, frame pacing and `Games` all go by `GameMode::output`.
    pub fn follow_game_desktops(&mut self) {
        let holder = |realms: &IndexMap<String, Workspaces>, mode: &GameMode| {
            let handle = mode.workspace?;
            realms
                .values()
                .find_map(|realm| realm.output_holding(&handle))
                .cloned()
        };
        let output = holder(&self.realms, &self.game_mode);
        self.game_mode.follow_desktop_to(output.as_ref());
        for parked in &mut self.game_sessions.parked {
            let output = holder(&self.realms, &parked.mode);
            parked.mode.follow_desktop_to(output.as_ref());
        }
    }

    /// Whether `session`'s desktop is the one `output` shows.
    pub fn game_session_shown(&self, session: &GameMode, output: &Output) -> bool {
        session.active
            && session.output.as_ref() == Some(output)
            && self
                .active_space(output)
                .is_some_and(|ws| session.workspace == Some(ws.handle))
    }

    /// Whether Super pressed on `output` goes to the launcher. Its own desktop counts while a
    /// game runs: given to the desktop there, Super opened the desktop launcher over the game.
    pub fn game_mode_has_launcher_key(&self, output: &Output) -> bool {
        let shown = self.active_space(output);
        let launcher_shown = shown.is_some_and(|ws| {
            ws.get_fullscreen_surfaces()
                .any(|f| crate::dbus::game_mode::is_session_launcher_window(self, &f.surface))
        });
        let sessions = std::iter::once(&self.game_mode)
            .chain(self.game_sessions.parked.iter().map(|parked| &parked.mode));
        launcher_key_is_game_modes(output, shown.map(|ws| ws.handle), sessions, launcher_shown)
    }

    /// The game session `output` shows, else the live one: what drawing `output` follows.
    pub fn game_mode_for(&self, output: &Output) -> &GameMode {
        self.parked_game_session_on(output)
            .map_or(&self.game_mode, |idx| &self.game_sessions.parked[idx].mode)
    }

    /// The tunables of the game session `output` shows, else the live one's.
    pub fn game_tunables_for(&self, output: &Output) -> game_sessions::GameTunables {
        self.parked_game_session_on(output).map_or_else(
            || self.game_tunables(),
            |idx| self.game_sessions.parked[idx].tunables,
        )
    }

    fn parked_game_session_on(&self, output: &Output) -> Option<usize> {
        if self.game_session_shown(&self.game_mode, output) {
            return None;
        }
        self.game_sessions
            .parked
            .iter()
            .position(|parked| self.game_session_shown(&parked.mode, output))
    }

    pub fn game_tunables(&self) -> game_sessions::GameTunables {
        game_sessions::GameTunables {
            tearing: self.tearing_allowed,
            fps_limit: self.game_mode_fps_limit,
            vrr: self.game_mode_vrr,
            scaling: self.game_mode_scaling,
            sharpness: self.game_mode_sharpness,
            filter: self.game_mode_filter,
        }
    }

    fn set_game_tunables(&mut self, tunables: game_sessions::GameTunables) {
        self.tearing_allowed = tunables.tearing;
        self.game_mode_fps_limit = tunables.fps_limit;
        self.game_mode_vrr = tunables.vrr;
        self.game_mode_scaling = tunables.scaling;
        self.game_mode_sharpness = tunables.sharpness;
        self.game_mode_filter = tunables.filter;
    }

    /// Make parked session `idx` the live one, parking the live one in its place.
    pub fn swap_game_session(&mut self, idx: usize) {
        let tunables = self.game_tunables();
        let parked = &mut self.game_sessions.parked[idx];
        std::mem::swap(&mut self.game_mode, &mut parked.mode);
        let incoming = std::mem::replace(&mut parked.tunables, tunables);
        self.set_game_tunables(incoming);
    }

    /// Park the live session and start a new one for `workspace` on `output`, tuned as
    /// the live one was.
    pub fn start_game_session(&mut self, workspace: Option<String>, output: Option<String>) {
        let tunables = self.game_tunables();
        let mode = std::mem::take(&mut self.game_mode);
        // The base-layer order is the X11 root's, the same for every session.
        self.game_mode.baselayer_appids = mode.baselayer_appids.clone();
        self.game_sessions
            .parked
            .push(game_sessions::ParkedSession { mode, tunables });
        self.game_mode.session_id = self.game_sessions.next_id();
        self.game_mode.controller_workspace = workspace;
        self.game_mode.session_output = output;
    }

    /// Make session `id` the live one; false when there is none.
    pub fn game_session_by_id(&mut self, id: u32) -> bool {
        if self.game_mode.session_id == id {
            return true;
        }
        match (self.game_sessions.parked.iter()).position(|parked| parked.mode.session_id == id) {
            Some(idx) => {
                self.swap_game_session(idx);
                true
            }
            None => false,
        }
    }

    /// Make the session a request from `workspace` acts on the live one.
    pub fn route_game_session(
        &mut self,
        workspace: Option<String>,
        focused: &Output,
        starts_game: bool,
        shows: Option<u32>,
    ) -> bool {
        let focused = focused.name();
        let route = {
            let parked: Vec<_> = (self.game_sessions.parked.iter())
                .map(|parked| game_sessions::SessionView::of(&parked.mode))
                .collect();
            game_sessions::route(
                game_sessions::SessionView::of(&self.game_mode),
                &parked,
                workspace.as_deref(),
                &focused,
                starts_game,
                shows,
            )
        };
        match route {
            game_sessions::Route::Live => {
                // An unused session changes hands.
                if workspace.is_some() && self.game_mode.controller_workspace != workspace {
                    self.game_mode.controller_workspace = workspace;
                    self.game_mode.controller_pid = None;
                    self.game_mode.session_output = None;
                }
            }
            game_sessions::Route::Parked(idx) => self.swap_game_session(idx),
            game_sessions::Route::New => {
                self.start_game_session(workspace, Some(focused));
                return true;
            }
        }
        // An idle session reused for a game starts it where the person is working now.
        if let Some(output) = game_sessions::start_output(
            starts_game,
            game_sessions::SessionView::of(&self.game_mode).in_use,
            &focused,
        ) {
            self.game_mode.session_output = Some(output);
        }
        true
    }

    /// The desktop the launcher's `window` belongs on while a game has the
    /// screen: the one it is on, or an empty one, beside the game's. On the
    /// game's desktop game mode hides it, leaving no desktop to switch back to.
    pub fn launcher_desktop_beside_game(
        &self,
        window: &CosmicSurface,
        output: &Output,
    ) -> Option<WorkspaceHandle> {
        let gm = &self.game_mode;
        if !gm.active
            || gm.app_id == Some(crate::dbus::game_mode::LAUNCHER_APP_ID)
            || gm.output.as_ref() != Some(output)
            || !crate::dbus::game_mode::is_launcher_window(window)
        {
            return None;
        }
        let game = gm.workspace?;
        let mut desktops = self
            .realm_for_handle(&game)?
            .set_for(output)?
            .workspaces
            .iter()
            .filter(|ws| ws.handle != game);
        let holds = |ws: &&Workspace| {
            ws.mapped().any(|m| m.windows().any(|(w, _)| &w == window))
                || ws.get_fullscreen_surfaces().any(|f| &f.surface == window)
        };
        desktops
            .clone()
            .find(holds)
            .or_else(|| desktops.find(|ws| ws.is_empty()))
            .map(|ws| ws.handle)
    }

    /// Whether `window` is an app the user opened, rather than a window of the game, of the
    /// launcher, or of anything game mode's controller started.
    pub fn opened_over_game_mode(&self, window: &CosmicSurface) -> bool {
        let gm = &self.game_mode;
        gm.active
            && window.alive()
            && !window.is_useless()
            && !window.is_overlay()
            && crate::dbus::game_mode::app_id_of(window) == 0
            && !crate::dbus::game_mode::is_session_quick_access(self, window)
            && !self.game_mode_claims(window)
            && gm
                .game_surface
                .as_ref()
                .zip(gm.app_id)
                .is_none_or(|(base, app_id)| {
                    base != window && !crate::dbus::game_mode::is_game_child(base, app_id, window)
                })
    }

    /// Whether game mode draws `surface` over the launcher: with no game in front, an app the
    /// user opens shows as it would over any fullscreen app.
    pub fn shows_over_launcher(&self, surface: &CosmicSurface) -> bool {
        self.game_mode.app_id == Some(crate::dbus::game_mode::LAUNCHER_APP_ID)
            && self.opened_over_game_mode(surface)
    }

    /// What `window` belongs with, and the desktop that holds it.
    fn parent_of(&self, window: &CosmicSurface) -> Parent {
        let holds = |is_it: &dyn Fn(&CosmicSurface) -> bool| {
            self.workspaces()
                .spaces()
                .find(|ws| {
                    ws.mapped().any(|m| m.windows().any(|(w, _)| is_it(&w)))
                        || ws.get_fullscreen_surfaces().any(|f| is_it(&f.surface))
                })
                .map_or(Parent::Elsewhere, |ws| Parent::On(ws.handle))
        };
        if let Some(parent) = window.0.toplevel().and_then(|toplevel| toplevel.parent()) {
            return holds(&|w| *w == parent);
        }
        if let Some(parent) = window.transient_for() {
            return holds(&|w| w.x11_key() == Some(parent));
        }
        if crate::wayland::handlers::surface_embed::get_embed_render_info(window).is_some() {
            return Parent::Elsewhere;
        }
        Parent::None
    }

    /// Where a window goes instead of the game's desktop, where game mode draws only the game:
    /// an app's window to an empty desktop, reused or made, and switched to; a dialog to its parent.
    fn desktop_instead_of_game(
        &mut self,
        window: &CosmicSurface,
        output: &Output,
        target: Option<WorkspaceHandle>,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let game = self.game_mode.workspace?;
        let game_output = self.game_mode.output.clone()?;
        let lands = target.or_else(|| self.active_space(output).map(|ws| ws.handle))?;
        if lands != game || !self.game_mode_shows_game() {
            return None;
        }
        match over_game(
            self.opened_over_game_mode(window),
            self.parent_of(window),
            game,
        ) {
            OverGame::Stays => return None,
            OverGame::WithParent(desktop) => {
                tracing::debug!(target: crate::logger::GAMING_TARGET, app = %window.app_id(), "a window over the game joins its parent's desktop");
                return Some(desktop);
            }
            OverGame::Beside => {}
        }
        let desktops = self
            .workspaces()
            .sets
            .get(&game_output)?
            .workspaces
            .iter()
            .map(|ws| (ws.handle, ws.is_empty()))
            .collect::<Vec<_>>();
        let reused = empty_desktop_beside(&desktops, &game);
        let desktop = match reused {
            Some(desktop) => desktop,
            None => self.add_desktop(&game_output, state)?,
        };
        let idx = self.workspaces().idx_for_handle(&game_output, &desktop)?;
        self.activate(&game_output, idx, WorkspaceDelta::new_shortcut(), state)
            .ok()?;
        tracing::debug!(
            target: crate::logger::GAMING_TARGET,
            app = %window.app_id(),
            desktop = idx + 1,
            of = self.workspaces().sets.get(&game_output).map_or(0, |set| set.workspaces.len()),
            reused = reused.is_some(),
            "an app opened over the game goes to a desktop beside it"
        );
        Some(desktop)
    }

    /// Where an app's window goes instead of another app's fullscreen desktop, such as Play's:
    /// that desktop's home, switched to, so the fullscreen app keeps its desktop to itself.
    fn desktop_instead_of_fullscreen(
        &mut self,
        window: &CosmicSurface,
        output: &Output,
        target: Option<WorkspaceHandle>,
        state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let lands = target.or_else(|| self.active_space(output).map(|ws| ws.handle))?;
        // A game's desktop is `desktop_instead_of_game`'s.
        if self.game_mode_shows_game() && self.game_mode.workspace == Some(lands) {
            return None;
        }
        let owner = self
            .workspaces()
            .fullscreen_desktops
            .iter()
            .find(|f| f.desktop == lands)?;
        let app_id = window.app_id();
        let same_app = !app_id.is_empty() && owner.window.app_id() == app_id;
        let app = window.alive()
            && !window.is_useless()
            && !window.is_overlay()
            && crate::dbus::game_mode::app_id_of(window) == 0
            && !crate::dbus::game_mode::is_session_quick_access(self, window)
            && !self.game_mode_claims(window);
        let home = off_fullscreen_desktop(app, self.parent_of(window), same_app, owner.home)?;
        let home_output = self.workspaces().space_for_handle(&home)?.output.clone();
        let idx = self.workspaces().idx_for_handle(&home_output, &home)?;
        self.activate(&home_output, idx, WorkspaceDelta::new_shortcut(), state)
            .ok()?;
        tracing::debug!(app = %app_id, desktop = idx + 1, "an app opened over a fullscreen desktop goes to its home");
        Some(home)
    }

    /// Keeps the session's quick access `window` at the right edge of `output`, the game's,
    /// its whole height and without a header: when it maps, and again after the output's
    /// mode or scale changes or a layout pass clamps it to the desktop's zone.
    pub fn fit_quick_access(&mut self, window: &CosmicSurface, output: &Output) {
        let size = crate::dbus::game_mode::quick_access_size(window.geometry().size.w, output);
        for workspace in self.workspaces_mut().spaces_mut() {
            let Some(mapped) = workspace
                .floating_layer
                .mapped()
                .find(|m| m.windows().any(|(w, _)| &w == window))
                .cloned()
            else {
                continue;
            };
            let Some(geometry) = workspace.floating_layer.element_geometry(&mapped) else {
                return;
            };
            let position = crate::dbus::game_mode::quick_access_position(size.w, output);
            if geometry.size == size.as_local() && geometry.loc == position && !mapped.has_ssd() {
                return;
            }
            window.force_client_side_decorations();
            workspace
                .floating_layer
                .map_internal(mapped, Some(position), Some(size), None);
            return;
        }
    }

    /// Only the gaming controller can release its current fullscreen surface.
    pub fn game_mode_controls<S>(&self, surface: &S) -> bool
    where
        CosmicSurface: PartialEq<S>,
    {
        self.game_mode.active
            && self
                .game_mode
                .game_surface
                .as_ref()
                .is_some_and(|controlled| controlled == surface)
    }

    /// `surface`'s process if it is registered, else the nearest registered one above it.
    fn game_process_of(
        &self,
        surface: &CosmicSurface,
    ) -> Option<&std::sync::Arc<crate::dbus::game_mode::RegisteredGameProcess>> {
        crate::dbus::game_mode::nearest_registered(&self.game_processes, surface.pid()?)
    }

    /// The registered process `surface` belongs to. What it was tagged with goes first: a game
    /// can lose its parent, and with it the way up to that process.
    pub fn registered_game_pid(&self, surface: &CosmicSurface) -> Option<u32> {
        crate::dbus::game_mode::registered_game_pid(surface)
            .or_else(|| Some(self.game_process_of(surface)?.pid))
    }

    pub fn tag_game_surface(&mut self, surface: &CosmicSurface) {
        if let Some(process) = self.game_process_of(surface).cloned() {
            process.tag(surface);
            // Asked about as a game also while game mode is on another one.
            let workspace = (process.workspace.clone()).or_else(|| self.client_workspace(surface));
            let app_id = crate::dbus::game_mode::app_id_of(surface);
            (self.close_asks).add_game(surface.clone(), workspace, app_id);
        }
    }

    pub fn refresh_game_processes(&mut self) {
        self.game_processes.retain(|process| process.alive());
        if self.game_processes.is_empty() {
            return;
        }
        let windows: Vec<_> = (self.realms.values())
            .flat_map(close_asks::windows_in)
            .collect();
        for (window, _) in &windows {
            self.tag_game_surface(window);
        }
    }

    /// A filtered texture represents every surface that contributed to it.
    pub fn game_render_states(&self, states: &RenderElementStates) -> RenderElementStates {
        let mut expanded = states.clone();
        for workspace in self.workspaces().spaces() {
            for fullscreen in workspace.get_fullscreen_surfaces() {
                if fullscreen.uses_shader() {
                    fullscreen.extend_render_states(&mut expanded);
                }
            }
        }
        expanded
    }

    /// Update placement before a newly committed game buffer can be presented.
    pub fn refresh_game_scaling(&mut self) {
        // A scaled window game mode no longer controls, such as a game handed back from a
        // stream output, is placed for its output and buffer as they are now.
        for workspaces in self.realms.values_mut() {
            for ws in workspaces.spaces_mut() {
                ws.rescale_fullscreen();
            }
        }
        let Some(game) = self
            .game_mode
            .game_surface
            .clone()
            .filter(|_| self.game_mode.active)
        else {
            return;
        };
        let scale = crate::dbus::game_mode::scales_to_output(&game);
        let (_, _, mode) = self.game_mode_scaling;
        let sharpness = self.game_mode_sharpness;
        let filter = self.game_mode_filter;
        for ws in self.workspaces_mut().spaces_mut() {
            ws.set_fullscreen_scale_to(&game, scale, mode, filter, sharpness);
        }
    }

    /// Puts each helper window of a fixed-size game that game mode scales where X11 can
    /// give it the pointer without covering the game (see `GroupTransform::helper_spot`);
    /// game mode still draws it where the game asked. One that no longer follows a scaled
    /// game goes back where it asked. Returns the windows it moved.
    pub fn place_game_helpers(&mut self) -> Vec<X11Surface> {
        let mut moves = Vec::new();
        let mut placed = Vec::new();
        let base = self
            .game_mode
            .game_surface
            .clone()
            .filter(|base| self.game_mode.active && base.fixed_size().is_some())
            .zip(self.game_mode.app_id);
        let space = base.and_then(|(base, app_id)| {
            let ws = self
                .workspaces()
                .spaces()
                .find(|ws| ws.get_fullscreen_surfaces().any(|f| f.surface == base))?;
            Some((ws, ws.game_group(&base)?, base, app_id))
        });
        if let Some((ws, group, base, app_id)) = space {
            let helpers = ws
                .mapped()
                .map(|mapped| mapped.active_window())
                .filter(|surface| {
                    crate::dbus::game_mode::is_game_child(&base, app_id, surface)
                        && ws.is_floating(surface)
                })
                .filter_map(|surface| surface.x11_surface().cloned())
                .filter(|x11| !x11.is_override_redirect())
                .collect::<Vec<_>>();
            let mut rects = helpers
                .iter()
                .map(|x11| x11.last_configure().as_global().to_f64())
                .collect::<Vec<_>>();
            let area = ws.output().geometry();
            for (i, x11) in helpers.into_iter().enumerate() {
                let current = x11.last_configure().as_global();
                let helper = Helper::of(&x11).unwrap_or(Helper::at(current.loc));
                let spot = if helper.insists() {
                    helper.asked
                } else {
                    let drawn = group.one_to_one(helper.asked, current).drawn;
                    let others = rects
                        .iter()
                        .enumerate()
                        .filter(|(j, _)| *j != i)
                        .map(|(_, rect)| *rect)
                        .collect::<Vec<_>>();
                    group.helper_spot(
                        area,
                        drawn,
                        current.size,
                        helper.asked,
                        current.loc,
                        &others,
                    )
                };
                rects[i] = Rectangle::new(spot, current.size).to_f64();
                Helper::set(&x11, Some(helper));
                if spot != current.loc {
                    tracing::debug!(target: crate::logger::GAMING_TARGET, ?current, ?spot, asked = ?helper.asked, insists = helper.insists(), "game helper placed in X11");
                    moves.push((x11.clone(), spot));
                }
                placed.push(x11);
            }
        }
        for x11 in std::mem::take(&mut self.game_mode.helpers) {
            if placed.contains(&x11) {
                continue;
            }
            if let Some(helper) = Helper::of(&x11).filter(|_| x11.alive()) {
                moves.push((x11.clone(), helper.asked));
            }
            Helper::set(&x11, None);
        }
        self.game_mode.helpers = placed;

        let mut moved = Vec::new();
        for (x11, to) in moves {
            let delta = to - x11.last_configure().loc.as_global();
            let Some(mapped) = self.element_for_surface(&x11).cloned() else {
                continue;
            };
            let Some(ws) = self.space_for_mut(&mapped) else {
                continue;
            };
            let Some(geometry) = ws
                .element_geometry(&mapped)
                .filter(|_| delta != Point::default())
            else {
                continue;
            };
            let loc = geometry.loc + delta.as_logical().as_local();
            mapped.set_geometry(Rectangle::new(loc, geometry.size).to_global(ws.output()));
            ws.floating_layer
                .space
                .map_element(mapped, loc.as_logical(), false);
            moved.push(x11);
        }
        moved
    }

    /// A helper window of a scaled game asking to move or resize: game mode draws it where it
    /// asks and X11 keeps it beside the game. Whether `window` was one.
    pub fn game_helper_configure(
        &mut self,
        window: &X11Surface,
        x: Option<i32>,
        y: Option<i32>,
        w: Option<u32>,
        h: Option<u32>,
    ) -> bool {
        let Some(helper) = Helper::of(window) else {
            return false;
        };
        let current = window.last_configure().as_global();
        let requested = Point::from((x.unwrap_or(current.loc.x), y.unwrap_or(current.loc.y)));
        Helper::set(window, Some(helper.request(current, requested)));
        let size = Size::from((
            w.map_or(current.size.w, |w| w as i32),
            h.map_or(current.size.h, |h| h as i32),
        ));
        if size != current.size
            && let Some(mapped) = self.element_for_surface(window).cloned()
            && let Some(ws) = self.space_for(&mapped)
            && let Some(geometry) = ws.element_geometry(&mapped)
        {
            let grow = (size.w - current.size.w, size.h - current.size.h);
            let geometry = Rectangle::new(
                geometry.loc,
                (geometry.size.w + grow.0, geometry.size.h + grow.1).into(),
            );
            mapped.set_geometry(geometry.to_global(ws.output()));
        }
        if !self.place_game_helpers().contains(window) && size == current.size {
            // Nothing moved: X11 still needs an answer.
            let _ = window.configure(None);
        }
        true
    }

    /// Whether a window that is being mapped belongs to game mode, and should
    /// therefore be placed on the output game mode owns rather than wherever the
    /// cursor happens to be.
    ///
    /// Checked at MAP time, so it cannot rely on `STEAM_GAME` — the session manager
    /// tags a window only after it appears. Instead a window qualifies when it is
    /// already tagged for the active app, or when its process descends from the
    /// game (its own dialogs) or from the client driving game mode (the game that
    /// client just launched).
    pub fn game_mode_claims(&self, surface: &CosmicSurface) -> bool {
        if !self.game_mode.active || !self.in_game_mode_workspace(surface) {
            return false;
        }
        if [self.game_mode.app_id, self.game_mode.pending_app_id]
            .into_iter()
            .flatten()
            .any(|app_id| app_id != 0 && crate::dbus::game_mode::app_id_of(surface) == app_id)
        {
            return true;
        }
        if off_game::was_asked_for(surface) {
            return false;
        }
        let Some(pid) = surface.pid() else {
            return false;
        };
        let base_pid = self.game_mode.game_surface.as_ref().and_then(|s| s.pid());
        [base_pid, self.game_mode.controller_pid]
            .into_iter()
            .flatten()
            .any(|ancestor| Self::process_descends_from(pid, ancestor))
    }

    /// Whether `surface` comes from the workspace game mode's controller runs in.
    pub fn in_game_mode_workspace(&self, surface: &CosmicSurface) -> bool {
        let others = (self.game_sessions.parked.iter())
            .filter(|parked| game_sessions::SessionView::of(&parked.mode).in_use)
            .map(|parked| parked.mode.controller_workspace.as_deref());
        game_sessions::belongs_to_session(
            self.client_workspace(surface).as_deref(),
            self.game_mode.controller_workspace.as_deref(),
            others,
        )
    }

    /// Whether `surface` is the game window of a session other than the live one.
    pub fn another_sessions_game(&self, surface: &CosmicSurface) -> bool {
        (self.game_sessions.parked.iter())
            .any(|parked| parked.mode.active && parked.mode.game_surface.as_ref() == Some(surface))
    }

    /// Whether strict game-mode control would refuse to RENDER `surface`: game
    /// mode is active and the surface shares the controlled surface's workspace
    /// without being the controlled surface itself.
    ///
    /// Such a window draws nothing, so it must not be granted focus either — the
    /// render path and the input path have to agree, otherwise the compositor
    /// hands the keyboard to a window the user cannot see.
    pub fn game_mode_hides(&self, surface: &CosmicSurface) -> bool {
        if !self.game_mode.active {
            return false;
        }
        let Some(controlled) = self.game_mode.game_surface.as_ref() else {
            return false;
        };
        if controlled == surface {
            return false;
        }
        // A window belonging WITH the game (its dialog, EULA or in-prefix login
        // window) IS rendered above it, so it must stay focusable. Evaluated
        // against the base rather than reading `GameMode::children`, which the
        // ~150ms refresh tick has not rebuilt yet for a window that just mapped.
        if self.game_mode.app_id.is_some_and(|app_id| {
            crate::dbus::game_mode::is_game_child(controlled, app_id, surface)
        }) || self.shows_over_launcher(surface)
        {
            return false;
        }
        // Only the controlled surface's own workspace is under strict control;
        // other workspaces (even on the game's output) are a normal desktop.
        self.workspaces().spaces().any(|ws| {
            self.game_mode.workspace == Some(ws.handle)
                && (ws.get_fullscreen_surfaces().any(|f| &f.surface == surface)
                    || ws.mapped().any(|m| &m.active_window() == surface))
        })
    }

    pub fn active_space(&self, output: &Output) -> Option<&Workspace> {
        self.workspaces().active(output).map(|(_, active)| active)
    }

    pub fn active_space_mut(&mut self, output: &Output) -> Option<&mut Workspace> {
        self.workspaces_mut().active_mut(output)
    }

    /// get the parent output of the window which has keyboard focus (for a given seat)
    pub fn get_output_for_focus(&self, seat: &Seat<State>) -> Option<Output> {
        let mut focus_target = seat.get_keyboard().unwrap().current_focus()?;

        if let KeyboardFocusTarget::Popup(popup) = &focus_target {
            let new_target = match popup {
                PopupKind::Xdg(popup) => {
                    if let Some(parent) = popup.get_parent_surface() {
                        self.element_for_surface(&parent).cloned()
                    } else {
                        None
                    }
                }
                PopupKind::InputMethod(popup) => {
                    if let Some(parent) = popup.get_parent() {
                        self.element_for_surface(&parent.surface).cloned()
                    } else {
                        None
                    }
                }
            }?;

            focus_target = KeyboardFocusTarget::Element(new_target);
        }

        match focus_target {
            KeyboardFocusTarget::Element(elem) => {
                if seat
                    .user_data()
                    .get::<SeatMoveGrabState>()
                    .is_some_and(|state| {
                        state
                            .lock()
                            .unwrap()
                            .as_ref()
                            .is_some_and(|state| state.element() == elem)
                    })
                {
                    return Some(seat.active_output());
                }

                self.outputs()
                    .find(|output| {
                        let is_sticky = self
                            .workspaces()
                            .sets
                            .get(*output)
                            .unwrap()
                            .sticky_layer
                            .mapped()
                            .any(|m| m == &elem);

                        let workspace = self.active_space(output).unwrap();
                        let is_mapped = workspace.mapped().any(|m| m == &elem);

                        is_sticky || is_mapped
                    })
                    .cloned()
            }
            KeyboardFocusTarget::Fullscreen(elem) => self
                .outputs()
                .find(|output| {
                    let workspace = self.active_space(output).unwrap();
                    workspace
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface == elem)
                })
                .cloned(),
            KeyboardFocusTarget::Group(WindowGroup { node, .. }) => self
                .outputs()
                .find(|output| {
                    self.workspaces()
                        .active(output)
                        .unwrap()
                        .1
                        .tiling_layer
                        .has_node(&node)
                })
                .cloned(),
            KeyboardFocusTarget::LayerSurface(layer) => self
                .outputs()
                .find(|output| layer_map_for_output(output).layers().any(|l| l == &layer))
                .cloned(),
            KeyboardFocusTarget::LockSurface(surface) => self
                .session_lock
                .as_ref()?
                .surfaces
                .iter()
                .find_map(|(output, s)| (s == &surface).then_some(output))
                .cloned(),
            KeyboardFocusTarget::Popup(_) => unreachable!(),
        }
    }

    /// Coerce a keyboard focus target into a CosmicMapped element. This is useful when performing window specific
    /// actions, such as closing a window
    pub fn focused_element(&self, focus_target: &KeyboardFocusTarget) -> Option<CosmicMapped> {
        match focus_target {
            KeyboardFocusTarget::Element(window) => Some(window).cloned(),
            KeyboardFocusTarget::Popup(PopupKind::Xdg(popup)) => {
                if let Some(parent) = popup.get_parent_surface() {
                    self.element_for_surface(&parent).cloned()
                } else {
                    None
                }
            }
            KeyboardFocusTarget::Popup(PopupKind::InputMethod(popup)) => {
                if let Some(parent) = popup.get_parent() {
                    self.element_for_surface(&parent.surface).cloned()
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// What Close acts on with this keyboard focus: for an embedded window its parent.
    pub fn close_target(&self, focus_target: &KeyboardFocusTarget) -> Option<CloseTarget> {
        use crate::wayland::handlers::surface_embed::get_parent_surface_id;
        let parent_of = |surface: &CosmicSurface| {
            let parent = get_parent_surface_id(surface)?;
            self.element_for_surface_id(&parent).cloned()
        };
        match focus_target {
            //TODO: decide if we want close actions to apply to groups
            KeyboardFocusTarget::Group(_group) => None,
            KeyboardFocusTarget::Fullscreen(surface) => Some(
                parent_of(surface).map_or_else(|| surface.clone().into(), CloseTarget::Element),
            ),
            x => {
                let mapped = self.focused_element(x)?;
                let parent = mapped
                    .windows()
                    .find_map(|(surface, _)| parent_of(&surface));
                Some(CloseTarget::Element(parent.unwrap_or(mapped)))
            }
        }
    }

    pub fn refresh_active_space(&mut self, output: &Output) {
        if let Some(w) = self.workspaces_mut().active_mut(output) {
            w.refresh()
        }
    }

    /// Find a layer surface by its wl_surface
    /// Find a layer surface by its wl_surface
    pub fn find_layer_surface_by_wl_surface(&self, surface: &WlSurface) -> Option<LayerSurface> {
        for output in self.outputs() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if layer.wl_surface() == surface {
                    return Some(layer.clone());
                }
            }
        }
        None
    }

    /// The stream output `window`'s process was placed on, while that output exists.
    pub fn stream_output_for(&self, window: &CosmicSurface) -> Option<Output> {
        if self.stream_places.is_empty() {
            return None;
        }
        let (_, name) = self.stream_places.for_pid(window.pid()?)?;
        self.outputs().find(|output| output.name() == name).cloned()
    }

    /// Whether `surface` is a placed game's window on its stream output. Its own requests
    /// never take it off there: to leave fullscreen or minimize would hide it from the
    /// remote player.
    pub fn on_its_stream<S>(&self, surface: &S) -> bool
    where
        CosmicSurface: PartialEq<S>,
    {
        if self.stream_places.is_empty() {
            return false;
        }
        self.realms
            .values()
            .flat_map(|realm| realm.spaces())
            .any(|space| {
                let fullscreen = space.get_fullscreen_surfaces().map(|f| f.surface.clone());
                let mapped = space
                    .mapped()
                    .flat_map(|m| m.windows().map(|(w, _)| w).collect::<Vec<_>>());
                fullscreen
                    .chain(mapped)
                    .find(|window| window == surface)
                    .and_then(|window| self.stream_output_for(&window))
                    .is_some_and(|stream| stream == space.output)
            })
    }

    /// Whether `stream` shows a window of `unit`, which was placed on it, that has drawn.
    pub fn unit_shows_on(&self, unit: &str, stream: &Output) -> bool {
        use smithay::backend::renderer::utils;

        let Some(space) = self.active_space(stream) else {
            return false;
        };
        let fullscreen = space.get_fullscreen_surfaces().map(|f| f.surface.clone());
        let mapped = space
            .mapped()
            .flat_map(|m| m.windows().map(|(w, _)| w).collect::<Vec<_>>());
        let overrides = (self.stream_overrides.iter())
            .filter(|(_, at)| at == stream)
            .map(|(or, _)| CosmicSurface::from(or.clone()));
        fullscreen.chain(mapped).chain(overrides).any(|window| {
            let drawn = window.wl_surface().is_some_and(|surface| {
                utils::with_renderer_surface_state(&surface, |state| state.buffer().is_some())
                    .unwrap_or(false)
            });
            drawn
                && window
                    .pid()
                    .and_then(|pid| self.stream_places.for_pid(pid))
                    .is_some_and(|(placed, output)| placed == unit && output == stream.name())
        })
    }

    /// Whether leaving fullscreen with restore `state` lands on `stream`.
    fn restores_on(&self, state: Option<&FullscreenRestoreState>, stream: &Output) -> bool {
        let output_of = |handle: &WorkspaceHandle| {
            self.workspaces()
                .space_for_handle(handle)
                .map(|ws| ws.output.clone())
        };
        let output = match state {
            None => return true,
            Some(
                FullscreenRestoreState::Floating { workspace, .. }
                | FullscreenRestoreState::Tiling { workspace, .. },
            ) => output_of(workspace),
            Some(FullscreenRestoreState::Stack { state }) => self
                .mapped()
                .find(|m| **m == state.stack)
                .and_then(|m| self.space_for(m))
                .map(|ws| ws.output.clone()),
            Some(FullscreenRestoreState::Sticky { output, .. }) => output.upgrade(),
        };
        output.as_ref() == Some(stream)
    }

    /// Placing `unit` on `stream` again moves its open windows there, fullscreen, and its
    /// game-mode session with them; later windows open there by themselves.
    pub fn move_unit_to_stream(
        &mut self,
        unit: &str,
        stream: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) {
        let in_unit = |window: &CosmicSurface| {
            window
                .pid()
                .and_then(|pid| self.stream_places.for_pid(pid))
                .is_some_and(|(u, _)| u == unit)
        };
        let mut found = Vec::new();
        let mut realm_of_first = None;
        for realm in self.realms.values() {
            for space in realm.spaces() {
                let fullscreen = space.get_fullscreen_surfaces().map(|f| (&f.surface, true));
                let mapped = space
                    .mapped()
                    .flat_map(|m| m.windows())
                    .map(|(w, _)| w)
                    .collect::<Vec<_>>();
                let on_desktop = mapped.iter().map(|w| (w, false));
                for (window, is_fullscreen) in fullscreen.chain(on_desktop) {
                    if !in_unit(window) {
                        continue;
                    }
                    realm_of_first.get_or_insert_with(|| self.client_workspace(window));
                    found.push(crate::stream_place::Found {
                        window: (window.clone(), space.handle),
                        output: space.output.name(),
                        fullscreen: is_fullscreen,
                        dialog: window.has_parent() || layout::is_dialog(window),
                    });
                }
            }
        }
        for (or, at) in &mut self.stream_overrides {
            if in_unit(&CosmicSurface::from(or.clone())) {
                *at = stream.clone();
            }
        }
        let steps = crate::stream_place::relocations(found, &stream.name());
        let Some(tag) = realm_of_first else {
            return;
        };
        if steps.is_empty() {
            return;
        }
        let realm = crate::workspace_tag::realm_for(tag.as_deref(), &self.active_realm);
        self.bind_stream_realm(stream, &realm, workspace_state);
        let Some(to) = self
            .workspaces()
            .spaces_for_output(stream)
            .find(|ws| ws.is_empty())
            .or_else(|| self.workspaces().spaces_for_output(stream).last())
            .map(|ws| ws.handle)
        else {
            return;
        };
        let mut moved = Vec::new();
        for ((window, from), step) in steps {
            // The screen it leaves shows the desktop game mode came from, as when the game is
            // moved by hand; the stream output goes back to what it showed.
            let leaving = (self.game_mode.active
                && self.game_mode.game_surface.as_ref() == Some(&window))
            .then(|| {
                (
                    self.space_for_handle_any_realm(&from)
                        .map(|ws| ws.output.clone()),
                    self.active_space(stream).map(|ws| ws.handle),
                    self.game_mode.home_workspace.filter(|home| *home != from),
                )
            });
            match step {
                crate::stream_place::Step::Move => {
                    let _ = self.move_window(
                        None,
                        &window,
                        &from,
                        &to,
                        false,
                        None,
                        workspace_state,
                        evlh,
                    );
                }
                crate::stream_place::Step::Fullscreen => {
                    let _ = self.fullscreen_request_on(&window, stream.clone(), evlh, Some(to));
                }
            }
            if let Some((Some(from_output), shown, left_home)) = leaving
                && from_output != *stream
            {
                self.game_mode.home_workspace = shown;
                if let Some(idx) =
                    left_home.and_then(|home| self.workspaces().idx_for_handle(&from_output, &home))
                {
                    let _ = self.activate(
                        &from_output,
                        idx,
                        WorkspaceDelta::new_shortcut(),
                        workspace_state,
                    );
                }
            }
            moved.push(window);
        }
        if let Some(idx) = self.workspaces().idx_for_handle(stream, &to) {
            let _ = self.activate(stream, idx, WorkspaceDelta::new_shortcut(), workspace_state);
        }
        if self.game_mode.active
            && self
                .game_mode
                .game_surface
                .as_ref()
                .is_some_and(|game| moved.contains(game))
        {
            self.game_mode.follow_to(to, stream);
            self.refresh_game_scaling();
        }
        self.refresh_auto_hide();
    }

    /// A placed game's own windows open fullscreen on its stream output, so their first
    /// configure already has its size; its dialogs open there over them.
    pub fn place_pending_on_stream(&mut self, surface: &CosmicSurface) {
        let Some(pending) = self.pending_windows.iter().find(|p| &p.surface == surface) else {
            return;
        };
        if pending.surface.has_parent() || layout::is_dialog(&pending.surface) {
            return;
        }
        let Some(stream) = self.stream_output_for(surface) else {
            return;
        };
        if let Some(pending) = self
            .pending_windows
            .iter_mut()
            .find(|p| &p.surface == surface)
        {
            pending.fullscreen = Some(stream);
        }
    }

    /// Where override-redirect window `or` at `rect` is drawn and takes input: a placed
    /// game's goes onto its stream output.
    pub fn override_redirect_rect(
        &self,
        or: &X11Surface,
        rect: Rectangle<i32, Global>,
    ) -> Rectangle<i32, Global> {
        let Some((_, stream)) = self.stream_overrides.iter().find(|(s, _)| s == or) else {
            return rect;
        };
        let centre = rect.loc + rect.size.downscale(2).to_point();
        let screen = (self.outputs())
            .filter(|output| *output != stream)
            .map(Output::geometry)
            .find(|geometry| geometry.contains(centre))
            .map(|geometry| geometry.as_logical());
        crate::stream_place::onto_stream(rect.as_logical(), screen, stream.geometry().as_logical())
            .as_global()
    }

    /// Whether override-redirect window `or` is drawn: a placed game's always, on its
    /// stream output, whatever realm the screens show; any other in its realm only.
    pub fn override_redirect_shown(&self, or: &X11Surface) -> bool {
        self.stream_overrides.iter().any(|(s, _)| s == or) || self.x11_in_active_workspace(or)
    }

    pub fn visible_output_for_surface(&self, surface: &WlSurface) -> Option<&Output> {
        if let Some(session_lock) = &self.session_lock {
            return session_lock
                .surfaces
                .iter()
                .find(|(_, v)| v.wl_surface() == surface)
                .map(|(k, _)| k);
        }

        self.outputs()
            // layer map surface?
            .find(|o| {
                let map = layer_map_for_output(o);
                map.layer_for_surface(surface, WindowSurfaceType::ALL)
                    .is_some()
            })
            // pending layer map surface?
            .or_else(|| {
                self.pending_layers.iter().find_map(|pending| {
                    let mut found = false;
                    pending.surface.with_surfaces(|s, _| {
                        if s == surface {
                            found = true;
                        }
                    });
                    found.then_some(&pending.output)
                })
            })
            // override redirect window?
            .or_else(|| {
                self.outputs().find(|o| {
                    self.override_redirect_windows.iter().any(|or| {
                        if or.wl_surface().as_ref() == Some(surface) {
                            self.override_redirect_rect(or, or.geometry().as_global())
                                .intersection(o.geometry())
                                .is_some()
                        } else {
                            false
                        }
                    })
                })
            })
            // picture-in-picture surface?
            .or_else(|| {
                let mut root = surface.clone();
                while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
                    root = parent;
                }
                (self.pip.window(&root))
                    .filter(|window| window.mapped)
                    .map(|window| &window.output)
            })
            // game mode's overlay: on a desktop of its own, drawn over the game
            .or_else(|| {
                self.outputs().find(|o| {
                    let gm = self.game_mode_for(o);
                    gm.overlay_active
                        && gm.output.as_ref() == Some(*o)
                        && gm
                            .overlay_surface
                            .as_ref()
                            .is_some_and(|w| w.has_surface(surface, WindowSurfaceType::ALL))
                })
            })
            // sticky window ?
            .or_else(|| {
                self.outputs().find(|o| {
                    self.workspaces().sets[*o]
                        .sticky_layer
                        .mapped()
                        .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                })
            })
            // normal window?
            .or_else(|| {
                self.outputs().find(|o| {
                    let workspace = self.active_space(o).unwrap();

                    workspace
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface.has_surface(surface, WindowSurfaceType::ALL))
                        || workspace
                            .mapped()
                            .any(|e| e.has_surface(surface, WindowSurfaceType::ALL))
                })
            })
            // cursor and drag surfaces
            .or_else(|| {
                self.outputs().find(|o| {
                    self.seats
                        .iter()
                        .filter(|seat| seat.active_output() == **o)
                        .any(|seat| {
                            let cursor_status = seat.cursor_image_status();
                            if let CursorImageStatus::Surface(s) = cursor_status
                                && s == *surface
                            {
                                return true;
                            }

                            if let Some(move_grab) = seat.user_data().get::<SeatMoveGrabState>()
                                && let Some(grab_state) = move_grab.lock().unwrap().as_ref()
                            {
                                for (window, _) in grab_state.element().windows() {
                                    let mut matches = false;
                                    window.0.with_surfaces(|s, _| {
                                        matches |= s == surface;
                                    });
                                    if matches {
                                        return true;
                                    }
                                }
                            }

                            get_dnd_icon(seat).is_some_and(|icon| icon.surface == *surface)
                        })
                })
            })
    }

    pub fn workspace_for_surface(&self, surface: &WlSurface) -> Option<(WorkspaceHandle, Output)> {
        match self.outputs().find(|o| {
            let map = layer_map_for_output(o);
            map.layer_for_surface(surface, WindowSurfaceType::ALL)
                .is_some()
        }) {
            Some(output) => self
                .workspaces()
                .spaces()
                .find(move |workspace| workspace.output() == output)
                .map(|w| (w.handle, output.clone())),
            None => self
                .workspaces()
                .space_holding(surface)
                .map(|w| (w.handle, w.output().clone())),
        }
    }

    pub fn element_for_surface<S>(&self, surface: &S) -> Option<&CosmicMapped>
    where
        CosmicSurface: PartialEq<S>,
    {
        self.workspaces().sets.values().find_map(|set| {
            set.minimized_windows
                .iter()
                .find(|w| w.windows().any(|s| &s == surface))
                .and_then(|w| w.mapped())
                .or_else(|| {
                    set.sticky_layer
                        .mapped()
                        .find(|w| w.windows().any(|(s, _)| &s == surface))
                })
                .or_else(|| {
                    set.workspaces
                        .iter()
                        .find_map(|w| w.element_for_surface(surface))
                })
        })
    }

    pub fn element_for_x11_window(&self, window: X11Key) -> Option<&CosmicMapped> {
        self.workspaces().sets.values().find_map(|set| {
            set.minimized_windows
                .iter()
                .find(|w| {
                    w.windows()
                        .any(|s| s.x11_surface().is_some_and(|x11| X11Key::of(x11) == window))
                })
                .and_then(|w| w.mapped())
                .or_else(|| {
                    set.sticky_layer.mapped().find(|w| {
                        w.windows().any(|(s, _)| {
                            s.x11_surface().is_some_and(|x11| X11Key::of(x11) == window)
                        })
                    })
                })
                .or_else(|| {
                    set.workspaces.iter().find_map(|w| {
                        w.mapped().find(|m| {
                            m.windows().any(|(s, _)| {
                                s.x11_surface().is_some_and(|x11| X11Key::of(x11) == window)
                            })
                        })
                    })
                })
        })
    }

    /// Find a mapped element by its WlSurface ObjectId string
    /// Used for finding parent windows of embedded surfaces
    pub fn element_for_surface_id(&self, surface_id: &str) -> Option<&CosmicMapped> {
        self.workspaces().sets.values().find_map(|set| {
            set.minimized_windows
                .iter()
                .find(|w| {
                    w.windows().any(|s| {
                        s.wl_surface()
                            .map(|wl| wl.id().to_string() == surface_id)
                            .unwrap_or(false)
                    })
                })
                .and_then(|w| w.mapped())
                .or_else(|| {
                    set.sticky_layer.mapped().find(|w| {
                        w.windows().any(|(s, _)| {
                            s.wl_surface()
                                .map(|wl| wl.id().to_string() == surface_id)
                                .unwrap_or(false)
                        })
                    })
                })
                .or_else(|| {
                    set.workspaces.iter().find_map(|w| {
                        w.floating_layer
                            .mapped()
                            .find(|m| {
                                m.windows().any(|(s, _)| {
                                    s.wl_surface()
                                        .map(|wl| wl.id().to_string() == surface_id)
                                        .unwrap_or(false)
                                })
                            })
                            .or_else(|| {
                                w.tiling_layer.mapped().find_map(|(m, _)| {
                                    m.windows()
                                        .any(|(s, _)| {
                                            s.wl_surface()
                                                .map(|wl| wl.id().to_string() == surface_id)
                                                .unwrap_or(false)
                                        })
                                        .then_some(m)
                                })
                            })
                    })
                })
        })
    }

    /// Find elements by app_id (e.g., for chat windows)
    /// Returns iterator of (mapped element, geometry) pairs
    pub fn elements_by_app_id(
        &self,
        app_id: &str,
    ) -> Vec<(&CosmicMapped, Rectangle<i32, Logical>)> {
        let mut results = Vec::new();

        for set in self.workspaces().sets.values() {
            // Check sticky layer
            for mapped in set.sticky_layer.mapped() {
                if mapped.active_window().app_id() == app_id {
                    results.push((mapped, mapped.geometry()));
                }
            }

            // Check workspaces
            for workspace in &set.workspaces {
                // Floating layer
                for mapped in workspace.floating_layer.mapped() {
                    if mapped.active_window().app_id() == app_id {
                        results.push((mapped, mapped.geometry()));
                    }
                }

                // Tiling layer
                for (mapped, _) in workspace.tiling_layer.mapped() {
                    if mapped.active_window().app_id() == app_id {
                        results.push((mapped, mapped.geometry()));
                    }
                }
            }
        }

        results
    }

    pub fn is_surface_mapped<S>(&self, surface: &S) -> bool
    where
        CosmicSurface: PartialEq<S>,
    {
        self.workspaces().sets.values().any(|set| {
            set.minimized_windows
                .iter()
                .any(|w| w.windows().any(|s| &s == surface))
                || set
                    .sticky_layer
                    .mapped()
                    .any(|m| m.windows().any(|(s, _)| &s == surface))
                || set.workspaces.iter().any(|w| {
                    w.get_fullscreen_surfaces().any(|f| &f.surface == surface)
                        || w.minimized_windows
                            .iter()
                            .any(|m| m.windows().any(|s| &s == surface))
                        || w.floating_layer
                            .mapped()
                            .any(|m| m.windows().any(|(s, _)| &s == surface))
                        || w.tiling_layer
                            .mapped()
                            .any(|(m, _)| m.windows().any(|(s, _)| &s == surface))
                })
        })
    }

    pub fn space_for(&self, mapped: &CosmicMapped) -> Option<&Workspace> {
        self.workspaces().spaces().find(|workspace| {
            workspace.mapped().any(|m| m == mapped)
                || workspace
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped() == Some(mapped))
        })
    }

    /// An activation from a desktop widget that lands just after its window mapped still
    /// grows the window out of the widget.
    pub fn summon_if_just_mapped(&mut self, surface: &WlSurface) {
        let Some(mapped) = self.element_for_surface(surface).cloned() else {
            return;
        };
        if let Some(workspace) = self.space_for_mut(&mapped) {
            workspace.floating_layer.summon_late(&mapped, surface);
            workspace.floating_layer.launch_late(&mapped, surface);
        }
    }

    pub fn space_for_mut(&mut self, mapped: &CosmicMapped) -> Option<&mut Workspace> {
        self.workspaces_mut().spaces_mut().find(|workspace| {
            workspace.mapped().any(|m| m == mapped)
                || workspace
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped() == Some(mapped))
        })
    }

    pub fn outputs(&self) -> impl DoubleEndedIterator<Item = &Output> {
        self.workspaces().sets.keys()
    }

    pub fn next_output(&self, current_output: &Output, direction: Direction) -> Option<&Output> {
        let current_output_geo = current_output.geometry();
        self.outputs()
            .filter(|o| *o != current_output)
            .filter(|o| {
                let geo = o.geometry();
                match direction {
                    Direction::Left | Direction::Right => {
                        geo.loc.y < current_output_geo.loc.y + current_output_geo.size.h
                            && geo.loc.y + geo.size.h > current_output_geo.loc.y
                    }
                    Direction::Up | Direction::Down => {
                        geo.loc.x < current_output_geo.loc.x + current_output_geo.size.w
                            && geo.loc.x + geo.size.w > current_output_geo.loc.x
                    }
                }
            })
            .filter_map(|o| {
                let origin = o.geometry().loc;
                let res = match direction {
                    Direction::Up => current_output_geo.loc.y - origin.y,
                    Direction::Down => origin.y - current_output_geo.loc.y,
                    Direction::Left => current_output_geo.loc.x - origin.x,
                    Direction::Right => origin.x - current_output_geo.loc.x,
                };
                if res > 0 { Some((o, res)) } else { None }
            })
            .min_by_key(|(_, res)| *res)
            .map(|(o, _)| o)
    }

    pub fn builtin_output(&self) -> Option<&Output> {
        self.outputs().find(|output| output.is_internal())
    }

    pub fn global_space(&self) -> Rectangle<i32, Global> {
        self.outputs()
            .fold(
                Option::<Rectangle<i32, Global>>::None,
                |maybe_geo, output| match maybe_geo {
                    Some(rect) => Some(rect.merge(output.geometry())),
                    None => Some(output.geometry()),
                },
            )
            .unwrap_or_else(Rectangle::default)
    }

    pub fn animations_going(&self) -> bool {
        self.non_slide_animations_going()
            || self.outputs().any(overview::is_animating)
            || self
                .layer_slides
                .iter()
                .any(|s| s.visibility.is_animating())
            // A slide-content crossfade can outlive the slide *motion* (the
            // client may not commit its reflowed buffer until after the slide
            // settles), and it advances only when rendered. Keep redraws flowing
            // until it finishes, otherwise the dissolve freezes and pops — a blink.
            || self.any_slide_fade_in_flight()
    }

    /// Outputs that need continuous redraws for ongoing animations. When only
    /// layer slides are animating, this is just the outputs hosting the
    /// sliding surfaces; any other animation type conservatively claims all
    /// outputs. Returns an empty list when nothing is animating.
    pub fn animating_outputs(&self) -> Vec<Output> {
        if self.non_slide_animations_going() {
            return self.outputs().cloned().collect();
        }
        let mut outputs: Vec<Output> = Vec::new();
        for slide in &self.layer_slides {
            if !slide.visibility.is_animating() {
                continue;
            }
            for output in self.outputs() {
                if outputs.contains(output) {
                    continue;
                }
                let map = layer_map_for_output(output);
                if map
                    .layers()
                    .any(|l| l.wl_surface().id() == slide.surface_id)
                {
                    outputs.push(output.clone());
                }
            }
        }
        // Outputs whose floating/sticky layer still has a crossfade in flight
        // need redraws even after the slide motion has settled (see
        // `animations_going`). Targeted so unrelated monitors stay idle.
        for (output, set) in self.workspaces().sets.iter() {
            if outputs.contains(output) {
                continue;
            }
            if set.sticky_layer.has_slide_fade_in_flight()
                || set
                    .workspaces
                    .iter()
                    .any(|w| w.floating_layer.has_slide_fade_in_flight())
            {
                outputs.push(output.clone());
            }
        }
        outputs
    }

    fn non_slide_animations_going(&self) -> bool {
        if self.asides_animating() {
            return true;
        }
        if self.game_mode.active
            && self
                .game_mode
                .presentation
                .animating(self.theme().motion.game_crossfade)
        {
            return true;
        }
        // A realm switch animates across two realms, so it is not visible in
        // any one set's `previously_active` — without this the slide would draw
        // a frame or two and then freeze, because nothing asks for the next one.
        if self.realm_transition_active() || self.arrival_cue().is_some() {
            return true;
        }
        if self.grounds.is_animating() {
            return true;
        }
        let motion = &self.theme().motion;
        if self
            .seats
            .iter()
            .filter_map(get_dnd_icon)
            .any(|icon| icon.is_gliding(motion, Instant::now()))
        {
            return true;
        }
        let workspace_sets = self.workspaces().sets.values().any(|set| {
            set.previously_active
                .as_ref()
                .is_some_and(|(_, delta)| delta.is_animating())
                || set.sticky_layer.animations_going()
        });
        let overview = !matches!(
            self.overview_mode,
            OverviewMode::None | OverviewMode::Active(_)
        );
        let resize = !matches!(
            self.resize_mode,
            ResizeMode::None | ResizeMode::Active(_, _)
        );
        let workspaces = self
            .workspaces()
            .spaces()
            .any(|workspace| workspace.animations_going());
        let zoom = self.zoom_state.as_ref().is_some_and(|_| {
            self.outputs().any(|o| {
                o.user_data()
                    .get::<Mutex<OutputZoomState>>()
                    .is_some_and(|state| state.lock().unwrap().is_animating())
            })
        });
        let auto_hide = self
            .auto_hide_surfaces
            .iter()
            .any(|s| s.visibility.is_animating());
        let layer_open = self.layer_opens.iter().any(|o| o.is_animating());
        // A pending entry is drained by the surface's next buffer commit, and
        // the timeout that covers "no commit ever came" is only checked inside
        // that same hook. A layer surface that never commits — one opened
        // hidden, or one whose workspace is off screen, so it is never drawn
        // and never asked for a frame — would otherwise hold this true for
        // ever, and an idle desktop would redraw continuously waiting for it.
        // Past its own window it is no longer an animation; the commit, if it
        // ever comes, still starts the real one.
        let pending_window = self.theme.motion.layer_open * PENDING_CONTENT_TIMEOUT_FACTOR;
        let still_pending = |pending: &std::collections::HashMap<ObjectId, Instant>| {
            pending
                .values()
                .any(|since| since.elapsed() < pending_window)
        };
        let pending_open = still_pending(&self.pending_layer_opens);
        let layer_close = self.layer_closes.iter().any(|c| c.is_animating());
        let fade_in = !self.layer_fade_in.is_empty();
        let pending_fade = still_pending(&self.pending_layer_fade_in);
        let fade_out = !self.layer_fade_out.is_empty();
        let unlock_fade = self.any_unlock_fade_in_flight();
        let lock_fade_in = self.any_lock_fade_in_in_flight();
        let layer_resize = self
            .active_layer_resize_anim
            .as_ref()
            .is_some_and(|a| a.is_animating());
        let screenshot_flash = self
            .mapped()
            .flat_map(|mapped| mapped.windows())
            .any(|(window, _)| window.screenshot_flash_pending())
            || self
                .workspaces()
                .spaces()
                .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                .any(|fullscreen| fullscreen.surface.screenshot_flash_pending());

        workspace_sets
            || overview
            || resize
            || workspaces
            || zoom
            || auto_hide
            || layer_open
            || pending_open
            || layer_close
            || fade_in
            || pending_fade
            || fade_out
            || unlock_fade
            || lock_fade_in
            || layer_resize
            || screenshot_flash
            || crate::backend::render::wayland::blur_effect::blur_fade_in_flight()
    }

    pub fn update_animations(&mut self) -> HashMap<ClientId, Client> {
        let mut clients = HashMap::new();
        for set in self.workspaces_mut().sets.values_mut() {
            set.carry_on();
            set.sticky_layer.update_animation_state();
        }
        for workspace in self.workspaces_mut().spaces_mut() {
            clients.extend(workspace.update_animations());
        }
        // Update auto-hide animations and send visibility events
        self.update_auto_hide_animations();
        // Update layer slide animations (visibility-protocol side panels)
        let slide_completed = self.update_layer_slide_animations();
        // Override exclusive zones in cached state and re-arrange so ALL surfaces
        // (windows and other layer surfaces) animate with the panel.
        let has_active_slides = self
            .layer_slides
            .iter()
            .any(|s| s.visibility.is_animating());
        if has_active_slides {
            self.apply_slide_exclusive_zones();
            // Send any withheld slide-start configures whose snapshot is now
            // captured (window left pending_slide_snapshots). Runs AFTER the
            // render that does the capture, so the old buffer was already
            // snapshotted before the client is told to reflow.
            self.flush_deferred_slide_configures(false);
        // INVARIANT (no deferred-configure stranding): this settle branch is the
        // ONLY place that force-flushes the rest. `slide_completed` is true only
        // for slide-OUT; a slide-IN reaches here solely via `is_slide_active()`.
        // So `slide_active` must remain true from begin_slide_layout until here —
        // it is (only set false at settle and the transient toggle inside
        // begin_slide_layout). Don't add a path that clears slide_active without
        // a flush, or deferred configures could strand a window at its old size.
        } else if slide_completed || self.is_slide_active() {
            // Slides just finished (either slide-out completed, or slide-in finished
            // and entry was removed) — disable slide scaling and configure windows
            // to their final size (they were skipping configures during animation).
            self.set_slide_active(false);
            self.set_slide_fade(0.0);
            // Settle: force out any still-withheld configures (e.g. a window
            // that never rendered during the slide) so nothing is stranded at
            // the old size.
            self.flush_deferred_slide_configures(true);
            // The cached state still holds the last animated zone (off by up to
            // a pixel, and stale for surfaces that just became hidden). Restore
            // the client's true zones / zero hidden ones and re-arrange before
            // the final relayout.
            let outputs = self.outputs().cloned().collect::<Vec<_>>();
            let held = self.release_slide_holds(&outputs);
            for output in &outputs {
                self.override_slide_exclusive_zones(output);
                layer_map_for_output(output).arrange();
            }
            self.workspaces_mut().recalculate();
            // The configure just went out; now the client may settle on it.
            for (output, layer) in &held {
                if let Some(geo) = layer_map_for_output(output).layer_geometry(layer) {
                    layer_size_transition::send_finished(layer.wl_surface(), geo.size);
                }
            }
        }
        // Advance the side-panel spring resize (maximize/restore, presets).
        self.update_layer_resize_animation();
        self.activate_expired_pending_fade_ins();
        // Clean up completed layer surface fade-ins
        self.cleanup_layer_fade_ins();
        self.cleanup_unlock_fade();
        self.cleanup_lock_fade_in();
        // Clean up completed open animations
        self.cleanup_layer_opens();
        // Complete close animations (moves to hidden_surfaces)
        self.cleanup_layer_closes();
        // Complete layer surface fade-outs (moves to hidden_surfaces)
        self.cleanup_layer_fade_outs();
        // MERGE: dropped the follow-up `update_layer_blur_state()` refresh that ran for
        // every output once a fade-out/close/slide finished. It repopulated our
        // `backend::render::blur` layer-blur cache, which upstream's frosted-glass
        // implementation replaces (it samples the live framebuffer per frame, so there
        // is no cache to invalidate). The animation cleanups above still run.
        clients
    }

    // -----------------------------------------------------------------------
    // Auto-hide methods
    // -----------------------------------------------------------------------

    /// Register a surface for compositor-driven auto-hide.
    pub fn register_auto_hide(
        &mut self,
        surface: &WlSurface,
        edge: auto_hide::AutoHideEdge,
        mode: auto_hide::AutoHideMode,
        edge_zone: u32,
    ) {
        let surface_id = surface.id().protocol_id();
        // Remove any existing registration for this surface.
        // Compare by WlSurface identity (ObjectId), not protocol_id which
        // is only unique per-client.
        self.auto_hide_surfaces.retain(|s| s.surface != *surface);

        let mut entry = auto_hide::AutoHideSurface::new(surface, edge, mode);

        // Decide the initial visibility:
        // - "Always" mode: start hidden, windows or not.
        // - "OnMaximize" mode: start hidden if maximized/fullscreen windows exist.
        // - "OnFullscreen" mode: maximized desktop windows do not trigger hiding.
        // - Output not resolved yet: the surface registered for auto-hide before
        //   its first buffer commit (e.g. a panel that requests auto-hide on
        //   open), so we can't read the desktop state. Start hidden to avoid a
        //   visible startup flash — `refresh_auto_hide` re-evaluates once the
        //   surface is mapped (and `force_show`s it if the desktop is empty),
        //   so this lets clients start hidden without a 1×1 boot trick.
        let output = self.auto_hide_surface_output(surface);
        // `output` resolves only once the surface is MAPPED. An unmapped
        // (startup) registration can't read desktop state.
        let mapped = output.is_some();
        let holder = output
            .as_ref()
            .and_then(|output| self.fullscreen_screen_holder(output));
        let should_hide = match output {
            Some(output) => mode.should_hide(
                self.output_has_maximized_or_fullscreen(&output),
                self.output_has_focused_fullscreen(&output),
            ),
            None => true,
        };

        // A re-registration (the panel re-arming after a popover closes) slides out
        // as a pointer leave would, unless the pointer already rests in the reveal:
        // it would not move to "enter" it again. Unmapped, it snaps hidden (no flash).
        // The requested zone is not committed yet: after an unset the committed one is 0.
        let pointer = self
            .seats
            .last_active()
            .get_pointer()
            .map(|pointer| pointer.current_location().as_global());
        entry.cursor_over = pointer.is_some_and(|pointer| {
            auto_hide::pointer_in_reveal(
                pointer,
                self.auto_hide_edge_zone_sized(surface, edge, edge_zone)
                    .as_ref(),
                self.auto_hide_surface_margin_rect(surface, edge),
            )
        });
        entry.screen_holder = auto_hide::ScreenHolder::new(holder);
        if entry
            .visibility
            .arm(should_hide, mapped, entry.cursor_over, self.theme.motion)
        {
            crate::wayland::protocols::layer_auto_hide::send_auto_hide_visibility(surface, false);
        }

        tracing::info!(
            surface_id,
            ?edge,
            ?mode,
            should_hide,
            mapped,
            pointer_in_reveal = entry.cursor_over,
            "auto_hide: registered surface"
        );
        self.auto_hide_surfaces.push(entry);
    }

    /// Unregister a surface from auto-hide. Shows it immediately if hidden.
    pub fn unregister_auto_hide(&mut self, surface: &WlSurface) {
        let surface_id = surface.id().protocol_id();
        self.auto_hide_surfaces.retain(|s| s.surface != *surface);
        tracing::info!(surface_id, "auto_hide: unregistered surface");
    }

    /// Fullscreen content on this output's active workspace only; ignore exiting surfaces.
    pub fn output_has_fullscreen(&self, output: &Output) -> bool {
        self.active_space(output).is_some_and(|workspace| {
            workspace
                .fullscreen_surfaces
                .iter()
                .any(|fullscreen| fullscreen.alive() && fullscreen.ended_at.is_none())
        })
    }

    /// Game mode shows a game, not its launcher: only a game holds the whole screen.
    pub fn game_mode_shows_game(&self) -> bool {
        edge_reveal::game_mode_shows_game(self.game_mode.active, self.game_mode.app_id)
    }

    /// Whether `output` shows a game itself, not a desktop beside a running one.
    fn game_shown_on(&self, output: &Output) -> bool {
        let session = self.game_mode_for(output);
        edge_reveal::game_mode_shows_game(session.active, session.app_id)
            && self.game_session_shown(session, output)
    }

    /// Whether both edge reveals hold back over the fullscreen window on `output`.
    pub fn reveals_held_back_on(&self, output: &Output) -> bool {
        let (Some(workspace), Some(seat)) =
            (self.active_space(output), self.seats.last_active_checked())
        else {
            return false;
        };
        let constrained = workspace
            .get_fullscreen(seat)
            .is_some_and(|fullscreen| fullscreen.halo.pointer_constrained(Some(seat)));
        edge_reveal::reveals_held_back(self.game_shown_on(output), constrained)
    }

    /// Whether a reveal waits at `edge` of `output` around `along`: a surface
    /// that auto-hides there now, or at the top the fullscreen window's Halo.
    pub fn reveal_armed(&self, output: &Output, edge: edge_reveal::Edge, along: f64) -> bool {
        let (maximized, fullscreen) = (
            self.output_has_maximized_or_fullscreen(output),
            self.output_has_focused_fullscreen(output),
        );
        let surface = self.auto_hide_surfaces.iter().any(|surface| {
            surface.edge.reveal_edge() == edge
                && surface.mode.should_hide(maximized, fullscreen)
                && self.auto_hide_zone_spans(surface, output, along)
        });
        surface || (edge == edge_reveal::Edge::Top && self.halo_reveal_armed(output, along))
    }

    /// The fullscreen Halo on `output` that the top edge can reveal now.
    fn revealable_halo(&self, output: &Output) -> Option<CosmicWindow> {
        let workspace = self.active_space(output)?;
        let seat = self.seats.last_active_checked()?;
        if self.reveals_held_back_on(output) {
            return None;
        }
        workspace
            .get_fullscreen(seat)
            .filter(|fullscreen| {
                !fullscreen.is_animating() && fullscreen.halo.fullscreen_halo_can_reveal()
            })
            .map(|fullscreen| fullscreen.halo.clone())
    }

    /// Where along the top edge of `output` the Halo reveals, in global x,
    /// when a top auto-hide surface shares that edge with it.
    fn halo_top_span(&self, output: &Output) -> Option<(f64, f64)> {
        let halo = self.revealable_halo(output)?;
        let left = f64::from(output.geometry().loc.x);
        halo.fullscreen_halo_span()
            .map(|(from, to)| (left + from, left + to))
    }

    fn halo_reveal_armed(&self, output: &Output, x: f64) -> bool {
        if self.revealable_halo(output).is_none() {
            return false;
        }
        let shared = self.auto_hide_surfaces.iter().any(|surface| {
            surface.edge == auto_hide::AutoHideEdge::Top
                && surface
                    .surface
                    .upgrade()
                    .is_ok_and(|wl| self.auto_hide_surface_output(&wl).as_ref() == Some(output))
        });
        !shared
            || self
                .halo_top_span(output)
                .is_none_or(|(from, to)| x >= from && x < to)
    }

    fn auto_hide_zone_spans(
        &self,
        surface: &auto_hide::AutoHideSurface,
        output: &Output,
        along: f64,
    ) -> bool {
        surface.surface.upgrade().is_ok_and(|wl| {
            self.auto_hide_surface_output(&wl).as_ref() == Some(output)
                && self
                    .auto_hide_edge_zone(&wl, surface.edge)
                    .is_some_and(|zone| zone.spans(along))
        })
    }

    /// The edge a touch at `position` may swipe a reveal in from.
    pub fn edge_swipe_start(
        &self,
        output: &Output,
        position: Point<f64, Global>,
    ) -> Option<edge_reveal::Edge> {
        let geometry = output.geometry().to_f64();
        edge_reveal::Edge::ALL.into_iter().find(|&edge| {
            let (start, end) = edge.span(geometry);
            edge_reveal::EdgeSwipe::starts(edge, start, end, edge.across(position))
                && self.reveal_armed(output, edge, edge.along(position))
        })
    }

    /// A touch swiped in from `edge`: show what waits there until a touch lands elsewhere.
    pub fn reveal_by_touch(&mut self, output: &Output, edge: edge_reveal::Edge, along: f64) {
        let spans: Vec<bool> = self
            .auto_hide_surfaces
            .iter()
            .map(|surface| {
                surface.edge.reveal_edge() == edge
                    && self.auto_hide_zone_spans(surface, output, along)
            })
            .collect();
        let surface = spans.contains(&true);
        for (surface, spans) in self.auto_hide_surfaces.iter_mut().zip(spans) {
            if spans {
                surface.touch_held = true;
                surface.visibility.start_show(false, self.theme.motion);
            }
        }
        if edge == edge_reveal::Edge::Top
            && !surface
            && self.halo_reveal_armed(output, along)
            && let Some(halo) = self.revealable_halo(output)
        {
            halo.set_touch_revealed(true);
        }
    }

    /// A touch landed on `touched`: anything swiped in elsewhere goes again.
    pub fn release_touch_reveals(&mut self, touched: Option<&PointerFocusTarget>) {
        let client = touched
            .and_then(|target| target.wl_surface())
            .and_then(|surface| surface.client());
        let mut released = false;
        for surface in &mut self.auto_hide_surfaces {
            let own = surface
                .surface
                .upgrade()
                .is_ok_and(|wl| wl.client().is_some() && wl.client() == client);
            if surface.touch_held && !own {
                surface.touch_held = false;
                released = true;
            }
        }
        if released {
            self.refresh_auto_hide();
        }
        for workspace in self.workspaces().spaces() {
            for fullscreen in &workspace.fullscreen_surfaces {
                let on_it = matches!(touched, Some(PointerFocusTarget::WindowUI(halo)) if *halo == fullscreen.halo);
                if !on_it && fullscreen.halo.touch_revealed() {
                    fullscreen.halo.set_touch_revealed(false);
                }
            }
        }
    }

    /// Whether a fullscreen window currently holds the screen on `output`.
    ///
    /// Merely existing is not enough: a window raised over it puts the shell
    /// back on top. Auto-hide and the render path share [`fullscreen_holds_screen`].
    pub fn output_has_focused_fullscreen(&self, output: &Output) -> bool {
        let Some(workspace) = self.active_space(output) else {
            return false;
        };
        // A game holds its output whatever has focus.
        if self.game_shown_on(output) {
            return true;
        }
        // Reachable from a client's auto-hide registration, which can arrive
        // before the seat exists; `last_active` would panic there.
        let Some(seat) = self.seats.last_active_checked() else {
            return false;
        };
        fullscreen_holds_screen(workspace, seat, output, false)
    }

    /// The fullscreen window holding the screen on `output`, by its surface.
    fn fullscreen_screen_holder(&self, output: &Output) -> Option<Option<ObjectId>> {
        if !self.output_has_focused_fullscreen(output) {
            return None;
        }
        let fullscreen = self
            .active_space(output)
            .zip(self.seats.last_active_checked())
            .and_then(|(workspace, seat)| workspace.get_fullscreen(seat));
        Some(fullscreen.and_then(|f| f.surface.wl_surface().map(|surface| surface.id())))
    }

    /// Check whether any toplevel on an output is maximized or fullscreen.
    pub fn output_has_maximized_or_fullscreen(&self, output: &Output) -> bool {
        if let Some(workspace) = self.active_space(output) {
            if !workspace.fullscreen_surfaces.is_empty() {
                return true;
            }
            // Check pending state (true) so we detect windows that are being
            // maximized but haven't committed the new state yet.
            return workspace.mapped().any(|m| m.is_maximized(true));
        }
        false
    }

    /// Check whether the active workspace on an output has any visible
    /// (non-minimized) windows.
    pub fn output_has_visible_windows(&self, output: &Output) -> bool {
        if let Some(workspace) = self.active_space(output) {
            if !workspace.fullscreen_surfaces.is_empty() {
                return true;
            }
            return workspace.mapped().next().is_some();
        }
        false
    }

    /// Find which output a layer surface belongs to.
    fn auto_hide_surface_output(&self, surface: &WlSurface) -> Option<Output> {
        let target_id = surface.id();
        for output in self.outputs() {
            let layer_map = layer_map_for_output(output);
            for layer in layer_map.layers() {
                if layer.wl_surface().id() == target_id {
                    return Some(output.clone());
                }
            }
        }
        None
    }

    /// Get the height of an auto-hide layer surface from the layer map.
    #[allow(dead_code)]
    fn auto_hide_surface_height(&self, surface: &WlSurface) -> Option<i32> {
        let target_id = surface.id();
        for output in self.outputs() {
            let layer_map = layer_map_for_output(output);
            for layer in layer_map.layers() {
                if layer.wl_surface().id() == target_id {
                    return layer_map.layer_geometry(layer).map(|geo| geo.size.h);
                }
            }
        }
        None
    }

    /// The gap between an auto-hide surface and the output edge it hides
    /// toward (a floating bar's margin), in global coordinates.
    fn auto_hide_surface_margin_rect(
        &self,
        surface: &WlSurface,
        edge: auto_hide::AutoHideEdge,
    ) -> Option<Rectangle<i32, Global>> {
        let target_id = surface.id();
        for output in self.outputs() {
            let layer_map = layer_map_for_output(output);
            for layer in layer_map.layers() {
                if layer.wl_surface().id() == target_id {
                    let local_geo = layer_map.layer_geometry(layer)?;
                    let global_geo = local_geo.as_local().to_global(output);
                    return auto_hide::margin_rect(edge, output.geometry(), global_geo);
                }
            }
        }
        None
    }

    /// The thin strip at the output edge that reveals a hidden auto-hide
    /// surface. `None` when it has no edge zone or cannot be found.
    fn auto_hide_edge_zone(
        &self,
        surface: &WlSurface,
        edge: auto_hide::AutoHideEdge,
    ) -> Option<auto_hide::EdgeZone<Global>> {
        let edge_zone = crate::wayland::protocols::layer_auto_hide::get_surface_edge_zone(surface);
        self.auto_hide_edge_zone_sized(surface, edge, edge_zone)
    }

    /// [`Self::auto_hide_edge_zone`], `edge_zone` deep instead of the committed size.
    fn auto_hide_edge_zone_sized(
        &self,
        surface: &WlSurface,
        edge: auto_hide::AutoHideEdge,
        edge_zone: u32,
    ) -> Option<auto_hide::EdgeZone<Global>> {
        let target_id = surface.id();
        for output in self.outputs() {
            let layer_map = layer_map_for_output(output);
            for layer in layer_map.layers() {
                if layer.wl_surface().id() == target_id {
                    if self.reveals_held_back_on(output) {
                        return None;
                    }
                    let local_geo = layer_map.layer_geometry(layer)?;
                    let global_geo = local_geo.as_local().to_global(output);
                    let mut zone = auto_hide::reveal_zone(
                        edge,
                        edge_zone,
                        self.output_has_fullscreen(output),
                        output.current_scale().fractional_scale(),
                        output.geometry().to_f64(),
                        global_geo.to_f64(),
                    )?;
                    // A top bar leaves the Halo's stretch of the edge to the Halo.
                    zone.ceded = (edge == auto_hide::AutoHideEdge::Top)
                        .then(|| self.halo_top_span(output))
                        .flatten();
                    return Some(zone);
                }
            }
        }
        None
    }

    /// Called after maximize/fullscreen/map/unmap/minimize state changes to
    /// update all auto-hide surfaces on the affected output.
    pub fn update_auto_hide_for_output(&mut self, output: &Output) {
        let has_max = self.output_has_maximized_or_fullscreen(output);
        let has_fullscreen = self.output_has_focused_fullscreen(output);
        let has_windows = self.output_has_visible_windows(output);
        let output_id = output.name();
        let holder = self.fullscreen_screen_holder(output);
        let dragging = self.seats.iter().any(crate::input::dnd_hover::dragging);

        // Find which auto-hide surfaces belong to this output.
        // Use ObjectId for comparison (globally unique across clients).
        let matching_object_ids: Vec<smithay::reexports::wayland_server::backend::ObjectId> = self
            .auto_hide_surfaces
            .iter()
            .filter_map(|s| {
                let Ok(wl) = s.surface.upgrade() else {
                    return None;
                };
                let layer_map = layer_map_for_output(output);
                for layer in layer_map.layers() {
                    if layer.wl_surface().id() == wl.id() {
                        return Some(s.surface.id());
                    }
                }
                None
            })
            .collect();

        // A top auto-hide surface takes the top edge except where the Halo is.
        let top_shared = self.auto_hide_surfaces.iter().any(|surface| {
            surface.edge == auto_hide::AutoHideEdge::Top
                && matching_object_ids.contains(&surface.surface.id())
        });
        if let Some(workspace) = self.active_space(output) {
            for fullscreen in &workspace.fullscreen_surfaces {
                fullscreen.halo.set_top_edge_shared(top_shared);
            }
        }

        for surface in &mut self.auto_hide_surfaces {
            if !matching_object_ids.contains(&surface.surface.id()) {
                continue;
            }

            if surface.screen_holder.taken_by(holder.clone(), dragging)
                && surface.mode.should_hide(has_max, has_fullscreen)
            {
                surface.touch_held = false;
                surface.visibility.make_way(self.theme.motion);
                tracing::debug!(
                    surface_id = surface.surface_id,
                    output = %output_id,
                    "auto_hide: made way for a fullscreen window"
                );
                continue;
            }

            match surface.mode {
                auto_hide::AutoHideMode::Always | auto_hide::AutoHideMode::OnFullscreen => {
                    let should_hide = surface.mode.should_hide(has_max, has_fullscreen);
                    let held = surface.held();
                    surface
                        .visibility
                        .follow_output(should_hide, held, self.theme.motion);
                    tracing::debug!(
                        surface_id = surface.surface_id,
                        has_windows,
                        mode = ?surface.mode,
                        output = %output_id,
                        "auto_hide: output window state changed"
                    );
                }
                auto_hide::AutoHideMode::OnMaximize => {
                    if surface.mode.should_hide(has_max, has_fullscreen) {
                        // Hide for this mode's window state, after the cursor leaves.
                        if !surface.held() {
                            surface.visibility.start_hide(false, self.theme.motion);
                        } else {
                            // Cursor is on the dock; delay the hide until cursor leaves.
                            surface.visibility.start_hide(true, self.theme.motion);
                        }
                    } else {
                        // No maximized/fullscreen windows — show immediately.
                        surface.visibility.force_show(self.theme.motion);
                    }
                    tracing::debug!(
                        surface_id = surface.surface_id,
                        has_maximized = has_max,
                        has_fullscreen,
                        mode = ?surface.mode,
                        output = %output_id,
                        "auto_hide: output window state changed (conditional mode)"
                    );
                }
            }
        }
    }

    /// Called when the cursor enters or leaves an auto-hide surface or its edge zone.
    pub fn update_auto_hide_cursor(
        &mut self,
        cursor_surface: Option<&WlSurface>,
        cursor_pos: Point<f64, Global>,
    ) {
        use smithay::reexports::wayland_server::backend::ObjectId;

        if self.auto_hide_surfaces.is_empty() {
            return;
        }

        let cursor_object_id: Option<ObjectId> = cursor_surface.map(|s| s.id());

        // Pre-compute per-output state to avoid borrow issues.
        let outputs_fullscreen: Vec<(Output, bool)> = self
            .workspaces()
            .sets
            .keys()
            .map(|output| (output.clone(), self.output_has_focused_fullscreen(output)))
            .collect();
        let outputs_maximized: Vec<(Output, bool)> = self
            .workspaces()
            .sets
            .keys()
            .map(|output| {
                let has_max = self.output_has_maximized_or_fullscreen(output);
                (output.clone(), has_max)
            })
            .collect();

        // Pre-compute surface-to-output mapping.
        let surface_outputs: Vec<(ObjectId, Option<Output>)> = self
            .auto_hide_surfaces
            .iter()
            .filter_map(|s| {
                let wl = s.surface.upgrade().ok()?;
                let output = self.auto_hide_surface_output(&wl);
                Some((s.surface.id(), output))
            })
            .collect();

        // Pre-compute margin rects (gap between surface bottom and output
        // bottom) so we can suppress hide when cursor is in that area.
        let margin_rects: Vec<(ObjectId, Option<Rectangle<i32, Global>>)> = self
            .auto_hide_surfaces
            .iter()
            .filter_map(|s| {
                let wl = s.surface.upgrade().ok()?;
                let rect = self.auto_hide_surface_margin_rect(&wl, s.edge);
                Some((s.surface.id(), rect))
            })
            .collect();

        // Pre-compute edge zone rects (thin strip at output bottom) so we
        // can trigger show when the cursor enters the edge zone while the
        // surface is hidden.  This replaces the old approach of returning
        // the dock surface as a pointer hit target from surface_under().
        let edge_zone_rects: Vec<(ObjectId, Option<auto_hide::EdgeZone<Global>>)> = self
            .auto_hide_surfaces
            .iter()
            .filter_map(|s| {
                let wl = s.surface.upgrade().ok()?;
                let rect = self.auto_hide_edge_zone(&wl, s.edge);
                Some((s.surface.id(), rect))
            })
            .collect();

        // Helper: determine whether to hide based on mode and output state.
        let should_auto_hide = |mode: auto_hide::AutoHideMode, obj_id: &ObjectId| -> bool {
            let output = surface_outputs
                .iter()
                .find(|(id, _)| id == obj_id)
                .and_then(|(_, o)| o.as_ref());
            match mode {
                auto_hide::AutoHideMode::Always => true,
                auto_hide::AutoHideMode::OnMaximize => output
                    .and_then(|o| {
                        outputs_maximized
                            .iter()
                            .find(|(out, _)| out == o)
                            .map(|(_, m)| *m)
                    })
                    .unwrap_or(false),
                auto_hide::AutoHideMode::OnFullscreen => output
                    .and_then(|o| {
                        outputs_fullscreen
                            .iter()
                            .find(|(out, _)| out == o)
                            .map(|(_, f)| *f)
                    })
                    .unwrap_or(false),
            }
        };

        for surface in &mut self.auto_hide_surfaces {
            let obj_id = surface.surface.id();
            // Cursor is "over" the surface if it's directly on the surface
            // OR if it's hovering the edge zone strip at the output bottom.
            let in_edge_zone = edge_zone_rects
                .iter()
                .find(|(id, _)| *id == obj_id)
                .and_then(|(_, rect)| rect.as_ref())
                .is_some_and(|rect| rect.contains(cursor_pos));
            let is_over = cursor_object_id.as_ref() == Some(&obj_id) || in_edge_zone;
            let was_over = surface.cursor_over;

            if is_over && !was_over {
                // Cursor entered auto-hide surface/edge zone → show.
                surface.cursor_over = true;
                surface.visibility.start_show(true, self.theme.motion);
                tracing::debug!(surface_id = surface.surface_id, "auto_hide: cursor entered");
            } else if !is_over && was_over {
                // Cursor left the surface itself, but check if it moved
                // into the margin gap between surface and output edge.
                let in_margin = margin_rects
                    .iter()
                    .find(|(id, _)| *id == obj_id)
                    .and_then(|(_, rect)| rect.as_ref())
                    .is_some_and(|rect| rect.to_f64().contains(cursor_pos));

                if in_margin {
                    // Keep cursor_over true — cursor is still in the
                    // dock's margin area, don't trigger hide.
                    tracing::debug!(
                        surface_id = surface.surface_id,
                        "auto_hide: cursor in margin area, suppressing hide"
                    );
                } else {
                    surface.cursor_over = false;

                    if surface.visibility.pointer_left(
                        should_auto_hide(surface.mode, &obj_id),
                        surface.touch_held,
                        self.theme.motion,
                    ) {
                        tracing::debug!(
                            surface_id = surface.surface_id,
                            "auto_hide: cursor left, starting hide"
                        );
                    }
                }
            } else if !is_over && !was_over {
                // Cursor is not over the surface and wasn't before.
                // But check: was cursor_over kept true due to margin
                // suppression?  If so, verify cursor is still in margin.
                if surface.cursor_over {
                    let still_in_margin = margin_rects
                        .iter()
                        .find(|(id, _)| *id == obj_id)
                        .and_then(|(_, rect)| rect.as_ref())
                        .is_some_and(|rect| rect.to_f64().contains(cursor_pos));

                    if !still_in_margin {
                        surface.cursor_over = false;

                        if surface.visibility.pointer_left(
                            should_auto_hide(surface.mode, &obj_id),
                            surface.touch_held,
                            self.theme.motion,
                        ) {
                            tracing::debug!(
                                surface_id = surface.surface_id,
                                "auto_hide: cursor left margin area, starting hide"
                            );
                        }
                    }
                }
            } else {
                // is_over && was_over — no change needed.
                surface.cursor_over = true;
            }
        }
    }

    /// Update auto-hide animation state and send visibility events.
    fn update_auto_hide_animations(&mut self) {
        // Remove dead surfaces.
        self.auto_hide_surfaces
            .retain(|s| s.surface.upgrade().is_ok());

        let motion = self.theme.motion;
        for surface in &mut self.auto_hide_surfaces {
            if let Some(visible) = surface.visibility.update_with(motion) {
                // State transition completed — send visibility_changed event.
                if let Ok(wl_surface) = surface.surface.upgrade() {
                    crate::wayland::protocols::layer_auto_hide::send_auto_hide_visibility(
                        &wl_surface,
                        visible,
                    );
                    tracing::debug!(
                        surface_id = surface.surface_id,
                        visible,
                        "auto_hide: visibility_changed event sent"
                    );
                }
            }
        }
    }

    /// Get the auto-hide render offset for a surface. Returns (0, 0) if the
    /// surface is not registered for auto-hide or is fully visible.
    pub fn get_auto_hide_offset(
        &self,
        surface: &WlSurface,
        surface_size: Size<i32, Logical>,
    ) -> (i32, i32) {
        for s in &self.auto_hide_surfaces {
            if s.surface == *surface {
                return s.render_offset(surface_size);
            }
        }
        (0, 0)
    }

    /// Get the slide render offset for a surface. Returns (0, 0) if the
    /// surface has no active slide animation.
    pub fn get_layer_slide_offset(&self, surface_id: &ObjectId) -> (i32, i32) {
        for s in &self.layer_slides {
            if s.surface_id == *surface_id {
                let offset = s.render_offset();
                if offset != (0, 0) {
                    tracing::debug!(
                        surface_protocol_id = surface_id.protocol_id(),
                        ?offset,
                        factor = s.visibility.factor(),
                        "get_layer_slide_offset: non-zero offset"
                    );
                }
                return offset;
            }
        }
        (0, 0)
    }

    /// Render offset that keeps the *anchored* edge of an actively-resized side panel
    /// pinned to the output edge while the client's buffer catches up to the new
    /// width. `arrange()` repositions a right-anchored surface to `output_right - width`
    /// the instant we override its size, but the client renders the matching buffer a
    /// frame later — so the still-narrow buffer would sit short of the screen edge
    /// (the right edge appears to trail the drag, then snap back). Shifting the buffer
    /// right by the width deficit re-pins the right edge every frame. Left-anchored
    /// panels need no shift (their anchored edge is the surface origin already).
    pub fn get_layer_resize_offset(&self, surface_id: &ObjectId, buffer_width: i32) -> (i32, i32) {
        if let Some(resize) = self
            .active_layer_resize
            .as_ref()
            .or(self.layer_resize_settle.as_ref())
            && &resize.surface_id == surface_id
            && resize.anchor_right
        {
            let deficit = resize.width - buffer_width;
            if deficit != 0 {
                return (deficit, 0);
            }
        }
        (0, 0)
    }

    /// Render offset that pins the BOTTOM edge of a bottom-anchored surface to its
    /// arranged position while the client's buffer height catches up to a just
    /// requested grow/shrink. The vertical twin of [`Self::get_layer_resize_offset`].
    ///
    /// `arrange()` repositions a bottom-anchored surface to `zone_bottom -
    /// configured_height` the instant the client commits a new `set_size`, but the
    /// matching buffer can land a frame later. The still-short (growing) or
    /// still-tall (shrinking) buffer, drawn at the new top, then floats up from — or
    /// overshoots below — the fixed bottom edge for a frame: the "content jumps then
    /// settles" blink when an auto-size popover expands/collapses an inline list.
    /// Shifting the buffer down by the height deficit (`arranged - buffer`) re-pins
    /// the bottom edge every frame.
    ///
    /// The deficit is zero whenever the buffer already matches the arranged size —
    /// i.e. in steady state and for every fixed-size surface (docks, the bottom bar) —
    /// so this is a no-op except during the one-or-few frames an auto-size surface is
    /// mid-resize. Only fires for surfaces anchored to the bottom and not stretched
    /// top-to-bottom (those grow upward from a fixed bottom).
    pub fn get_layer_bottom_pin_offset(
        &self,
        layer: &LayerSurface,
        buffer_height: i32,
    ) -> (i32, i32) {
        (0, layer_bottom_pin(layer, buffer_height))
    }

    /// Whether `surface` is a layer surface anchored to the bottom edge and not
    /// stretched top-to-bottom — i.e. one whose bottom edge is the fixed reference
    /// and whose top moves when it resizes. The render path uses this to pin such a
    /// surface's physical bottom edge (see the sub-pixel bottom pin in `render`).
    pub fn is_layer_bottom_anchored(&self, surface: &WlSurface) -> bool {
        with_states(surface, |states| {
            let mut state = states.cached_state.get::<LayerSurfaceCachedState>();
            let anchor = state.current().anchor;
            anchor.contains(Anchor::BOTTOM) && !anchor.contains(Anchor::TOP)
        })
    }

    /// What edge sash, if any, the render path should draw for `surface_id`. The
    /// dragged ghost takes priority over a resting hover.
    pub fn get_layer_edge_indicator(&self, surface_id: &ObjectId) -> Option<EdgeIndicator> {
        if let Some(ghost) = self.edge_drag_ghost.as_ref()
            && &ghost.surface_id == surface_id
        {
            return Some(EdgeIndicator::Drag {
                anchor_right: ghost.anchor_right,
                ghost_width: ghost.width,
            });
        }
        if let Some(hover) = self.edge_hover.as_ref()
            && &hover.surface_id == surface_id
        {
            return Some(EdgeIndicator::Hover {
                anchor_right: hover.anchor_right,
            });
        }
        None
    }

    /// Clear the post-grab resize "settle" ([`Self::layer_resize_settle`]) once the
    /// client's buffer has caught up to the settled width. Called after `arrange()` on
    /// every layer commit; until it fires, the size override + edge-pin offset keep
    /// holding the final width so a fast release never blinks to the trailing width.
    pub fn clear_layer_resize_settle_if_caught_up(&mut self, output: &Output) {
        let Some(settle) = self.layer_resize_settle.as_ref() else {
            return;
        };
        if &settle.output != output {
            return;
        }
        let caught_up = layer_map_for_output(output)
            .layers()
            .any(|l| l.wl_surface().id() == settle.surface_id && l.bbox().size.w >= settle.width);
        if caught_up {
            self.layer_resize_settle = None;
        }
    }

    /// Check if a surface has an active slide animation (used to suppress
    /// the normal fade animation for sliding surfaces).
    pub fn is_layer_sliding(&self, surface_id: &ObjectId) -> bool {
        self.layer_slides
            .iter()
            .any(|s| s.surface_id == *surface_id)
    }

    // -----------------------------------------------------------------------
    // Fade+rise open/close-animation methods (the default layer transition)
    // -----------------------------------------------------------------------

    /// Moves the opens of `output`'s layer surfaces on to a frame of it drawn at `now`, before
    /// the frame reads their poses. Another output's frames say nothing of whether this one drew.
    pub fn tick_layer_opens(&self, output: &Output, now: Instant) {
        if self.layer_opens.is_empty() {
            return;
        }
        let map = layer_map_for_output(output);
        layer_open::tick_drawn(&self.layer_opens, now, |surface_id| {
            map.layers()
                .any(|layer| layer.wl_surface().id() == *surface_id)
        });
    }

    /// True if this surface currently has an active open animation. Used to gate
    /// the translate/scale render path so settled layers are untouched.
    pub fn is_layer_opening(&self, surface_id: &ObjectId) -> bool {
        self.layer_opens.iter().any(|o| o.surface_id == *surface_id)
    }

    /// True while any layer surface is playing its open (scale + fade-in) or
    /// fade-out animation. The blur content hash only tracks commit counters and
    /// geometry — NOT the compositor-side alpha/scale these animations apply — so a
    /// blur group whose captured backdrop includes an animating surface must force a
    /// re-capture each frame while one runs. Otherwise the blurred backdrop freezes
    /// at the animation's first frame: e.g. a wallpaper captured at fade-in start
    /// (alpha≈0, scaled down) never updates to its settled state, and the glass on
    /// top stays dark until unrelated damage forces a re-blur.
    pub fn has_layer_open_or_fade_animations(&self) -> bool {
        self.layer_opens.iter().any(|o| o.is_animating())
            || !self.layer_fade_in.is_empty()
            || !self.layer_fade_out.is_empty()
    }

    /// The translate offset `(x, y)` (logical px) for an opening surface, or
    /// `(0, 0)` if it isn't opening. Folds into the layer-surface render offset.
    /// Full-output surfaces pure-fade (no rise) — see [`is_full_output_layer`].
    pub fn get_layer_open_offset(&self, surface_id: &ObjectId) -> (i32, i32) {
        if self.is_full_output_layer(surface_id) {
            return (0, 0);
        }
        for o in &self.layer_opens {
            if o.surface_id == *surface_id {
                return o.translate_offset();
            }
        }
        (0, 0)
    }

    /// The scale factor for an opening surface, or `1.0` if it isn't opening.
    /// Full-output surfaces pure-fade (no scale) — see [`is_full_output_layer`].
    pub fn get_layer_open_scale(&self, surface_id: &ObjectId) -> f32 {
        if self.is_full_output_layer(surface_id) {
            return 1.0;
        }
        for o in &self.layer_opens {
            if o.surface_id == *surface_id {
                return o.scale();
            }
        }
        1.0
    }

    /// True if this surface currently has an active CLOSE animation (a fade+rise
    /// surface being hidden). Gates the same translate/scale render path as the open.
    pub fn is_layer_closing(&self, surface_id: &ObjectId) -> bool {
        self.layer_closes
            .iter()
            .any(|c| c.surface_id == *surface_id)
    }

    /// The translate offset `(x, y)` (logical px) for a closing surface, or
    /// `(0, 0)` if it isn't closing. Slides DOWN `0 → +6px`. Full-output surfaces
    /// pure-fade (no rise) — see [`is_full_output_layer`].
    pub fn get_layer_close_offset(&self, surface_id: &ObjectId) -> (i32, i32) {
        if self.is_full_output_layer(surface_id) {
            return (0, 0);
        }
        for c in &self.layer_closes {
            if c.surface_id == *surface_id {
                return c.translate_offset();
            }
        }
        (0, 0)
    }

    /// The scale factor for a closing surface, or `1.0` if it isn't closing.
    /// Scales DOWN `1.0 → 0.97`. Full-output surfaces pure-fade (no scale).
    pub fn get_layer_close_scale(&self, surface_id: &ObjectId) -> f32 {
        if self.is_full_output_layer(surface_id) {
            return 1.0;
        }
        for c in &self.layer_closes {
            if c.surface_id == *surface_id {
                return c.scale();
            }
        }
        1.0
    }

    /// Reconcile the exclusive zones in smithay's cached state for all layer
    /// surfaces on `output` with the compositor's view, prior to an `arrange()`:
    ///
    /// - surfaces with an active slide animation get the interpolated zone,
    /// - hidden surfaces reserving space get `Exclusive(0)` — a hidden surface
    ///   must not shrink the workspace, even if its client commits a non-zero
    ///   zone while hidden (e.g. the chat panel re-claims its zone just before
    ///   requesting show, which used to snap the desktop and storm clients
    ///   with shrink+grow configures),
    /// - all other surfaces get the client's last committed value restored
    ///   (undoing stale animation overrides after a slide completes).
    ///
    /// Called before every `arrange()` (commit handler, animation tick, slide
    /// completion), so the client's raw values never cause layout jumps.
    pub fn override_slide_exclusive_zones(&self, output: &Output) {
        use smithay::wayland::shell::wlr_layer::ExclusiveZone;

        let map = layer_map_for_output(output);
        for layer in map.layers() {
            let id = layer.wl_surface().id();
            // Use the zone recorded by the last animation tick so commits
            // between ticks re-assert the exact value the layouts were
            // arranged against, rather than a fresh (slightly later) sample.
            let slide_ez = self
                .layer_slides
                .iter()
                .find(|s| s.surface_id == id && s.visibility.is_animating())
                .map(|s| {
                    s.last_applied_ez
                        .unwrap_or_else(|| s.effective_exclusive_zone())
                        .max(0) as u32
                });
            let hidden = self.hidden_surfaces.contains(&id) || self.sandboxed_off_realm(layer);
            let client_ez = self.client_exclusive_zones.get(&id).copied();

            with_states(layer.wl_surface(), |states| {
                let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                let current = cached.current();
                let desired = if let Some(ez) = slide_ez {
                    Some(ExclusiveZone::Exclusive(ez))
                } else if hidden {
                    // Only suppress an actual reservation; Neutral/DontCare
                    // surfaces reserve nothing and keep their semantics.
                    match client_ez.unwrap_or(current.exclusive_zone) {
                        ExclusiveZone::Exclusive(n) if n > 0 => Some(ExclusiveZone::Exclusive(0)),
                        _ => None,
                    }
                } else {
                    client_ez
                };
                if let Some(desired) = desired {
                    current.exclusive_zone = desired;
                }
            });
        }
    }

    /// Force the actively-resized side panel's cached size + exclusive zone to the
    /// grab's current `width` before `arrange()`. Like [`Self::override_slide_exclusive_zones`],
    /// this runs on every layer commit (and from the resize grab's motion handler),
    /// so the client's own `set_size` can never fight the compositor-driven resize.
    pub fn override_active_layer_resize(&self, output: &Output) {
        use smithay::wayland::shell::wlr_layer::ExclusiveZone;

        let Some(resize) = self
            .active_layer_resize
            .as_ref()
            .or(self.layer_resize_settle.as_ref())
        else {
            return;
        };
        if &resize.output != output {
            return;
        }
        // The surface (size) may grow all the way to full screen, but the *reserved*
        // (exclusive) zone is capped so the desktop/windows area never shrinks below
        // MIN_VIEWPORT_WIDTH. Past that point the panel surface simply grows OVER the
        // windows (they stay frozen at the minimum) instead of squishing them further
        // and breaking their layouts.
        let output_width = output.geometry().size.w;
        let width = resize.width.max(0);
        let cap = (output_width - MIN_VIEWPORT_WIDTH).max(0);
        let mut map = layer_map_for_output(output);
        let target = map
            .layers()
            .find(|l| l.wl_surface().id() == resize.surface_id)
            .cloned();
        if let Some(layer) = target {
            map.set_reserve_cap(&layer, (width > cap).then_some(cap as u32));
            with_states(layer.wl_surface(), |states| {
                let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                let current = cached.current();
                tracing::debug!(
                    "RESIZE_DBG override prev_anchor={:?} prev_size=({},{}) -> new_width={} cap={} out_w={} anchor_right={}",
                    current.anchor,
                    current.size.w,
                    current.size.h,
                    resize.width,
                    cap,
                    output_width,
                    resize.anchor_right,
                );
                current.size = (resize.width, 0).into();
                current.exclusive_zone = ExclusiveZone::Exclusive(width as u32);
            });
        }
    }

    /// Animate the side panel from `from_width` to `target_width` over the shared spring
    /// curve — used by the double-click maximize/restore toggle (and width presets later).
    /// Seeds a [`layer_resize_anim::LayerResizeAnim`]; its per-frame tick
    /// ([`Self::update_layer_resize_animation`]) forces each eased width onto the surface
    /// ([`Self::override_active_layer_resize`]) and re-arranges, so windows reflow in
    /// lockstep and the client adopts each `configure` through its `WindowResized` handler
    /// (re-asserting size + exclusive zone, debounce-saving) — exactly like a drag used to.
    /// Both widths are clamped to `[320, output width]`; a no-op change is ignored.
    pub fn set_layer_resize_width(
        &mut self,
        surface_id: &ObjectId,
        output: &Output,
        anchor_right: bool,
        from_width: i32,
        target_width: i32,
    ) {
        let max = output.geometry().size.w;
        let from = from_width.clamp(MIN_PANEL_WIDTH, max);
        let target = target_width.clamp(MIN_PANEL_WIDTH, max);
        if from == target {
            return;
        }
        let motion = self.theme.motion;
        self.active_layer_resize_anim = Some(layer_resize_anim::LayerResizeAnim::new(
            surface_id.clone(),
            output.clone(),
            anchor_right,
            from,
            target,
            motion,
        ));
        // Apply the first frame immediately so the motion starts this dispatch.
        self.update_layer_resize_animation();
    }

    /// Toggle the side panel between full width and its previous width on an edge
    /// double-click. The decision is purely positional — if the panel is already within
    /// 1% of the output width it *restores* to the saved previous width (falling back to a
    /// half-width if none is known); otherwise it *maximizes*, remembering `current_width`
    /// as the width to restore to. There is no separate "is maximized" flag to go stale
    /// after a manual drag, so a manual resize followed by a double-click always does the
    /// intuitive thing. `current_width` is the panel's present width (from
    /// [`Self::layer_resize_target`]).
    pub fn toggle_layer_resize_maximize(
        &mut self,
        surface_id: &ObjectId,
        output: &Output,
        anchor_right: bool,
        current_width: i32,
    ) {
        let max = output.geometry().size.w;
        let maximized_at = (max as f32 * MAXIMIZE_FRACTION) as i32;
        let near_max = current_width >= maximized_at;
        let target = if near_max {
            // RESTORE: jump back to the last pre-maximize width, or a sane half-width.
            self.layer_maximize
                .as_ref()
                .filter(|m| &m.surface_id == surface_id)
                .map(|m| m.restore_width)
                .filter(|w| *w >= MIN_PANEL_WIDTH && *w < maximized_at)
                .unwrap_or((max / 2).max(MIN_PANEL_WIDTH))
        } else {
            // MAXIMIZE: remember the width we are leaving so the next toggle can restore.
            match self.layer_maximize.as_mut() {
                Some(m) if &m.surface_id == surface_id => m.restore_width = current_width,
                _ => {
                    self.layer_maximize = Some(LayerMaximizeState {
                        surface_id: surface_id.clone(),
                        restore_width: current_width,
                        last_click: None,
                    });
                }
            }
            max
        };
        self.set_layer_resize_width(surface_id, output, anchor_right, current_width, target);
    }

    /// Clamp the agentos-chat-panel's exclusive zone so the desktop/windows area never
    /// shrinks below `MIN_VIEWPORT_WIDTH`, regardless of the width the client requests.
    /// Runs on every layer commit (before `arrange()`), so the cap persists after a
    /// resize grab ends — the client re-asserts its full width as the exclusive zone,
    /// and this clamps it (its surface stays full and simply overlaps the windows).
    pub fn cap_chat_panel_exclusive_zone(&self, output: &Output) {
        use smithay::wayland::shell::wlr_layer::ExclusiveZone;

        let cap = (output.geometry().size.w - MIN_VIEWPORT_WIDTH).max(0) as u32;
        let mut map = layer_map_for_output(output);
        let panels: Vec<(LayerSurface, u32)> = map
            .layers()
            .filter(|l| {
                crate::wayland::protocols::layer_edge_resize::get_surface_edge_resize(
                    l.wl_surface(),
                )
                .is_some()
            })
            .filter_map(|l| {
                let zone = with_states(l.wl_surface(), |states| {
                    states
                        .cached_state
                        .get::<LayerSurfaceCachedState>()
                        .current()
                        .exclusive_zone
                });
                match zone {
                    ExclusiveZone::Exclusive(n) => Some((l.clone(), n)),
                    _ => None,
                }
            })
            .collect();
        for (layer, zone) in panels {
            // The surface keeps its whole zone, so a bar beside it is arranged
            // clear of it; windows only give up `cap` and keep a usable viewport.
            map.set_reserve_cap(&layer, (zone > cap).then_some(cap));
        }
    }

    /// If `global_pos` is within `grab_px` of the inner (dragged) edge of the
    /// `agentos-chat-panel` side panel, return the data to start a resize grab.
    pub fn layer_resize_target(
        &self,
        global_pos: Point<f64, Global>,
        grab_px: f64,
    ) -> Option<LayerResize> {
        use smithay::wayland::shell::wlr_layer::Anchor;

        for output in self.outputs() {
            let output_geo = output.geometry();
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                // Opt-in via the layer_edge_resize protocol (replaces the former
                // `namespace == "agentos-chat-panel"` hardcode). Width bounds come
                // from the client; `max_width == 0` means "full output width".
                let Some(cfg) =
                    crate::wayland::protocols::layer_edge_resize::get_surface_edge_resize(
                        layer.wl_surface(),
                    )
                else {
                    continue;
                };
                // Only a fully-shown panel exposes a draggable resize edge. A
                // hidden/closed panel still occupies its docked geometry in the
                // layer map (anchored at the output edge), so without this gate a
                // click at that x — now inside the neighbouring window — would be
                // swallowed and start a resize, applying an exclusive zone with no
                // panel visible. Also skip while a slide is animating (the edge is
                // moving and the panel is on its way in/out).
                let surface_id = layer.wl_surface().id();
                if self.hidden_surfaces.contains(&surface_id)
                    || self.layer_slides.iter().any(|s| s.surface_id == surface_id)
                {
                    continue;
                }
                let anchor = with_states(layer.wl_surface(), |states| {
                    states
                        .cached_state
                        .get::<LayerSurfaceCachedState>()
                        .current()
                        .anchor
                });
                let anchor_right = anchor.contains(Anchor::RIGHT) && !anchor.contains(Anchor::LEFT);
                let anchor_left = anchor.contains(Anchor::LEFT) && !anchor.contains(Anchor::RIGHT);
                if !anchor_right && !anchor_left {
                    continue;
                }
                let Some(geo) = map.layer_geometry(layer) else {
                    continue;
                };
                // `layer_geometry` is output-local; lift it into global space.
                let gx = output_geo.loc.x + geo.loc.x;
                let gy = output_geo.loc.y + geo.loc.y;
                if (global_pos.y as i32) < gy || (global_pos.y as i32) > gy + geo.size.h {
                    continue;
                }
                let inner_edge_x = if anchor_right { gx } else { gx + geo.size.w };
                if (global_pos.x - inner_edge_x as f64).abs() <= grab_px {
                    tracing::debug!(
                        "RESIZE_DBG layer_resize_target HIT anchor={:?} anchor_right={} anchor_left={} out_loc_x={} out_w={} panel_loc=({},{}) panel_size=({},{}) inner_edge_x={} pointer_x={:.1} start_width={}",
                        anchor,
                        anchor_right,
                        anchor_left,
                        output_geo.loc.x,
                        output_geo.size.w,
                        gx,
                        gy,
                        geo.size.w,
                        geo.size.h,
                        inner_edge_x,
                        global_pos.x,
                        geo.size.w,
                    );
                    let max = if cfg.max_width == 0 {
                        output_geo.size.w
                    } else {
                        cfg.max_width.min(output_geo.size.w)
                    };
                    return Some(LayerResize {
                        surface_id: layer.wl_surface().id(),
                        output: output.clone(),
                        anchor_right,
                        width: geo.size.w,
                        // MIN_PANEL_WIDTH is the hard floor (also enforced by
                        // set_layer_resize_width), so the drag ghost and the release
                        // clamp agree and a release never jumps the width.
                        min: cfg.min_width.max(MIN_PANEL_WIDTH).min(max),
                        max,
                    });
                }
            }
        }
        None
    }

    /// Update layer slide animations, completing finished ones.
    /// Returns true if any slide-out completed (surfaces moved to hidden_surfaces).
    fn update_layer_slide_animations(&mut self) -> bool {
        let mut completed_hidden = Vec::new();
        for slide in &mut self.layer_slides {
            if let Some(false) = slide.visibility.update() {
                // Slide-out complete — mark as fully hidden
                completed_hidden.push(slide.surface_id.clone());
            }
        }
        let had_completions = !completed_hidden.is_empty();
        // Move fully-hidden slides' surfaces to hidden_surfaces
        for surface_id in &completed_hidden {
            self.hidden_surfaces.insert(surface_id.clone());
        }
        // Remove completed slide entries (both fully Visible and fully Hidden).
        // Once animation completes, the cached state matches the client's value.
        self.layer_slides.retain(|s| s.visibility.is_animating());
        had_completions
    }

    /// Advance the side-panel spring resize animation, if one is active.
    ///
    /// Each tick sets [`Self::active_layer_resize`] to the eased width and forces it
    /// onto the surface via [`Self::override_active_layer_resize`] + `arrange()`,
    /// exactly like the old live drag — so windows reflow in lockstep and the client
    /// adopts each `configure`. On completion the final width is handed to
    /// [`Self::layer_resize_settle`] (keeping the anchored edge pinned until the
    /// client's buffer catches up) and the animation is cleared.
    fn update_layer_resize_animation(&mut self) {
        let Some(anim) = self.active_layer_resize_anim.as_ref() else {
            return;
        };
        let output = anim.output.clone();
        let surface_id = anim.surface_id.clone();
        let anchor_right = anim.anchor_right;
        let width = anim.current_width();
        let done = !anim.is_animating();

        // Keep `active_layer_resize` set to the eased width for the whole animation —
        // `override_active_layer_resize`, `get_layer_resize_offset` (edge-pin) and the
        // render path all read it, identical to a live drag grab.
        let max = output.geometry().size.w;
        self.active_layer_resize = Some(LayerResize {
            surface_id,
            output: output.clone(),
            anchor_right,
            width,
            min: MIN_PANEL_WIDTH,
            max,
        });
        self.override_active_layer_resize(&output);
        if layer_map_for_output(&output).arrange() {
            self.workspaces_mut().recalculate();
        }

        if done {
            // Hold the final width (same as the end of a drag) so the edge-pin keeps
            // the anchored edge against the output until the client's wider buffer
            // lands; cleared by `clear_layer_resize_settle_if_caught_up`.
            self.layer_resize_settle = self.active_layer_resize.take();
            self.active_layer_resize_anim = None;
        }
    }

    /// Apply the animated exclusive zones of active slides to the layer maps
    /// and relayout the affected outputs. This ensures ALL surfaces (windows
    /// and other layer surfaces) animate smoothly with the panel.
    ///
    /// Skips all work when no slide's integer zone moved since the last
    /// application: this runs on every event-loop dispatch (input bursts,
    /// client commits), which is far more often than the eased zone moves a
    /// whole pixel — especially in the easing tail.
    fn apply_slide_exclusive_zones(&mut self) {
        // Drive the content crossfade every tick (it follows the eased motion,
        // so it must advance even when the integer zone hasn't moved).
        let fade = self
            .layer_slides
            .iter()
            .filter(|s| s.visibility.is_animating())
            .map(|s| s.visibility.remaining_fraction())
            .fold(0.0f32, f32::max);
        self.set_slide_fade(fade);

        let mut any_change = false;
        for slide in &mut self.layer_slides {
            if !slide.visibility.is_animating() {
                continue;
            }
            // Sample the live factor ONCE per tick and pin it as cached_factor,
            // which both render_offset (panel edge) and the window zone derive
            // from — so they're computed from one identical sample and never
            // drift between ticks (viewport-lag fix). Updated EVERY tick (not
            // only on a zone step): when surface_width == exclusive_zone (the
            // common case) render_offset's integer rounding only changes at the
            // same factor values the zone does, so they stay glued; but when the
            // panel buffer is WIDER than its reserved zone (a capped zone, e.g.
            // a very wide panel on a small output) the panel has finer pixel
            // granularity than the zone, and updating every tick lets it track
            // its own cadence instead of stair-stepping at the coarser zone rate.
            let factor = slide.visibility.factor();
            slide.cached_factor = factor;
            let ez = slide.ez_for_factor(factor);
            if slide.last_applied_ez != Some(ez) {
                slide.last_applied_ez = Some(ez);
                any_change = true;
            }
        }

        if !any_change {
            return;
        }

        // Collect the outputs hosting animating slide surfaces.
        let mut outputs_to_arrange: Vec<Output> = Vec::new();
        for slide in &self.layer_slides {
            if !slide.visibility.is_animating() {
                continue;
            }
            for output in self.outputs() {
                if outputs_to_arrange.contains(output) {
                    continue;
                }
                let map = layer_map_for_output(output);
                if map
                    .layers()
                    .any(|l| l.wl_surface().id() == slide.surface_id)
                {
                    outputs_to_arrange.push(output.clone());
                }
            }
        }

        // Mark floating layouts as slide-active BEFORE arrange, so any
        // recalculate triggered by zone changes skips configure sends.
        self.set_slide_active(true);

        // Write the animated zones and re-arrange so all layer surfaces
        // reposition, then relayout only the affected outputs' workspaces.
        for output in &outputs_to_arrange {
            self.override_slide_exclusive_zones(output);
            layer_map_for_output(output).arrange();
        }
        for output in &outputs_to_arrange {
            self.workspaces_mut().recalculate_output(output);
        }
    }

    /// Set slide_active on all floating and tiling layouts (sticky + per-workspace).
    fn set_slide_active(&mut self, active: bool) {
        tracing::debug!(active, "[SLIDE] set_slide_active");
        for set in self.workspaces_mut().sets.values_mut() {
            set.sticky_layer.slide_active = active;
            for workspace in &mut set.workspaces {
                workspace.floating_layer.slide_active = active;
                workspace.tiling_layer.slide_active = active;
            }
        }
    }

    /// Propagate the current slide crossfade fraction (1.0 = transition just
    /// started, 0.0 = settled) to all floating layouts.
    fn set_slide_fade(&mut self, fade: f32) {
        for set in self.workspaces_mut().sets.values_mut() {
            set.sticky_layer.slide_fade = fade;
            for workspace in &mut set.workspaces {
                workspace.floating_layer.slide_fade = fade;
            }
        }
    }

    /// Mirror the current diagnostic slide epoch + start instant into every
    /// floating layout so the render path can stamp `[SLIDE_*]` logs/snapshots.
    /// Flush withheld slide-start configures across all floating layouts (see
    /// `FloatingLayout::flush_deferred_slide_configures`). Called every slide
    /// tick with `force_all=false` (sends each window's configure once its
    /// snapshot is captured) and once at settle with `force_all=true`.
    fn flush_deferred_slide_configures(&mut self, force_all: bool) {
        for set in self.workspaces_mut().sets.values_mut() {
            set.sticky_layer.flush_deferred_slide_configures(force_all);
            for workspace in &mut set.workspaces {
                workspace
                    .floating_layer
                    .flush_deferred_slide_configures(force_all);
            }
        }
    }

    /// True while any floating layout holds a slide snapshot mid-crossfade. A
    /// crossfade can outlive the slide *motion* (the client may not commit its
    /// reflowed buffer until after the slide settles), so the redraw schedulers
    /// (`animations_going` / `animating_outputs`) consult this to keep rendering
    /// until the fade finishes — otherwise it freezes mid-dissolve (a blink).
    pub fn any_slide_fade_in_flight(&self) -> bool {
        self.workspaces().sets.values().any(|set| {
            set.sticky_layer.has_slide_fade_in_flight()
                || set
                    .workspaces
                    .iter()
                    .any(|w| w.floating_layer.has_slide_fade_in_flight())
        })
    }

    /// One-shot layout pass at the start (or reversal) of a layer slide:
    /// arrange the affected outputs at the slide's TERMINAL zone and send
    /// every floating window a single configure at its final size. The
    /// animation afterwards only moves visual bounds — clients render their
    /// final buffer once, and the render path crossfades the old content out
    /// over it, locked to the slide's motion. No further configures are sent
    /// until (at most) a no-op one when the slide settles.
    fn begin_slide_layout(&mut self, surface_id: &ObjectId) {
        use smithay::wayland::shell::wlr_layer::ExclusiveZone;

        let Some(slide) = self
            .layer_slides
            .iter()
            .find(|s| s.surface_id == *surface_id)
        else {
            return;
        };
        let terminal_ez = match slide.visibility {
            layer_slide::SlideVisibility::SlidingIn { .. }
            | layer_slide::SlideVisibility::Visible => slide.exclusive_zone.max(0),
            layer_slide::SlideVisibility::SlidingOut { .. }
            | layer_slide::SlideVisibility::Hidden => 0,
        };
        let initial_fade = slide.visibility.remaining_fraction();
        let duration_ms = slide
            .visibility
            .duration()
            .map_or(0, |d| d.as_millis() as u32);
        let applied_ez = slide.ez_for_factor(slide.cached_factor);

        let outputs: Vec<Output> = self
            .outputs()
            .filter(|o| {
                layer_map_for_output(o)
                    .layers()
                    .any(|l| l.wl_surface().id() == *surface_id)
            })
            .cloned()
            .collect();
        if outputs.is_empty() {
            return;
        }

        // Neighbours that asked to glide get one configure, not one per frame:
        // a growing one from the terminal arrange below, a shrinking one when
        // the slide ends. The event goes first so it precedes that configure.
        let held_ez = self.slide_hold_ez.unwrap_or(applied_ez);
        let grow = terminal_ez < held_ez;
        let neighbours = self.slide_neighbours(&outputs, surface_id);
        for (output, layer) in &neighbours {
            let Some(from) = layer_map_for_output(output)
                .layer_geometry(layer)
                .map(|g| g.size)
            else {
                continue;
            };
            let to = Size::from((from.w + held_ez - terminal_ez, from.h));
            layer_size_transition::send_started(layer.wl_surface(), from, to, duration_ms);
            layer_map_for_output(output).hold_size(layer, !grow);
        }

        // Final-layout pass with configures enabled. Written directly (not via
        // the reconcile helper, which would substitute the animated value).
        self.set_slide_active(false);
        for output in &outputs {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if layer.wl_surface().id() == *surface_id {
                    with_states(layer.wl_surface(), |states| {
                        let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                        cached.current().exclusive_zone =
                            ExclusiveZone::Exclusive(terminal_ez as u32);
                    });
                }
            }
            drop(map);
            layer_map_for_output(output).arrange();
        }
        // Only floating layouts take part: tiled windows keep the existing
        // crop-and-configure-at-end flow (their buffers must keep covering the
        // animated slots). Every window that got a final-size configure is
        // armed for an old-content snapshot on the next render frame.
        for (output, set) in self.workspaces_mut().sets.iter_mut() {
            if !outputs.contains(output) {
                continue;
            }
            // defer_configures=true: withhold the final-size configure until the
            // old content is snapshotted, so a fast client can't reflow ahead of
            // the capture (the slide-start snapshot race).
            let resized = set.sticky_layer.recalculate_collect_resized(true);
            set.sticky_layer.arm_slide_snapshots(resized);
            for workspace in &mut set.workspaces {
                let resized = workspace.floating_layer.recalculate_collect_resized(true);
                workspace.floating_layer.arm_slide_snapshots(resized);
            }
        }

        // Back to the animated state for visuals: re-apply the interpolated
        // zone immediately so no frame renders the final layout early.
        for (output, layer) in &neighbours {
            layer_map_for_output(output).hold_size(layer, true);
            self.slide_held.insert(layer.wl_surface().id());
        }
        if !neighbours.is_empty() {
            self.slide_hold_ez = Some(if grow { terminal_ez } else { held_ez });
        }

        self.set_slide_active(true);
        self.set_slide_fade(initial_fade);
        for slide in &mut self.layer_slides {
            if slide.surface_id == *surface_id {
                slide.last_applied_ez = None;
            }
        }
        self.apply_slide_exclusive_zones();
    }

    /// Layers beside the sliding panel whose width follows its zone and whose
    /// client asked to be told about that once.
    fn slide_neighbours(
        &self,
        outputs: &[Output],
        panel: &ObjectId,
    ) -> Vec<(Output, LayerSurface)> {
        use smithay::wayland::shell::wlr_layer::ExclusiveZone;
        let mut found = Vec::new();
        for output in outputs {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                let state = layer.cached_state();
                let spans =
                    state.anchor.contains(Anchor::LEFT) && state.anchor.contains(Anchor::RIGHT);
                if layer.wl_surface().id() == *panel
                    || !spans
                    || state.exclusive_zone == ExclusiveZone::DontCare
                    || !layer_size_transition::wants_size_transitions(layer.wl_surface())
                {
                    continue;
                }
                found.push((output.clone(), layer.clone()));
            }
        }
        found
    }

    /// Let every held neighbour be arranged again, returning them.
    fn release_slide_holds(&mut self, outputs: &[Output]) -> Vec<(Output, LayerSurface)> {
        let mut released = Vec::new();
        for output in outputs {
            let mut map = layer_map_for_output(output);
            let held: Vec<LayerSurface> = map
                .layers()
                .filter(|l| self.slide_held.contains(&l.wl_surface().id()))
                .cloned()
                .collect();
            for layer in held {
                map.hold_size(&layer, false);
                released.push((output.clone(), layer));
            }
        }
        self.slide_held.clear();
        self.slide_hold_ez = None;
        released
    }

    /// Check if any floating/tiling layer still has slide_active set.
    fn is_slide_active(&self) -> bool {
        self.workspaces()
            .sets
            .values()
            .any(|set| set.sticky_layer.slide_active)
    }

    /// Whether a surface is registered for compositor-driven auto-hide.
    pub fn is_auto_hide_surface(&self, surface: &WlSurface) -> bool {
        self.auto_hide_surfaces
            .iter()
            .any(|s| s.surface == *surface)
    }

    /// Re-evaluate auto-hide state for all outputs. Call after any
    /// maximize/fullscreen/un-maximize/un-fullscreen transition.
    pub fn refresh_auto_hide(&mut self) {
        if self.auto_hide_surfaces.is_empty() {
            return;
        }
        let outputs: Vec<Output> = self.outputs().cloned().collect();
        for output in outputs {
            self.update_auto_hide_for_output(&output);
        }
    }

    pub fn set_overview_mode(
        &mut self,
        enabled: Option<Trigger>,
        evlh: LoopHandle<'static, crate::state::State>,
    ) {
        if let Some(trigger) = enabled {
            if !matches!(
                self.overview_mode,
                OverviewMode::Started(_, _) | OverviewMode::Active(_)
            ) {
                if matches!(trigger, Trigger::KeyboardSwap(_, _)) {
                    self.swap_indicator = Some(SwapIndicator::new(evlh, self.theme.clone()));
                }
                let now = Instant::now();
                let start = match self.overview_mode {
                    OverviewMode::Ended(_, end) => {
                        turned_around(end, self.theme.motion.animation, now)
                    }
                    _ => now,
                };
                self.overview_mode = OverviewMode::Started(trigger, start);
            }
        } else if matches!(
            self.overview_mode,
            OverviewMode::Started(_, _) | OverviewMode::Active(_)
        ) {
            let now = Instant::now();
            let end = match self.overview_mode {
                OverviewMode::Started(_, start) => {
                    turned_around(start, self.theme.motion.animation, now)
                }
                _ => now,
            };
            let trigger = self.overview_mode.active_trigger().cloned();
            self.overview_mode = OverviewMode::Ended(trigger, end);
        }
    }

    pub fn overview_mode(&self) -> (OverviewMode, Option<SwapIndicator>) {
        if let OverviewMode::Started(trigger, timestamp) = &self.overview_mode
            && Instant::now().duration_since(*timestamp) > self.theme.motion.animation
        {
            return (
                OverviewMode::Active(trigger.clone()),
                self.swap_indicator.clone(),
            );
        }
        if let OverviewMode::Ended(_, timestamp) = &self.overview_mode
            && Instant::now().duration_since(*timestamp) > self.theme.motion.animation
        {
            return (OverviewMode::None, None);
        }

        (self.overview_mode.clone(), self.swap_indicator.clone())
    }

    // Client-hidden surface methods (layer_surface_visibility protocol)

    /// Get the set of explicitly hidden surface IDs
    pub fn hidden_surfaces(&self) -> &std::collections::HashSet<ObjectId> {
        &self.hidden_surfaces
    }

    /// Set a surface's show/hide transition (via layer_surface_visibility protocol).
    /// Surfaces that never call this fall back to the anchor-based heuristic.
    fn layer_style(&self, surface_id: &ObjectId) -> layer_open::Style {
        use crate::wayland::protocols::layer_surface_visibility::LayerTransition;
        match self.layer_transitions.get(surface_id) {
            Some(LayerTransition::FluidReveal) => layer_open::Style::FluidReveal,
            Some(LayerTransition::Role(role)) => {
                layer_open::Style::for_role(*role, &self.theme.motion)
            }
            _ => layer_open::Style::FadeRise,
        }
    }

    pub fn set_surface_transition(
        &mut self,
        surface_id: ObjectId,
        transition: crate::wayland::protocols::layer_surface_visibility::LayerTransition,
    ) {
        tracing::debug!(?surface_id, ?transition, "set_surface_transition");
        self.layer_transitions
            .insert(surface_id.clone(), transition);
        // A client names its role once its first buffer is up, so the entrance that buffer
        // started is restarted in the role's motion, on the same clock.
        let style = self.layer_style(&surface_id);
        if let Some(open) = self
            .layer_opens
            .iter_mut()
            .find(|o| o.surface_id == surface_id)
            && open.start.elapsed() < Duration::from_millis(100)
            && open.style() != style
        {
            open.restyle(style);
        }
    }

    /// Set a surface's hidden state (via layer_surface_visibility protocol)
    /// Hide a surface at once, with no animation.
    ///
    /// For the case a compositor cannot recognise on its own: a surface hidden
    /// before it was ever shown. There is nothing drawn to animate away, and
    /// playing the transition anyway makes the surface appear for the length of
    /// it purely in order to disappear — which is what the shell's chat input and
    /// voice orb did on every restart, both mapped `start_hidden`.
    ///
    /// Reached ONLY from `set_hidden_immediately`. Inferring it instead — from
    /// whether the surface had ever been on screen — also caught the dock's hover
    /// previews, which map hidden and are shown a moment later and depend on the
    /// close still being in flight when that happens. Two clients, the same
    /// request, opposite wants: only they can say which.
    pub fn set_surface_hidden_without_animating(&mut self, surface_id: ObjectId) {
        if self.hidden_surfaces.contains(&surface_id) {
            return;
        }
        // Everything in flight for this surface is abandoned rather than allowed
        // to finish: it is not going to be seen either way.
        self.remove_layer_open(&surface_id);
        self.pending_layer_opens.remove(&surface_id);
        self.pending_layer_fade_in.remove(&surface_id);
        self.layer_fade_in.remove(&surface_id);
        self.layer_closes.retain(|c| c.surface_id != surface_id);
        self.layer_slides.retain(|s| s.surface_id != surface_id);
        self.hidden_surfaces.insert(surface_id);
    }

    pub fn set_surface_hidden(&mut self, surface_id: ObjectId, hidden: bool) {
        use crate::wayland::protocols::layer_surface_visibility::LayerTransition;
        // Snapshot the theme's motion tokens once; the open/close animations
        // capture this so their sampling needs no theme handle.
        let motion = self.theme.motion;
        // Decide whether to slide or fade. A surface that explicitly requested
        // `Fade` never slides (even if edge-anchored); otherwise fall back to
        // the anchor-based heuristic.
        let slide_edge = match self.layer_transitions.get(&surface_id) {
            Some(
                LayerTransition::Fade | LayerTransition::FluidReveal | LayerTransition::Role(_),
            ) => None,
            _ => self.detect_layer_slide_edge(&surface_id),
        };

        // Which of the non-sliding motions this surface asked for. Everything
        // below drives the same render path; the style only says how far, how
        // long, and on what curve.
        let style = self.layer_style(&surface_id);
        // A Kit motion takes over from the pose reached; FadeRise back-dates its clock below.
        let kit = matches!(style, layer_open::Style::Kit(_));
        let kit_close_from = (hidden && kit)
            .then(|| {
                self.layer_opens
                    .iter()
                    .find(|o| o.surface_id == surface_id)
                    .map(|o| o.moving())
                    .or_else(|| {
                        self.pending_layer_opens
                            .contains_key(&surface_id)
                            .then_some(layer_open::Moving::still(layer_open::Pose {
                                alpha: 0.0,
                                ..layer_open::Pose::REST
                            }))
                    })
            })
            .flatten();
        let kit_open_from = (!hidden && kit)
            .then(|| {
                self.layer_closes
                    .iter()
                    .find(|c| c.surface_id == surface_id)
                    .map(|c| c.moving())
            })
            .flatten();

        // Hiding cancels any in-flight OPEN (entrance) animation. For a fade+rise
        // surface we first capture how "open" it currently is, so the close can start
        // from there (a seamless reverse) instead of snapping to full-open and
        // popping. `close_backdate_ms` is how far to back-date the LayerClose:
        //   - mid-open at linear progress p → (1 - p) · motion.layer_open (symmetry)
        //   - never shown (still pending first commit) → motion.layer_open (already hidden)
        //   - fully open / resting → 0 (full close from the top)
        let close_backdate_ms: u64 = if hidden {
            let backdate =
                if let Some(o) = self.layer_opens.iter().find(|o| o.surface_id == surface_id) {
                    let p = (o.elapsed().as_secs_f32() / motion.layer_open.as_secs_f32())
                        .clamp(0.0, 1.0);
                    ((1.0 - p) * motion.layer_open.as_millis() as f32) as u64
                } else if self.pending_layer_opens.contains_key(&surface_id) {
                    motion.layer_open.as_millis() as u64
                } else {
                    0
                };
            self.remove_layer_open(&surface_id);
            backdate
        } else {
            0
        };

        if let Some((edge, width, exclusive_zone)) = slide_edge {
            // Use slide animation for side-anchored panels
            if hidden {
                let was_fading_in = self.layer_fade_in.remove(&surface_id).is_some();
                let was_pending = self.pending_layer_fade_in.remove(&surface_id).is_some();
                tracing::debug!(
                    ?surface_id,
                    ?edge,
                    width,
                    exclusive_zone,
                    was_fading_in,
                    was_pending,
                    "set_surface_hidden(true): starting slide-out"
                );
                // Check if already sliding
                if let Some(existing) = self
                    .layer_slides
                    .iter_mut()
                    .find(|s| s.surface_id == surface_id)
                {
                    existing.visibility.start_hide(motion);
                } else {
                    let mut slide = layer_slide::LayerSlide::new(
                        surface_id.clone(),
                        edge,
                        width,
                        exclusive_zone,
                    );
                    slide.visibility.start_hide(motion);
                    self.layer_slides.push(slide);
                }
                // Configure all floating windows at their final size right
                // away; the animation only moves visual bounds from here.
                self.begin_slide_layout(&surface_id);
            } else {
                let was_hidden = self.hidden_surfaces.remove(&surface_id);
                let was_sliding_out = self.layer_slides.iter().any(|s| {
                    s.surface_id == surface_id
                        && matches!(
                            s.visibility,
                            layer_slide::SlideVisibility::SlidingOut { .. }
                                | layer_slide::SlideVisibility::Hidden
                        )
                });
                // A hide asked for before the surface mapped had no edge to
                // slide to and plays as a close. Showing must end that close,
                // or its end hides the surface again for good.
                let was_closing = self.layer_closes.iter().any(|c| c.surface_id == surface_id);
                self.layer_closes.retain(|c| c.surface_id != surface_id);
                tracing::debug!(
                    ?surface_id,
                    ?edge,
                    width,
                    exclusive_zone,
                    was_hidden,
                    was_sliding_out,
                    was_closing,
                    "set_surface_hidden(false): starting slide-in"
                );
                // Only start slide-in if the surface was actually hidden or sliding out
                if was_hidden || was_sliding_out || was_closing {
                    if let Some(existing) = self
                        .layer_slides
                        .iter_mut()
                        .find(|s| s.surface_id == surface_id)
                    {
                        existing.visibility.start_show(motion);
                    } else {
                        let mut slide = layer_slide::LayerSlide::new_hidden(
                            surface_id.clone(),
                            edge,
                            width,
                            exclusive_zone,
                        );
                        slide.visibility.start_show(motion);
                        self.layer_slides.push(slide);
                    }
                    // Configure all floating windows at their final size right
                    // away; the animation only moves visual bounds from here.
                    self.begin_slide_layout(&surface_id);
                }
            }
        } else {
            // Fade + rise: the DEFAULT animation for every surface that isn't
            // edge-sliding. Hiding plays the close (slide-DOWN + scale-DOWN +
            // fade-OUT); showing plays the open (slide-UP + scale-UP + fade-IN) —
            // the exact reverse, each from a single eased factor (see
            // `layer_open`). Alpha is funneled through `layer_open`/`layer_close`
            // (not the plain `layer_fade_in`/`layer_fade_out` timers) so it stays
            // perfectly synced with the translate + scale.
            if hidden {
                let was_fading_in = self.layer_fade_in.remove(&surface_id).is_some();
                let was_pending = self.pending_layer_fade_in.remove(&surface_id).is_some();
                // Any in-flight open was already folded into `close_backdate_ms`
                // and removed above via `remove_layer_open`.
                tracing::debug!(
                    ?surface_id,
                    was_fading_in,
                    was_pending,
                    "set_surface_hidden(true): starting close (slide-down) animation"
                );
                self.rise_surfaces.insert(surface_id.clone());
                self.layer_closes.retain(|c| c.surface_id != surface_id);
                self.layer_closes.push(match kit_close_from {
                    Some(from) => {
                        layer_open::LayerClose::styled_from(surface_id.clone(), motion, style, from)
                    }
                    None => layer_open::LayerClose::styled_backdated(
                        surface_id.clone(),
                        close_backdate_ms,
                        motion,
                        style,
                    ),
                });
            } else {
                let was_hidden = self.hidden_surfaces.remove(&surface_id);
                let was_fading_out = self.layer_fade_out.remove(&surface_id).is_some();
                // A close started by a just-superseded hide may still be in
                // flight; capture how far it got so we can reverse it instead of
                // letting it finish hiding the surface despite this show.
                let reversing_close = self
                    .layer_closes
                    .iter()
                    .find(|c| c.surface_id == surface_id)
                    .map(|c| {
                        (c.start.elapsed().as_secs_f32() / motion.layer_open.as_secs_f32())
                            .clamp(0.0, 1.0)
                    });
                self.rise_surfaces.insert(surface_id.clone());
                tracing::debug!(
                    ?surface_id,
                    was_hidden,
                    was_fading_out,
                    reversing_close = reversing_close.is_some(),
                    "set_surface_hidden(false): starting open (slide-up) animation"
                );
                if was_hidden {
                    if self.layer_opened_once.contains(&surface_id) {
                        // Already proved it renders content, so animate now.
                        // Waiting for a commit that may never come is what left
                        // a re-shown surface invisible for good.
                        self.layer_opens.retain(|o| o.surface_id != surface_id);
                        self.layer_opens.push(layer_open::LayerOpen::styled(
                            surface_id.clone(),
                            motion,
                            style,
                        ));
                    } else {
                        // First show: defer the rise-in until the surface commits
                        // real content (so neither content nor blur shows a stale
                        // or placeholder frame). Held at alpha 0 until then by
                        // `layer_fade_in_alphas`.
                        self.pending_layer_opens.insert(surface_id, Instant::now());
                    }
                } else if let Some(close_progress) = reversing_close {
                    // Reverse the in-flight close into an open. Back-date the open
                    // so its first frame matches the close's current alpha/scale/
                    // offset (the easing is point-symmetric about (0.5, 0.5)),
                    // then it rises the rest of the way — no jump.
                    let backdate =
                        ((1.0 - close_progress) * motion.layer_open.as_millis() as f32) as u64;
                    self.layer_closes.retain(|c| c.surface_id != surface_id);
                    self.layer_opens.retain(|o| o.surface_id != surface_id);
                    self.layer_opens.push(match kit_open_from {
                        Some(from) => layer_open::LayerOpen::styled_from(
                            surface_id.clone(),
                            motion,
                            style,
                            from,
                        ),
                        None => layer_open::LayerOpen::styled_backdated(
                            surface_id.clone(),
                            backdate,
                            motion,
                            style,
                        ),
                    });
                } else if was_fading_out {
                    // Legacy plain fade-out still in flight — rise in from scratch.
                    self.layer_opens.retain(|o| o.surface_id != surface_id);
                    self.layer_opens
                        .push(layer_open::LayerOpen::styled(surface_id, motion, style));
                }
            }
        }
    }

    /// Whether a layer surface fills its whole output (anchored to all four
    /// edges) — a full-screen backdrop / modal scrim. Scaling or rising such a
    /// surface about its centre only reveals gaps at the screen edges, so the
    /// open/close animations skip the scale + translate for it (keeping just the
    /// alpha fade), giving a clean fade-in with no "scale-in" wobble.
    fn is_full_output_layer(&self, surface_id: &ObjectId) -> bool {
        use smithay::wayland::shell::wlr_layer::Anchor;
        for output in self.outputs() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if layer.wl_surface().id() == *surface_id {
                    let anchor = with_states(layer.wl_surface(), |states| {
                        let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                        cached.current().anchor
                    });
                    return anchor.contains(Anchor::TOP)
                        && anchor.contains(Anchor::BOTTOM)
                        && anchor.contains(Anchor::LEFT)
                        && anchor.contains(Anchor::RIGHT);
                }
            }
        }
        false
    }

    /// Detect if a layer surface is anchored to a single lateral edge (Left or Right)
    /// and should use slide animation. Returns the edge and surface width if so.
    fn detect_layer_slide_edge(
        &self,
        surface_id: &ObjectId,
    ) -> Option<(layer_slide::SlideEdge, i32, i32)> {
        use smithay::wayland::shell::wlr_layer::{Anchor, ExclusiveZone};

        for output in self.outputs() {
            let map = layer_map_for_output(output);
            for layer in map.layers() {
                if layer.wl_surface().id() == *surface_id {
                    let (anchor, size, cached_ez) = with_states(layer.wl_surface(), |states| {
                        let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                        let current = cached.current();
                        (current.anchor, current.size, current.exclusive_zone)
                    });
                    // Prefer the client's recorded commit over cached state —
                    // the cache may hold a stale animation override (e.g. ~0
                    // after a completed slide-out), which would start the
                    // slide with no zone to animate.
                    let exclusive_zone = match self
                        .client_exclusive_zones
                        .get(surface_id)
                        .copied()
                        .unwrap_or(cached_ez)
                    {
                        ExclusiveZone::Exclusive(v) => v as i32,
                        _ => 0,
                    };
                    tracing::debug!(
                        ?surface_id,
                        ?anchor,
                        ?size,
                        exclusive_zone,
                        "detect_layer_slide_edge: found surface in layer map"
                    );
                    // Detect right-anchored panel: has RIGHT but not LEFT
                    // (typically RIGHT | TOP | BOTTOM for a full-height side panel)
                    if anchor.contains(Anchor::RIGHT) && !anchor.contains(Anchor::LEFT) {
                        let width = if size.w > 0 {
                            size.w
                        } else {
                            // Fallback to actual geometry
                            map.layer_geometry(layer).map(|g| g.size.w).unwrap_or(0)
                        };
                        if width > 0 {
                            return Some((layer_slide::SlideEdge::Right, width, exclusive_zone));
                        }
                    }
                    // Detect left-anchored panel: has LEFT but not RIGHT
                    if anchor.contains(Anchor::LEFT) && !anchor.contains(Anchor::RIGHT) {
                        let width = if size.w > 0 {
                            size.w
                        } else {
                            map.layer_geometry(layer).map(|g| g.size.w).unwrap_or(0)
                        };
                        if width > 0 {
                            return Some((layer_slide::SlideEdge::Left, width, exclusive_zone));
                        }
                    }
                    return None;
                }
            }
        }
        tracing::debug!(
            ?surface_id,
            "detect_layer_slide_edge: surface NOT found in any layer map"
        );
        None
    }

    /// Check if a surface is explicitly hidden
    pub fn is_surface_hidden(&self, surface_id: &ObjectId) -> bool {
        self.hidden_surfaces.contains(surface_id)
    }

    /// Put a layer surface in a workspace: shown only while it is on screen.
    pub fn assign_layer_realm(&mut self, surface_id: ObjectId, workspace: String) {
        tracing::debug!(
            ?surface_id,
            workspace,
            "layer surface assigned to a workspace"
        );
        self.layer_realms.insert(surface_id, workspace);
    }

    /// Forget a layer surface's workspace (it is being destroyed).
    pub fn remove_layer_realm(&mut self, surface_id: &ObjectId) {
        self.layer_realms.remove(surface_id);
    }

    /// Is this layer surface's workspace off screen? A machine-plane surface
    /// belongs to none and is never off screen.
    pub fn is_layer_off_realm(&self, surface_id: &ObjectId) -> bool {
        !crate::workspace_tag::visible_in(
            self.layer_realms.get(surface_id).map(String::as_str),
            Some(self.active_realm.as_str()),
        )
    }

    /// Whether `layer` is a sandboxed app's whose workspace is off screen: the edge it
    /// reserves is that workspace's alone, so it reserves nothing on the one shown.
    pub fn sandboxed_off_realm(&self, layer: &LayerSurface) -> bool {
        self.is_layer_off_realm(&layer.wl_surface().id())
            && layer
                .wl_surface()
                .client()
                .is_some_and(|client| crate::display_grants::sandboxed(&client))
    }

    /// The layer surfaces whose workspace is off screen right now.
    pub fn off_realm_layers(&self) -> std::collections::HashSet<ObjectId> {
        self.off_realm_layers_for(&self.active_realm)
    }

    /// The layer surfaces that do not belong in a picture of `realm`: the
    /// other workspaces' own, their wallpapers first of all. Machine-plane
    /// surfaces belong in every picture.
    pub fn off_realm_layers_for(&self, realm: &str) -> std::collections::HashSet<ObjectId> {
        self.layer_realms
            .iter()
            .filter(|(_, workspace)| workspace.as_str() != realm)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// The machine plane's wallpapers that `realm`'s own wallpaper covers on
    /// `output`: what keeps one ground to a picture.
    ///
    /// The session runs a wallpaper for the machine plane and every workspace
    /// runs its own. The machine's belongs to no workspace, so it is drawn in
    /// every realm, and nothing but the order the two mapped decides which is
    /// on top. See `workspace_tag::covered_machine_grounds`.
    pub fn covered_machine_backgrounds(
        &self,
        output: &Output,
        realm: &str,
    ) -> std::collections::HashSet<ObjectId> {
        let grounds = {
            let map = layer_map_for_output(output);
            map.layers()
                .filter(|layer| layer.layer() == Layer::Background)
                // A surface with nothing on it yet covers nothing.
                .filter(|layer| {
                    !self.layer_realms.contains_key(&layer.wl_surface().id())
                        || self.is_wallpaper_up(layer)
                })
                .map(|layer| {
                    let id = layer.wl_surface().id();
                    let ground = self.layer_realms.get(&id).map(String::as_str);
                    (id, ground)
                })
                .collect::<Vec<_>>()
        };
        crate::workspace_tag::covered_machine_grounds(grounds, realm)
    }

    /// The workspace a layer surface belongs to; none for the machine plane's.
    pub fn layer_realm(&self, surface_id: &ObjectId) -> Option<&str> {
        self.layer_realms.get(surface_id).map(String::as_str)
    }

    /// The machine plane's own wallpapers on `output`.
    pub fn machine_wallpapers(&self, output: &Output) -> Vec<ObjectId> {
        self.wallpapers_of(output, None)
    }

    fn wallpapers_of(&self, output: &Output, realm: Option<&str>) -> Vec<ObjectId> {
        layer_map_for_output(output)
            .layers()
            .filter(|layer| layer.layer() == Layer::Background)
            .map(|layer| layer.wl_surface().id())
            .filter(|id| self.layer_realms.get(id).map(String::as_str) == realm)
            .collect()
    }

    /// The wallpaper surfaces a ground still shows below its pictures.
    pub fn wallpapers_behind(
        &self,
        output: &Output,
        ground: &ground::View,
    ) -> std::collections::HashSet<ObjectId> {
        (ground.behind.iter())
            .flat_map(|realm| self.wallpapers_of(output, realm.as_deref()))
            .collect()
    }

    /// The id of the realm a desktop belongs to.
    pub fn realm_of_handle(&self, handle: &WorkspaceHandle) -> Option<&str> {
        self.realms
            .iter()
            .find(|(_, realm)| realm.space_for_handle(handle).is_some())
            .map(|(id, _)| id.as_str())
    }

    /// A layer surface the user can see and reach: not hidden by its client,
    /// and not one of a workspace that is off screen. What focus and input
    /// go by.
    pub fn is_layer_shown(&self, surface_id: &ObjectId) -> bool {
        !self.is_surface_hidden(surface_id) && !self.is_layer_off_realm(surface_id)
    }

    /// Whether a hidden layer surface is still animating out. It stays on screen until then,
    /// but the keyboard must leave it at the hide, or the keys typed meanwhile go to it.
    pub fn is_layer_hiding(&self, surface_id: &ObjectId) -> bool {
        self.is_layer_closing(surface_id)
            || self.layer_slides.iter().any(|s| {
                s.surface_id == *surface_id
                    && matches!(
                        s.visibility,
                        layer_slide::SlideVisibility::SlidingOut { .. }
                    )
            })
    }

    /// Whether a layer surface may hold the keyboard: shown and not on its way out.
    pub fn is_layer_focusable(&self, surface_id: &ObjectId) -> bool {
        self.is_layer_shown(surface_id)
            && !self.is_layer_hiding(surface_id)
            && !self.given_up_overlays.contains(surface_id)
    }

    /// Check if a layer surface was created without a specific output
    pub fn is_output_agnostic_layer(&self, surface_id: &ObjectId) -> bool {
        self.output_agnostic_layers.contains(surface_id)
    }

    /// The output an output-agnostic layer surface maps and shows on.
    pub fn agnostic_layer_output(&self, surface_id: &ObjectId, seat: &Seat<State>) -> Output {
        let follows = if self.focus_following_layers.contains(surface_id) {
            LayerFollows::Focus
        } else if self.pointer_following_layers.contains(surface_id) {
            LayerFollows::Pointer
        } else {
            LayerFollows::Active
        };
        let output = agnostic_layer_output(
            follows,
            seat.get_pointer()
                .map(|pointer| pointer.current_location().as_global()),
            seat.window_output().or_else(|| seat.focused_output()),
            self.outputs(),
            seat.active_output(),
        );
        let takes_keyboard = self.outputs().any(|output| {
            layer_map_for_output(output).layers().any(|layer| {
                layer.wl_surface().id() == *surface_id
                    && layer.cached_state().keyboard_interactivity != KeyboardInteractivity::None
            })
        });
        let client = self.outputs().find_map(|output| {
            layer_map_for_output(output)
                .layers()
                .find(|layer| layer.wl_surface().id() == *surface_id)
                .and_then(|layer| layer.wl_surface().client())
        });
        let output = match self.launcher_layer_output(client.as_ref(), takes_keyboard, seat) {
            Some(output) => output,
            None => self.keep_off_game(output, seat, takes_keyboard),
        };
        layer_screen(output.clone(), self.outputs()).unwrap_or(output)
    }

    /// Where the launcher's own surface taking the keyboard, as quick access, opens: the
    /// screen Super goes to it on. Placed by the pointer, it opened on a desktop beside Play.
    fn launcher_layer_output(
        &self,
        client: Option<&Client>,
        takes_keyboard: bool,
        seat: &Seat<State>,
    ) -> Option<Output> {
        let launcher = crate::dbus::game_mode::Launcher::of(self, &self.game_mode);
        if !takes_keyboard || !client.is_some_and(|client| launcher.is(client)) {
            return None;
        }
        launcher_screen(&seat.focused_or_active_output(), self.outputs(), |output| {
            self.game_mode_has_launcher_key(output)
        })
    }

    /// [`keep_off_game`] for `seat`'s focus.
    fn keep_off_game(&self, chosen: Output, seat: &Seat<State>, takes_keyboard: bool) -> Output {
        keep_off_game(
            chosen,
            seat.focused_output().or_else(|| seat.window_output()),
            takes_keyboard,
            |output| self.game_mode_on_screen(output),
        )
    }

    /// Remove a surface from hidden tracking (called when surface is destroyed)
    pub fn remove_hidden_surface(&mut self, surface_id: &ObjectId) {
        self.hidden_surfaces.remove(surface_id);
        self.layer_transitions.remove(surface_id);
    }

    /// Record the exclusive zone a layer surface's client last committed,
    /// before any compositor override is applied for animations.
    pub fn record_client_exclusive_zone(
        &mut self,
        surface_id: ObjectId,
        zone: smithay::wayland::shell::wlr_layer::ExclusiveZone,
    ) {
        self.client_exclusive_zones.insert(surface_id, zone);
    }

    /// Forget a destroyed layer surface's recorded exclusive zone.
    pub fn remove_client_exclusive_zone(&mut self, surface_id: &ObjectId) {
        self.client_exclusive_zones.remove(surface_id);
    }

    // Layer fade-in methods

    /// Get the map of layer surfaces currently fading in with their alpha values (read-only).
    pub fn layer_fade_in_alphas(&self) -> std::collections::HashMap<ObjectId, f32> {
        let now = Instant::now();
        let mut result: std::collections::HashMap<ObjectId, f32> = self
            .layer_fade_in
            .iter()
            .filter_map(|(surface_id, start)| {
                let elapsed = now.saturating_duration_since(*start);
                let progress = (elapsed.as_secs_f32()
                    / self.theme.motion.layer_fade_in.as_secs_f32())
                .clamp(0.0, 1.0);
                if progress >= 1.0 {
                    None
                } else {
                    // Ease-out cubic
                    let eased = 1.0 - (1.0 - progress).powi(3);
                    Some((surface_id.clone(), eased))
                }
            })
            .collect();
        // Surfaces waiting for a buffer commit before their fade-in starts
        // are held at alpha=0 so neither content nor blur is visible yet.
        for surface_id in self.pending_layer_fade_in.keys() {
            result.entry(surface_id.clone()).or_insert(0.0);
        }
        // Open animations drive their alpha (0→1) from the SAME single eased
        // factor as their translate/scale. We funnel it through this map so
        // order.rs applies it to BOTH the surface alpha and the blur alpha — they
        // fade in perfectly synced with the slide-up + scale. (We suppressed the
        // plain layer_fade_in for these surfaces, so there is no double-fade.)
        for open in &self.layer_opens {
            result.insert(open.surface_id.clone(), open.alpha());
        }
        // Surfaces still waiting for their first buffer commit are held at 0.
        for surface_id in self.pending_layer_opens.keys() {
            result.entry(surface_id.clone()).or_insert(0.0);
        }
        result
    }

    // -----------------------------------------------------------------------
    // Compositor-owned ext-session-lock fades (desktop <-> lock cover)
    // -----------------------------------------------------------------------

    /// Called from the render path while locked, hence `&self` + interior `Mutex`.
    pub fn set_unlock_snapshot(
        &self,
        output: &Output,
        snapshot: crate::backend::render::UnlockSnapshot,
    ) {
        self.unlock_snapshot
            .lock()
            .unwrap()
            .insert(output.clone(), snapshot);
    }

    /// Run `f` with the current unlock snapshot for `output`, if one exists.
    pub fn with_unlock_snapshot<T>(
        &self,
        output: &Output,
        f: impl FnOnce(&crate::backend::render::UnlockSnapshot) -> T,
    ) -> Option<T> {
        self.unlock_snapshot.lock().unwrap().get(output).map(f)
    }

    /// Begin the unlock fade-out, only if a snapshot exists (else an instant reveal).
    pub fn start_unlock_fade(&mut self) {
        if !self.unlock_snapshot.lock().unwrap().is_empty() {
            self.unlock_fade = Some(Instant::now());
        }
    }

    /// Alpha for the unlock fade overlay (the captured lock image), 1.0 → 0.0
    pub fn unlock_fade_alpha(&self) -> Option<f32> {
        let start = self.unlock_fade?;
        let progress =
            (start.elapsed().as_secs_f32() / UNLOCK_FADE_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        if progress >= 1.0 {
            None
        } else {
            Some(1.0 - progress.powi(3))
        }
    }

    /// Whether an unlock fade is running (drives `animations_going`).
    pub fn any_unlock_fade_in_flight(&self) -> bool {
        self.unlock_fade.is_some()
    }

    /// Drop the unlock fade + all captured lock snapshots (their `GlesTexture`s).
    pub fn clear_unlock_fade(&mut self) {
        self.unlock_fade = None;
        self.unlock_snapshot.lock().unwrap().clear();
    }

    /// End the fade and free the snapshot textures (else one leaks per lock cycle).
    fn cleanup_unlock_fade(&mut self) {
        if let Some(start) = self.unlock_fade
            && start.elapsed() >= UNLOCK_FADE_DURATION
        {
            self.clear_unlock_fade();
        }
    }

    /// Begin the lock fade-in on the cover's first buffer.
    pub fn note_lock_surface_first_buffer(&mut self, surface: &WlSurface) -> bool {
        if self.lock_fade_in_started {
            return false;
        }
        let Some(session_lock) = self.session_lock.as_ref() else {
            return false;
        };
        let is_lock_surface = session_lock
            .surfaces
            .values()
            .any(|s| s.wl_surface() == surface);
        if !is_lock_surface {
            return false;
        }
        let ready = smithay::backend::renderer::utils::with_renderer_surface_state(surface, |st| {
            st.buffer().is_some()
        })
        .unwrap_or(false);
        if !ready {
            return false;
        }
        self.lock_fade_in = Some(Instant::now());
        self.lock_fade_in_started = true;
        true
    }

    /// Alpha for the lock fade-in overlay (the live lock cover), 0.0 → 1.0
    pub fn lock_fade_in_alpha(&self) -> Option<f32> {
        let start = self.lock_fade_in?;
        let progress =
            (start.elapsed().as_secs_f32() / LOCK_FADE_IN_DURATION.as_secs_f32()).clamp(0.0, 1.0);
        if progress >= 1.0 {
            None
        } else {
            Some(1.0 - (1.0 - progress).powi(3))
        }
    }

    /// Whether a lock fade-in is running (drives `animations_going`).
    pub fn any_lock_fade_in_in_flight(&self) -> bool {
        self.lock_fade_in.is_some()
    }

    /// Reset on lock()/unlock() so the next lock re-fades and no timer leaks.
    pub fn clear_lock_fade_in(&mut self) {
        self.lock_fade_in = None;
        self.lock_fade_in_started = false;
    }

    /// While locked: no output shows the desktop any more, with a lock screen or without.
    pub fn cover_locked_outputs(&mut self) {
        if let Some(session_lock) = self.session_lock.as_mut() {
            session_lock.opening.clear();
        }
    }

    /// Null the timer once opaque (keeping `started`) so order.rs resumes its
    /// lock-only path.
    fn cleanup_lock_fade_in(&mut self) {
        if let Some(start) = self.lock_fade_in
            && start.elapsed() >= LOCK_FADE_IN_DURATION
        {
            self.lock_fade_in = None;
            self.cover_locked_outputs();
        }
    }

    /// Whether any layer surface is mapped but not yet visible (alpha 0 pending its first
    /// buffer, or mid fade-in). Hidden surfaces are excluded: a start-hidden overlay never
    /// commits a buffer and would keep this permanently true.
    /// Fade-to-black progress for a pending reboot/poweroff, 0.0..=1.0, or `None` when
    /// no shutdown is in flight.
    pub fn shutdown_fade_alpha(&self) -> Option<f32> {
        self.shutdown_fade.map(|start| {
            (start.elapsed().as_secs_f32() / SHUTDOWN_FADE.as_secs_f32()).clamp(0.0, 1.0)
        })
    }

    /// Take a hold on revealing the session (`cosmic_session_hold_v1`).
    ///
    /// The client's `timeout_ms` is its own estimate of how long it needs. It
    /// is recorded for diagnostics only — the cap the compositor applies is its
    /// own, so a client cannot keep the previous session's frame up by asking
    /// for a large number.
    pub fn take_handoff_hold(&mut self, timeout_ms: u32) {
        self.handoff_holds = self.handoff_holds.saturating_add(1);
        self.handoff_hold_seen = true;
        tracing::debug!(
            target: "handoff",
            holds = self.handoff_holds,
            client_timeout_ms = timeout_ms,
            "session hold taken"
        );
    }

    /// Release a hold, whether the client asked or simply went away.
    pub fn release_handoff_hold(&mut self) {
        self.handoff_holds = self.handoff_holds.saturating_sub(1);
        tracing::debug!(target: "handoff", holds = self.handoff_holds, "session hold released");
    }

    /// Whether the handoff cross-fade should keep waiting.
    ///
    /// Two reasons to wait, and the second is the awkward one: a client that
    /// means to claim a hold does not exist yet when the compositor first wants
    /// to fade — the session's units have not been started. So until the grace
    /// has elapsed we wait to see whether anyone claims at all. The moment one
    /// client has, that question is answered and only real holds matter, which
    /// is what keeps the grace off the critical path for a user whose first-run
    /// app claims and immediately releases because it has nothing to show.
    pub fn handoff_hold_active(&self, grace_expired: bool) -> bool {
        self.handoff_holds > 0 || (!self.handoff_hold_seen && !grace_expired)
    }

    /// Whether an opaque wallpaper is up on `output`: a Background-layer surface that
    /// has committed its first buffer and finished its own fade-in.
    ///
    /// This is what the session-handoff cross-fade waits for. Panels, docks and the
    /// rest animate in over the wallpaper afterwards — waiting for them too means
    /// waiting for a moment when nothing is animating, which a staggered cold start
    /// never reaches.
    pub fn background_layer_ready(&self, output: &Output) -> bool {
        layer_map_for_output(output)
            .layers()
            .filter(|l| l.layer() == Layer::Background)
            .filter(|l| !self.is_layer_off_realm(&l.wl_surface().id()))
            .any(|l| self.is_wallpaper_up(l))
    }

    /// Whether this Background layer has a picture and is done fading in.
    fn is_wallpaper_up(&self, layer: &LayerSurface) -> bool {
        let id = layer.wl_surface().id();
        !self.pending_layer_fade_in.contains_key(&id)
            && !self.pending_layer_opens.contains_key(&id)
            && !self.layer_fade_in.contains_key(&id)
            && !self
                .layer_opens
                .iter()
                .any(|o| o.surface_id == id && o.is_animating())
            && smithay::backend::renderer::utils::with_renderer_surface_state(
                layer.wl_surface(),
                |state| state.buffer().is_some(),
            )
            .unwrap_or(false)
    }

    /// `output` under `realm`'s desktop, as a ground sees it.
    fn screen(&self, output: &Output, realm: &str) -> ground::Screen {
        let own = layer_map_for_output(output)
            .layers()
            .filter(|l| l.layer() == Layer::Background)
            .filter(|l| (self.layer_realms.get(&l.wl_surface().id())).is_some_and(|of| of == realm))
            .any(|l| self.is_wallpaper_up(l));
        ground::Screen {
            output: output.clone(),
            realm: realm.to_string(),
            size: ground::pixels(output),
            own,
        }
    }

    /// Every output with the realm it shows.
    fn screens(&self) -> Vec<ground::Screen> {
        self.outputs()
            .map(|output| {
                let realm = self.stream_realm(output).unwrap_or(&self.active_realm);
                self.screen(output, realm)
            })
            .collect()
    }

    /// Bring what stands in for a wallpaper up to date; the outputs to redraw.
    /// `cut` where the whole desktop changes at once and nothing should fade.
    pub fn tend_grounds(&mut self, cut: bool) -> Vec<Output> {
        let screens = self.screens();
        let changed = self.grounds.tend(&screens, cut, Instant::now());
        let own = (screens.iter())
            .filter(|screen| self.stream_realm(&screen.output).is_none())
            .map(|screen| screen.size)
            .collect::<Vec<_>>();
        self.grounds.remember(&self.active_realm, own.into_iter());
        changed
    }

    /// Whether a switch to `realm` waits for its wallpaper to be read.
    pub fn expect_ground(&mut self, realm: &str) -> bool {
        if self.active_realm == realm {
            return self.grounds.expect(realm, &[]);
        }
        let outputs = self.outputs().cloned().collect::<Vec<_>>();
        let bare = (outputs.iter())
            .filter(|output| self.stream_realm(output).is_none())
            .map(|output| self.screen(output, realm))
            .filter(|screen| !screen.own)
            .map(|screen| screen.size)
            .collect::<Vec<_>>();
        self.grounds.expect(realm, &bare)
    }

    /// What stands under `realm`'s desktop in a picture of it on `output`.
    pub fn ground_view(&self, output: &Output, realm: &str) -> ground::View {
        let shown = self.stream_realm(output).unwrap_or(&self.active_realm);
        self.grounds
            .view(&self.screen(output, realm), shown, Instant::now())
    }

    /// Whose wallpaper `surface` is, where that is on screen: what
    /// [`Self::wallpaper_lost`] needs once the surface is gone.
    pub fn wallpaper_in_view(&self, surface: &ObjectId) -> Vec<ground::Screen> {
        let Some(realm) = self.layer_realms.get(surface) else {
            return Vec::new();
        };
        let shows = |output: &&Output| {
            layer_map_for_output(output).layers().any(|l| {
                l.wl_surface().id() == *surface
                    && l.layer() == Layer::Background
                    && self.is_wallpaper_up(l)
            })
        };
        self.outputs()
            .filter(shows)
            .filter(|output| {
                let shown = self.stream_realm(output).unwrap_or(&self.active_realm);
                shown == realm
                    || self.ground_view(output, shown).behind.as_ref() == Some(&Some(realm.clone()))
            })
            .map(|output| self.screen(output, realm))
            .collect()
    }

    /// A wallpaper in view is gone; its picture stays until the next is up.
    pub fn wallpaper_lost(&mut self, screens: &[ground::Screen]) {
        for screen in screens {
            self.grounds
                .surface_lost(&screen.output, &screen.realm, screen.size);
        }
        if !screens.is_empty() {
            self.tend_grounds(false);
        }
    }

    /// Whether the desktop on `output` has a wallpaper without a gap: its own,
    /// or a picture standing in.
    pub fn has_wallpaper(&self, output: &Output) -> bool {
        let realm = self.stream_realm(output).unwrap_or(&self.active_realm);
        self.screen(output, realm).own || self.grounds.covers(output)
    }

    /// Whether the session should stay behind the last one's frame: the
    /// wallpaper of the workspace it opens on is on its way.
    pub fn awaiting_ground(&self, output: &Output) -> bool {
        let realm = self.stream_realm(output).unwrap_or(&self.active_realm);
        let screen = self.screen(output, realm);
        !screen.own
            && !self.grounds.stands(output, realm)
            && self.grounds.may_come(realm, screen.size, Instant::now())
    }

    /// Per-bucket counts of what `layer_fade_in_active` is waiting on. Diagnostic
    /// only — a single stuck `pending_*` surface looks very different from the
    /// staggered fades of a cold session start.
    pub fn layer_fade_in_blockers(&self) -> (usize, usize, usize, usize) {
        let pending_fade = self
            .pending_layer_fade_in
            .keys()
            .filter(|id| !self.is_surface_hidden(id))
            .count();
        let pending_open = self
            .pending_layer_opens
            .keys()
            .filter(|id| !self.is_surface_hidden(id))
            .count();
        let opening = self.layer_opens.iter().filter(|o| o.is_animating()).count();
        (
            pending_fade,
            pending_open,
            self.layer_fade_in.len(),
            opening,
        )
    }

    pub fn layer_fade_in_active(&self) -> bool {
        self.pending_layer_fade_in
            .keys()
            .chain(self.pending_layer_opens.keys())
            .any(|id| !self.is_surface_hidden(id))
            || !self.layer_fade_in.is_empty()
            || self.layer_opens.iter().any(|o| o.is_animating())
    }

    /// Remove completed layer fade-in entries (called from update_animations)
    fn cleanup_layer_fade_ins(&mut self) {
        let now = Instant::now();
        self.layer_fade_in.retain(|_, start| {
            let elapsed = now.saturating_duration_since(*start);
            elapsed < self.theme.motion.layer_fade_in
        });
    }

    /// Remove completed open animations (called from update_animations).
    /// When an open finishes, the surface renders bare (scale 1.0 / alpha 1.0)
    /// because `is_layer_opening` returns false and it's no longer in the alpha map.
    fn cleanup_layer_opens(&mut self) {
        self.layer_opens.retain(|o| o.is_animating());
    }

    /// Complete close animations: when one finishes (160ms elapsed),
    /// move the surface to `hidden_surfaces` so it stops rendering (the client
    /// destroys it shortly after via `RemoveWindow`). Returns the completed IDs
    /// so the caller can refresh the layer blur cache (same as fade-outs).
    fn cleanup_layer_closes(&mut self) -> Vec<ObjectId> {
        let mut completed = Vec::new();
        self.layer_closes.retain(|c| {
            if c.is_animating() {
                true
            } else {
                tracing::debug!(
                    surface_id = ?c.surface_id,
                    "cleanup_layer_closes: close complete, moving to hidden_surfaces"
                );
                completed.push(c.surface_id.clone());
                false
            }
        });
        for surface_id in &completed {
            self.hidden_surfaces.insert(surface_id.clone());
        }
        completed
    }

    /// Remove a surface's close animation + rise registration (called when the
    /// surface is destroyed). Safe to call mid-animation: drops a still-running
    /// close so nothing lingers if the client destroys the surface early.
    pub fn remove_layer_close(&mut self, surface_id: &ObjectId) {
        self.layer_closes.retain(|c| c.surface_id != *surface_id);
        self.rise_surfaces.remove(surface_id);
    }

    /// Get the map of layer surfaces currently fading out with their alpha values.
    /// Alpha goes from 1.0 → 0.0 over the layer fade-out duration.
    pub fn layer_fade_out_alphas(&self) -> std::collections::HashMap<ObjectId, f32> {
        let now = Instant::now();
        let mut result: std::collections::HashMap<ObjectId, f32> = self
            .layer_fade_out
            .iter()
            .filter_map(|(surface_id, start)| {
                let elapsed = now.saturating_duration_since(*start);
                let progress = (elapsed.as_secs_f32()
                    / self.theme.motion.layer_fade_out.as_secs_f32())
                .clamp(0.0, 1.0);
                if progress >= 1.0 {
                    None
                } else {
                    // Ease-in cubic (decelerating fade)
                    let eased = 1.0 - progress.powi(3);
                    Some((surface_id.clone(), eased))
                }
            })
            .collect();
        // Close animations drive their alpha (1→0) from the SAME single
        // eased factor as their slide-down/scale-down. Funnel it through this map
        // so order.rs marks the surface visible (`is_fading_out`) and syncs the
        // blur alpha — it fades out perfectly in step with the slide + scale.
        for close in &self.layer_closes {
            result.insert(close.surface_id.clone(), close.alpha());
        }
        result
    }

    /// Complete fade-outs that have finished: move to hidden_surfaces
    fn cleanup_layer_fade_outs(&mut self) -> Vec<ObjectId> {
        let now = Instant::now();
        let mut completed = Vec::new();
        self.layer_fade_out.retain(|surface_id, start| {
            let elapsed = now.saturating_duration_since(*start);
            if elapsed >= self.theme.motion.layer_fade_out {
                tracing::debug!(
                    ?surface_id,
                    elapsed_ms = elapsed.as_millis(),
                    "cleanup_layer_fade_outs: fade-out complete, moving to hidden_surfaces"
                );
                completed.push(surface_id.clone());
                false
            } else {
                true
            }
        });
        for surface_id in &completed {
            self.hidden_surfaces.insert(surface_id.clone());
        }
        completed
    }

    /// Remove a surface from fade-in tracking (called when surface is destroyed)
    pub fn remove_layer_fade_in(&mut self, surface_id: &ObjectId) {
        self.layer_fade_in.remove(surface_id);
        self.pending_layer_fade_in.remove(surface_id);
    }

    /// Remove a surface from open-animation tracking (called when the
    /// surface is destroyed).
    pub fn remove_layer_open(&mut self, surface_id: &ObjectId) {
        self.layer_opens.retain(|o| o.surface_id != *surface_id);
        self.pending_layer_opens.remove(surface_id);
    }

    /// Remove a surface from fade-out tracking (called when surface is destroyed)
    pub fn remove_layer_fade_out(&mut self, surface_id: &ObjectId) {
        self.layer_fade_out.remove(surface_id);
    }

    /// Whether this surface is still waiting for its first buffer before its
    /// entrance animation starts.
    pub fn is_layer_fade_in_pending(&self, surface_id: &ObjectId) -> bool {
        self.pending_layer_opens.contains_key(surface_id)
            || self.pending_layer_fade_in.contains_key(surface_id)
    }

    /// Activate a pending fade-in for a surface.
    /// Called from the compositor `commit()` handler when a layer surface commits
    /// a buffer.  If the surface has a pending fade-in (was just un-hidden),
    /// this starts the actual animation so the blur fades in together with the
    /// freshly rendered content.
    pub fn activate_pending_fade_in(&mut self, surface_id: &ObjectId, has_content: bool) {
        // Layer-shell toolkits commit before they know their auto-size geometry:
        // first a buffer-less commit, then a 1-2px placeholder, and only ~220ms
        // later the real content. Starting the entrance animation on those spends
        // the whole ~190ms fade on a 1x1 surface and lands the real buffer after
        // it has already finished, so the surface appears at full opacity having
        // visibly animated nothing.
        //
        // Waiting for real content instead means the fade runs over the thing it
        // is supposed to reveal. The placeholder stays at alpha 0 meanwhile,
        // which is what we want to show of it anyway.
        //
        // The wait is bounded: a surface that never grows past the placeholder
        // would otherwise sit in `pending_*` forever, and those keep
        // `animations_going()` true — pinning the compositor to a permanent
        // redraw loop. After the timeout it animates regardless.
        let window = self.theme.motion.layer_open * PENDING_CONTENT_TIMEOUT_FACTOR;
        let now = Instant::now();
        let ready = |pending: &std::collections::HashMap<ObjectId, Instant>| {
            entrance_ready(pending.get(surface_id).copied(), has_content, window, now)
        };

        if ready(&self.pending_layer_fade_in) {
            self.pending_layer_fade_in.remove(surface_id);
            tracing::debug!(
                ?surface_id,
                has_content,
                "activate_pending_fade_in: starting blur fade-in on buffer commit"
            );
            self.layer_fade_in
                .insert(surface_id.clone(), Instant::now());
        }

        // Rise surfaces start their compositor-side open animation on the SAME
        // first-buffer-commit hook (auto_size means geometry is only valid now,
        // and a re-shown surface must render its first frame first). Replace any
        // stale entry so a re-show restarts the animation cleanly.
        if ready(&self.pending_layer_opens) {
            self.pending_layer_opens.remove(surface_id);
            tracing::debug!(
                ?surface_id,
                has_content,
                "activate_pending_fade_in: starting open (slide-up) animation on buffer commit"
            );
            self.layer_opens.retain(|o| o.surface_id != *surface_id);
            let _ = self.layer_opened_once.insert(surface_id.clone());
            let motion = self.theme.motion;
            // Honour whatever transition this surface asked for. Deferred opens
            // come through here, so reading the default would have the chat
            // input rise the popover distance on every re-show and only travel
            // properly when it happened to take the immediate path.
            let style = self.layer_style(surface_id);
            self.layer_opens.push(layer_open::LayerOpen::styled(
                surface_id.clone(),
                motion,
                style,
            ));
        }
    }

    /// Starts the entrances whose wait for real content ran out with no commit to start them: a
    /// solid-colour background commits its 1x1 buffer once and never again. Runs every frame while
    /// an entrance waits, so the first frame past the window starts it.
    fn activate_expired_pending_fade_ins(&mut self) {
        if self.pending_layer_opens.is_empty() && self.pending_layer_fade_in.is_empty() {
            return;
        }
        let buffered = self
            .outputs()
            .flat_map(|output| {
                layer_map_for_output(output)
                    .layers()
                    .filter(|layer| {
                        smithay::backend::renderer::utils::with_renderer_surface_state(
                            layer.wl_surface(),
                            |state| state.buffer().is_some(),
                        )
                        .unwrap_or(false)
                    })
                    .map(|layer| layer.wl_surface().id())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let window = self.theme.motion.layer_open * PENDING_CONTENT_TIMEOUT_FACTOR;
        let now = Instant::now();
        let mut expired = expired_pending(&self.pending_layer_opens, &buffered, window, now);
        expired.extend(expired_pending(
            &self.pending_layer_fade_in,
            &buffered,
            window,
            now,
        ));
        for surface_id in expired {
            self.activate_pending_fade_in(&surface_id, false);
        }
    }

    /// Restart the fade-in timer for a surface.
    /// Used when blur is first committed: the original timer starts at map_layer()
    /// time which is before the client commits any buffer, so by the time blur
    /// is ready the animation has expired. Restarting ensures a visible fade-in.
    /// Unconditionally inserts because the original entry may have already been
    /// cleaned up by cleanup_layer_fade_ins() if the animation expired.
    pub fn restart_layer_fade_in(&mut self, surface_id: ObjectId) {
        let is_already_fading_in = self.layer_fade_in.contains_key(&surface_id);
        let is_fading_out = self.layer_fade_out.contains_key(&surface_id);
        let is_pending = self.pending_layer_fade_in.contains_key(&surface_id);
        let is_hidden = self.hidden_surfaces.contains(&surface_id);

        // Only restart when the surface is pending its first fade-in or
        // reversing from a fade-out.  Skip when already fading in (resetting
        // the timer would drop alpha back to 0 and cause a visible blink) and
        // when fully visible (blur region update, no animation needed).
        if !is_pending && !is_fading_out {
            tracing::trace!(
                ?surface_id,
                is_already_fading_in,
                is_hidden,
                "restart_layer_fade_in: skipping — surface is {} fading in or fully visible",
                if is_already_fading_in {
                    "already"
                } else {
                    "not"
                }
            );
            return;
        }

        tracing::trace!(
            ?surface_id,
            is_already_fading_in,
            is_fading_out,
            is_pending,
            is_hidden,
            "restart_layer_fade_in: restarting fade-in for blur"
        );
        self.layer_fade_in.insert(surface_id, Instant::now());
    }

    pub fn set_resize_mode(
        &mut self,
        enabled: Option<(shortcuts::Binding, ResizeDirection)>,
        config: &Config,
        evlh: LoopHandle<'static, crate::state::State>,
    ) {
        if let Some((pattern, direction)) = enabled {
            if let ResizeMode::Started(old_pattern, _, old_direction) = &mut self.resize_mode {
                *old_pattern = pattern;
                *old_direction = direction;
            } else {
                let now = Instant::now();
                let start = match self.resize_mode {
                    ResizeMode::Ended(end, _) => {
                        turned_around(end, self.theme.motion.animation, now)
                    }
                    _ => now,
                };
                self.resize_mode = ResizeMode::Started(pattern, start, direction);
            }
            self.resize_indicator = Some(ResizeIndicator::new(
                direction,
                config,
                evlh,
                self.theme.clone(),
            ));
        } else if let Some(direction) = self.resize_mode.active_direction() {
            let now = Instant::now();
            let end = match self.resize_mode {
                ResizeMode::Started(_, start, _) => {
                    turned_around(start, self.theme.motion.animation, now)
                }
                _ => now,
            };
            self.resize_mode = ResizeMode::Ended(end, direction);
            if let Some((_, direction, edge, _, _, _)) = self.resize_state.as_ref() {
                self.finish_resize(*direction, *edge);
            }
        }
    }

    pub fn resize_mode(&self) -> (ResizeMode, Option<ResizeIndicator>) {
        if let ResizeMode::Started(binding, timestamp, direction) = &self.resize_mode
            && Instant::now().duration_since(*timestamp) > self.theme.motion.animation
        {
            return (
                ResizeMode::Active(binding.clone(), *direction),
                self.resize_indicator.clone(),
            );
        }
        if let ResizeMode::Ended(timestamp, _) = self.resize_mode
            && Instant::now().duration_since(timestamp) > self.theme.motion.animation
        {
            return (ResizeMode::None, None);
        }

        (self.resize_mode.clone(), self.resize_indicator.clone())
    }

    pub fn stacking_indicator(
        &self,
        output: &Output,
        layer: ManagedLayer,
    ) -> Option<Rectangle<i32, Local>> {
        match layer {
            ManagedLayer::Sticky => self
                .workspaces()
                .sets
                .get(output)
                .and_then(|set| set.sticky_layer.stacking_indicator()),
            ManagedLayer::Floating => self
                .active_space(output)?
                .floating_layer
                .stacking_indicator(),
            ManagedLayer::Tiling => self.active_space(output)?.tiling_layer.stacking_indicator(),
            ManagedLayer::Fullscreen => None,
        }
    }

    pub fn appearance_config(&self) -> AppearanceConfig {
        self.appearance_conf
    }

    /// While the magnifier is on, drawing an output expects it to have a zoom state.
    pub fn prepare_zoom(&self, output: &Output, loop_handle: &LoopHandle<'static, State>) {
        let Some(state) = self.zoom_state.as_ref() else {
            return;
        };
        output.user_data().insert_if_missing_threadsafe(|| {
            Mutex::new(OutputZoomState::new(
                &state.seat,
                output,
                1.0,
                state.increment,
                state.movement,
                loop_handle.clone(),
                self.theme.clone(),
            ))
        });
    }

    pub fn trigger_zoom(
        &mut self,
        seat: &Seat<State>,
        output: Option<&Output>,
        level: f64,
        zoom_config: &ZoomConfig,
        animate: bool,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        if self.zoom_state.is_none() && level == 1. {
            return;
        }

        let outputs = output.map(|o| vec![o]).unwrap_or(self.outputs().collect());
        if self.zoom_state.is_none() {
            for output in self.outputs() {
                output.user_data().insert_if_missing_threadsafe(|| {
                    Mutex::new(OutputZoomState::new(
                        seat,
                        output,
                        1.0,
                        zoom_config.increment,
                        zoom_config.view_moves,
                        loop_handle.clone(),
                        self.theme.clone(),
                    ))
                });
            }
        }

        let mut toggled = self.zoom_state.is_none();
        if let Some(old_state) = self.zoom_state.as_ref()
            && &old_state.seat != seat
        {
            return;
        }

        for output in &outputs {
            let output_state = output.user_data().get::<Mutex<OutputZoomState>>().unwrap();
            output_state.lock().unwrap().update(
                level,
                animate,
                zoom_config.view_moves,
                zoom_config.increment,
            );
        }

        let all_outputs_off = self.outputs().all(|o| {
            o.user_data()
                .get::<Mutex<OutputZoomState>>()
                .unwrap()
                .lock()
                .unwrap()
                .current_level()
                == 1.0
        });
        toggled = toggled || all_outputs_off;

        if toggled {
            let value = !all_outputs_off;
            let _ = loop_handle.insert_idle(move |state| {
                state.common.a11y_state.set_screen_magnifier(value);
            });
        }

        self.zoom_state = Some(ZoomState {
            seat: seat.clone(),
            show_overlay: zoom_config.show_overlay,
            increment: zoom_config.increment,
            movement: zoom_config.view_moves,
        });

        self.update_focal_point(
            seat,
            seat.get_pointer().unwrap().current_location().as_global(),
            zoom_config.view_moves,
        );
    }

    pub fn update_focal_point(
        &mut self,
        seat: &Seat<State>,
        original_position: Point<f64, Global>,
        movement: ZoomMovement,
    ) {
        if let Some(state) = self.zoom_state.as_mut() {
            if &state.seat != seat {
                return;
            }

            let cursor_position = seat.get_pointer().unwrap().current_location().as_global();

            state.update_focal_point(
                &seat.active_output(),
                cursor_position,
                original_position,
                movement,
            );
        }
    }

    pub fn zoom_state(&self) -> Option<&ZoomState> {
        self.zoom_state.as_ref()
    }

    /// Offer removal on the desktops it can happen to, in every realm: not the
    /// only one of a set, and not the trailing empty one dynamic desktops keep.
    fn refresh_removable(&self, workspace_state: &mut WorkspaceUpdateGuard<'_, State>) {
        for realm in self.realms.values() {
            for set in realm.sets.values() {
                let len = set.workspaces.len();
                for (i, workspace) in set.workspaces.iter().enumerate() {
                    let spare = realm.dynamic && i + 1 == len && workspace.is_empty();
                    // Leaving fullscreen is how a fullscreen desktop goes.
                    let fullscreen = realm
                        .fullscreen_desktops
                        .iter()
                        .any(|f| f.desktop == workspace.handle)
                        || (realm.mode == WorkspaceMode::Global
                            && realm.fullscreen_desktop_slots().any(|(at, _)| at == i));
                    let assignable =
                        realm.mode == WorkspaceMode::OutputBound && realm.sets.len() > 1;
                    workspace_state.set_workspace_capabilities(
                        &workspace.handle,
                        desktop_capabilities(len > 1 && !spare && !fullscreen, assignable),
                    );
                }
            }
        }
    }

    fn refresh(
        &mut self,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        match &self.overview_mode {
            OverviewMode::Started(trigger, timestamp)
                if Instant::now().duration_since(*timestamp) > self.theme.motion.animation =>
            {
                self.overview_mode = OverviewMode::Active(trigger.clone());
            }
            OverviewMode::Ended(_, timestamp)
                if Instant::now().duration_since(*timestamp) > self.theme.motion.animation =>
            {
                self.overview_mode = OverviewMode::None;
                self.swap_indicator = None;
            }
            _ => {}
        }

        match &self.resize_mode {
            ResizeMode::Started(binding, timestamp, direction)
                if Instant::now().duration_since(*timestamp) > self.theme.motion.animation =>
            {
                self.resize_mode = ResizeMode::Active(binding.clone(), *direction);
            }
            ResizeMode::Ended(timestamp, _)
                if Instant::now().duration_since(*timestamp) > self.theme.motion.animation =>
            {
                self.resize_mode = ResizeMode::None;
                self.resize_indicator = None;
            }
            _ => {}
        }

        if self.zoom_state.is_some() {
            let mut all_outputs_off = true;
            for output in self.outputs() {
                all_outputs_off = all_outputs_off
                    && output
                        .user_data()
                        .get::<Mutex<OutputZoomState>>()
                        .unwrap()
                        .lock()
                        .unwrap()
                        .refresh();
            }

            if all_outputs_off {
                self.zoom_state.take();
            }
        }

        self.settle_fullscreen_desktops(workspace_state);
        self.name_fullscreen_desktops(workspace_state);
        self.workspaces_mut()
            .refresh(workspace_state, xdg_activation_state);
        self.refresh_removable(workspace_state);

        for output in self.outputs() {
            let mut map = layer_map_for_output(output);
            map.cleanup();
        }

        self.override_redirect_windows.retain(|or| or.alive());
        self.stream_overrides.retain(|(or, _)| or.alive());
        self.override_redirect_windows
            .iter()
            .for_each(|or| or.refresh());
        self.refresh_pip();

        self.pending_layers
            .retain(|pending| pending.surface.alive());
        self.pending_windows
            .retain(|pending| pending.surface.alive());
    }

    pub fn update_pointer_position(&mut self, location: Point<f64, Local>, output: &Output) {
        for (o, set) in Shell::realm_mut(&mut self.realms, &self.active_realm)
            .sets
            .iter_mut()
        {
            if o == output {
                set.sticky_layer.update_pointer_position(Some(location));
                for (i, workspace) in set.workspaces.iter_mut().enumerate() {
                    if i == set.active {
                        workspace
                            .update_pointer_position(Some(location), self.overview_mode.clone());
                    } else {
                        workspace.update_pointer_position(None, self.overview_mode.clone());
                    }
                }
            } else {
                set.sticky_layer.update_pointer_position(None);
                for workspace in &mut set.workspaces {
                    workspace.update_pointer_position(None, self.overview_mode.clone());
                }
            }
        }
    }

    pub fn remap_unfullscreened_window(
        &mut self,
        surface: CosmicSurface,
        mut state: Option<FullscreenRestoreState>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> CosmicMapped {
        // A placed game's window stays on its stream output, windowed there: anywhere else
        // the remote player cannot see it.
        let stream = self.stream_output_for(&surface);
        if let Some(stream) = &stream
            && !self.restores_on(state.as_ref(), stream)
        {
            state = None;
        }
        let realm = self.workspaces();
        let home = realm
            .fullscreen_desktops
            .iter()
            .find(|f| f.window == surface)
            .and_then(|f| own_desktop_return(&realm.sets, &f.desktop, &f.home))
            .filter(|_| stream.is_none());
        if let Some(FullscreenRestoreState::Stack { state: stack_state }) = &state {
            if let Some(mapped) = self.mapped().find(|m| **m == stack_state.stack)
                && let Some(stack) = mapped.stack_ref()
                && home.is_none_or(|home| self.space_for(mapped).map(|w| w.handle) == Some(home))
            {
                let idx = stack_state.idx.min(stack.len());
                if let Some(workspace) = self.space_for(mapped) {
                    toplevel_enter_output(&surface, &workspace.output);
                    toplevel_enter_workspace(&surface, &workspace.handle);
                }
                stack.add_window(surface, Some(idx), None);
                return mapped.clone();
            } else {
                state = None;
            }
        }

        let window = if state.as_ref().is_some_and(|s| s.was_stack()) {
            CosmicMapped::from(CosmicStack::new(
                std::iter::once(surface),
                loop_handle.clone(),
                self.theme.clone(),
                self.appearance_conf,
            ))
        } else {
            CosmicMapped::from(CosmicWindow::new(
                surface,
                loop_handle.clone(),
                self.theme.clone(),
                self.appearance_conf,
            ))
        };

        // Reduced motion fades the window in where it lands instead of shrinking it out of
        // the fullscreen view: that shrink is motion, and it drew the fullscreen size first.
        let reduced = self.theme.reduced_motion;
        if let Some(FullscreenRestoreState::Sticky { output, state, .. }) = &state {
            let moved_to = home
                .and_then(|home| self.workspaces().space_for_handle(&home))
                .map(|w| w.output.clone())
                .filter(|to| output.upgrade().as_ref() != Some(to));
            let at = moved_to.is_none().then_some(state.geometry.loc);
            let output = moved_to
                .or_else(|| output.upgrade())
                .unwrap_or_else(|| self.seats.last_active().active_output());
            toplevel_enter_output(&window.active_window(), &output);
            let realm = Shell::realm_mut(&mut self.realms, &self.active_realm);
            let set = realm
                .sets
                .get_mut(&output)
                .or(realm.backup_set.as_mut())
                .unwrap();
            let from = (!reduced).then(|| set.output.geometry().to_local(&set.output));
            set.sticky_layer.map_internal(
                window.clone(),
                at,
                Some(state.geometry.size.as_logical()),
                from,
            );
            return window;
        }

        let seat = self.seats.last_active();
        let workspace = match &state {
            Some(FullscreenRestoreState::Floating { workspace, .. })
            | Some(FullscreenRestoreState::Tiling { workspace, .. }) => {
                let workspace = Shell::realm_mut(&mut self.realms, &self.active_realm)
                    .space_for_handle_mut(home.as_ref().unwrap_or(workspace));
                let workspace = match workspace {
                    Some(workspace) => workspace,
                    None => Shell::realm_mut(&mut self.realms, &self.active_realm)
                        .active_mut(&seat.active_output())
                        .unwrap(),
                };
                toplevel_enter_output(&window.active_window(), &workspace.output);
                toplevel_enter_workspace(&window.active_window(), &workspace.handle);

                workspace
            }
            // A window that opened fullscreen on a desktop of its own goes to that desktop's home.
            None => {
                let realm = Shell::realm_mut(&mut self.realms, &self.active_realm);
                match home.filter(|home| realm.space_for_handle(home).is_some()) {
                    Some(home) => realm.space_for_handle_mut(&home).unwrap(),
                    None => realm
                        .active_mut(stream.as_ref().unwrap_or(&seat.active_output()))
                        .unwrap(),
                }
            }
            Some(FullscreenRestoreState::Sticky { .. } | FullscreenRestoreState::Stack { .. }) => {
                unreachable!()
            }
        };
        let fullscreen_geometry = workspace.output.geometry().to_local(&workspace.output);

        match state {
            None => {
                toplevel_enter_output(&window.active_window(), &workspace.output);
                toplevel_enter_workspace(&window.active_window(), &workspace.handle);

                if workspace.tiling_enabled {
                    workspace.tiling_layer.remap(
                        window.clone(),
                        Some(fullscreen_geometry),
                        None,
                        Some(workspace.focus_stack.get(seat).iter()),
                    );
                } else {
                    workspace.floating_layer.map_internal(
                        window.clone(),
                        None,
                        None,
                        (!reduced).then_some(fullscreen_geometry),
                    );
                }
            }
            Some(FullscreenRestoreState::Floating {
                state:
                    FloatingRestoreData {
                        was_maximized,
                        was_snapped,
                        geometry,
                        ..
                    },
                ..
            }) => {
                workspace.floating_layer.map_internal(
                    window.clone(),
                    Some(geometry.loc),
                    Some(geometry.size.as_logical()),
                    (!reduced).then_some(fullscreen_geometry),
                );
                if was_maximized {
                    let mut state = window.maximized_state.lock().unwrap();
                    *state = Some(MaximizedState {
                        original_geometry: geometry,
                        original_layer: ManagedLayer::Floating,
                        original_snapped: was_snapped,
                    });
                    std::mem::drop(state);
                    if reduced {
                        workspace
                            .floating_layer
                            .map_maximized_fade_in(window.clone(), fullscreen_geometry);
                    } else {
                        workspace.floating_layer.map_maximized(
                            window.clone(),
                            fullscreen_geometry,
                            true,
                        );
                    }
                } else if let Some(corners) = was_snapped {
                    workspace.floating_layer.snap_to_corner(&window, &corners);
                }
            }
            Some(FullscreenRestoreState::Tiling {
                state:
                    TilingRestoreData {
                        state,
                        was_maximized,
                    },
                ..
            }) => {
                if workspace.tiling_enabled {
                    let focus_stack = workspace.focus_stack.get(seat);
                    workspace.tiling_layer.remap(
                        window.clone(),
                        Some(fullscreen_geometry),
                        state,
                        Some(focus_stack.iter()),
                    );
                    if was_maximized {
                        let previous_geometry =
                            workspace.tiling_layer.element_geometry(&window).unwrap();
                        let mut state = window.maximized_state.lock().unwrap();
                        *state = Some(MaximizedState {
                            original_geometry: previous_geometry,
                            original_layer: ManagedLayer::Tiling,
                            original_snapped: None,
                        });
                        std::mem::drop(state);
                        workspace.floating_layer.map_maximized(
                            window.clone(),
                            fullscreen_geometry,
                            true,
                        );
                    }
                } else {
                    workspace.floating_layer.map_internal(
                        window.clone(),
                        None,
                        None,
                        Some(fullscreen_geometry),
                    );

                    if was_maximized {
                        let geometry = workspace.floating_layer.element_geometry(&window).unwrap();
                        let mut state = window.maximized_state.lock().unwrap();
                        *state = Some(MaximizedState {
                            original_geometry: geometry,
                            original_layer: ManagedLayer::Floating,
                            original_snapped: None,
                        });
                        std::mem::drop(state);
                        workspace.floating_layer.map_maximized(
                            window.clone(),
                            fullscreen_geometry,
                            true,
                        );
                    }
                }
            }
            Some(FullscreenRestoreState::Sticky { .. } | FullscreenRestoreState::Stack { .. }) => {
                unreachable!()
            }
        }

        window
    }

    #[must_use]
    pub fn map_window(
        &mut self,
        window: &CosmicSurface,
        toplevel_info: &mut ToplevelInfoState<State, CosmicSurface>,
        workspace_state: &mut WorkspaceState<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        let pos = self
            .pending_windows
            .iter()
            .position(|pending| &pending.surface == window)
            .unwrap();
        let PendingWindow {
            surface: window,
            seat,
            fullscreen: output,
            maximized: should_be_maximized,
            sticky: mut should_be_sticky,
            ..
        } = self.pending_windows.remove(pos);

        self.tag_game_surface(&window);
        // Games, and anything in a game's workspace, appear at once.
        let at_once = (self.game_mode.active && self.in_game_mode_workspace(&window))
            || crate::dbus::game_mode::is_game_window(&window);
        let open_motion = !at_once;
        // A placed game's windows open on its stream output, never on a screen first.
        let streamed = self.stream_output_for(&window);
        if let Some(stream) = &streamed {
            // Its stream output shows the game's workspace, whichever one the screens show.
            let realm = crate::workspace_tag::realm_for(
                self.client_workspace(&window).as_deref(),
                &self.active_realm,
            );
            self.bind_stream_realm(stream, &realm, &mut workspace_state.update());
        }
        let output = match &streamed {
            Some(stream)
                if output.is_some() || !(window.has_parent() || layout::is_dialog(&window)) =>
            {
                Some(stream.clone())
            }
            _ => output,
        };
        // A window of the game shown around a fixed-size window is drawn where the game put
        // it, through the game's transform (`Workspace::placed_child`).
        let game_child_at = self
            .game_mode
            .game_surface
            .as_ref()
            .zip(self.game_mode.app_id)
            .filter(|(base, app_id)| {
                self.game_mode.active
                    && base.fixed_size().is_some()
                    && crate::dbus::game_mode::is_game_child(base, *app_id, &window)
            })
            .and_then(|_| window.x11_surface())
            .map(|x| {
                let at = x.last_configure().loc.as_global();
                Helper::set(x, Some(Helper::at(at)));
                at
            });

        // Check if this window is embedded - if so, we need to place it on the same
        // output/workspace as the parent window to ensure proper embedding
        let embed_parent_output = crate::wayland::handlers::surface_embed::get_embed_render_info(&window)
            .and_then(|embed_info| {
                tracing::debug!(
                    embedded_app_id = %window.app_id(),
                    parent_surface_id = %embed_info.parent_surface_id,
                    "Looking for parent output for embedded window"
                );

                // Find the parent element by its surface ID - check all outputs and workspaces
                for output in self.outputs() {
                    tracing::debug!(
                        embedded_app_id = %window.app_id(),
                        output = %output.name(),
                        "Checking output for parent"
                    );

                    // Check workspaces on this output
                    for workspace in self.workspaces().spaces().filter(|s| &s.output == output) {
                        for mapped in workspace.mapped() {
                            let mapped_app_id = mapped.active_window().app_id();
                            let mapped_surface_id = mapped.active_window().wl_surface().map(|s| s.id().to_string());
                            tracing::debug!(
                                checking_mapped_app_id = %mapped_app_id,
                                checking_surface_id = ?mapped_surface_id,
                                looking_for_surface_id = %embed_info.parent_surface_id,
                                "Checking workspace mapped window"
                            );
                            if let Some(surface) = mapped.active_window().wl_surface()
                                && surface.id().to_string() == embed_info.parent_surface_id {
                                    tracing::info!(
                                        embedded_app_id = %window.app_id(),
                                        parent_app_id = %mapped.active_window().app_id(),
                                        output = %output.name(),
                                        "Found parent on workspace, using same output for embedded window"
                                    );
                                    return Some(output.clone());
                                }
                        }
                    }

                    // Check sticky layer on this output
                    if let Some(set) = self.workspaces().sets.get(output) {
                        for mapped in set.sticky_layer.mapped() {
                            let mapped_app_id = mapped.active_window().app_id();
                            let mapped_surface_id = mapped.active_window().wl_surface().map(|s| s.id().to_string());
                            tracing::debug!(
                                checking_mapped_app_id = %mapped_app_id,
                                checking_surface_id = ?mapped_surface_id,
                                looking_for_surface_id = %embed_info.parent_surface_id,
                                "Checking sticky layer mapped window"
                            );
                            if let Some(surface) = mapped.active_window().wl_surface()
                                && surface.id().to_string() == embed_info.parent_surface_id {
                                    tracing::info!(
                                        embedded_app_id = %window.app_id(),
                                        parent_app_id = %mapped.active_window().app_id(),
                                        output = %output.name(),
                                        "Found parent on sticky layer, using same output for embedded window"
                                    );
                                    return Some(output.clone());
                                }
                        }
                    }
                }

                tracing::warn!(
                    embedded_app_id = %window.app_id(),
                    parent_surface_id = %embed_info.parent_surface_id,
                    "Could not find parent for embedded window"
                );
                None
            });

        // Store the original X11 geometry before the compositor configures the window.
        // This is the app-requested position, needed for correct transient positioning.
        if let Some(x11) = window.x11_surface() {
            self.original_x11_positions
                .insert(X11Key::of(x11), x11.geometry());
        }

        let transient_parent = window
            .x11_surface()
            .and_then(X11Key::parent_of)
            .and_then(|parent| self.element_for_x11_window(parent))
            .cloned();

        let transient_parent_output = transient_parent.as_ref().and_then(|parent| {
            self.space_for(parent)
                .map(|workspace| workspace.output.clone())
                .or_else(|| {
                    self.workspaces().sets.iter().find_map(|(output, set)| {
                        set.sticky_layer
                            .mapped()
                            .any(|m| m == parent)
                            .then_some(output.clone())
                    })
                })
        });

        let transient_parent_workspace = transient_parent
            .as_ref()
            .and_then(|parent| self.space_for(parent).map(|workspace| workspace.handle));

        let transient_parent_is_sticky = transient_parent.as_ref().is_some_and(|parent| {
            self.workspaces()
                .sets
                .values()
                .any(|set| set.sticky_layer.mapped().any(|m| m == parent))
        });

        // Inherit sticky state from a sticky parent (transient or toplevel parent).
        if !should_be_sticky {
            should_be_sticky = if let Some(toplevel) = window.0.toplevel() {
                if let Some(parent) = toplevel.parent() {
                    if let Some(elem) = self.element_for_surface(&parent) {
                        self.workspaces()
                            .sets
                            .values()
                            .any(|set| set.sticky_layer.mapped().any(|m| m == elem))
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                transient_parent_is_sticky
            };
        }

        let pending_activation = self.pending_activations.remove(&(&window).into());
        let workspace_handle = match pending_activation {
            Some(ActivationContext::Workspace(handle)) => Some(handle),
            _ => transient_parent_workspace,
        };

        let should_be_fullscreen = output.is_some();
        // A window an app closed to reopen comes back where it was (`inc.kora.WindowPlaces1`).
        let place = (!should_be_fullscreen && transient_parent.is_none())
            .then(|| {
                let workspace = self.client_workspace(&window);
                self.expected_places.take(
                    workspace.as_deref(),
                    &window.app_id(),
                    std::time::Instant::now(),
                )
            })
            .flatten();
        let workspace_handle = place
            .as_ref()
            .and_then(|place| self.place_desktop(&window, place))
            .or(workspace_handle);
        let should_be_maximized =
            should_be_maximized || place.as_ref().is_some_and(|place| place.maximized);
        let pending_game = self
            .game_mode
            .pending_app_id
            .is_some_and(|id| crate::dbus::game_mode::app_id_of(&window) == id)
            && self.in_game_mode_workspace(&window);
        // A pending game opens where its launcher has the keyboard, not under the pointer.
        let game_mode_output = self
            .game_mode_claims(&window)
            .then(|| self.game_mode.output.clone())
            .flatten()
            .or_else(|| pending_game.then(|| seat.focused_or_active_output()))
            .map(|output| streamed.clone().unwrap_or(output));
        // A desktop launch must stay offscreen until adoption installs its presentation.
        let staging = if pending_game && !self.game_mode.active {
            game_mode_output.as_ref().and_then(|output| {
                let active = self.active_space(output).map(|ws| ws.handle);
                let set = self.workspaces_mut().sets.get_mut(output)?;
                let mut target = set
                    .workspaces
                    .iter()
                    .find(|ws| ws.is_empty() && Some(ws.handle) != active)
                    .map(|ws| ws.handle);
                if target.is_none() {
                    set.add_empty_workspace(&mut workspace_state.update());
                    target = set.workspaces.last().map(|ws| ws.handle);
                }
                target
            })
        } else {
            None
        };
        let workspace_handle = staging
            .or_else(|| game_mode_output.as_ref().and(self.game_mode.workspace))
            .or(workspace_handle);
        // The quick-access menu floats on the launcher's own desktop: it is drawn
        // over the game from there, and the game's desktop stays as it is.
        let quick_access =
            self.game_mode.active && crate::dbus::game_mode::is_session_quick_access(self, &window);
        // A launcher in a workspace is an ordinary window there, not fullscreen.
        let launcher_desktop = quick_access
            .then(|| {
                let launcher =
                    |w: &CosmicSurface| crate::dbus::game_mode::is_session_launcher_window(self, w);
                self.workspaces().spaces().find_map(|ws| {
                    (ws.get_fullscreen_surfaces().any(|f| launcher(&f.surface))
                        || ws.mapped().any(|m| m.windows().any(|(w, _)| launcher(&w))))
                    .then_some(ws.handle)
                })
            })
            .flatten();
        // The launcher coming back while a game is up maps beside it.
        let beside_game = self.game_mode.output.clone().and_then(|output| {
            Some((self.launcher_desktop_beside_game(&window, &output)?, output))
        });
        // Only the person brings it over a game: a game or a background start does not.
        let asked_on = match pending_activation {
            Some(ActivationContext::Workspace(handle))
                if window
                    .wl_surface()
                    .is_some_and(|surface| asked_from_shell(&surface)) =>
            {
                self.workspaces().output_holding(&handle).cloned()
            }
            _ => None,
        };
        let launcher_place = beside_game
            .map(|(desktop, output)| launcher_place(asked_on.as_ref(), &output, desktop));
        if let Some(LauncherPlace::InFront(desktop)) = launcher_place
            && let Some(output) = self.game_mode.output.clone()
            && let Some(idx) = self.workspaces().idx_for_handle(&output, &desktop)
            && let Err(err) = self.activate(
                &output,
                idx,
                WorkspaceDelta::new_shortcut(),
                &mut workspace_state.update(),
            )
        {
            tracing::warn!(?err, "failed to show the launcher's desktop");
        }
        let launcher_beside_game = launcher_place.and_then(LauncherPlace::desktop);
        let workspace_handle = launcher_desktop
            .or(launcher_beside_game)
            .or(workspace_handle);
        let game_mode_output = game_mode_output.or_else(|| {
            launcher_desktop
                .or(launcher_beside_game)
                .is_some()
                .then(|| self.game_mode.output.clone())
                .flatten()
        });
        let placed_elsewhere =
            game_mode_output.is_some() || embed_parent_output.is_some() || streamed.is_some();
        // For embedded windows, use the parent's output; otherwise use fullscreen output or active output
        let mut output = game_mode_output
            .or(output)
            .or(embed_parent_output)
            .or(transient_parent_output)
            .unwrap_or_else(|| seat.active_output());
        if let Some(stream) = &streamed {
            output = stream.clone();
        }

        // A window belongs to the workspace its process runs in, on screen or
        // not; mapped into a realm that is not showing, it waits there.
        // A streamed window's set is bound into the realm on screen, where it is stored.
        let realm = if streamed.is_some() {
            self.active_realm.clone()
        } else {
            crate::workspace_tag::realm_for(
                self.client_workspace(&window).as_deref(),
                &self.active_realm,
            )
        };
        if realm != self.active_realm {
            let mut guard = workspace_state.update();
            self.ensure_realm(&realm, &mut guard);
        }
        // A window opening fullscreen already gets a desktop of its own.
        let off_game = (!should_be_fullscreen && realm == self.active_realm)
            .then(|| {
                self.desktop_instead_of_game(
                    &window,
                    &output,
                    workspace_handle,
                    &mut workspace_state.update(),
                )
            })
            .flatten();
        let off_fullscreen =
            (off_game.is_none() && !should_be_fullscreen && realm == self.active_realm)
                .then(|| {
                    self.desktop_instead_of_fullscreen(
                        &window,
                        &output,
                        workspace_handle,
                        &mut workspace_state.update(),
                    )
                })
                .flatten();
        let workspace_handle = off_game
            .or(off_fullscreen)
            .or(workspace_handle)
            .filter(|handle| {
                streamed.as_ref().is_none_or(|stream| {
                    self.workspaces()
                        .space_for_handle(handle)
                        .is_some_and(|ws| &ws.output == stream)
                })
            });

        // this is beyond stupid, just to make the borrow checker happy
        let workspace = if let Some(handle) = workspace_handle.filter(|handle| {
            self.realms[&realm]
                .spaces()
                .any(|space| &space.handle == handle)
        }) {
            Shell::realm_mut(&mut self.realms, &realm)
                .spaces_mut()
                .find(|space| space.handle == handle)
                .unwrap()
        } else {
            // Every realm carries every output, so this always resolves.
            Shell::realm_mut(&mut self.realms, &realm)
                .active_mut(&output)
                .unwrap()
        };
        if output != workspace.output {
            output = workspace.output.clone();
        }

        let active_handle = self.active_space(&output).unwrap().handle;
        let workspace = if let Some(handle) = workspace_handle.filter(|handle| {
            self.realms[&realm]
                .spaces()
                .any(|space| &space.handle == handle)
        }) {
            Shell::realm_mut(&mut self.realms, &realm)
                .spaces_mut()
                .find(|space| space.handle == handle)
                .unwrap()
        } else {
            Shell::realm_mut(&mut self.realms, &realm)
                .active_mut(&output)
                .unwrap()
        };

        // A window's own utility panel is part of it, not a second task: it
        // stays mapped and focusable, but never appears in a switcher or a
        // taskbar beside the window it belongs to.
        if !window.is_window_helper() {
            toplevel_info.new_toplevel(&window, workspace_state);
        }
        toplevel_enter_output(&window, &output);
        toplevel_enter_workspace(&window, &workspace.handle);

        let mut workspace_state = workspace_state.update();

        let workspace_output = workspace.output.clone();
        let was_activated = workspace_handle.is_some()
            && (workspace_output != seat.active_output() || active_handle != workspace.handle);
        let workspace_handle = workspace.handle;
        let is_dialog = layout::is_dialog(&window);
        let floating_exception = layout::has_floating_exception(&self.tiling_exceptions, &window);
        // A browser's picture-in-picture player floats above every window on every workspace,
        // small, in a corner, as on other desktops.
        let picture_in_picture = layout::picture_in_picture(
            &window,
            smithay::desktop::layer_map_for_output(&output).non_exclusive_zone(),
        );

        if should_be_fullscreen {
            let on_screen =
                workspace_output == seat.active_output() && active_handle == workspace_handle;
            let (workspace, own_desktop) = if opens_on_own_desktop(
                fullscreen_moves_to_own_desktop(
                    crate::dbus::workspaces::enabled(),
                    placed_elsewhere || quick_access,
                ) && realm == self.active_realm,
                !workspace.is_empty(),
            ) {
                let minted = self
                    .workspaces()
                    .idx_for_handle(&output, &workspace_handle)
                    .and_then(|at| {
                        let desktop = self.mint_fullscreen_desktop(
                            &window,
                            &output,
                            at + 1,
                            workspace_handle,
                            &mut workspace_state,
                        )?;
                        Some((at + 1, desktop))
                    });
                let handle = match minted {
                    Some((_, desktop)) => {
                        toplevel_leave_workspace(&window, &workspace_handle);
                        toplevel_enter_workspace(&window, &desktop);
                        desktop
                    }
                    None => workspace_handle,
                };
                let workspace = self.workspaces_mut().space_for_handle_mut(&handle).unwrap();
                (workspace, minted.map(|(idx, _)| idx))
            } else {
                (workspace, None)
            };
            workspace.map_fullscreen(&window, &seat, None, None, loop_handle);
            crate::dbus::game_mode::note_filled(&window, loop_handle);
            if let Some(idx) = own_desktop {
                if shows_its_fullscreen_desktop(active_handle, workspace_handle) {
                    let _ = self.activate(
                        &output,
                        idx,
                        WorkspaceDelta::new_shortcut(),
                        &mut workspace_state,
                    );
                }
                self.refresh_removable(&mut workspace_state);
            }
            if was_activated {
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }

            // One that game mode does not draw takes no keyboard either.
            return (on_screen && !self.game_mode_hides(&window))
                .then_some(KeyboardFocusTarget::Fullscreen(window));
        }

        let maybe_focused = workspace.focus_stack.get(&seat).iter().next().cloned();
        if let Some(FocusTarget::Window(focused)) = maybe_focused
            && let Some(stack) = focused.stack_ref()
            && !is_dialog
            && picture_in_picture.is_none()
            && !quick_access
            && !should_be_maximized
            && !(workspace.is_tiled(&focused.active_window()) && floating_exception)
        {
            stack.add_window(window, None, None);
            if was_activated {
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }
            return (workspace_output == seat.active_output() && active_handle == workspace_handle)
                .then_some(KeyboardFocusTarget::Element(focused));
        }

        let mapped = CosmicMapped::from(CosmicWindow::new(
            window.clone(),
            loop_handle.clone(),
            self.theme.clone(),
            self.appearance_conf,
        ));
        mapped.open_motion.store(
            open_motion && !quick_access && !pending_game && game_child_at.is_none(),
            std::sync::atomic::Ordering::SeqCst,
        );
        #[cfg(feature = "debug")]
        {
            mapped.set_debug(self.debug_active);
        }
        if let Some(place) = place
            .as_ref()
            .filter(|place| place.output == workspace_output.name())
        {
            *mapped.last_geometry.lock().unwrap() = Some(Rectangle::new(
                (place.x, place.y).into(),
                (place.width, place.height).into(),
            ));
        }

        let workspace_empty = workspace.mapped().next().is_none();
        if is_dialog
            || floating_exception
            || picture_in_picture.is_some()
            || quick_access
            || !workspace.tiling_enabled
        {
            // For X11 transient children, use the X11 geometry as initial position
            // so they appear next to their parent (e.g. Android emulator side panel).
            let initial_position = window
                .x11_surface()
                .filter(|x| x.is_transient_for().is_some())
                .and_then(|x| {
                    let geo = x.geometry();
                    let parent_id = X11Key::parent_of(x)?;
                    // Find the parent element's position in the workspace
                    let parent_elem = workspace.mapped().find(|m| {
                        m.active_window()
                            .x11_surface()
                            .is_some_and(|px| X11Key::of(px) == parent_id)
                    });
                    let parent_geo = parent_elem.and_then(|p| workspace.element_geometry(p));
                    // Position relative to parent if we found it
                    if let Some(parent_geo) = parent_geo {
                        // The X11 geometry gives us the position relative to
                        // the root window. The parent's X11 geometry also uses
                        // root coordinates. Compute relative offset.
                        let parent_x11_geo = workspace
                            .mapped()
                            .find(|m| {
                                m.active_window()
                                    .x11_surface()
                                    .is_some_and(|px| X11Key::of(px) == parent_id)
                            })
                            .and_then(|m| m.active_window().x11_surface().map(|px| px.geometry()));
                        // Get parent's SSD offset (element_geometry includes SSD,
                        // but the X11 content starts below the titlebar)
                        let parent_ssd_offset = parent_elem
                            .map(|p| p.active_window_offset())
                            .unwrap_or_default();
                        if let Some(parent_x11_geo) = parent_x11_geo {
                            let relative_x = geo.loc.x - parent_x11_geo.loc.x;
                            let relative_y = geo.loc.y - parent_x11_geo.loc.y;
                            // parent_geo.loc is the top-left of the decoration frame.
                            // Add parent's SSD offset to reach the X11 content origin,
                            // then subtract the child's own SSD offset since initial_position
                            // sets the element frame origin (not the content origin).
                            let child_ssd_height = mapped.ssd_height(false).unwrap_or(0);
                            Some(Point::<i32, Local>::from((
                                parent_geo.loc.x + parent_ssd_offset.x + relative_x,
                                parent_geo.loc.y + parent_ssd_offset.y + relative_y
                                    - child_ssd_height,
                            )))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                });
            let initial_position = game_child_at
                .map(|loc| loc.to_local(&output))
                .or(initial_position);
            if quick_access {
                // Full height at the width it asked for: game mode draws it down the
                // output's right edge, not as a window the floating layer sizes. It is
                // drawn without the window's header, so the header must not take height.
                window.force_client_side_decorations();
                let size =
                    crate::dbus::game_mode::quick_access_size(window.geometry().size.w, &output);
                let position = crate::dbus::game_mode::quick_access_position(size.w, &output);
                workspace.floating_layer.map_internal(
                    mapped.clone(),
                    Some(position),
                    Some(size),
                    None,
                );
            } else if let Some(at) = picture_in_picture.map(|p| p.geometry) {
                workspace.floating_layer.map_internal(
                    mapped.clone(),
                    Some(Point::from((at.loc.x, at.loc.y))),
                    Some(at.size),
                    None,
                );
            } else {
                workspace
                    .floating_layer
                    .map(mapped.clone(), initial_position);
            }
        } else {
            for mapped in workspace
                .mapped()
                .filter(|m| m.maximized_state.lock().unwrap().is_some())
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
            {
                workspace.unmaximize_request(&mapped);
            }
            let focus_stack = workspace.focus_stack.get(&seat);
            workspace
                .tiling_layer
                .map(mapped.clone(), Some(focus_stack.iter()), None);
        }

        if should_be_sticky || picture_in_picture.is_some_and(|p| p.layer == ManagedLayer::Sticky) {
            self.toggle_sticky(&seat, &mapped);
        }

        if should_be_maximized {
            // Fade-in animation for windows that start maximized
            // Window appears at full size and fades in (no geometry transition)
            self.maximize_request_fade_in(&mapped, &seat, loop_handle);
        }

        // If this is an embedded window, re-apply the geometry now that it's mapped
        // The initial configure in embed_geometry_changed happens before the window is mapped,
        // so we need to re-apply the size here to ensure the embedded window renders at the correct size
        if let Some(embed_info) =
            crate::wayland::handlers::surface_embed::get_embed_render_info(&window)
        {
            tracing::debug!(
                embedded_app_id = %window.app_id(),
                embed_geometry = ?embed_info.geometry,
                "Re-applying embed geometry after window mapped"
            );
            // Set the geometry and force a configure
            let global_geo = smithay::utils::Rectangle::new(
                (embed_info.geometry.loc.x, embed_info.geometry.loc.y).into(),
                (embed_info.geometry.size.w, embed_info.geometry.size.h).into(),
            );
            window.set_geometry(global_geo, 0);
            window.force_configure();
        }

        // The quick-access menu takes the keyboard through game mode's input grab.
        let new_target = if quick_access {
            None
        } else if self.game_mode_hides(&window) {
            // Game mode renders ONLY its controlled surface on that workspace, so a
            // window it will not draw must not take the keyboard either: focusing an
            // invisible window looks exactly like a hung game (keystrokes vanish
            // into a black screen). Park it on the focus stack and mark the
            // workspace urgent instead, the same treatment as focus-stealing
            // prevention below.
            self.append_focus_stack(mapped, &seat);
            workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            None
        } else if (workspace_output == seat.active_output() && active_handle == workspace_handle)
            || should_be_sticky
        {
            // Focus stealing prevention: only grant immediate focus if the window
            // was user-initiated (activation token), workspace was empty, or it's a dialog.
            if workspace_empty || was_activated || is_dialog {
                Some(KeyboardFocusTarget::from(mapped.clone()))
            } else {
                self.append_focus_stack(mapped, &seat);
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
                None
            }
        } else {
            if workspace_empty || was_activated {
                self.append_focus_stack(mapped, &seat);
                workspace_state.add_workspace_state(&workspace_handle, WState::Urgent);
            }
            None
        };

        let active_space = self.active_space(&output).unwrap();
        for mapped in active_space.mapped() {
            self.update_reactive_popups(mapped);
        }

        // Re-evaluate auto-hide — a new window was mapped.
        self.refresh_auto_hide();

        // After mapping an X11 window, check if any already-mapped windows are
        // transient children of this window that mapped before their parent.
        // If so, move them to the same output/workspace and make them floating.
        if let Some(x11_surface) = window.x11_surface() {
            self.reparent_orphaned_transient_children(
                X11Key::of(x11_surface),
                &output,
                workspace_handle,
            );
        }
        if game_child_at.is_some() {
            self.place_game_helpers();
        }

        new_target
    }

    /// After an X11 parent window maps, find any transient children that mapped
    /// before it and reposition them relative to the parent.
    /// Also moves children to the parent's output/workspace if needed.
    fn reparent_orphaned_transient_children(
        &mut self,
        parent_window: X11Key,
        _parent_output: &Output,
        parent_workspace_handle: WorkspaceHandle,
    ) {
        // Collect children that are transient to this parent
        let orphans: Vec<CosmicMapped> = self
            .workspaces()
            .sets
            .values()
            .flat_map(|set| {
                set.workspaces
                    .iter()
                    .flat_map(|w| w.mapped())
                    .chain(set.sticky_layer.mapped())
            })
            .filter(|m| {
                m.active_window()
                    .x11_surface()
                    .and_then(X11Key::parent_of)
                    .is_some_and(|parent| parent == parent_window)
            })
            .cloned()
            .collect();

        if orphans.is_empty() {
            return;
        }

        // First, move any orphans that are on the wrong workspace
        for orphan in &orphans {
            let already_on_target = self
                .workspaces()
                .spaces()
                .find(|w| w.handle == parent_workspace_handle)
                .is_some_and(|w| w.mapped().any(|m| m == orphan));

            if !already_on_target {
                // Remove from current workspace
                for workspace in self.workspaces_mut().spaces_mut() {
                    if workspace.mapped().any(|m| m == orphan) {
                        workspace.unmap_element(orphan);
                        break;
                    }
                }

                // Map onto parent's workspace as floating (position set below)
                if let Some(workspace) = self
                    .workspaces_mut()
                    .spaces_mut()
                    .find(|w| w.handle == parent_workspace_handle)
                {
                    workspace.floating_layer.map(orphan.clone(), None);
                }
            }
        }

        // Now reposition all orphans relative to the parent.
        // The parent just mapped so its element_geometry is available.
        // Use ORIGINAL X11 geometries (stored at map time, before compositor configuration)
        // because the compositor may have placed the child at a default position.
        let workspace = match self
            .workspaces()
            .spaces()
            .find(|w| w.handle == parent_workspace_handle)
        {
            Some(ws) => ws,
            None => return,
        };

        // Find parent element and its compositor geometry
        let parent_elem = workspace.mapped().find(|m| {
            m.active_window()
                .x11_surface()
                .is_some_and(|px| X11Key::of(px) == parent_window)
        });
        let parent_geo = parent_elem.and_then(|p| workspace.element_geometry(p));
        let parent_ssd_offset = parent_elem
            .map(|p| p.active_window_offset())
            .unwrap_or_default();

        // Use stored original X11 geometry (app-requested, not compositor-configured)
        let parent_orig_x11_geo = self.original_x11_positions.get(&parent_window).copied();

        let (Some(parent_geo), Some(parent_orig_x11_geo)) = (parent_geo, parent_orig_x11_geo)
        else {
            tracing::warn!(
                parent_window_id = parent_window.window,
                has_parent_geo = parent_geo.is_some(),
                has_parent_orig_x11 = parent_orig_x11_geo.is_some(),
                "reparent_orphaned_transient_children: could not find parent geometry"
            );
            return;
        };

        // Collect positions using original X11 geometries
        let orphan_positions: Vec<_> = orphans
            .iter()
            .filter_map(|orphan| {
                let child_x11_id = orphan.active_window().x11_key()?;
                let child_orig_x11_geo = self.original_x11_positions.get(&child_x11_id).copied()?;

                // Compute relative offset using ORIGINAL X11 positions
                let relative_x = child_orig_x11_geo.loc.x - parent_orig_x11_geo.loc.x;
                let relative_y = child_orig_x11_geo.loc.y - parent_orig_x11_geo.loc.y;

                // parent_geo.loc is the decoration frame origin.
                // Add parent SSD offset to reach the X11 content origin.
                // Subtract child's own SSD height since we're setting the element frame position.
                let child_ssd_height = orphan.ssd_height(false).unwrap_or(0);
                let new_loc = Point::<i32, Local>::from((
                    parent_geo.loc.x + parent_ssd_offset.x + relative_x,
                    parent_geo.loc.y + parent_ssd_offset.y + relative_y - child_ssd_height,
                ));

                // Update element geometry
                let new_geo = Rectangle::new(
                    new_loc.to_global(&workspace.output),
                    orphan.geometry().size.as_global(),
                );
                orphan.set_geometry(new_geo);

                Some((orphan.clone(), new_loc.as_logical()))
            })
            .collect();

        // Re-map at corrected positions (need mutable access)
        if let Some(workspace) = self
            .workspaces_mut()
            .spaces_mut()
            .find(|w| w.handle == parent_workspace_handle)
        {
            for (orphan, new_loc) in orphan_positions {
                workspace
                    .floating_layer
                    .space
                    .map_element(orphan, new_loc, false);
            }
        }
    }

    /// Collect X11 transient children of a window, compute their offsets from
    /// the parent, and unmap them from the workspace. Returns the children and
    /// their offsets for rendering in the grab state.
    pub fn collect_and_unmap_x11_transient_children(
        &mut self,
        parent: &CosmicMapped,
        parent_global_pos: Point<i32, Global>,
    ) -> Vec<(CosmicMapped, Point<i32, Logical>)> {
        let parent_x11_id = match parent.active_window().x11_key() {
            Some(id) => id,
            None => return Vec::new(),
        };

        // First pass: find children and compute offsets
        let children: Vec<(CosmicMapped, Point<i32, Logical>)> = self
            .workspaces()
            .spaces()
            .flat_map(|w| {
                w.mapped()
                    .filter(|m| {
                        m.active_window()
                            .transient_for()
                            .is_some_and(|parent| parent == parent_x11_id)
                    })
                    .filter_map(|m| {
                        let child_geo = w.element_geometry(m)?;
                        let child_global = child_geo.loc.to_global(&w.output);
                        let offset = (child_global - parent_global_pos).as_logical();
                        Some((m.clone(), offset))
                    })
            })
            .collect();

        // Second pass: unmap children from their workspaces
        for (child, _) in &children {
            for workspace in self.workspaces_mut().spaces_mut() {
                if workspace
                    .floating_layer
                    .space
                    .elements()
                    .any(|e| e == child)
                {
                    workspace.floating_layer.space.unmap_elem(child);
                    workspace.floating_layer.remove_animation(child);
                    break;
                }
            }
        }

        children
    }

    /// Remap X11 transient children that were unmapped during drag.
    /// Places them at parent_global_pos + offset on the appropriate workspace.
    pub fn remap_x11_transient_children(
        &mut self,
        parent_global_pos: Point<i32, Global>,
        children: &[(CosmicMapped, Point<i32, Logical>)],
    ) {
        for (child, offset) in children {
            let target_global: Point<i32, Global> =
                (parent_global_pos.as_logical() + *offset).as_global();

            // Find the output the target position falls on
            let target_output = self
                .outputs()
                .find(|o| {
                    o.geometry()
                        .as_logical()
                        .contains(target_global.as_logical())
                })
                .or_else(|| {
                    self.outputs().min_by_key(|o| {
                        let geo = o.geometry().as_logical();
                        let cx = geo.loc.x + geo.size.w / 2;
                        let cy = geo.loc.y + geo.size.h / 2;
                        let dx = target_global.x - cx;
                        let dy = target_global.y - cy;
                        dx * dx + dy * dy
                    })
                })
                .cloned();

            let Some(target_output) = target_output else {
                continue;
            };

            let target_local = target_global.to_local(&target_output);
            let target_ws = match self.active_space_mut(&target_output) {
                Some(ws) => ws,
                None => continue,
            };

            let new_geo = Rectangle::new(target_global, child.geometry().size.as_global());
            child.set_geometry(new_geo);
            target_ws.floating_layer.space.map_element(
                child.clone(),
                target_local.as_logical(),
                false,
            );

            child.output_enter(
                &target_output,
                Rectangle::from_size(target_output.geometry().size.as_logical()),
            );
        }
    }

    pub fn map_override_redirect(&mut self, window: X11Surface) {
        // A placed game's splash never shows on a screen: it is drawn on its stream output.
        if let Some(stream) = self.stream_output_for(&CosmicSurface::from(window.clone())) {
            self.stream_overrides.push((window.clone(), stream));
        }
        let geo = self
            .override_redirect_rect(&window, window.geometry().as_global())
            .as_logical();
        for (output, overlap) in self.outputs().cloned().filter_map(|o| {
            o.geometry()
                .as_logical()
                .intersection(geo)
                .map(|overlap| (o, overlap))
        }) {
            window.output_enter(&output, overlap);
        }

        self.override_redirect_windows.push(window);
    }

    #[must_use]
    pub fn map_layer(&mut self, layer_surface: &LayerSurface) -> Option<KeyboardFocusTarget> {
        let pos = self
            .pending_layers
            .iter()
            .position(|pending| &pending.surface == layer_surface)
            .unwrap();
        let mut pending = self.pending_layers.remove(pos);

        let surface_id = pending.surface.wl_surface().id();
        // Where the pointer or focus is now, not where it was when the surface was made.
        if self.is_output_agnostic_layer(&surface_id) {
            if self.pointer_following_layers.contains(&surface_id)
                || self.focus_following_layers.contains(&surface_id)
            {
                pending.output = self.agnostic_layer_output(&surface_id, &pending.seat);
            }
            let takes_keyboard = pending.surface.cached_state().keyboard_interactivity
                != KeyboardInteractivity::None;
            let client = pending.surface.wl_surface().client();
            let output =
                match self.launcher_layer_output(client.as_ref(), takes_keyboard, &pending.seat) {
                    Some(output) => output,
                    None => {
                        self.keep_off_game(pending.output.clone(), &pending.seat, takes_keyboard)
                    }
                };
            // The streamed game's keyboard focus is on its stream output.
            pending.output = layer_screen(output.clone(), self.outputs()).unwrap_or(output);
        }
        // A workspace client's layer surfaces belong to its workspace, no
        // request needed and none honoured; an assignment made before the
        // map (a machine-plane client's) stands.
        if let Some(workspace) = pending
            .surface
            .wl_surface()
            .client()
            .and_then(|client| crate::workspace_tag::of_client(&client))
        {
            self.layer_realms
                .entry(surface_id.clone())
                .or_insert(workspace);
        }
        let is_hidden = self.hidden_surfaces.contains(&surface_id);

        let wants_focus = if is_hidden {
            // Surface was hidden before it was mapped (e.g. launcher daemon
            // GPU warm-up).  Don't grant focus to hidden surfaces.
            false
        } else {
            with_states(pending.surface.wl_surface(), |states| {
                let mut state = states.cached_state.get::<LayerSurfaceCachedState>();
                matches!(state.current().layer, Layer::Top | Layer::Overlay)
                    && state.current().keyboard_interactivity != KeyboardInteractivity::None
            })
        };

        // Map the surface first so the edge-slide detection below can read its
        // committed anchor / geometry from the output's layer map.
        {
            let mut map = layer_map_for_output(&pending.output);
            map.map_layer(&pending.surface).unwrap();
        }

        // Pick the entrance animation for a freshly-mapped, visible surface.
        // (Hidden surfaces — e.g. a daemon warming up the GPU — animate later,
        // when shown via the layer_surface_visibility protocol.)
        //
        // Two families:
        //   - Edge slide: a surface anchored to a single lateral edge (the chat
        //     panel) slides in from that edge with a coupled workspace push,
        //     UNLESS it opted into `Fade`. Needs a real exclusive zone to push.
        //   - Fade + rise (the DEFAULT, formerly gated to the popover/modal
        //     namespaces): every other surface fades in with a subtle upward
        //     slide + scale — the kora-panel popover open animation. We hold
        //     it in `pending_layer_opens` (alpha 0) until the first buffer commit,
        //     then start the real `LayerOpen` in `activate_pending_fade_in`, and
        //     register it in `rise_surfaces` so the hide path plays the matching
        //     close (slide-down). Registering the open SUPPRESSES the plain
        //     fade-in, so alpha/translate/scale stay driven by one eased factor.
        if !is_hidden {
            let slide_in = (!matches!(
                self.layer_transitions.get(&surface_id),
                Some(
                    crate::wayland::protocols::layer_surface_visibility::LayerTransition::Fade
                        | crate::wayland::protocols::layer_surface_visibility::LayerTransition::Role(_)
                )
            ))
            .then(|| self.detect_layer_slide_edge(&surface_id))
            .flatten()
            .filter(|(_, _, exclusive_zone)| *exclusive_zone > 0);

            if let Some((edge, width, exclusive_zone)) = slide_in {
                use smithay::wayland::shell::wlr_layer::ExclusiveZone;
                tracing::debug!(
                    ?surface_id,
                    ?edge,
                    width,
                    exclusive_zone,
                    "map_layer: starting first-open slide-in"
                );
                // Start hidden, then immediately begin the slide-in.
                let motion = self.theme.motion;
                let mut slide = layer_slide::LayerSlide::new_hidden(
                    surface_id.clone(),
                    edge,
                    width,
                    exclusive_zone,
                );
                slide.visibility.start_show(motion);
                self.layer_slides.push(slide);
                // Override exclusive_zone to 0 for the start of the animation,
                // then re-arrange so other surfaces don't jump immediately.
                let wl_surface = pending.surface.wl_surface();
                with_states(wl_surface, |states| {
                    let mut cached = states.cached_state.get::<LayerSurfaceCachedState>();
                    cached.current().exclusive_zone = ExclusiveZone::Exclusive(0);
                });
                {
                    let mut map = layer_map_for_output(&pending.output);
                    map.arrange();
                }
            } else {
                self.rise_surfaces.insert(surface_id.clone());
                self.pending_layer_opens
                    .insert(surface_id.clone(), Instant::now());
            }
        }

        for workspace in self.workspaces_mut().spaces_mut() {
            workspace.recalculate();
        }

        wants_focus.then(|| pending.surface.into())
    }

    pub fn unmap_surface<S>(
        &mut self,
        surface: &S,
        seat: &Seat<State>,
        toplevel_info: &mut ToplevelInfoState<State, CosmicSurface>,
    ) -> Option<PendingWindow>
    where
        CosmicSurface: PartialEq<S>,
    {
        // Every realm: a window can close while the realm holding it is off
        // screen, and one left mapped there stays advertised as open.
        for set in self
            .realms
            .values_mut()
            .flat_map(|realm| realm.sets.values_mut())
        {
            let sticky_res = set.sticky_layer.mapped().find_map(|m| {
                m.windows()
                    .position(|(s, _)| &s == surface)
                    .map(|idx| (idx, m.clone()))
            });
            let surface = if let Some((idx, mapped)) = sticky_res {
                if let Some(stack) = mapped.stack_ref() {
                    stack.remove_idx(idx)
                } else {
                    set.sticky_layer.unmap(&mapped, None);
                    Some(mapped.active_window())
                }
            } else if let Some(idx) = set
                .minimized_windows
                .iter()
                .position(|w| w.windows().any(|s| &s == surface))
            {
                if let Some(stack) = set
                    .minimized_windows
                    .get_mut(idx)
                    .unwrap()
                    .mapped_mut()
                    .and_then(|m| m.stack_ref())
                {
                    let idx = stack.surfaces().position(|s| &s == surface);
                    idx.and_then(|idx| stack.remove_idx(idx))
                } else {
                    Some(
                        set.minimized_windows
                            .remove(idx)
                            .mapped()
                            .unwrap()
                            .active_window(),
                    )
                }
            } else if let Some((surface, _)) = set
                .workspaces
                .iter_mut()
                .find_map(|w| w.unmap_surface(surface))
            {
                Some(surface)
            } else {
                None
            };

            if let Some(mut surface) = surface {
                toplevel_info.remove_toplevel(&surface);
                crate::wayland::handlers::image_copy_capture::stop_sessions_for_toplevel(
                    &mut surface,
                );
                // Re-evaluate auto-hide — the unmapped window may have been
                // the last maximized/fullscreen window on its output.
                self.refresh_auto_hide();
                return Some(PendingWindow {
                    surface,
                    seat: seat.clone(),
                    fullscreen: None,
                    maximized: false,
                    sticky: false,
                    frame_notified: false,
                });
            }
        }

        None
    }

    pub fn move_current(
        &mut self,
        seat: &Seat<State>,
        to: (&Output, Option<usize>),
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Result<Option<(KeyboardFocusTarget, Point<i32, Global>)>, InvalidWorkspaceIndex> {
        let (to_output, to_idx) = to;
        let to_idx = to_idx.unwrap_or(self.workspaces().active_num(to_output).1);
        let from_output = seat.focused_or_active_output();
        let from_idx = self.workspaces().active_num(&from_output).1;

        if &from_output == to_output && to_idx == self.workspaces().active_num(&from_output).1 {
            return Ok(None);
        }

        if &from_output == to_output
            && to_idx.checked_sub(1).is_some_and(|idx| idx == from_idx)
            && to_idx == self.workspaces().len(to_output) - 1
            && self
                .workspaces()
                .get(from_idx, &from_output)
                .is_some_and(|w| w.len() == 1)
            && self
                .workspaces()
                .get(to_idx, to_output)
                .is_some_and(|w| w.is_empty())
        {
            return Err(InvalidWorkspaceIndex);
        }

        let to = self
            .workspaces()
            .get(to_idx, to_output)
            .map(|ws| ws.handle)
            .ok_or(InvalidWorkspaceIndex)?;

        let from_workspace = self
            .workspaces_mut()
            .active_mut(&from_output)
            .ok_or(InvalidWorkspaceIndex)?;
        let from = from_workspace.handle;

        match seat.get_keyboard().unwrap().current_focus() {
            Some(KeyboardFocusTarget::Group(WindowGroup {
                node, focus_stack, ..
            })) => {
                let new_pos = if follow {
                    seat.set_active_output(to_output);
                    self.workspaces()
                        .idx_for_handle(to_output, &to)
                        .and_then(|to_idx| {
                            self.activate(
                                to_output,
                                to_idx,
                                WorkspaceDelta::new_shortcut(),
                                workspace_state,
                            )
                            .ok()
                        })
                } else {
                    None
                };

                let spaces = self.workspaces_mut().spaces_mut();
                let (mut from_w, mut other_w) = spaces.partition::<Vec<_>, _>(|w| w.handle == from);
                if let Some(from_workspace) = from_w.get_mut(0)
                    && let Some(to_workspace) = other_w.iter_mut().find(|w| w.handle == to)
                {
                    {
                        let mut stack = to_workspace.focus_stack.get_mut(seat);
                        for elem in focus_stack.iter().flat_map(|node_id| {
                            from_workspace.tiling_layer.element_for_node(node_id)
                        }) {
                            stack.append(elem.clone());
                        }
                    }

                    if to_workspace.tiling_enabled {
                        for mapped in to_workspace
                            .mapped()
                            .filter(|m| m.maximized_state.lock().unwrap().is_some())
                            .cloned()
                            .collect::<Vec<_>>()
                            .into_iter()
                        {
                            to_workspace.unmaximize_request(&mapped);
                        }
                    }

                    let res = TilingLayout::move_tree(
                        &mut from_workspace.tiling_layer,
                        &mut to_workspace.tiling_layer,
                        &to,
                        seat,
                        to_workspace.focus_stack.get(seat).iter(),
                        NodeDesc {
                            handle: from,
                            node,
                            stack_window: None,
                            focus_stack,
                        },
                        direction,
                    );
                    from_workspace.refresh_focus_stack();
                    to_workspace.refresh_focus_stack();

                    if !to_workspace.tiling_enabled {
                        to_workspace.tiling_enabled = true;
                        for mapped in to_workspace
                            .tiling_layer
                            .mapped()
                            .map(|(mapped, _)| mapped.clone())
                            .collect::<Vec<_>>()
                            .into_iter()
                        {
                            to_workspace.toggle_floating_window(seat, &mapped);
                        }
                        to_workspace.tiling_enabled = false;
                    }

                    return Ok(res.zip(new_pos));
                }

                Ok(None)
            }
            Some(KeyboardFocusTarget::Fullscreen(surface))
                if &from_output != to_output
                    && self.game_mode.active
                    && self.game_mode.game_surface.as_ref() == Some(&surface) =>
            {
                Ok(self.move_game_to_output(
                    seat,
                    &surface,
                    from,
                    (&from_output, to_output),
                    direction,
                    workspace_state,
                    evlh,
                ))
            }
            Some(KeyboardFocusTarget::Fullscreen(surface)) => Ok(self.move_window(
                Some(seat),
                &surface,
                &from,
                &to,
                follow,
                direction,
                workspace_state,
                evlh,
            )),
            Some(KeyboardFocusTarget::Element(mapped)) => Ok(self.move_element(
                Some(seat),
                &mapped,
                &from,
                &to,
                follow,
                direction,
                workspace_state,
            )),
            _ => Ok(None),
        }
    }

    /// Game mode's game goes to a desktop of its own on `to_output` and shows there, as on
    /// entry; the output it left shows the desktop game mode was entered from again.
    #[allow(clippy::too_many_arguments)]
    fn move_game_to_output(
        &mut self,
        seat: &Seat<State>,
        game: &CosmicSurface,
        from: WorkspaceHandle,
        (from_output, to_output): (&Output, &Output),
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(KeyboardFocusTarget, Point<i32, Global>)> {
        let shown = self.active_space(to_output).map(|ws| ws.handle);
        let to = self
            .workspaces()
            .spaces_for_output(to_output)
            .find(|ws| ws.is_empty())
            .or_else(|| self.workspaces().spaces_for_output(to_output).last())
            .map(|ws| ws.handle)?;
        let left_home = self.game_mode.home_workspace.filter(|home| *home != from);
        let moved = self.move_window(
            Some(seat),
            game,
            &from,
            &to,
            true,
            direction,
            workspace_state,
            evlh,
        );
        // Leaving game mode returns to what this output showed before the game came.
        self.game_mode.home_workspace = shown;
        if let Some(idx) =
            left_home.and_then(|home| self.workspaces().idx_for_handle(from_output, &home))
        {
            let _ = self.activate(
                from_output,
                idx,
                WorkspaceDelta::new_shortcut(),
                workspace_state,
            );
        }
        moved
    }

    #[must_use]
    pub fn move_window(
        &mut self,
        seat: Option<&Seat<State>>,
        window: &CosmicSurface,
        from: &WorkspaceHandle,
        to: &WorkspaceHandle,
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(KeyboardFocusTarget, Point<i32, Global>)> {
        if self.game_desktop_refuses(window, to) {
            return None;
        }
        // `from` may be in a realm off screen, see `carry_machine_windows`; `to`
        // is always in the one showing.
        let from_output = self
            .realm_for_handle(from)?
            .space_for_handle(from)?
            .output
            .clone();
        let to_output = self.workspaces().space_for_handle(to)?.output.clone();
        let to_is_tiling = self
            .workspaces()
            .space_for_handle(to)
            .unwrap()
            .tiling_enabled;

        let from_workspace = self
            .realms
            .values_mut()
            .find_map(|realm| realm.space_for_handle_mut(from))
            .unwrap(); // checked above

        let is_minimized = window.is_minimized();
        let is_fullscreen = from_workspace
            .get_fullscreen_surfaces()
            .any(|f| &f.surface == window);
        let scaling = from_workspace.fullscreen_scaling(window);
        let mut window_state = if is_fullscreen {
            let (_, previous_state, previous_geometry) =
                from_workspace.take_fullscreen(window).unwrap();
            WorkspaceRestoreData::Fullscreen(previous_state.zip(previous_geometry).map(
                |(previous_state, previous_geometry)| FullscreenRestoreData {
                    previous_state,
                    previous_geometry,
                },
            ))
        } else {
            from_workspace.unmap_surface(window)?.1
        };

        toplevel_leave_workspace(window, from);
        if from_output != to_output {
            toplevel_leave_output(window, &from_output);
            toplevel_enter_output(window, &to_output);
        }
        toplevel_enter_workspace(window, to);

        // we can't restore to a given position
        if let WorkspaceRestoreData::Tiling(state) = &mut window_state {
            state.state.take();
        }
        // update fullscreen state to restore to the new workspace
        if let WorkspaceRestoreData::Fullscreen(Some(FullscreenRestoreData {
            previous_state: previous,
            ..
        })) = &mut window_state
        {
            if to_is_tiling && !from_workspace.tiling_enabled {
                *previous = FullscreenRestoreState::Tiling {
                    workspace: *to,
                    state: TilingRestoreData {
                        state: None,
                        was_maximized: previous.was_maximized(),
                    },
                    was_stack: previous.was_stack(),
                };
            } else if let FullscreenRestoreState::Tiling { workspace, .. }
            | FullscreenRestoreState::Floating { workspace, .. } = previous
            {
                *workspace = *to;
            }
        }

        if is_minimized {
            let to_workspace = Shell::realm_mut(&mut self.realms, &self.active_realm)
                .space_for_handle_mut(to)
                .unwrap(); // checked above
            let minimized_window = match window_state {
                WorkspaceRestoreData::Floating(previous) => {
                    let window = CosmicMapped::from(CosmicWindow::new(
                        window.clone(),
                        evlh.clone(),
                        self.theme.clone(),
                        self.appearance_conf,
                    ));
                    window.set_minimized(true);
                    MinimizedWindow::Floating { window, previous }
                }
                WorkspaceRestoreData::Tiling(previous) => {
                    let window = CosmicMapped::from(CosmicWindow::new(
                        window.clone(),
                        evlh.clone(),
                        self.theme.clone(),
                        self.appearance_conf,
                    ));
                    window.set_minimized(true);
                    MinimizedWindow::Tiling { window, previous }
                }
                WorkspaceRestoreData::Fullscreen(previous) => {
                    window.set_minimized(true);
                    MinimizedWindow::Fullscreen {
                        surface: window.clone(),
                        previous,
                    }
                }
                _ => {
                    unreachable!()
                } // MinimizedWindow always has restore data
            };
            to_workspace.minimized_windows.push(minimized_window);
            return None;
        }

        for mapped in from_workspace
            .mapped()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
        {
            self.update_reactive_popups(&mapped);
        }

        let new_pos = if follow {
            if let Some(seat) = seat {
                seat.set_active_output(&to_output);
            }
            self.workspaces()
                .idx_for_handle(&to_output, to)
                .and_then(|to_idx| {
                    self.activate(
                        &to_output,
                        to_idx,
                        WorkspaceDelta::new_shortcut(),
                        workspace_state,
                    )
                    .ok()
                })
        } else {
            None
        };

        let to_workspace = Shell::realm_mut(&mut self.realms, &self.active_realm)
            .space_for_handle_mut(to)
            .unwrap(); // checked above
        let to_mapped = to_workspace.mapped().cloned().collect::<Vec<_>>();

        let focus_target: KeyboardFocusTarget =
            if !matches!(window_state, WorkspaceRestoreData::Fullscreen(_))
                && !to_workspace.tiling_enabled
            {
                let mapped = CosmicMapped::from(CosmicWindow::new(
                    window.clone(),
                    evlh.clone(),
                    self.theme.clone(),
                    self.appearance_conf,
                ));
                let position = match window_state {
                    WorkspaceRestoreData::Floating(data) => Some(
                        data.position_relative(to_workspace.output.geometry().size.as_logical()),
                    ),
                    _ => None,
                };
                to_workspace.floating_layer.map(mapped.clone(), position);
                mapped.into()
            } else if !matches!(window_state, WorkspaceRestoreData::Fullscreen(_))
                && to_workspace.tiling_enabled
            {
                let mapped = CosmicMapped::from(CosmicWindow::new(
                    window.clone(),
                    evlh.clone(),
                    self.theme.clone(),
                    self.appearance_conf,
                ));
                for mapped in to_workspace
                    .mapped()
                    .filter(|m| m.maximized_state.lock().unwrap().is_some())
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                {
                    to_workspace.unmaximize_request(&mapped);
                }
                let focus_stack = seat.map(|seat| to_workspace.focus_stack.get(seat));
                to_workspace.tiling_layer.map(
                    mapped.clone(),
                    focus_stack.as_ref().map(|x| x.iter()),
                    direction,
                );
                mapped.into()
            } else if let WorkspaceRestoreData::Fullscreen(previous) = window_state {
                to_workspace.map_fullscreen(
                    window,
                    None,
                    previous.clone().map(|p| p.previous_state),
                    previous.map(|p| p.previous_geometry),
                    evlh,
                );
                // Scaled the same way, placed for the new output.
                if let Some(scaling) = scaling {
                    to_workspace.scale_fullscreen(window, scaling);
                }
                window.clone().into()
            } else {
                unreachable!() // TODO: sticky
            };

        for mapped in to_mapped.into_iter() {
            self.update_reactive_popups(&mapped);
        }

        // Re-evaluate auto-hide — window moved between outputs/workspaces.
        self.refresh_auto_hide();

        if self.game_mode.active && self.game_mode.game_surface.as_ref() == Some(window) {
            self.game_mode.follow_to(*to, &to_output);
            self.refresh_game_scaling();
        }
        // Moved off its stream output, a game is the screen's again, new windows too.
        let left_stream = window
            .pid()
            .and_then(|pid| self.stream_places.for_pid(pid))
            .filter(|(_, stream)| *stream != to_output.name())
            .map(|(unit, _)| unit.to_owned());
        if let Some(unit) = left_stream {
            self.stream_places.clear_unit(&unit);
        }

        new_pos.map(|pos| (focus_target, pos))
    }

    #[must_use]
    pub fn move_element(
        &mut self,
        seat: Option<&Seat<State>>,
        mapped: &CosmicMapped,
        from: &WorkspaceHandle,
        to: &WorkspaceHandle,
        follow: bool,
        direction: Option<Direction>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<(KeyboardFocusTarget, Point<i32, Global>)> {
        if self.game_desktop_refuses(&mapped.active_window(), to) {
            return None;
        }
        let from_output = self.workspaces().space_for_handle(from)?.output.clone();
        let to_output = self.workspaces().space_for_handle(to)?.output.clone();

        let from_workspace = self.workspaces_mut().space_for_handle_mut(from).unwrap(); // checked above
        let window_state = from_workspace.unmap_element(mapped)?;
        let elements = from_workspace.mapped().cloned().collect::<Vec<_>>();

        for (toplevel, _) in mapped.windows() {
            toplevel_leave_workspace(&toplevel, from);
            if from_output != to_output {
                toplevel_leave_output(&toplevel, &from_output);
            }
        }
        for mapped in elements.into_iter() {
            self.update_reactive_popups(&mapped);
        }
        let new_pos = if follow {
            if let Some(seat) = seat {
                seat.set_active_output(&to_output);
            }
            self.workspaces()
                .idx_for_handle(&to_output, to)
                .and_then(|to_idx| {
                    self.activate(
                        &to_output,
                        to_idx,
                        WorkspaceDelta::new_shortcut(),
                        workspace_state,
                    )
                    .ok()
                })
        } else {
            None
        };

        let to_workspace = self.workspaces_mut().space_for_handle_mut(to).unwrap(); // checked above
        if !to_workspace.tiling_enabled {
            let (position, was_maximized, was_snapped) = match &window_state {
                WorkspaceRestoreData::Floating(data) => (
                    Some(data.position_relative(to_workspace.output.geometry().size.as_logical())),
                    data.was_maximized,
                    data.was_snapped,
                ),
                _ => (None, false, None),
            };
            to_workspace.floating_layer.map(mapped.clone(), position);
            if was_maximized {
                let geometry = to_workspace
                    .floating_layer
                    .element_geometry(mapped)
                    .unwrap();
                *mapped.maximized_state.lock().unwrap() = Some(MaximizedState {
                    original_geometry: geometry,
                    original_layer: ManagedLayer::Floating,
                    original_snapped: was_snapped,
                });
                to_workspace
                    .floating_layer
                    .map_maximized(mapped.clone(), geometry, false);
            } else if let Some(corners) = was_snapped {
                to_workspace.floating_layer.snap_to_corner(mapped, &corners);
            }
        } else {
            for mapped in to_workspace
                .mapped()
                .filter(|m| m.maximized_state.lock().unwrap().is_some())
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
            {
                to_workspace.unmaximize_request(&mapped);
            }
            let focus_stack = seat.map(|seat| to_workspace.focus_stack.get(seat));
            to_workspace.tiling_layer.map(
                mapped.clone(),
                focus_stack.as_ref().map(|x| x.iter()),
                direction,
            );
        }

        let focus_target = KeyboardFocusTarget::from(mapped.clone());

        for mapped in to_workspace
            .mapped()
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
        {
            self.update_reactive_popups(&mapped);
        }
        for (toplevel, _) in mapped.windows() {
            if from_output != to_output {
                toplevel_enter_output(&toplevel, &to_output);
            }
            toplevel_enter_workspace(&toplevel, to);
        }

        // Re-evaluate auto-hide — element moved between outputs/workspaces.
        self.refresh_auto_hide();

        new_pos.map(|pos| (focus_target, pos))
    }

    pub fn update_reactive_popups(&self, mapped: &CosmicMapped) {
        if let Some(workspace) = self.space_for(mapped)
            && let Some(element_loc) = workspace
                .element_geometry(mapped)
                .map(|geo| geo.loc.to_global(&workspace.output))
        {
            for (window, offset) in mapped.windows() {
                if let Some(toplevel) = window.0.toplevel() {
                    let window_geo_offset = window.geometry().loc.as_global();
                    update_reactive_popups(
                        toplevel,
                        element_loc + offset.as_global() + window_geo_offset,
                        self.outputs(),
                    );
                }
            }
        }
    }

    pub fn menu_request(
        &self,
        is_client_initiated: bool,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        location: Point<i32, Logical>,
        target_stack: bool,
        config: &Config,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(MenuGrab, Focus)> {
        let serial = serial.into();
        let Some(GrabStartData::Pointer(start_data)) =
            check_grab_preconditions(seat, serial, is_client_initiated.then_some(surface))
        else {
            return None; // TODO: an application can send a menu request for a touch event
        };

        let items_for_element = |mapped: &CosmicMapped,
                                 is_tiled: bool,
                                 is_sticky: bool,
                                 tiling_enabled: bool,
                                 edge: ResizeEdge| {
            let is_stacked = mapped.is_stack();

            if target_stack || !is_stacked {
                Box::new(
                    window_items(
                        mapped,
                        is_tiled,
                        is_stacked,
                        is_sticky,
                        tiling_enabled,
                        edge,
                        config,
                    )
                    .collect::<Vec<Item>>()
                    .into_iter(),
                ) as Box<dyn Iterator<Item = Item>>
            } else {
                let (tab, _) = mapped
                    .windows()
                    .find(|(s, _)| s.wl_surface().as_deref() == Some(surface))
                    .unwrap();
                Box::new(
                    tab_items(mapped, &tab, is_tiled, config)
                        .collect::<Vec<Item>>()
                        .into_iter(),
                ) as Box<dyn Iterator<Item = Item>>
            }
        };

        let (global_position, menu_items) = if let Some((set, mapped, relative_loc)) =
            self.workspaces().sets.values().find_map(|set| {
                set.sticky_layer
                    .mapped()
                    .find_map(|m| {
                        m.windows()
                            .find(|(w, _)| w == surface)
                            .map(|(_, loc)| (m, loc))
                    })
                    .map(|(mapped, relative_loc)| (set, mapped, relative_loc))
            }) {
            let output = set.output.clone();
            let global_position = (set.sticky_layer.element_geometry(mapped).unwrap().loc
                + relative_loc.as_local()
                + location.as_local())
            .to_global(&output);
            (
                global_position,
                items_for_element(mapped, false, true, false, ResizeEdge::all()),
            )
        } else if let Some((workspace, output)) = self.workspace_for_surface(surface) {
            let workspace = self.workspaces().space_for_handle(&workspace).unwrap();

            if let Some(fs) = workspace
                .get_fullscreen_surfaces()
                .find(|f| &f.surface == surface)
            {
                let window = &fs.surface;
                let global_position = (workspace.fullscreen_geometry_for(fs).loc
                    + location.as_local())
                .to_global(&output);

                (
                    global_position,
                    Box::new(fullscreen_items(window, config)) as Box<dyn Iterator<Item = Item>>,
                )
            } else {
                let mapped = workspace.element_for_surface(surface)?;
                let elem_geo = workspace.element_geometry(mapped)?;
                let relative_loc = mapped.active_window_geometry().loc;
                let global_position =
                    (elem_geo.loc + relative_loc.as_local() + location.as_local())
                        .to_global(&output);
                let is_tiled = workspace.is_tiled(&mapped.active_window());
                let edge = if is_tiled {
                    mapped
                        .tiling_node_id
                        .lock()
                        .unwrap()
                        .clone()
                        .map(|node_id| {
                            TilingLayout::possible_resizes(workspace.tiling_layer.tree(), node_id)
                        })
                        .unwrap_or(ResizeEdge::empty())
                } else {
                    ResizeEdge::all()
                };

                (
                    global_position,
                    items_for_element(mapped, is_tiled, false, workspace.tiling_enabled, edge),
                )
            }
        } else {
            return None;
        };

        let theme = self.theme.clone();
        let grab = MenuGrab::new(
            GrabStartData::Pointer(start_data),
            seat,
            menu_items,
            global_position,
            MenuAlignment::CORNER,
            None,
            evlh.clone(),
            theme,
        );

        Some((grab, Focus::Keep))
    }

    /// If a window's size fills the given zone, return the zone size scaled
    /// down by [`DRAG_UNMAXIMIZE_FRACTION`] for use as a drag target size.
    fn drag_shrink_size(
        win_w: i32,
        win_h: i32,
        zone: Rectangle<i32, Logical>,
    ) -> Option<Size<i32, Logical>> {
        if win_w >= zone.size.w && win_h >= zone.size.h {
            let (n, d) = DRAG_UNMAXIMIZE_FRACTION;
            Some(Size::from((zone.size.w * n / d, zone.size.h * n / d)))
        } else {
            None
        }
    }

    pub fn move_request(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        release: ReleaseMode,
        move_out_of_stack: bool,
        config: &Config,
        evlh: &LoopHandle<'static, State>,
        client_initiated: bool,
    ) -> Option<(MoveGrab, Focus)> {
        // No desktop holds a window while it moves, only the seat, which has room for one.
        let moving = |state: &SeatMoveGrabState| state.lock().unwrap().is_some();
        if self.overview_mode().0.is_active()
            || seat
                .user_data()
                .get::<SeatMoveGrabState>()
                .is_some_and(moving)
        {
            return None;
        }

        let serial = serial.into();
        let mut element_geo = None;

        let mut start_data =
            check_grab_preconditions(seat, serial, client_initiated.then_some(surface))?;

        // "Has the input moved yet?" — ask the device that started the grab. The pointer
        // sits wherever it was last left, which for a touch grab is the wrong device.
        if client_initiated
            && let Some(serial) = serial
            && start_data.distance(start_data.current_location(seat)) < 1.
        {
            return Some((
                MoveGrab::delayed(
                    start_data,
                    surface,
                    seat,
                    serial,
                    release,
                    move_out_of_stack,
                ),
                Focus::Keep,
            ));
        }

        let maybe_fullscreen_workspace = self
            .workspaces_mut()
            .spaces_mut()
            .find(|w| w.get_fullscreen_surfaces().any(|f| &f.surface == surface));
        if let Some(workspace) = maybe_fullscreen_workspace {
            let fs = workspace
                .get_fullscreen_surfaces()
                .find(|f| &f.surface == surface)
                .unwrap();
            element_geo = Some(workspace.fullscreen_geometry_for(fs));
            let (surface, state, _) = workspace.remove_fullscreen_surface(surface).unwrap();
            self.remap_unfullscreened_window(surface, state, evlh);
        };

        let old_mapped = self.element_for_surface(surface).cloned()?;
        if old_mapped.is_minimized() {
            return None;
        }

        // Block move requests for embedded windows - they should not be draggable
        if old_mapped
            .windows()
            .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w))
        {
            return None;
        }

        let (window, _) = old_mapped
            .windows()
            .find(|(w, _)| w.wl_surface().as_deref() == Some(surface))
            .unwrap();

        let mapped = if move_out_of_stack {
            let new_mapped: CosmicMapped = CosmicWindow::new(
                window.clone(),
                evlh.clone(),
                self.theme.clone(),
                self.appearance_conf,
            )
            .into();
            if old_mapped.is_maximized(false) {
                new_mapped.set_maximized(false);
            }
            start_data.set_focus(new_mapped.focus_under(
                (0., 0.).into(),
                WindowSurfaceType::ALL,
                seat,
            ));
            new_mapped
        } else {
            old_mapped.clone()
        };

        if move_out_of_stack {
            // Update focus stack to set focus to the window being dragged out of
            // the stack.
            if let Some(workspace) = self.space_for_mut(&old_mapped) {
                let mut stack = workspace.focus_stack.get_mut(seat);
                stack.append(mapped.clone());
            }
        }

        let trigger = match &start_data {
            GrabStartData::Pointer(start_data) => Trigger::Pointer(start_data.button),
            GrabStartData::Touch(start_data) => Trigger::Touch(start_data.slot),
        };
        let active_hint = if config.cosmic_conf.active_hint {
            self.theme.active_hint as u8
        } else {
            0
        };
        // Must come from the grab's own start point: `MoveGrab` derives window_offset
        // against `start_data.location()`, so any other source bakes a permanent drift
        // into the drag — for a touch grab, the whole distance to the stale cursor.
        let pos = start_data.location().as_global();

        let cursor_output = if let Some(output) = self
            .outputs()
            .find(|output| {
                output
                    .geometry()
                    .as_logical()
                    .overlaps_or_touches(Rectangle::new(
                        start_data.location().to_i32_floor(),
                        (0, 0).into(),
                    ))
            })
            .cloned()
        {
            output
        } else {
            seat.active_output()
        };

        let (initial_window_location, layer, workspace_handle, target_size) =
            if let Some(workspace) = self.space_for_mut(&old_mapped) {
                let elem_geo = element_geo.or_else(|| workspace.element_geometry(&old_mapped))?;
                let mut initial_window_location = elem_geo.loc.to_global(workspace.output());

                let mut new_size =
                    if let Some(max_state) = old_mapped.maximized_state.lock().unwrap().take() {
                        // Unmaximize directly instead of going through the pipelined
                        // `unmaximize_request`. The element is about to be unmapped for
                        // the grab, so the deferred animation would never complete;
                        // worse, that path emits a configure that re-asserts the
                        // maximized state right before we clear it. A client-decorated
                        // window that sees maximized re-asserted keeps its resize
                        // handles hidden, so pulling it away from the top left it
                        // unresizable. Clear the flags and configure to the restore
                        // geometry in one clean step, mirroring the sticky branch below.
                        old_mapped.set_maximized(false);
                        old_mapped.set_tiled(false);

                        // If the restore geometry is as large as (or larger than) the
                        // output zone, shrink to 2/3 so the window actually appears
                        // unmaximized when dropped.
                        let zone = layer_map_for_output(workspace.output()).non_exclusive_zone();
                        let mut restore_geo = max_state.original_geometry;
                        if let Some(s) =
                            Self::drag_shrink_size(restore_geo.size.w, restore_geo.size.h, zone)
                        {
                            restore_geo.size = s.as_local();
                        }

                        old_mapped.set_geometry(restore_geo.to_global(workspace.output()));
                        old_mapped.configure();
                        Some(restore_geo.size.as_logical())
                    } else {
                        // Not maximized, but if the window fills the output zone,
                        // shrink it on drag so the user can reposition it.
                        let zone = layer_map_for_output(workspace.output()).non_exclusive_zone();
                        if let Some(new_size) =
                            Self::drag_shrink_size(elem_geo.size.w, elem_geo.size.h, zone)
                        {
                            old_mapped.set_geometry(Rectangle::new(
                                elem_geo.loc.to_global(workspace.output()),
                                new_size.as_local().as_global(),
                            ));
                            old_mapped.configure();
                            Some(new_size)
                        } else {
                            None
                        }
                    };

                let layer = if if mapped == old_mapped {
                    let was_floating = workspace.floating_layer.unmap(&mapped, None);
                    let was_tiled = workspace
                        .tiling_layer
                        .unmap_as_placeholder(&mapped, PlaceholderType::GrabbedWindow);
                    assert!(was_floating.is_some() != was_tiled.is_some());
                    if was_floating.is_some_and(|geo| geo.size != elem_geo.size) {
                        new_size = was_floating.map(|geo| geo.size.as_logical());
                    }
                    was_tiled.is_some()
                } else {
                    workspace
                        .tiling_layer
                        .mapped()
                        .any(|(m, _)| m == &old_mapped)
                } {
                    ManagedLayer::Tiling
                } else {
                    ManagedLayer::Floating
                };

                // if this changed the width, the window was tiled in floating mode
                if let Some(new_size) = new_size {
                    let output = workspace.output();
                    let ratio = pos.to_local(output).x / (elem_geo.loc.x + elem_geo.size.w) as f64;

                    initial_window_location = Point::from((
                        pos.x - (new_size.w as f64 * ratio),
                        pos.y - MOVE_GRAB_Y_OFFSET,
                    ))
                    .to_i32_round();
                }

                (initial_window_location, layer, workspace.handle, new_size)
            } else {
                let sticky_layer = self
                    .workspaces_mut()
                    .sets
                    .get_mut(&cursor_output)
                    .filter(|set| set.sticky_layer.mapped().any(|m| m == &old_mapped))
                    .map(|set| &mut set.sticky_layer)?;
                let elem_geo = sticky_layer.element_geometry(&old_mapped).unwrap();
                let mut initial_window_location = elem_geo.loc.to_global(&cursor_output);

                let mut new_size =
                    if let Some(state) = old_mapped.maximized_state.lock().unwrap().take() {
                        // If surface is maximized then unmaximize it
                        old_mapped.set_maximized(false);
                        old_mapped.set_tiled(false);
                        old_mapped.configure();
                        let mut new_size = state.original_geometry.size.as_logical();

                        // Clamp to 2/3 of zone if original size fills the output
                        let zone = layer_map_for_output(&cursor_output).non_exclusive_zone();
                        if let Some(s) = Self::drag_shrink_size(new_size.w, new_size.h, zone) {
                            new_size = s;
                        }

                        sticky_layer.map_internal(
                            mapped.clone(),
                            Some(state.original_geometry.loc),
                            Some(new_size),
                            None,
                        );

                        Some(new_size)
                    } else {
                        // Not maximized, but if the window fills the output zone,
                        // shrink it on drag so the user can reposition it.
                        let zone = layer_map_for_output(&cursor_output).non_exclusive_zone();
                        if let Some(new_size) =
                            Self::drag_shrink_size(elem_geo.size.w, elem_geo.size.h, zone)
                        {
                            old_mapped.set_geometry(Rectangle::new(
                                elem_geo.loc.to_global(&cursor_output),
                                new_size.as_local().as_global(),
                            ));
                            old_mapped.configure();
                            Some(new_size)
                        } else {
                            None
                        }
                    };

                if mapped == old_mapped
                    && let Some(geo) = sticky_layer.unmap(&mapped, None)
                    && geo.size != elem_geo.size
                {
                    new_size = Some(geo.size.as_logical());
                }

                if let Some(new_size) = new_size {
                    let ratio =
                        pos.to_local(&cursor_output).x / (elem_geo.loc.x + elem_geo.size.w) as f64;
                    initial_window_location = Point::<f64, _>::from((
                        pos.x - (new_size.w as f64 * ratio),
                        pos.y - MOVE_GRAB_Y_OFFSET,
                    ))
                    .to_i32_round();
                }

                (
                    initial_window_location,
                    ManagedLayer::Sticky,
                    self.active_space(&cursor_output).unwrap().handle,
                    new_size,
                )
            };

        toplevel_leave_workspace(&window, &workspace_handle);
        toplevel_leave_output(&window, &cursor_output);

        if move_out_of_stack {
            old_mapped.stack_ref().unwrap().remove_window(&window);
            self.workspaces_mut()
                .space_for_handle_mut(&workspace_handle)
                .unwrap()
                .refresh();
        }

        mapped.set_activate(true);
        mapped.configure();

        // Collect and unmap X11 transient children so they can be rendered
        // alongside the parent during drag with zero drift.
        let transient_children =
            self.collect_and_unmap_x11_transient_children(&mapped, initial_window_location);

        let grab = MoveGrab::new(
            start_data,
            mapped,
            seat,
            initial_window_location,
            cursor_output,
            active_hint,
            config.cosmic_conf.edge_snap_threshold as f64,
            layer,
            release,
            evlh.clone(),
            transient_children,
            target_size,
        );

        if grab.is_tiling_grab() {
            self.set_overview_mode(Some(trigger), evlh.clone());
        }

        Some((grab, Focus::Clear))
    }

    // Just to avoid a longer lived shell reference
    /// Get the window geometry of a keyboard focus target
    pub fn focused_geometry(&self, target: &KeyboardFocusTarget) -> Option<Rectangle<i32, Global>> {
        match target {
            KeyboardFocusTarget::Fullscreen(surface) => surface
                .wl_surface()
                .and_then(|s| self.workspace_for_surface(&s))
                .and_then(|(handle, _)| self.workspaces().space_for_handle(&handle))
                .map(|workspace| {
                    workspace
                        .fullscreen_geometry_for_surface(surface)
                        .to_global(workspace.output())
                }),
            _ => {
                if let Some(element) = self.focused_element(target) {
                    self.element_geometry(&element)
                } else {
                    None
                }
            }
        }
    }

    pub fn element_geometry(&self, mapped: &CosmicMapped) -> Option<Rectangle<i32, Global>> {
        if let Some(set) = self
            .workspaces()
            .sets
            .values()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set
                .sticky_layer
                .element_geometry(mapped)
                .unwrap()
                .to_global(&set.output);
            Some(geometry)
        } else if let Some(workspace) = self.space_for(mapped) {
            let geometry = workspace
                .element_geometry(mapped)
                .unwrap()
                .to_global(workspace.output());
            Some(geometry)
        } else {
            None
        }
    }

    #[must_use]
    pub fn next_focus(&self, direction: FocusDirection, seat: &Seat<State>) -> FocusResult {
        let overview = self.overview_mode().0;
        let Some(target) = seat.get_keyboard().unwrap().current_focus() else {
            return FocusResult::None;
        };
        let output = seat.active_output();

        if matches!(target, KeyboardFocusTarget::Fullscreen(_)) {
            return FocusResult::None;
        }

        let Some(set) = self.workspaces().sets.get(&output) else {
            return FocusResult::None;
        };
        let sticky_layer = &set.sticky_layer;
        let workspace = &set.workspaces[set.active];

        let Some(focused) = (match target {
            KeyboardFocusTarget::Popup(popup) => {
                let Some(toplevel_surface) = (match popup {
                    PopupKind::Xdg(_) => get_popup_toplevel(&popup),
                    PopupKind::InputMethod(_) => unreachable!(),
                }) else {
                    return FocusResult::None;
                };
                sticky_layer
                    .space
                    .elements()
                    .chain(workspace.mapped())
                    .find(|elem| elem.wl_surface().as_deref() == Some(&toplevel_surface))
            }
            KeyboardFocusTarget::Element(elem) => sticky_layer
                .space
                .elements()
                .chain(workspace.mapped())
                .find(|e| *e == &elem),
            KeyboardFocusTarget::Group { .. } => {
                let focus_stack = workspace.focus_stack.get(seat);
                let swap_desc = match overview.active_trigger() {
                    Some(Trigger::KeyboardSwap(_, desc)) => Some(desc.clone()),
                    _ => None,
                };

                return workspace.tiling_layer.next_focus(
                    direction,
                    seat,
                    focus_stack.iter(),
                    swap_desc,
                );
            }
            _ => None,
        })
        .cloned() else {
            return FocusResult::None;
        };

        if focused.handle_focus(seat, direction, None) {
            return FocusResult::Handled;
        }

        if workspace.is_tiled(&focused.active_window()) {
            if focused.is_maximized(false) {
                return FocusResult::None;
            }

            let focus_stack = workspace.focus_stack.get(seat);
            let swap_desc = match overview.active_trigger() {
                Some(Trigger::KeyboardSwap(_, desc)) => Some(desc.clone()),
                _ => None,
            };

            workspace
                .tiling_layer
                .next_focus(direction, seat, focus_stack.iter(), swap_desc)
        } else {
            let floating_layer = &set.workspaces[set.active].floating_layer;

            let geometry = sticky_layer
                .space
                .element_geometry(&focused)
                .or_else(|| floating_layer.space.element_geometry(&focused))
                .unwrap();

            let elements = sticky_layer
                .space
                .elements()
                .chain(floating_layer.space.elements())
                .filter(|elem| *elem != &focused)
                .map(|elem| {
                    (
                        elem,
                        sticky_layer
                            .space
                            .element_geometry(elem)
                            .or_else(|| floating_layer.space.element_geometry(elem))
                            .unwrap(),
                    )
                });

            let next = match direction {
                FocusDirection::Up => elements
                    .filter(|(_, other_geo)| other_geo.loc.y <= geometry.loc.y)
                    .min_by_key(|(_, other_geo)| {
                        let res = geometry.loc.y - other_geo.loc.y;
                        if res.is_positive() { res } else { i32::MAX }
                    }),
                FocusDirection::Down => elements
                    .filter(|(_, other_geo)| other_geo.loc.y > geometry.loc.y)
                    .max_by_key(|(_, other_geo)| {
                        let res = geometry.loc.y - other_geo.loc.y;
                        if res.is_negative() { res } else { i32::MIN }
                    }),
                FocusDirection::Left => elements
                    .filter(|(_, other_geo)| other_geo.loc.x <= geometry.loc.x)
                    .min_by_key(|(_, other_geo)| {
                        let res = geometry.loc.x - other_geo.loc.x;
                        if res.is_positive() { res } else { i32::MAX }
                    }),
                FocusDirection::Right => elements
                    .filter(|(_, other_geo)| other_geo.loc.x > geometry.loc.x)
                    .max_by_key(|(_, other_geo)| {
                        let res = geometry.loc.x - other_geo.loc.x;
                        if res.is_negative() { res } else { i32::MIN }
                    }),
                _ => return FocusResult::None,
            }
            .map(|(other, _)| other);

            next.map(|elem| FocusResult::Some(KeyboardFocusTarget::Element(elem.clone())))
                .unwrap_or(FocusResult::None)
        }
    }

    #[must_use]
    pub fn move_current_element(&mut self, direction: Direction, seat: &Seat<State>) -> MoveResult {
        let Some(output) = seat.focused_output() else {
            return MoveResult::None;
        };
        let workspace = self.active_space(&output).unwrap();
        let focus_stack = workspace.focus_stack.get(seat);
        match focus_stack.last().cloned() {
            Some(FocusTarget::Fullscreen(surface)) => {
                MoveResult::MoveFurther(KeyboardFocusTarget::Fullscreen(surface))
            }
            Some(FocusTarget::Window(mapped)) => {
                let theme = self.theme.clone();
                if let Some(set) = Shell::realm_mut(&mut self.realms, &self.active_realm)
                    .sets
                    .values_mut()
                    .find(|set| set.sticky_layer.mapped().any(|m| &mapped == m))
                {
                    set.sticky_layer.move_current_element(
                        direction,
                        seat,
                        ManagedLayer::Sticky,
                        theme,
                    )
                } else {
                    let theme = self.theme.clone();
                    if mapped
                        .maximized_state
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| state.original_layer == ManagedLayer::Tiling)
                    {
                        self.unmaximize_request(&mapped);
                    }

                    let workspace = self.active_space_mut(&output).unwrap();
                    workspace
                        .floating_layer
                        .move_current_element(direction, seat, ManagedLayer::Floating, theme)
                        .or_else(|| workspace.tiling_layer.move_current_node(direction, seat))
                }
            }
            _ => MoveResult::None,
        }
    }

    pub fn menu_resize_request(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        edge: ResizeEdge,
        edge_snap_threshold: u32,
    ) -> Option<(
        (
            Option<(PointerFocusTarget, Point<f64, Logical>)>,
            Point<i32, Global>,
        ),
        (ResizeGrab, Focus),
    )> {
        if mapped.is_fullscreen(true) || mapped.is_maximized(true) {
            return None;
        }

        let mut start_data = check_grab_preconditions(seat, None, None)?;

        let (floating_layer, geometry) = if let Some(set) = self
            .workspaces_mut()
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set
                .sticky_layer
                .element_geometry(mapped)
                .unwrap()
                .to_global(&set.output);
            (&mut set.sticky_layer, geometry)
        } else {
            let workspace = self.space_for_mut(mapped)?;
            let geometry = workspace
                .element_geometry(mapped)
                .unwrap()
                .to_global(workspace.output());
            (&mut workspace.floating_layer, geometry)
        };

        let new_loc = if edge.contains(ResizeEdge::LEFT) {
            Point::<i32, Global>::from((geometry.loc.x, geometry.loc.y + (geometry.size.h / 2)))
        } else if edge.contains(ResizeEdge::RIGHT) {
            Point::<i32, Global>::from((
                geometry.loc.x + geometry.size.w,
                geometry.loc.y + (geometry.size.h / 2),
            ))
        } else if edge.contains(ResizeEdge::TOP) {
            Point::<i32, Global>::from((geometry.loc.x + (geometry.size.w / 2), geometry.loc.y))
        } else if edge.contains(ResizeEdge::BOTTOM) {
            Point::<i32, Global>::from((
                geometry.loc.x + (geometry.size.w / 2),
                geometry.loc.y + geometry.size.h,
            ))
        } else {
            return None;
        };

        let element_offset = (new_loc - geometry.loc).as_logical();
        let focus = mapped
            .focus_under(element_offset.to_f64(), WindowSurfaceType::ALL, seat)
            .map(|(target, surface_offset)| (target, (surface_offset + element_offset.to_f64())));
        start_data.set_location(new_loc.as_logical().to_f64());
        start_data.set_focus(focus.clone());

        let grab: ResizeGrab = if let Some(grab) = floating_layer.resize_request(
            mapped,
            seat,
            start_data.clone(),
            edge,
            edge_snap_threshold,
            ReleaseMode::Click,
        ) {
            grab.into()
        } else {
            let ws = self.space_for_mut(mapped)?;
            let node_id = mapped.tiling_node_id.lock().unwrap().clone()?;
            let (node, left_up_idx, orientation) = ws.tiling_layer.resize_request(node_id, edge)?;
            ResizeForkGrab::new(
                start_data,
                new_loc.to_f64(),
                node,
                left_up_idx,
                orientation,
                ws.output.downgrade(),
                ReleaseMode::Click,
            )
            .into()
        };

        Some(((focus, new_loc), (grab, Focus::Keep)))
    }

    pub fn maximize_toggle(
        &mut self,
        window: &CosmicMapped,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        // Dispatch on `maximized_state`, not the toplevel's protocol flag: both
        // branches below act on `maximized_state`, so keying off the flag makes a
        // desync unrecoverable (unmaximize finds no state and no-ops, and the flag
        // stays set, so maximize is never reached again).
        let state = *window.maximized_state.lock().unwrap();
        if state.is_none() && window.is_fullscreen(true) {
            return;
        }
        let restore = self.fill_zone(window).and_then(|(layer, zone)| {
            fill_toggle_restore(
                state,
                window.fills_output_zone(),
                layer,
                zone,
                window.min_size().unwrap_or_default(),
            )
        });
        if let Some(restore) = restore {
            *window.maximized_state.lock().unwrap() = Some(restore);
            self.unmaximize_request_with_options(window);
        } else if state.is_some() {
            self.unmaximize_request_with_options(window);
        } else {
            self.maximize_request_with_options(window, seat, true, false, loop_handle);
        }
    }

    /// The layer `mapped` lives in and the work area Fill lays it out in.
    fn fill_zone(&self, mapped: &CosmicMapped) -> Option<(ManagedLayer, Rectangle<i32, Local>)> {
        let (layer, output) = if let Some(set) = self
            .workspaces()
            .sets
            .values()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            (ManagedLayer::Sticky, &set.output)
        } else {
            let workspace = self.space_for(mapped)?;
            let layer = if workspace.is_tiled(&mapped.active_window()) {
                ManagedLayer::Tiling
            } else {
                ManagedLayer::Floating
            };
            (layer, workspace.output())
        };
        let zone = layer_map_for_output(output).non_exclusive_zone();
        Some((
            layer,
            layout::floating::window_zone(zone, mapped.maximized_room()).as_local(),
        ))
    }

    pub fn minimize_request<S>(&mut self, surface: &S)
    where
        CosmicSurface: PartialEq<S>,
    {
        // Parking from a fullscreen desktop takes the window home first, windowed.
        if let Some(loop_handle) = self.fullscreen_desktop_loop(surface) {
            let _ = self.unfullscreen_request(surface, &loop_handle);
        }
        if let Some((set, mapped)) = self.workspaces_mut().sets.values_mut().find_map(|set| {
            let mapped = set
                .sticky_layer
                .mapped()
                .find(|m| &m.active_window() == surface)
                .cloned();
            mapped.map(|m| (set, m))
        }) {
            let to = minimize_rectangle(&set.output, &mapped.active_window());
            let geo = set.sticky_layer.unmap(&mapped, Some(to)).unwrap();
            set.minimized_windows.push(MinimizedWindow::Floating {
                window: mapped.clone(),
                previous: FloatingRestoreData {
                    geometry: geo,
                    output_size: set.output.geometry().size.as_logical(),
                    was_maximized: false,
                    was_snapped: None,
                },
            });
        } else if let Some((workspace, window)) =
            self.workspaces_mut().sets.values_mut().find_map(|set| {
                set.workspaces.iter_mut().find_map(|workspace| {
                    let window = workspace
                        .get_fullscreen_surfaces()
                        .map(|f| f.surface.clone())
                        .chain(workspace.mapped().map(|m| m.active_window()))
                        .find(|s| s == surface);
                    window.map(|s| (workspace, s))
                })
            })
        {
            let to = minimize_rectangle(workspace.output(), &window);
            if let Some(minimized) = workspace.minimize(surface, to) {
                workspace.minimized_windows.push(minimized);
            }
        }
        // Re-evaluate auto-hide — minimizing may leave the workspace empty.
        self.refresh_auto_hide();
    }

    pub fn unminimize_request<S>(
        &mut self,
        surface: &S,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) where
        CosmicSurface: PartialEq<S>,
    {
        if let Some((set, window)) = self.workspaces_mut().sets.values_mut().find_map(|set| {
            set.minimized_windows
                .iter()
                .position(|m| m.windows().any(|s| &s == surface))
                .map(|i| set.minimized_windows.swap_remove(i))
                .map(|window| (set, window))
        }) {
            let MinimizedWindow::Floating { window, previous } = window else {
                unreachable!("None sticky window in WorkspaceSet minimized_windows");
            };

            let from = minimize_rectangle(&set.output, &window.active_window());
            let previous_position =
                previous.position_relative(set.output.geometry().size.as_logical());
            if window.is_stack() {
                window.set_active(surface);
            }
            set.sticky_layer
                .remap_minimized(window, from, previous_position);
        } else {
            let Some((workspace, window)) = self.workspaces_mut().spaces_mut().find_map(|w| {
                w.minimized_windows
                    .iter()
                    .position(|m| m.windows().any(|s| &s == surface))
                    .map(|i| w.minimized_windows.swap_remove(i))
                    .map(|window| (w, window))
            }) else {
                return;
            };

            if window.mapped().is_some_and(|m| m.is_stack()) {
                window.mapped().unwrap().set_active(surface);
            }
            let from = minimize_rectangle(workspace.output(), &window.active_window());
            if let Some((surface, restore, _)) =
                workspace.unminimize(window, from, seat, loop_handle)
            {
                toplevel_leave_output(&surface, &workspace.output);
                toplevel_leave_workspace(&surface, &workspace.handle);
                self.remap_unfullscreened_window(surface, restore, loop_handle);
            }
        }
        // Re-evaluate auto-hide — unminimizing adds a visible window.
        self.refresh_auto_hide();
    }

    pub fn maximize_request(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        animate: bool,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        self.maximize_request_with_options(mapped, seat, animate, false, loop_handle)
    }

    /// Maximize with fade-in animation only (no geometry transition).
    /// Used for windows that start maximized - they appear at full size and fade in.
    pub fn maximize_request_fade_in(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        self.maximize_request_with_options(mapped, seat, true, true, loop_handle)
    }

    /// Maximize with pipelined client-driven resize animation.
    pub fn maximize_request_with_options(
        &mut self,
        mapped: &CosmicMapped,
        seat: &Seat<State>,
        animate: bool,
        fade_in_only: bool,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        // Don't allow maximizing embedded windows
        if mapped
            .windows()
            .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w))
        {
            return;
        }

        self.unminimize_request(&mapped.active_window(), seat, loop_handle);

        // Any realm: a window can open maximized in a workspace that is not on screen.
        let (original_layer, floating_layer, mut original_geometry) = if let Some(set) = self
            .realms
            .values_mut()
            .flat_map(|realm| realm.sets.values_mut())
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set.sticky_layer.element_geometry(mapped).unwrap();
            (ManagedLayer::Sticky, &mut set.sticky_layer, geometry)
        } else if let Some(workspace) = self
            .realms
            .values_mut()
            .flat_map(|realm| realm.spaces_mut())
            .find(|workspace| {
                workspace.mapped().any(|m| m == mapped)
                    || workspace
                        .minimized_windows
                        .iter()
                        .any(|m| m.mapped() == Some(mapped))
            })
        {
            let layer = if workspace.is_tiled(&mapped.active_window()) {
                ManagedLayer::Tiling
            } else {
                ManagedLayer::Floating
            };
            let geometry = workspace.element_geometry(mapped).unwrap();
            (layer, &mut workspace.floating_layer, geometry)
        } else {
            return;
        };

        // If the window has a pending size (e.g., it was created with a specific size
        // but immediately maximized), use that as the original geometry size.
        // This ensures windows that start maximized remember their intended windowed size.
        // A restore cut off half way was still on its way to the size to keep.
        if let Some(restoring_to) = floating_layer.restoring_to(mapped) {
            original_geometry = restoring_to;
        } else if let Some(pending_size) = mapped.pending_size() {
            original_geometry.size = pending_size.as_local();
        }

        let mut state = mapped.maximized_state.lock().unwrap();
        if state.is_none() {
            *state = Some(MaximizedState {
                original_geometry,
                original_layer,
                original_snapped: None,
            });
            std::mem::drop(state);
            if fade_in_only && animate {
                floating_layer.map_maximized_fade_in(mapped.clone(), original_geometry);
            } else if animate {
                floating_layer.start_pipelined_maximize(mapped.clone(), original_geometry);
            } else {
                floating_layer.map_maximized(mapped.clone(), original_geometry, false);
            }
            // Trigger auto-hide for surfaces on the same output.
            self.refresh_auto_hide();
        }
    }

    pub fn unmaximize_request(&mut self, mapped: &CosmicMapped) -> Option<Size<i32, Logical>> {
        self.unmaximize_request_with_options(mapped)
    }

    /// Unmaximize with pipelined client-driven resize animation.
    pub fn unmaximize_request_with_options(
        &mut self,
        mapped: &CosmicMapped,
    ) -> Option<Size<i32, Logical>> {
        if let Some(set) = self.workspaces_mut().sets.values_mut().find(|set| {
            set.sticky_layer.mapped().any(|m| m == mapped)
                || set
                    .minimized_windows
                    .iter()
                    .any(|m| m.mapped().is_some_and(|m| m == mapped))
        }) {
            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(state) = state.take() {
                assert_eq!(state.original_layer, ManagedLayer::Sticky);

                if let Some(minimized) = set
                    .minimized_windows
                    .iter_mut()
                    .find(|m| m.mapped().is_some_and(|m| m == mapped))
                {
                    minimized.unmaximize(state.original_geometry, state.original_snapped);
                } else {
                    set.sticky_layer
                        .start_pipelined_unmaximize(mapped.clone(), state.original_geometry);
                }
                // Trigger auto-hide update after unmaximize.
                self.refresh_auto_hide();
                Some(state.original_geometry.size.as_logical())
            } else {
                None
            }
        } else if let Some(workspace) = self.space_for_mut(mapped) {
            let result = workspace
                .unmaximize_request_with_options(mapped)
                .map(|geo| geo.size.as_logical());
            // Trigger auto-hide update after unmaximize.
            self.refresh_auto_hide();
            result
        } else {
            None
        }
    }

    pub fn resize_request(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: impl Into<Option<Serial>>,
        edges: ResizeEdge,
        edge_snap_threshold: u32,
        client_initiated: bool,
    ) -> Option<(ResizeGrab, Focus)> {
        let serial = serial.into();
        let start_data =
            check_grab_preconditions(seat, serial, client_initiated.then_some(surface))?;
        let mapped = self.element_for_surface(surface).cloned()?;
        if mapped.is_fullscreen(true) || mapped.is_fullscreen(false) || !edges.is_valid() {
            return None;
        }

        if mapped
            .windows()
            .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w))
        {
            return None;
        }

        // Reject duplicate resize requests (e.g. Steam sends two
        // _NET_WM_MOVERESIZE messages). Creating a new grab while one is
        // already active would corrupt the resize state when the old grab's
        // ungrab() overwrites the freshly-set Resizing state.
        if let Some(ResizeState::Resizing(data)) = *mapped.resize_state.lock().unwrap() {
            tracing::warn!(
                app_id = mapped.active_window().app_id(),
                active_edges = ?data.edges,
                requested_edges = ?edges,
                "Rejecting duplicate resize request while resize is already active",
            );
            return None;
        }

        let was_maximized = mapped.maximized_state.lock().unwrap().is_some()
            || mapped.is_maximized(true)
            || mapped.is_maximized(false);

        let floating_layer = if let Some(set) = self
            .workspaces_mut()
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == &mapped))
        {
            &mut set.sticky_layer
        } else {
            let workspace = self.space_for_mut(&mapped)?;
            &mut workspace.floating_layer
        };

        let grab: ResizeGrab = if let Some(grab) = floating_layer.resize_request(
            &mapped,
            seat,
            start_data.clone(),
            edges,
            edge_snap_threshold,
            ReleaseMode::NoMouseButtons,
        ) {
            if was_maximized {
                // Maximized tiled windows live in the floating layer as well
                // as retaining a tiling slot for Restore. Manual resizing is a
                // deliberate switch to floating; do not restore that old slot.
                let has_tiling_node = mapped.tiling_node_id.lock().unwrap().is_some();
                if has_tiling_node && let Some(workspace) = self.space_for_mut(&mapped) {
                    match workspace.tiling_layer.unmap(&mapped, None) {
                        Ok(_) => mapped.output_enter(workspace.output(), mapped.bbox()),
                        Err(error) => tracing::warn!(
                            ?error,
                            "Failed to detach maximized window from tiling during resize"
                        ),
                    }
                }
                self.refresh_auto_hide();
            }
            grab.into()
        } else {
            let ws = self.space_for_mut(&mapped)?;
            let node_id = mapped.tiling_node_id.lock().unwrap().clone()?;
            let (node, left_up_idx, orientation) =
                ws.tiling_layer.resize_request(node_id, edges)?;
            let grab_location = start_data.current_location(seat).as_global();
            ResizeForkGrab::new(
                start_data,
                grab_location,
                node,
                left_up_idx,
                orientation,
                ws.output.downgrade(),
                ReleaseMode::NoMouseButtons,
            )
            .into()
        };

        Some((grab, Focus::Clear))
    }

    pub fn resize(&mut self, seat: &Seat<State>, direction: ResizeDirection, edge: ResizeEdge) {
        let Some(output) = seat.focused_output() else {
            return;
        };
        let (_, idx) = self.workspaces().active_num(&output);
        let Some(focused) = seat.get_keyboard().unwrap().current_focus() else {
            return;
        };
        let amount = (self
            .resize_state
            .take()
            .map(|(_, _, _, amount, _, _)| amount)
            .unwrap_or(10)
            + 2)
        .min(20);

        if self
            .workspaces_mut()
            .sets
            .get_mut(&output)
            .unwrap()
            .sticky_layer
            .resize(&focused, direction, edge, amount)
        {
            self.resize_state = Some((focused, direction, edge, amount, idx, output));
        } else if let Some(workspace) = self.workspaces_mut().get_mut(idx, &output)
            && workspace.resize(&focused, direction, edge, amount)
        {
            self.resize_state = Some((focused, direction, edge, amount, idx, output));
        }
    }

    pub fn finish_resize(&mut self, direction: ResizeDirection, edge: ResizeEdge) {
        if let Some((old_focused, old_direction, old_edge, _, idx, output)) =
            self.resize_state.take()
            && old_direction == direction
            && old_edge == edge
        {
            let Some(toplevel) = old_focused.toplevel() else {
                return;
            };
            let Some(mapped) = self
                .workspaces()
                .sets
                .values()
                .find_map(|set| {
                    set.sticky_layer
                        .mapped()
                        .find(|m| m.has_surface(&toplevel, WindowSurfaceType::TOPLEVEL))
                })
                .cloned()
                .or_else(|| {
                    let workspace = self.workspaces().get(idx, &output).unwrap();
                    workspace
                        .mapped()
                        .find(|m| m.has_surface(&toplevel, WindowSurfaceType::TOPLEVEL))
                        .cloned()
                })
            else {
                return;
            };

            let mut resize_state = mapped.resize_state.lock().unwrap();
            if let Some(ResizeState::Resizing(data)) = *resize_state {
                mapped.set_resizing(false);
                *resize_state = Some(ResizeState::WaitingForCommit(data));
            }
        }
    }

    #[must_use]
    pub fn toggle_stacking(
        &mut self,
        seat: &Seat<State>,
        window: &CosmicMapped,
    ) -> Option<KeyboardFocusTarget> {
        if let Some(set) = self
            .workspaces_mut()
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == window))
        {
            let workspace = &mut set.workspaces[set.active];
            set.sticky_layer
                .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
        } else if let Some(workspace) = self.space_for_mut(window) {
            if workspace.tiling_layer.mapped().any(|(m, _)| m == window) {
                workspace
                    .tiling_layer
                    .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
            } else if workspace.floating_layer.mapped().any(|w| w == window) {
                workspace
                    .floating_layer
                    .toggle_stacking(window, workspace.focus_stack.get_mut(seat))
            } else {
                None
            }
        } else {
            None
        }
    }

    #[must_use]
    pub fn toggle_stacking_focused(
        &mut self,
        seat: &Seat<State>,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        let focused_output = seat.focused_output()?;
        let set = self.workspaces_mut().sets.get_mut(&focused_output)?;
        let workspace = &mut set.workspaces[set.active];

        if matches!(
            seat.get_keyboard().unwrap().current_focus(),
            Some(KeyboardFocusTarget::Fullscreen(_))
        ) {
            return None;
        }

        let maybe_window = workspace.focus_stack.get(seat).iter().next().cloned();
        if let Some(FocusTarget::Window(window)) = maybe_window {
            let was_maximized = window.is_maximized(false);
            if was_maximized {
                workspace.unmaximize_request(&window);
            }

            let res = if set.sticky_layer.mapped().any(|m| m == &window) {
                set.sticky_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else if workspace.tiling_layer.mapped().any(|(m, _)| m == &window) {
                workspace
                    .tiling_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else if workspace.floating_layer.mapped().any(|w| w == &window) {
                workspace
                    .floating_layer
                    .toggle_stacking_focused(seat, workspace.focus_stack.get_mut(seat))
            } else {
                None
            };

            if was_maximized && let Some(KeyboardFocusTarget::Element(mapped)) = res.as_ref() {
                self.maximize_request(mapped, seat, false, loop_handle);
            }

            res
        } else {
            None
        }
    }

    pub fn toggle_sticky(&mut self, seat: &Seat<State>, mapped: &CosmicMapped) {
        // clean from focus-stacks
        for workspace in Shell::realm_mut(&mut self.realms, &self.active_realm).spaces_mut() {
            for seat in self.seats.iter() {
                let mut stack = workspace.focus_stack.get_mut(seat);
                stack.remove(mapped);
            }
        }

        if let Some(workspace) = self.space_for_mut(mapped) {
            let previous_layer = if workspace.is_tiled(&mapped.active_window()) {
                workspace.toggle_floating_window(seat, mapped);
                ManagedLayer::Tiling
            } else {
                ManagedLayer::Floating
            };
            let Some(geometry) = workspace.element_geometry(mapped) else {
                return;
            };
            workspace.unmap_element(mapped);

            *mapped.previous_layer.lock().unwrap() = Some(previous_layer);
            let output = workspace.output().clone();
            let handle = workspace.handle;

            for (window, _) in mapped.windows() {
                window.set_sticky(true);
                toplevel_leave_workspace(&window, &handle);
            }

            let set = self.workspaces_mut().sets.get_mut(&output).unwrap();
            set.sticky_layer.map(mapped.clone(), geometry.loc);

            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(MaximizedState {
                original_geometry,
                original_layer: _,
                original_snapped,
            }) = *state
            {
                *state = Some(MaximizedState {
                    original_geometry,
                    original_layer: ManagedLayer::Sticky,
                    original_snapped,
                });
                std::mem::drop(state);
                set.workspaces[set.active].floating_layer.map_maximized(
                    mapped.clone(),
                    geometry,
                    false,
                );
            }
        } else if let Some(set) = self
            .workspaces_mut()
            .sets
            .values_mut()
            .find(|set| set.sticky_layer.mapped().any(|m| m == mapped))
        {
            let geometry = set.sticky_layer.unmap(mapped, None).unwrap();

            let workspace = &mut set.workspaces[set.active];
            for (window, _) in mapped.windows() {
                toplevel_enter_workspace(&window, &workspace.handle);
                window.set_sticky(false);
            }
            let previous_layer = mapped
                .previous_layer
                .lock()
                .unwrap()
                .take()
                .unwrap_or(ManagedLayer::Floating);

            match previous_layer {
                ManagedLayer::Tiling if workspace.tiling_enabled => {
                    let focus_stack = workspace.focus_stack.get(seat);
                    workspace
                        .tiling_layer
                        .map(mapped.clone(), Some(focus_stack.iter()), None);
                }
                ManagedLayer::Sticky => unreachable!(),
                _ => workspace.floating_layer.map(mapped.clone(), geometry.loc),
            }

            let mut state = mapped.maximized_state.lock().unwrap();
            if let Some(MaximizedState {
                original_geometry,
                original_layer: _,
                original_snapped,
            }) = *state
            {
                *state = Some(MaximizedState {
                    original_geometry,
                    original_layer: previous_layer,
                    original_snapped,
                });
                std::mem::drop(state);
                workspace
                    .floating_layer
                    .map_maximized(mapped.clone(), geometry, false);
            }
        }

        self.append_focus_stack(mapped.clone(), seat);
    }

    pub fn toggle_sticky_current(&mut self, seat: &Seat<State>) {
        if matches!(
            seat.get_keyboard().unwrap().current_focus(),
            Some(KeyboardFocusTarget::Fullscreen(_))
        ) {
            return;
        }
        let set = self
            .workspaces_mut()
            .sets
            .get_mut(&seat.active_output())
            .unwrap();
        let workspace = &mut set.workspaces[set.active];

        let maybe_window = workspace.focus_stack.get(seat).iter().next().cloned();
        if let Some(FocusTarget::Window(mapped)) = maybe_window {
            self.toggle_sticky(seat, &mapped);
        }
    }

    #[must_use]
    pub fn fullscreen_request<S>(
        &mut self,
        surface: &S,
        output: Output,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        self.fullscreen_request_on(surface, output, loop_handle, None)
    }

    /// Fullscreen `surface` on `desktop`, or on the active desktop of `output`.
    fn fullscreen_request_on<S>(
        &mut self,
        surface: &S,
        output: Output,
        loop_handle: &LoopHandle<'static, State>,
        desktop: Option<WorkspaceHandle>,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        let mapped = self.element_for_surface(surface).cloned()?;

        // Don't allow fullscreening embedded windows
        if mapped
            .windows()
            .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w))
        {
            return None;
        }

        let seat = self.seats.last_active().clone();
        let window;

        if let Some((old_output, set)) = self
            .workspaces_mut()
            .sets
            .iter_mut()
            .find(|(_, set)| set.sticky_layer.mapped().any(|m| m == &mapped))
        {
            let mut from = set.sticky_layer.element_geometry(&mapped).unwrap();
            let mut was_maximized = false;
            let mut restore_state = None;
            let was_stack = mapped.is_stack();
            window = if let Some(stack) = mapped.stack_ref()
                && stack.len() > 1
            {
                let idx = stack.surfaces().position(|s| &s == surface)?;
                let surface = stack.remove_idx(idx)?;
                restore_state = Some(FullscreenRestoreState::Stack {
                    state: StackRestoreData {
                        stack: mapped.key(),
                        idx,
                    },
                });
                surface
            } else {
                // Must be set before `map_internal`/`unmap` below, as both may call
                // intermediate `configure()`, which would send a configure event without the
                // fullscreen state, causing clients like Chromium to cancel the transition.
                mapped.set_fullscreen(surface, true);

                if let Some(state) = mapped.maximized_state.lock().unwrap().take() {
                    mapped.set_maximized(false);
                    set.sticky_layer.map_internal(
                        mapped.clone(),
                        Some(state.original_geometry.loc),
                        Some(state.original_geometry.size.as_logical()),
                        None,
                    );
                    was_maximized = true;
                }

                from = set.sticky_layer.unmap(&mapped, None).unwrap();
                mapped.active_window()
            };

            toplevel_leave_output(&window, old_output);
            let old_output = old_output.downgrade();
            let workspace_handle =
                desktop.unwrap_or_else(|| self.active_space(&output).unwrap().handle);
            toplevel_enter_output(&window, &output);
            toplevel_enter_workspace(&window, &workspace_handle);

            let workspace = self
                .workspaces_mut()
                .space_for_handle_mut(&workspace_handle)
                .unwrap();
            workspace.map_fullscreen(
                &window,
                &seat,
                Some(restore_state.unwrap_or(FullscreenRestoreState::Sticky {
                    output: old_output,
                    state: FloatingRestoreData {
                        geometry: from,
                        output_size: workspace.output.geometry().size.as_logical(),
                        was_maximized,
                        was_snapped: None,
                    },
                    was_stack,
                })),
                Some(from),
                loop_handle,
            );
        } else {
            let beside_game = self.launcher_desktop_beside_game(&mapped.active_window(), &output);
            let workspace = self.space_for_mut(&mapped)?;
            if mapped.is_minimized() {
                // TODO: Rewrite the `MinimizedWindow` to restore to fullscreen
                return None;
            }

            // Must be set before `unmap_surface()`.
            // `Workspace::unmap_surface` may call intermediate `configure()` internally, which would send
            // a configure event without the fullscreen state, causing clients like Chromium to cancel the transition.
            mapped.set_fullscreen(surface, true);

            let from = workspace.element_geometry(&mapped).unwrap();
            let (surface, state) = workspace.unmap_surface(surface).unwrap();
            window = surface;
            let handle = workspace.handle;

            toplevel_leave_output(&window, &workspace.output);
            toplevel_leave_workspace(&window, &workspace.handle);

            let workspace = match beside_game.or(desktop) {
                Some(desktop) => self.space_for_handle_any_realm_mut(&desktop).unwrap(),
                None => self.active_space_mut(&output).unwrap(),
            };
            toplevel_enter_output(&window, &output);
            toplevel_enter_workspace(&window, &workspace.handle);

            workspace.map_fullscreen(
                &window,
                &seat,
                match state {
                    WorkspaceRestoreData::Floating(floating_state) => {
                        Some(FullscreenRestoreState::Floating {
                            workspace: handle,
                            state: floating_state,
                            was_stack: mapped.is_stack(),
                        })
                    }
                    WorkspaceRestoreData::Tiling(tiling_state) => {
                        Some(FullscreenRestoreState::Tiling {
                            workspace: handle,
                            state: tiling_state,
                            was_stack: mapped.is_stack(),
                        })
                    }
                    WorkspaceRestoreData::Stack(stack_state) => {
                        Some(FullscreenRestoreState::Stack { state: stack_state })
                    }
                    WorkspaceRestoreData::Fullscreen(_) => unreachable!(),
                },
                Some(from),
                loop_handle,
            );
        };

        // Trigger auto-hide for surfaces on the same output.
        self.refresh_auto_hide();

        crate::dbus::game_mode::note_filled(&window, loop_handle);
        Some(KeyboardFocusTarget::Fullscreen(window))
    }

    pub fn unfullscreen_request<S>(
        &mut self,
        surface: &S,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        let maybe_workspace = self.workspaces_mut().iter_mut().find_map(|(_, s)| {
            s.workspaces
                .iter_mut()
                .find(|w| w.get_fullscreen_surfaces().any(|f| &f.surface == surface))
        });

        if let Some(workspace) = maybe_workspace {
            let (old_fullscreen, restore, _) =
                workspace.remove_fullscreen_surface(surface).unwrap();
            toplevel_leave_output(&old_fullscreen, &workspace.output);
            toplevel_leave_workspace(&old_fullscreen, &workspace.handle);

            let window = self.remap_unfullscreened_window(old_fullscreen, restore, loop_handle);
            // Trigger auto-hide update after un-fullscreen.
            self.refresh_auto_hide();
            Some(KeyboardFocusTarget::Element(window))
        } else {
            None
        }
    }

    /// The same for the person, who wants an ordinary window: a game stays one when it is asked for.
    pub fn leave_fullscreen(
        &mut self,
        surface: &CosmicSurface,
        loop_handle: &LoopHandle<'static, State>,
    ) -> Option<KeyboardFocusTarget> {
        let target = self.unfullscreen_request(surface, loop_handle)?;
        crate::dbus::game_mode::note_windowed(surface);
        Some(target)
    }

    /// Bring `window`'s own fullscreen desktop, hidden on another screen, to `to`, the screen
    /// that asked for it. Returns its index there for the caller to show. One on screen and a
    /// game stay put.
    pub fn bring_own_desktop_to(
        &mut self,
        window: &CosmicSurface,
        to: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<usize> {
        if self.game_mode_claims(window) {
            return None;
        }
        let (desktop, idx) = self
            .workspaces_mut()
            .move_own_desktop(window, to, workspace_state)?;
        // Sized for the screen it left until configured again.
        let keep = self.game_mode.spoof_requested.as_ref().map(|r| &r.surface);
        if let Some(space) = self.workspaces().space_for_handle(&desktop) {
            space.refit_fullscreen(keep, RefitPass::Output);
            space.refit_fullscreen(keep, RefitPass::Xwayland { rescaled: &[] });
        }
        self.refresh_removable(workspace_state);
        tracing::debug!(app_id = %window.app_id(), output = to.name(), "own desktop brought to the asking screen");
        Some(idx)
    }

    /// Fullscreen `surface` on a desktop of its own, minted right after the one
    /// on screen and named after the window. Leaving fullscreen, parking or
    /// closing brings it home ([`Self::settle_fullscreen_desktops`]). Where
    /// that cannot apply, fullscreen stays in place.
    #[must_use]
    pub fn fullscreen_on_own_desktop<S>(
        &mut self,
        surface: &S,
        output: Output,
        loop_handle: &LoopHandle<'static, State>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<KeyboardFocusTarget>
    where
        CosmicSurface: PartialEq<S>,
    {
        let Some((window, home)) = self.fullscreen_home(surface, &output) else {
            return self.fullscreen_request(surface, output, loop_handle);
        };
        let idx = self.workspaces().sets.get(&output)?.active + 1;
        let desktop = self.mint_fullscreen_desktop(&window, &output, idx, home, workspace_state)?;
        let Some(target) =
            self.fullscreen_request_on(surface, output.clone(), loop_handle, Some(desktop))
        else {
            self.workspaces_mut()
                .fullscreen_desktops
                .retain(|f| f.desktop != desktop);
            self.discard_desktop(&output, idx, workspace_state);
            return None;
        };
        let _ = self.activate(
            &output,
            idx,
            WorkspaceDelta::new_fullscreen(true),
            workspace_state,
        );
        self.refresh_removable(workspace_state);
        Some(target)
    }

    /// A desktop for `window` at `idx` of `output`, named after it, that folds
    /// back into `home` once it leaves fullscreen.
    fn mint_fullscreen_desktop(
        &mut self,
        window: &CosmicSurface,
        output: &Output,
        idx: usize,
        home: WorkspaceHandle,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let realm = self.workspaces_mut();
        let desktop = insert_desktop(
            &mut realm.sets,
            realm.mode,
            output,
            idx,
            &fullscreen_desktop_name(window.title(), || {
                crate::utils::screenshot::app_name(&window.app_id())
            }),
            workspace_state,
        )?;
        realm.fullscreen_desktops.push(FullscreenDesktop {
            window: window.clone(),
            desktop,
            home,
        });
        Some(desktop)
    }

    /// Drop the desktop at `idx` of `output` again, on every output where desktops span them.
    fn discard_desktop(
        &mut self,
        output: &Output,
        idx: usize,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let realm = self.workspaces();
        let handles: Vec<WorkspaceHandle> = realm
            .sets
            .iter()
            .filter(|(o, _)| realm.mode == WorkspaceMode::Global || *o == output)
            .filter_map(|(_, set)| set.workspaces.get(idx).map(|w| w.handle))
            .collect();
        for handle in handles {
            self.remove_desktop(&handle, workspace_state);
        }
    }

    /// The window and its home, when fullscreen may give it a desktop: an
    /// ordinary window on `output`, with no game there.
    fn fullscreen_home<S>(
        &self,
        surface: &S,
        output: &Output,
    ) -> Option<(CosmicSurface, WorkspaceHandle)>
    where
        CosmicSurface: PartialEq<S>,
    {
        let realm = self.workspaces();
        if !fullscreen_moves_to_own_desktop(
            crate::dbus::workspaces::enabled(),
            self.game_mode.active && self.game_mode.output.as_ref() == Some(output),
        ) {
            return None;
        }
        let set = realm.sets.get(output)?;
        let mapped = self.element_for_surface(surface)?;
        let (window, _) = mapped.windows().find(|(w, _)| w == surface)?;
        if mapped.is_minimized()
            || mapped
                .windows()
                .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w))
        {
            return None;
        }
        // A sticky window has no desktop of its own; it goes back to the one on screen.
        let home = match self.space_for(mapped) {
            // Alone on its desktop it already has one of its own, as a window
            // opening fullscreen keeps an empty one.
            Some(workspace) if !opens_on_own_desktop(true, workspace.len() > 1) => return None,
            Some(workspace) => workspace.handle,
            None if set.sticky_layer.mapped().any(|m| m == mapped) => {
                set.workspaces.get(set.active)?.handle
            }
            None => return None,
        };
        set.workspaces
            .iter()
            .any(|w| w.handle == home)
            .then_some((window, home))
    }

    /// Bring fullscreen desktops whose window left back to where they came
    /// from: show the home while one is on screen, then fold it — and any
    /// window opened on it — into the home and drop it.
    pub fn settle_fullscreen_desktops(
        &mut self,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let seats: Vec<Seat<State>> = self.seats.iter().cloned().collect();
        let games = self.game_desktops();
        let mut show = Vec::new();
        for (realm_id, realm) in self.realms.iter_mut() {
            let on_screen = *realm_id == self.active_realm;
            let entries = std::mem::take(&mut realm.fullscreen_desktops);
            for mut entry in entries {
                let found = realm.sets.iter().find_map(|(output, set)| {
                    let idx = set
                        .workspaces
                        .iter()
                        .position(|w| w.handle == entry.desktop)?;
                    Some((output.clone(), idx))
                });
                let Some((output, idx)) = found else {
                    continue;
                };
                let set = &realm.sets[&output];
                let workspace = &set.workspaces[idx];
                let owner_here = entry.window.alive()
                    && workspace
                        .get_fullscreen_surfaces()
                        .any(|f| f.surface == entry.window);
                // While the window is here another desktop can still come.
                if let Some(home) = off_game::set_home_off_game(set, idx, &entry.home, &games)
                    && (home != entry.desktop || !owner_here)
                {
                    entry.home = home;
                }
                let step = fullscreen_desktop_step(FullscreenDesktopFacts {
                    owner_here,
                    leaving: workspace
                        .fullscreen_surfaces
                        .iter()
                        .any(|f| f.ended_at.is_some()),
                    desktop: idx,
                    home: set.workspaces.iter().position(|w| w.handle == entry.home),
                    len: set.workspaces.len(),
                    active: set.active,
                    previously_active: set.previously_active.map(|(previous, _)| previous),
                    on_screen,
                });
                match step {
                    FullscreenDesktopStep::Keep | FullscreenDesktopStep::Wait => {
                        realm.fullscreen_desktops.push(entry);
                    }
                    FullscreenDesktopStep::Show(home) => {
                        show.push((output, home));
                        realm.fullscreen_desktops.push(entry);
                    }
                    FullscreenDesktopStep::Release => {
                        // It goes by its number again, not the window's title.
                        let set = realm.sets.get_mut(&output).unwrap();
                        set.workspaces[idx].name = None;
                        set.update_workspace_idxs(workspace_state);
                    }
                    FullscreenDesktopStep::Fold(into) => {
                        let Some(into) = fold_desktop(
                            &mut realm.sets[&output],
                            idx,
                            Some(&entry.home),
                            into,
                            workspace_state,
                            &seats,
                        ) else {
                            continue;
                        };
                        if realm.mode == WorkspaceMode::Global {
                            for (_, set) in realm.sets.iter_mut().filter(|(o, _)| **o != output) {
                                fold_desktop(set, idx, None, into, workspace_state, &seats);
                            }
                        }
                    }
                }
            }
        }
        for (output, idx) in show {
            let _ = self.activate(
                &output,
                idx,
                WorkspaceDelta::new_fullscreen(false),
                workspace_state,
            );
        }
    }

    /// Name each fullscreen desktop after its window's title, which can arrive after the
    /// window maps, on every output when desktops span them.
    fn name_fullscreen_desktops(&mut self, workspace_state: &mut WorkspaceUpdateGuard<'_, State>) {
        for realm in self.realms.values_mut() {
            for entry in &realm.fullscreen_desktops {
                let title = entry.window.title();
                if title.trim().is_empty() {
                    continue;
                }
                let Some(idx) = realm.sets.values().find_map(|set| {
                    set.workspaces
                        .iter()
                        .position(|w| w.handle == entry.desktop)
                }) else {
                    continue;
                };
                for set in realm.sets.values_mut() {
                    let Some(workspace) = set.workspaces.get_mut(idx).filter(|w| {
                        realm.mode == WorkspaceMode::Global || w.handle == entry.desktop
                    }) else {
                        continue;
                    };
                    if workspace.name.as_deref() != Some(title.as_str()) {
                        workspace_state.set_workspace_name(&workspace.handle, title.as_str());
                        workspace.name = Some(title.clone());
                    }
                }
            }
        }
    }

    /// The desktops of `surface`'s output it may move to, for the Move to Desktop chooser.
    pub fn move_choices(&self, surface: &CosmicSurface) -> Option<Vec<DesktopChoice>> {
        let (current, output) = self.workspace_for_surface(&*surface.wl_surface()?)?;
        let realm = self.workspaces();
        let desktops: Vec<_> = realm
            .sets
            .get(&output)?
            .workspaces
            .iter()
            .map(|w| {
                let windows = w.mapped().map(|m| m.windows().count()).sum::<usize>()
                    + w.minimized_windows
                        .iter()
                        .map(|m| m.windows().count())
                        .sum::<usize>()
                    + w.get_fullscreen_surfaces().count();
                (w.handle, w.name.clone(), windows)
            })
            .collect();
        // A game's desktop shows only the game.
        let mut choices = desktop_choices(&desktops, &current, realm.dynamic);
        choices.retain(|to| to.current || !self.game_desktop_refuses(surface, &to.handle));
        Some(choices)
    }

    /// Where the chooser says the window is: the workspace and desktop on screen.
    pub fn move_source(&self, surface: &CosmicSurface) -> Option<String> {
        let (current, _) = self.workspace_for_surface(&*surface.wl_surface()?)?;
        let desktop = self
            .move_choices(surface)?
            .into_iter()
            .find(|choice| choice.handle == current)?
            .label;
        Some(match &self.active_workspace_name {
            Some(workspace) => format!("{workspace} · {desktop}"),
            None => desktop,
        })
    }

    /// Move `surface` to desktop `to`, or to a new one, and follow it there.
    /// Returns the focus to give and the destination's name.
    pub fn move_to_desktop(
        &mut self,
        surface: &CosmicSurface,
        seat: &Seat<State>,
        to: Option<WorkspaceHandle>,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
        evlh: &LoopHandle<'static, State>,
    ) -> Option<(KeyboardFocusTarget, String)> {
        let (from, output) = self.workspace_for_surface(&*surface.wl_surface()?)?;
        let to = match to {
            Some(to) => to,
            None => self.desktop_for_new_move(&output, workspace_state)?,
        };
        if to == from {
            return None;
        }
        let (target, _) = self.move_window(
            Some(seat),
            surface,
            &from,
            &to,
            true,
            None,
            workspace_state,
            evlh,
        )?;
        let set = self.workspaces().sets.get(&output)?;
        let idx = set.workspaces.iter().position(|w| w.handle == to)?;
        Some((
            target,
            desktop_label(idx, set.workspaces[idx].name.as_deref()),
        ))
    }

    /// "New desktop": the spare that dynamic desktops keep, or one added at the end.
    fn desktop_for_new_move(
        &mut self,
        output: &Output,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) -> Option<WorkspaceHandle> {
        let realm = self.workspaces_mut();
        let set = realm.sets.get(output)?;
        if realm.dynamic
            && set.workspaces.len() > 1
            && let Some(spare) = set.workspaces.last().filter(|w| w.is_empty())
        {
            return Some(spare.handle);
        }
        let global = realm.mode == WorkspaceMode::Global;
        for (o, set) in realm.sets.iter_mut() {
            if global || o == output {
                set.add_empty_workspace(workspace_state);
            }
        }
        realm.sets.get(output)?.workspaces.last().map(|w| w.handle)
    }

    /// Whether `surface` is fullscreen on a desktop of its own, with a handle to
    /// the loop that rebuilds its window when it comes home.
    fn fullscreen_desktop_loop<S>(&self, surface: &S) -> Option<LoopHandle<'static, State>>
    where
        CosmicSurface: PartialEq<S>,
    {
        let realm = self.workspaces();
        let entry = realm
            .fullscreen_desktops
            .iter()
            .find(|entry| &entry.window == surface)?;
        realm
            .space_for_handle(&entry.desktop)?
            .get_fullscreen_surfaces()
            .find(|f| &f.surface == surface)
            .map(|f| f.halo.loop_handle())
    }

    pub fn update_toolkit(
        &mut self,
        toolkit: crate::toolkit_config::ToolkitConfig,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        let mut container = crate::toolkit_config::TOOLKIT_CONFIG.write().unwrap();
        if *container != toolkit {
            *container = toolkit;
            drop(container);
            self.refresh(xdg_activation_state, workspace_state);
            self.workspaces_mut().force_redraw();
        }
    }

    pub fn set_theme(
        &mut self,
        theme: crate::comp_theme::CompTheme,
        xdg_activation_state: &XdgActivationState,
        workspace_state: &mut WorkspaceUpdateGuard<'_, State>,
    ) {
        self.theme = theme.clone();
        self.refresh(xdg_activation_state, workspace_state);

        // Update all mapped windows (SSDs, tab bars, etc.)
        self.workspaces_mut().set_theme(theme.clone());

        // Update transient shell UI elements
        if let Some(cue) = &mut self.arrival_cue {
            cue.set_theme(theme.clone());
        }
        if let Some(ref indicator) = self.swap_indicator {
            indicator.set_theme(theme.clone());
        }
        if let Some(ref indicator) = self.resize_indicator {
            indicator.set_theme(theme.clone());
        }

        for output in self.outputs() {
            overview::set_theme(output, &theme);
        }
        for seat in self.seats.iter() {
            grabs::set_open_menu_theme(seat, &theme);
        }

        // Update zoom UI elements on all outputs
        if self.zoom_state.is_some() {
            for output in self.outputs().cloned().collect::<Vec<_>>() {
                if let Some(state) = output.user_data().get::<Mutex<OutputZoomState>>() {
                    state.lock().unwrap().element.set_theme(theme.clone());
                }
            }
        }
    }

    pub fn theme(&self) -> &crate::comp_theme::CompTheme {
        &self.theme
    }

    pub fn update_tiling_exceptions<'a, I>(&mut self, exceptions: I)
    where
        I: Iterator<Item = &'a ApplicationException>,
    {
        self.tiling_exceptions = layout::TilingExceptions::new(exceptions);
    }

    pub fn take_presentation_feedback(
        &self,
        output: &Output,
        render_element_states: &RenderElementStates,
    ) -> OutputPresentationFeedback {
        let render_element_states = &self.game_render_states(render_element_states);
        let mut output_presentation_feedback = OutputPresentationFeedback::new(output);

        // The game-mode overlay (the QAM / launcher composited over the game)
        // lives on its OWN workspace, so the active-space walk below never
        // reaches it either. `send_frames` drives it explicitly; so must this.
        if self.game_mode.overlay_active
            && self.game_mode.output.as_ref() == Some(output)
            && let Some(overlay) = self.game_mode.overlay_surface.as_ref()
        {
            overlay.take_presentation_feedback(
                &mut output_presentation_feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(
                        surface,
                        None,
                        render_element_states,
                    )
                },
            );
        }

        // Sticky windows and fullscreen surfaces are NOT in `Workspace::mapped()`
        // — sticky ones live on the workspace *set*, and going fullscreen unmaps
        // a window from the floating/tiling layers into `fullscreen_surfaces`.
        //
        // Missing them here does not merely skip a frame: their presentation
        // callbacks are never drained, so `presented()` is called over an empty
        // list and the client's request sits until its next commit supersedes
        // it — arriving as `discarded`. A fullscreen client therefore gets
        // `presented` exactly never, which is enough to wedge one that waits on
        // presentation timing (Chromium stops retiring callbacks and eventually
        // aborts on its own buffer limit).
        //
        // `Common::send_frames` walks both of these; this must stay in step
        // with it. Surfaces belonging to another output are filtered inside
        // smithay by the `surface_primary_scanout_output` check.
        if let Some(set) = self.workspaces().sets.get(output) {
            set.sticky_layer.mapped().for_each(|mapped| {
                mapped.active_window().take_presentation_feedback(
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            });
        }

        if let Some(active) = self.active_space(output) {
            for fullscreen in active.get_fullscreen_surfaces() {
                fullscreen.surface.take_presentation_feedback(
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            }

            active.mapped().for_each(|mapped| {
                mapped.active_window().take_presentation_feedback(
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                );
            });
        }

        self.override_redirect_windows.iter().for_each(|or| {
            if let Some(wl_surface) = or.wl_surface() {
                take_presentation_feedback_surface_tree(
                    &wl_surface,
                    &mut output_presentation_feedback,
                    surface_primary_scanout_output,
                    |surface, _| {
                        surface_presentation_feedback_flags_from_states(
                            surface,
                            None,
                            render_element_states,
                        )
                    },
                )
            }
        });
        for surface in self.pip.surfaces() {
            take_presentation_feedback_surface_tree(
                surface,
                &mut output_presentation_feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(
                        surface,
                        None,
                        render_element_states,
                    )
                },
            )
        }

        let map = smithay::desktop::layer_map_for_output(output);
        // Mirroring drops the output from `sets` while its surface thread may still be
        // mid-redraw with `mirroring` unset, so the set can be gone here too.
        let namespace = self
            .workspaces()
            .sets
            .get(output)
            .or(self.workspaces().backup_set.as_ref())
            .map(|set| set.active);
        for layer_surface in map.layers() {
            layer_surface.take_presentation_feedback(
                &mut output_presentation_feedback,
                surface_primary_scanout_output,
                |surface, _| {
                    surface_presentation_feedback_flags_from_states(
                        surface,
                        namespace,
                        render_element_states,
                    )
                },
            );
        }

        output_presentation_feedback
    }

    /// Every mapped element in every realm, not only the one on screen.
    pub fn mapped_everywhere(&self) -> impl Iterator<Item = &CosmicMapped> {
        self.realms
            .values()
            .flat_map(|realm| realm.iter())
            .flat_map(|(_, set)| {
                set.sticky_layer
                    .mapped()
                    .chain(set.minimized_windows.iter().flat_map(|m| m.mapped()))
                    .chain(set.workspaces.iter().flat_map(|w| {
                        w.mapped()
                            .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                    }))
            })
    }

    pub fn mapped(&self) -> impl Iterator<Item = &CosmicMapped> {
        self.workspaces().iter().flat_map(|(_, set)| {
            set.sticky_layer
                .mapped()
                .chain(set.minimized_windows.iter().flat_map(|m| m.mapped()))
                .chain(set.workspaces.iter().flat_map(|w| {
                    w.mapped()
                        .chain(w.minimized_windows.iter().flat_map(|m| m.mapped()))
                }))
        })
    }
}

fn workspace_set_idx(
    state: &mut WorkspaceUpdateGuard<'_, State>,
    idx: u8,
    handle: &WorkspaceHandle,
    name: Option<&str>,
) {
    state.set_workspace_name(handle, name.unwrap_or(&format!("{}", idx)));
    state.set_workspace_coordinates(handle, &[idx as u32]);
}

pub fn check_grab_preconditions(
    seat: &Seat<State>,
    serial: Option<Serial>,
    client_initiated: Option<&WlSurface>,
) -> Option<GrabStartData> {
    use smithay::reexports::wayland_server::Resource;

    let pointer = seat.get_pointer().unwrap();
    let touch = seat.get_touch().unwrap();

    let start_data =
        if serial.is_some_and(|serial| touch.has_grab(serial)) {
            GrabStartData::Touch(touch.grab_start_data().unwrap())
        } else {
            GrabStartData::Pointer(pointer.grab_start_data().unwrap_or_else(|| {
                PointerGrabStartData {
                    focus: pointer.current_focus().map(|f| (f, Point::from((0., 0.)))),
                    button: 0x110,
                    location: pointer.current_location(),
                }
            }))
        };

    if let Some(surface) = client_initiated {
        // The very press that the program names must still hold the window.
        if serial.is_none_or(|serial| press::held(seat, serial) != Some(serial)) {
            return None;
        }

        // If the focus was for a different surface, ignore the request.
        if start_data.focus().is_none()
            || !start_data.focus().unwrap().0.same_client_as(&surface.id())
        {
            return None;
        }
    }

    Some(start_data)
}

/// The state Fill's toggle restores a window from, or `None` to fill it. A window that fills
/// its work area without a state, as a resize can leave it, restores too: filling it again
/// would change nothing. A restore never lands on a rectangle that still fills the area.
fn fill_toggle_restore(
    state: Option<MaximizedState>,
    fills_zone: bool,
    layer: ManagedLayer,
    zone: Rectangle<i32, Local>,
    min: Size<i32, Logical>,
) -> Option<MaximizedState> {
    let mut state = match state {
        Some(state) => state,
        None if fills_zone && layer != ManagedLayer::Tiling => MaximizedState {
            original_geometry: zone,
            original_layer: layer,
            original_snapped: None,
        },
        None => return None,
    };
    let original = state.original_geometry;
    // A tiled window goes back to its tile, whatever its size.
    if state.original_layer != ManagedLayer::Tiling
        && original.size.w >= zone.size.w
        && original.size.h >= zone.size.h
    {
        // The size a drag away from the top gives it, centred.
        let (n, d) = DRAG_UNMAXIMIZE_FRACTION;
        let size = Size::from((
            (zone.size.w * n / d).max(min.w).min(zone.size.w),
            (zone.size.h * n / d).max(min.h).min(zone.size.h),
        ));
        state.original_geometry = Rectangle::new(
            zone.loc + Point::from(((zone.size.w - size.w) / 2, (zone.size.h - size.h) / 2)),
            size,
        );
    }
    Some(state)
}

/// Whether a machine-plane window is listed in the realm on screen: while a desktop there
/// holds it, or while it is being dragged there, which takes it off its desktop.
fn machine_window_listed(held: bool, dragging: impl FnOnce() -> bool) -> bool {
    held || dragging()
}

#[cfg(test)]
mod overview_dim_tests {
    use super::{OverviewMode, Trigger, turned_around};
    use std::time::{Duration, Instant};

    // Integer division once held the dim at full brightness, then snapped it.
    #[test]
    fn the_dim_fades_through_the_middle() {
        let animation = Duration::from_millis(200);
        let half = Instant::now() - animation / 2;
        let started = OverviewMode::Started(Trigger::Pointer(0), half).dim(animation);
        let ended = OverviewMode::Ended(None, half).dim(animation);
        assert!((started - 0.8).abs() < 0.05, "{started}");
        assert!((ended - 0.8).abs() < 0.05, "{ended}");
        assert_eq!(OverviewMode::Ended(None, half).dim(Duration::ZERO), 1.0);
    }

    /// A tap of the shortcut flashed: the fade out began at full strength.
    #[test]
    fn a_fade_cut_off_turns_around_where_it_is() {
        let run = Duration::from_millis(200);
        let now = Instant::now();
        let begun = now - Duration::from_millis(50);
        let back = turned_around(begun, run, now);
        assert_eq!(now - back, Duration::from_millis(150));
        assert_eq!(turned_around(back, run, now), begun);
        assert_eq!(turned_around(now - run * 2, run, now), now, "it was over");
    }
}

#[cfg(test)]
mod machine_window_listing_tests {
    use super::machine_window_listed;

    #[test]
    fn a_window_on_a_desktop_is_listed() {
        assert!(machine_window_listed(true, || false));
    }

    /// QA: dragging Settings over GameFrame closed its taskbar tile until the drop.
    #[test]
    fn a_dragged_window_stays_listed() {
        assert!(machine_window_listed(false, || true));
    }

    #[test]
    fn a_window_held_nowhere_is_not_listed() {
        assert!(!machine_window_listed(false, || false));
    }
}

#[cfg(test)]
mod fill_toggle_tests {
    use super::*;

    fn zone() -> Rectangle<i32, Local> {
        Rectangle::new(Point::new(10, 40), Size::new(1580, 950))
    }

    fn state(geometry: Rectangle<i32, Local>, layer: ManagedLayer) -> MaximizedState {
        MaximizedState {
            original_geometry: geometry,
            original_layer: layer,
            original_snapped: None,
        }
    }

    fn restored(state: Option<MaximizedState>) -> Option<Rectangle<i32, Local>> {
        state.map(|state| state.original_geometry)
    }

    /// QA: after a press on its edge, a filled window had no state left, so Fill filled it again.
    #[test]
    fn a_filled_window_without_a_state_is_sized_down() {
        let restore =
            fill_toggle_restore(None, true, ManagedLayer::Floating, zone(), Size::default());
        assert_eq!(
            restored(restore),
            Some(Rectangle::new(Point::new(273, 198), Size::new(1053, 633)))
        );
        assert_eq!(restore.unwrap().original_layer, ManagedLayer::Floating);
    }

    /// A window filled from a rectangle that was already as large as the area had nowhere to go back to.
    #[test]
    fn a_restore_as_large_as_the_area_sizes_down() {
        let restore = fill_toggle_restore(
            Some(state(zone(), ManagedLayer::Floating)),
            false,
            ManagedLayer::Floating,
            zone(),
            Size::default(),
        );
        let geometry = restored(restore).unwrap();
        assert!(geometry.size.w < zone().size.w && geometry.size.h < zone().size.h);
        assert!(zone().contains_rect(geometry));
    }

    #[test]
    fn a_maximized_window_goes_back_where_it_was() {
        let before = Rectangle::new(Point::new(274, 158), Size::new(1052, 632));
        for fills in [false, true] {
            let restore = fill_toggle_restore(
                Some(state(before, ManagedLayer::Floating)),
                fills,
                ManagedLayer::Floating,
                zone(),
                Size::default(),
            );
            assert_eq!(restored(restore), Some(before));
        }
        // Full height is not filling: a window as tall as the area but narrower keeps its size.
        let tall = Rectangle::new(Point::new(10, 40), Size::new(790, 950));
        let restore = fill_toggle_restore(
            Some(state(tall, ManagedLayer::Sticky)),
            false,
            ManagedLayer::Sticky,
            zone(),
            Size::default(),
        );
        assert_eq!(restored(restore), Some(tall));
    }

    #[test]
    fn a_window_that_does_not_fill_the_area_fills_it() {
        assert!(
            fill_toggle_restore(None, false, ManagedLayer::Floating, zone(), Size::default())
                .is_none()
        );
    }

    /// Tiling lays a lone window out across the area; Fill still maximizes it, and Restore
    /// puts a maximized one back in its tile.
    #[test]
    fn a_tiled_window_keeps_its_tile() {
        assert!(
            fill_toggle_restore(None, true, ManagedLayer::Tiling, zone(), Size::default())
                .is_none()
        );
        let restore = fill_toggle_restore(
            Some(state(zone(), ManagedLayer::Tiling)),
            false,
            ManagedLayer::Tiling,
            zone(),
            Size::default(),
        );
        assert_eq!(restored(restore), Some(zone()));
    }

    #[test]
    fn sizing_down_respects_the_minimum_size() {
        let restore = fill_toggle_restore(
            None,
            true,
            ManagedLayer::Floating,
            zone(),
            Size::new(1200, 2000),
        );
        let geometry = restored(restore).unwrap();
        assert_eq!(geometry.size, Size::new(1200, 950));
        assert_eq!(geometry.loc, Point::new(200, 40));
    }
}

/// [`Shell::game_mode_has_launcher_key`] for the desktop `shown` on `output`.
fn launcher_key_is_game_modes<'a>(
    output: &Output,
    shown: Option<WorkspaceHandle>,
    sessions: impl IntoIterator<Item = &'a GameMode>,
    launcher_shown: bool,
) -> bool {
    let Some(shown) = shown else {
        return false;
    };
    let mut running = false;
    for session in sessions.into_iter().filter(|session| session.active) {
        if session.output.as_ref() == Some(output) && session.workspace == Some(shown) {
            return true;
        }
        running = true;
    }
    running && launcher_shown
}

/// Where a launcher opening while a game has a desktop goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LauncherPlace {
    /// Beside the game, brought on screen: the person asked for it there.
    InFront(WorkspaceHandle),
    /// Beside the game, off screen until asked for.
    Waiting(WorkspaceHandle),
    /// On the other screen it was asked for on, as any window; the game stays.
    OtherScreen,
}

impl LauncherPlace {
    /// The desktop beside the game it takes.
    fn desktop(self) -> Option<WorkspaceHandle> {
        match self {
            Self::InFront(desktop) | Self::Waiting(desktop) => Some(desktop),
            Self::OtherScreen => None,
        }
    }
}

/// `asked_on` is the screen a click asked for the launcher on, `beside` the free desktop next
/// to the game on `game_output`.
fn launcher_place(
    asked_on: Option<&Output>,
    game_output: &Output,
    beside: WorkspaceHandle,
) -> LauncherPlace {
    match asked_on {
        Some(output) if output == game_output => LauncherPlace::InFront(beside),
        Some(_) => LauncherPlace::OtherScreen,
        None => LauncherPlace::Waiting(beside),
    }
}

/// Which of its screen's `desktops`, each with whether it is empty, comes after a game that
/// ended: none when the screen no longer showed the game, else the one the game was started
/// from, the one the person last came to it from, the first with windows, or the first. Another
/// screen's desktop is never picked, so that screen stays as it is.
pub fn desktop_after_game(
    game_shown: bool,
    desktops: &[(WorkspaceHandle, bool)],
    started_from: Option<WorkspaceHandle>,
    came_from: Option<WorkspaceHandle>,
) -> Option<usize> {
    if !game_shown || desktops.is_empty() {
        return None;
    }
    let candidates = [started_from, came_from];
    // One left empty has nothing to go back to while the other still holds windows.
    let find = |empty_too: bool| {
        candidates.iter().flatten().find_map(|wanted| {
            desktops
                .iter()
                .position(|(desktop, empty)| desktop == wanted && (empty_too || !empty))
        })
    };
    let with_windows = || desktops.iter().position(|(_, empty)| !empty);
    Some((find(false).or_else(|| find(true)).or_else(with_windows)).unwrap_or(0))
}

#[cfg(test)]
mod transition_tests;

#[cfg(test)]
mod fullscreen_desktop_tests;

/// A listed window's visibility from its place: whether its desktop is on screen, and
/// whether a fullscreen window is drawn over it there.
fn placed_visibility(
    minimized: bool,
    desktop_shown: bool,
    fullscreen_over: bool,
) -> crate::wayland::protocols::toplevel_visibility::Visibility {
    crate::wayland::protocols::toplevel_visibility::Visibility {
        active_workspace: desktop_shown,
        minimized,
        covered: desktop_shown && fullscreen_over,
    }
}

#[cfg(test)]
mod visibility_tests;

#[cfg(test)]
mod activation_token_tests {
    use super::ACTIVATION_TOKEN_EXPIRE_TIME;
    use std::time::Duration;

    // A notification click launches through the workspace before the window can use its token.
    #[test]
    fn a_token_outlives_a_slow_launch() {
        assert!(ACTIVATION_TOKEN_EXPIRE_TIME >= Duration::from_secs(20));
    }
}

#[cfg(test)]
mod lock_cover_tests {
    use super::{LockCover, lock_cover};

    #[test]
    fn the_desktop_shows_only_under_a_lock_screen_still_opening() {
        for fading_in in [false, true] {
            assert_eq!(lock_cover(false, fading_in, true), LockCover::Desktop);
            // Its client died, it never drew, or the output was plugged in since.
            assert_eq!(lock_cover(false, fading_in, false), LockCover::Plain);
        }
        assert_eq!(lock_cover(true, true, true), LockCover::Desktop);
        assert_eq!(lock_cover(true, true, false), LockCover::Plain);
        assert_eq!(lock_cover(true, false, true), LockCover::LockScreen);
        assert_eq!(lock_cover(true, false, false), LockCover::LockScreen);
    }
}

#[cfg(test)]
mod assign_desktop_tests;
#[cfg(test)]
mod desktop_choice_tests;
#[cfg(test)]
mod game_follow_tests;
#[cfg(test)]
mod launcher_key_tests;
#[cfg(test)]
mod layer_output_tests;
#[cfg(test)]
mod output_return_tests;
#[cfg(test)]
mod remove_desktop_tests;
#[cfg(test)]
mod stream_realm_tests;

#[cfg(test)]
mod realm_transition_tests {

    /// Play asked to come forward before the switch to its workspace landed; the
    /// host windows carried in must not keep focus and stay drawn over it.
    #[test]
    fn a_window_that_asked_first_comes_forward_when_its_workspace_does() {
        let mut activation = super::RealmActivation::default();
        activation.ask("play", "games".to_string());
        assert_eq!(activation.switched("games"), Some("play"));
        assert_eq!(activation.switched("games"), None, "once only");
    }

    /// A switch somewhere else means the user went elsewhere: the request is dropped.
    #[test]
    fn a_switch_elsewhere_forgets_the_request() {
        let mut activation = super::RealmActivation::default();
        activation.ask("play", "games".to_string());
        assert_eq!(activation.switched("work"), None);
        assert_eq!(activation.switched("games"), None);
    }

    /// The newest request wins.
    #[test]
    fn a_later_request_replaces_an_earlier_one() {
        let mut activation = super::RealmActivation::default();
        activation.ask("play", "games".to_string());
        activation.ask("notes", "work".to_string());
        assert_eq!(activation.switched("work"), Some("notes"));
    }

    /// A workspace the user disables goes dormant: the registry still lists
    /// it, so its realm and the desktops in it survive and are there when it
    /// is enabled again. Only a workspace the registry has forgotten is gone.
    #[test]
    fn a_dormant_workspace_keeps_its_realm_and_a_deleted_one_does_not() {
        let realms = [
            "default".to_string(),
            "dormant".to_string(),
            "deleted".to_string(),
        ];
        // `known` is every workspace the registry lists, whatever its tier —
        // "dormant" is cold, not gone.
        let known = ["default".to_string(), "dormant".to_string()];
        assert_eq!(
            super::Shell::doomed_realms(realms.iter(), &known, "default"),
            ["deleted".to_string()]
        );
    }

    #[test]
    fn the_realm_on_screen_is_never_reaped() {
        // Deleting the workspace you are standing in switches first; until
        // that lands the active realm must stay, or nothing names a realm.
        let realms = ["gone".to_string()];
        assert!(super::Shell::doomed_realms(realms.iter(), &[], "gone").is_empty());
    }

    /// `List` failing, or failing to parse, yields an empty set — which must
    /// never be read as "every workspace was deleted".
    #[test]
    fn a_registry_that_answered_nothing_reaps_nothing() {
        let realms = ["a".to_string(), "b".to_string()];
        assert!(super::Shell::doomed_realms(realms.iter(), &[], "a").is_empty());
    }

    #[test]
    fn a_registry_that_lists_everything_reaps_nothing() {
        let realms = ["a".to_string(), "b".to_string()];
        let known = ["a".to_string(), "b".to_string()];
        assert!(super::Shell::doomed_realms(realms.iter(), &known, "a").is_empty());
    }
    use cosmic_comp_config::WorkspaceTransition;

    use super::{realm_transition_seed, realm_window_alphas};

    #[test]
    fn fade_crosses_between_the_two_realms() {
        assert_eq!(
            realm_window_alphas(WorkspaceTransition::Fade, 0.0, false),
            (1.0, 0.0)
        );
        assert_eq!(
            realm_window_alphas(WorkspaceTransition::Fade, 1.0, false),
            (0.0, 1.0)
        );
        let (old, new) = realm_window_alphas(WorkspaceTransition::Fade, 0.5, false);
        assert!((old - 0.5).abs() < 1e-6);
        assert!((new - 0.5).abs() < 1e-6);
    }

    #[test]
    fn shatter_swaps_the_underlay_once_the_old_frame_is_captured() {
        assert_eq!(
            realm_window_alphas(WorkspaceTransition::Shatter, 0.38, false),
            (1.0, 0.0)
        );
        assert_eq!(
            realm_window_alphas(WorkspaceTransition::Shatter, 0.38, true),
            (0.0, 1.0)
        );
    }

    #[test]
    fn both_timelines_are_bounded_and_complementary() {
        for animation in [WorkspaceTransition::Fade, WorkspaceTransition::Shatter] {
            let mut previous_old = 1.0;
            for i in 0..=100 {
                let (old, new) = realm_window_alphas(animation, i as f32 / 100.0, false);
                assert!((0.0..=1.0).contains(&old));
                assert!((0.0..=1.0).contains(&new));
                assert!((old + new - 1.0).abs() < 1e-6);
                assert!(old <= previous_old + 1e-6);
                previous_old = old;
            }
        }
    }

    #[test]
    fn invalid_progress_settles_on_the_new_realm() {
        assert_eq!(
            realm_window_alphas(WorkspaceTransition::Fade, f32::NAN, false),
            (0.0, 1.0)
        );
    }

    #[test]
    fn crack_seed_is_stable_per_crossing() {
        let seed = realm_transition_seed("one", "two");
        assert_eq!(seed, realm_transition_seed("one", "two"));
        assert_ne!(seed, realm_transition_seed("two", "one"));
        assert!((0.0..=1.0).contains(&seed));
    }
}

/// Whether a waiting entrance starts on this commit: on its first buffer with real content, or
/// once `window` has run out on a placeholder.
fn entrance_ready(
    waiting_since: Option<Instant>,
    has_content: bool,
    window: Duration,
    now: Instant,
) -> bool {
    waiting_since.is_some_and(|since| has_content || now.duration_since(since) >= window)
}

/// The waiting entrances past `window` whose surface has a buffer to show. One without a buffer
/// keeps waiting for its first commit, which starts it.
fn expired_pending<K: Eq + std::hash::Hash + Clone>(
    pending: &HashMap<K, Instant>,
    buffered: &[K],
    window: Duration,
    now: Instant,
) -> Vec<K> {
    pending
        .iter()
        .filter(|(id, since)| buffered.contains(id) && now.duration_since(**since) >= window)
        .map(|(id, _)| id.clone())
        .collect()
}

#[cfg(test)]
mod pending_entrance_tests {
    use super::{entrance_ready, expired_pending};
    use std::{
        collections::HashMap,
        time::{Duration, Instant},
    };

    /// A 1x1 background commits once: past the window it must appear without another commit.
    #[test]
    fn a_buffered_surface_appears_once_its_wait_runs_out() {
        let start = Instant::now();
        let window = Duration::from_millis(640);
        let pending = HashMap::from([("swaybg", start), ("no-buffer-yet", start)]);
        let buffered = ["swaybg"];
        assert!(expired_pending(&pending, &buffered, window, start + window / 2).is_empty());
        assert_eq!(
            expired_pending(&pending, &buffered, window, start + window),
            vec!["swaybg"],
            "the surface without a buffer waits for its first commit"
        );
    }

    /// A popover's buffer-less and placeholder commits leave its open waiting at alpha 0; its first
    /// buffer with content starts it, and a placeholder alone starts it only once the wait runs out.
    #[test]
    fn an_entrance_starts_on_its_first_buffer_with_content() {
        let since = Instant::now();
        let window = Duration::from_millis(800);
        let soon = since + Duration::from_millis(30);
        assert!(!entrance_ready(Some(since), false, window, soon));
        assert!(entrance_ready(Some(since), true, window, soon));
        assert!(entrance_ready(Some(since), false, window, since + window));
        assert!(
            !entrance_ready(None, true, window, soon),
            "a surface already open is not restarted by its next commit"
        );
    }
}

#[cfg(test)]
mod desktop_policy_tests {
    use super::static_workspaces_requested;

    #[test]
    fn only_a_clear_yes_turns_dynamic_desktops_off() {
        for on in ["1", "true", "yes", "on", " 1 "] {
            assert!(static_workspaces_requested(Some(on)), "{on:?}");
        }
        for off in [None, Some(""), Some("0"), Some("false"), Some("maybe")] {
            assert!(!static_workspaces_requested(off), "{off:?}");
        }
    }
}

/// Arrange `output`'s layers; true when windows have to be laid out again.
/// `arrange` tells only of layers that moved, not of room a layer took or gave
/// back in its place, as a bar that starts to hide does.
pub fn arrange_layers(output: &Output) -> bool {
    let mut map = layer_map_for_output(output);
    let room = map.non_exclusive_zone();
    let moved = map.arrange();
    moved || map.non_exclusive_zone() != room
}

/// How far down to draw `layer`'s buffer of `buffer_height` so its bottom edge
/// sits where arrange() put it.
fn layer_bottom_pin(layer: &LayerSurface, buffer_height: i32) -> i32 {
    let anchor = with_states(layer.wl_surface(), |states| {
        states
            .cached_state
            .get::<LayerSurfaceCachedState>()
            .current()
            .anchor
    });
    // The size arrange() placed it with, not the one the client asked for: a
    // request taller than the zone is clamped, and input follows the clamp.
    let arranged_height = layer
        .layer_surface()
        .with_pending_state(|state| state.size.map_or(0, |size| size.h));
    bottom_pin_deficit(anchor, arranged_height, buffer_height)
}

/// How far down to draw a bottom-anchored buffer so its bottom edge sits where
/// `arranged_height` put it.
fn bottom_pin_deficit(anchor: Anchor, arranged_height: i32, buffer_height: i32) -> i32 {
    if arranged_height <= 0 || !anchor.contains(Anchor::BOTTOM) || anchor.contains(Anchor::TOP) {
        return 0;
    }
    arranged_height - buffer_height
}

/// Put `layer` above the others on its layer, as mapping it fresh would; true
/// when it moved. Remapping keeps a held size; a reserve cap is only for panels.
pub(crate) fn raise_layer(map: &mut smithay::desktop::LayerMap, layer: &LayerSurface) -> bool {
    if !map.layers().any(|l| l == layer) || map.layers_on(layer.layer()).next_back() == Some(layer)
    {
        return false;
    }
    let held = map.is_held(layer);
    map.unmap_layer(layer);
    if map.map_layer(layer).is_err() {
        return false;
    }
    if held {
        map.hold_size(layer, true);
    }
    true
}

#[cfg(test)]
mod bottom_pin_tests;
