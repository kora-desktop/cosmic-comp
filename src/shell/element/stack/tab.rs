use iced_core::{
    Background, Border, Color, Length, Point, Rectangle, Renderer as _, Shell, Size, Vector, event,
    image::{self, Renderer as ImageRenderer},
    layout::{Layout, Limits, Node},
    mouse, overlay, renderer,
    svg::{self, Renderer as SvgRenderer},
    text::{LineHeight, Paragraph, Renderer as TextRenderer, Shaping},
    widget::{Id, Operation, Widget, tree::Tree},
};
use iced_widget::scrollable::AbsoluteOffset;

use icetron_p::{
    icetron_themes::{TextRole, TextStyle},
    prelude::TextStyleExt,
};

use crate::comp_theme::CompTheme;
use crate::shell::element::header_bar::{AppIcon, BACKGROUND_TITLE_WEIGHT, FRONT_TITLE_WEIGHT};
use crate::utils::iced::CompElement;

pub trait TabMessage: Clone {
    fn activate(idx: usize) -> Self;

    fn scroll_further() -> Self;
    fn scroll_back() -> Self;
    fn populate_scroll(&mut self, current_offset: AbsoluteOffset) -> Option<AbsoluteOffset>;
    fn scrolled() -> Self;
}

/// Internal height of the tab content area (text + icon).
/// This is used for min-height calculations of individual tabs.
const TAB_CONTENT_HEIGHT: f32 = 28.0;

pub const MIN_ACTIVE_TAB_WIDTH: i32 = 140;
const MIN_TAB_WIDTH: i32 = 38;
const ICON_SIZE: f32 = 16.0;
const CLOSE_ICON_SIZE: f32 = 12.0;
const H_PADDING: f32 = 8.0;
const ICON_GAP: f32 = 6.0;
const CLOSE_BREAKPOINT: f32 = 125.0;
const TEXT_BREAKPOINT: f32 = 44.0;

/// Style configuration for a tab, pre-computed from theme tokens.
// MERGE: upstream's blur PR added frosted-window alpha to its libcosmic
// `TabRuleTheme`/`TabBackgroundTheme` styles. Not ported: this fork draws tabs manually
// from `CompTheme` and no longer has those cosmic theme wrappers.
#[derive(Clone, Copy)]
pub(super) struct TabStyle {
    pub background: Option<Color>,
    pub text_color: Color,
    /// The strength of what is not text, such as the app's icon.
    pub rest: f32,
    pub radius: f32,
    pub title: TextStyle,
}

impl TabStyle {
    pub fn active(theme: &CompTheme) -> Self {
        TabStyle {
            background: Some(theme.surface_color()),
            text_color: theme.on_bg_color(),
            rest: 1.0,
            radius: theme.radius_s()[0],
            title: title_style(theme, FRONT_TITLE_WEIGHT),
        }
    }

    pub fn inactive(theme: &CompTheme) -> Self {
        TabStyle {
            background: None,
            text_color: theme.on_surface_color(),
            rest: 1.0,
            radius: theme.radius_s()[0],
            title: title_style(theme, BACKGROUND_TITLE_WEIGHT),
        }
    }

    /// The same tab while its stack is not in use, softened as a background window's header.
    fn behind(self, theme: &CompTheme) -> Self {
        TabStyle {
            text_color: theme.text_tertiary(),
            rest: theme.header_rest_opacity(false),
            title: title_style(theme, BACKGROUND_TITLE_WEIGHT),
            ..self
        }
    }
}

/// The type of a window's title in its header, so a tab reads the same.
fn title_style(theme: &CompTheme, weight: u16) -> TextStyle {
    let mut style = theme.text_styles().role(TextRole::Body);
    style.font_weight = weight;
    style
}

pub struct Tab<Message: TabMessage> {
    id: Id,
    icon: Option<AppIcon>,
    title: String,
    close_message: Option<Message>,
    press_message: Option<Message>,
    right_click_message: Option<Message>,
    active: bool,
}

