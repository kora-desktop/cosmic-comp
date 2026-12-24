use std::{ops::ControlFlow, time::Instant};

use cosmic_comp_config::workspace::WorkspaceLayout;
use keyframe::{ease, functions::EaseInOutCubic};
use smithay::{
    desktop::{
        LayerSurface, PopupKind, PopupManager, layer_map_for_output, utils::bbox_from_surface_tree,
    },
    output::{Output, OutputNoMode},
    reexports::wayland_server::{Client, Resource, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, Scale},
    wayland::{
        session_lock::LockSurface,
        shell::wlr_layer::{KeyboardInteractivity, Layer},
    },
    xwayland::{X11Surface, xwm::WmWindowType},
};

use tracing::trace;

use crate::{
    backend::render::animations::motion,
    backend::render::{ElementFilter, LayerVisibilityContext, game::GameFilter},
    logger::GAMING_TARGET,
    shell::{
        CosmicSurface, LockCover, Shell, Workspace, WorkspaceDelta, game_group::Placement,
        ground::Painting, layer_cover::indicator_namespace, layout::floating::FloatingLayout,
    },
    utils::{
        geometry::*,
        prelude::OutputExt,
        quirks::{WORKSPACE_OVERVIEW_NAMESPACE, workspace_overview_is_open},
    },
    wayland::protocols::{layer_surface_dismiss::was_dismiss_armed, workspace::WorkspaceHandle},
};

// MERGE: dropped `should_include_windows` — it only existed to special-case our
// blur-capture element filters, which upstream's frosted-glass implementation
// replaces. Windows are now gated on `!= ElementFilter::LayerShellOnly` again.

pub enum Stage<'a> {
    ZoomUI,
    SessionLock(Option<&'a LockSurface>),
    LayerPopup {
        layer: LayerSurface,
        popup: &'a PopupKind,
        location: Point<i32, Global>,
        workspace_idx: usize,
    },
    LayerSurface {
        layer: LayerSurface,
        location: Point<i32, Global>,
        /// Alpha/opacity for the surface (0.0-1.0), used for home visibility animation
        alpha: f32,
        workspace_idx: usize,
    },
    OverrideRedirect {
        surface: &'a X11Surface,
        location: Point<i32, Global>,
        /// Set for the game's menus and tooltips drawn at its scale.
        scaled: Option<ScaledPopup>,
    },
    /// A wallpaper standing in for one that is not up. Nothing to point at.
    Ground {
        realm: String,
        picture: Painting,
        location: Point<i32, Global>,
        alpha: f32,
    },
    /// A picture-in-picture surface, above every window on every desktop.
    PictureInPicture {
        surface: &'a WlSurface,
        location: Point<i32, Global>,
    },
    StickyPopups(&'a FloatingLayout),
    Sticky(&'a FloatingLayout),
    WorkspacePopups {
        workspace: &'a Workspace,
        offset: Point<i32, Logical>,
        alpha: f32,
        /// Same strict game-mode control as [`Stage::Workspace`]: popups are
        /// rendered for the controlled set only.
        game_mode_only: Option<GameModeView<'a>>,
    },
    Workspace {
        workspace: &'a Workspace,
        offset: Point<i32, Logical>,
        /// Uniform opacity for the whole workspace (1.0 except during a
        /// `WorkspaceDelta::Crossfade`, where the incoming workspace fades in).
        alpha: f32,
        /// Strict game-mode fullscreen control: when `Some`, this workspace renders
        /// ONLY the controlled set (see [`GameModeView`]). Any other window — e.g.
        /// a Proton game that raw-fullscreens itself before playserve tags + game
        /// mode adopts it — stays completely invisible. `None` renders the
        /// workspace normally.
        game_mode_only: Option<GameModeView<'a>>,
    },
    /// A game-mode overlay (the launcher / a client overlay) composited above
    /// the game at the output origin, honoring the surface's own per-pixel alpha
    /// so the game shows through the transparent regions.
    OverlaySurface {
        surface: &'a CosmicSurface,
    },
}

/// The set of windows strict game-mode control allows on the game's workspace:
/// the adopted `base` plus its own `children` (dialogs, EULA/launcher windows,
/// in-prefix login/browser windows — see `resolve_game_children`). Anything not
/// in this set renders nothing and receives no input.
#[derive(Debug, Clone, Copy)]
pub struct GameModeView<'a> {
    /// The adopted game/launcher surface, presented fullscreen.
    pub base: &'a CosmicSurface,
    /// Windows belonging with the game, stacked above it, FRONT-TO-BACK
    /// (topmost first) — the same order `Workspace::mapped()` yields.
    pub children: &'a [CosmicSurface],
    pub presentation: Option<&'a crate::backend::render::game::GamePresentation>,
}
/// What an override-redirect window is to the game that game mode shows.
///
/// Override-redirect windows bypass the window manager, so an unrelated app's tooltip or
/// menu would paint straight over the fullscreen game. Gaming overlays
/// (`STEAM_OVERLAY` / `GAMESCOPE_EXTERNAL_OVERLAY`) may, and so may the game's own
/// windows (same process or `STEAM_GAME` id, never 1x1 stubs): its Wine/CEF menus and tooltips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideRole {
    Unrelated,
    Overlay,
    Game,
}

pub fn game_override_role(
    base: &CosmicSurface,
    game_app_id: Option<u32>,
    or: &X11Surface,
) -> OverrideRole {
    if or.steam_overlay().is_some_and(|v| v != 0) || or.external_overlay().is_some_and(|v| v != 0) {
        return OverrideRole::Overlay;
    }
    let size = or.last_configure().size;
    if size.w <= 1 || size.h <= 1 {
        return OverrideRole::Unrelated;
    }
    let base_pid = base.pid();
    if (base_pid.is_some() && CosmicSurface::x11_pid(or) == base_pid)
        || (game_app_id.is_some() && or.steam_game() == game_app_id)
    {
        OverrideRole::Game
    } else {
        OverrideRole::Unrelated
    }
}

