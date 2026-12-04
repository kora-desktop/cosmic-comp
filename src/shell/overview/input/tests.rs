use smithay::utils::Size;

use super::*;

fn metrics() -> Metrics {
    Metrics {
        preview: Size::from((160.0, 100.0)),
        card_gap: 12.0,
        padding: 12.0,
        header: 40.0,
        footer: 44.0,
        grid: layout::Spacing {
            gap: 16.0,
            padding: 16.0,
            caption: 28.0,
            target: 40.0,
        },
        bottom: 24.0,
    }
}

fn scene(windows: usize) -> Layout {
    let sizes = vec![Size::from((800.0, 600.0)); windows];
    layout::layout(Size::from((1920.0, 1080.0)), 3, &sizes, &metrics())
}

fn mid(r: &Rect) -> Point<f64, Logical> {
    middle(r)
}

#[test]
fn every_part_of_the_overview_hits_what_is_drawn_there() {
    let m = metrics();
    let l = scene(2);
    assert_eq!(hit(&l, &m, mid(&close_rect(&l, &m))), Hit::Close);
    for (i, card) in l.cards.iter().enumerate() {
        assert_eq!(hit(&l, &m, mid(card)), Hit::Desktop(i));
        // The name under the picture belongs to the card too.
        let name = Point::from((card.loc.x + 4.0, card.loc.y + card.size.h + 10.0));
        assert_eq!(hit(&l, &m, name), Hit::Desktop(i));
    }
    assert_eq!(
        hit(&l, &m, (l.strip.loc.x + 2.0, l.strip.loc.y + 2.0).into()),
        Hit::Strip
    );
    for (i, w) in l.windows.iter().enumerate() {
        assert_eq!(hit(&l, &m, mid(&w.frame)), Hit::Window(i));
    }
    assert_eq!(hit(&l, &m, (2.0, 1070.0).into()), Hit::Empty);
}

fn frames(l: &Layout) -> Vec<Rect> {
    l.windows.iter().map(|w| w.frame).collect()
}

#[test]
fn arrows_start_on_the_first_window_then_walk_the_grid() {
    let l = scene(4);
    let f = frames(&l);
    let nav = Nav {
        desktops: 3,
        current: 1,
        frames: &f,
        names: &[],
    };
    let mut s = Interaction::default();
    assert_eq!(s.key(&Key::Right, nav), Outcome::Nothing);
    assert_eq!(s.focus, Some(Focus::Window(0)));
    s.key(&Key::Right, nav);
    assert_eq!(s.focus, Some(Focus::Window(1)));
    s.key(&Key::Left, nav);
    assert_eq!(s.focus, Some(Focus::Window(0)));
    // Up from the top row goes to the current desktop in the strip, and back down.
    s.key(&Key::Up, nav);
    assert_eq!(s.focus, Some(Focus::Desktop(1)));
    s.key(&Key::Right, nav);
    assert_eq!(s.focus, Some(Focus::Desktop(2)));
    s.key(&Key::Right, nav);
    assert_eq!(s.focus, Some(Focus::Desktop(2)));
    s.key(&Key::Down, nav);
    assert_eq!(s.focus, Some(Focus::Window(0)));
}

#[test]
fn tab_cycles_desktops_then_windows_and_wraps() {
    let l = scene(2);
    let f = frames(&l);
    let nav = Nav {
        desktops: 2,
        current: 0,
        frames: &f,
        names: &[],
    };
    let mut s = Interaction {
        focus: Some(Focus::Desktop(0)),
        ..Interaction::default()
    };
    let mut seen = Vec::new();
    for _ in 0..4 {
        s.key(&Key::Next, nav);
        seen.push(s.focus.unwrap());
    }
    assert_eq!(
        seen,
        [
            Focus::Desktop(1),
            Focus::Window(0),
            Focus::Window(1),
            Focus::Desktop(0)
        ]
    );
    s.key(&Key::Previous, nav);
    assert_eq!(s.focus, Some(Focus::Window(1)));
}

#[test]
fn enter_acts_on_what_has_focus_and_escape_closes() {
    let l = scene(1);
    let f = frames(&l);
    let nav = Nav {
        desktops: 3,
        current: 0,
        frames: &f,
        names: &[],
    };
    let mut s = Interaction::default();
    assert_eq!(s.key(&Key::Activate, nav), Outcome::Nothing);
    s.focus = Some(Focus::Desktop(2));
    assert_eq!(s.key(&Key::Activate, nav), Outcome::ShowDesktop(2));
    s.focus = Some(Focus::Window(0));
    assert_eq!(s.key(&Key::Activate, nav), Outcome::ActivateWindow(0));
    assert_eq!(s.key(&Key::Close, nav), Outcome::Close);
}

