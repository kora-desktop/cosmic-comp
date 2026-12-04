use super::*;
use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::Display,
};

fn output(name: &str) -> Output {
    let output = Output::new(
        name.into(),
        PhysicalProperties {
            size: (300, 200).into(),
            subpixel: Subpixel::Unknown,
            make: "test".into(),
            model: "test".into(),
            serial_number: String::new(),
        },
    );
    output.change_current_state(
        Some(Mode {
            size: (1280, 800).into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    output
}

/// A built-in and an external output, `count` desktops each, the first on screen.
fn two_outputs(
    count: usize,
    test: impl FnOnce(&mut IndexMap<Output, WorkspaceSet>, &mut WorkspaceState<State>),
) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let mut sets = IndexMap::new();
    for name in ["eDP-test", "HDMI-test"] {
        let output = output(name);
        let mut set = WorkspaceSet::new(
            &mut state.update(),
            &output,
            false,
            &crate::comp_theme::CompTheme::default(),
            AppearanceConfig::default(),
        );
        for _ in 0..count {
            set.add_empty_workspace(&mut state.update());
        }
        sets.insert(output, set);
    }
    test(&mut sets, &mut state);
}

fn handles(set: &WorkspaceSet) -> Vec<WorkspaceHandle> {
    set.workspaces.iter().map(|w| w.handle).collect()
}

#[test]
fn a_desktop_moves_to_the_output_whose_group_it_is_given() {
    two_outputs(2, |sets, state| {
        let external = sets[1].workspaces[1].handle;
        let built_in_group = sets[0].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &external,
            &built_in_group,
            &mut state.update(),
        ));
        // Right after the desktop on screen there, and gone from where it was.
        assert_eq!(sets[0].workspaces[1].handle, external);
        assert_eq!(sets[0].workspaces.len(), 3);
        assert!(!handles(&sets[1]).contains(&external));
        assert_eq!(sets[0].workspaces[1].output(), sets.get_index(0).unwrap().0);
    });
}

#[test]
fn the_output_a_desktop_left_still_shows_one() {
    two_outputs(1, |sets, state| {
        let only = sets[1].workspaces[0].handle;
        let built_in_group = sets[0].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &only,
            &built_in_group,
            &mut state.update(),
        ));
        assert_eq!(
            sets[1].workspaces.len(),
            1,
            "an empty desktop takes its place"
        );
        assert_ne!(sets[1].workspaces[0].handle, only);
        assert!(sets[1].active < sets[1].workspaces.len());
    });
}

/// The switcher's swap: the desktop on screen on each output trades places.
#[test]
fn two_assigns_swap_the_desktops_on_screen() {
    two_outputs(2, |sets, state| {
        sets[0].active = 0;
        sets[1].active = 1;
        let on_built_in = sets[0].workspaces[0].handle;
        let on_external = sets[1].workspaces[1].handle;
        let (built_in_group, external_group) = (sets[0].group, sets[1].group);
        let mut update = state.update();
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &on_external,
            &built_in_group,
            &mut update,
        ));
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &on_built_in,
            &external_group,
            &mut update,
        ));
        assert!(handles(&sets[0]).contains(&on_external));
        assert!(!handles(&sets[0]).contains(&on_built_in));
        assert!(handles(&sets[1]).contains(&on_built_in));
        assert!(!handles(&sets[1]).contains(&on_external));
    });
}

#[test]
fn desktops_that_span_outputs_stay_put() {
    two_outputs(2, |sets, state| {
        let external = sets[1].workspaces[1].handle;
        let built_in_group = sets[0].group;
        let before = (handles(&sets[0]), handles(&sets[1]));
        assert!(!assign_desktop(
            sets,
            WorkspaceMode::Global,
            &external,
            &built_in_group,
            &mut state.update(),
        ));
        assert_eq!((handles(&sets[0]), handles(&sets[1])), before);
    });
}