/// Whether an override-redirect window draws above the shell's layers, as a tray menu opened from
/// the panel must. Windows programs type their menus as normal windows or dialogs, so for those
/// only the size tells a menu from a game that covers the output.
pub fn above_shell(
    kind: Option<WmWindowType>,
    rect: Rectangle<i32, Global>,
    output: Rectangle<i32, Global>,
) -> bool {
    match kind {
        Some(
            WmWindowType::DropdownMenu
            | WmWindowType::PopupMenu
            | WmWindowType::Menu
            | WmWindowType::Tooltip
            | WmWindowType::Combo
            | WmWindowType::Dnd
            | WmWindowType::Notification,
        ) => true,
        None | Some(WmWindowType::Normal | WmWindowType::Dialog | WmWindowType::Utility) => {
            !rect.contains_rect(output)
        }
        Some(
            WmWindowType::Desktop
            | WmWindowType::Dock
            | WmWindowType::Splash
            | WmWindowType::Toolbar,
        ) => false,
    }
}

/// A menu or tooltip of the game drawn at its scale, through its filter.
#[derive(Debug, Clone, Copy)]
pub struct ScaledPopup {
    pub placement: Placement,
    pub filter: Option<GameFilter>,
}

/// How a game session holds the desktop being drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GameHold {
    None,
    Desktop,
    /// Its picture still fades to or from this desktop.
    Dissolve,
}

struct GameHoldFacts {
    /// The session is on this output.
    session_here: bool,
    /// The desktop is the session's own.
    game_desktop: bool,
    /// The desktop has a fullscreen window, the launcher's or any other.
    fullscreen: bool,
    dissolving: bool,
}

/// A fullscreen window beside the game's desktop is the game's only until the dissolve ends:
/// after it the shell's layers come over it as without a game.
fn game_hold(facts: GameHoldFacts) -> GameHold {
    if !facts.session_here || !(facts.game_desktop || facts.fullscreen) {
        GameHold::None
    } else if facts.dissolving {
        GameHold::Dissolve
    } else if facts.game_desktop {
        GameHold::Desktop
    } else {
        GameHold::None
    }
}

/// Where game mode draws `or`, one of the game's menus or tooltips, while it scales the game.
fn game_popup(
    shell: &Shell,
    workspace: &Workspace,
    view: GameModeView<'_>,
    windows: &[Placement],
    or: &X11Surface,
) -> Option<Placement> {
    let app_id = shell.game_mode_for(workspace.output()).app_id;
    (game_override_role(view.base, app_id, or) == OverrideRole::Game
        && shell.override_redirect_shown(or))
    .then(|| {
        let rect = shell.override_redirect_rect(or, or.last_configure().as_global());
        workspace.game_popup_place(windows, rect)
    })
    .flatten()
}

/// The scale event delivery undoes for `or` (see [`game_popup`]), on the game's desktop.
pub fn game_popup_scale(shell: &Shell, or: &X11Surface) -> Option<Scale<f64>> {
    let base = shell.game_mode.game_surface.as_ref()?;
    let output = shell.game_mode.output.as_ref()?;
    let workspace = shell
        .game_mode_on_screen(output)
        .then(|| shell.active_space(output))
        .flatten()?;
    let view = GameModeView {
        base,
        children: &shell.game_mode.children,
        presentation: None,
    };
    let windows = workspace.game_windows(base, view.children)?;
    game_popup(shell, workspace, view, &windows, or)
        .filter(Placement::is_scaled)
        .map(|placement| placement.scale)
}

/// Whether `point` on the game is shadowed by a window of the game that X11 has there
/// but game mode draws elsewhere (see [`GroupTransform::shadowed`]): input there must
/// reach no window. Only a helper that X11 cannot have beside the game leaves one.
///
/// [`GroupTransform::shadowed`]: crate::shell::game_group::GroupTransform::shadowed
pub fn game_group_shadows(
    shell: &Shell,
    workspace: &Workspace,
    view: GameModeView<'_>,
    point: Point<f64, Global>,
) -> bool {
    let Some(group) = workspace.game_group(view.base) else {
        return false;
    };
    let Some(mut windows) = workspace.game_windows(view.base, view.children) else {
        return false;
    };
    let popups = shell
        .override_redirect_windows
        .iter()
        .filter_map(|or| game_popup(shell, workspace, view, &windows, or))
        .collect::<Vec<_>>();
    windows.extend(popups);
    group.shadowed(&windows, point)
}

pub fn render_input_order<R: Default + 'static>(
    shell: &Shell,
    output: &Output,
    previous: Option<(WorkspaceHandle, usize, WorkspaceDelta)>,
    current: (WorkspaceHandle, usize),
    element_filter: ElementFilter,
    callback: impl FnMut(Stage) -> ControlFlow<Result<R, OutputNoMode>, ()>,
) -> Result<R, OutputNoMode> {
    match render_input_order_internal(shell, output, previous, current, element_filter, callback) {
        ControlFlow::Break(result) => result,
        ControlFlow::Continue(_) => Ok(R::default()),
    }
}

