// SPDX-License-Identifier: GPL-3.0-only

//! The desktop overview, drawn by the compositor itself: the current
//! workspace's desktops in a strip, and the current desktop's windows in a grid
//! under it, pictured from their own buffers with no copies. Opening moves each
//! window from where it is to its place in the grid; closing moves it back.
//!
//! Its state lives on each output, so drawing and input read it without the
//! shell's lock. While it shows, the output counts as having the overview open
//! (`quirks::workspace_overview_is_open`), which hides the windows themselves.

pub mod chrome;
pub mod input;
pub mod layout;
pub mod menu;
pub mod shown;

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use smithay::{backend::renderer::element::Id, output::Output};

use crate::{state::State, utils::iced::IcedElement};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Closed,
    /// Running towards open from `from`, since `at`.
    Opening {
        from: f64,
        at: Instant,
    },
    Open,
    Closing {
        from: f64,
        at: Instant,
    },
}

/// Ids of the overview's own shapes, so the renderer damages only what changed.
#[derive(Debug)]
pub struct Shapes {
    pub dim: Id,
    pub strip: Id,
    cards: Vec<Id>,
}

impl Default for Shapes {
    fn default() -> Self {
        Self {
            dim: Id::new(),
            strip: Id::new(),
            cards: Vec::new(),
        }
    }
}

impl Shapes {
    pub fn card(&mut self, index: usize) -> Id {
        while self.cards.len() <= index {
            self.cards.push(Id::new());
        }
        self.cards[index].clone()
    }
}

/// What the keyboard stands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Desktop(usize),
    Window(usize),
}

/// A desktop's name being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rename {
    pub desktop: usize,
    pub text: String,
}

/// Where input has the overview: focus, a drop target, a rename.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Interaction {
    pub focus: Option<Focus>,
    /// The desktop a dragged window would land on.
    pub target: Option<usize>,
    pub renaming: Option<Rename>,
    /// The title of the window picked to move, for the strip's hint.
    pub selected_title: Option<String>,
    /// A window pressed in the grid, maybe being dragged.
    pub drag: Option<input::Drag>,
}

/// The strip's and the grid's chrome on one output.
#[derive(Debug, Clone)]
pub struct ChromeElements {
    pub strip: IcedElement<chrome::Chrome>,
    pub grid: IcedElement<chrome::Chrome>,
}

#[derive(Debug)]
pub struct Overview {
    phase: Phase,
    pub shapes: Shapes,
    pub interaction: Interaction,
    pub chrome: Option<ChromeElements>,
}

impl Default for Overview {
    fn default() -> Self {
        Self {
            phase: Phase::Closed,
            shapes: Shapes::default(),
            interaction: Interaction::default(),
            chrome: None,
        }
    }
}

impl Overview {
    /// How far open it is, 0 to 1, without the easing.
    fn value(&self, now: Instant, duration: Duration) -> f64 {
        let run = |at: Instant| {
            if duration.is_zero() {
                1.0
            } else {
                now.saturating_duration_since(at).as_secs_f64() / duration.as_secs_f64()
            }
        };
        match self.phase {
            Phase::Closed => 0.0,
            Phase::Open => 1.0,
            Phase::Opening { from, at } => (from + run(at)).min(1.0),
            Phase::Closing { from, at } => (from - run(at)).max(0.0),
        }
    }

    /// Opens, or turns a closing round from where it is.
    pub fn open(&mut self, now: Instant, duration: Duration) {
        if matches!(self.phase, Phase::Closed | Phase::Closing { .. }) {
            let from = self.value(now, duration);
            self.phase = Phase::Opening { from, at: now };
            self.settle(now, duration);
        }
    }

    /// Closes, or turns an opening round from where it is.
    pub fn close(&mut self, now: Instant, duration: Duration) {
        if matches!(self.phase, Phase::Open | Phase::Opening { .. }) {
            let from = self.value(now, duration);
            self.phase = Phase::Closing { from, at: now };
            self.settle(now, duration);
        }
    }

    /// Open or on its way there.
    pub fn is_opening(&self) -> bool {
        matches!(self.phase, Phase::Open | Phase::Opening { .. })
    }

    pub fn is_shown(&self) -> bool {
        self.phase != Phase::Closed
    }

    pub fn is_animating(&self) -> bool {
        matches!(self.phase, Phase::Opening { .. } | Phase::Closing { .. })
    }

    fn settle(&mut self, now: Instant, duration: Duration) {
        let value = self.value(now, duration);
        match self.phase {
            Phase::Opening { .. } if value >= 1.0 => self.phase = Phase::Open,
            Phase::Closing { .. } if value <= 0.0 => self.phase = Phase::Closed,
            _ => {}
        }
    }