#[test]
fn its_own_group_or_one_from_elsewhere_is_refused() {
    two_outputs(2, |sets, state| {
        let external = sets[1].workspaces[1].handle;
        let own = sets[1].group;
        let elsewhere = state.update().create_workspace_group();
        let before = (handles(&sets[0]), handles(&sets[1]));
        for group in [own, elsewhere] {
            assert!(!assign_desktop(
                sets,
                WorkspaceMode::OutputBound,
                &external,
                &group,
                &mut state.update(),
            ));
        }
        assert_eq!((handles(&sets[0]), handles(&sets[1])), before);
    });
}

/// The bar's swap: each output's desktop on screen takes the other's place,
/// still on screen, with no spare made on either side.
#[test]
fn a_swap_exchanges_the_desktops_on_screen_in_place() {
    two_outputs(3, |sets, state| {
        sets[0].active = 1;
        sets[1].active = 2;
        let on_built_in = sets[0].workspaces[1].handle;
        let on_external = sets[1].workspaces[2].handle;
        let (before_0, before_1) = (handles(&sets[0]), handles(&sets[1]));
        assert!(swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &on_built_in,
            &on_external,
            &mut state.update(),
        ));
        assert_eq!(handles(&sets[0]).len(), before_0.len());
        assert_eq!(handles(&sets[1]).len(), before_1.len());
        assert_eq!(sets[0].workspaces[1].handle, on_external);
        assert_eq!(sets[1].workspaces[2].handle, on_built_in);
        assert_eq!((sets[0].active, sets[1].active), (1, 2));
        assert_eq!(sets[0].workspaces[1].output(), sets.get_index(0).unwrap().0);
        assert_eq!(sets[1].workspaces[2].output(), sets.get_index(1).unwrap().0);
    });
}

#[test]
fn a_desktop_off_screen_swaps_into_the_place_of_the_one_on_screen() {
    two_outputs(2, |sets, state| {
        sets[0].active = 0;
        sets[1].active = 0;
        let hidden = sets[0].workspaces[1].handle;
        let on_external = sets[1].workspaces[0].handle;
        assert!(swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &hidden,
            &on_external,
            &mut state.update(),
        ));
        assert_eq!(sets[1].workspaces[sets[1].active].handle, hidden);
        assert_eq!(sets[0].workspaces[1].handle, on_external);
        assert_eq!(sets[0].active, 0, "the built-in keeps what it showed");
    });
}

#[test]
fn a_swap_on_one_output_or_across_spanning_desktops_is_refused() {
    two_outputs(2, |sets, state| {
        let (a, b) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let other = sets[1].workspaces[0].handle;
        let before = (handles(&sets[0]), handles(&sets[1]));
        let mut update = state.update();
        assert!(!swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &a,
            &b,
            &mut update
        ));
        assert!(!swap_desktops(
            sets,
            WorkspaceMode::Global,
            &a,
            &other,
            &mut update
        ));
        assert_eq!((handles(&sets[0]), handles(&sets[1])), before);
    });
}

#[test]
fn only_assigns_that_cross_make_a_swap() {
    two_outputs(2, |sets, _| {
        let (g0, g1) = (sets[0].group, sets[1].group);
        let (a, b) = (sets[0].workspaces[0].handle, sets[1].workspaces[0].handle);
        let c = sets[0].workspaces[1].handle;
        let group_of = |h: &WorkspaceHandle| {
            sets.values()
                .find(|set| set.workspaces.iter().any(|w| w.handle == *h))
                .map(|set| set.group)
        };
        assert_eq!(
            crossing_assigns(&[(a, g1), (b, g0)], group_of),
            vec![(a, b)]
        );
        assert!(crossing_assigns(&[(a, g1), (c, g1)], group_of).is_empty());
        assert!(crossing_assigns(&[(a, g1)], group_of).is_empty());
    });
}

