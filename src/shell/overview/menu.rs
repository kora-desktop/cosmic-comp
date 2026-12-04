// SPDX-License-Identifier: GPL-3.0-only

//! The overview's context menus: a desktop's, a window's and the strip's, in
//! the compositor's own menu, and renaming a desktop in place.

use smithay::{
    input::{Seat, pointer::Focus as GrabFocus, pointer::GrabStartData as PointerGrabStartData},
    output::Output,
    utils::{Logical, Point, Serial},
};

use icetron_p::icetron_themes::{Icon, icons};

use super::{
    Focus, Rename,
    input::Scene,
    shown::{self, Shown},
};
use crate::{
    fl,
    shell::{
        Shell, WorkspaceDelta,
        grabs::{GrabStartData, Item, MenuGrab, MenuKey},
    },
    state::State,
    utils::prelude::*,
    wayland::protocols::workspace::WorkspaceHandle,
};

/// What a menu is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Header,
    Desktop(usize),
    Window(usize),
}

/// One entry of a menu before it is bound to the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Rename,
    NewDesktop,
    DesktopToMonitor(usize),
    /// Asks first when there are windows to close.
    CloseAll,
    /// Asks first when there are windows to close; off for the last desktop.
    Delete,
    Fullscreen,
    Minimize,
    WindowToDesktop(usize),
    WindowToMonitor(usize),
    Close,
    Settings,
}

/// The entries of `target`'s menu: `monitors` are the other screens' labels.
pub fn entries(
    target: Target,
    desktops: usize,
    current: usize,
    monitors: usize,
) -> Vec<Vec<Entry>> {
    match target {
        Target::Header => vec![vec![Entry::NewDesktop, Entry::Settings]],
        Target::Desktop(_) => vec![
            vec![Entry::Rename, Entry::NewDesktop],
            (0..monitors).map(Entry::DesktopToMonitor).collect(),
            vec![Entry::CloseAll, Entry::Delete],
        ],
        Target::Window(_) => vec![
            vec![Entry::Fullscreen, Entry::Minimize],
            (0..desktops)
                .filter(|d| *d != current)
                .map(Entry::WindowToDesktop)
                .chain((0..monitors).map(Entry::WindowToMonitor))
                .collect(),
            vec![Entry::Close],
        ],
    }
    .into_iter()
    .filter(|group| !group.is_empty())
    .collect()
}

/// Where a menu opened from the keyboard appears: under a card, on a window, or under the header.
pub fn anchor(scene: &Scene, target: Target) -> Point<f64, Logical> {
    let l = &scene.layout;
    match target {
        Target::Desktop(i) => l.cards.get(i).map_or(l.strip.loc, |c| {
            (c.loc.x, c.loc.y + c.size.h + scene.metrics.footer).into()
        }),
        Target::Window(i) => l.windows.get(i).map_or(l.strip.loc, |w| {
            (
                w.frame.loc.x + w.frame.size.w / 2.0,
                w.frame.loc.y + w.frame.size.h / 2.0,
            )
                .into()
        }),
        Target::Header => (l.strip.loc.x, l.strip.loc.y + scene.metrics.header).into(),
    }
}

/// "Built-in" for a laptop's own panel, else "External", numbered when there are several.
pub fn monitor_labels(names: &[String]) -> Vec<String> {
    let built_in = |n: &str| ["eDP", "LVDS", "DSI"].iter().any(|p| n.starts_with(p));
    let externals = names.iter().filter(|n| !built_in(n)).count();
    let mut seen = 0;
    names
        .iter()
        .map(|n| {
            if built_in(n) {
                fl!("overview-monitor-built-in")
            } else if externals > 1 {
                seen += 1;
                plain(fl!("overview-monitor-external-numbered", n = (seen as u64)))
            } else {
                fl!("overview-monitor-external")
            }
        })
        .collect()
}

/// Each entry's glyph, as the panel's overview menus draw them.
fn icon(entry: &Entry, fullscreen: bool) -> Option<Icon> {
    Some(match entry {
        Entry::Rename => icons::PENCIL,
        Entry::NewDesktop => icons::PLUS,
        Entry::DesktopToMonitor(_) => icons::MONITOR,
        Entry::CloseAll | Entry::Close => icons::X,
        Entry::Delete => icons::TRASH,
        Entry::Fullscreen if fullscreen => icons::SHRINK,
        Entry::Fullscreen => icons::EXPAND,
        Entry::Minimize => icons::MINIMIZE,
        Entry::Settings => icons::SETTINGS,
        Entry::WindowToDesktop(_) | Entry::WindowToMonitor(_) => return None,
    })
}

fn plain(s: String) -> String {
    crate::dbus::notifications::plain(s)
}

