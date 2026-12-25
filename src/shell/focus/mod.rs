use crate::{
    shell::{CosmicSurface, MinimizedWindow, SessionLock, Shell, Trigger, element::CosmicMapped},
    state::{Common, State},
    utils::prelude::*,
    wayland::handlers::{xdg_shell::PopupGrabData, xwayland_keyboard_grab::XWaylandGrabSeatData},
};
use indexmap::IndexSet;
use smithay::{
    backend::input::InputTime,
    desktop::{
        LayerSurface, PopupUngrabStrategy, WindowSurfaceType, find_popup_root_surface,
        layer_map_for_output,
    },
    input::{Seat, pointer::MotionEvent},
    output::Output,
    reexports::wayland_server::{
        DisplayHandle, Resource, backend::ObjectId, protocol::wl_surface::WlSurface,
    },
    utils::{IsAlive, Point, SERIAL_COUNTER, Serial},
    wayland::{
        pointer_constraints::{PointerConstraint, with_pointer_constraint},
        seat::WaylandFocus,
        selection::{data_device::set_data_device_focus, primary_selection::set_primary_focus},
        session_lock::LockSurface,
        shell::wlr_layer::{KeyboardInteractivity, Layer},
    },
};
use std::{borrow::Cow, hash::Hash, mem, sync::Mutex};

use tracing::{debug, trace};

pub use self::order::{Stage, render_input_order};
use self::target::{KeyboardFocusTarget, WindowGroup};

use super::{
    SeatExt, close_asks::is_launchers, grabs::SeatMoveGrabState, layout::floating::FloatingLayout,
};

pub(crate) mod letterbox;
pub(crate) mod order;
mod pointer_sync;
pub(crate) mod stream_hold;
pub(crate) mod stream_pointer;
pub mod target;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    Window(CosmicMapped),
    Fullscreen(CosmicSurface),
}

impl PartialEq<CosmicMapped> for FocusTarget {
    fn eq(&self, other: &CosmicMapped) -> bool {
        matches!(self, FocusTarget::Window(mapped) if mapped == other)
    }
}

impl PartialEq<CosmicSurface> for FocusTarget {
    fn eq(&self, other: &CosmicSurface) -> bool {
        matches!(self, FocusTarget::Fullscreen(surface) if surface == other)
    }
}

impl indexmap::Equivalent<FocusTarget> for CosmicMapped {
    fn equivalent(&self, key: &FocusTarget) -> bool {
        key == self
    }
}

impl indexmap::Equivalent<FocusTarget> for CosmicSurface {
    fn equivalent(&self, key: &FocusTarget) -> bool {
        key == self
    }
}

impl Hash for FocusTarget {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        match self {
            FocusTarget::Window(window) => window.hash(state),
            FocusTarget::Fullscreen(surface) => surface.hash(state),
        }
    }
}

impl From<CosmicMapped> for FocusTarget {
    fn from(value: CosmicMapped) -> Self {
        Self::Window(value)
    }
}

impl From<CosmicSurface> for FocusTarget {
    fn from(value: CosmicSurface) -> Self {
        Self::Fullscreen(value)
    }
}

impl From<FocusTarget> for KeyboardFocusTarget {
    fn from(val: FocusTarget) -> Self {
        match val {
            FocusTarget::Window(mapped) => KeyboardFocusTarget::Element(mapped),
            FocusTarget::Fullscreen(surface) => KeyboardFocusTarget::Fullscreen(surface),
        }
    }
}

impl FocusTarget {
    pub fn of(target: &KeyboardFocusTarget) -> Option<Self> {
        match target {
            KeyboardFocusTarget::Element(mapped) => Some(Self::Window(mapped.clone())),
            KeyboardFocusTarget::Fullscreen(surface) => Some(Self::Fullscreen(surface.clone())),
            _ => None,
        }
    }

    /// The window that is in front in it.
    pub fn window(&self) -> CosmicSurface {
        match self {
            FocusTarget::Window(mapped) => mapped.active_window(),
            FocusTarget::Fullscreen(surface) => surface.clone(),
        }
    }

    pub fn alive(&self) -> bool {
        match self {
            FocusTarget::Window(mapped) => mapped.alive(),
            FocusTarget::Fullscreen(surface) => surface.alive(),
        }
    }

    fn is_minimized(&self) -> bool {
        match self {
            FocusTarget::Window(mapped) => mapped.is_minimized(),
            FocusTarget::Fullscreen(surface) => surface.is_minimized(),
        }
    }

    pub fn wl_surface(&self) -> Option<WlSurface> {
        match self {
            FocusTarget::Window(mapped) => mapped.active_window().wl_surface().map(Cow::into_owned),
            FocusTarget::Fullscreen(surface) => surface.wl_surface().map(Cow::into_owned),
        }
    }
}

pub struct FocusStack<'a>(pub(super) Option<&'a IndexSet<FocusTarget>>);
pub struct FocusStackMut<'a>(pub(super) &'a mut IndexSet<FocusTarget>);

impl FocusStack<'_> {
    /// returns the last unminimized window in the focus stack that is still alive
    pub fn last(&self) -> Option<&FocusTarget> {
        self.0
            .as_ref()
            .and_then(|set| set.iter().rev().find(|w| w.alive() && !w.is_minimized()))
    }

    pub fn iter(&self) -> impl Iterator<Item = &'_ FocusTarget> {
        self.0
            .iter()
            .flat_map(|set| set.iter().rev().filter(|w| w.alive() && !w.is_minimized()))
    }
}

impl FocusStackMut<'_> {
    pub fn append(&mut self, target: impl Into<FocusTarget>) {
        let target = target.into();
        self.0.retain(|w| w.alive());
        self.0.shift_remove(&target);
        self.0.insert(target);
    }

    /// Adds `target` behind the window in front, which stays there.
    pub fn append_behind(&mut self, target: impl Into<FocusTarget>) {
        let target = target.into();
        self.0.retain(|w| w.alive());
        if self.0.contains(&target) {
            return;
        }
        let front = self.0.iter().rposition(|w| !w.is_minimized());
        self.0.shift_insert(front.unwrap_or(self.0.len()), target);
    }

    pub fn remove<T>(&mut self, target: &T) -> bool
    where
        T: Hash + indexmap::Equivalent<FocusTarget>,
    {
        self.0.shift_remove(target)
    }

    pub fn last(&self) -> Option<&FocusTarget> {
        self.0.iter().rev().find(|w| w.alive() && !w.is_minimized())
    }

    pub fn iter(&self) -> impl Iterator<Item = &'_ FocusTarget> {
        self.0
            .iter()
            .rev()
            .filter(|w| w.alive() && !w.is_minimized())
    }
}

