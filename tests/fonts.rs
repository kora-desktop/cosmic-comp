// SPDX-License-Identifier: GPL-3.0-only

//! The font system is one per process, so this runs in a process of its own.

use cosmic_comp::utils::iced::{add_system_fonts, load_bundled_fonts, load_system_fonts};
use iced_core::text::{Difference, Paragraph as _, Text};
use iced_graphics::text::{Paragraph, font_system};
use std::{collections::HashMap, sync::mpsc, time::Duration};

fn faces() -> HashMap<String, String> {
    let mut fonts = font_system().write().unwrap();
    let faces = fonts.raw().db().faces();
    faces
        .map(|face| (format!("{:?}", face.id), face.post_script_name.clone()))
        .collect()
}

/// A label waited for every font of the machine, seconds from a cold disk.
#[test]
fn text_starts_with_the_bundled_fonts_and_is_laid_out_again_with_the_machines() {
    let label = Text {
        content: "Asleep",
        bounds: iced_core::Size::new(400.0, 40.0),
        size: iced_core::Pixels(14.0),
        line_height: Default::default(),
        font: iced_core::Font::DEFAULT,
        align_x: Default::default(),
        align_y: iced_core::alignment::Vertical::Top,
        shaping: Default::default(),
        wrapping: Default::default(),
        ellipsis: Default::default(),
        hint_factor: None,
        letter_spacing: None,
    };
    let now = label.with_content(());
    assert!(load_bundled_fonts());
    let bundled = faces();
    assert!(bundled.len() >= icetron_p::icetron_themes::fonts::ALL.len());
    let drawn = Paragraph::with_text(label);
    assert!(matches!(drawn.compare(now), Difference::None));

    add_system_fonts();
    let all = faces();
    for (id, name) in &bundled {
        assert_eq!(all.get(id), Some(name), "text already laid out names it");
    }
    assert!(matches!(drawn.compare(now), Difference::Shape));

    let (done, loaded) = mpsc::channel();
    load_system_fonts(move || {
        let reader = std::thread::current().name().map(str::to_owned);
        done.send(reader).unwrap();
    });
    let reader = loaded.recv_timeout(Duration::from_secs(120)).unwrap();
    assert_eq!(reader.as_deref(), Some("fonts"), "not the caller's thread");
}