fn on_idle(
    f: impl Fn(&mut State) + Send + Sync + Clone + 'static,
) -> impl Fn(&crate::utils::iced::ProgramLoop) + Send + Sync + 'static {
    move |handle| {
        let f = f.clone();
        handle.insert_idle(move |state| f(state));
    }
}

impl State {
    /// Opens `target`'s menu at `at` (output-local), from a press or, with no press, a key.
    pub(super) fn overview_menu(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        scene: &Scene,
        target: Target,
        at: Point<f64, Logical>,
        press: Option<(u32, Serial)>,
    ) {
        let shell = self.common.shell.read();
        let others: Vec<Output> = shell.outputs().filter(|o| *o != output).cloned().collect();
        let labels = monitor_labels(&others.iter().map(|o| o.name()).collect::<Vec<_>>());
        let theme = shell.theme().clone();
        drop(shell);

        let groups = entries(target, scene.desktops.len(), scene.current, others.len());
        let fullscreen = match target {
            Target::Window(i) => scene.windows.get(i).is_some_and(|w| w.is_fullscreen()),
            _ => false,
        };
        let mut items = Vec::new();
        for group in groups {
            if !items.is_empty() {
                items.push(Item::Separator);
            }
            let (mut to_desktop, mut to_monitor) = (Vec::new(), Vec::new());
            for entry in group {
                let Some(item) =
                    self.overview_item(output, scene, target, &entry, &others, &labels)
                else {
                    continue;
                };
                match entry {
                    Entry::WindowToDesktop(_) => to_desktop.push(item),
                    Entry::WindowToMonitor(_) => to_monitor.push(item),
                    _ => items.push(match icon(&entry, fullscreen) {
                        Some(glyph) => item.icon(glyph),
                        None => item,
                    }),
                }
            }
            if !to_desktop.is_empty() {
                items.push(
                    Item::new_submenu(fl!("overview-menu-to-desktop"), to_desktop)
                        .icon(icons::LAYERS),
                );
            }
            if !to_monitor.is_empty() {
                items.push(
                    Item::new_submenu(fl!("overview-menu-to-monitor"), to_monitor)
                        .icon(icons::MONITOR),
                );
            }
        }

        let pointer = seat.get_pointer().unwrap();
        let (button, serial) =
            press.unwrap_or((0x111, smithay::utils::SERIAL_COUNTER.next_serial()));
        let start = PointerGrabStartData {
            focus: None,
            button,
            location: pointer.current_location(),
        };
        let position = at.as_local().to_global(output).to_i32_round();
        let grab = MenuGrab::new_halo(
            GrabStartData::Pointer(start),
            seat,
            items.into_iter(),
            position,
            self.common.event_loop_handle.clone(),
            theme,
        );
        pointer.set_grab(self, grab, serial, GrabFocus::Keep);
        // Opened from the keyboard, the menu starts on its first row so Enter picks it.
        if press.is_none() {
            crate::shell::grabs::halo_menu_key(seat, MenuKey::First, self);
        }
    }