impl<Message: TabMessage + 'static> Tab<Message> {
    pub fn new(title: impl Into<String>, icon: Option<AppIcon>, id: Id) -> Self {
        Tab {
            id,
            icon,
            title: title.into(),
            close_message: None,
            press_message: None,
            right_click_message: None,
            active: false,
        }
    }

    pub fn on_press(mut self, message: Message) -> Self {
        self.press_message = Some(message);
        self
    }

    pub fn on_right_click(mut self, message: Message) -> Self {
        self.right_click_message = Some(message);
        self
    }

    pub fn on_close(mut self, message: Message) -> Self {
        self.close_message = Some(message);
        self
    }

    pub(super) fn active(mut self) -> Self {
        self.active = true;
        self
    }

    pub(super) fn non_active(mut self) -> Self {
        self.active = false;
        self
    }

    /// Convert into the internal widget with pre-computed style.
    pub(super) fn internal(
        self,
        idx: usize,
        in_use: bool,
        theme: &CompTheme,
    ) -> TabInternal<Message> {
        let mut style = if self.active {
            TabStyle::active(theme)
        } else {
            TabStyle::inactive(theme)
        };
        if !in_use {
            style = style.behind(theme);
        }

        TabInternal {
            id: self.id,
            icon: self.icon.map(|icon| match icon {
                AppIcon::Svg { bytes, symbolic } => {
                    let mut mark = svg::Svg::new(svg::Handle::from_memory(bytes));
                    mark.color = symbolic.then_some(style.text_color);
                    if !symbolic {
                        mark.opacity = style.rest;
                    }
                    TabIcon::Vector(mark)
                }
                AppIcon::Image(handle) => {
                    TabIcon::Raster(image::Image::new(handle).opacity(style.rest))
                }
            }),
            title: self.title,
            idx,
            active: self.active,
            style,
            press_message: self.press_message,
            right_click_message: self.right_click_message,
            close_message: self.close_message,
        }
    }
}

/// An app's icon, ready to draw.
enum TabIcon {
    Vector(svg::Svg),
    Raster(image::Image),
}

/// Local widget state stored in the tree.
struct TabState {
    /// Pre-measured title paragraph.
    paragraph: <iced_tiny_skia::Renderer as TextRenderer>::Paragraph,
    /// Hash of the title and its type to detect changes.
    content_hash: u64,
    /// Close icon SVG handle.
    close_handle: iced_core::svg::Handle,
}

impl TabState {
    fn new(title: &str, style: &TextStyle) -> Self {
        let paragraph =
            <iced_tiny_skia::Renderer as TextRenderer>::Paragraph::with_text(iced_core::Text {
                content: title,
                size: iced_core::Pixels(style.font_size),
                bounds: Size::INFINITE,
                font: style.to_font(),
                align_x: iced_core::text::Alignment::Left,
                align_y: iced_core::alignment::Vertical::Center,
                shaping: Shaping::Advanced,
                line_height: LineHeight::Absolute(iced_core::Pixels(style.line_height)),
                wrapping: iced_core::text::Wrapping::None,
                letter_spacing: Some(style.letter_spacing),
                ellipsis: iced_core::text::Ellipsis::End,
                hint_factor: None,
            });

        let close_handle =
            iced_core::svg::Handle::from_memory(icetron_p::icetron_themes::icons::X.bytes);

        let content_hash = Self::compute_hash(title, style);

        TabState {
            paragraph,
            content_hash,
            close_handle,
        }
    }

    fn compute_hash(title: &str, style: &TextStyle) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        title.hash(&mut hasher);
        style.to_font().hash(&mut hasher);
        style.font_size.to_bits().hash(&mut hasher);
        hasher.finish()
    }
}

/// A single tab rendered as a manual-draw widget (like icetron's chip).
/// No child elements - draws background, icon, text, and close button directly.
pub(super) struct TabInternal<Message: TabMessage> {
    id: Id,
    icon: Option<TabIcon>,
    title: String,
    idx: usize,
    active: bool,
    style: TabStyle,
    press_message: Option<Message>,
    right_click_message: Option<Message>,
    close_message: Option<Message>,
}

impl<Message: TabMessage> TabInternal<Message> {
    /// The room a tab of this width leaves for its title, beside the icon and the close button.
    fn title_width(&self, width: f32) -> f32 {
        let icon = if self.icon.is_some() {
            ICON_SIZE + ICON_GAP
        } else {
            0.0
        };
        let close = if width >= CLOSE_BREAKPOINT && self.close_message.is_some() {
            CLOSE_ICON_SIZE + ICON_GAP
        } else {
            0.0
        };
        (width - H_PADDING * 2.0 - icon - close).max(0.0)
    }
}

