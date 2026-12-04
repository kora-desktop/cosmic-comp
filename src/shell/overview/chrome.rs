// SPDX-License-Identifier: GPL-3.0-only

//! The overview's words and marks, drawn over the window pictures: the strip's
//! header, each desktop's border, app marks, name and window count, and each
//! window's caption. Two programs per output, so the strip can slide in while
//! the captions fade, without either being drawn again for it.

use iced_core::{Alignment, Background, Border, Color, Length, Padding};
use iced_widget::{Space, Stack, column, container, row, text::Wrapping};
use icetron_p::icetron_themes::{AppIdentityId, TextRole, icons};
use icetron_p::prelude::{EntityMark, icon_svg, styled_text, workspace_icon};
use smithay::utils::{Logical, Point};

use super::layout::{Layout, Metrics, Rect};
use crate::{
    comp_theme::CompTheme,
    shell::element::header_bar::{AppIcon, window_mark},
    utils::iced::{CompElement, Program},
};

/// What a window is called and marked with.
#[derive(Debug, Clone)]
pub struct Badge {
    pub title: String,
    /// The app's name from its desktop entry.
    pub app: Option<String>,
    pub icon: Option<AppIcon>,
    pub identity: Option<AppIdentityId>,
}

impl PartialEq for Badge {
    fn eq(&self, other: &Self) -> bool {
        let icons = match (&self.icon, &other.icon) {
            (None, None) => true,
            (
                Some(AppIcon::Svg { bytes, symbolic }),
                Some(AppIcon::Svg {
                    bytes: b,
                    symbolic: s,
                }),
            ) => std::ptr::eq(*bytes, *b) && symbolic == s,
            (Some(AppIcon::Image(a)), Some(AppIcon::Image(b))) => a.id() == b.id(),
            _ => false,
        };
        icons
            && self.title == other.title
            && self.app == other.app
            && self.identity == other.identity
    }
}

impl Badge {
    /// The app's name and what the window shows, without saying the name twice.
    pub fn label(&self) -> String {
        let title = self.title.trim();
        match self.app.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
            None => title.to_owned(),
            Some(app) if title.is_empty() => app.to_owned(),
            Some(app) if title.to_lowercase().contains(&app.to_lowercase()) => title.to_owned(),
            Some(app) => format!("{app} · {title}"),
        }
    }
}

/// One desktop in the strip, in strip coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Card {
    pub rect: Rect,
    pub name: String,
    pub detail: String,
    pub current: bool,
    /// The keyboard stands on it.
    pub focused: bool,
    /// A dragged window would land here.
    pub target: bool,
    /// The pointer is over it.
    pub hovered: bool,
    /// The name being typed, while it is renamed.
    pub renaming: Option<String>,
    /// App marks, centred on their windows' places in the picture.
    pub marks: Vec<(Rect, Badge)>,
}

/// The Kora workspace the desktops belong to, as the workspace registry lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceMark {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    pub color: Option<Color>,
}

/// The strip's glass and what is on it, in strip coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Strip {
    pub size: (f64, f64),
    pub title: String,
    /// Leads the title, as on the bar's workspace pill.
    pub mark: Option<WorkspaceMark>,
    pub hint: String,
    pub cards: Vec<Card>,
    /// The pointer is over the close mark.
    pub close_hovered: bool,
}

/// A window's caption under its picture, in output coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct Caption {
    pub frame: Rect,
    pub band: Rect,
    pub badge: Badge,
    pub selected: bool,
    /// The pointer is over it.
    pub hovered: bool,
}

/// The captions over the grid, or the empty desktop's note, over the whole output.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub size: (f64, f64),
    pub area: Rect,
    pub captions: Vec<Caption>,
    /// The current desktop's name when it has no windows.
    pub empty: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Chrome {
    Strip(Strip),
    Grid(Grid),
}

/// The chrome draws only; the shell hit-tests the layout itself.
#[derive(Debug, Clone)]
pub enum Message {}