fn render_input_order_internal<R: 'static>(
    shell: &Shell,
    output: &Output,
    previous: Option<(WorkspaceHandle, usize, WorkspaceDelta)>,
    current: (WorkspaceHandle, usize),
    element_filter: ElementFilter,
    mut callback: impl FnMut(Stage) -> ControlFlow<Result<R, OutputNoMode>, ()>,
) -> ControlFlow<Result<R, OutputNoMode>, ()> {
    // Each output draws the game session it shows.
    let gm = shell.game_mode_for(output);
    // Create home visibility context once for all layer surface filtering.
    // Relative to the realm being drawn: a preview of another workspace
    // must show that workspace's own layer surfaces, not the active one's.
    let realm = shell
        .realm_of_handle(&current.0)
        .unwrap_or_else(|| shell.active_realm());
    let layer_visibility = LayerVisibilityContext::for_realm(shell, output, realm);

    // Ownership survives fullscreen animations and gaps between client windows.
    // Other desktop workspaces and outputs remain available.
    let hold = game_hold(GameHoldFacts {
        session_here: gm.active && gm.output.as_ref() == Some(output),
        game_desktop: gm.workspace == Some(current.0),
        fullscreen: shell
            .workspaces()
            .sets
            .get(output)
            .and_then(|set| set.workspaces.iter().find(|w| w.handle == current.0))
            .is_some_and(|w| !w.fullscreen_surfaces.is_empty()),
        dissolving: gm.presentation.has_backdrop()
            && previous
                .as_ref()
                .is_some_and(|(_, _, delta)| matches!(delta, WorkspaceDelta::Crossfade(_))),
    });
    let game_mode_exclusive = hold != GameHold::None;
    if gm.active {
        trace!(target: GAMING_TARGET, output = %output.name(), game_mode_exclusive, "gm: exclusivity resolved");
    }
    // Over the launcher the shell's layers behave as over any fullscreen app.
    let game_owns_screen = game_mode_exclusive
        && crate::shell::edge_reveal::game_mode_shows_game(gm.active, gm.app_id);
    let gaming_crossfade = hold == GameHold::Dissolve;

    // Keep unrelated windows hidden even after the controlled surface unmaps.
    let game_mode_controlled: Option<GameModeView<'_>> = (gm.active
        && gm.output.as_ref() == Some(output))
    .then_some(gm.game_surface.as_ref())
    .flatten()
    .filter(|_| gm.workspace == Some(current.0))
    .map(|base| GameModeView {
        base,
        children: &gm.children,
        presentation: Some(&gm.presentation),
    });

    if shell
        .zoom_state
        .as_ref()
        .is_some_and(|state| state.show_overlay && state.current_level(output) != 1.0)
    {
        callback(Stage::ZoomUI)?;
    }

    // Session Lock
    if let Some(session_lock) = &shell.session_lock {
        match session_lock.cover(output, shell.lock_fade_in_alpha().is_some()) {
            LockCover::LockScreen => {
                return callback(Stage::SessionLock(session_lock.surfaces.get(output)));
            }
            // Nothing to draw leaves the clear colour.
            LockCover::Plain => return callback(Stage::SessionLock(None)),
            LockCover::Desktop => {}
        }
    }

    // X11 menus and tooltips, above every layer: a tray menu opens over the panel.
    // Game mode keeps them in its own order further down.
    let or_above_shell = |or: &X11Surface| {
        !game_mode_exclusive
            && above_shell(
                or.window_type(),
                shell.override_redirect_rect(or, or.last_configure().as_global()),
                output.geometry(),
            )
    };
    if element_filter != ElementFilter::LayerShellOnly {
        for surface in shell
            .override_redirect_windows
            .iter()
            .rev()
            .filter(|or| or_above_shell(or))
        {
            let rect = shell.override_redirect_rect(surface, surface.last_configure().as_global());
            if rect.intersection(output.geometry()).is_some()
                && shell.override_redirect_shown(surface)
            {
                callback(Stage::OverrideRedirect {
                    surface,
                    location: rect.loc,
                    scaled: None,
                })?;
            }
        }
    }

    // Overlay-level layer shell, above everything else. An exclusive game hides all
    // of it but what `shows_over_game` lets through.
    let launcher = if game_owns_screen {
        crate::dbus::game_mode::Launcher::of(shell, shell.game_mode_for(output))
    } else {
        crate::dbus::game_mode::Launcher::default()
    };
    let summoned = if game_owns_screen {
        keyboard_overlay_clients(shell)
    } else {
        Vec::new()
    };
    let over_game = |layer: &LayerSurface| {
        let client = layer.wl_surface().client();
        !game_owns_screen
            || shows_over_game(OverGame {
                from_launcher: client.as_ref().is_some_and(|client| launcher.is(client)),
                osd_indicator: indicator_namespace(layer.namespace())
                    && layer.cached_state().keyboard_interactivity == KeyboardInteractivity::None,
                keyboard_client: client
                    .as_ref()
                    .is_some_and(|client| summoned.contains(client)),
                sandboxed: client
                    .as_ref()
                    .is_some_and(crate::display_grants::sandboxed),
                notification_banner: crate::shell::notification_banners::is_notification_banner(
                    layer,
                ),
            })
    };
    for (layer, popup, location, _alpha) in
        layer_popups(output, Layer::Overlay, element_filter, &layer_visibility)
            .filter(|(layer, ..)| over_game(layer))
    {
        callback(Stage::LayerPopup {
            layer,
            popup: &popup,
            location,
            workspace_idx: current.1,
        })?;
    }
    for (layer, location, alpha) in
        layer_surfaces(output, Layer::Overlay, element_filter, &layer_visibility)
            .filter(|(layer, ..)| over_game(layer))
    {
        callback(Stage::LayerSurface {
            layer,
            location,
            alpha,
            workspace_idx: current.1,
        })?;
    }

    // calculate a bunch of stuff for workspace transitions

    // Any realm's desktop can be rendered here — a capture of one that is not
    // on screen — so look the handle up in its own realm, not the active one.
    let Some(set) = shell
        .realm_for_handle(&current.0)
        .and_then(|realm| realm.set_for(output))
    else {
        return ControlFlow::Break(Err(OutputNoMode));
    };
    let Some(workspace) = set.workspaces.iter().find(|w| w.handle == current.0) else {
        return ControlFlow::Break(Err(OutputNoMode));
    };
    let output_size = output.geometry().size;

    // this is more hacky than I would like..
    let seat = shell.seats.last_active();
    let fullscreen = workspace.get_fullscreen(seat);
    let overview_is_open = workspace_overview_is_open(output);
    let has_focused_fullscreen =
        crate::shell::fullscreen_holds_screen(workspace, seat, output, game_owns_screen);
    let has_fullscreen = game_mode_exclusive || (fullscreen.is_some() && !overview_is_open);
    // The launcher asks about one of the sticky windows, which would hide the question.
    let sticky_below = shell.asks_over_kept_windows(set, workspace, seat);

    let outgoing_on_top = previous
        .as_ref()
        .is_some_and(|(_, _, delta)| delta.outgoing_on_top());
    // Realm transitions stack both scenes; in-realm desktops remain spatial.
    let (previous, current_offset, previous_alpha, current_alpha) = match previous.as_ref() {
        Some((previous, previous_idx, start)) => {
            let layout = shell.workspaces().layout;

            // Across realms, not just the active one: during a realm switch the
            // screen being left belongs to the realm being left.
            let Some(workspace) = shell.space_to_render(previous) else {
                return ControlFlow::Break(Err(OutputNoMode));
            };
            let has_fullscreen = workspace.get_fullscreen(seat).is_some();

            if matches!(
                start,
                WorkspaceDelta::Crossfade(_)
                    | WorkspaceDelta::Realm { .. }
                    | WorkspaceDelta::Fullscreen { .. }
            ) {
                let (previous_alpha, current_alpha) = match start {
                    WorkspaceDelta::Fullscreen { .. } => (1.0, 1.0),
                    WorkspaceDelta::Crossfade(st) => {
                        let t = (Instant::now().duration_since(*st).as_secs_f32()
                            / shell.theme().motion.game_crossfade.as_secs_f32())
                        .clamp(0.0, 1.0);
                        (1.0, ease(EaseInOutCubic, 0.0, 1.0, t))
                    }
                    WorkspaceDelta::Realm {
                        start,
                        animation,
                        captured,
                    } => {
                        let duration = crate::shell::realm_transition_duration(
                            *animation,
                            shell.theme().motion,
                        );
                        let t = (Instant::now().duration_since(*start).as_secs_f32()
                            / duration.as_secs_f32())
                        .clamp(0.0, 1.0);
                        crate::shell::realm_window_alphas(*animation, t, *captured)
                    }
                    _ => unreachable!("filtered above"),
                };
                (
                    Some((previous, previous_idx, has_fullscreen, Point::default())),
                    Point::default(),
                    previous_alpha,
                    current_alpha,
                )
            } else {
                let axis = layout;
                let (forward, percentage) = match start {
                    WorkspaceDelta::Shortcut(st) => (
                        *previous_idx < current.1,
                        ease(
                            EaseInOutCubic,
                            0.0,
                            1.0,
                            motion::progress(*st, Instant::now(), shell.theme().motion.animation),
                        ),
                    ),
                    WorkspaceDelta::Gesture {
                        percentage: prog,
                        forward,
                    } => (*forward, *prog as f32),
                    WorkspaceDelta::GestureEnd {
                        start,
                        spring,
                        forward,
                    } => (
                        *forward,
                        (spring.value_at(Instant::now().duration_since(*start)) as f32)
                            .clamp(0.0, 1.0),
                    ),
                    WorkspaceDelta::Crossfade(_)
                    | WorkspaceDelta::Realm { .. }
                    | WorkspaceDelta::Fullscreen { .. } => {
                        unreachable!("handled above")
                    }
                };

                let offset = Point::<i32, Logical>::from(match (axis, forward) {
                    (WorkspaceLayout::Vertical, true) => {
                        (0, (-output_size.h as f32 * percentage).round() as i32)
                    }
                    (WorkspaceLayout::Vertical, false) => {
                        (0, (output_size.h as f32 * percentage).round() as i32)
                    }
                    (WorkspaceLayout::Horizontal, true) => {
                        ((-output_size.w as f32 * percentage).round() as i32, 0)
                    }
                    (WorkspaceLayout::Horizontal, false) => {
                        ((output_size.w as f32 * percentage).round() as i32, 0)
                    }
                });

                (
                    Some((previous, previous_idx, has_fullscreen, offset)),
                    Point::<i32, Logical>::from(match (axis, forward) {
                        (WorkspaceLayout::Vertical, true) => (0, output_size.h + offset.y),
                        (WorkspaceLayout::Vertical, false) => (0, -(output_size.h - offset.y)),
                        (WorkspaceLayout::Horizontal, true) => (output_size.w + offset.x, 0),
                        (WorkspaceLayout::Horizontal, false) => (-(output_size.w - offset.x), 0),
                    }),
                    1.0f32,
                    1.0f32,
                )
            }
        }
        None => (None, Point::default(), 1.0f32, 1.0f32),
    };

    // Top-level layer shell popups
    if !has_focused_fullscreen {
        for (layer, popup, location, _alpha) in
            layer_popups(output, Layer::Top, element_filter, &layer_visibility)
        {
            callback(Stage::LayerPopup {
                layer,
                popup: &popup,
                location,
                workspace_idx: current.1,
            })?;
        }
    }

    if element_filter != ElementFilter::LayerShellOnly {
        // overlay redirect windows
        // they need to be over sticky windows, because they could be popups of sticky windows,
        // and we can't differenciate that.
        let game_windows =
            game_mode_controlled.and_then(|view| workspace.game_windows(view.base, view.children));
        let game_filter = game_mode_controlled.and_then(|view| workspace.game_filter(view.base));
        for (surface, rect, scaled) in shell
            .override_redirect_windows
            .iter()
            .rev()
            .filter(|or| !or_above_shell(or))
            .filter_map(|or| {
                let rect = shell.override_redirect_rect(or, or.last_configure().as_global());
                // Not under strict control, every window renders as it is.
                let Some(view) = game_mode_controlled else {
                    return Some((or, rect, None));
                };
                match game_override_role(view.base, gm.app_id, or) {
                    OverrideRole::Unrelated => None,
                    OverrideRole::Overlay => Some((or, rect, None)),
                    // The game's menus and tooltips go with the window they opened from.
                    OverrideRole::Game => {
                        let Some(placed) = game_windows
                            .as_deref()
                            .and_then(|windows| workspace.game_popup_place(windows, rect))
                        else {
                            return Some((or, rect, None));
                        };
                        let drawn =
                            Rectangle::new(placed.location(), placed.drawn.size.to_i32_round());
                        let scaled = placed.is_scaled().then_some(ScaledPopup {
                            placement: placed,
                            filter: game_filter,
                        });
                        Some((or, drawn, scaled))
                    }
                }
            })
            .filter(|(_, rect, _)| rect.intersection(output.geometry()).is_some())
            .filter(|(or, ..)| shell.override_redirect_shown(or))
        {
            callback(Stage::OverrideRedirect {
                surface,
                location: rect.loc,
                scaled,
            })?;
        }

        // sticky window popups — suppressed under an exclusive game so nothing
        // desktop renders over the fullscreen game (real overlays are
        // override-redirect, handled above).
        if !game_mode_exclusive && !sticky_below {
            callback(Stage::StickyPopups(&set.sticky_layer))?;
        }
    }

    if element_filter != ElementFilter::LayerShellOnly {
        // previous workspace popups
        if let Some((previous_handle, _, _, offset)) = previous.as_ref()
            && previous_alpha > 0.0
        {
            let Some(workspace) = shell.space_to_render(previous_handle) else {
                return ControlFlow::Break(Err(OutputNoMode));
            };

            let game_mode_only = gaming_crossfade
                .then(|| workspace.get_fullscreen(seat))
                .flatten()
                .filter(|f| crate::dbus::game_mode::app_id_of(&f.surface) != 0)
                .map(|f| GameModeView {
                    base: &f.surface,
                    children: &[],
                    presentation: None,
                });
            if !gaming_crossfade || game_mode_only.is_some() {
                callback(Stage::WorkspacePopups {
                    workspace,
                    offset: *offset,
                    alpha: previous_alpha,
                    game_mode_only,
                })?;
            }
        }

        // current workspace popups — in whichever realm holds it, as above
        let Some(workspace) = shell.space_to_render(&current.0) else {
            return ControlFlow::Break(Err(OutputNoMode));
        };

        if current_alpha > 0.0 || game_mode_controlled.is_some() {
            callback(Stage::WorkspacePopups {
                workspace,
                offset: current_offset,
                alpha: current_alpha,
                game_mode_only: game_mode_controlled,
            })?;
        }
    }

    if !has_focused_fullscreen {
        // bottom layer popups
        for (layer, popup, location, _alpha) in
            layer_popups(output, Layer::Bottom, element_filter, &layer_visibility)
        {
            callback(Stage::LayerPopup {
                layer,
                popup: &popup,
                location,
                workspace_idx: current.1,
            })?;
        }
    }

    if let Some((_, idx, has_fullscreen, offset)) = previous.as_ref()
        && !has_fullscreen
        && !gaming_crossfade
    {
        // previous bottom layer popups
        for (layer, popup, location, _alpha) in
            layer_popups(output, Layer::Bottom, element_filter, &layer_visibility)
        {
            callback(Stage::LayerPopup {
                layer,
                popup: &popup,
                location: location + offset.as_global(),
                workspace_idx: **idx,
            })?;
        }
    }

    if !has_fullscreen {
        // background layer popups
        for (layer, popup, location, _alpha) in
            layer_popups(output, Layer::Background, element_filter, &layer_visibility)
        {
            callback(Stage::LayerPopup {
                layer,
                popup: &popup,
                location,
                workspace_idx: current.1,
            })?;
        }
    }

    if let Some((_, idx, has_fullscreen, offset)) = previous.as_ref()
        && !has_fullscreen
        && !gaming_crossfade
    {
        // previous background layer popups
        for (layer, popup, location, _alpha) in
            layer_popups(output, Layer::Background, element_filter, &layer_visibility)
        {
            callback(Stage::LayerPopup {
                layer,
                popup: &popup,
                location: location + offset.as_global(),
                workspace_idx: **idx,
            })?;
        }
    }

    if !has_focused_fullscreen {
        // top-layer shell
        for (layer, location, alpha) in
            layer_surfaces(output, Layer::Top, element_filter, &layer_visibility)
        {
            callback(Stage::LayerSurface {
                layer,
                location,
                alpha,
                workspace_idx: current.1,
            })?;
        }
    }

    // sticky windows — suppressed under an exclusive game (see sticky popups above)
    if element_filter != ElementFilter::LayerShellOnly && !game_mode_exclusive {
        for (surface, location) in shell.pip_shown(output) {
            callback(Stage::PictureInPicture { surface, location })?;
        }
        if !sticky_below {
            callback(Stage::Sticky(&set.sticky_layer))?;
        }
    }

    if element_filter != ElementFilter::LayerShellOnly {
        // Game-mode overlay: the launcher (or a client overlay) composited ABOVE
        // the game. Emitted first (topmost) so it stacks over the game workspace;
        // its own per-pixel alpha lets the game show through the transparent part.
        // Only on the game's own output (game mode is single-output).
        if gm.active
            && gm.overlay_active
            && gm.output.as_ref() == Some(output)
            // Over the game's own desktop only: switched to another, the user
            // has left it, and its overlay with it.
            && gm.workspace.is_none_or(|ws| ws == current.0)
            && let Some(surface) = gm.overlay_surface.as_ref()
            // Wait for a frame drawn since it was shown; see `overlay_shown_at_commit`.
            && gm.overlay_shown_at_commit.is_none_or(|shown| {
                crate::dbus::game_mode::surface_commit(surface) != Some(shown)
            })
        {
            trace!(target: GAMING_TARGET, output = %output.name(), overlay_app_id = %surface.app_id(), "overlay stage: EMITTED topmost over game");
            callback(Stage::OverlaySurface { surface })?;
        } else if gm.active {
            // BUG 2: the QAM was asserted but the 4-way gate dropped it — surface
            // exactly which sub-condition failed (output mismatch, overlay_active
            // false, or overlay_surface None). Only in game mode so it's not spam.
            trace!(
                target: GAMING_TARGET,
                output = %output.name(),
                overlay_active = gm.overlay_active,
                output_match = gm.output.as_ref() == Some(output),
                has_surface = gm.overlay_surface.is_some(),
                "overlay stage: GATED OUT"
            );
        }

        // Workspace windows, the one on top first: the incoming one, except while a window
        // shrinks out of fullscreen over the desktop it returns to.
        for outgoing in [outgoing_on_top, !outgoing_on_top] {
            if !outgoing {
                // the incoming workspace — fades in during a crossfade
                if current_alpha > 0.0 || game_mode_controlled.is_some() {
                    callback(Stage::Workspace {
                        workspace,
                        offset: current_offset,
                        alpha: current_alpha,
                        game_mode_only: game_mode_controlled,
                    })?;
                }
                continue;
            }
            // the outgoing workspace
            if let Some((previous_handle, _, _, offset)) = previous.as_ref()
                && previous_alpha > 0.0
            {
                let Some(workspace) = shell.space_to_render(previous_handle) else {
                    return ControlFlow::Break(Err(OutputNoMode));
                };
                let game_mode_only = gaming_crossfade
                    .then(|| workspace.get_fullscreen(seat))
                    .flatten()
                    .filter(|f| crate::dbus::game_mode::app_id_of(&f.surface) != 0)
                    .map(|f| GameModeView {
                        base: &f.surface,
                        children: &[],
                        presentation: None,
                    });
                if !gaming_crossfade || game_mode_only.is_some() {
                    callback(Stage::Workspace {
                        workspace,
                        offset: *offset,
                        alpha: previous_alpha,
                        game_mode_only,
                    })?;
                }
            }
        }
        if sticky_below && !game_mode_exclusive {
            callback(Stage::Sticky(&set.sticky_layer))?;
        }
    }

    if !has_focused_fullscreen {
        // bottom layer
        for (layer, mut location, alpha) in
            layer_surfaces(output, Layer::Bottom, element_filter, &layer_visibility)
        {
            location += current_offset.as_global();
            callback(Stage::LayerSurface {
                layer,
                location,
                alpha,
                workspace_idx: current.1,
            })?;
        }
    }

    if let Some((_, idx, has_fullscreen, offset)) = previous.as_ref()
        && !has_fullscreen
        && !gaming_crossfade
    {
        // previous bottom layer
        for (layer, mut location, alpha) in
            layer_surfaces(output, Layer::Bottom, element_filter, &layer_visibility)
        {
            location += offset.as_global();
            callback(Stage::LayerSurface {
                layer,
                location,
                alpha,
                workspace_idx: **idx,
            })?;
        }
    }

    if !has_fullscreen {
        for stage in grounds(
            output,
            current_offset,
            current.1,
            element_filter,
            &layer_visibility,
        ) {
            callback(stage)?;
        }
    }

    if let Some((_, idx, has_fullscreen, offset)) = previous.as_ref()
        && !has_fullscreen
        && !gaming_crossfade
    {
        for stage in grounds(output, *offset, **idx, element_filter, &layer_visibility) {
            callback(stage)?;
        }
    }

    ControlFlow::Continue(())
}

