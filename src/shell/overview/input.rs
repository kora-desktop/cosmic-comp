// SPDX-License-Identifier: GPL-3.0-only

//! Pointer and keyboard in the overview. What is under the pointer comes from
//! the same layout the renderer draws, so the two cannot disagree.

use smithay::{
    input::{
        Seat,
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus as GrabFocus,
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, GrabStartData, MotionEvent, PointerGrab,
            PointerInnerHandle, RelativeMotionEvent,
        },
    },
    output::Output,
    utils::{Logical, Point, Serial, Size},
};
use xkbcommon::xkb::Keysym;

use super::{
    Focus, Interaction,
    layout::{self, Layout, Metrics, Rect},
};
use crate::{
    backend::render::cursor::CursorState,
    shell::{
        SeatExt, Shell, WorkspaceDelta, Workspaces,
        focus::target::PointerFocusTarget,
        grabs::{self, MenuKey},
    },
    state::State,
    utils::prelude::*,
};

/// How far a press may wander and still be a click.
const CLICK_SLOP: f64 = 6.0;

/// What is at a point of the overview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The strip's close mark.
    Close,
    Desktop(usize),
    Window(usize),
    /// The strip's glass around the cards.
    Strip,
    /// Nothing: the dimmed desktop.
    Empty,
}

/// The close mark's square, at the right end of the strip's header band.
pub fn close_rect(layout: &Layout, m: &Metrics) -> Rect {
    let band = m.header;
    Rect::new(
        (
            layout.strip.loc.x + layout.strip.size.w - band,
            layout.strip.loc.y,
        )
            .into(),
        (band, band).into(),
    )
}

/// What is under `p`, in output-local logical coordinates.
pub fn hit(layout: &Layout, m: &Metrics, p: Point<f64, Logical>) -> Hit {
    if close_rect(layout, m).contains(p) {
        return Hit::Close;
    }
    // A card's target takes in its name and count under the picture.
    let with_footer = |card: &Rect| {
        let mut r = *card;
        r.size.h += m.footer;
        r
    };
    if let Some(i) = layout.cards.iter().position(|c| with_footer(c).contains(p)) {
        return Hit::Desktop(i);
    }
    if layout.strip.contains(p) {
        return Hit::Strip;
    }
    match layout.windows.iter().position(|w| w.frame.contains(p)) {
        Some(i) => Hit::Window(i),
        None => Hit::Empty,
    }
}

/// A key the overview acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Key {
    Close,
    Left,
    Right,
    Up,
    Down,
    Next,
    Previous,
    Activate,
    /// Space: acts, or types a space into a name.
    Space,
    /// F2: rename the focused desktop.
    Rename,
    /// The Menu key or Shift+F10.
    Menu,
    Backspace,
    Type(char),
}

impl Key {
    pub fn from_sym(sym: Keysym, shift: bool) -> Option<Self> {
        Some(match sym {
            Keysym::Escape => Key::Close,
            Keysym::Left | Keysym::KP_Left => Key::Left,
            Keysym::Right | Keysym::KP_Right => Key::Right,
            Keysym::Up | Keysym::KP_Up => Key::Up,
            Keysym::Down | Keysym::KP_Down => Key::Down,
            Keysym::ISO_Left_Tab => Key::Previous,
            Keysym::Tab if shift => Key::Previous,
            Keysym::Tab => Key::Next,
            Keysym::Return | Keysym::KP_Enter => Key::Activate,
            Keysym::space => Key::Space,
            Keysym::F2 => Key::Rename,
            Keysym::Menu => Key::Menu,
            Keysym::F10 if shift => Key::Menu,
            Keysym::BackSpace => Key::Backspace,
            _ => match sym.key_char().filter(|c| !c.is_control()) {
                Some(c) => Key::Type(c),
                None => return None,
            },
        })
    }
}

/// What a key does while one of the overview's menus is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuMove {
    Key(MenuKey),
    /// Escape: back out of a fly-out, else close the menu, keeping the card's focus.
    Back,
    Close,
    Nothing,
}