pub struct ActiveFocus(Mutex<Option<KeyboardFocusTarget>>);

impl ActiveFocus {
    fn set(seat: &Seat<State>, target: Option<KeyboardFocusTarget>) {
        if !seat
            .user_data()
            .insert_if_missing_threadsafe(|| ActiveFocus(Mutex::new(target.clone())))
        {
            *seat
                .user_data()
                .get::<ActiveFocus>()
                .unwrap()
                .0
                .lock()
                .unwrap() = target;
        }
    }

    fn get(seat: &Seat<State>) -> Option<KeyboardFocusTarget> {
        seat.user_data()
            .get::<ActiveFocus>()
            .and_then(|a| a.0.lock().unwrap().clone())
    }
}

impl Shell {
    /// Whether `layer` may have the keyboard. The session's own always may. A sandboxed
    /// app's, as an app in a workspace has with layer shell, only while its workspace is on
    /// screen and nothing is locked, while no surface of the session's holds the keyboard
    /// (a password or polkit prompt), and over a game only as that game's launcher.
    pub fn layer_may_take_keyboard(&self, layer: &LayerSurface) -> bool {
        let Some(client) = layer.wl_surface().client() else {
            return false;
        };
        if !crate::display_grants::sandboxed(&client) {
            return true;
        }
        if self.session_lock.is_some()
            || !self.is_layer_focusable(&layer.wl_surface().id())
            || matches!(exclusive_layer_surface_layer(self), Some((_, false)))
        {
            return false;
        }
        let covered_game = self.outputs().find_map(|output| {
            let gm = self.game_mode_for(output);
            (self.game_mode_on_screen(output)
                && crate::shell::edge_reveal::game_mode_shows_game(gm.active, gm.app_id)
                && layer_map_for_output(output).layers().any(|l| l == layer))
            .then_some(gm)
        });
        covered_game.is_none_or(|gm| crate::dbus::game_mode::Launcher::of(self, gm).is(&client))
    }

    /// Set the keyboard focus to the given target
    /// Note: `update_cursor` is used to determine whether to update the pointer location if cursor_follows_focus is enabled
    /// if the focus change was due to a pointer event, this should be set to false
    /// The person's own input comes with its `serial`. Without one, as for a window that opens or
    /// asks to come forward, an open menu or prompt keeps the keyboard.
    #[profiling::function]
    pub fn set_focus(
        state: &mut State,
        target: Option<&KeyboardFocusTarget>,
        seat: &Seat<State>,
        serial: Option<Serial>,
        update_cursor: bool,
    ) {
        if let Some(KeyboardFocusTarget::LayerSurface(layer)) = target
            && !state.common.shell.read().layer_may_take_keyboard(layer)
        {
            debug!(
                namespace = layer.namespace(),
                "kept the keyboard from a sandboxed app's layer surface"
            );
            return;
        }
        // A window with a modal dialog open hands its focus to the dialog.
        let modal = target
            .and_then(|target| state.common.shell.read().modal_child_of(target))
            .map(KeyboardFocusTarget::Element);
        let target = modal.as_ref().or(target);
        if let Some(window) = target.and_then(FocusTarget::of) {
            let mut shell = state.common.shell.write();
            let output = seat.focused_or_active_output();
            if serial.is_none() && shell.menu_or_prompt_open(&output) {
                shell.focus_next(window, seat);
                drop(shell);
                state.capture_keeps_focus(seat, target);
                return;
            }
            shell.end_aside_for(&window.clone().into(), &output);
            if serial.is_some() {
                let marks = &mut state.common.workspace_state.update();
                shell.stay_with(&window.window(), marks);
            }
            shell.append_focus_stack(window, seat);
            drop(shell);
        }

        // Locked, the window comes forward on unlock at most, and the lock screen keeps the keys.
        if state.is_locked()
            && !matches!(target, Some(KeyboardFocusTarget::LockSurface(s)) if SessionLock::drawn(s))
        {
            return;
        }
        if !state.capture_keeps_focus(seat, target) {
            update_focus_state(seat, target, state, serial, update_cursor);
        }

        state.common.shell.write().update_active();
    }

    // We suppress Element(X) to Fullscreen(X) transition to avoid
    // loss of focus by the X window when having a transition to fullscreen
    // but in the case of X11 unmap/map the leave/enter needs to happen for the X11
    // internal state to be focused on the window
    pub fn set_focus_on_x11_map(
        state: &mut State,
        target: &KeyboardFocusTarget,
        seat: &Seat<State>,
        update_cursor: bool,
    ) {
        let need_reset = seat
            .get_keyboard()
            .and_then(|keyboard| keyboard.current_focus())
            .and_then(|current| current.x11_surface())
            .is_some_and(|current| Some(current) == target.x11_surface());

        if need_reset {
            update_focus_state(seat, None, state, None, false);
        }

        Shell::set_focus(state, Some(target), seat, None, update_cursor);
    }

    pub fn append_focus_stack(&mut self, target: impl Into<FocusTarget>, seat: &Seat<State>) {
        let target = target.into();
        if target.is_minimized() {
            return;
        }

        // update FocusStack and notify layouts about new focus (if any window)
        let workspace = target
            .wl_surface()
            .and_then(|surface| self.workspace_for_surface(&surface));
        let locked = self.session_lock.is_some();
        let workspace = if let Some(workspace) = workspace {
            self.workspaces_mut()
                .space_for_handle_mut(&workspace.0)
                .unwrap()
        } else {
            //should this be the active output or the focused output?
            self.active_space_mut(&seat.focused_or_active_output())
                .unwrap()
        };

        let mut focus_stack = workspace.focus_stack.get_mut(seat);
        // The window that had the keyboard when the session locked gets it back.
        if locked {
            focus_stack.append_behind(target);
            return;
        }
        if Some(&target) != focus_stack.last() {
            trace!(?target, "Focusing window.");
            let from_launcher = (focus_stack.last()).is_some_and(|w| is_launchers(&w.window()));
            let left_launcher = from_launcher && !is_launchers(&target.window());
            focus_stack.append(target);
            // also remove popup grabs, if we are switching focus
            if let Some(mut popup_grab) = seat
                .user_data()
                .get::<PopupGrabData>()
                .and_then(|x| x.take())
                && !popup_grab.has_ended()
            {
                popup_grab.ungrab(PopupUngrabStrategy::All);
            }
            if left_launcher {
                self.close_asks.left_questions();
            }
        }
    }

