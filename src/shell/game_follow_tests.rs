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
            refresh: 120_000,
        }),
        None,
        None,
        None,
    );
    output
}

fn with_two_outputs(test: impl FnOnce(&Output, &WorkspaceSet, &Output, &WorkspaceSet)) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let theme = crate::comp_theme::CompTheme::default();
    let stream = output("VIRTUAL-1", (2400, 1080));
    let screen = output("eDP-1", (1920, 1080));
    let mut sets = [&stream, &screen].map(|output| {
        WorkspaceSet::new(
            &mut state.update(),
            output,
            false,
            &theme,
            AppearanceConfig::default(),
        )
    });
    for set in &mut sets {
        set.add_empty_workspace(&mut state.update());
        set.add_empty_workspace(&mut state.update());
    }
    test(&stream, &sets[0], &screen, &sets[1]);
}

fn playing_on(workspace: WorkspaceHandle, output: &Output) -> GameMode {
    let game_mode = GameMode {
        active: true,
        app_id: Some(4242),
        workspace: Some(workspace),
        output: Some(output.clone()),
        ..Default::default()
    };
    game_mode.presentation.begin(Duration::from_millis(300));
    game_mode
}

/// Left on the stream output, game mode drew the game's last frame there as a missing window.
#[test]
fn game_mode_follows_its_game_to_another_output() {
    with_two_outputs(|stream, on_stream, screen, on_screen| {
        let mut game_mode = playing_on(on_stream.workspaces[0].handle, stream);
        assert!(game_mode.presentation.waiting());

        let desktop = on_screen.workspaces[1].handle;
        game_mode.follow_to(desktop, screen);

        assert_eq!(game_mode.workspace, Some(desktop));
        assert_eq!(game_mode.output.as_ref(), Some(screen));
        assert!(game_mode.active);
        assert!(
            !game_mode.presentation.waiting() && !game_mode.presentation.has_backdrop(),
            "no frame drawn for the stream output may show on the screen"
        );
    });
}

/// A game started later on the output it left would otherwise take over its session.
#[test]
fn the_session_moves_with_its_game_to_the_new_output() {
    with_two_outputs(|stream, on_stream, screen, on_screen| {
        let mut game_mode = playing_on(on_screen.workspaces[0].handle, screen);
        game_mode.session_output = Some(screen.name());

        game_mode.follow_to(on_stream.workspaces[0].handle, stream);

        assert_eq!(game_mode.session_output, Some(stream.name()));
    });
}

#[test]
fn another_desktop_on_the_same_output_keeps_the_game_s_frames() {
    with_two_outputs(|stream, on_stream, _, _| {
        let mut game_mode = playing_on(on_stream.workspaces[0].handle, stream);

        let desktop = on_stream.workspaces[1].handle;
        game_mode.follow_to(desktop, stream);

        assert_eq!(game_mode.workspace, Some(desktop));
        assert_eq!(game_mode.output.as_ref(), Some(stream));
        assert!(game_mode.presentation.waiting());
    });
}
