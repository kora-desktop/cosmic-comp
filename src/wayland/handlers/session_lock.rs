// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    shell::SessionLock,
    state::{Common, State},
    utils::prelude::*,
};
use smithay::{
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{Resource, protocol::wl_output::WlOutput},
    },
    utils::Size,
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};
use std::{collections::HashMap, time::Duration};
use tracing::warn;

/// How long the desktop may show after locking while the lock screen draws its first frame.
const LOCK_SCREEN_GRACE: Duration = Duration::from_secs(1);

impl State {
    fn cover_if_no_lock_screen(&mut self) {
        let timer = Timer::from_duration(LOCK_SCREEN_GRACE);
        let armed = (self.common.event_loop_handle).insert_source(timer, |_, _, state| {
            // A lock screen fading in covers the desktop when it is done.
            if !(state.common.shell.read()).any_lock_fade_in_in_flight() {
                state.cover_locked_outputs();
            }
            TimeoutAction::Drop
        });
        if let Err(err) = armed {
            warn!(?err, "no timer to cover the desktop, covering it now");
            self.cover_locked_outputs();
        }
    }

    fn cover_locked_outputs(&mut self) {
        let mut shell = self.common.shell.write();
        shell.cover_locked_outputs();
        for output in shell.outputs() {
            self.backend.schedule_render(output);
        }
    }

    /// A client has gone. If it held the lock, the session stays locked and covered until
    /// another lock screen takes over.
    pub fn cover_if_lock_client_gone(&mut self) {
        {
            let mut shell = self.common.shell.write();
            let Some(session_lock) = shell.session_lock.as_mut() else {
                return;
            };
            let shows = !session_lock.surfaces.is_empty() || !session_lock.opening.is_empty();
            let alive = (self.common.display_handle)
                .get_client(session_lock.ext_session_lock.id())
                .is_ok();
            if alive || !shows {
                return;
            }
            warn!("The lock screen's client died while the session is locked");
            session_lock.surfaces.clear();
            shell.clear_lock_fade_in();
        }
        self.cover_locked_outputs();
        self.keep_input_on_lock();
    }
}

impl SessionLockHandler for State {
    fn lock_state(&mut self) -> &mut SessionLockManagerState {
        &mut self.common.session_lock_manager_state
    }

    fn lock(&mut self, locker: SessionLocker) {
        let mut shell = self.common.shell.write();

        // Reject lock if sesion lock exists and is still valid
        if let Some(session_lock) = shell.session_lock.as_ref()
            && self
                .common
                .display_handle
                .get_client(session_lock.ext_session_lock.id())
                .is_ok()
        {
            return;
        }

        // A lock left by a client that died is already covered, and stays so.
        let opening = match shell.session_lock {
            Some(_) => Vec::new(),
            None => shell.outputs().cloned().collect(),
        };
        let ext_session_lock = locker.ext_session_lock().clone();
        locker.lock();
        shell.session_lock = Some(SessionLock {
            ext_session_lock,
            surfaces: HashMap::new(),
            opening,
        });
        shell.clear_unlock_fade();
        shell.clear_lock_fade_in();

        for output in shell.outputs() {
            self.backend.schedule_render(output);
        }
        drop(shell);
        self.end_input_for_lock();
        self.cover_if_no_lock_screen();
    }

    fn unlock(&mut self) {
        let mut shell = self.common.shell.write();
        shell.session_lock = None;
        shell.start_unlock_fade();
        shell.clear_lock_fade_in();

        let seats = shell.seats.iter().cloned().collect::<Vec<_>>();
        for seat in &seats {
            self.common.idle_notifier_state.notify_activity(seat);
        }

        for output in shell.outputs() {
            self.backend.schedule_render(output);
        }
        drop(shell);
        // The window that had the keyboard gets the next key.
        Common::refresh_focus(self);
    }

    fn new_surface(&mut self, lock_surface: LockSurface, wl_output: WlOutput) {
        let mut shell = self.common.shell.write();
        if let Some(session_lock) = &mut shell.session_lock
            && let Some(output) = Output::from_resource(&wl_output)
        {
            lock_surface.with_pending_state(|states| {
                let size = output.geometry().size;
                states.size = Some(Size::from((size.w as u32, size.h as u32)));
            });
            lock_surface.send_configure();
            session_lock
                .surfaces
                .insert(output.clone(), lock_surface.clone());
            drop(shell);
            // The next focus refresh can be 150 ms off.
            self.keep_input_on_lock();
        }
    }
}