impl<Message> Widget<Message, iced_core::Theme, iced_tiny_skia::Renderer> for TabInternal<Message>
where
    Message: TabMessage,
{
    fn id(&self) -> Option<Id> {
        Some(self.id.clone())
    }

    fn set_id(&mut self, id: Id) {
        self.id = id;
    }

    fn tag(&self) -> iced_core::widget::tree::Tag {
        iced_core::widget::tree::Tag::of::<TabState>()
    }

    fn state(&self) -> iced_core::widget::tree::State {
        iced_core::widget::tree::State::new(TabState::new(&self.title, &self.style.title))
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<TabState>();
        let hash = TabState::compute_hash(&self.title, &self.style.title);
        if state.content_hash != hash {
            *state = TabState::new(&self.title, &self.style.title);
        }
    }

    fn children(&self) -> Vec<Tree> {
        Vec::new()
    }

    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &iced_tiny_skia::Renderer,
        limits: &Limits,
    ) -> Node {
        let min_width = if self.active {
            MIN_ACTIVE_TAB_WIDTH as f32
        } else {
            MIN_TAB_WIDTH as f32
        };

        let size = limits.resolve(
            Length::Fill,
            Length::Fill,
            Size::new(min_width, TAB_CONTENT_HEIGHT),
        );

        let size = Size::new(
            size.width.max(min_width),
            size.height.max(TAB_CONTENT_HEIGHT),
        );
        let state = tree.state.downcast_mut::<TabState>();
        let room = Size::new(self.title_width(size.width), TAB_CONTENT_HEIGHT);
        if state.paragraph.bounds() != room {
            state.paragraph.resize(room);
        }

        Node::new(size)
    }

    fn update(
        &mut self,
        _tree: &mut Tree,
        event: &event::Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced_tiny_skia::Renderer,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        if !cursor.is_over(layout.bounds()) {
            return;
        }

        match event {
            event::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(message) = self.press_message.clone() {
                    shell.publish(message);
                    shell.capture_event();
                }
            }
            event::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) => {
                if let Some(message) = self.right_click_message.clone() {
                    shell.publish(message);
                    shell.capture_event();
                }
            }
            event::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                // Check if the click is on the close button area
                let bounds = layout.bounds();
                if bounds.width >= CLOSE_BREAKPOINT
                    && let Some(pos) = cursor.position()
                {
                    let close_x = bounds.x + bounds.width - H_PADDING - CLOSE_ICON_SIZE;
                    if pos.x >= close_x
                        && let Some(message) = self.close_message.clone()
                    {
                        shell.publish(message);
                        shell.capture_event();
                        return;
                    }
                }
                shell.publish(Message::activate(self.idx));
                shell.capture_event();
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        _tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &iced_tiny_skia::Renderer,
    ) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::default()
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced_tiny_skia::Renderer,
        _theme: &iced_core::Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        _viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        let state = tree.state.downcast_ref::<TabState>();

        // 1. Draw background (only for active tab)
        if let Some(bg_color) = self.style.background {
            // Inset the background slightly for visual breathing room
            let bg_bounds = Rectangle {
                x: bounds.x + 2.0,
                y: bounds.y + 4.0,
                width: bounds.width - 4.0,
                height: bounds.height - 8.0,
            };
            renderer.fill_quad(
                renderer::Quad {
                    bounds: bg_bounds,
                    border: Border {
                        radius: self.style.radius.into(),
                        width: 0.0,
                        color: Color::TRANSPARENT,
                        ..Default::default()
                    },
                    shadow: Default::default(),
                    snap: true,
                    border_only: false,
                },
                Background::Color(bg_color),
            );
        }

        // Calculate content area (inset by padding)
        let content_x = bounds.x + H_PADDING;
        let center_y = bounds.y + bounds.height / 2.0;

        // 2. Draw app icon (if wide enough and handle exists)
        let mut text_x = content_x;
        if bounds.width >= TEXT_BREAKPOINT
            && let Some(icon) = &self.icon
        {
            let icon_bounds = Rectangle {
                x: content_x,
                y: center_y - ICON_SIZE / 2.0,
                width: ICON_SIZE,
                height: ICON_SIZE,
            };
            match icon {
                TabIcon::Vector(mark) => renderer.draw_svg(mark.clone(), icon_bounds, bounds),
                TabIcon::Raster(mark) => renderer.draw_image(mark.clone(), icon_bounds, bounds),
            }
            text_x = content_x + ICON_SIZE + ICON_GAP;
        }

        // 3. Draw title text (if wide enough)
        if bounds.width >= TEXT_BREAKPOINT {
            let text_max_width = self.title_width(bounds.width);

            if text_max_width > 0.0 {
                let text_bounds = state.paragraph.min_bounds();
                let text_y = center_y - text_bounds.height / 2.0;

                // Clip to available width
                let clip_rect = Rectangle {
                    x: text_x,
                    y: bounds.y,
                    width: text_max_width,
                    height: bounds.height,
                };

                renderer.with_layer(clip_rect, |renderer| {
                    renderer.fill_paragraph(
                        &state.paragraph,
                        Point::new(text_x, text_y),
                        self.style.text_color,
                        clip_rect,
                    );
                });
            }
        }

        // 4. Draw close button icon (if wide enough)
        if bounds.width >= CLOSE_BREAKPOINT && self.close_message.is_some() {
            let close_x = bounds.x + bounds.width - H_PADDING - CLOSE_ICON_SIZE;
            let close_y = center_y - CLOSE_ICON_SIZE / 2.0;
            let close_color = self.style.text_color.scale_alpha(0.6);
            let close_bounds = Rectangle {
                x: close_x,
                y: close_y,
                width: CLOSE_ICON_SIZE,
                height: CLOSE_ICON_SIZE,
            };
            let mut close_svg = svg::Svg::new(state.close_handle.clone());
            close_svg.color = Some(close_color);
            SvgRenderer::draw_svg(renderer, close_svg, close_bounds, bounds);
        }
    }

    fn operate(
        &mut self,
        _tree: &mut Tree,
        _layout: Layout<'_>,
        _renderer: &iced_tiny_skia::Renderer,
        _operation: &mut dyn Operation,
    ) {
    }

    fn overlay<'b>(
        &'b mut self,
        _tree: &'b mut Tree,
        _layout: Layout<'b>,
        _renderer: &iced_tiny_skia::Renderer,
        _viewport: &Rectangle,
        _translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced_core::Theme, iced_tiny_skia::Renderer>> {
        None
    }
}