    /// The keyboard goes to `target` once the surface that holds it closes.
    pub fn focus_next(&mut self, target: FocusTarget, seat: &Seat<State>) {
        let output = (target.wl_surface())
            .and_then(|surface| self.workspace_for_surface(&surface))
            .map_or_else(|| seat.focused_or_active_output(), |(_, output)| output);
        self.end_aside_for(&target.clone().into(), &output);
        self.append_focus_stack(target, seat);
        seat.set_window_output(Some(&output));
        self.update_active();
    }

    fn update_active(&mut self) {
        // update activate status
        let focused_windows = self
            .seats
            .iter()
            .filter_map(|seat| {
                if matches!(
                    seat.get_keyboard().unwrap().current_focus(),
                    Some(KeyboardFocusTarget::Group(_)) | Some(KeyboardFocusTarget::LockSurface(_))
                ) {
                    return None;
                }

                let output = seat.active_window_output();
                // Set aside, no window is the active one: its bar icon brings it back.
                if self.desktop_shown(&output) {
                    return None;
                }
                let space = self.active_space(&output).unwrap();
                let stack = space.focus_stack.get(seat);
                stack.last().and_then(|target| match target {
                    FocusTarget::Window(window) => Some(window.clone()),
                    FocusTarget::Fullscreen(_) => None,
                })
            })
            .collect::<Vec<_>>();
        // A drag that rested over a window raised it; the focused window
        // takes the front back only once the drag ends.
        let dragging = self.seats.iter().any(crate::input::dnd_hover::dragging);

        // An app's own tool window taking focus must not make its parent look
        // inactive. Server-side decorations hide when a window deactivates, so
        // a client that moves focus between its own toplevels — Qt apps with a
        // transient utility window do this — would blink its header on and off.
        // A window whose transient child holds focus stays activated, as other
        // window managers draw it.
        let focused_transient_parents = focused_windows
            .iter()
            .filter_map(|window| window.active_window().transient_for())
            .filter_map(|parent| self.element_for_x11_window(parent).cloned())
            .collect::<Vec<_>>();
        let looks_active = |window: &CosmicMapped| {
            focused_windows.contains(window) || focused_transient_parents.contains(window)
        };

        // In game mode the game must stay "activated" even when an exclusive
        // layer surface (e.g. the Super start-menu) takes keyboard focus —
        // otherwise a client like a GTK/Flutter toplevel drops to its default
        // size on deactivation and shrinks out of fullscreen. Keeping it
        // activated does not affect where keys go (the layer still has focus).
        let game_fullscreen = self
            .game_mode
            .active
            .then(|| self.game_mode.game_surface.clone())
            .flatten();
        // A window that left a hidden desktop's fullscreen is back in the lists.
        let on_screen = |window: &CosmicMapped| {
            for (surface, _) in window.windows() {
                surface.set_off_screen(false);
            }
        };

        for output in self.outputs().cloned().collect::<Vec<_>>().into_iter() {
            // A streamed game stays activated whatever the box's user focuses (`stream_hold`).
            let streamed = self.stream_places.has_output(&output.name());
            let set = Shell::realm_mut(&mut self.realms, &self.active_realm)
                .sets
                .get_mut(&output)
                .unwrap();
            if !dragging {
                for focused in focused_windows.iter() {
                    raise_with_children(&mut set.sticky_layer, focused);
                }
            }
            for window in set.sticky_layer.mapped() {
                window.set_activated(looks_active(window));
                window.configure();
                on_screen(window);
            }
            for window in set
                .minimized_windows
                .iter()
                .flat_map(MinimizedWindow::mapped)
            {
                window.set_activated(false);
                window.configure();
            }

            let workspace = &mut set.workspaces[set.active];
            for fs in workspace.get_fullscreen_surfaces() {
                let is_focused = streamed
                    || game_fullscreen.as_ref() == Some(&fs.surface)
                    || self.seats.iter().any(|seat| {
                        if let Some(KeyboardFocusTarget::Fullscreen(s)) =
                            seat.get_keyboard().unwrap().current_focus()
                        {
                            s == fs.surface
                        } else {
                            false
                        }
                    });
                fs.surface.set_activated(is_focused);
                fs.surface.send_configure();
                fs.surface.set_off_screen(false);
            }
            if !dragging {
                for focused in focused_windows.iter() {
                    raise_with_children(&mut workspace.floating_layer, focused);
                }
            }
            for window in workspace.mapped() {
                window.set_activated(streamed || looks_active(window));
                window.configure();
                on_screen(window);
            }
            for m in workspace.minimized_windows.iter() {
                if let Some(window) = m.mapped() {
                    window.set_activated(false);
                    window.configure();
                } else {
                    for surface in m.windows() {
                        surface.set_activated(false);
                        surface.send_configure();
                    }
                }
            }

            for (i, workspace) in set.workspaces.iter().enumerate() {
                if i == set.active {
                    continue;
                }
                for window in workspace.mapped() {
                    window.set_activated(false);
                    window.configure();
                }
                // Left activated, so a hidden game plays on; only listings learn it is away.
                for fs in workspace.get_fullscreen_surfaces() {
                    fs.surface.set_off_screen(true);
                }
            }
        }

        // Focus decides whether a fullscreen window still holds the screen, so
        // a panel hidden for one has to be re-evaluated here as well as on the
        // map/unmap/move paths. Cheap: it returns at once with no auto-hide
        // surfaces registered.
        self.refresh_auto_hide();
    }
}