impl Program for Chrome {
    type Message = Message;

    fn view<'a>(&'a self, theme: &'a CompTheme) -> CompElement<'a, Message> {
        match self {
            Chrome::Strip(strip) => strip_view(strip, theme),
            Chrome::Grid(grid) => grid_view(grid, theme),
        }
    }

    fn program_name() -> &'static str {
        "Overview"
    }

    fn background_color(&self, _theme: &CompTheme) -> Color {
        Color::TRANSPARENT
    }
}

/// The design's `--border-width-default` (1px), which has no token: two hairlines.
fn border_default(theme: &CompTheme) -> f32 {
    theme.border_width_hairline() * 2.0
}

/// The design's `--border-width-emphasis` (2px): four hairlines.
fn border_emphasis(theme: &CompTheme) -> f32 {
    theme.border_width_hairline() * 4.0
}

/// The width of a card's border: thicker on the desktop a dragged window would land on.
pub fn card_border(theme: &CompTheme, target: bool) -> f32 {
    if target {
        border_default(theme) + border_emphasis(theme)
    } else {
        border_default(theme)
    }
}

/// `content` at `rect` inside a stack that fills its parent. Rects left of or
/// above the parent's origin are not drawn.
fn at<'a>(rect: Rect, content: impl Into<CompElement<'a, Message>>) -> CompElement<'a, Message> {
    container(
        container(content)
            .width(Length::Fixed(rect.size.w as f32))
            .height(Length::Fixed(rect.size.h as f32)),
    )
    .padding(Padding {
        top: rect.loc.y.max(0.0) as f32,
        left: rect.loc.x.max(0.0) as f32,
        ..Padding::ZERO
    })
    .into()
}

/// A filled rounded shape, as a ghost control's hover.
fn wash<'a>(color: Color, radius: f32) -> CompElement<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| container::Style {
            background: Some(Background::Color(color)),
            border: Border {
                radius: radius.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

fn outline<'a>(color: Color, width: f32, radius: f32) -> CompElement<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(move |_| container::Style {
            border: Border {
                color,
                width,
                radius: radius.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}

fn line<'a>(
    text: String,
    role: TextRole,
    color: Color,
    theme: &'a CompTheme,
) -> CompElement<'a, Message> {
    styled_text(text, theme.text_styles().role(role), color)
        .wrapping(Wrapping::None)
        .width(Length::Fill)
        .into()
}

