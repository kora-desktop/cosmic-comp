// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    backend::virtual_output::is_virtual,
    shell::{PendingLayer, layer_screen},
    utils::prelude::*,
};
use smithay::{
    desktop::{LayerSurface, PopupKind, WindowSurfaceType, layer_map_for_output},
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_output::WlOutput},
    wayland::shell::{
        wlr_layer::{
            Layer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler, WlrLayerShellState,
        },
        xdg::PopupSurface,
    },
};

/// Where a new layer surface goes.
#[derive(Debug, PartialEq)]
enum LayerPlacement {
    /// No output asked for: the active one.
    Active,
    On(Output),
    /// The output asked for is gone, no longer shown, or a stream output, which shows its
    /// game or nothing: a panel there was in the stream until the game covered it.
    Gone,
}

/// `requested` is `None` when the client named no output, and `Some(None)` when the
/// output it named no longer exists.
fn place_layer(
    requested: Option<Option<Output>>,
    shown: impl Fn(&Output) -> bool,
) -> LayerPlacement {
    match requested {
        None => LayerPlacement::Active,
        Some(Some(output)) if shown(&output) && !is_virtual(&output) => LayerPlacement::On(output),
        Some(_) => LayerPlacement::Gone,
    }
}

/// The output a new layer surface opens on, none when it is to be closed. One that named no
/// output stays on the active output even when no screen is left (a laptop streaming with
/// its lid closed): closing it makes a client that asks again, as the launcher does, ask
/// every 50 ms for as long as the stream runs.
fn layer_output<'a>(
    requested: Option<Option<Output>>,
    shown: impl Fn(&Output) -> bool,
    active: Output,
    outputs: impl Iterator<Item = &'a Output>,
) -> Option<Output> {
    match place_layer(requested, shown) {
        LayerPlacement::Active => Some(layer_screen(active.clone(), outputs).unwrap_or(active)),
        LayerPlacement::On(output) => Some(output),
        LayerPlacement::Gone => None,
    }
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.common.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let mut shell = self.common.shell.write();
        let seat = shell.seats.last_active().clone();
        let no_output = wl_output.is_none();
        let requested = wl_output.as_ref().map(Output::from_resource);
        let output = layer_output(
            requested,
            |output| shell.outputs().any(|o| o == output),
            seat.active_output(),
            shell.outputs(),
        );
        let Some(output) = output else {
            // Placed elsewhere, a surface for a gone output would never be closed, and a
            // client with a surface per output shows two.
            std::mem::drop(shell);
            surface.send_close();
            return;
        };
        let layer_surface = LayerSurface::new(surface, namespace);
        crate::shell::notification_banners::mark(&layer_surface);
        if no_output {
            shell
                .output_agnostic_layers
                .insert(layer_surface.wl_surface().id());
        }
        shell.pending_layers.push(PendingLayer {
            surface: layer_surface,
            output,
            seat,
        });
    }

    fn new_popup(&mut self, _parent: WlrLayerSurface, popup: PopupSurface) {
        self.common
            .shell
            .read()
            .unconstrain_popup(&PopupKind::from(popup.clone()));

        if let Err(err) = popup.send_configure() {
            tracing::warn!("Unable to configure popup. {err:?}",);
        } else {
            self.common
                .popups
                .track_popup(PopupKind::from(popup))
                .unwrap();
        }
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        if self.capture_hold.is_some() {
            self.common
                .event_loop_handle
                .insert_idle(|state| state.end_capture_hold_if_ready(false));
        }
        let surface_id = surface.wl_surface().id();
        let mut shell = self.common.shell.write();

        // Read before the realm is forgotten below: whether this layer was on
        // screen decides whether its death may latch the frame.
        let torn_off_realm = shell.is_layer_off_realm(&surface_id);
        let wallpaper_lost = shell.wallpaper_in_view(&surface_id);

        // Clean up visibility tracking for this surface
        shell.remove_hidden_surface(&surface_id);
        shell.remove_layer_realm(&surface_id);
        shell.remove_client_exclusive_zone(&surface_id);
        shell.remove_layer_fade_in(&surface_id);
        shell.remove_layer_fade_out(&surface_id);
        shell.remove_layer_open(&surface_id);
        shell.remove_layer_close(&surface_id);
        shell.layer_slides.retain(|s| s.surface_id != surface_id);
        shell.output_agnostic_layers.remove(&surface_id);
        shell.pointer_following_layers.remove(&surface_id);
        shell.focus_following_layers.remove(&surface_id);
        shell.exclusive_focus_granted.remove(&surface_id);
        shell.given_up_overlays.remove(&surface_id);

        // Release this surface's blurred backdrop. It is a full-output-sized GPU
        // texture, and the cache is otherwise only pruned when a whole output
        // goes away, so skipping this leaks one texture per destroyed layer.

        // Clean up any edge-resize state for this surface: a panel destroyed mid
        // drag/animation must not leave a stuck ghost, grab target, spring or settle.
        // (A stuck settle in particular would keep the dispatch loop re-evaluating
        // edge hover every iteration forever.)
        if shell
            .edge_drag_ghost
            .as_ref()
            .is_some_and(|g| g.surface_id == surface_id)
        {
            shell.edge_drag_ghost = None;
        }
        if shell
            .edge_hover
            .as_ref()
            .is_some_and(|h| h.surface_id == surface_id)
        {
            shell.edge_hover = None;
        }
        if shell
            .active_layer_resize
            .as_ref()
            .is_some_and(|r| r.surface_id == surface_id)
        {
            shell.active_layer_resize = None;
        }
        if shell
            .layer_resize_settle
            .as_ref()
            .is_some_and(|r| r.surface_id == surface_id)
        {
            shell.layer_resize_settle = None;
        }
        if shell
            .active_layer_resize_anim
            .as_ref()
            .is_some_and(|a| a.surface_id == surface_id)
        {
            shell.active_layer_resize_anim = None;
        }
        if shell
            .layer_maximize
            .as_ref()
            .is_some_and(|m| m.surface_id == surface_id)
        {
            shell.layer_maximize = None;
        }

        let maybe_output = shell
            .outputs()
            .find(|o| {
                let map = layer_map_for_output(o);
                map.layer_for_surface(surface.wl_surface(), WindowSurfaceType::TOPLEVEL)
                    .is_some()
            })
            .cloned();

        if let Some(output) = maybe_output {
            let torn_layer;
            {
                let mut map = layer_map_for_output(&output);
                let layer = map
                    .layer_for_surface(surface.wl_surface(), WindowSurfaceType::TOPLEVEL)
                    .unwrap()
                    .clone();
                torn_layer = layer.layer();
                map.unmap_layer(&layer);
            }

            // Latch the current frame the instant the outgoing UI dies, before the
            // schedule_render below composites a content-less frame the freeze would
            // capture. Desktop: the wallpaper (Background) dies — a wallpaper CHANGE also
            // lands here and is released by the fresh map. Greeter: it has no wallpaper, so
            // an Overlay teardown in a session with no Background layer is the signal.
            // A kiosk child means this compositor IS the greeter (`cosmic-comp <greeter>`);
            // a desktop is spawned by cosmic-session with no child. Structural, unlike
            // "has no wallpaper", which is also true of a desktop whose cosmic-bg is
            // disabled or has crashed — there, every popup close would arm the hold.
            // A workspace's own wallpaper dies with it, deleted or gone cold;
            // off screen that changes nothing visible and must not park the
            // output for five seconds.
            // Nor when only the wallpaper changes and a desktop still has one to
            // show: its client lives on, where a session's end takes it along.
            shell.wallpaper_lost(&wallpaper_lost);
            let changes = surface.wl_surface().client().is_some() && shell.has_wallpaper(&output);
            let is_kiosk = self.common.kiosk_child.is_some();
            let should_arm = freeze_hold_arms(
                crate::freeze_on_exit_enabled(),
                shell.logout_hold,
                torn_layer,
                torn_off_realm || changes,
                is_kiosk,
            );
            if should_arm {
                shell.logout_hold = true;
                tracing::debug!(
                    ?torn_layer,
                    "freeze hold: latching last frame for session handoff"
                );
                let _ = self.common.event_loop_handle.insert_source(
                    smithay::reexports::calloop::timer::Timer::from_duration(
                        std::time::Duration::from_secs(5),
                    ),
                    |_, _, state: &mut State| {
                        let mut shell = state.common.shell.write();
                        if shell.logout_hold {
                            tracing::warn!("logout hold: timeout, releasing");
                            shell.logout_hold = false;
                            let outputs = shell.outputs().cloned().collect::<Vec<_>>();
                            drop(shell);
                            for output in outputs {
                                state.backend.schedule_render(&output);
                            }
                        }
                        smithay::reexports::calloop::timer::TimeoutAction::Drop
                    },
                );
            }

            // Update layer blur cache after unmapping

            shell.workspaces_mut().recalculate();

            self.backend.schedule_render(&output);
        }
        std::mem::drop(shell);

        Common::refocus_off_closed_surface(self, &surface_id);
    }
}