/// The Background layer, topmost first: the realm's own wallpaper, the picture
/// standing in for it, and what that one comes in over.
fn grounds(
    output: &Output,
    offset: Point<i32, Logical>,
    workspace_idx: usize,
    element_filter: ElementFilter,
    layer_visibility: &LayerVisibilityContext,
) -> Vec<Stage<'static>> {
    let (behind, own): (Vec<_>, Vec<_>) =
        layer_surfaces(output, Layer::Background, element_filter, layer_visibility).partition(
            |(layer, ..)| (layer_visibility.behind_ground).contains(&layer.wl_surface().id()),
        );
    let surface =
        |(layer, location, alpha): (LayerSurface, Point<i32, Global>, f32)| Stage::LayerSurface {
            layer,
            location: location + offset.as_global(),
            alpha,
            workspace_idx,
        };
    let pictures =
        layer_visibility
            .ground
            .pictures
            .iter()
            .cloned()
            .map(|(realm, picture, alpha)| Stage::Ground {
                realm,
                picture,
                location: output.geometry().loc + offset.as_global(),
                alpha,
            });
    (own.into_iter().map(surface))
        .chain(pictures)
        .chain(behind.into_iter().map(surface))
        .collect()
}

fn layer_popups<'a>(
    output: &'a Output,
    layer: Layer,
    element_filter: ElementFilter,
    layer_visibility: &'a LayerVisibilityContext,
) -> impl Iterator<Item = (LayerSurface, PopupKind, Point<i32, Global>, f32)> + 'a {
    let output_geo = output.geometry();
    layer_surfaces(output, layer, element_filter, layer_visibility).flat_map(
        move |(surface, location, alpha)| {
            let location_clone = location;
            let surface_clone = surface.clone();
            PopupManager::popups_for_surface(surface.wl_surface()).filter_map(
                move |(popup, popup_offset)| {
                    let standard_offset = (popup_offset - popup.geometry().loc).as_global();
                    let standard_location = location_clone + standard_offset;

                    // Check for compositor-driven tooltip position override; a tooltip off
                    // its parent or in its show delay is neither drawn nor under the pointer.
                    let tooltip_override =
                        match crate::wayland::protocols::tooltip::get_tooltip_position(
                            popup.wl_surface(),
                        ) {
                            None => None,
                            Some(placement) => Some(placement.shown(std::time::Instant::now())?),
                        };

                    tracing::trace!(
                        "[tooltip-layer-render] popup has_override={} standard_loc=({},{})",
                        tooltip_override.is_some(),
                        standard_location.x,
                        standard_location.y,
                    );

                    let final_location = if let Some(override_data) = tooltip_override {
                        let popup_geo = popup.geometry();
                        // popup.geometry() returns (0,0,0,0) when the client
                        // hasn't called xdg_surface.set_window_geometry.
                        // Fall back to the surface tree bounding box.
                        let popup_size = if popup_geo.size.w > 0 && popup_geo.size.h > 0 {
                            popup_geo.size
                        } else {
                            let bbox = bbox_from_surface_tree(popup.wl_surface(), (0, 0));
                            bbox.size
                        };
                        let mut pos = override_data.position;

                        // Adjust for popup geometry offset (content may not start at surface origin)
                        pos.x -= popup_geo.loc.x;
                        pos.y -= popup_geo.loc.y;

                        // Apply anchor-based offset so the correct corner aligns.
                        override_data.anchor.adjust_position(
                            &mut pos.x,
                            &mut pos.y,
                            popup_size.w,
                            popup_size.h,
                        );

                        // Clamp to output bounds so the tooltip stays on-screen
                        let max_x = output_geo.loc.x + output_geo.size.w - popup_size.w;
                        let max_y = output_geo.loc.y + output_geo.size.h - popup_size.h;
                        pos.x = pos.x.max(output_geo.loc.x).min(max_x);
                        pos.y = pos.y.max(output_geo.loc.y).min(max_y);

                        pos
                    } else {
                        standard_location
                    };

                    Some((surface_clone.clone(), popup, final_location, alpha))
                },
            )
        },
    )
}

