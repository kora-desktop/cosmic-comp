// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    shell::{Shell, WorkspaceDelta, focus::target::KeyboardFocusTarget},
    utils::prelude::*,
    wayland::protocols::workspace::{
        Request, State as WState, WorkspaceHandle, WorkspaceHandler, WorkspaceState,
        delegate_workspace,
    },
};
use cosmic_protocols::workspace::v2::server::zcosmic_workspace_handle_v2::TilingState;
use smithay::{input::Seat, output::Output, reexports::wayland_server::DisplayHandle};

impl WorkspaceHandler for State {
    fn workspace_state(&self) -> &WorkspaceState<Self> {
        &self.common.workspace_state
    }
    fn workspace_state_mut(&mut self) -> &mut WorkspaceState<Self> {
        &mut self.common.workspace_state
    }

    fn commit_requests(&mut self, _dh: &DisplayHandle, mut requests: Vec<Request>) {
        let seats_on = self.common.shell.read().desktops_seats_are_on();
        self.swap_crossing_assigns(&mut requests);
        for request in requests.into_iter() {
            match request {
                Request::Activate(handle) => {
                    {
                        let mut shell = self.common.shell.write();
                        let maybe = shell.workspaces().iter().find_map(|(o, set)| {
                            set.workspaces
                                .iter()
                                .position(|w| w.handle == handle)
                                .map(|i| (o.clone(), i))
                        });

                        if let Some((output, idx)) = maybe {
                            let _ = shell.activate(
                                &output,
                                idx,
                                WorkspaceDelta::new_shortcut(),
                                &mut self.common.workspace_state.update(),
                            );
                            // TODO: move cursor?
                        }
                    }
                    // Picking another game-mode app's desktop switches to that app.
                    self.refresh_game_mode_state();
                }
                Request::Create { in_group, .. } => {
                    let mut shell = self.common.shell.write();
                    let mut guard = self.common.workspace_state.update();
                    if let Some((output, idx)) = shell.fresh_desktop_in_group(&in_group, &mut guard)
                    {
                        let _ = shell.activate(
                            &output,
                            idx,
                            WorkspaceDelta::new_shortcut(),
                            &mut guard,
                        );
                    }
                }
                Request::Remove(handle) => {
                    let mut shell = self.common.shell.write();
                    let mut guard = self.common.workspace_state.update();
                    shell.remove_desktop(&handle, &mut guard);
                }
                Request::Assign { workspace, group } => {
                    let mut shell = self.common.shell.write();
                    let mut guard = self.common.workspace_state.update();
                    let moved = shell.assign_desktop(&workspace, &group, &mut guard);
                    // The protocol has no error to reply with, and the taskbar's menu has closed.
                    if !moved
                        && shell
                            .workspaces()
                            .group_of(&workspace)
                            .is_some_and(|from| from != group)
                    {
                        self.common.dbus_state.system_toast(
                            crate::fl!("desktop-move-failed"),
                            crate::dbus::notifications::Tone::Destructive,
                        );
                    }
                }
                Request::Rename { workspace, name } => {
                    let mut shell = self.common.shell.write();
                    let mut update = self.common.workspace_state.update();
                    let Some(desktop) = shell.workspaces_mut().space_for_handle_mut(&workspace)
                    else {
                        continue;
                    };
                    // An empty name gives the desktop its number back.
                    let name = name.trim();
                    desktop.name = (!name.is_empty()).then(|| name.to_owned());
                    let (pinned, name) = (desktop.pinned, desktop.name.clone());
                    match name {
                        Some(name) => update.set_workspace_name(&workspace, name),
                        None => shell.workspaces().renumber(&mut update),
                    }
                    if pinned {
                        shell.workspaces().persist(&self.common.config);
                    }
                }
                Request::SetTilingState { workspace, state } => {
                    let mut shell = self.common.shell.write();
                    let seat = shell.seats.last_active().clone();
                    if let Some(workspace) = shell.workspaces_mut().space_for_handle_mut(&workspace)
                    {
                        let mut guard = self.common.workspace_state.update();
                        workspace.set_tiling(
                            !matches!(state.into_result(), Ok(TilingState::FloatingOnly)),
                            &seat,
                            &mut guard,
                        );
                    }
                }
                Request::SetPin { workspace, pinned } => {
                    let mut shell = self.common.shell.write();
                    if let Some(workspace) = shell.workspaces_mut().space_for_handle_mut(&workspace)
                    {
                        workspace.pinned = pinned;
                        let mut update = self.common.workspace_state.update();
                        if pinned {
                            if workspace.id.is_none() {
                                let id = crate::shell::random_workspace_id();
                                update
                                    .set_id(&workspace.handle, &id)
                                    .expect("workspace already has id");
                                workspace.id = Some(id);
                            }
                            update.add_workspace_state(&workspace.handle, WState::Pinned);
                            // TODO: Also need to update on changing other properties that are saved
                            shell.workspaces().persist(&self.common.config);
                        } else {
                            update.remove_workspace_state(&workspace.handle, WState::Pinned);
                            shell.workspaces().persist(&self.common.config);
                        }
                    }
                }
                Request::MoveBefore {
                    workspace,
                    other_workspace,
                    axis,
                } => {
                    if axis != 0 {
                        continue;
                    }
                    let mut shell = self.common.shell.write();
                    let mut update = self.common.workspace_state.update();
                    shell.workspaces_mut().move_workspace(
                        &workspace,
                        &other_workspace,
                        &mut update,
                        false,
                    );
                }
                Request::MoveAfter {
                    workspace,
                    other_workspace,
                    axis,
                } => {
                    if axis != 0 {
                        continue;
                    }
                    let mut shell = self.common.shell.write();
                    let mut update = self.common.workspace_state.update();
                    shell.workspaces_mut().move_workspace(
                        &workspace,
                        &other_workspace,
                        &mut update,
                        true,
                    );
                }
                _ => {}
            }
        }
        self.follow_moved_desktops(seats_on);
    }
}

