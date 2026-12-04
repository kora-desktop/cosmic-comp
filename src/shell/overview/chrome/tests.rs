use std::sync::Arc;

use iced_core::{Font, Pixels, Rectangle, Size as IcedSize, widget::Id, widget::Operation};
use iced_runtime::{UserInterface, user_interface};
use iced_tiny_skia::Renderer;
use icetron_p::icetron_themes::dynamic::DEFAULT_THEME_PAIR;
use smithay::utils::Size;

use super::*;
use crate::shell::overview::{
    Focus, Interaction, Rename,
    input::Hit,
    layout::{self, Metrics},
};

fn theme() -> CompTheme {
    CompTheme::new(Arc::new(DEFAULT_THEME_PAIR.load(true)), true)
}

fn badge(title: &str, app: Option<&str>) -> Badge {
    Badge {
        title: title.into(),
        app: app.map(Into::into),
        icon: None,
        identity: None,
    }
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
    Rect::new((x, y).into(), (w, h).into())
}

fn desktops() -> Vec<DesktopInfo> {
    vec![
        DesktopInfo {
            name: "Main".into(),
            current: true,
            windows: vec![
                (rect(0.0, 0.0, 960.0, 1080.0), badge("Inbox", Some("Mail"))),
                (rect(960.0, 0.0, 960.0, 1080.0), badge("notes.txt", None)),
            ],
        },
        DesktopInfo {
            name: "Desktop 2".into(),
            current: false,
            windows: Vec::new(),
        },
    ]
}

const OUTPUT: (f64, f64) = (1920.0, 1080.0);

fn laid_out(theme: &CompTheme, desktops: &[DesktopInfo]) -> Layout {
    let current = desktops.iter().find(|d| d.current).unwrap();
    let sizes: Vec<_> = current.windows.iter().map(|(r, _)| r.size).collect();
    layout::layout(
        Size::from(OUTPUT),
        desktops.len(),
        &sizes,
        &Metrics::from_theme(&**theme),
    )
}

/// Every text the view draws, with where it is drawn.
fn texts(chrome: &Chrome, theme: &CompTheme, size: (f64, f64)) -> Vec<(String, Rectangle)> {
    struct Texts(Vec<(String, Rectangle)>);
    impl Operation for Texts {
        fn traverse(&mut self, f: &mut dyn FnMut(&mut dyn Operation)) {
            f(self);
        }
        fn text(&mut self, _: Option<&Id>, bounds: Rectangle, text: &str) {
            self.0.push((text.to_owned(), bounds));
        }
    }
    static FONTS: std::sync::Once = std::sync::Once::new();
    FONTS.call_once(|| {
        let mut fonts = iced_graphics::text::font_system().write().unwrap();
        for data in icetron_p::icetron_themes::fonts::ALL {
            fonts.load_font(std::borrow::Cow::Borrowed(*data));
        }
    });
    let mut renderer = Renderer::new(Font::DEFAULT, Pixels(16.0));
    let mut ui = UserInterface::build(
        chrome.view(theme),
        IcedSize::new(size.0 as f32, size.1 as f32),
        user_interface::Cache::default(),
        &mut renderer,
    );
    let mut op = Texts(Vec::new());
    ui.operate(&renderer, &mut op);
    op.0
}

#[test]
fn a_label_names_the_app_once() {
    assert_eq!(badge("Inbox", Some("Mail")).label(), "Mail · Inbox");
    assert_eq!(badge("Mail — Inbox", Some("Mail")).label(), "Mail — Inbox");
    assert_eq!(badge("", Some("Mail")).label(), "Mail");
    assert_eq!(badge("notes.txt", None).label(), "notes.txt");
}

#[test]
fn a_mark_sits_on_its_window_unless_a_window_above_hides_it() {
    let at = Point::from((100.0, 50.0));
    let windows = vec![
        (rect(0.0, 0.0, 1000.0, 1000.0), badge("top", None)),
        (rect(400.0, 400.0, 200.0, 200.0), badge("under", None)),
        (rect(1200.0, 0.0, 400.0, 400.0), badge("aside", None)),
    ];
    let marks = marks(&windows, at, 0.1, 24.0);
    let names: Vec<_> = marks.iter().map(|(_, b)| b.title.as_str()).collect();
    assert_eq!(names, ["top", "aside"]);
    // 24 wide, centred on the window's middle in the picture.
    let (top, _) = &marks[0];
    assert_eq!(top.size, (24.0, 24.0).into());
    assert!((top.loc.x + 12.0 - (100.0 + 500.0 * 0.1)).abs() < 1e-9);
    // A window smaller than the slot gets a mark its own size.
    assert!((marks[1].0.size.w - 24.0).abs() < 1e-9);
}

#[test]
fn the_strip_tells_each_desktop_and_who_has_focus() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let state = Interaction {
        focus: Some(Focus::Desktop(1)),
        target: Some(1),
        ..Interaction::default()
    };
    let strip = strip(&places, Size::from(OUTPUT), &desktops, None, &state, &theme);
    assert_eq!(strip.cards.len(), 2);
    let (main, second) = (&strip.cards[0], &strip.cards[1]);
    assert!(main.current && !main.focused && !main.target);
    assert!(!second.current && second.focused && second.target);
    assert_eq!(main.marks.len(), 2);
    assert!(second.marks.is_empty());
    // Cards are placed in the strip's own space.
    assert_eq!(main.rect.loc.x, places.cards[0].loc.x - places.strip.loc.x);
    assert!(main.detail.contains('2'), "{}", main.detail);
}

