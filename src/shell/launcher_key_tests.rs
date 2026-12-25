use super::*;
use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::Display,
};

fn output(name: &str, size: (i32, i32)) -> Output {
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
            size: size.into(),
            refresh: 60_000,
        }),
        None,
        None,
        None,
    );
    output
}

/// The laptop's screen and an external one, each with a game desktop, Play's and a desktop.
fn with_screens(test: impl FnOnce(&Output, &WorkspaceSet, &Output, &WorkspaceSet)) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let theme = crate::comp_theme::CompTheme::default();
    let laptop = output("eDP-1", (2560, 1440));
    let external = output("HDMI-A-1", (2560, 1440));
    let mut sets = [&laptop, &external].map(|output| {
        WorkspaceSet::new(
            &mut state.update(),
            output,
            false,
            &theme,
            AppearanceConfig::default(),
        )
    });
    for set in &mut sets {
        while set.workspaces.len() < 3 {
            set.add_empty_workspace(&mut state.update());
        }
    }
    test(&laptop, &sets[0], &external, &sets[1]);
}

const GAME: usize = 0;
const PLAY: usize = 1;
const DESKTOP: usize = 2;

fn playing_on(set: &WorkspaceSet, output: &Output) -> GameMode {
    GameMode {
        active: true,
        app_id: Some(4242),
        workspace: Some(set.workspaces[GAME].handle),
        output: Some(output.clone()),
        ..Default::default()
    }
}

fn goes_to_play(
    output: &Output,
    set: &WorkspaceSet,
    shown: usize,
    sessions: &[&GameMode],
    launcher_shown: bool,
) -> bool {
    launcher_key_is_game_modes(
        output,
        Some(set.workspaces[shown].handle),
        sessions.iter().copied(),
        launcher_shown,
    )
}

/// Over a game, Super opens Play's quick access on that screen, laptop or external.
#[test]
fn super_over_a_game_goes_to_play_on_its_own_screen() {
    with_screens(|laptop, on_laptop, external, on_external| {
        for (output, set, other, other_set) in [
            (laptop, on_laptop, external, on_external),
            (external, on_external, laptop, on_laptop),
        ] {
            let game = playing_on(set, output);
            assert!(goes_to_play(output, set, GAME, &[&game], false));
            assert!(
                !goes_to_play(other, other_set, GAME, &[&game], false),
                "the other screen's desktop keeps Super"
            );
        }
    });
}

/// Play's Home on its own desktop during a game handed Super to the desktop, whose launcher
/// then took the keyboard and stayed over the game when it resumed.
#[test]
fn super_on_play_during_a_game_goes_to_play() {
    with_screens(|laptop, on_laptop, external, on_external| {
        for (output, set) in [(laptop, on_laptop), (external, on_external)] {
            let game = playing_on(set, output);
            assert!(goes_to_play(output, set, PLAY, &[&game], true));
        }
        // Play on the laptop while its game runs on the external screen.
        let game = playing_on(on_external, external);
        assert!(goes_to_play(laptop, on_laptop, PLAY, &[&game], true));
    });
}

#[test]
fn a_parked_session_keeps_super_on_play() {
    with_screens(|laptop, on_laptop, external, on_external| {
        let idle = GameMode::default();
        let parked = playing_on(on_external, external);
        assert!(goes_to_play(
            external,
            on_external,
            GAME,
            &[&idle, &parked],
            false
        ));
        assert!(goes_to_play(
            laptop,
            on_laptop,
            PLAY,
            &[&idle, &parked],
            true
        ));
    });
}

/// The desktop the person switched to beside a game, and Play with no game, keep Super.
#[test]
fn super_stays_the_desktop_s_elsewhere() {
    with_screens(|laptop, on_laptop, external, on_external| {
        for (output, set) in [(laptop, on_laptop), (external, on_external)] {
            let game = playing_on(set, output);
            assert!(!goes_to_play(output, set, DESKTOP, &[&game], false));
            assert!(!goes_to_play(
                output,
                set,
                PLAY,
                &[&GameMode::default()],
                true
            ));
        }
        let game = playing_on(on_external, external);
        assert!(!launcher_key_is_game_modes(external, None, [&game], true));
    });
}

