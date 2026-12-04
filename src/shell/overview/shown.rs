// SPDX-License-Identifier: GPL-3.0-only

//! The windows the overview shows for a desktop: those on its layers and the
//! fullscreen ones over them, which a desktop keeps apart from its layers.

use smithay::{desktop::space::SpaceElement, utils::Rectangle};

use super::chrome::Badge;
use crate::{
    shell::{
        CosmicMapped, CosmicSurface, Workspace, element::CosmicWindow,
        focus::target::KeyboardFocusTarget,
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

    pub fn send_close(&self) {
        match self {
            Shown::Mapped(mapped) => mapped.send_close(),
            Shown::Fullscreen(surface, _) => surface.close(),
        }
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