impl<Message: TabMessage + 'static> From<TabInternal<Message>> for CompElement<'_, Message> {
    fn from(tab: TabInternal<Message>) -> Self {
        Self::new(tab)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::element::stack::Message;

    #[test]
    fn a_tab_is_softer_while_its_stack_is_not_in_use() {
        let theme = CompTheme::default();
        let front = |in_use| {
            let tab = Tab::<Message>::new("Notes", None, Id::unique()).active();
            tab.internal(0, in_use, &theme).style
        };
        assert_eq!(front(true).text_color, theme.on_bg_color());
        assert_eq!(front(true).rest, 1.0);
        assert_eq!(front(false).text_color, theme.text_tertiary());
        assert!(front(false).rest < 1.0);
        assert_eq!(front(false).background, front(true).background);
    }

    #[test]
    fn a_name_that_does_not_fit_its_tab_is_cut() {
        let theme = CompTheme::default();
        let renderer = iced_tiny_skia::Renderer::new(iced_core::Font::DEFAULT, 16.0.into());
        let title = "Notes for the whole team, second draft with every comment";
        let mut tab = Tab::<Message>::new(title, None, Id::unique()).internal(0, true, &theme);
        let mut tree = Tree::new(&tab as &dyn Widget<Message, _, _>);
        for (width, cut) in [(1000.0, false), (150.0, true), (1000.0, false)] {
            let size = Size::new(width, 40.0);
            tab.layout(&mut tree, &renderer, &Limits::new(size, size));
            let state = tree.state.downcast_ref::<TabState>();
            assert_eq!(state.paragraph.is_truncated(), cut, "a tab {width} wide");
            assert!(state.paragraph.min_bounds().width <= tab.title_width(width));
        }
    }
}
