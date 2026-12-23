use super::*;
use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::Display,
};

fn output(name: &str, x: i32) -> Output {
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
        Some((x, 0).into()),
    );
    output
}

fn realm() -> Workspaces {
    Workspaces {
        sets: IndexMap::new(),
        backup_set: None,
        layout: WorkspaceLayout::default(),
        mode: WorkspaceMode::OutputBound,
        tiling_enabled: false,
        autotile: false,
        autotile_behavior: TileBehavior::default(),
        theme: crate::comp_theme::CompTheme::default(),
        appearance: AppearanceConfig::default(),
        persisted_workspaces: Vec::new(),
        dynamic: false,
        fullscreen_desktops: Vec::new(),
        left_on_screen: Vec::new(),
    }
}

/// A built-in output with one empty desktop, and an external one with `count` desktops
/// (pinned, as windows would keep them) showing the one at `active`.
fn plugged_in(
    count: usize,
    active: usize,
    test: impl FnOnce(
        &mut Workspaces,
        &Output,
        &Output,
        &mut WorkspaceState<State>,
        &XdgActivationState,
    ),
) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let activation = XdgActivationState::new::<State>(&display.handle());
    let (built_in, external) = (output("eDP-test", 0), output("HDMI-test", 1280));
    let mut realm = realm();
    realm.add_output(&built_in, &mut state.update());
    realm.add_output(&external, &mut state.update());
    realm.sets.get_mut(&built_in).unwrap().workspaces[0].pinned = true;
    let set = realm.sets.get_mut(&external).unwrap();
    while set.workspaces.len() < count {
        set.add_empty_workspace(&mut state.update());
    }
    for desktop in &mut set.workspaces {
        desktop.pinned = true;
    }
    set.active = active;
    test(&mut realm, &built_in, &external, &mut state, &activation);
}

fn unplug(
    realm: &mut Workspaces,
    output: &Output,
    state: &mut WorkspaceState<State>,
    activation: &XdgActivationState,
) {
    realm.remove_output_with(output, [].iter(), &mut state.update(), activation, true);
}

/// A fullscreen window's own desktop sits after its home. When its output came back, the home
/// was shown and the window's focus was checked against it, so its keys went nowhere.
#[test]
fn a_returning_output_shows_the_fullscreen_desktop_it_showed() {
    plugged_in(2, 1, |realm, built_in, external, state, activation| {
        let fullscreen = realm.sets[external].workspaces[1].handle;
        let built_in_desktop = realm.sets[built_in].workspaces[0].handle;

        unplug(realm, external, state, activation);
        assert_eq!(realm.output_showing(&fullscreen), Some(built_in));

        realm.add_output(external, &mut state.update());
        assert_eq!(realm.output_showing(&fullscreen), Some(external));
        assert_eq!(realm.output_showing(&built_in_desktop), Some(built_in));
    });
}

/// What is remembered is what the output showed when it last left, not when it first did.
#[test]
fn a_second_return_shows_what_the_output_showed_last() {
    plugged_in(2, 0, |realm, _, external, state, activation| {
        let second = realm.sets[external].workspaces[1].handle;

        unplug(realm, external, state, activation);
        realm.add_output(external, &mut state.update());
        realm.sets.get_mut(external).unwrap().active = 1;

        unplug(realm, external, state, activation);
        realm.add_output(external, &mut state.update());
        assert_eq!(realm.output_showing(&second), Some(external));
    });
}

/// A fullscreen window moved from a removed output was left behind the desktop on screen there,
/// or shown with the shell over it; it comes on screen whatever that desktop holds.
#[test]
fn a_fullscreen_window_comes_on_screen_where_its_output_went() {
    assert!(moved_desktop_comes_on_screen(true, false, true));
    assert!(moved_desktop_comes_on_screen(true, true, false));
    assert!(!moved_desktop_comes_on_screen(true, false, false));
    assert!(!moved_desktop_comes_on_screen(false, true, true));
}

/// `Games`, frame pacing and the game's overlays go by the session's output, which kept the
/// output the game started on through a swap, an unplug and a replug.
#[test]
fn a_game_session_follows_its_desktop_across_a_swap_an_unplug_and_a_replug() {
    plugged_in(1, 0, |realm, built_in, external, state, activation| {
        let game = realm.sets[built_in].workspaces[0].handle;
        let other = realm.sets[external].workspaces[0].handle;
        let mut session = GameMode {
            workspace: Some(game),
            output: Some(built_in.clone()),
            ..Default::default()
        };
        let follow = |realm: &Workspaces, session: &mut GameMode| {
            session.follow_desktop_to(realm.output_holding(&game))
        };
        assert!(!follow(realm, &mut session), "nothing moved yet");

        assert!(realm.swap_desktops(&game, &other, &mut state.update()));
        assert!(follow(realm, &mut session));
        assert_eq!(session.output.as_ref(), Some(external), "after the swap");

        unplug(realm, external, state, activation);
        assert!(follow(realm, &mut session));
        assert_eq!(session.output.as_ref(), Some(built_in), "after the unplug");

        realm.add_output(external, &mut state.update());
        assert!(follow(realm, &mut session));
        assert_eq!(session.output.as_ref(), Some(external), "after the replug");
    });
}

/// A shortcut or a window opening while every screen is off asks for the kept desktops.
#[test]
fn desktops_can_be_counted_with_no_output() {
    plugged_in(2, 1, |realm, built_in, external, state, activation| {
        unplug(realm, external, state, activation);
        let kept = realm.sets[built_in].workspaces[0].handle;
        unplug(realm, built_in, state, activation);
        assert!(realm.sets.is_empty());
        assert!(realm.len(external) >= 1);
        assert!(realm.idx_for_handle(external, &kept).is_some());

        realm.add_output(external, &mut state.update());
        assert_eq!(realm.len(built_in), 0, "gone, and nothing kept for it");
        assert_eq!(realm.idx_for_handle(built_in, &kept), None);
    });
}

/// Terminal fullscreen on screen on the external, clicked in the built-in screen's panel (the
/// external's is under it): it stays there rather than jumping to the built-in.
#[test]
fn an_own_desktop_on_screen_stays_on_its_screen() {
    plugged_in(2, 1, |realm, built_in, external, state, _| {
        let term = realm.sets[external].workspaces[1].handle;
        let desktops = realm.sets[built_in].workspaces.len();
        assert_eq!(
            realm.bring_own_desktop(external, 1, built_in, &mut state.update()),
            None
        );
        assert_eq!(realm.output_showing(&term), Some(external));
        assert_eq!(realm.sets[built_in].workspaces.len(), desktops);
    });
}

/// Play's own desktop hidden behind the external's, clicked in the built-in screen's panel:
/// it comes over beside the one on screen there, and the external keeps what it showed.
#[test]
fn an_own_desktop_off_screen_comes_to_the_screen_that_asked() {
    plugged_in(3, 0, |realm, built_in, external, state, _| {
        let (shown, play) = (
            realm.sets[external].workspaces[0].handle,
            realm.sets[external].workspaces[2].handle,
        );
        let home = realm.sets[built_in].workspaces[0].handle;
        assert_eq!(
            realm.bring_own_desktop(external, 2, built_in, &mut state.update()),
            Some((1, home))
        );
        assert_eq!(realm.sets[built_in].workspaces[1].handle, play);
        assert_eq!(&realm.sets[built_in].workspaces[1].output, built_in);
        assert_eq!(realm.output_showing(&shown), Some(external));
    });
}
