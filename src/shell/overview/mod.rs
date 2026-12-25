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

use smithay::{
    backend::renderer::element::Id, output::Output, reexports::wayland_server::backend::ObjectId,
};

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
    /// What the pointer is over, drawn lit, with the hand.
    pub hover: Option<input::Hit>,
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
    /// The length of the run under way.
    duration: Duration,
    pub shapes: Shapes,
    pub interaction: Interaction,
    pub chrome: Option<ChromeElements>,
    /// Windows in the order the overview first saw them, which keeps their grid places.
    pub seen: Vec<ObjectId>,
}

impl Default for Overview {
    fn default() -> Self {
        Self {
            phase: Phase::Closed,
            duration: Duration::ZERO,
            shapes: Shapes::default(),
            interaction: Interaction::default(),
            chrome: None,
            seen: Vec::new(),
        }
    }
}

impl Overview {
    /// How far open it is, 0 to 1, without the easing.
    fn value(&self, now: Instant) -> f64 {
        let run = |at: Instant| {
            if self.duration.is_zero() {
                1.0
            } else {
                now.saturating_duration_since(at).as_secs_f64() / self.duration.as_secs_f64()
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
            let from = self.value(now);
            self.phase = Phase::Opening { from, at: now };
            self.duration = duration;
            self.settle(now);
        }
    }

    /// Closes, or turns an opening round from where it is.
    pub fn close(&mut self, now: Instant, duration: Duration) {
        if matches!(self.phase, Phase::Open | Phase::Opening { .. }) {
            let from = self.value(now);
            self.phase = Phase::Closing { from, at: now };
            self.duration = duration;
            self.settle(now);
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

    /// Ends a run that has reached its end by `now`.
    pub fn settle(&mut self, now: Instant) {
        let value = self.value(now);
        match self.phase {
            Phase::Opening { .. } if value >= 1.0 => self.phase = Phase::Open,
            Phase::Closing { .. } if value <= 0.0 => self.phase = Phase::Closed,
            _ => {}
        }
    }

    /// How far open it is at `now`, 0 to 1 and not eased; `None` once closed.
    ///
    /// Drawing never ends a run: a frame that hid the windows because it showed
    /// must draw it, at rest where they are if the run is over.
    pub fn progress(&self, now: Instant) -> Option<f64> {
        self.is_shown().then(|| self.value(now))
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

/// Hands `theme` to the chrome kept for `output`, which also lays its text out again.
pub fn set_theme(output: &Output, theme: &crate::comp_theme::CompTheme) {
    let overview = output.user_data().get::<Mutex<Overview>>();
    let chrome = overview.and_then(|o| o.lock().unwrap().chrome.clone());
    if let Some(ChromeElements { strip, grid }) = chrome {
        strip.set_theme(theme.clone());
        grid.set_theme(theme.clone());
    }
}

/// Whether it shows at this instant: a run that has reached its end is over.
pub fn is_shown(output: &Output) -> bool {
    output
        .user_data()
        .get::<Mutex<Overview>>()
        .is_some_and(|o| {
            let mut o = o.lock().unwrap();
            o.settle(Instant::now());
            o.is_shown()
        })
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
        .is_some_and(|o| {
            let mut o = o.lock().unwrap();
            o.settle(Instant::now());
            o.is_animating()
        })
}

impl State {
    /// Takes the overview down at once, wherever it shows: the session locked.
    pub fn close_overview(&mut self) {
        let outputs: Vec<Output> = self.common.shell.read().outputs().cloned().collect();
        for output in outputs.iter().filter(|output| is_shown(output)) {
            with(output, |s| {
                s.interaction = Interaction::default();
                s.close(Instant::now(), Duration::ZERO);
            });
            self.backend.schedule_render(output);
        }
        self.common.shell.read().update_suspended();
    }

    /// Closes the overview if it shows, as its own way out does.
    pub fn leave_overview(&mut self) {
        let shown = (self.common.shell.read().outputs()).any(|o| with(o, |s| s.is_opening()));
        if shown {
            self.toggle_overview();
        }
    }

    /// Opens the overview on the active output, or closes it wherever it shows.
    pub fn toggle_overview(&mut self) {
        let shell = self.common.shell.read();
        if shell.session_lock.is_some() {
            return;
        }
        let theme = shell.theme();
        let duration = if theme.reduced_motion {
            Duration::ZERO
        } else {
            theme.motion.overview
        };
        let outputs: Vec<Output> = shell.outputs().cloned().collect();
        let seat = shell.seats.last_active_checked().cloned();
        let active = seat.as_ref().map(|seat| {
            use crate::shell::SeatExt;
            seat.active_output()
        });
        drop(shell);
        let now = Instant::now();
        let opened = !outputs.iter().any(|o| with(o, |s| s.is_opening()));
        if !opened {
            for output in &outputs {
                with(output, |s| {
                    s.interaction.hover = None;
                    s.close(now, duration);
                });
            }
        } else if let Some(active) = &active {
            let theme = self.common.shell.read().theme().clone();
            let handle = self.common.event_loop_handle.clone();
            with(active, |s| {
                if s.chrome.is_none() {
                    s.chrome = Some(ChromeElements::new(active, handle, theme));
                }
                s.interaction = Interaction::default();
                s.seen.clear();
                s.open(now, duration);
            });
        }
        // The arrow either way: the overview lights what the pointer moves onto, and
        // once it is gone what is under the pointer sets its own on the next move.
        if let Some(seat) = &seat {
            input::show_cursor(seat, None);
            if opened {
                self.overview_hover(seat);
            }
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

    fn output() -> Output {
        use smithay::output::{PhysicalProperties, Subpixel};
        Output::new(
            "overview-theme".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
                serial_number: "test".into(),
            },
        )
    }

    /// Its elements outlive a closing: reopened, they kept the theme and the fonts they had.
    #[test]
    fn a_new_theme_reaches_the_chrome_kept_for_the_next_opening() {
        let theme = |dark| {
            let pair = icetron_p::icetron_themes::dynamic::DEFAULT_THEME_PAIR;
            crate::comp_theme::CompTheme::new(std::sync::Arc::new(pair.load(dark)), dark)
        };
        let event_loop = smithay::reexports::calloop::EventLoop::<State>::try_new().unwrap();
        let output = output();
        set_theme(&output, &theme(true));
        let chrome = ChromeElements::new(&output, event_loop.handle(), theme(true));
        with(&output, |o| o.chrome = Some(chrome.clone()));
        set_theme(&output, &theme(false));
        for element in [&chrome.strip, &chrome.grid] {
            assert!(element.with_theme(|theme| !theme.is_dark));
        }
    }

    #[test]
    fn opens_over_its_duration_then_stays_open() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        assert_eq!(o.progress(t0), None);
        o.open(t0, RUN);
        assert_eq!(o.progress(t0), Some(0.0));
        let half = o.progress(t0 + RUN / 2).unwrap();
        assert!((half - 0.5).abs() < 1e-6);
        assert_eq!(o.progress(t0 + RUN), Some(1.0));
        o.settle(t0 + RUN);
        assert!(!o.is_animating());
    }

    #[test]
    fn closing_mid_way_turns_back_from_where_it_is() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        o.open(t0, RUN);
        let turn = t0 + RUN * 2 / 3;
        o.close(turn, RUN);
        let at = o.progress(turn).unwrap();
        assert!((at - 2.0 / 3.0).abs() < 1e-6, "{at}");
        o.settle(turn + RUN);
        assert_eq!(o.progress(turn + RUN), None);
        assert!(!o.is_shown());
    }

    /// The frame that hides the windows because the overview shows draws them
    /// itself, even when the run ends between the two: a blank frame was left on
    /// screen until something else drew.
    #[test]
    fn every_frame_that_hides_the_windows_draws_them() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        o.open(t0, Duration::ZERO);
        o.close(t0, RUN);
        for ms in (0..=320).step_by(20) {
            let checked = t0 + Duration::from_millis(ms);
            o.settle(checked);
            if o.is_shown() {
                let drawn = checked + Duration::from_millis(5);
                assert!(o.progress(drawn).is_some(), "nothing drawn at {ms} ms");
            }
        }
        assert!(!o.is_shown(), "closed once its run is over");
    }

    #[test]
    fn reduced_motion_cuts_straight_to_the_end() {
        let t0 = Instant::now();
        let mut o = Overview::default();
        o.open(t0, Duration::ZERO);
        assert_eq!(o.progress(t0), Some(1.0));
        o.close(t0, Duration::ZERO);
        assert_eq!(o.progress(t0), None);
    }
}