/// Whether a layer surface's teardown latches the last frame for the session
/// handoff. Desktop: the wallpaper on screen dying — a wallpaper change with
/// nothing to stand in lands here too, and the fresh map releases it. `unseen`:
/// the wallpaper of a workspace that is off screen dies with that workspace,
/// and nothing on screen changed.
/// Greeter: it has no wallpaper, so a Top or Overlay teardown is the signal.
fn freeze_hold_arms(
    enabled: bool,
    already_held: bool,
    torn: smithay::wayland::shell::wlr_layer::Layer,
    unseen: bool,
    is_kiosk: bool,
) -> bool {
    use smithay::wayland::shell::wlr_layer::Layer;
    if !enabled || already_held {
        return false;
    }
    match torn {
        Layer::Background => !unseen,
        Layer::Top | Layer::Overlay => is_kiosk,
        Layer::Bottom => false,
    }
}

#[cfg(test)]
mod tests {
    use super::freeze_hold_arms;
    use smithay::wayland::shell::wlr_layer::Layer;

    #[test]
    fn the_wallpaper_on_screen_dying_latches_the_frame() {
        assert!(freeze_hold_arms(
            true,
            false,
            Layer::Background,
            false,
            false
        ));
    }

    #[test]
    fn a_workspaces_wallpaper_dying_off_screen_holds_nothing() {
        assert!(!freeze_hold_arms(
            true,
            false,
            Layer::Background,
            true,
            false
        ));
    }