/// Opened with the pointer on the game's screen and focus on the other, the desktop launcher
/// was placed over the game.
#[test]
fn the_desktop_launcher_opens_where_the_person_works_not_over_the_game() {
    let laptop = output("eDP-1", (2560, 1440));
    let external = output("HDMI-A-1", (2560, 1440));
    for (game, desktop) in [(&external, &laptop), (&laptop, &external)] {
        let shown = |output: &Output| output == game;
        let place = |pointer: &Output, focus: &Output, takes_keyboard| {
            keep_off_game(pointer.clone(), Some(focus.clone()), takes_keyboard, shown)
        };
        assert_eq!(&place(game, desktop, true), desktop);
        assert_eq!(&place(desktop, desktop, true), desktop);
        assert_eq!(
            &place(game, game, true),
            game,
            "called up over the game, as Kora Capture is"
        );
        assert_eq!(
            &place(game, desktop, false),
            game,
            "an indicator without the keyboard stays"
        );
        assert_eq!(
            &keep_off_game(game.clone(), None, true, shown),
            game,
            "no focus to follow"
        );
    }
    assert_eq!(
        keep_off_game(external.clone(), Some(laptop.clone()), true, |_| false),
        external,
        "no game"
    );
}

/// Game on the external screen, Play on the laptop's. The first Super switched the game's
/// screen to its next desktop and left focus there, so the second opened the desktop launcher.
#[test]
fn super_twice_with_play_on_the_other_screen_stays_with_play() {
    with_screens(|laptop, on_laptop, external, on_external| {
        let game = playing_on(on_external, external);
        let play = on_laptop.workspaces[PLAY].handle;
        assert!(goes_to_play(external, on_external, GAME, &[&game], false));

        let home = Some(on_external.workspaces[DESKTOP].handle);
        let (screen, desktop) =
            crate::dbus::game_mode::launcher_destination(external, Some((laptop, play)), home);
        assert_eq!(&screen, laptop, "Play comes forward where it is");
        assert_eq!(desktop, Some(play));

        // Play now has focus on its own desktop: the second Super is Play's too.
        assert!(goes_to_play(laptop, on_laptop, PLAY, &[&game], true));
    });
}

/// With Play on the game's screen it takes the game's place; with no Play window, the
/// desktop game mode was entered from does.
#[test]
fn the_launcher_on_the_game_s_screen_takes_its_place() {
    with_screens(|_, _, external, on_external| {
        let play = on_external.workspaces[PLAY].handle;
        let home = Some(on_external.workspaces[DESKTOP].handle);
        let launcher_destination = crate::dbus::game_mode::launcher_destination;
        assert_eq!(
            launcher_destination(external, Some((external, play)), home),
            (external.clone(), Some(play))
        );
        assert_eq!(
            launcher_destination(external, None, home),
            (external.clone(), home)
        );
    });
}

/// Super on Play's screen with the pointer on the other opened quick access by the pointer,
/// on an empty desktop beside Play.
#[test]
fn quick_access_opens_on_the_screen_super_goes_to_play_on() {
    let laptop = output("eDP-1", (2560, 1440));
    let external = output("HDMI-A-1", (2560, 1440));
    let outputs = [laptop.clone(), external.clone()];
    let play_on = |screen: &Output| {
        let screen = screen.clone();
        move |output: &Output| *output == screen
    };
    assert_eq!(
        launcher_screen(&external, outputs.iter(), play_on(&external)),
        Some(external.clone())
    );
    assert_eq!(
        launcher_screen(&laptop, outputs.iter(), play_on(&external)),
        Some(external.clone()),
        "focus on the laptop's desktop: quick access still opens on Play's screen"
    );
    assert_eq!(
        launcher_screen(&laptop, outputs.iter(), |_| true),
        Some(laptop.clone()),
        "both screens show game mode: the focused one"
    );
    assert_eq!(launcher_screen(&laptop, outputs.iter(), |_| false), None);
}