/// The taskbar moves a game's desktop to the other screen: its session goes with it, or
/// `Games` keeps naming the screen it left.
#[test]
fn a_game_s_session_follows_its_desktop_to_the_other_output() {
    two_outputs(2, |sets, state| {
        let edp = sets.get_index(0).unwrap().0.clone();
        let hdmi = sets.get_index(1).unwrap().0.clone();
        let desktop = sets[0].workspaces[1].handle;
        let mut game_mode = GameMode {
            active: true,
            app_id: Some(4242),
            workspace: Some(desktop),
            output: Some(edp.clone()),
            session_output: Some(edp.name()),
            ..Default::default()
        };
        let group = sets[1].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &desktop,
            &group,
            &mut state.update()
        ));

        let holder = sets
            .iter()
            .find(|(_, set)| set.workspaces.iter().any(|w| w.handle == desktop))
            .map(|(output, _)| output);
        assert!(game_mode.follow_desktop_to(holder));
        assert_eq!(game_mode.output.as_ref(), Some(&hdmi));
        assert_eq!(
            game_mode.session_output,
            Some(hdmi.name()),
            "resuming the game there must find this session, not start a second"
        );
    });
}

/// Play fullscreen on its own desktop on the built-in screen, moved to the external one: its
/// home goes with it, or leaving fullscreen took Play back to the screen it left.
#[test]
fn a_moved_fullscreen_desktop_takes_a_home_where_it_lands() {
    two_outputs(2, |sets, state| {
        sets[0].active = 1;
        let (home, play) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let shown_there = sets[1].workspaces[0].handle;
        let group = sets[1].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &play,
            &group,
            &mut state.update(),
        ));
        let mut homes = [(play, home)];
        assert!(rehome_moved_desktops(sets, &[play], &mut homes).is_empty());
        assert_eq!(homes, [(play, shown_there)]);
        assert_eq!(sets[1].workspaces[1].handle, play);
        assert_eq!(sets[1].workspaces[1].output(), sets.get_index(1).unwrap().0);
        assert!(sets[0].active < sets[0].workspaces.len());
    });
}

/// A game's own desktop swapped onto the screen showing the external's first desktop: its
/// home is the desktop after it there, and the session names the screen it went to.
#[test]
fn a_swapped_game_desktop_takes_a_home_and_its_session_follows() {
    two_outputs(2, |sets, state| {
        sets[0].active = 1;
        sets[1].active = 0;
        let edp = sets.get_index(0).unwrap().0.clone();
        let hdmi = sets.get_index(1).unwrap().0.clone();
        let (home, game) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let (shown, after) = (sets[1].workspaces[0].handle, sets[1].workspaces[1].handle);
        let mut session = GameMode {
            active: true,
            app_id: Some(4242),
            workspace: Some(game),
            output: Some(edp.clone()),
            session_output: Some(edp.name()),
            ..Default::default()
        };
        assert!(swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &game,
            &shown,
            &mut state.update(),
        ));
        let mut homes = [(game, home)];
        assert!(rehome_moved_desktops(sets, &[game, shown], &mut homes).is_empty());
        assert_eq!(homes, [(game, after)]);
        assert_eq!(
            sets[1].workspaces[sets[1].active].handle, game,
            "still on screen"
        );

        let holder = sets
            .iter()
            .find(|(_, set)| set.workspaces.iter().any(|w| w.handle == game))
            .map(|(output, _)| output);
        assert!(session.follow_desktop_to(holder));
        assert_eq!(session.output.as_ref(), Some(&hdmi));
        assert_eq!(session.session_output, Some(hdmi.name()));
    });
}

/// Landing beside another window's own desktop, it shares that one's home: folding into a
/// fullscreen desktop would put the window under that one's game.
#[test]
fn beside_another_own_desktop_it_shares_that_one_s_home() {
    two_outputs(2, |sets, state| {
        sets[0].active = 1;
        sets[1].active = 1;
        let (home, play) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let (other_home, other) = (sets[1].workspaces[0].handle, sets[1].workspaces[1].handle);
        let group = sets[1].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &play,
            &group,
            &mut state.update(),
        ));
        let mut homes = [(other, other_home), (play, home)];
        assert!(rehome_moved_desktops(sets, &[play], &mut homes).is_empty());
        assert_eq!(homes, [(other, other_home), (play, other_home)]);
    });
}

