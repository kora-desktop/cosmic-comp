// SPDX-License-Identifier: GPL-3.0-only

use smithay::{input::Seat, reexports::wayland_server::Resource};

use crate::{
    state::State,
    utils::prelude::{OutputExt, PointExt},
    wayland::{
        handlers::image_copy_capture::{WindowCapture, pointed_window_geometry},
        protocols::{
            image_capture_source::ImageCaptureSourceKind,
            kora_capture_clicks::{
                CaptureClicksHandler, CaptureClicksState, delegate_kora_capture_clicks, press_in,
            },
            kora_image_capture_size::capture_size_hint,
        },
    },
};

impl CaptureClicksHandler for State {
    fn capture_clicks_state(&mut self) -> &mut CaptureClicksState {
        &mut self.common.capture_clicks_state
    }
}

delegate_kora_capture_clicks!(State);

/// Tell each client capturing a source under the pointer that `button` went down there.
pub fn report_press(state: &mut State, seat: &Seat<State>, button: u32) {
    let reports = state.common.capture_clicks_state.reports();
    if reports.is_empty() {
        return;
    }
    let Some(pointer) = seat.get_pointer() else {
        return;
    };
    let at = pointer.current_location().as_global();
    let sessions = state.common.image_copy_capture_state.sessions();
    let shell = state.common.shell.read();
    for (report, source) in reports {
        // Only while this client captures the source: its frames already show the pointer.
        let client = report.client();
        let capturing = sessions
            .iter()
            .any(|session| session.source() == source && session.client() == client);
        if !capturing {
            continue;
        }
        let (area, scale) = match ImageCaptureSourceKind::from_source(&source) {
            ImageCaptureSourceKind::Output(output) => (output.upgrade().map(|o| o.geometry()), 1.0),
            ImageCaptureSourceKind::Toplevel(toplevel) => {
                let Some(toplevel) = toplevel.upgrade() else {
                    continue;
                };
                (
                    pointed_window_geometry(&shell, &toplevel, &pointer),
                    WindowCapture::of(&toplevel, capture_size_hint(&source)).scale,
                )
            }
            ImageCaptureSourceKind::Workspace(_) | ImageCaptureSourceKind::Destroyed => continue,
        };
        if let Some(local) = area.and_then(|area| press_in(area, at)) {
            report.press(local.x * scale, local.y * scale, button);
        }
    }
}