/// What decides whether an overlay-layer surface shows over a game.
#[derive(Debug, Clone, Copy, Default)]
struct OverGame {
    /// The launcher's own, its quick settings.
    from_launcher: bool,
    /// An indicator answering a key the person pressed, the OSD's or a capture's preview,
    /// which takes no keyboard.
    osd_indicator: bool,
    /// Its app holds the keyboard with an overlay of its own.
    keyboard_client: bool,
    /// Its app runs in a sandbox, as an app in a workspace does: the namespace and the
    /// keyboard are its own to choose, so only being the game's launcher counts.
    sandboxed: bool,
    /// The session notification daemon's: every app's banners show over a game.
    notification_banner: bool,
}

/// Only what the person calls up, and notifications, show over a game. An app that took the
/// keyboard with an overlay, as the window switcher or Kora Capture does, gets every key
/// either way, so all of its overlay shows, its toolbar included.
fn shows_over_game(layer: OverGame) -> bool {
    if layer.sandboxed {
        return layer.from_launcher;
    }
    layer.from_launcher || layer.osd_indicator || layer.keyboard_client || layer.notification_banner
}

/// Puts the sandboxed apps' surfaces of one layer, listed top first, under the session's
/// own, each group in its order: an app's overlay never covers a prompt of the shell's, nor
/// takes the clicks meant for it.
fn sandboxed_below<T>(layers: &mut [T], sandboxed: impl Fn(&T) -> bool) {
    layers.sort_by_key(|item| sandboxed(item));
}

