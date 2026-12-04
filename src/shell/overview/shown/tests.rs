use std::time::{Duration, Instant};

use smithay::{
    output::{Mode, PhysicalProperties, Subpixel},
    reexports::wayland_server::Display,
};

use super::*;
use crate::{
    shell::{AppearanceConfig, WorkspaceHandle, WorkspaceState, overview},
    state::State,
};

fn output() -> Output {
    let output = Output::new(
        "overview-frames".into(),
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

/// Three desktops on one output, the second on screen.
fn with_desktops(test: impl FnOnce(&Output, &WorkspaceSet)) {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let output = output();
    let mut set = WorkspaceSet::new(
        &mut state.update(),
        &output,
        false,
        &crate::comp_theme::CompTheme::default(),
        AppearanceConfig::default(),
    );
    for _ in 0..3 {
        set.add_empty_workspace(&mut state.update());
    }
    set.active = 1;
    test(&output, &set);
}

fn drawn(output: &Output, set: &WorkspaceSet) -> Vec<WorkspaceHandle> {
    other_desktops(output, set).map(|w| w.handle).collect()
}

#[test]
fn closed_it_keeps_no_desktop_off_screen_drawing() {
    with_desktops(|output, set| {
        assert!(drawn(output, set).is_empty());
        assert!(!overview::keeps_awake(output));
    });
}

#[test]
fn open_it_draws_every_desktop_but_the_one_on_screen() {
    with_desktops(|output, set| {
        overview::with(output, |o| o.open(Instant::now(), Duration::ZERO));
        let expected: Vec<_> = set
            .workspaces
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != set.active)
            .map(|(_, w)| w.handle)
            .collect();
        assert_eq!(expected.len(), set.workspaces.len() - 1);
        assert_eq!(drawn(output, set), expected);
        assert!(overview::keeps_awake(output));
    });
}

#[test]
fn closing_it_still_draws_them_but_lets_them_rest() {
    with_desktops(|output, set| {
        let now = Instant::now();
        let run = Duration::from_secs(60);
        overview::with(output, |o| {
            o.open(now, Duration::ZERO);
            o.close(now, run);
        });
        assert_eq!(drawn(output, set).len(), set.workspaces.len() - 1);
        assert!(!overview::keeps_awake(output), "not while it fades");
        overview::with(output, |o| o.settle(now + run));
        assert!(drawn(output, set).is_empty(), "closed");
    });
}

/// Clicking a window raises it as the overview closes; the windows used to trade
/// grid places at that moment and flew home from each other's spots.
#[test]
fn a_raised_window_keeps_its_grid_place() {
    let mut seen = Vec::new();
    let opened = [Some("store"), Some("settings"), Some("files")];
    assert_eq!(slots(&opened, &mut seen), vec![0, 1, 2]);
    // Settings, clicked, is now on top.
    let raised = [Some("settings"), Some("store"), Some("files")];
    let order = slots(&raised, &mut seen);
    let places: Vec<_> = order.iter().map(|&i| raised[i].unwrap()).collect();
    assert_eq!(places, ["store", "settings", "files"]);
    // A window that opens meanwhile takes the next place, and one without a name the last.
    let more = [
        None,
        Some("term"),
        Some("settings"),
        Some("store"),
        Some("files"),
    ];
    let order = slots(&more, &mut seen);
    let places: Vec<_> = order.iter().map(|&i| more[i]).collect();
    assert_eq!(
        places,
        [
            Some("store"),
            Some("settings"),
            Some("files"),
            Some("term"),
            None
        ]
    );
}
