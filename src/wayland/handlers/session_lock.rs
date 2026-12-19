// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    shell::SessionLock,
    state::{Common, State},
};
use smithay::{
    output::Output,
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::{Resource, protocol::wl_output::WlOutput},
    },
    wayland::session_lock::{
        LockSurface, SessionLockHandler, SessionLockManagerState, SessionLocker,
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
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

    /// Locked, with no lock screen to unlock it: its client died, or has drawn nothing for long.
    pub fn lock_screen_missing(&self) -> bool {
        let shell = self.common.shell.read();
        let Some(session_lock) = shell.session_lock.as_ref() else {
            return false;
        };
        let client = (self.common.display_handle).get_client(session_lock.ext_session_lock.id());
        client.is_err() || (session_lock.is_hung() && shell.outputs().next().is_some())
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
        if self.is_locked() && !self.lock_screen_missing() {
            return;
        }
        let mut shell = self.common.shell.write();

        // The session is already covered when this replaces a lock screen that died or hung.
        let opening = match shell.session_lock.take() {
            Some(old) => {
                old.ext_session_lock.finished();
                Vec::new()
            }
            None => shell.outputs().cloned().collect(),
        };
        let ext_session_lock = locker.ext_session_lock().clone();
        locker.lock();
        shell.session_lock = Some(SessionLock {
            ext_session_lock,
            surfaces: HashMap::new(),
            opening,
            blank_since: Some(Instant::now()),
        });
        shell.clear_unlock_fade();
        shell.clear_lock_fade_in();
        shell.clear_switch_cues();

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
            // A lock screen that was replaced may still ask for one.
            && session_lock.ext_session_lock == *lock_surface.ext_session_lock()
            && let Some(output) = Output::from_resource(&wl_output)
        {
            session_lock.surfaces.insert(output, lock_surface);
            session_lock.refresh();
            drop(shell);
            // The next focus refresh can be 150 ms off.
            self.keep_input_on_lock();
        }
    }
}