fn strip_view<'a>(strip: &'a Strip, theme: &'a CompTheme) -> CompElement<'a, Message> {
    let radius = theme.radii_lg();
    let (w, h) = strip.size;
    let m = Metrics::from_theme(&**theme);
    let mut layers = Stack::new()
        .width(Length::Fixed(w as f32))
        .height(Length::Fixed(h as f32));

    let mut header = row![].spacing(theme.spacing_2()).align_y(Alignment::Center);
    if let Some(w) = &strip.mark {
        let icon = workspace_icon(&w.id, w.icon.as_deref()).icon;
        header = header.push(EntityMark::workspace(w.color, Some(icon)).view(&**theme));
    }
    let header = header
        .push(
            column![
                line(
                    strip.title.clone(),
                    TextRole::Label,
                    theme.text_primary(),
                    theme
                ),
                line(
                    strip.hint.clone(),
                    TextRole::Caption,
                    theme.text_secondary(),
                    theme
                ),
            ]
            .width(Length::Fill),
        )
        .push(icon_svg(
            icons::X,
            theme.ui_size_icon_3xs(),
            if strip.close_hovered {
                theme.text_primary()
            } else {
                theme.text_secondary()
            },
        ))
        .padding(Padding {
            top: theme.spacing_2(),
            right: theme.spacing_3(),
            bottom: theme.spacing_2(),
            left: theme.spacing_3(),
        });
    let band = m.header - f64::from(theme.border_width_hairline());
    if strip.close_hovered {
        // The ghost icon button's hover, centred on the mark.
        let side = f64::from(theme.btn_height_sm());
        let x = w - f64::from(theme.spacing_3()) - f64::from(theme.ui_size_icon_3xs()) / 2.0;
        let square = Rect::new(
            (x - side / 2.0, (band - side) / 2.0).into(),
            (side, side).into(),
        );
        layers = layers.push(at(square, wash(theme.overlay_4(), theme.radius_sm())));
    }
    layers = layers.push(at(Rect::new((0.0, 0.0).into(), (w, band).into()), header));
    let divider = theme.modal_divider();
    layers = layers.push(at(
        Rect::new(
            (0.0, band).into(),
            (w, f64::from(theme.border_width_hairline())).into(),
        ),
        container(Space::new())
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_| container::Style {
                background: Some(Background::Color(divider)),
                ..Default::default()
            }),
    ));

    for card in &strip.cards {
        if card.rect.loc.x < 0.0 || card.rect.loc.x + card.rect.size.w > w {
            continue;
        }
        for (rect, badge) in &card.marks {
            layers = layers.push(at(
                *rect,
                window_mark(
                    badge.icon.as_ref(),
                    badge.identity,
                    rect.size.w as f32,
                    theme,
                ),
            ));
        }
        if card.hovered && !card.target {
            layers = layers.push(at(card.rect, wash(theme.overlay_4(), radius)));
        }
        let color = if card.target {
            theme.os_accent()
        } else if card.current {
            theme.text_secondary()
        } else if card.hovered {
            theme.border_hover()
        } else {
            theme.border()
        };
        let width = card_border(theme, card.target);
        layers = layers.push(at(card.rect, outline(color, width, radius)));
        if card.focused {
            // The kit's keyboard focus ring: the accent just outside the picture.
            let ring = f64::from(theme.border_width_medium());
            let gap = ring - 1.0;
            let mut around = card.rect;
            around.loc -= Point::from((ring + gap, ring + gap));
            around.size += (2.0 * (ring + gap), 2.0 * (ring + gap)).into();
            layers = layers.push(at(
                around,
                outline(theme.os_accent(), ring as f32, radius + (ring + gap) as f32),
            ));
        }

        let name: CompElement<'a, Message> = match &card.renaming {
            Some(typed) => rename_field(typed, theme),
            None => line(
                card.name.clone(),
                TextRole::Label,
                theme.text_primary(),
                theme,
            ),
        };
        let mut footer = row![
            column![
                name,
                line(
                    card.detail.clone(),
                    TextRole::Caption,
                    theme.text_secondary(),
                    theme
                ),
            ]
            .width(Length::Fill)
        ]
        .spacing(theme.spacing_1())
        .align_y(Alignment::Center);
        if card.current {
            footer = footer.push(icon_svg(
                icons::CHECK,
                theme.ui_size_icon_sm(),
                theme.text_secondary(),
            ));
        }
        let top = card.rect.loc.y + card.rect.size.h + f64::from(theme.spacing_1());
        layers = layers.push(at(
            Rect::new(
                (card.rect.loc.x, top).into(),
                (card.rect.size.w, f64::from(theme.spacing_10())).into(),
            ),
            container(footer)
                .height(Length::Fill)
                .align_y(Alignment::Center),
        ));
    }

    layers = layers.push(outline(theme.border(), border_default(theme), radius));
    container(layers).clip(true).into()
}