/// Offers the clipboard and the primary selection to the client that has the keyboard, and to no
/// other. It goes with the focus itself: a paste typed before the offer came would find the old
/// clipboard.
pub fn offer_selections(
    display: &DisplayHandle,
    seat: &Seat<State>,
    focus: Option<&KeyboardFocusTarget>,
) {
    let client = focus
        .and_then(|target| target.wl_surface())
        .and_then(|surface| display.get_client(surface.id()).ok());
    set_data_device_focus(display, seat, client.clone());
    set_primary_focus(display, seat, client);
}

/// Internal, used to ensure that ActiveFocus, KeyboardFocusTarget, and FocusedOutput are all in sync
#[profiling::function]
fn update_focus_state(
    seat: &Seat<State>,
    target: Option<&KeyboardFocusTarget>,
    state: &mut State,
    serial: Option<Serial>,
    should_update_cursor: bool,
) {
    // update keyboard focus
    if let Some(keyboard) = seat.get_keyboard() {
        // remove constraint when target changed
        let old_focus = keyboard.current_focus();
        state.capture_takes_keyboard(old_focus.as_ref(), target);
        if let Some(old_target) = old_focus
            && target != Some(&old_target)
            && let Some(surface) = old_target.wl_surface()
            && let Some(pointer) = seat.get_pointer()
        {
            with_pointer_constraint(&surface, &pointer, |constraint| {
                if let Some(constraint) = constraint {
                    constraint.deactivate();
                }
            });
        }

        if should_update_cursor
            && state.common.config.cosmic_conf.cursor_follows_focus
            && target.is_some()
        {
            //need to borrow mutably for surface under
            let shell = state.common.shell.read();
            // get the top left corner of the target element
            let geometry = shell.focused_geometry(target.unwrap());
            if let Some(geometry) = geometry {
                // get the center of the target element
                let window_center = Point::from((geometry.size.w / 2, geometry.size.h / 2));
                let new_pos = (geometry.loc + window_center).to_f64();

                // create a pointer target from the target element
                let output = shell
                    .outputs()
                    .find(|output| output.geometry().to_f64().contains(new_pos))
                    .cloned()
                    .unwrap_or(seat.active_output());

                crate::input::update_output_image_copy_cursor_position(
                    &shell,
                    &state.common.clock,
                    &output,
                    seat,
                    new_pos,
                );

                let focus = State::surface_under(new_pos, &output, &shell)
                    .map(|(focus, loc)| (focus, loc.as_logical()));
                //drop here to avoid multiple borrows
                mem::drop(shell);
                seat.get_pointer().unwrap().motion(
                    state,
                    focus,
                    &MotionEvent {
                        location: new_pos.as_logical(),
                        serial: SERIAL_COUNTER.next_serial(),
                        time: InputTime::now(),
                    },
                );
            }
        }

        if target.is_some_and(|t| {
            matches!(
                t,
                KeyboardFocusTarget::LayerSurface(layer_surface) if layer_surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
            )
        }) {
            keyboard.unset_grab(state);
        }
        let serial = serial.unwrap_or_else(|| SERIAL_COUNTER.next_serial());
        stream_hold::before_focus_change(state, seat, target, serial);
        state
            .common
            .xwayland_notify_focus_change(target.cloned(), serial);
        ActiveFocus::set(seat, target.cloned());
        keyboard.set_focus(state, target.cloned(), serial);
        // Smithay calls no `focus_changed` when the keyboard goes to nothing.
        if keyboard.current_focus().is_none() {
            offer_selections(&state.common.display_handle, seat, None);
        }
        std::mem::drop(keyboard);

        //update the focused output or set it to the active output
        if target.is_some() {
            // Get focused output calls visible_output_for_surface internally
            // what should happen if the target is some, but it's not visible?
            // should this be an error?
            let output = state.common.shell.read().get_output_for_focus(seat);
            seat.set_focused_output(output.as_ref());
            if !leaves_active_window(target, output.as_ref()) {
                seat.set_window_output(output.as_ref());
            }
        } else {
            seat.set_focused_output(None);
            // Locked with no lock screen yet: which window comes back still depends on it.
            if !state.is_locked() {
                seat.set_window_output(None);
            }
        };
        state.capture_keyboard_moved(seat);
    }
}

/// Whether keyboard focus on `target` leaves the active window where it was: a layer
/// surface, a popup of one (it has no window's output) or the lock screen, as a capture
/// overlay or the launcher on another output must not deactivate the window under them.
fn leaves_active_window(target: Option<&KeyboardFocusTarget>, output: Option<&Output>) -> bool {
    match target {
        Some(KeyboardFocusTarget::LayerSurface(_) | KeyboardFocusTarget::LockSurface(_)) => true,
        Some(KeyboardFocusTarget::Popup(_)) => output.is_none(),
        _ => false,
    }
}

impl Shell {
    /// The modal dialog that takes `target`'s focus: its window's modal child, followed
    /// down to the innermost one. `None` when the window has none open.
    pub fn modal_child_of(&self, target: &KeyboardFocusTarget) -> Option<CosmicMapped> {
        let KeyboardFocusTarget::Element(mapped) = target else {
            return None;
        };
        let mut parent = mapped.clone();
        let mut found = None;
        // Capped, so a client that parents its dialogs in a loop cannot hang the shell.
        for _ in 0..8 {
            let Some(space) = self.space_for(&parent) else {
                break;
            };
            let parent_window = parent.active_window();
            let Some(child) = space
                .mapped()
                .find(|elem| {
                    **elem != parent && elem.active_window().is_modal_child_of(&parent_window)
                })
                .cloned()
            else {
                break;
            };
            found = Some(child.clone());
            parent = child;
        }
        found
    }

    /// Bring `mapped` to the front of its workspace without moving keyboard
    /// focus, as a drag passing over windows needs.
    pub fn raise_without_focus(&mut self, mapped: &CosmicMapped) {
        if let Some(workspace) = self.space_for_mut(mapped) {
            raise_with_children(&mut workspace.floating_layer, mapped);
        }
        self.end_aside_with(mapped);
    }
}