#[test]
fn a_home_on_the_same_output_and_desktops_not_moved_are_kept() {
    two_outputs(3, |sets, _| {
        let (home, fullscreen, other) = (
            sets[0].workspaces[0].handle,
            sets[0].workspaces[2].handle,
            sets[1].workspaces[1].handle,
        );
        let stale = sets[0].workspaces[1].handle;
        let mut homes = [(fullscreen, home), (other, stale)];
        assert!(rehome_moved_desktops(sets, &[fullscreen], &mut homes).is_empty());
        assert_eq!(homes, [(fullscreen, home), (other, stale)]);
    });
}

/// Swapped onto a screen with no other desktop, it has nowhere to fold back into.
#[test]
fn alone_on_its_new_output_it_has_no_home() {
    two_outputs(1, |sets, state| {
        let (play, other) = (sets[0].workspaces[0].handle, sets[1].workspaces[0].handle);
        assert!(swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &play,
            &other,
            &mut state.update(),
        ));
        let mut homes = [(play, other)];
        assert_eq!(
            rehome_moved_desktops(sets, &[play, other], &mut homes),
            vec![play]
        );
    });
}

/// A seat goes with the desktop it was on, swapped or moved, and not with another.
#[test]
fn a_seat_follows_only_the_desktop_it_was_on() {
    two_outputs(2, |sets, state| {
        sets[0].active = 0;
        sets[1].active = 0;
        let built_in = sets.get_index(0).unwrap().0.clone();
        let external = sets.get_index(1).unwrap().0.clone();
        let mine = sets[0].workspaces[0].handle;
        let other = sets[1].workspaces[0].handle;
        let spare = sets[0].workspaces[1].handle;
        assert!(swap_desktops(
            sets,
            WorkspaceMode::OutputBound,
            &mine,
            &other,
            &mut state.update(),
        ));
        assert_eq!(
            moved_desktop_place(sets, &mine, &built_in),
            Some((external.clone(), 0))
        );
        assert_eq!(moved_desktop_place(sets, &spare, &built_in), None);

        let external_group = sets[1].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &spare,
            &external_group,
            &mut state.update(),
        ));
        assert_eq!(moved_desktop_place(sets, &mine, &external), None);
        let at = handles(&sets[1]).iter().position(|h| *h == spare).unwrap();
        assert_eq!(
            moved_desktop_place(sets, &spare, &built_in),
            Some((external, at))
        );
    });
}

/// Laptop row R5: a fullscreen window's own desktop moved from the built-in screen to the
/// external one, then fullscreen left. The window stays on the external screen, folded into
/// the desktop shown there before, and neither screen is left on an empty desktop.
#[test]
fn leaving_fullscreen_after_a_move_keeps_the_window_where_it_went() {
    two_outputs(2, |sets, state| {
        let edp = sets.get_index(0).unwrap().0.clone();
        let main = sets[0].workspaces[0].handle;
        let edp_spare = sets[0].workspaces[1].handle;
        let (shown_there, hdmi_spare) =
            (sets[1].workspaces[0].handle, sets[1].workspaces[1].handle);
        let own = insert_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &edp,
            1,
            "Terminal",
            &mut state.update(),
        )
        .unwrap();
        sets[0].active = 1;

        // The taskbar's move of a desktop on screen asks for a swap with the one shown there.
        let (moving, stays) =
            own_desktop_moves_alone(&own, &shown_there, |h| *h == own, |h| *h != own).unwrap();
        assert_eq!((moving, stays), (own, shown_there));
        let group = sets[1].group;
        assert!(assign_desktop_back(
            sets,
            WorkspaceMode::OutputBound,
            &own,
            &group,
            Some(&main),
            &mut state.update(),
        ));
        assert_eq!(handles(&sets[0]), [main, edp_spare]);
        assert_eq!(
            sets[0].workspaces[sets[0].active].handle, main,
            "the built-in screen shows where the window came from, not an empty desktop"
        );
        assert_eq!(handles(&sets[1]), [shown_there, own, hdmi_spare]);

        let mut homes = [(own, main)];
        assert!(rehome_moved_desktops(sets, &[own], &mut homes).is_empty());
        assert_eq!(homes, [(own, shown_there)]);
        assert_eq!(
            own_desktop_return(sets, &own, &shown_there),
            Some(shown_there)
        );
        assert_eq!(
            own_desktop_return(sets, &own, &main),
            Some(shown_there),
            "a home left on the other screen never takes the window back there"
        );

        let at = handles(&sets[1]).iter().position(|h| *h == own).unwrap();
        assert_eq!(
            fold_desktop(
                &mut sets[1],
                at,
                Some(&shown_there),
                at - 1,
                &mut state.update(),
                &[]
            ),
            Some(0)
        );
        assert_eq!(handles(&sets[1]), [shown_there, hdmi_spare]);
        assert_eq!(handles(&sets[0]), [main, edp_spare]);
    });
}