/// The name being typed, in the kit's field look, with its caret at the end.
pub fn rename_field<'a>(typed: &str, theme: &'a CompTheme) -> CompElement<'a, Message> {
    let label = theme.text_styles().role(TextRole::Label);
    let caret = theme.text_primary();
    let accent = theme.os_accent();
    let fill = theme.surface_2();
    let radius = theme.radius_xs();
    let caret = container(Space::new())
        .width(Length::Fixed(theme.border_width_hairline() * 2.0))
        .height(Length::Fixed(label.line_height))
        .style(move |_| container::Style {
            background: Some(Background::Color(caret)),
            ..Default::default()
        });
    container(
        row![
            styled_text(typed.to_owned(), label, theme.text_primary()).wrapping(Wrapping::None),
            caret,
        ]
        .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .clip(true)
    .padding(Padding {
        top: 0.0,
        right: theme.spacing_1(),
        bottom: 0.0,
        left: theme.spacing_1(),
    })
    .style(move |_| container::Style {
        background: Some(Background::Color(fill)),
        border: Border {
            color: accent,
            width: theme.border_width_hairline() * 2.0,
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    })
    .into()
}

fn grid_view<'a>(grid: &'a Grid, theme: &'a CompTheme) -> CompElement<'a, Message> {
    let (w, h) = grid.size;
    let mut layers = Stack::new()
        .width(Length::Fixed(w as f32))
        .height(Length::Fixed(h as f32));
    for caption in &grid.captions {
        // The kit's ghost hover: a light wash and the hover border.
        if caption.hovered {
            let radius = theme.radii_md();
            layers = layers.push(at(caption.frame, wash(theme.overlay_4(), radius)));
            layers = layers.push(at(
                caption.frame,
                outline(theme.border_hover(), border_default(theme), radius),
            ));
        }
        if caption.selected {
            let radius = theme.radii_md();
            layers = layers.push(at(
                caption.frame,
                outline(theme.os_accent(), border_emphasis(theme), radius),
            ));
        }
        layers = layers.push(at(caption.band, chip(&caption.badge, theme)));
    }
    if let Some(name) = &grid.empty {
        layers = layers.push(at(grid.area, empty(name, theme)));
    }
    layers.into()
}

/// A window's caption: its app mark and label on a small chip, centred.
fn chip<'a>(badge: &'a Badge, theme: &'a CompTheme) -> CompElement<'a, Message> {
    let fill = theme.surface_2();
    let radius = theme.radius_xs();
    let caption = theme.text_styles().role(TextRole::Caption);
    let chip = container(
        row![
            window_mark(
                badge.icon.as_ref(),
                badge.identity,
                caption.line_height,
                theme
            ),
            styled_text(badge.label(), caption, theme.text_primary()).wrapping(Wrapping::None),
        ]
        .spacing(theme.spacing_1())
        .align_y(Alignment::Center),
    )
    .clip(true)
    .padding(Padding {
        top: theme.spacing_0_5(),
        right: theme.spacing_2(),
        bottom: theme.spacing_0_5(),
        left: theme.spacing_2(),
    })
    .style(move |_| container::Style {
        background: Some(Background::Color(fill)),
        border: Border {
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    });
    container(chip)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .into()
}

fn empty<'a>(name: &str, theme: &'a CompTheme) -> CompElement<'a, Message> {
    let glass = theme.glass_glance();
    let border = theme.border();
    let radius = theme.radii_lg();
    let card = container(
        column![
            icon_svg(
                icons::MONITOR,
                theme.ui_size_icon_md(),
                theme.text_secondary()
            ),
            styled_text(
                crate::fl!("overview-empty", name = name),
                theme.text_styles().role(TextRole::Label),
                theme.text_primary()
            ),
            styled_text(
                crate::fl!("overview-empty-hint"),
                theme.text_styles().role(TextRole::Caption),
                theme.text_secondary()
            ),
        ]
        .spacing(theme.spacing_2())
        .align_x(Alignment::Center),
    )
    .padding(theme.spacing_6())
    .style(move |_| container::Style {
        background: Some(Background::Color(glass)),
        border: Border {
            color: border,
            width: border_default(theme),
            radius: radius.into(),
            ..Default::default()
        },
        ..Default::default()
    });
    container(card)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .into()
}

/// One desktop as the overview tells it: its name, window count, whether it
/// is current, and its windows' places on it with their badges, topmost first.
#[derive(Debug, Clone)]
pub struct DesktopInfo {
    pub name: String,
    pub current: bool,
    pub windows: Vec<(Rect, Badge)>,
}

