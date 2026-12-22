// SPDX-License-Identifier: GPL-3.0-only

//! While the session is locked, its lock screen alone gets input.
//!
//! Locking ends what held the keyboard, the pointer or touch. Nothing that sets a grab later
//! has to know about the lock: every input event and focus refresh ends what it finds.

use smithay::{
    backend::input::{ButtonState, InputTime},
    desktop::PopupUngrabStrategy,
    input::{
        Seat, SeatHandler,
        pointer::{ButtonEvent, ClickGrab},
        tablet::{
            TabletSeatTrait,
            tool::{ProximityInEvent, ProximityOutEvent, TabletToolHandle},
        },
        touch::TouchDownGrab,
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::seat::WaylandFocus,
};

use crate::{
    input::fingers,
    shell::{SessionLock, Shell, focus::target::KeyboardFocusTarget},
    state::{Common, State},
    utils::prelude::*,
    wayland::handlers::xdg_shell::PopupGrabData,
};

/// Ends every grab on `seat`, and any button or finger held on a surface.
pub fn end_grabs<D: SeatHandler + 'static>(seat: &Seat<D>, data: &mut D) {
    if let Some(keyboard) = seat.get_keyboard()
        && keyboard.is_grabbed()
    {
        keyboard.unset_grab(data);
    }
    if let Some(pointer) = seat.get_pointer()
        && pointer.is_grabbed()
    {
        pointer.unset_grab(data, SERIAL_COUNTER.next_serial(), InputTime::now());
    }
    if let Some(touch) = seat.get_touch() {
        touch.unset_grab(data);
        fingers::cancel(seat, data);
    }
}

/// Whether something holds `seat` besides a button or finger down on the lock screen.
pub fn is_held<D: SeatHandler + 'static>(seat: &Seat<D>) -> bool {
    let keyboard = seat.get_keyboard().is_some_and(|k| k.is_grabbed());
    let pointer = seat
        .get_pointer()
        .and_then(|p| p.with_grab(|_, grab| !grab.is::<ClickGrab<D>>()));
    let touch = seat
        .get_touch()
        .and_then(|t| t.with_grab(|_, grab| !grab.is::<TouchDownGrab<D>>()));
    keyboard || pointer == Some(true) || touch == Some(true)
}

fn end_popups(seat: &Seat<State>) {
    if let Some(mut grab) = seat
        .user_data()
        .get::<PopupGrabData>()
        .and_then(|data| data.take())
        && !grab.has_ended()
    {
        grab.ungrab(PopupUngrabStrategy::All);
    }
}

impl State {
    pub fn is_locked(&self) -> bool {
        self.common.shell.read().session_lock.is_some()
    }

    fn all_seats(&self) -> Vec<Seat<State>> {
        self.common.shell.read().seats.iter().cloned().collect()
    }

    /// The session has just locked: ends whatever was open or held, and takes the keyboard
    /// and the pointer off the desktop.
    pub fn end_input_for_lock(&mut self) {
        self.drop_capture_hold();
        self.drop_key_hold();
        self.common.speech_to_text.cancel();
        self.common.special_action_state.cancel();
        self.close_overview();
        {
            let mut shell = self.common.shell.write();
            shell.set_overview_mode(None, self.common.event_loop_handle.clone());
            shell.set_resize_mode(
                None,
                &self.common.config,
                self.common.event_loop_handle.clone(),
            );
            shell.set_halo_overview(false);
        }
        for seat in self.all_seats() {
            seat.modifiers_shortcut_queue().clear();
            end_popups(&seat);
            end_grabs(&seat, self);
            // The lock screen has no surface yet, so every pen takes leave of what it was over.
            for tool in seat.tablet_seat().get_tools().into_values() {
                self.lift_tool(&tool, InputTime::now());
            }
        }
        Common::refresh_focus(self);
    }

    /// While locked: ends any grab taken since, and gives the keyboard back to the lock screen.
    pub fn keep_input_on_lock(&mut self) {
        for seat in self.all_seats() {
            if is_held(&seat) {
                tracing::debug!("ended a grab taken while the session is locked");
                end_popups(&seat);
                end_grabs(&seat, self);
            }
            let focus = seat.get_keyboard().and_then(|k| k.current_focus());
            let on_lock = matches!(&focus, Some(KeyboardFocusTarget::LockSurface(s))
                if s.alive() && SessionLock::drawn(s));
            if !on_lock {
                Common::focus_lock_screen(self, &seat);
            }
        }
    }

    /// A press on the lock screen, which is all a button can reach while locked.
    pub(super) fn locked_button(
        &mut self,
        seat: &Seat<State>,
        button: u32,
        state: ButtonState,
        serial: Serial,
        time: InputTime,
    ) {
        let pointer = seat.get_pointer().unwrap();
        if state == ButtonState::Pressed {
            let output = seat.active_output();
            let position = pointer.current_location().as_global();
            let under = State::element_under(position, &output, &self.common.shell.read(), seat);
            if let Some(target) = under {
                Shell::set_focus(self, Some(&target), seat, Some(serial), false);
            }
        } else {
            // X11 clients saw the press if it came before the lock.
            self.common
                .xwayland_notify_pointer_button_event(button, state, serial, time);
        }
        if !seat.supressed_buttons().remove(button) {
            pointer.button(
                self,
                &ButtonEvent {
                    button,
                    state,
                    serial,
                    time,
                },
            );
            pointer.frame(self);
        }
    }

    /// Lifts a pen that was down on something else when the session locked.
    pub(super) fn keep_tool_on_lock(&mut self, tool: &TabletToolHandle<State>, time: InputTime) {
        let elsewhere = {
            let shell = self.common.shell.read();
            let Some(lock) = shell.session_lock.as_ref() else {
                return;
            };
            tool.grab_start_data().is_some_and(|start| {
                !start.focus.as_ref().is_some_and(|(focus, _)| {
                    let surface = focus.wl_surface();
                    (lock.surfaces.values()).any(|s| Some(s.wl_surface()) == surface.as_deref())
                })
            })
        };
        if elsewhere {
            self.lift_tool(tool, time);
        }
    }

    /// Takes a pen in reach off what it is over, then back over nothing: the client sees it
    /// lift and leave, as a cancelled finger. Ending its grab alone would first move it there.
    fn lift_tool(&mut self, tool: &TabletToolHandle<State>, time: InputTime) {
        let (Some(tablet), Some(location)) = (tool.current_tablet(), tool.current_location())
        else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        tool.proximity_out(self, &ProximityOutEvent { serial, time });
        tool.unset_grab(self, serial, time);
        tool.frame(self, time);
        let axis = None;
        let back = ProximityInEvent {
            location,
            axis,
            serial,
            time,
        };
        tool.proximity_in(self, None, tablet, &back);
    }
}