impl MenuMove {
    pub fn of(key: &Key) -> Self {
        match key {
            Key::Up | Key::Previous => MenuMove::Key(MenuKey::Step(false)),
            Key::Down | Key::Next => MenuMove::Key(MenuKey::Step(true)),
            Key::Right => MenuMove::Key(MenuKey::Open),
            Key::Left => MenuMove::Key(MenuKey::Back),
            Key::Activate | Key::Space => MenuMove::Key(MenuKey::Press),
            Key::Close => MenuMove::Back,
            Key::Menu => MenuMove::Close,
            Key::Rename | Key::Backspace | Key::Type(_) => MenuMove::Nothing,
        }
    }
}

/// What a key or click asks of the shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Close,
    ShowDesktop(usize),
    /// Focus the window and close, so it lands where it was.
    ActivateWindow(usize),
    /// Name the desktop; empty gives it its number back.
    Rename(usize, String),
    /// Open the menu of what has focus, or the strip's when nothing has.
    Menu(Option<Focus>),
}

/// The places keys move between.
#[derive(Debug, Clone, Copy)]
pub struct Nav<'a> {
    pub desktops: usize,
    pub current: usize,
    pub frames: &'a [Rect],
    /// Each desktop's own name, empty when it has none.
    pub names: &'a [String],
}

fn middle(r: &Rect) -> Point<f64, Logical> {
    (r.loc.x + r.size.w / 2.0, r.loc.y + r.size.h / 2.0).into()
}