/// What the strip shows, from the layout and the desktops in it.
pub fn strip(
    layout: &Layout,
    output: smithay::utils::Size<f64, Logical>,
    desktops: &[DesktopInfo],
    workspace: Option<&WorkspaceMark>,
    state: &super::Interaction,
    theme: &CompTheme,
) -> Strip {
    let origin = layout.strip.loc;
    let slot = f64::from(theme.spacing_5());
    let cards = desktops
        .iter()
        .zip(&layout.cards)
        .enumerate()
        .map(|(index, (desktop, rect))| {
            let mut rect = *rect;
            rect.loc -= origin;
            let (at, scale) = super::layout::fit(output, rect);
            Card {
                rect,
                name: desktop.name.clone(),
                detail: windows_detail(desktop.windows.len(), desktop.current),
                current: desktop.current,
                focused: state.focus == Some(super::Focus::Desktop(index)),
                target: state.target == Some(index),
                hovered: state.hover == Some(super::input::Hit::Desktop(index)),
                renaming: state
                    .renaming
                    .as_ref()
                    .filter(|r| r.desktop == index)
                    .map(|r| r.text.clone()),
                marks: marks(&desktop.windows, at, scale, slot),
            }
        })
        .collect();
    Strip {
        size: (layout.strip.size.w, layout.strip.size.h),
        // Outside Kora workspaces there is no name to give.
        title: workspace.map_or_else(|| crate::fl!("overview-title"), |w| w.name.clone()),
        mark: workspace.cloned(),
        hint: match state.selected_title.as_deref() {
            Some(title) => crate::fl!("overview-move-hint", title = title),
            None => crate::fl!("overview-hint"),
        },
        cards,
        close_hovered: state.hover == Some(super::input::Hit::Close),
    }
}

/// "Current · 2 windows", or "2 windows".
pub fn windows_detail(count: usize, current: bool) -> String {
    let count = count as u64;
    let windows =
        crate::dbus::notifications::plain(crate::fl!("move-desktop-windows", count = count));
    if current {
        crate::dbus::notifications::plain(crate::fl!("overview-current", windows = windows))
    } else {
        windows
    }
}

/// App marks `slot` wide on a desktop drawn at `at`, shrunk by `scale`: one per
/// window, unless a window above it covers its middle.
pub fn marks(
    windows: &[(Rect, Badge)],
    at: Point<f64, Logical>,
    scale: f64,
    slot: f64,
) -> Vec<(Rect, Badge)> {
    let mut out = Vec::new();
    for (i, (place, badge)) in windows.iter().enumerate() {
        let middle = Point::from((
            place.loc.x + place.size.w / 2.0,
            place.loc.y + place.size.h / 2.0,
        ));
        if windows[..i].iter().any(|(above, _)| above.contains(middle)) {
            continue;
        }
        let size = slot.min(place.size.w * scale).min(place.size.h * scale);
        if size < 4.0 {
            continue;
        }
        out.push((
            Rect::new(
                (
                    at.x + middle.x * scale - size / 2.0,
                    at.y + middle.y * scale - size / 2.0,
                )
                    .into(),
                (size, size).into(),
            ),
            badge.clone(),
        ));
    }
    out
}

/// What the grid shows: each window's caption, or the note on an empty desktop.
pub fn grid(
    layout: &Layout,
    output: smithay::utils::Size<f64, Logical>,
    current: &DesktopInfo,
    state: &super::Interaction,
) -> Grid {
    Grid {
        size: (output.w, output.h),
        area: layout.area,
        captions: current
            .windows
            .iter()
            .zip(&layout.windows)
            .enumerate()
            .map(|(index, ((_, badge), place))| Caption {
                frame: place.frame,
                band: place.caption,
                badge: badge.clone(),
                selected: state.focus == Some(super::Focus::Window(index)),
                hovered: state.hover == Some(super::input::Hit::Window(index)),
            })
            .collect(),
        empty: current.windows.is_empty().then(|| current.name.clone()),
    }
}

#[cfg(test)]
mod tests;
