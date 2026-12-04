// SPDX-License-Identifier: GPL-3.0-only

use smithay::reexports::wayland_protocols::ext::workspace::v1::server::ext_workspace_handle_v1::ExtWorkspaceHandleV1;

use crate::{
    delegate_workspace_preview,
    state::State,
    wayland::protocols::{workspace::WorkspaceHandle, workspace_preview::WorkspacePreviewHandler},
};

impl WorkspacePreviewHandler for State {
    fn preview_workspace(&self, handle: &ExtWorkspaceHandleV1) -> Option<WorkspaceHandle> {
        self.common.workspace_state.get_ext_workspace_handle(handle)
    }
}

delegate_workspace_preview!(State);