#[test]
fn the_strip_draws_each_name_under_its_card() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let strip = strip(
        &places,
        Size::from(OUTPUT),
        &desktops,
        None,
        &Interaction::default(),
        &theme,
    );
    let size = strip.size;
    let drawn = texts(&Chrome::Strip(strip.clone()), &theme, size);
    for card in &strip.cards {
        let (_, at) = drawn
            .iter()
            .find(|(text, _)| *text == card.name)
            .unwrap_or_else(|| panic!("{} not drawn in {drawn:?}", card.name));
        assert!(f64::from(at.y) >= card.rect.loc.y + card.rect.size.h);
        assert!(f64::from(at.x) >= card.rect.loc.x - 0.5);
        assert!(f64::from(at.x) < card.rect.loc.x + card.rect.size.w);
    }
    assert!(drawn.iter().any(|(text, _)| *text == strip.title));
}

#[test]
fn renaming_draws_the_typed_name_in_place_of_the_old_one() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let state = Interaction {
        renaming: Some(Rename {
            desktop: 1,
            text: "Research".into(),
        }),
        ..Interaction::default()
    };
    let strip = strip(&places, Size::from(OUTPUT), &desktops, None, &state, &theme);
    assert_eq!(strip.cards[1].renaming.as_deref(), Some("Research"));
    let drawn = texts(&Chrome::Strip(strip.clone()), &theme, strip.size);
    assert!(drawn.iter().any(|(text, _)| text == "Research"));
    assert!(!drawn.iter().any(|(text, _)| text == "Desktop 2"));
}

#[test]
fn each_window_gets_a_caption_in_its_band() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let state = Interaction {
        focus: Some(Focus::Window(1)),
        ..Interaction::default()
    };
    let grid = grid(&places, Size::from(OUTPUT), &desktops[0], &state);
    assert_eq!(grid.captions.len(), 2);
    assert!(!grid.captions[0].selected && grid.captions[1].selected);
    assert_eq!(grid.empty, None);
    let drawn = texts(&Chrome::Grid(grid.clone()), &theme, OUTPUT);
    for caption in &grid.captions {
        let label = caption.badge.label();
        let (_, at) = drawn
            .iter()
            .find(|(text, _)| *text == label)
            .unwrap_or_else(|| panic!("{label} not drawn"));
        let middle = f64::from(at.y + at.height / 2.0);
        assert!(middle >= caption.band.loc.y && middle <= caption.band.loc.y + caption.band.size.h);
    }
}

#[test]
fn an_empty_desktop_says_so() {
    let theme = theme();
    let mut desktops = desktops();
    desktops[0].current = false;
    desktops[1].current = true;
    let places = laid_out(&theme, &desktops);
    let grid = grid(
        &places,
        Size::from(OUTPUT),
        &desktops[1],
        &Interaction::default(),
    );
    assert!(grid.captions.is_empty());
    assert_eq!(grid.empty.as_deref(), Some("Desktop 2"));
}

#[test]
fn the_strip_is_titled_with_its_workspace_as_the_bar_names_it() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let workspace = WorkspaceMark {
        id: "meridian".into(),
        name: "Meridian".into(),
        icon: None,
        color: None,
    };
    let state = Interaction::default();
    let strip = strip(
        &places,
        Size::from(OUTPUT),
        &desktops,
        Some(&workspace),
        &state,
        &theme,
    );
    assert_eq!(strip.title, "Meridian");
    let size = strip.size;
    let drawn = texts(&Chrome::Strip(strip), &theme, size);
    assert!(
        drawn.iter().any(|(text, _)| text.as_str() == "Meridian"),
        "{drawn:?}"
    );
}

/// The pointer lights one thing at a time: the card, the window or the close mark under it.
#[test]
fn what_the_pointer_is_over_is_lit() {
    let theme = theme();
    let desktops = desktops();
    let places = laid_out(&theme, &desktops);
    let over = |hover| Interaction {
        hover: Some(hover),
        ..Interaction::default()
    };
    let lit_cards = |state: &Interaction| -> Vec<bool> {
        strip(&places, Size::from(OUTPUT), &desktops, None, state, &theme)
            .cards
            .iter()
            .map(|c| c.hovered)
            .collect()
    };
    let lit_windows = |state: &Interaction| -> Vec<bool> {
        grid(&places, Size::from(OUTPUT), &desktops[0], state)
            .captions
            .iter()
            .map(|c| c.hovered)
            .collect()
    };
    assert_eq!(lit_cards(&over(Hit::Desktop(1))), [false, true]);
    assert_eq!(lit_windows(&over(Hit::Desktop(1))), [false, false]);
    assert_eq!(lit_windows(&over(Hit::Window(1))), [false, true]);
    assert_eq!(lit_cards(&over(Hit::Window(1))), [false, false]);
    let close = strip(
        &places,
        Size::from(OUTPUT),
        &desktops,
        None,
        &over(Hit::Close),
        &theme,
    );
    assert!(close.close_hovered);
    let none = Interaction::default();
    assert!(!strip(&places, Size::from(OUTPUT), &desktops, None, &none, &theme).close_hovered);
    assert_eq!(lit_cards(&none), [false, false]);
}