#[test]
fn an_empty_desktop_starts_on_its_card() {
    let nav = Nav {
        desktops: 2,
        current: 1,
        frames: &[],
        names: &[],
    };
    let mut s = Interaction::default();
    s.key(&Key::Down, nav);
    assert_eq!(s.focus, Some(Focus::Desktop(1)));
    s.key(&Key::Down, nav);
    assert_eq!(s.focus, Some(Focus::Desktop(1)));
}

#[test]
fn keys_map_as_the_keyboard_and_pad_send_them() {
    assert_eq!(Key::from_sym(Keysym::Escape, false), Some(Key::Close));
    assert_eq!(Key::from_sym(Keysym::Tab, true), Some(Key::Previous));
    assert_eq!(
        Key::from_sym(Keysym::ISO_Left_Tab, true),
        Some(Key::Previous)
    );
    assert_eq!(Key::from_sym(Keysym::KP_Enter, false), Some(Key::Activate));
    assert_eq!(Key::from_sym(Keysym::a, false), Some(Key::Type('a')));
    assert_eq!(Key::from_sym(Keysym::F10, true), Some(Key::Menu));
    assert_eq!(Key::from_sym(Keysym::Shift_L, false), None);
}

#[test]
fn a_press_becomes_a_drag_only_past_the_slop() {
    let from = Point::from((100.0, 100.0));
    let mut d = Drag {
        window: 0,
        from,
        at: from,
        moved: false,
    };
    d.moved_to((103.0, 103.0).into());
    assert!(!d.moved);
    d.moved_to((120.0, 100.0).into());
    assert!(d.moved);
    // Coming back does not make it a click again.
    d.moved_to(from);
    assert!(d.moved);
}

#[test]
fn f2_renames_the_focused_desktop_and_enter_keeps_the_name() {
    let names = ["".to_owned(), "Work".to_owned()];
    let nav = Nav {
        desktops: 2,
        current: 0,
        frames: &[],
        names: &names,
    };
    let mut s = Interaction {
        focus: Some(Focus::Desktop(1)),
        ..Interaction::default()
    };
    s.key(&Key::Rename, nav);
    assert_eq!(s.renaming.as_ref().unwrap().text, "Work");
    for key in [Key::Backspace, Key::Backspace, Key::Space, Key::Type('!')] {
        s.key(&key, nav);
    }
    // Arrows and Escape belong to the name while it is typed.
    assert_eq!(s.key(&Key::Left, nav), Outcome::Nothing);
    assert_eq!(s.focus, Some(Focus::Desktop(1)));
    assert_eq!(
        s.key(&Key::Activate, nav),
        Outcome::Rename(1, "Wo !".to_owned())
    );
    assert!(s.renaming.is_none());
}

#[test]
fn escape_while_renaming_drops_the_name_but_keeps_the_overview() {
    let nav = Nav {
        desktops: 1,
        current: 0,
        frames: &[],
        names: &[],
    };
    let mut s = Interaction {
        focus: Some(Focus::Desktop(0)),
        ..Interaction::default()
    };
    s.key(&Key::Rename, nav);
    s.key(&Key::Type('x'), nav);
    assert_eq!(s.key(&Key::Close, nav), Outcome::Nothing);
    assert!(s.renaming.is_none());
    assert_eq!(s.key(&Key::Close, nav), Outcome::Close);
}

#[test]
fn the_menu_key_opens_the_menu_of_what_has_focus() {
    let nav = Nav {
        desktops: 1,
        current: 0,
        frames: &[],
        names: &[],
    };
    let mut s = Interaction::default();
    assert_eq!(s.key(&Key::Menu, nav), Outcome::Menu(None));
    s.focus = Some(Focus::Desktop(0));
    assert_eq!(
        s.key(&Key::Menu, nav),
        Outcome::Menu(Some(Focus::Desktop(0)))
    );
}