    /// How far open it is at `now`, 0 to 1 and not eased; `None` once closed.
    pub fn progress(&mut self, now: Instant, duration: Duration) -> Option<f64> {
        self.settle(now, duration);
        self.is_shown().then(|| self.value(now, duration))
    }
}

impl ChromeElements {
    fn new(
        output: &Output,
        handle: smithay::reexports::calloop::LoopHandle<'static, State>,
        theme: crate::comp_theme::CompTheme,
    ) -> Self {
        use smithay::desktop::space::SpaceElement;
        let empty = || {
            chrome::Chrome::Grid(chrome::Grid {
                size: (1.0, 1.0),
                area: layout::Rect::default(),
                captions: Vec::new(),
                empty: None,
            })
        };
        let make = || {
            let element = IcedElement::new(empty(), (1, 1), handle.clone(), theme.clone());
            element.output_enter(output, element.bbox());
            element
        };
        Self {
            strip: make(),
            grid: make(),
        }
    }
}

/// Runs `f` on `output`'s overview.
pub fn with<T>(output: &Output, f: impl FnOnce(&mut Overview) -> T) -> T {
    let data = output.user_data();
    data.insert_if_missing_threadsafe(|| Mutex::new(Overview::default()));
    let mut overview = data.get::<Mutex<Overview>>().unwrap().lock().unwrap();
    f(&mut overview)
}

pub fn is_shown(output: &Output) -> bool {
    output
        .user_data()
        .get::<Mutex<Overview>>()
        .is_some_and(|o| o.lock().unwrap().is_shown())
}

/// Open or opening on `output`: its desktops off screen stay awake, since it
/// pictures their windows. Closing lets them rest while the pictures fade.
pub fn keeps_awake(output: &Output) -> bool {
    output
        .user_data()
        .get::<Mutex<Overview>>()
        .is_some_and(|o| o.lock().unwrap().is_opening())
}

pub fn is_animating(output: &Output) -> bool {
    output
        .user_data()
        .get::<Mutex<Overview>>()
        .is_some_and(|o| o.lock().unwrap().is_animating())
}

impl State {
    /// Opens the overview on the active output, or closes it wherever it shows.
    pub fn toggle_overview(&mut self) {
        let shell = self.common.shell.read();
        let theme = shell.theme();
        let duration = if theme.reduced_motion {
            Duration::ZERO
        } else {
            theme.motion.overview
        };
        let outputs: Vec<Output> = shell.outputs().cloned().collect();
        let active = shell.seats.last_active_checked().map(|seat| {
            use crate::shell::SeatExt;
            seat.active_output()
        });
        drop(shell);
        let now = Instant::now();
        if outputs.iter().any(|o| with(o, |s| s.is_opening())) {
            for output in &outputs {
                with(output, |s| s.close(now, duration));
            }
        } else if let Some(active) = &active {
            let theme = self.common.shell.read().theme().clone();
            let handle = self.common.event_loop_handle.clone();
            with(active, |s| {
                if s.chrome.is_none() {
                    s.chrome = Some(ChromeElements::new(active, handle, theme));
                }
                s.interaction = Interaction::default();
                s.open(now, duration);
            });
        }
        // Desktops off screen wake while it pictures them, and rest once it closes.
        self.common.shell.read().update_suspended();
        for output in &outputs {
            self.backend.schedule_render(output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RUN: Duration = Duration::from_millis(300);

    #[test]
    fn opens_over_its_duration_then_stays_open() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        assert_eq!(o.progress(t0, RUN), None);
        o.open(t0, RUN);
        assert_eq!(o.progress(t0, RUN), Some(0.0));
        let half = o.progress(t0 + RUN / 2, RUN).unwrap();
        assert!((half - 0.5).abs() < 1e-6);
        assert_eq!(o.progress(t0 + RUN, RUN), Some(1.0));
        assert!(!o.is_animating());
    }

    #[test]
    fn closing_mid_way_turns_back_from_where_it_is() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        o.open(t0, RUN);
        let turn = t0 + RUN * 2 / 3;
        o.close(turn, RUN);
        let at = o.progress(turn, RUN).unwrap();
        assert!((at - 2.0 / 3.0).abs() < 1e-6, "{at}");
        assert_eq!(o.progress(turn + RUN, RUN), None);
        assert!(!o.is_shown());
    }

    #[test]
    fn reduced_motion_cuts_straight_to_the_end() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        o.open(t0, Duration::ZERO);
        assert_eq!(o.progress(t0, Duration::ZERO), Some(1.0));
        o.close(t0, Duration::ZERO);
        assert_eq!(o.progress(t0, Duration::ZERO), None);
    }
}
