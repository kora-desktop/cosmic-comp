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

fn realm(state: &mut WorkspaceState<State>, outputs: &[&Output]) -> Workspaces {
    let theme = crate::comp_theme::CompTheme::default();
    let sets = outputs
        .iter()
        .map(|&output| {
            let set = WorkspaceSet::new(
                &mut state.update(),
                output,
                false,
                &theme,
                AppearanceConfig::default(),
            );
            (output.clone(), set)
        })
        .collect();
    Workspaces {
        sets,
        backup_set: None,
        layout: Default::default(),
        mode: Default::default(),
        tiling_enabled: false,
        autotile: false,
        autotile_behavior: Default::default(),
        theme,
        appearance: AppearanceConfig::default(),
        persisted_workspaces: Vec::new(),
        dynamic: true,
        fullscreen_desktops: Vec::new(),
        left_on_screen: Vec::new(),
    }
}

fn stream_group(
    realms: &IndexMap<String, Workspaces>,
    realm: &str,
    stream: &Output,
) -> WorkspaceGroupHandle {
    realms[realm].sets[stream].group
}

/// A bound stream output's set follows every realm switch, and the screens' sets stay home.
#[test]
fn a_bound_stream_set_follows_the_realm_on_screen() {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let (screen, stream) = (output("eDP-1"), output("VIRTUAL-1"));
    let mut realms = IndexMap::new();
    for id in ["home", "game", "work"] {
        realms.insert(id.to_owned(), realm(&mut state, &[&screen, &stream]));
    }
    let own = |realms: &IndexMap<String, Workspaces>, id: &str| stream_group(realms, id, &stream);
    let (home, game, work) = (
        own(&realms, "home"),
        own(&realms, "game"),
        own(&realms, "work"),
    );
    let screens = realms["home"].sets[&screen].group;

    // Bound to "game" while "home" is on screen.
    swap_realm_sets(&mut realms, &stream, "home", "game");
    assert_eq!(own(&realms, "home"), game);
    assert_eq!(realms["home"].sets[&screen].group, screens);

    // Switch to "work", as `switch_realm` does: home first, then into the new realm.
    swap_realm_sets(&mut realms, &stream, "home", "game");
    swap_realm_sets(&mut realms, &stream, "work", "game");
    assert_eq!(own(&realms, "work"), game);
    assert_eq!(own(&realms, "home"), home);
    assert_eq!(own(&realms, "game"), work);

    // Switch to "game" itself: every set is home.
    swap_realm_sets(&mut realms, &stream, "work", "game");
    swap_realm_sets(&mut realms, &stream, "game", "game");
    assert_eq!(
        [
            own(&realms, "home"),
            own(&realms, "game"),
            own(&realms, "work")
        ],
        [home, game, work]
    );
}

/// A desktop of `realm` on `output`, as a game session's own.
fn desktop(
    realms: &mut IndexMap<String, Workspaces>,
    state: &mut WorkspaceState<State>,
    realm: &str,
    output: &Output,
) -> WorkspaceHandle {
    let set = realms[realm].sets.get_mut(output).unwrap();
    set.add_empty_workspace(&mut state.update());
    set.workspaces.last().unwrap().handle
}

/// Go there: a launcher switches to the game's workspace, then asks for the game. The ask can
/// land before the switch does; the game then shows when it does, not the last desktop.
#[test]
fn a_game_asked_for_before_its_workspace_is_on_screen_shows_when_it_is() {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let screen = output("eDP-1");
    let mut realms = IndexMap::new();
    for id in ["home", "game"] {
        realms.insert(id.to_owned(), realm(&mut state, &[&screen]));
    }
    let game = desktop(&mut realms, &mut state, "game", &screen);

    let waits = realm_waited_for(&realms, "home", &game);
    assert_eq!(waits.as_deref(), Some("game"));
    let mut activation = RealmActivation::default();
    activation.ask(7, waits.unwrap());
    assert_eq!(activation.switched("game"), Some(7));

    // Asked once the switch landed, it shows at once.
    assert_eq!(realm_waited_for(&realms, "game", &game), None);
}

/// A game streamed to a phone stays there: its desktop lives in the realm on screen, so asking
/// for it never waits to pull it onto the box's screen.
#[test]
fn a_streamed_game_never_waits_for_a_switch() {
    let display = Display::<State>::new().unwrap();
    let mut state = WorkspaceState::<State>::new(&display.handle(), |_| true);
    let (screen, stream) = (output("eDP-1"), output("VIRTUAL-1"));
    let mut realms = IndexMap::new();
    for id in ["home", "game"] {
        realms.insert(id.to_owned(), realm(&mut state, &[&screen, &stream]));
    }
    let streamed = desktop(&mut realms, &mut state, "game", &stream);

    // Bound to "game" while "home" is on screen.
    swap_realm_sets(&mut realms, &stream, "home", "game");
    assert_eq!(realm_waited_for(&realms, "home", &streamed), None);
}
