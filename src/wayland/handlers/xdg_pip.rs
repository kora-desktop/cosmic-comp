// SPDX-License-Identifier: GPL-3.0-only

use smithay::{
    input::{Seat, pointer::Focus},
    reexports::wayland_server::protocol::wl_seat::WlSeat,
    utils::Serial,
};

use crate::{
    shell::{
        check_grab_preconditions,
        grabs::{GrabStartData, PipMoveGrab},
    },
    state::State,
    wayland::protocols::xdg_pip::{PipSurface, XdgPipHandler, delegate_xdg_pip},
};

impl XdgPipHandler for State {
    fn new_pip(&mut self, pip: PipSurface) {
        self.common.shell.write().new_pip(pip);
    }

    fn pip_move(&mut self, pip: PipSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<State>::from_resource(&seat) else {
            return;
        };
        let shell = self.common.shell.read();
        let Some(window) = shell.pip.window(pip.wl_surface()) else {
            return;
        };
        let top_left = shell.pip_rect(window).loc;
        drop(shell);
        // A move answers a press on the surface; touch drags are not taken.
        let Some(GrabStartData::Pointer(start_data)) =
            check_grab_preconditions(&seat, Some(serial), Some(pip.wl_surface()))
        else {
            return;
        };
        let grab = PipMoveGrab::new(start_data, &seat, pip.wl_surface().clone(), top_left);
        seat.get_pointer()
            .unwrap()
            .set_grab(self, grab, serial, Focus::Clear);
    }

    fn pip_destroyed(&mut self, pip: PipSurface) {
        let output = self.common.shell.write().pip_destroyed(pip.wl_surface());
        if let Some(output) = output {
            self.backend.schedule_render(&output);
        }
    }
}

delegate_xdg_pip!(State);