    fn overview_item(
        &self,
        output: &Output,
        scene: &Scene,
        target: Target,
        entry: &Entry,
        others: &[Output],
        labels: &[String],
    ) -> Option<Item> {
        let output = output.clone();
        let here = scene.desktops[scene.current];
        let desktop = |i: usize| scene.desktops.get(i).copied();
        let window = |i: usize| scene.windows.get(i).cloned();
        let windows_on = |handle: WorkspaceHandle| -> Vec<Shown> {
            let shell = self.common.shell.read();
            shell
                .workspaces()
                .space_for_handle(&handle)
                .map(|w| shown::windows(w).into_iter().map(|(w, _)| w).collect())
                .unwrap_or_default()
        };
        Some(match (target, entry) {
            (Target::Desktop(i), Entry::Rename) => {
                let name = scene.names.get(i).cloned().unwrap_or_default();
                Item::new(
                    fl!("overview-menu-rename"),
                    on_idle(move |state| {
                        super::with(&output, |o| {
                            o.interaction.focus = Some(Focus::Desktop(i));
                            o.interaction.renaming = Some(Rename {
                                desktop: i,
                                text: name.clone(),
                            });
                        });
                        state.backend.schedule_render(&output);
                    }),
                )
            }
            (_, Entry::NewDesktop) => Item::new(
                fl!("overview-menu-new-desktop"),
                on_idle(move |state| {
                    let mut shell = state.common.shell.write();
                    let mut guard = state.common.workspace_state.update();
                    let Some(group) = shell.workspaces().sets.get(&output).map(|s| s.group) else {
                        return;
                    };
                    if let Some((output, idx)) = shell.fresh_desktop_in_group(&group, &mut guard) {
                        let _ = shell.activate(
                            &output,
                            idx,
                            WorkspaceDelta::new_shortcut(),
                            &mut guard,
                        );
                    }
                }),
            ),
            (Target::Desktop(i), Entry::DesktopToMonitor(m)) => {
                let handle = desktop(i)?;
                let to = others.get(*m)?.clone();
                Item::new(
                    plain(fl!(
                        "overview-menu-desktop-to",
                        monitor = labels[*m].clone()
                    )),
                    on_idle(move |state| {
                        let mut shell = state.common.shell.write();
                        let Some(group) = shell.workspaces().sets.get(&to).map(|s| s.group) else {
                            return;
                        };
                        let mut guard = state.common.workspace_state.update();
                        shell.assign_desktop(&handle, &group, &mut guard);
                    }),
                )
            }
            (Target::Desktop(i), Entry::CloseAll) => {
                let handle = desktop(i)?;
                let count = windows_on(handle).len();
                let item = move || {
                    Item::new(
                        plain(fl!("overview-confirm-close", count = (count as u64))),
                        on_idle(move |state| close_all(state, handle)),
                    )
                };
                if count == 0 {
                    Item::new(fl!("overview-menu-close-all"), |_| {}).disabled(true)
                } else {
                    Item::new_submenu(
                        fl!("overview-menu-close-all"),
                        vec![item(), Item::new(fl!("overview-confirm-cancel"), |_| {})],
                    )
                }
            }
            (Target::Desktop(i), Entry::Delete) => {
                let handle = desktop(i)?;
                let count = windows_on(handle).len();
                let delete = move |state: &mut State| {
                    close_all(state, handle);
                    let mut shell = state.common.shell.write();
                    let mut guard = state.common.workspace_state.update();
                    // Windows still open, such as one asking to save, go to the next desktop.
                    shell.remove_desktop(&handle, &mut guard);
                };
                let last = scene.desktops.len() <= 1;
                if last {
                    Item::new(fl!("overview-menu-delete"), |_| {}).disabled(true)
                } else if count == 0 {
                    Item::new(fl!("overview-menu-delete"), on_idle(delete))
                } else {
                    Item::new_submenu(
                        fl!("overview-menu-delete"),
                        vec![
                            Item::new(
                                plain(fl!("overview-confirm-delete", count = (count as u64))),
                                on_idle(delete),
                            ),
                            Item::new(fl!("overview-confirm-cancel"), |_| {}),
                        ],
                    )
                }
            }
            (Target::Window(i), Entry::Fullscreen) if window(i)?.is_fullscreen() => {
                let surface = window(i)?.surface();
                Item::new(
                    fl!("overview-menu-leave-fullscreen"),
                    on_idle(move |state| {
                        let evlh = state.common.event_loop_handle.clone();
                        let seat = state.common.shell.read().seats.last_active().clone();
                        let target = state
                            .common
                            .shell
                            .write()
                            .unfullscreen_request(&surface, &evlh);
                        if let Some(target) = target {
                            Shell::set_focus(state, Some(&target), &seat, None, false);
                        }
                    }),
                )
            }
            (Target::Window(i), Entry::Fullscreen) => {
                let surface = window(i)?.surface();
                Item::new(
                    fl!("overview-menu-fullscreen"),
                    on_idle(move |state| {
                        let mut shell = state.common.shell.write();
                        let seat = shell.seats.last_active().clone();
                        let target = shell.fullscreen_on_own_desktop(
                            &surface,
                            output.clone(),
                            &state.common.event_loop_handle,
                            &mut state.common.workspace_state.update(),
                        );
                        drop(shell);
                        if let Some(target) = target {
                            Shell::set_focus(state, Some(&target), &seat, None, false);
                        }
                        // A window made fullscreen is what you want to see.
                        if super::is_shown(&output) {
                            state.toggle_overview();
                        }
                    }),
                )
            }
            (Target::Window(i), Entry::Minimize) => {
                let surface = window(i)?.surface();
                Item::new(
                    fl!("overview-menu-minimize"),
                    on_idle(move |state| {
                        state.common.shell.write().minimize_request(&surface);
                    }),
                )
            }
            (Target::Window(i), Entry::WindowToDesktop(d)) => {
                let mapped = window(i)?;
                let to = desktop(*d)?;
                let name = crate::shell::desktop_label(*d, scene.names.get(*d).map(String::as_str));
                Item::new(
                    name,
                    on_idle(move |state| move_window(state, &mapped, here, to)),
                )
            }
            (Target::Window(i), Entry::WindowToMonitor(m)) => {
                let mapped = window(i)?;
                let to_output = others.get(*m)?.clone();
                Item::new(
                    plain(fl!(
                        "overview-menu-desktop-to",
                        monitor = labels[*m].clone()
                    )),
                    on_idle(move |state| {
                        let to = state
                            .common
                            .shell
                            .read()
                            .active_space(&to_output)
                            .map(|w| w.handle);
                        if let Some(to) = to {
                            move_window(state, &mapped, here, to);
                        }
                    }),
                )
            }
            (Target::Window(i), Entry::Close) => {
                let mapped = window(i)?;
                Item::new(fl!("overview-menu-close"), move |_| mapped.send_close())
            }
            (Target::Header, Entry::Settings) => Item::new(
                fl!("overview-menu-settings"),
                on_idle(move |state| {
                    let realm = state.common.shell.read().active_realm().to_owned();
                    crate::dbus::overview::request_settings(realm);
                    if super::is_shown(&output) {
                        state.toggle_overview();
                    }
                }),
            ),
            _ => return None,
        })
    }