fn display(name: &str, x: i32) -> Output {
    use smithay::output::{Mode, PhysicalProperties, Subpixel};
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
            size: (1920, 1080).into(),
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
        sets: indexmap::IndexMap::new(),
        backup_set: None,
        layout: cosmic_comp_config::workspace::WorkspaceLayout::default(),
        mode: cosmic_comp_config::workspace::WorkspaceMode::OutputBound,
        tiling_enabled: false,
        autotile: false,
        autotile_behavior: cosmic_comp_config::TileBehavior::default(),
        theme: crate::comp_theme::CompTheme::default(),
        appearance: cosmic_comp_config::AppearanceConfig::default(),
        persisted_workspaces: Vec::new(),
        dynamic: false,
        fullscreen_desktops: Vec::new(),
        left_on_screen: Vec::new(),
    }
}

/// With another desktop on the external screen than on the built-in one, each
/// output's overview takes its own as current, not the first screen's.
#[test]
fn each_output_shows_its_own_current_desktop() {
    let display_handle = smithay::reexports::wayland_server::Display::<State>::new().unwrap();
    let mut state = crate::wayland::protocols::workspace::WorkspaceState::<State>::new(
        &display_handle.handle(),
        |_| true,
    );
    let (built_in, external) = (display("eDP-test", 0), display("HDMI-test", 1920));
    let mut realm = realm();
    realm.add_output(&built_in, &mut state.update());
    realm.add_output(&external, &mut state.update());
    let set = realm.sets.get_mut(&external).unwrap();
    while set.workspaces.len() < 3 {
        set.add_empty_workspace(&mut state.update());
    }
    set.active = 2;
    let ext: Vec<_> = set.workspaces.iter().map(|w| w.handle).collect();
    let main = realm.sets[&built_in].workspaces[realm.sets[&built_in].active].handle;

    let on_external = Scene::in_realm(&realm, &external, metrics()).unwrap();
    assert_eq!(
        on_external.desktops, ext,
        "the strip lists the output's own"
    );
    assert_eq!(on_external.desktops[on_external.current], ext[2]);
    assert_ne!(on_external.desktops[on_external.current], main);

    let on_built_in = Scene::in_realm(&realm, &built_in, metrics()).unwrap();
    assert_eq!(on_built_in.desktops[on_built_in.current], main);
    assert!(!on_built_in.desktops.iter().any(|d| ext.contains(d)));
}

/// Over a window, a desktop or the close mark the pointer is the hand and that
/// thing lights; over the glass or the dim it is the arrow and nothing lights.
#[test]
fn the_hand_shows_over_what_a_press_acts_on() {
    use std::sync::Mutex;

    use smithay::input::SeatState;

    let mut seats = SeatState::<State>::new();
    let seat = seats.new_seat("overview-hover-test");
    seat.user_data()
        .insert_if_missing_threadsafe(|| Mutex::new(CursorImageStatus::default_named()));
    seat.user_data()
        .insert_if_missing_threadsafe(CursorState::default);
    let pointer = CursorImageStatus::Named(CursorIcon::Pointer);
    for (hit, lit) in [
        (Hit::Window(2), true),
        (Hit::Desktop(0), true),
        (Hit::Close, true),
        (Hit::Strip, false),
        (Hit::Empty, false),
    ] {
        let hover = hovered(hit);
        assert_eq!(hover.is_some(), lit, "{hit:?}");
        show_cursor(&seat, hover);
        assert_eq!(seat.cursor_image_status() == pointer, lit, "{hit:?}");
    }
    show_cursor(&seat, None);
    assert_eq!(
        seat.cursor_image_status(),
        CursorImageStatus::default_named()
    );
}

#[test]
fn an_open_menu_takes_the_arrows_enter_and_escape() {
    let of = |sym| MenuMove::of(&Key::from_sym(sym, false).unwrap());
    assert_eq!(of(Keysym::Down), MenuMove::Key(MenuKey::Step(true)));
    assert_eq!(of(Keysym::Up), MenuMove::Key(MenuKey::Step(false)));
    assert_eq!(of(Keysym::Tab), MenuMove::Key(MenuKey::Step(true)));
    assert_eq!(of(Keysym::Right), MenuMove::Key(MenuKey::Open));
    assert_eq!(of(Keysym::Left), MenuMove::Key(MenuKey::Back));
    assert_eq!(of(Keysym::Return), MenuMove::Key(MenuKey::Press));
    assert_eq!(of(Keysym::space), MenuMove::Key(MenuKey::Press));
    assert_eq!(of(Keysym::Escape), MenuMove::Back);
    assert_eq!(of(Keysym::Menu), MenuMove::Close);
    // Typing goes nowhere while the menu is up, not into a name or the desktop behind.
    assert_eq!(of(Keysym::a), MenuMove::Nothing);
    assert_eq!(of(Keysym::F2), MenuMove::Nothing);
}
