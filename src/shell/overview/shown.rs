// SPDX-License-Identifier: GPL-3.0-only

//! The windows the overview shows for a desktop: those on its layers and the
//! fullscreen ones over them, which a desktop keeps apart from its layers.

use smithay::{
    desktop::{WindowSurfaceType, space::SpaceElement},
    output::Output,
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::Rectangle,
    wayland::seat::WaylandFocus,
};

use super::chrome::Badge;
use crate::{
    shell::{
        CosmicMapped, CosmicSurface, Shell, Workspace, WorkspaceSet, close_asks::CloseTarget,
        element::CosmicWindow, focus::target::KeyboardFocusTarget,
    },
    utils::prelude::*,
};

/// One window in the overview.
#[derive(Debug, Clone, PartialEq)]
pub enum Shown {
    Mapped(CosmicMapped),
    /// A fullscreen window, with the header that names it.
    Fullscreen(CosmicSurface, CosmicWindow),
}

impl Shown {
    /// The surface that answers for it: a stack's active window.
    pub fn surface(&self) -> CosmicSurface {
        match self {
            Shown::Mapped(mapped) => mapped.active_window(),
            Shown::Fullscreen(surface, _) => surface.clone(),
        }
    }

    pub fn badge(&self) -> Badge {
        match self {
            Shown::Mapped(mapped) => mapped.badge(),
            Shown::Fullscreen(_, halo) => halo.badge(),
        }
    }

    pub fn close_target(&self) -> CloseTarget {
        match self {
            Shown::Mapped(mapped) => mapped.clone().into(),
            Shown::Fullscreen(surface, _) => surface.clone().into(),
        }
    }

    /// Names the window for as long as it lives, without holding it.
    pub fn key(&self) -> Option<ObjectId> {
        self.surface().wl_surface().map(|surface| surface.id())
    }

    pub fn is_fullscreen(&self) -> bool {
        matches!(self, Shown::Fullscreen(..))
    }

    /// What gets the keyboard when it is chosen.
    pub fn focus_target(&self) -> KeyboardFocusTarget {
        match self {
            Shown::Mapped(mapped) => KeyboardFocusTarget::Element(mapped.clone()),
            Shown::Fullscreen(surface, _) => KeyboardFocusTarget::Fullscreen(surface.clone()),
        }
    }

    /// Where its content's top-left sits inside what it draws (a stack's tabs, a shadow).
    pub fn content_offset(&self) -> smithay::utils::Point<i32, smithay::utils::Logical> {
        match self {
            Shown::Mapped(mapped) => mapped.geometry().loc,
            Shown::Fullscreen(surface, _) => surface.geometry().loc,
        }
    }
}

/// The desktop's windows with their places on it, topmost first: fullscreen
/// windows stand over the others.
pub fn windows(workspace: &Workspace) -> Vec<(Shown, Rectangle<i32, Local>)> {
    let fullscreen = workspace.get_fullscreen_surfaces().map(|f| {
        (
            Shown::Fullscreen(f.surface.clone(), f.halo.clone()),
            workspace.fullscreen_geometry_for(f),
        )
    });
    let mapped = workspace.mapped().filter_map(|mapped| {
        Some((
            Shown::Mapped(mapped.clone()),
            workspace.element_geometry(mapped)?,
        ))
    });
    fullscreen.chain(mapped).collect()
}

/// The current desktop's windows on `output` in their grid order: each keeps the
/// place it had when the overview first showed it, so raising one does not swap places.
pub fn in_grid(output: &Output, workspace: &Workspace) -> Vec<(Shown, Rectangle<i32, Local>)> {
    let live = windows(workspace);
    let keys: Vec<_> = live.iter().map(|(window, _)| window.key()).collect();
    let order = super::with(output, |o| slots(&keys, &mut o.seen));
    let mut live: Vec<_> = live.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| live[i].take()).collect()
}

/// Indices into `live` in slot order, each key placed where it was first seen; new
/// ones go after, and are noted in `seen`.
pub fn slots<K: PartialEq + Clone>(live: &[Option<K>], seen: &mut Vec<K>) -> Vec<usize> {
    for key in live.iter().flatten() {
        if !seen.contains(key) {
            seen.push(key.clone());
        }
    }
    let mut order: Vec<usize> = (0..live.len()).collect();
    order.sort_by_key(|&i| {
        live[i]
            .as_ref()
            .and_then(|key| seen.iter().position(|s| s == key))
            .unwrap_or(usize::MAX)
    });
    order
}

/// The desktops of `set`, on `output`, whose windows the overview there draws
/// besides the one on screen: all the others while it shows, none once closed.
/// Windows off screen otherwise get no frame callbacks of their own.
pub fn other_desktops<'a>(
    output: &Output,
    set: &'a WorkspaceSet,
) -> impl Iterator<Item = &'a Workspace> {
    let shown = super::is_shown(output);
    set.workspaces
        .iter()
        .enumerate()
        .filter(move |(index, _)| shown && *index != set.active)
        .map(|(_, workspace)| workspace)
}

/// The outputs whose overview draws the window holding `surface` on a desktop
/// off screen, which must draw again when it changes.
pub fn outputs_showing(shell: &Shell, surface: &WlSurface) -> Vec<Output> {
    shell
        .workspaces()
        .sets
        .iter()
        .filter(|(output, set)| {
            other_desktops(output, set).any(|desktop| {
                windows(desktop)
                    .iter()
                    .any(|(shown, _)| shown.surface().has_surface(surface, WindowSurfaceType::ALL))
            })
        })
        .map(|(output, _)| output.clone())
        .collect()
}

#[cfg(test)]
mod tests;