    /// Names a desktop; an empty name gives it its number back.
    pub fn rename_desktop(&mut self, handle: &WorkspaceHandle, name: &str) {
        let mut shell = self.common.shell.write();
        let mut update = self.common.workspace_state.update();
        let Some(desktop) = shell.workspaces_mut().space_for_handle_mut(handle) else {
            return;
        };
        let name = name.trim();
        desktop.name = (!name.is_empty()).then(|| name.to_owned());
        let (pinned, name) = (desktop.pinned, desktop.name.clone());
        match name {
            Some(name) => update.set_workspace_name(handle, name),
            None => shell.workspaces().renumber(&mut update),
        }
        if pinned {
            shell.workspaces().persist(&self.common.config);
        }
    }
}

/// Asks every window on the desktop to close, as its close button would.
fn close_all(state: &mut State, handle: WorkspaceHandle) {
    let shell = state.common.shell.read();
    if let Some(desktop) = shell.workspaces().space_for_handle(&handle) {
        for (window, _) in shown::windows(desktop) {
            window.send_close();
        }
    }
}

pub(super) fn move_window(
    state: &mut State,
    window: &Shown,
    from: WorkspaceHandle,
    to: WorkspaceHandle,
) {
    if from == to {
        return;
    }
    let mut shell = state.common.shell.write();
    let seat = shell.seats.last_active().clone();
    let mut update = state.common.workspace_state.update();
    let _ = match window {
        Shown::Mapped(mapped) => {
            shell.move_element(Some(&seat), mapped, &from, &to, false, None, &mut update)
        }
        // A fullscreen window is no desktop's element: it moves as a surface.
        Shown::Fullscreen(surface, _) => shell.move_window(
            Some(&seat),
            surface,
            &from,
            &to,
            false,
            None,
            &mut update,
            &state.common.event_loop_handle,
        ),
    };
    let xdg = &state.common.xdg_activation_state;
    if shell.drop_emptied_desktop(&from, &to, &mut update, xdg) {
        // The strip lost a card: indices into it are stale.
        for output in shell.outputs() {
            super::with(output, |o| {
                o.interaction.focus = None;
                o.interaction.target = None;
                o.interaction.hover = None;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_menu_offers_every_other_monitor_and_asks_before_closing() {
        let groups = entries(Target::Desktop(0), 3, 0, 2);
        assert_eq!(
            groups,
            vec![
                vec![Entry::Rename, Entry::NewDesktop],
                vec![Entry::DesktopToMonitor(0), Entry::DesktopToMonitor(1)],
                vec![Entry::CloseAll, Entry::Delete],
            ]
        );
    }

    #[test]
    fn a_window_menu_moves_only_to_other_desktops() {
        let groups = entries(Target::Window(0), 3, 1, 0);
        assert_eq!(
            groups,
            vec![
                vec![Entry::Fullscreen, Entry::Minimize],
                vec![Entry::WindowToDesktop(0), Entry::WindowToDesktop(2)],
                vec![Entry::Close],
            ]
        );
    }

    #[test]
    fn one_screen_and_one_desktop_leave_no_empty_group() {
        assert_eq!(
            entries(Target::Window(0), 1, 0, 0),
            vec![vec![Entry::Fullscreen, Entry::Minimize], vec![Entry::Close]]
        );
        assert_eq!(
            entries(Target::Header, 1, 0, 0),
            vec![vec![Entry::NewDesktop, Entry::Settings]]
        );
    }

    #[test]
    fn monitors_are_named_as_people_see_them() {
        let names =
            |n: &[&str]| monitor_labels(&n.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(names(&["eDP-1"]), ["Built-in"]);
        assert_eq!(names(&["HDMI-A-1"]), ["External"]);
        assert_eq!(
            names(&["DP-1", "eDP-1", "DP-2"]),
            ["External 1", "Built-in", "External 2"]
        );
    }
}
