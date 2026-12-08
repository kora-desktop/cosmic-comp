use super::*;
use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::Display,
};

fn with_workspaces(
    count: usize,
    test: impl FnOnce(&mut WorkspaceSet, &mut WorkspaceState<State>, &XdgActivationState),
) {
    let display = Display::<State>::new().unwrap();
    let dh = display.handle();
    let mut state = WorkspaceState::<State>::new(&dh, |_| true);
    let activation = XdgActivationState::new::<State>(&dh);
    let output = Output::new(
        "eDP-test".into(),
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
    let mut theme = crate::comp_theme::CompTheme::default();
    theme.motion.game_crossfade = Duration::from_secs(60);
    theme.motion.fullscreen = Duration::from_secs(60);
    let mut set = WorkspaceSet::new(
        &mut state.update(),
        &output,
        false,
        &theme,
        AppearanceConfig::default(),
    );
    for _ in 0..count {
        set.add_empty_workspace(&mut state.update());
    }
    test(&mut set, &mut state, &activation);
}

#[test]
fn replacement_windows_keep_the_original_scene_after_empty_workspaces_are_pruned() {
    with_workspaces(4, |set, state, activation| {
        set.active = 1;
        let outgoing = set.workspaces[1].handle;
        let incoming = set.workspaces[3].handle;
        set.activate(2, WorkspaceDelta::new_crossfade(), &mut state.update())
            .unwrap();
        set.activate(3, WorkspaceDelta::new_crossfade(), &mut state.update())
            .unwrap();
        set.ensure_last_empty(&mut state.update(), activation, &[]);

        let (previous, _) = set.previously_active.unwrap();
        assert_eq!(set.workspaces[previous].handle, outgoing);
        assert_eq!(set.workspaces[set.active].handle, incoming);
        assert_eq!(set.workspaces.len(), 2);
    });
}

#[test]
fn an_empty_outgoing_workspace_survives_until_the_fade_finishes() {
    with_workspaces(2, |set, state, activation| {
        set.activate(1, WorkspaceDelta::new_crossfade(), &mut state.update())
            .unwrap();
        let incoming = set.workspaces[1].handle;
        set.ensure_last_empty(&mut state.update(), activation, &[]);
        assert_eq!(set.workspaces.len(), 2);

        set.previously_active = Some((
            0,
            WorkspaceDelta::Crossfade(Instant::now() - Duration::from_secs(61)),
        ));
        set.refresh();
        set.ensure_last_empty(&mut state.update(), activation, &[]);
        assert_eq!(set.workspaces.len(), 1);
        assert_eq!(set.workspaces[set.active].handle, incoming);
        assert!(set.previously_active.is_none());
    });
}

#[test]
fn reselecting_the_incoming_workspace_does_not_cancel_its_fade() {
    with_workspaces(2, |set, state, _| {
        let start = Instant::now();
        set.activate(1, WorkspaceDelta::Crossfade(start), &mut state.update())
            .unwrap();
        set.activate(1, WorkspaceDelta::new_crossfade(), &mut state.update())
            .unwrap();
        assert!(matches!(set.previously_active,
            Some((0, WorkspaceDelta::Crossfade(original))) if original == start));
    });
}

/// Fullscreen onto a desktop of its own: nothing slides, and both desktops stay up for as
/// long as the window takes to grow.
#[test]
fn a_fullscreen_switch_keeps_both_desktops_for_the_fullscreen_motion() {
    with_workspaces(2, |set, state, _| {
        set.activate(1, WorkspaceDelta::new_fullscreen(true), &mut state.update())
            .unwrap();
        set.refresh();
        assert!(matches!(
            set.previously_active,
            Some((0, WorkspaceDelta::Fullscreen { entering: true, .. }))
        ));

        set.previously_active = Some((
            0,
            WorkspaceDelta::Fullscreen {
                start: Instant::now() - Duration::from_secs(61),
                entering: true,
            },
        ));
        set.refresh();
        assert!(set.previously_active.is_none());
        assert_eq!(set.active, 1);
    });
}

/// Leaving, the fullscreen desktop stays on top, so the window shrinks over its home.
#[test]
fn only_leaving_fullscreen_draws_the_outgoing_desktop_on_top() {
    assert!(WorkspaceDelta::new_fullscreen(false).outgoing_on_top());
    assert!(!WorkspaceDelta::new_fullscreen(true).outgoing_on_top());
    assert!(!WorkspaceDelta::new_shortcut().outgoing_on_top());
    assert!(!WorkspaceDelta::new_crossfade().outgoing_on_top());
}

/// Going back mid-slide turns the slide around where it is: a slide 30% of the way
/// to desktop 1 is 70% of the way back to desktop 0.
#[test]
fn a_shortcut_back_mid_slide_turns_around_where_it_is() {
    with_workspaces(3, |set, state, _| {
        let run = set.theme.motion.animation;
        let started = Instant::now() - run.mul_f32(0.3);
        set.activate(1, WorkspaceDelta::Shortcut(started), &mut state.update())
            .unwrap();
        set.activate(0, WorkspaceDelta::new_shortcut(), &mut state.update())
            .unwrap();
        let Some((1, WorkspaceDelta::Shortcut(back))) = set.previously_active else {
            panic!("{:?}", set.previously_active);
        };
        let done = back.elapsed().as_secs_f32() / run.as_secs_f32();
        assert!((done - 0.7).abs() < 0.05, "{done}");

        set.activate(2, WorkspaceDelta::new_shortcut(), &mut state.update())
            .unwrap();
        let Some((0, WorkspaceDelta::Shortcut(onward))) = set.previously_active else {
            panic!("{:?}", set.previously_active);
        };
        assert!(
            onward.elapsed() < run / 10,
            "past the desktop it left, a new slide starts"
        );
    });
}

/// Going on past the desktop a slide heads to lets the slide arrive, then carries on
/// from there, instead of starting over from the desktop it was leaving.
#[test]
fn a_shortcut_onward_mid_slide_carries_on_from_where_it_is() {
    with_workspaces(4, |set, state, _| {
        let run = set.theme.motion.animation;
        let started = Instant::now() - run.mul_f32(0.4);
        set.activate(1, WorkspaceDelta::Shortcut(started), &mut state.update())
            .unwrap();
        set.activate(2, WorkspaceDelta::new_shortcut(), &mut state.update())
            .unwrap();
        assert_eq!(set.active, 2);
        assert!(
            matches!(set.previously_active, Some((0, WorkspaceDelta::Shortcut(s))) if s == started)
        );
        assert_eq!(set.shown(), 1);

        // Back to the desktop it heads to: the slide just carries on there.
        set.activate(1, WorkspaceDelta::new_shortcut(), &mut state.update())
            .unwrap();
        assert!(
            matches!(set.previously_active, Some((0, WorkspaceDelta::Shortcut(s))) if s == started)
        );
        assert_eq!(set.shown(), 1);

        // Once the first slide arrives, the next starts where it ended.
        set.activate(2, WorkspaceDelta::new_shortcut(), &mut state.update())
            .unwrap();
        let arrived = Instant::now() - run.mul_f32(1.2);
        set.previously_active = Some((0, WorkspaceDelta::Shortcut(arrived)));
        set.onward = Some((1, arrived));
        set.carry_on();
        // The next leg runs in full from now, however late the arrival was noticed.
        assert!(
            matches!(set.previously_active, Some((1, WorkspaceDelta::Shortcut(s))) if s.elapsed() < run / 10)
        );
        assert_eq!(set.shown(), 2);
    });
}