fn raise_with_children(floating_layer: &mut FloatingLayout, focused: &CosmicMapped) {
    // Check if this is an embedded window - if so, raise its parent instead
    let focused_is_embedded = focused
        .windows()
        .any(|(w, _)| crate::wayland::handlers::surface_embed::is_surface_embedded(&w));

    if focused_is_embedded {
        // Find the parent of this embedded window and raise it
        if let Some(embed_info) = focused
            .windows()
            .find_map(|(w, _)| crate::wayland::handlers::surface_embed::get_embed_render_info(&w))
        {
            // Find the parent element by surface_id
            let parent = floating_layer
                .space
                .elements()
                .find(|e| {
                    e.active_window()
                        .wl_surface()
                        .map(|s| s.id().to_string() == embed_info.parent_surface_id)
                        .unwrap_or(false)
                })
                .cloned();

            if let Some(parent) = parent {
                // Raise the parent (which will also render the embedded window on top of it)
                raise_with_children(floating_layer, &parent);
            }
        }
        return;
    }

    if floating_layer.mapped().any(|m| m == focused) {
        // Raise without smithay's activation side effect: it clears the
        // activated state from every other window, and `update_active` sets
        // the correct state for all of them immediately afterwards. Letting
        // the raise do it too deactivates and reactivates the same window
        // within a couple of milliseconds, which blinks its decorations.
        floating_layer.space.raise_element(focused, false);
        // Get the focused window's X11 window ID for transient_for matching
        let focused_x11_window = focused.active_window().x11_key();
        for element in floating_layer
            .space
            .elements()
            .filter(|elem| elem != &focused)
            .filter(|elem| {
                // Check Wayland xdg_toplevel parent
                let wayland_parent = elem
                    .active_window()
                    .0
                    .toplevel()
                    .and_then(|toplevel| toplevel.parent());
                let is_wayland_child = wayland_parent.is_some_and(|parent| {
                    focused
                        .active_window()
                        .wl_surface()
                        .map(Cow::into_owned)
                        .map(|focused| parent == focused)
                        .unwrap_or(false)
                });
                // Check X11 WM_TRANSIENT_FOR
                let is_x11_child = focused_x11_window
                    .is_some_and(|parent| elem.active_window().transient_for() == Some(parent));
                is_wayland_child || is_x11_child
            })
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
        {
            raise_with_children(floating_layer, &element);
        }
    }
}

impl Common {
    /// Moves the keyboard to the lock screen, or off everything before it has a surface.
    pub fn focus_lock_screen(state: &mut State, seat: &Seat<State>) {
        let target = update_focus_target(
            &state.common.shell.read(),
            seat,
            &seat.active_window_output(),
        );
        if seat.get_keyboard().and_then(|k| k.current_focus()) == target {
            return;
        }
        update_focus_state(seat, target.as_ref(), state, None, false);
        state.common.shell.write().update_active();
    }

    #[profiling::function]
    pub fn refresh_focus(state: &mut State) {
        if state.is_locked() {
            state.keep_input_on_lock();
        }
        let seats = state
            .common
            .shell
            .read()
            .seats
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        for seat in &seats {
            let mut xwayland_grab = seat
                .user_data()
                .get_or_insert(XWaylandGrabSeatData::default)
                .grab
                .lock()
                .unwrap();
            xwayland_grab.take_if(|(surface, g)| !g.grab().is_alive() || !surface.alive());

            {
                let shell = state.common.shell.read();
                let focused_output = seat.focused_output();
                let active_output = seat.active_output();

                // If the focused or active output is not in the list of outputs, switch to the first output
                if focused_output.is_some_and(|f| !shell.outputs().any(|o| &f == o)) {
                    seat.set_focused_output(None);
                }
                if seat
                    .window_output()
                    .is_some_and(|w| !shell.outputs().any(|o| &w == o))
                {
                    seat.set_window_output(None);
                }
                if !shell.outputs().any(|o| o == &active_output) {
                    if let Some(other) = shell.outputs().next() {
                        seat.set_active_output(other);
                    }
                    continue;
                }
            }

            update_pointer_focus(state, seat);

            let output = seat.focused_or_active_output();
            let mut shell = state.common.shell.write();
            let last_known_focus = ActiveFocus::get(seat);

            if let Some(target) = last_known_focus {
                if target.alive() {
                    if focus_target_is_valid(&mut shell, seat, &output, target) {
                        continue; // Focus is valid
                    } else {
                        trace!("Wrong Window, focus fixup");
                    }
                } else {
                    if let KeyboardFocusTarget::Popup(_) = target
                        && let Some(popup_grab) = seat
                            .user_data()
                            .get::<PopupGrabData>()
                            .and_then(|x| x.take())
                        && !popup_grab.has_ended()
                        && let Some(new) = popup_grab.current_grab()
                    {
                        trace!("restore focus to previous popup grab");
                        std::mem::drop(shell);
                        // TODO: verify whether cursor should be updated at end of popup grab
                        update_focus_state(
                            seat,
                            Some(&new),
                            state,
                            Some(SERIAL_COUNTER.next_serial()),
                            false,
                        );
                        seat.user_data()
                            .get_or_insert::<PopupGrabData, _>(PopupGrabData::default)
                            .set(Some(popup_grab));
                        continue;
                    }
                    trace!("Surface dead, focus fixup");
                }
            } else {
                let workspace = shell.active_space(&output).unwrap();
                let focus_stack = workspace.focus_stack.get(seat);
                let window_waiting = focus_stack.last().is_some() && !shell.desktop_shown(&output);

                if !unfocused_needs_fixup(shell.session_lock.is_some(), window_waiting) {
                    continue; // Focus is valid
                } else {
                    trace!("No previous window, focus fixup");
                }
            }

            // fixup focus
            {
                // also remove popup grabs, if we are switching focus
                if let Some(mut popup_grab) = seat
                    .user_data()
                    .get::<PopupGrabData>()
                    .and_then(|x| x.take())
                    && !popup_grab.has_ended()
                {
                    popup_grab.ungrab(PopupUngrabStrategy::All);
                }

                // Focus that falls off a layer surface goes back to the window it came from,
                // on whichever output that is.
                let target = update_focus_target(&shell, seat, &seat.active_window_output());
                std::mem::drop(shell);
                //I can probably feature gate this condition
                debug!("Restoring focus to {:?}", target.as_ref());

                update_focus_state(seat, target.as_ref(), state, None, false);
            }
        }

        // `focus_changed` does this too, but hears nothing when the active element of a stack
        // changes.
        for seat in &seats {
            if let Some(keyboard) = seat.get_keyboard() {
                let focus = keyboard.current_focus();
                offer_selections(&state.common.display_handle, seat, focus.as_ref());
            }
        }

        state.common.shell.write().update_active()
    }