    #[test]
    fn only_the_greeter_arms_on_its_own_ui() {
        assert!(freeze_hold_arms(true, false, Layer::Overlay, false, true));
        assert!(freeze_hold_arms(true, false, Layer::Top, false, true));
        assert!(!freeze_hold_arms(true, false, Layer::Overlay, false, false));
        assert!(!freeze_hold_arms(true, false, Layer::Bottom, false, true));
    }

    #[test]
    fn a_hold_is_neither_doubled_nor_armed_when_disabled() {
        assert!(!freeze_hold_arms(
            true,
            true,
            Layer::Background,
            false,
            false
        ));
        assert!(!freeze_hold_arms(
            false,
            false,
            Layer::Background,
            false,
            false
        ));
    }
}

#[cfg(test)]
mod placement_tests {
    use super::{LayerPlacement, layer_output, place_layer};
    use smithay::output::{Output, PhysicalProperties, Subpixel};

    fn output(name: &str) -> Output {
        Output::new(
            name.into(),
            PhysicalProperties {
                size: (600, 340).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        )
    }

    #[test]
    fn a_surface_without_an_output_goes_to_the_active_one() {
        assert_eq!(place_layer(None, |_| true), LayerPlacement::Active);
    }

    #[test]
    fn a_surface_goes_on_the_shown_output_it_names() {
        let dp = output("DP-1");
        assert_eq!(
            place_layer(Some(Some(dp.clone())), |o| *o == dp),
            LayerPlacement::On(dp)
        );
    }

    #[test]
    fn a_surface_for_a_gone_output_is_closed_not_moved() {
        assert_eq!(place_layer(Some(None), |_| true), LayerPlacement::Gone);
    }

    #[test]
    fn a_surface_for_an_output_no_longer_shown_is_closed() {
        let unplugged = output("DP-2");
        let shown = output("DP-1");
        assert_eq!(
            place_layer(Some(Some(unplugged)), |o| *o == shown),
            LayerPlacement::Gone
        );
    }

    /// A panel on every output asks for the stream output too; there it would be in the
    /// game's stream until the game covers it.
    #[test]
    fn a_surface_for_a_stream_output_is_closed() {
        let stream = crate::backend::virtual_output::stream_output_for_tests("VIRTUAL-1", 1920);
        assert_eq!(
            place_layer(Some(Some(stream.clone())), |o| *o == stream),
            LayerPlacement::Gone
        );
    }

    /// A laptop streaming with its lid closed has only the stream output. A surface that
    /// names none is kept on it: closing it makes the launcher ask again 20 times a second.
    #[test]
    fn a_surface_naming_no_output_is_kept_when_only_a_stream_output_exists() {
        let stream = crate::backend::virtual_output::stream_output_for_tests("VIRTUAL-1", 0);
        let outputs = [stream.clone()];
        assert_eq!(
            layer_output(None, |o| *o == stream, stream.clone(), outputs.iter()),
            Some(stream.clone())
        );
        // One that names the stream output is still closed: the bar stays out.
        assert_eq!(
            layer_output(
                Some(Some(stream.clone())),
                |o| *o == stream,
                stream.clone(),
                outputs.iter()
            ),
            None
        );
    }

    /// With a screen beside the stream output, a surface that names none goes to the screen
    /// even when the stream output is the active one.
    #[test]
    fn a_surface_naming_no_output_moves_off_a_stream_output_to_a_screen() {
        let stream = crate::backend::virtual_output::stream_output_for_tests("VIRTUAL-1", 1920);
        let screen = output("DP-1");
        let outputs = [stream.clone(), screen.clone()];
        assert_eq!(
            layer_output(None, |_| true, stream, outputs.iter()),
            Some(screen)
        );
    }
}
