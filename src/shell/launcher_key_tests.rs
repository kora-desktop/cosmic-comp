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

/// The laptop's screen and an external one in the Kora workspace on screen, and a desktop of
/// another Kora workspace.
fn with_screens(test: impl FnOnce(&WorkspaceSet, &WorkspaceSet, &WorkspaceSet)) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let theme = crate::comp_theme::CompTheme::default();
    let laptop = output("eDP-1", (2560, 1440));
    let external = output("HDMI-A-1", (2560, 1440));
    let mut sets = [&laptop, &external, &external].map(|output| {
        WorkspaceSet::new(
            &mut state.update(),
            output,
            false,
            &theme,
            AppearanceConfig::default(),
        )
    });
    for set in &mut sets {
        while set.workspaces.len() < 2 {
            set.add_empty_workspace(&mut state.update());
        }
    }
    test(&sets[0], &sets[1], &sets[2]);
}

fn playing_on(set: &WorkspaceSet) -> GameMode {
    GameMode {
        active: true,
        app_id: Some(4242),
        workspace: Some(set.workspaces[0].handle),
        output: Some(set.output.clone()),
        ..Default::default()
    }
}

fn goes_to_play(sessions: &[&GameMode], shown: &[&WorkspaceSet]) -> bool {
    launcher_key_is_game_modes(sessions.iter().copied(), |handle| {
        shown
            .iter()
            .any(|set| set.workspaces.iter().any(|ws| &ws.handle == handle))
    })
}

/// With the game on either screen, Super went to the desktop launcher whenever focus was on
/// the other screen or on Play's Home.
#[test]
fn super_goes_to_play_while_a_game_runs_on_either_screen() {
    with_screens(|laptop, external, _| {
        for screen in [laptop, external] {
            let game = playing_on(screen);
            assert!(goes_to_play(&[&game], &[laptop, external]));
            let idle = GameMode::default();
            assert!(goes_to_play(&[&idle, &game], &[laptop, external]), "parked");
        }
    });
}

/// Another Kora workspace on screen, or no game, keeps Super for the desktop.
#[test]
fn super_stays_the_desktop_s_without_a_game_on_screen() {
    with_screens(|laptop, external, elsewhere| {
        let away = playing_on(elsewhere);
        assert!(!goes_to_play(&[&away], &[laptop, external]));
        assert!(!goes_to_play(&[&GameMode::default()], &[laptop, external]));
        let ended = GameMode {
            active: false,
            ..playing_on(external)
        };
        assert!(!goes_to_play(&[&ended], &[laptop, external]));
        let play_alone = GameMode {
            app_id: Some(crate::dbus::game_mode::LAUNCHER_APP_ID),
            ..playing_on(external)
        };
        assert!(!goes_to_play(&[&play_alone], &[laptop, external]));
    });
}