    /// Hands the keyboard on as soon as the surface holding it, a layer surface or a popup of
    /// one, goes away or gives it up: the next refresh can be 150 ms off, and the keys typed
    /// until then are lost.
    pub fn refocus_off_closed_surface(state: &mut State, surface: &ObjectId) {
        let seats = state
            .common
            .shell
            .read()
            .seats
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut moved = false;
        for seat in &seats {
            let Some(focus) = seat.get_keyboard().and_then(|k| k.current_focus()) else {
                continue;
            };
            if focus.wl_surface().is_none_or(|s| s.id() != *surface) {
                continue;
            }
            let grab_data = seat.user_data().get::<PopupGrabData>();
            let mut grab = grab_data.and_then(|data| data.take());
            // A window's popup grab hands the keys back to the window, and a nested popup's to
            // the one under it; a layer surface's last popup would hand them to a panel.
            if let KeyboardFocusTarget::Popup(_) = focus
                && !grab.as_ref().is_some_and(|grab| {
                    matches!(
                        grab.keyboard_grab_start_data().focus,
                        Some(KeyboardFocusTarget::LayerSurface(_))
                    ) && !matches!(grab.current_grab(), Some(KeyboardFocusTarget::Popup(_)))
                })
            {
                if let Some(data) = grab_data {
                    data.set(grab);
                }
                continue;
            }
            if let Some(grab) = grab.as_mut()
                && !grab.has_ended()
            {
                grab.ungrab(PopupUngrabStrategy::All);
            }
            let target = update_focus_target(
                &state.common.shell.read(),
                seat,
                &seat.active_window_output(),
            );
            debug!("Focus off a closed surface to {:?}", target.as_ref());
            update_focus_state(seat, target.as_ref(), state, None, false);
            moved = true;
        }
        if moved {
            state.common.shell.write().update_active();
        }
    }
}

fn focus_target_is_valid(
    shell: &mut Shell,
    seat: &Seat<State>,
    output: &Output,
    target: KeyboardFocusTarget,
) -> bool {
    // A sandboxed app's layer surface never takes the keyboard where the shell keeps it.
    if let KeyboardFocusTarget::LayerSurface(layer_surface) = &target
        && !shell.layer_may_take_keyboard(layer_surface)
    {
        return false;
    }

    let overlay = game_overlay_grab(shell, output);
    match keyboard_held(
        shell.session_lock.is_some(),
        overlay.is_some(),
        exclusive_layer_surface_layer(shell),
    ) {
        KeyboardHeld::Locked => return matches!(target, KeyboardFocusTarget::LockSurface(_)),
        // A blocking game overlay is rendered above the game from its own workspace.
        KeyboardHeld::GameOverlay => {
            if let Some(surface) = overlay.as_ref().and_then(|grab| grab.wl_surface())
                && target.has_surface(shell, &surface)
            {
                return true;
            }
        }
        // Only exclusive shell surfaces can have focus, on the highest layer with them.
        KeyboardHeld::ExclusiveLayer(layer, sandboxed) => {
            return if let KeyboardFocusTarget::LayerSurface(layer_surface) = target {
                let data = layer_surface.cached_state();
                (data.keyboard_interactivity, data.layer)
                    == (KeyboardInteractivity::Exclusive, layer)
                    && shell.is_layer_focusable(&layer_surface.wl_surface().id())
                    && layer_sandboxed(&layer_surface) == sandboxed
            } else {
                false
            };
        }
        KeyboardHeld::Free => {}
    }

    // Windows set aside for the desktop take no keys.
    if shell.desktop_shown(output)
        && matches!(
            target,
            KeyboardFocusTarget::Element(_)
                | KeyboardFocusTarget::Group(_)
                | KeyboardFocusTarget::Fullscreen(_)
        )
    {
        return false;
    }

    match target {
        KeyboardFocusTarget::Element(mapped) => {
            if seat
                .user_data()
                .get::<SeatMoveGrabState>()
                .is_some_and(|state| {
                    state
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|state| state.element() == mapped)
                })
            {
                return true;
            }

            let is_sticky = shell
                .workspaces()
                .sets
                .get(output)
                .unwrap()
                .sticky_layer
                .mapped()
                .any(|m| m == &mapped);

            let workspace = shell.active_space(output).unwrap();
            let focus_stack = workspace.focus_stack.get(seat);
            let is_in_focus_stack = focus_stack.last().map(|m| m == &mapped).unwrap_or(false);
            if is_sticky && !is_in_focus_stack {
                shell.append_focus_stack(mapped, seat);
            }

            is_sticky || is_in_focus_stack
        }
        KeyboardFocusTarget::LayerSurface(layer) => {
            // Hidden surfaces stay in the layer map; without this guard a focus that
            // landed on one is "valid" forever and refresh_focus never repairs it
            // (the exclusive arm above and update_focus_target already check this).
            layer_map_for_output(output).layers().any(|l| l == &layer)
                && shell.is_layer_focusable(&layer.wl_surface().id())
                && !hidden_under_fullscreen(shell, seat, output, &layer)
        }
        KeyboardFocusTarget::Group(WindowGroup { node, .. }) => shell
            .workspaces()
            .active(output)
            .unwrap()
            .1
            .tiling_layer
            .has_node(&node),
        KeyboardFocusTarget::Fullscreen(window) => {
            let workspace = shell.active_space(output).unwrap();
            workspace
                .get_fullscreen_surfaces()
                .any(|f| f.surface == window)
        }
        KeyboardFocusTarget::Popup(_) => true,
        KeyboardFocusTarget::LockSurface(_) => false,
    }
}

/// A shell surface below the Overlay layer is not drawn over a fullscreen window that holds
/// the screen, so it must not keep the keyboard from it either.
fn hidden_under_fullscreen(
    shell: &Shell,
    seat: &Seat<State>,
    output: &Output,
    layer: &LayerSurface,
) -> bool {
    layer.cached_state().layer != Layer::Overlay
        && shell.active_space(output).is_some_and(|workspace| {
            crate::shell::fullscreen_holds_screen(workspace, seat, output, false)
        })
}

