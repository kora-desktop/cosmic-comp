// SPDX-License-Identifier: GPL-3.0-only

use smithay::utils::{Rectangle, user_data::UserDataMap};

use crate::{
    shell::{CosmicSurface, element::surface::WeakCosmicSurface},
    state::State,
    utils::prelude::Global,
    wayland::protocols::toplevel_info::{
        ToplevelInfoHandler, ToplevelInfoState, Window, delegate_toplevel_info,
    },
};

impl ToplevelInfoHandler for State {
    type Window = CosmicSurface;

    fn toplevel_info_state(&self) -> &ToplevelInfoState<State, Self::Window> {
        &self.common.toplevel_info_state
    }
    fn toplevel_info_state_mut(&mut self) -> &mut ToplevelInfoState<State, Self::Window> {
        &mut self.common.toplevel_info_state
    }
}

impl Window for CosmicSurface {
    type Weak = WeakCosmicSurface;

    fn title(&self) -> String {
        CosmicSurface::title(self)
    }

    fn app_id(&self) -> String {
        reported_app_id(
            CosmicSurface::app_id(self),
            crate::dbus::game_mode::registered_desktop_id(self),
            crate::dbus::game_mode::is_registered_game(self),
            || self.launched_app(),
        )
    }

    fn is_activated(&self) -> bool {
        listed_active(
            CosmicSurface::is_activated(self, true),
            self.is_minimized(),
            self.is_off_screen(),
        )
    }

    fn is_maximized(&self) -> bool {
        !self.is_minimized() && CosmicSurface::is_maximized(self, false)
    }

    fn is_fullscreen(&self) -> bool {
        !self.is_minimized() && CosmicSurface::is_fullscreen(self, false)
    }

    fn is_minimized(&self) -> bool {
        CosmicSurface::is_minimized(self)
    }

    fn is_sticky(&self) -> bool {
        CosmicSurface::is_sticky(self)
    }

    fn is_resizing(&self) -> bool {
        CosmicSurface::is_resizing(self, true).unwrap_or(false)
    }

    fn global_geometry(&self) -> Option<Rectangle<i32, Global>> {
        CosmicSurface::global_geometry(self)
    }

    fn user_data(&self) -> &UserDataMap {
        CosmicSurface::user_data(self)
    }

    fn downgrade(&self) -> Self::Weak {
        CosmicSurface::downgrade(self)
    }

    fn upgrade(weak: &Self::Weak) -> Option<Self> {
        weak.upgrade()
    }
}

delegate_toplevel_info!(State, CosmicSurface);

/// What window lists call active: the window with focus. A minimized one or one on a desktop
/// off screen can keep its own activated state, as game mode keeps a hidden game.
fn listed_active(activated: bool, minimized: bool, off_screen: bool) -> bool {
    activated && !minimized && !off_screen
}

/// The desktop id a game was registered with, when no installed app claims its window; else the
/// window's own app id, else the app its client was launched as. A game borrows its
/// launcher's socket, not its identity: counted as the launcher, it hid that app's banners.
fn reported_app_id(
    own: String,
    game_desktop_id: Option<String>,
    registered_game: bool,
    launched: impl FnOnce() -> Option<String>,
) -> String {
    if let Some(id) = game_desktop_id {
        return id;
    }
    if !own.is_empty() || registered_game {
        return own;
    }
    launched().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{listed_active, reported_app_id};

    /// A game without an app id ran on Play's socket and was listed as Play, so Play's
    /// question was held back as if Play were focused while the game was in front.
    #[test]
    fn a_game_without_an_app_id_is_not_listed_as_its_launcher() {
        let play = || Some("inc.kora.grid".to_string());
        assert_eq!(reported_app_id(String::new(), None, true, play), "");
        assert_eq!(
            reported_app_id(String::new(), None, false, play),
            "inc.kora.grid"
        );
        assert_eq!(reported_app_id("vkcube".into(), None, true, play), "vkcube");
        let game = Some("org.example.Game".to_string());
        assert_eq!(
            reported_app_id("Game.x86_64".into(), game, true, play),
            "org.example.Game"
        );
    }

    /// Alt+Tab orders windows by when each was last listed active. A game kept activated on
    /// its hidden desktop never stopped being listed active, so Alt+Tab never went back to it.
    #[test]
    fn a_window_on_a_desktop_off_screen_is_not_listed_active() {
        assert!(!listed_active(true, false, true));
        assert!(listed_active(true, false, false));
        assert!(!listed_active(true, true, false));
        assert!(!listed_active(false, false, false));
    }
}