/// The apps with an overlay-layer surface up that takes the keyboard.
fn keyboard_overlay_clients(shell: &Shell) -> Vec<Client> {
    let mut clients = Vec::new();
    for output in shell.outputs() {
        for layer in layer_map_for_output(output).layers_on(Layer::Overlay) {
            if layer.cached_state().keyboard_interactivity != KeyboardInteractivity::Exclusive
                || !shell.is_layer_shown(&layer.wl_surface().id())
            {
                continue;
            }
            if let Some(client) = layer.wl_surface().client()
                && !clients.contains(&client)
            {
                clients.push(client);
            }
        }
    }
    clients
}

// MERGE: `layer_z_level` and the cached/skipped layer paths went away with our
// blur implementation (they only existed to feed BlurCapture/LayerBlurCapture);
// upstream's frosted glass blits from the live framebuffer instead.
fn layer_surfaces<'a>(
    output: &'a Output,
    layer: Layer,
    element_filter: ElementFilter,
    layer_visibility: &'a LayerVisibilityContext,
) -> impl Iterator<Item = (LayerSurface, Point<i32, Global>, f32)> + 'a {
    // we want to avoid deadlocks on the layer-map in callbacks, so we need to clone the layer surfaces
    let layers = {
        let layer_map = layer_map_for_output(output);
        let mut layers = layer_map
            .layers_on(layer)
            .rev()
            .map(|s| (s.clone(), layer_map.layer_geometry(s).unwrap().loc))
            .collect::<Vec<_>>();
        sandboxed_below(&mut layers, |(s, _)| {
            s.wl_surface()
                .client()
                .is_some_and(|client| crate::display_grants::sandboxed(&client))
        });
        layers
    };

    layers.into_iter().filter_map(move |(s, loc)| {
        // Filter out workspace overview namespace
        if element_filter == ElementFilter::ExcludeWorkspaceOverview
            && s.namespace() == WORKSPACE_OVERVIEW_NAMESPACE
        {
            return None;
        }
        // A desktop's picture keeps the shell, not its momentary surfaces: one
        // ever armed to dismiss on a click elsewhere is a popover, a menu, the
        // launcher — and still one while it animates out after that click.
        if element_filter == ElementFilter::ExcludeTransientShell
            && (was_dismiss_armed(s.wl_surface()) || s.namespace() == WORKSPACE_OVERVIEW_NAMESPACE)
        {
            return None;
        }

        // Get visibility and alpha for this surface using home visibility context
        let surface_id = s.wl_surface().id();
        // Its workspace is off screen: not drawn, not hit, not captured — and
        // no fade below may bring it back on a screen it does not belong to.
        if layer_visibility.off_realm_surfaces.contains(&surface_id) {
            return None;
        }
        // A desktop's preview is drawn without the overview, so nothing is under it there.
        if !matches!(
            element_filter,
            ElementFilter::ExcludeWorkspaceOverview | ElementFilter::ExcludeTransientShell
        ) && layer_visibility.covered_surfaces.contains(&surface_id)
        {
            return None;
        }
        let (mut visible, mut alpha) = layer_visibility.surface_visibility(&surface_id);

        // Apply layer fade-in alpha if this surface is still fading in
        if let Some(&fade_alpha) = layer_visibility.layer_fade_in_alphas.get(&surface_id) {
            tracing::trace!(
                surface_protocol_id = s.wl_surface().id().protocol_id(),
                fade_alpha = format!("{:.3}", fade_alpha),
                original_alpha = format!("{:.3}", alpha),
                "layer_surfaces: applying fade-IN alpha"
            );
            alpha *= fade_alpha;
        }

        // Apply layer fade-out alpha if this surface is fading out.
        // During fade-out the surface is still visible (not yet in hidden_surfaces)
        // but with decreasing alpha.
        if let Some(&fade_alpha) = layer_visibility.layer_fade_out_alphas.get(&surface_id) {
            tracing::trace!(
                surface_protocol_id = s.wl_surface().id().protocol_id(),
                fade_alpha = format!("{:.3}", fade_alpha),
                "layer_surfaces: applying fade-OUT alpha"
            );
            visible = true;
            alpha = fade_alpha;
        }

        // MERGE: the separate `blur_alpha` (surface alpha squared during a home
        // visibility animation, for a softer backdrop fade) fed our blur backdrop
        // and went away with it — upstream drives blur from the live framebuffer.

        // Filter out completely invisible surfaces
        if !visible {
            return None;
        }

        // Use the surface-specific alpha
        Some((s, loc.as_local().to_global(output), alpha))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Alt+Tab's switcher and Kora Capture's toolbar held every key over a game while
    /// drawn nowhere, so a switch or a recording happened blind.
    #[test]
    fn an_overlay_holding_the_keys_shows_over_a_game() {
        let summoned = OverGame {
            keyboard_client: true,
            ..OverGame::default()
        };
        assert!(shows_over_game(summoned));
    }

    /// The taskbar never showed over the fullscreen launcher while a game ran behind it.
    #[test]
    fn a_game_holds_its_own_desktop_and_another_only_while_it_dissolves() {
        let hold = |game_desktop, fullscreen, dissolving| {
            game_hold(GameHoldFacts {
                session_here: true,
                game_desktop,
                fullscreen,
                dissolving,
            })
        };
        assert_eq!(hold(true, true, false), GameHold::Desktop, "the game shows");
        assert_eq!(
            hold(true, false, false),
            GameHold::Desktop,
            "between windows"
        );
        assert_eq!(
            hold(false, true, false),
            GameHold::None,
            "the launcher does"
        );
        assert_eq!(hold(false, false, false), GameHold::None, "a desktop does");
        assert_eq!(hold(false, true, true), GameHold::Dissolve);
        assert_eq!(hold(true, true, true), GameHold::Dissolve);
        assert_eq!(hold(false, false, true), GameHold::None);
        let elsewhere = GameHoldFacts {
            session_here: false,
            game_desktop: true,
            fullscreen: true,
            dissolving: true,
        };
        assert_eq!(game_hold(elsewhere), GameHold::None);
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Global> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// A Windows program's tray menu opened in the panel, under its pill, and showed nothing.
    #[test]
    fn a_tray_menu_draws_above_the_panel() {
        let output = rect(0, 0, 1280, 960);
        let menu = rect(840, 928, 37, 15);
        assert!(above_shell(Some(WmWindowType::Dialog), menu, output));
        assert!(above_shell(Some(WmWindowType::Normal), menu, output));
        assert!(above_shell(None, menu, output));
        assert!(above_shell(Some(WmWindowType::PopupMenu), menu, output));
        assert!(above_shell(Some(WmWindowType::Tooltip), menu, output));
        // On a second output.
        assert!(above_shell(
            None,
            rect(2100, 1400, 37, 15),
            rect(1280, 0, 1920, 1440)
        ));
    }

    /// The panel must still show over a window that covers the screen, or it cannot be reached.
    #[test]
    fn a_window_covering_the_output_stays_under_the_panel() {
        let output = rect(0, 0, 1280, 960);
        assert!(!above_shell(None, output, output));
        assert!(!above_shell(
            Some(WmWindowType::Normal),
            rect(-10, -10, 1300, 980),
            output
        ));
        for kind in [
            WmWindowType::Desktop,
            WmWindowType::Dock,
            WmWindowType::Splash,
            WmWindowType::Toolbar,
        ] {
            assert!(!above_shell(Some(kind), rect(100, 100, 300, 200), output));
        }
    }

    /// A screenshot over a game was saved without a preview, so it looked as if nothing happened.
    #[test]
    fn a_captures_preview_is_an_indicator() {
        assert!(indicator_namespace("osd"));
        assert!(indicator_namespace("osd-capture"));
        for other in ["", "notifications", "kora-notifications-capture", "osdx"] {
            assert!(!indicator_namespace(other), "{other}");
        }
    }

    /// An app in a workspace with layer shell picks its own namespace and keyboard mode, so
    /// neither may take it over a game; only the game's launcher's quick settings show.
    #[test]
    fn a_sandboxed_apps_overlay_shows_over_a_game_only_as_its_launcher() {
        for (osd_indicator, keyboard_client) in [(true, false), (false, true), (true, true)] {
            assert!(!shows_over_game(OverGame {
                osd_indicator,
                keyboard_client,
                sandboxed: true,
                ..OverGame::default()
            }));
        }
        assert!(shows_over_game(OverGame {
            from_launcher: true,
            sandboxed: true,
            ..OverGame::default()
        }));
    }

    /// Players missed replies and finished work while banners were hidden under the game.
    #[test]
    fn notification_banners_show_over_a_game() {
        assert!(shows_over_game(OverGame {
            notification_banner: true,
            ..OverGame::default()
        }));
    }

    /// An app's overlay mapped after a prompt of the shell's covered it and took its clicks.
    #[test]
    fn the_sessions_own_layer_surfaces_stay_above_a_sandboxed_apps() {
        // Top first, as drawn and hit: (name, sandboxed).
        let mut layers = [
            ("app overlay", true),
            ("polkit prompt", false),
            ("other app", true),
            ("osd", false),
        ];
        sandboxed_below(&mut layers, |(_, sandboxed)| *sandboxed);
        assert_eq!(
            layers.map(|(name, _)| name),
            ["polkit prompt", "osd", "app overlay", "other app"]
        );
    }

    #[test]
    fn nothing_else_shows_over_a_game() {
        assert!(
            !shows_over_game(OverGame::default()),
            "another app's overlay"
        );
        assert!(shows_over_game(OverGame {
            from_launcher: true,
            ..OverGame::default()
        }));
        assert!(shows_over_game(OverGame {
            osd_indicator: true,
            ..OverGame::default()
        }));
    }
}