pub(crate) fn update_focus_target(
    shell: &Shell,
    seat: &Seat<State>,
    output: &Output,
) -> Option<KeyboardFocusTarget> {
    let overlay = game_overlay_grab(shell, output);
    let held = keyboard_held(
        shell.session_lock.is_some(),
        overlay.is_some(),
        exclusive_layer_surface_layer(shell),
    );
    if let Some(session_lock) = &shell.session_lock {
        // Only a lock screen that has drawn hears keys: nothing typed is lost when one that never
        // draws is replaced (`State::lock_screen_missing`).
        let ready = |s: &&LockSurface| s.alive() && SessionLock::drawn(s);
        session_lock
            .surfaces
            .get(output)
            .filter(ready)
            // Another output's will do, so typing always reaches the lock screen.
            .or_else(|| session_lock.surfaces.values().find(ready))
            .cloned()
            .map(KeyboardFocusTarget::from)
    } else if let Some(grab) = overlay.filter(|_| held == KeyboardHeld::GameOverlay) {
        crate::dbus::game_mode::focus_target_for(shell, &grab)
    } else if let KeyboardHeld::ExclusiveLayer(layer, sandboxed) = held {
        // Else another output's: an overlay on every output closes one surface at a time, and
        // the keyboard stays on what is left of it until the window gets it back.
        std::iter::once(output)
            .chain(shell.outputs())
            .find_map(|output| {
                layer_map_for_output(output)
                    .layers()
                    .find(|layer_surface| {
                        let data = layer_surface.cached_state();
                        (data.keyboard_interactivity, data.layer)
                            == (KeyboardInteractivity::Exclusive, layer)
                            // Skip hidden, hiding and off-screen-workspace surfaces — no focus
                            && shell.is_layer_focusable(&layer_surface.wl_surface().id())
                            && layer_sandboxed(layer_surface) == sandboxed
                    })
                    .cloned()
            })
            .map(KeyboardFocusTarget::from)
    } else if shell.desktop_shown(output) {
        None
    } else {
        let workspace = shell.active_space(output).unwrap();

        if let Some(Trigger::KeyboardSwap(_, desc)) = shell.overview_mode().0.active_trigger()
            && workspace.handle == desc.handle
            && workspace.tiling_layer.has_node(&desc.node)
            && let Some(focus) = workspace.tiling_layer.node_desc_to_focus(desc)
        {
            return Some(focus);
        }

        workspace
            .focus_stack
            .get(seat)
            .last()
            .cloned()
            .map(Into::<KeyboardFocusTarget>::into)
            .or_else(|| {
                workspace
                    .mapped()
                    .next()
                    .cloned()
                    .map(KeyboardFocusTarget::Element)
                    .or_else(|| {
                        workspace
                            .get_fullscreen(seat)
                            .cloned()
                            .map(|fs| KeyboardFocusTarget::Fullscreen(fs.surface))
                    })
            })
    }
}

pub(crate) fn update_pointer_focus(state: &mut State, seat: &Seat<State>) {
    if let Some(pointer) = seat.get_pointer() {
        let mut output = seat.active_output();
        let mut position = pointer.current_location().as_global();

        let mut shell = state.common.shell.write();
        // An output change, such as a larger scale, can leave the pointer outside every output.
        let outputs = shell.outputs().cloned().collect::<Vec<_>>();
        let geometries = outputs
            .iter()
            .map(|output| output.geometry().to_f64())
            .collect::<Vec<_>>();
        let clamped = pointer_sync::clamp_into(position, &geometries);
        if let Some((index, point)) = clamped {
            debug!(from = ?position, to = ?point, "pointer brought back onto an output");
            output = outputs[index].clone();
            position = point;
            seat.set_active_output(&output);
            shell.update_pointer_position(position.to_local(&output), &output);
        }
        let under = State::surface_under(position, &output, &shell)
            .map(|(target, pos)| (target, pos.as_logical()));
        drop(shell);

        let last = mem::replace(
            &mut *seat
                .user_data()
                .get_or_insert(pointer_sync::LastPointerUnder::default)
                .0
                .lock()
                .unwrap(),
            under.clone(),
        );
        let focus_changed =
            pointer.current_focus().as_ref() != under.as_ref().map(|(target, _)| target);
        // A locked pointer keeps its surface-local position, wherever the surface goes.
        let moved = pointer_sync::moved_under(last.as_ref(), under.as_ref())
            && !under
                .as_ref()
                .and_then(|(target, _)| target.wl_surface())
                .is_some_and(|surface| {
                    with_pointer_constraint(&surface, &pointer, |constraint| {
                        constraint.is_some_and(|constraint| {
                            constraint.is_active()
                                && matches!(&*constraint, PointerConstraint::Locked(_))
                        })
                    })
                });
        if clamped.is_some() || focus_changed || moved {
            pointer.motion(
                state,
                under,
                &MotionEvent {
                    location: position.as_logical(),
                    serial: SERIAL_COUNTER.next_serial(),
                    time: InputTime::now(),
                },
            );
            pointer.frame(state);
        }
        letterbox::sync(state, seat);
    }
}

/// The surface with the keyboard, once the person pressed a key in it.
#[derive(Default)]
struct TypedIn(Mutex<Option<ObjectId>>);

/// The person pressed a key in `surface`; with `None` the keyboard moved on.
pub fn note_typing(seat: &Seat<State>, surface: Option<&WlSurface>) {
    let typed = seat.user_data().get_or_insert_threadsafe(TypedIn::default);
    *typed.0.lock().unwrap() = surface.map(Resource::id);
}

// Get the top-most layer, if any, with at least one surface with exclusive keyboard interactivity,
// and whether it is a sandboxed app's: the session's own win over any app's, on any layer, so an
// app in a workspace never holds the keyboard over a prompt of the shell's.
// Only considers surface in `Top` or `Overlay` layer.
/// What claims the keyboard first. The overlay the user opened over a game outranks an exclusive
/// layer surface: a launcher left open behind the game kept the keys, and Escape then reached the game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyboardHeld {
    Locked,
    GameOverlay,
    ExclusiveLayer(Layer, bool),
    Free,
}

