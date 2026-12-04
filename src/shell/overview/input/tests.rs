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
    assert_eq!(Key::from_sym(Keysym::a, false), None);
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