#[test]
fn the_launcher_asked_for_on_the_game_s_screen_comes_forward() {
    with_screens(|laptop, on_laptop, external, _| {
        let beside = on_laptop.workspaces[PLAY].handle;
        assert_eq!(
            launcher_place(Some(laptop), laptop, beside),
            LauncherPlace::InFront(beside)
        );
        assert_eq!(
            launcher_place(Some(external), laptop, beside),
            LauncherPlace::OtherScreen,
            "asked for elsewhere, it opens there and the game stays"
        );
    });
}

/// Started by a game or in the background, it takes no one out of the game.
#[test]
fn the_launcher_nobody_asked_for_waits_beside_the_game() {
    with_screens(|laptop, on_laptop, _, _| {
        let beside = on_laptop.workspaces[PLAY].handle;
        let place = launcher_place(None, laptop, beside);
        assert_eq!(place, LauncherPlace::Waiting(beside));
        assert_eq!(place.desktop(), Some(beside));
    });
}

/// `set`'s desktops, the `empty` ones without a window.
fn desktops(set: &WorkspaceSet, empty: &[usize]) -> Vec<(WorkspaceHandle, bool)> {
    let listed = set.workspaces.iter().enumerate();
    listed
        .map(|(idx, desktop)| (desktop.handle, empty.contains(&idx)))
        .collect()
}

/// Ended from the launcher or another desktop, a game sent the screen to the first desktop.
#[test]
fn a_game_ending_off_screen_leaves_its_screen_alone() {
    with_screens(|_, set, _, _| {
        let home = Some(set.workspaces[DESKTOP].handle);
        let all = desktops(set, &[]);
        assert_eq!(desktop_after_game(false, &all, home, home), None);
    });
}

#[test]
fn a_game_ending_on_screen_shows_where_it_was_started_from() {
    with_screens(|_, set, _, _| {
        let handle = |idx: usize| Some(set.workspaces[idx].handle);
        let (home, came) = (handle(DESKTOP), handle(PLAY));
        assert_eq!(
            desktop_after_game(true, &desktops(set, &[]), home, came),
            Some(DESKTOP)
        );
        // Started from an empty desktop and never left: back to it.
        assert_eq!(
            desktop_after_game(true, &desktops(set, &[DESKTOP]), home, home),
            Some(DESKTOP)
        );
    });
}

#[test]
fn with_that_desktop_gone_the_one_the_person_came_from_shows() {
    with_screens(|_, set, _, other| {
        let handle = |idx: usize| Some(set.workspaces[idx].handle);
        let came = handle(PLAY);
        let gone = Some(other.workspaces[DESKTOP].handle);
        let all = desktops(set, &[]);
        assert_eq!(desktop_after_game(true, &all, gone, came), Some(PLAY));
        assert_eq!(
            desktop_after_game(true, &desktops(set, &[DESKTOP]), handle(DESKTOP), came),
            Some(PLAY),
            "left empty, it has nothing to go back to"
        );
        assert_eq!(desktop_after_game(true, &all, gone, gone), Some(0));
        assert_eq!(desktop_after_game(true, &all, None, None), Some(0));
        assert_eq!(
            desktop_after_game(true, &desktops(set, &[0]), gone, None),
            Some(1),
            "an empty one shows only when every one is"
        );
    });
}

/// A game moved between screens can name a desktop on the other one.
#[test]
fn a_game_ending_on_one_screen_never_moves_the_other() {
    with_screens(|_, on_laptop, _, on_external| {
        let elsewhere = Some(on_laptop.workspaces[DESKTOP].handle);
        let here = Some(on_external.workspaces[PLAY].handle);
        let external = desktops(on_external, &[]);
        assert_eq!(
            desktop_after_game(true, &external, elsewhere, here),
            Some(PLAY)
        );
        assert_eq!(
            desktop_after_game(true, &external, elsewhere, elsewhere),
            Some(0)
        );
        assert_eq!(desktop_after_game(false, &external, elsewhere, here), None);
    });
}