delegate_workspace!(State);

impl State {
    /// A seat whose desktop moved goes with it, its keyboard on the window it was using;
    /// a moved desktop it was not on leaves it alone.
    fn follow_moved_desktops(&mut self, seats_on: Vec<(Seat<State>, Output, WorkspaceHandle)>) {
        let follows = {
            let mut shell = self.common.shell.write();
            let mut guard = self.common.workspace_state.update();
            shell.follow_moved_desktops(seats_on, &mut guard)
        };
        let update_cursor = self.common.config.cosmic_conf.cursor_follows_focus;
        for (seat, target) in follows {
            // A panel or the lock screen keeps the keyboard; it goes to the window when they let go.
            let held = seat
                .get_keyboard()
                .and_then(|keyboard| keyboard.current_focus())
                .is_some_and(|focus| {
                    matches!(
                        focus,
                        KeyboardFocusTarget::LayerSurface(_) | KeyboardFocusTarget::LockSurface(_)
                    )
                });
            if let Some(target) = target.filter(|_| !held) {
                Shell::set_focus(self, Some(&target), &seat, None, update_cursor);
            }
        }
    }

    /// Run each pair of crossing assigns in `requests` as one swap, and drop them.
    fn swap_crossing_assigns(&mut self, requests: &mut Vec<Request>) {
        let assigns: Vec<_> = requests
            .iter()
            .filter_map(|request| match request {
                Request::Assign { workspace, group } => Some((*workspace, *group)),
                _ => None,
            })
            .collect();
        let mut shell = self.common.shell.write();
        let pairs =
            crate::shell::crossing_assigns(&assigns, |handle| shell.workspaces().group_of(handle));
        if pairs.is_empty() {
            return;
        }
        let mut guard = self.common.workspace_state.update();
        let mut swapped = Vec::new();
        let mut stayed = Vec::new();
        for (a, b) in pairs {
            if let Some((moving, stays)) = shell.own_desktop_moves_alone(&a, &b) {
                let Some(group) = shell.workspaces().group_of(&stays) else {
                    continue;
                };
                if shell.assign_desktop(&moving, &group, &mut guard) {
                    swapped.extend([a, b]);
                    stayed.push(stays);
                }
            } else if shell.swap_desktops(&a, &b, &mut guard) {
                swapped.extend([a, b]);
            }
        }
        // Showing the desktop that stayed would cover the fullscreen window that just arrived.
        requests.retain(|request| match request {
            Request::Assign { workspace, .. } => !swapped.contains(workspace),
            Request::Activate(handle) => !stayed.contains(handle),
            _ => true,
        });
    }
}