/// Without a move, leaving fullscreen goes back to the desktop the window came from.
#[test]
fn leaving_fullscreen_without_a_move_returns_home() {
    two_outputs(2, |sets, state| {
        let edp = sets.get_index(0).unwrap().0.clone();
        let (main, spare) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let own = insert_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &edp,
            1,
            "Terminal",
            &mut state.update(),
        )
        .unwrap();
        sets[0].active = 1;
        let mut homes = [(own, main)];
        assert!(rehome_moved_desktops(sets, &[], &mut homes).is_empty());
        assert_eq!(homes, [(own, main)]);
        assert_eq!(own_desktop_return(sets, &own, &main), Some(main));
        assert_eq!(
            fold_desktop(&mut sets[0], 1, Some(&main), 0, &mut state.update(), &[]),
            Some(0)
        );
        assert_eq!(handles(&sets[0]), [main, spare]);
    });
}

/// Alone on the screen it went to, the own desktop is its own home: the window stays on it.
#[test]
fn an_own_desktop_alone_where_it_went_keeps_its_window() {
    two_outputs(1, |sets, _| {
        let alone = sets[1].workspaces[0].handle;
        assert_eq!(own_desktop_return(sets, &alone, &alone), Some(alone));
    });
}

/// Only an empty desktop is passed over: one with windows still trades places.
#[test]
fn an_own_desktop_moves_alone_only_over_an_empty_desktop() {
    two_outputs(1, |sets, _| {
        let (own, other) = (sets[0].workspaces[0].handle, sets[1].workspaces[0].handle);
        let is_own = |h: &WorkspaceHandle| *h == own;
        assert_eq!(
            own_desktop_moves_alone(&other, &own, is_own, |_| true),
            Some((own, other))
        );
        assert_eq!(
            own_desktop_moves_alone(&own, &other, is_own, |_| false),
            None
        );
        assert_eq!(
            own_desktop_moves_alone(&own, &other, |_| true, |_| true),
            None
        );
        assert_eq!(
            own_desktop_moves_alone(&own, &other, |_| false, |_| true),
            None
        );
    });
}

/// A desktop on screen moved away leaves its output on the one before, not the empty spare.
#[test]
fn the_output_a_shown_desktop_left_lands_before_the_spare() {
    two_outputs(3, |sets, state| {
        sets[0].active = 1;
        let (first, moved) = (sets[0].workspaces[0].handle, sets[0].workspaces[1].handle);
        let group = sets[1].group;
        assert!(assign_desktop(
            sets,
            WorkspaceMode::OutputBound,
            &moved,
            &group,
            &mut state.update(),
        ));
        assert_eq!(sets[0].workspaces[sets[0].active].handle, first);
    });
}