/// With nothing focused, the keyboard goes to the lock surface while the session is
/// locked, else to the window waiting in the focus stack, if any. Typing on a lock
/// screen raised over an empty desktop reached nothing.
fn unfocused_needs_fixup(locked: bool, window_waiting: bool) -> bool {
    locked || window_waiting
}

fn keyboard_held(
    locked: bool,
    game_overlay: bool,
    exclusive_layer: Option<(Layer, bool)>,
) -> KeyboardHeld {
    match (locked, game_overlay, exclusive_layer) {
        (true, ..) => KeyboardHeld::Locked,
        (false, true, _) => KeyboardHeld::GameOverlay,
        (false, false, Some((layer, sandboxed))) => KeyboardHeld::ExclusiveLayer(layer, sandboxed),
        (false, false, None) => KeyboardHeld::Free,
    }
}

/// Game mode's input grab while it is drawn over the game on `output`.
fn game_overlay_grab(shell: &Shell, output: &Output) -> Option<CosmicSurface> {
    let grab = shell.game_mode.input_grab.as_ref()?;
    (shell.game_mode_on_screen(output) && grab.alive() && shell.is_surface_mapped(grab))
        .then(|| grab.clone())
}

impl Shell {
    /// The surfaces that hold the keyboard exclusively, as a password prompt or an open menu does.
    pub fn keyboard_holders(&self) -> Vec<ObjectId> {
        let mut holders = Vec::new();
        for output in self.outputs() {
            for layer in layer_map_for_output(output).layers() {
                let state = layer.cached_state();
                if state.keyboard_interactivity == KeyboardInteractivity::Exclusive
                    && matches!(state.layer, Layer::Top | Layer::Overlay)
                    && self.is_layer_focusable(&layer.wl_surface().id())
                {
                    holders.push(layer.wl_surface().id());
                }
            }
        }
        holders
    }

    /// The panel the person types in. Its hold on the keyboard is on demand, so it loses it for
    /// good to a window that takes it.
    pub fn field_in_use(&self) -> Option<ObjectId> {
        let seat = self.seats.last_active();
        let focus = seat.get_keyboard()?.current_focus()?;
        let typing = seat.user_data().get::<TypedIn>().is_some_and(|typed| {
            let typed = typed.0.lock().unwrap();
            typed.is_some() && *typed == focus.wl_surface().map(|surface| surface.id())
        });
        let panel = match focus {
            KeyboardFocusTarget::LayerSurface(layer) => layer.wl_surface().clone(),
            KeyboardFocusTarget::Popup(popup) => find_popup_root_surface(&popup).ok()?,
            _ => return None,
        };
        let over_windows = |output: &Output| {
            layer_map_for_output(output)
                .layer_for_surface(&panel, WindowSurfaceType::TOPLEVEL)
                .is_some_and(|l| matches!(l.cached_state().layer, Layer::Top | Layer::Overlay))
        };
        (typing && self.outputs().any(over_windows)).then(|| panel.id())
    }

    /// Whether an open menu or a prompt has the keyboard. A window gets it once that closes.
    fn menu_or_prompt_open(&self, output: &Output) -> bool {
        let held = keyboard_held(
            self.session_lock.is_some(),
            game_overlay_grab(self, output).is_some(),
            exclusive_layer_surface_layer(self),
        );
        matches!(held, KeyboardHeld::ExclusiveLayer(..))
    }
}

fn exclusive_layer_surface_layer(shell: &Shell) -> Option<(Layer, bool)> {
    let mut session = None;
    let mut sandboxed = None;
    for output in shell.outputs() {
        for layer_surface in layer_map_for_output(output).layers() {
            // Skip hidden, hiding and off-screen-workspace surfaces — no exclusive focus
            if !shell.is_layer_focusable(&layer_surface.wl_surface().id()) {
                continue;
            }
            let data = layer_surface.cached_state();
            let top = if layer_sandboxed(layer_surface) {
                &mut sandboxed
            } else {
                &mut session
            };
            if data.keyboard_interactivity == KeyboardInteractivity::Exclusive
                && data.layer as u32 >= top.unwrap_or(Layer::Top) as u32
            {
                *top = Some(data.layer);
            }
        }
    }
    session
        .map(|layer| (layer, false))
        .or(sandboxed.map(|layer| (layer, true)))
}

/// Whether `layer` is a sandboxed app's.
fn layer_sandboxed(layer: &LayerSurface) -> bool {
    layer
        .wl_surface()
        .client()
        .is_some_and(|client| crate::display_grants::sandboxed(&client))
}

#[cfg(test)]
mod tests {
    use super::{KeyboardHeld, keyboard_held, unfocused_needs_fixup};
    use smithay::wayland::shell::wlr_layer::Layer;

    #[test]
    fn quick_access_over_a_game_takes_the_keyboard_from_a_launcher_left_open() {
        assert_eq!(
            keyboard_held(false, true, Some((Layer::Overlay, false))),
            KeyboardHeld::GameOverlay
        );
        assert_eq!(
            keyboard_held(false, true, Some((Layer::Top, true))),
            KeyboardHeld::GameOverlay
        );
    }

    #[test]
    fn the_lock_screen_keeps_the_keyboard_over_quick_access() {
        assert_eq!(
            keyboard_held(true, true, Some((Layer::Overlay, false))),
            KeyboardHeld::Locked
        );
    }

    #[test]
    fn a_lock_screen_over_an_empty_desktop_takes_the_keyboard() {
        assert!(unfocused_needs_fixup(true, false), "nothing was focused");
        assert!(unfocused_needs_fixup(true, true));
        assert!(unfocused_needs_fixup(false, true), "a window waits");
        assert!(!unfocused_needs_fixup(false, false), "nothing to focus");
    }

    #[test]
    fn with_no_overlay_an_exclusive_layer_keeps_the_keyboard() {
        assert_eq!(
            keyboard_held(false, false, Some((Layer::Top, false))),
            KeyboardHeld::ExclusiveLayer(Layer::Top, false)
        );
        assert_eq!(keyboard_held(false, false, None), KeyboardHeld::Free);
    }
}