/// The nearest frame from `from` going `(dx, dy)`, preferring ones straight ahead.
fn nearest(frames: &[Rect], from: usize, dx: f64, dy: f64) -> Option<usize> {
    let at = middle(&frames[from]);
    frames
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != from)
        .filter_map(|(i, r)| {
            let m = middle(r);
            let (ahead, aside) = if dx != 0.0 {
                ((m.x - at.x) * dx, (m.y - at.y).abs())
            } else {
                ((m.y - at.y) * dy, (m.x - at.x).abs())
            };
            (ahead > 1.0).then_some((i, ahead + aside * 2.0))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

impl Interaction {
    /// Moves focus or acts for `key`.
    pub fn key(&mut self, key: &Key, nav: Nav<'_>) -> Outcome {
        if let Some(rename) = self.renaming.as_mut() {
            match key {
                Key::Type(c) => rename.text.push(*c),
                Key::Space => rename.text.push(' '),
                Key::Backspace => {
                    rename.text.pop();
                }
                Key::Activate => {
                    let rename = self.renaming.take().unwrap();
                    return Outcome::Rename(rename.desktop, rename.text);
                }
                Key::Close => self.renaming = None,
                _ => {}
            }
            return Outcome::Nothing;
        }
        let key = match key {
            Key::Space => &Key::Activate,
            Key::Type(_) | Key::Backspace => return Outcome::Nothing,
            Key::Menu => return Outcome::Menu(self.focus),
            Key::Rename => {
                if let Some(Focus::Desktop(i)) = self.focus {
                    self.renaming = Some(super::Rename {
                        desktop: i,
                        text: nav.names.get(i).cloned().unwrap_or_default(),
                    });
                }
                return Outcome::Nothing;
            }
            key => key,
        };
        let windows = nav.frames.len();
        let first = if windows > 0 {
            Focus::Window(0)
        } else {
            Focus::Desktop(nav.current)
        };
        let step = |focus: Focus, forward: bool| {
            let index = match focus {
                Focus::Desktop(i) => i,
                Focus::Window(i) => nav.desktops + i,
            };
            let count = nav.desktops + windows;
            let next = if forward {
                (index + 1) % count
            } else {
                (index + count - 1) % count
            };
            if next < nav.desktops {
                Focus::Desktop(next)
            } else {
                Focus::Window(next - nav.desktops)
            }
        };
        let focus = match (key, self.focus) {
            (Key::Close, _) => return Outcome::Close,
            (Key::Activate, Some(Focus::Desktop(i))) => return Outcome::ShowDesktop(i),
            (Key::Activate, Some(Focus::Window(i))) => return Outcome::ActivateWindow(i),
            (Key::Activate, None) => return Outcome::Nothing,
            (_, None) => first,
            (Key::Next, Some(f)) => step(f, true),
            (Key::Previous, Some(f)) => step(f, false),
            (Key::Left, Some(Focus::Desktop(i))) => Focus::Desktop(i.saturating_sub(1)),
            (Key::Right, Some(Focus::Desktop(i))) => {
                Focus::Desktop((i + 1).min(nav.desktops.saturating_sub(1)))
            }
            (Key::Down, Some(Focus::Desktop(i))) if windows == 0 => Focus::Desktop(i),
            (Key::Down, Some(Focus::Desktop(_))) => Focus::Window(0),
            (Key::Up, Some(Focus::Desktop(i))) => Focus::Desktop(i),
            (direction, Some(Focus::Window(i))) => {
                let (dx, dy) = match direction {
                    Key::Left => (-1.0, 0.0),
                    Key::Right => (1.0, 0.0),
                    Key::Up => (0.0, -1.0),
                    _ => (0.0, 1.0),
                };
                match nearest(nav.frames, i, dx, dy) {
                    Some(j) => Focus::Window(j),
                    None if *direction == Key::Up => Focus::Desktop(nav.current),
                    None => Focus::Window(i),
                }
            }
            // Keys handled before this match.
            (_, Some(f)) => f,
        };
        self.focus = Some(focus);
        Outcome::Nothing
    }
}

/// A window being pressed or dragged.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Drag {
    pub window: usize,
    pub from: Point<f64, Logical>,
    pub at: Point<f64, Logical>,
    pub moved: bool,
}

impl Drag {
    /// Follows the pointer; past the slop it is a drag, not a click.
    pub fn moved_to(&mut self, at: Point<f64, Logical>) {
        self.at = at;
        let d = at - self.from;
        self.moved |= d.x.hypot(d.y) > CLICK_SLOP;
    }
}

/// One output's overview as input sees it.
pub struct Scene {
    pub layout: Layout,
    pub metrics: Metrics,
    pub desktops: Vec<crate::wayland::protocols::workspace::WorkspaceHandle>,
    pub current: usize,
    pub windows: Vec<super::shown::Shown>,
    pub names: Vec<String>,
}

impl Scene {
    pub fn of(shell: &Shell, output: &Output) -> Option<Self> {
        let metrics = Metrics::from_theme(&**shell.theme());
        Self::in_realm(shell.workspaces(), output, metrics)
    }

    /// Each output keeps its own desktops and its own one on screen.
    fn in_realm(workspaces: &Workspaces, output: &Output, metrics: Metrics) -> Option<Self> {
        let spaces: Vec<_> = workspaces.spaces_for_output(output).collect();
        let (_, active) = workspaces.active(output)?;
        let current = spaces.iter().position(|s| s.handle == active.handle)?;
        let placed = super::shown::in_grid(output, active);
        let sizes: Vec<Size<f64, Logical>> = placed
            .iter()
            .map(|(_, g)| g.size.as_logical().to_f64())
            .collect();
        let size = output.geometry().size.as_logical().to_f64();
        Some(Self {
            layout: layout::layout(size, spaces.len(), &sizes, &metrics),
            metrics,
            desktops: spaces.iter().map(|s| s.handle).collect(),
            current,
            windows: placed.into_iter().map(|(m, _)| m).collect(),
            names: spaces
                .iter()
                .map(|s| s.name.clone().unwrap_or_default())
                .collect(),
        })
    }

    pub fn nav(&self) -> (usize, usize, Vec<Rect>) {
        (
            self.desktops.len(),
            self.current,
            self.layout.windows.iter().map(|p| p.frame).collect(),
        )
    }
}

fn local(output: &Output, location: Point<f64, Logical>) -> Point<f64, Logical> {
    location.as_global().to_local(output).as_logical()
}

/// What the pointer lights over the overview: a window, a desktop or the close mark,
/// which it acts on when pressed, and nothing over the glass or the dim.
pub fn hovered(hit: Hit) -> Option<Hit> {
    match hit {
        Hit::Close | Hit::Desktop(_) | Hit::Window(_) => Some(hit),
        Hit::Strip | Hit::Empty => None,
    }
}

/// The hand over what `hover` lights, else the default arrow.
pub fn show_cursor(seat: &Seat<State>, hover: Option<Hit>) {
    let icon = hover.map(|_| CursorIcon::Pointer);
    if let Some(cursor) = seat.user_data().get::<CursorState>() {
        let mut cursor = cursor.lock().unwrap();
        match icon {
            Some(icon) => cursor.set_shape(icon),
            None => cursor.unset_shape(),
        }
    }
    seat.set_cursor_image_status(
        icon.map_or_else(CursorImageStatus::default_named, CursorImageStatus::Named),
    );
}

impl State {
    /// A key while the overview shows on the seat's output; `false` lets it through.
    pub fn overview_key(&mut self, seat: &Seat<State>, key: &Key) -> bool {
        let output = seat.active_output();
        if !super::is_shown(&output) {
            return false;
        }
        if grabs::halo_menu_open(seat) {
            match MenuMove::of(key) {
                MenuMove::Key(key) => {
                    grabs::halo_menu_key(seat, key, self);
                }
                MenuMove::Back if grabs::close_halo_flyout(seat) => {}
                MenuMove::Back | MenuMove::Close => grabs::close_halo_menu(seat, self),
                MenuMove::Nothing => {}
            }
            self.backend.schedule_render(&output);
            return true;
        }
        let Some(scene) = Scene::of(&self.common.shell.read(), &output) else {
            return false;
        };
        let (desktops, current, frames) = scene.nav();
        let outcome = super::with(&output, |o| {
            o.interaction.key(
                key,
                Nav {
                    desktops,
                    current,
                    frames: &frames,
                    names: &scene.names,
                },
            )
        });
        self.overview_apply(seat, &output, &scene, outcome);
        self.backend.schedule_render(&output);
        true
    }

    pub(super) fn overview_apply(
        &mut self,
        seat: &Seat<State>,
        output: &Output,
        scene: &Scene,
        outcome: Outcome,
    ) {
        match outcome {
            Outcome::Nothing => {}
            Outcome::Close => self.toggle_overview(),
            Outcome::ShowDesktop(i) => {
                let _ = self.common.shell.write().activate(
                    output,
                    i,
                    WorkspaceDelta::new_shortcut(),
                    &mut self.common.workspace_state.update(),
                );
                super::with(output, |o| {
                    if matches!(o.interaction.focus, Some(Focus::Window(_))) {
                        o.interaction.focus = Some(Focus::Desktop(i));
                    }
                });
            }
            Outcome::ActivateWindow(i) => {
                if let Some(window) = scene.windows.get(i) {
                    let target = window.focus_target();
                    Shell::set_focus(self, Some(&target), seat, None, false);
                }
                self.toggle_overview();
            }
            Outcome::Rename(i, name) => {
                if let Some(handle) = scene.desktops.get(i) {
                    self.rename_desktop(handle, &name);
                }
            }
            Outcome::Menu(focus) => {
                let target = match focus {
                    Some(Focus::Desktop(i)) => super::menu::Target::Desktop(i),
                    Some(Focus::Window(i)) => super::menu::Target::Window(i),
                    None => super::menu::Target::Header,
                };
                let at = super::menu::anchor(scene, target);
                self.overview_menu(seat, output, scene, target, at, None);
            }
        }
    }

    /// Follows the pointer over the overview on the seat's output: lights what it is
    /// over and shows the hand there. Grabs (a drag, a menu) keep their own cursor.
    pub fn overview_hover(&mut self, seat: &Seat<State>) {
        let output = seat.active_output();
        let pointer = seat.get_pointer().unwrap();
        if pointer.is_grabbed() || !super::is_shown(&output) {
            return;
        }
        let at = local(&output, pointer.current_location());
        let hover = Scene::of(&self.common.shell.read(), &output)
            .and_then(|scene| hovered(hit(&scene.layout, &scene.metrics, at)));
        let changed = super::with(&output, |o| {
            std::mem::replace(&mut o.interaction.hover, hover) != hover
        });
        if changed {
            show_cursor(seat, hover);
            self.backend.schedule_render(&output);
        }
    }

    /// A pointer press while the overview shows on the seat's output; `false` lets it through.
    pub fn overview_press(&mut self, seat: &Seat<State>, button: u32, serial: Serial) -> bool {
        let output = seat.active_output();
        if !super::is_shown(&output) {
            return false;
        }
        let pointer = seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }
        let Some(scene) = Scene::of(&self.common.shell.read(), &output) else {
            return false;
        };
        let at = local(&output, pointer.current_location());
        // A press anywhere ends a rename, keeping what was typed.
        if let Some(rename) = super::with(&output, |o| o.interaction.renaming.take()) {
            self.overview_apply(
                seat,
                &output,
                &scene,
                Outcome::Rename(rename.desktop, rename.text),
            );
        }
        // Only the primary button acts, and the secondary opens menus; the
        // others are kept from the apps underneath.
        const BTN_LEFT: u32 = 0x110;
        const BTN_RIGHT: u32 = 0x111;
        if button == BTN_RIGHT {
            let target = match hit(&scene.layout, &scene.metrics, at) {
                Hit::Desktop(i) => Some(super::menu::Target::Desktop(i)),
                Hit::Window(i) => Some(super::menu::Target::Window(i)),
                Hit::Strip | Hit::Close => Some(super::menu::Target::Header),
                Hit::Empty => None,
            };
            if let Some(target) = target {
                self.overview_menu(seat, &output, &scene, target, at, Some((button, serial)));
            }
            return true;
        }
        if button != BTN_LEFT {
            return true;
        }
        match hit(&scene.layout, &scene.metrics, at) {
            Hit::Close | Hit::Empty => self.toggle_overview(),
            Hit::Strip => {}
            Hit::Desktop(i) => self.overview_apply(seat, &output, &scene, Outcome::ShowDesktop(i)),
            Hit::Window(i) => {
                super::with(&output, |o| {
                    o.interaction.drag = Some(Drag {
                        window: i,
                        from: at,
                        at,
                        moved: false,
                    });
                });
                let grab = OverviewGrab {
                    start: GrabStartData {
                        focus: None,
                        button,
                        location: pointer.current_location(),
                    },
                    output: output.clone(),
                };
                pointer.set_grab(self, grab, serial, GrabFocus::Clear);
            }
        }
        self.backend.schedule_render(&output);
        true
    }

    /// Ends a window press: a click activates it, a drop onto another desktop moves it there.
    fn overview_release(&mut self, output: &Output) {
        let Some(drag) = super::with(output, |o| {
            o.interaction.target = None;
            o.interaction.drag.take()
        }) else {
            return;
        };
        let Some(scene) = Scene::of(&self.common.shell.read(), output) else {
            return;
        };
        let seat = self.common.shell.read().seats.last_active().clone();
        if !drag.moved {
            self.overview_apply(&seat, output, &scene, Outcome::ActivateWindow(drag.window));
            return;
        }
        let Hit::Desktop(to) = hit(&scene.layout, &scene.metrics, drag.at) else {
            self.backend.schedule_render(output);
            return;
        };
        if let (Some(window), true) = (scene.windows.get(drag.window), to != scene.current) {
            let from = scene.desktops[scene.current];
            let to = scene.desktops[to];
            super::menu::move_window(self, window, from, to);
        }
        self.backend.schedule_render(output);
    }
}

/// Holds the pointer from a press on a window until its release.
pub struct OverviewGrab {
    start: GrabStartData<State>,
    output: Output,
}

impl PointerGrab<State> for OverviewGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);
        let at = local(&self.output, event.location);
        let target =
            Scene::of(&data.common.shell.read(), &self.output).and_then(|scene| {
                match hit(&scene.layout, &scene.metrics, at) {
                    Hit::Desktop(i) if i != scene.current => Some(i),
                    _ => None,
                }
            });
        super::with(&self.output, |o| {
            if let Some(drag) = o.interaction.drag.as_mut() {
                drag.moved_to(at);
                o.interaction.target = target.filter(|_| drag.moved);
            }
        });
        data.backend.schedule_render(&self.output);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(PointerFocusTarget, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, None, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() || event.button == self.start.button {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details)
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data)
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event)
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event)
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event)
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event)
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event)
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event)
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event)
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event)
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start
    }

    fn unset(&mut self, data: &mut State) {
        let output = self.output.clone();
        // The shell is locked around grab callbacks; act once they return.
        data.common
            .event_loop_handle
            .insert_idle(move |state| state.overview_release(&output));
    }
}

#[cfg(test)]
mod tests;
