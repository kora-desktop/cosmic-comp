// SPDX-License-Identifier: GPL-3.0-only

//! Keys pressed while a capture's picture is not on the clipboard yet.
//!
//! The capture overlay keeps the keyboard until a paste would find the new picture, and lets the
//! pointer through meanwhile. The keys pressed then are meant for the app under it, so they are
//! kept here and given to it, in order, once it has the keyboard and the new clipboard back. They
//! go to no other surface: when the focus ends up elsewhere they are dropped.
//!
//! Shortcuts act at once; only keys that would have gone to the overlay are kept.
//!
//! A capture of the whole screen has no overlay. There the keys are kept from the first paste on,
//! until something is copied; typing before it goes on as usual.
//!
//! A shortcut that opens a shell surface which takes the keyboard is the other way round: what is
//! typed in the app under it before that surface has the keyboard is meant for the surface. Any
//! other surface that gets the keyboard meanwhile hears its own keys at once, and no other.

use std::time::{Duration, Instant};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use cosmic_settings_config::shortcuts::action::System;
use smithay::{
    backend::input::{
        ButtonState, InputBackend, InputEvent, InputTime, KeyState, PointerButtonEvent,
        TabletToolTipEvent, TabletToolTipState,
    },
    desktop::{LayerSurface, find_popup_root_surface, layer_map_for_output},
    input::{
        Seat,
        keyboard::{KeyboardTarget, Keycode, ModifiersState},
    },
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::SERIAL_COUNTER,
    wayland::{
        compositor::{RectangleKind, RegionAttributes, SurfaceAttributes, with_states},
        input_method::InputMethodSeat,
        seat::WaylandFocus,
        shell::wlr_layer::KeyboardInteractivity,
    },
};
use tracing::{debug, info, warn};

use super::capture_hold::is_capture_layer;
use crate::{
    dbus::game_mode::is_game_window,
    shell::{SeatExt, focus::target::KeyboardFocusTarget},
    state::{ClientState, Common, State},
    wayland::protocols::kora_capture_exclusion::is_excluded,
};

/// The longest an overlay keeps the keys. Capture lets go by itself sooner; this is for one that hangs.
const LIMIT: Duration = Duration::from_secs(4);

/// How long after the pick an overlay may take to say it keeps the keys. A busy computer needs it.
const PICKED: Duration = Duration::from_millis(600);

/// How long to wait for an overlay that has not drawn anything since the pick: until it has seen
/// the pick end, a key given to it is lost.
const UNANSWERED: Duration = Duration::from_secs(2);

/// The first thing an overlay draws after the pick may be from before it, the second is not.
const ANSWER: u32 = 2;

/// How long after that answer an overlay may take to say it keeps the keys.
const ANSWERED: Duration = Duration::from_millis(100);

/// The same as `PICKED` after a later click on the overlay, which is most likely an edit it hears keys for.
const CLICKED: Duration = Duration::from_millis(250);

/// How long an input method has to take the keyboard in the app before it gets the keys.
const INPUT_METHOD: Duration = Duration::from_millis(100);

/// How long a kept paste waits for the compositor's own copy of a picture just copied.
const SETTLED: Duration = Duration::from_millis(250);

/// The longest keys wait for the surface a shortcut opens. Then they go to the app after all.
const OPENS: Duration = Duration::from_secs(2);

/// More key events than a person types within `LIMIT`; a program's flood is cut off here.
const MOST: usize = 512;

/// A key event as it was when it was kept.
#[derive(Debug, Clone, PartialEq)]
struct Key<T> {
    code: u32,
    state: KeyState,
    /// A paste chord, which is only good once something new was copied.
    pastes: bool,
    before: ModifiersState,
    after: ModifiersState,
    with: T,
}

#[derive(Debug)]
struct Keys<T> {
    kept: Vec<Key<T>>,
    /// Kept keys not let go of yet.
    down: Vec<u32>,
    /// Keys past `MOST`, not let go of yet.
    refused: Vec<u32>,
    /// How many had been kept when the last shortcut was pressed.
    shortcut: Option<usize>,
}

impl<T> Default for Keys<T> {
    fn default() -> Self {
        Self {
            kept: Vec::new(),
            down: Vec::new(),
            refused: Vec::new(),
            shortcut: None,
        }
    }
}

/// What the app gets, and the keys whose release must not reach it or any other.
#[derive(Debug, PartialEq)]
struct Given<T> {
    keys: Vec<Key<T>>,
    withheld: Vec<u32>,
}

impl<T> Keys<T> {
    /// Keeps `key`; `false` for the release of a key pressed before, which goes where that went.
    fn keep(&mut self, key: Key<T>) -> bool {
        let code = key.code;
        match key.state {
            KeyState::Pressed if self.kept.len() >= MOST => {
                self.refused.push(code);
                return true;
            }
            KeyState::Pressed => self.down.push(code),
            KeyState::Released => {
                if let Some(at) = self.refused.iter().position(|down| *down == code) {
                    self.refused.remove(at);
                    return true;
                }
                let Some(at) = self.down.iter().position(|down| *down == code) else {
                    return false;
                };
                self.down.remove(at);
            }
        }
        self.kept.push(key);
        true
    }

    fn pastes(&self) -> bool {
        self.kept.iter().any(|key| key.pastes)
    }

    /// The modifiers among the kept keys that are still held.
    fn modifiers_down(&self) -> Vec<u32> {
        let changes = |code: &&u32| {
            let mut presses = self.kept.iter().rev();
            let press = presses.find(|key| key.code == **code && key.state == KeyState::Pressed);
            press.is_some_and(|key| key.before != key.after)
        };
        self.down.iter().filter(changes).copied().collect()
    }

    /// What was pressed after the last shortcut, for the capture it opened.
    fn since_shortcut(self) -> (Self, Vec<u32>) {
        let mut kept = self.kept;
        let later = kept.split_off(self.shortcut.unwrap_or(kept.len()).min(kept.len()));
        let mut keys = Self::default();
        for key in later {
            keys.keep(key);
        }
        let mut withheld = self.refused;
        withheld.extend(self.down.into_iter().filter(|key| !keys.down.contains(key)));
        (keys, withheld)
    }

    /// Everything for the surface it was typed for, nothing for any other. With nothing new
    /// `copied` a paste would find what was there before, so those are left out.
    fn give(self, same: bool, copied: bool) -> Given<T> {
        let mut withheld = self.refused;
        if !same {
            withheld.extend(self.down);
            return Given {
                keys: Vec::new(),
                withheld,
            };
        }
        let mut pasting = Vec::new();
        let mut keys = self.kept;
        if !copied {
            keys.retain(|key| match key.state {
                KeyState::Pressed if key.pastes => {
                    pasting.push(key.code);
                    false
                }
                KeyState::Pressed => true,
                KeyState::Released => {
                    let paste = pasting.iter().position(|code| *code == key.code);
                    paste.map(|at| pasting.remove(at)).is_none()
                }
            });
        }
        withheld.extend(pasting);
        Given { keys, withheld }
    }
}

/// What a surface that has just been told the modifiers are `now` is sent.
#[derive(Debug, PartialEq)]
enum Step<T> {
    Modifiers(ModifiersState),
    /// The modifiers after it, when it changed them.
    Key(Key<T>, Option<ModifiersState>),
}

/// Each key with the modifiers it was pressed with, whatever is held by now, and those of `now`
/// at the end.
fn script<T>(keys: Vec<Key<T>>, now: ModifiersState) -> Vec<Step<T>> {
    let mut steps = Vec::with_capacity(keys.len() + 1);
    let mut sent = now;
    for key in keys {
        if key.before != sent {
            steps.push(Step::Modifiers(key.before));
        }
        sent = key.after;
        let changed = (key.after != key.before).then_some(key.after);
        steps.push(Step::Key(key, changed));
    }
    if sent != now {
        steps.push(Step::Modifiers(now));
    }
    steps
}

/// The surface that gets the keys.
#[derive(Debug, Clone, PartialEq)]
struct To {
    surface: WlSurface,
    x11: bool,
}

impl To {
    fn of(focus: &KeyboardFocusTarget) -> Option<Self> {
        // An open menu closes under the overlay, and its window gets the keyboard back.
        let surface = match focus {
            KeyboardFocusTarget::Popup(popup) => find_popup_root_surface(popup).ok()?,
            focus => WaylandFocus::wl_surface(focus)?.into_owned(),
        };
        Some(Self {
            surface,
            x11: focus.x11_surface().is_some(),
        })
    }
}

/// What had the keyboard when a capture overlay took it, and how much had been copied by then.
#[derive(Debug)]
pub struct Under {
    to: Option<To>,
    copies: u64,
    /// A pick has ended on the overlay since.
    picked: bool,
}

/// A whole screen's picture is being taken and is not copied yet.
#[derive(Debug, Clone, Copy)]
pub struct AwaitedCopy {
    /// How much had been copied when it was asked for.
    copies: u64,
    until: Instant,
}

impl AwaitedCopy {
    /// Whether a key pressed `now` must wait for the copy: only a paste would find the old one.
    fn holds(&self, pastes: bool, copies: u64, now: Instant) -> bool {
        pastes && copies == self.copies && now < self.until
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// A shortcut is opening the surface that the keys typed in the app meanwhile are for.
    Opening,
    /// The app has the keyboard, and pasted before the whole screen's picture was copied.
    Copying,
    /// The pick is over: the overlay is about to keep the keys, or goes on as before.
    Picked,
    /// The overlay keeps them.
    Held,
    /// The app has the keyboard back, and gets them next.
    Returned,
    /// As `Returned`, once the compositor's own copy of what was copied is on the clipboard.
    Settling,
}

impl Stage {
    /// Whether to wait for that copy: a browser drops a paste when the clipboard changes in it.
    fn settles(self, pastes: bool, being_kept: bool) -> bool {
        self == Stage::Returned && pastes && being_kept
    }
}

/// The end of a pick, whose overlay has not said yet who the keys are for.
#[derive(Debug, Clone, Copy)]
struct Pick {
    ended: Instant,
    /// The shortest and longest wait for the overlay.
    limit: Duration,
    longest: Duration,
    commits: u32,
    answered: Option<Instant>,
}

impl Pick {
    fn first(ended: Instant) -> Self {
        Self {
            ended,
            limit: PICKED,
            longest: UNANSWERED,
            commits: 0,
            answered: None,
        }
    }

    fn click(ended: Instant) -> Self {
        Self {
            limit: CLICKED,
            longest: CLICKED,
            ..Self::first(ended)
        }
    }

    /// The overlay drew something.
    fn committed(&mut self, now: Instant) {
        self.commits = self.commits.saturating_add(1);
        if self.commits == ANSWER {
            self.answered = Some(now);
        }
    }

    /// When the pick goes on and the keys are the overlay's.
    fn until(&self) -> Instant {
        let longest = self.ended + self.longest;
        self.answered.map_or(longest, |at| {
            (at + ANSWERED).max(self.ended + self.limit).min(longest)
        })
    }
}

/// Brings back the keymap of the device a key came from; `true` when that changed it.
type Keymap = Box<dyn FnOnce(&mut State) -> bool>;

pub struct KeyHold {
    seat: Seat<State>,
    to: Option<To>,
    /// How much had been copied when a capture began: a kept paste is for what it copies.
    copies: Option<u64>,
    keys: Keys<(Keymap, InputTime)>,
    stage: Stage,
    /// What the shortcut runs to open the surface. Run once more, it closes that again.
    opening: Option<String>,
    /// The pick it began with.
    pick: Option<Pick>,
    timer: Option<RegistrationToken>,
}

impl std::fmt::Debug for KeyHold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyHold")
            .field("stage", &self.stage)
            .field("kept", &self.keys.kept.len())
            .finish()
    }
}

/// A key event on its way to the surface with the keyboard.
pub struct Pressed {
    pub code: Keycode,
    pub state: KeyState,
    pub time: InputTime,
    pub pastes: bool,
    pub before: ModifiersState,
    pub after: ModifiersState,
    /// No shortcut took it.
    pub forwarded: bool,
}

/// Whether an input region lets everything through.
fn lets_everything_through(region: Option<&RegionAttributes>) -> bool {
    region.is_some_and(|region| {
        !region
            .rects
            .iter()
            .any(|(kind, rect)| matches!(kind, RectangleKind::Add) && !rect.is_empty())
    })
}

/// A capture overlay that leaves itself out of the picture, so it can stay up while it is taken.
fn is_overlay(layer: &LayerSurface) -> bool {
    is_capture_layer(layer) && with_states(layer.wl_surface(), is_excluded)
}

fn overlay(focus: Option<&KeyboardFocusTarget>) -> Option<&LayerSurface> {
    match focus {
        Some(KeyboardFocusTarget::LayerSurface(layer)) if is_overlay(layer) => Some(layer),
        _ => None,
    }
}

/// Whether `system` opens a shell surface that takes the keyboard.
pub fn opens_for_typing(system: &System) -> bool {
    matches!(
        system,
        System::AppLibrary | System::Launcher | System::Spotlight
    )
}

/// Whether `focus` is a shell surface that keeps the keyboard to itself.
fn holds_keyboard(focus: Option<&KeyboardFocusTarget>) -> bool {
    let Some(KeyboardFocusTarget::LayerSurface(layer)) = focus else {
        return false;
    };
    layer.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
}

/// Whether `focus` is the shell surface `command` opens: one of the program it runs, which may
/// have been running before.
fn is_opened_by(focus: Option<&KeyboardFocusTarget>, command: &str) -> bool {
    shell_program(focus).is_some_and(|runs| program(command) == Some(runs.as_str()))
}

/// The name of the program behind the shell surface `focus`. A sandboxed app has none: it could
/// take any.
fn shell_program(focus: Option<&KeyboardFocusTarget>) -> Option<String> {
    let Some(KeyboardFocusTarget::LayerSurface(layer)) = focus else {
        return None;
    };
    let client = layer.wl_surface().client()?;
    let client = client.get_data::<ClientState>()?;
    running(client.pid.filter(|_| client.not_sandboxed())?)
}

/// The name of the program process `pid` runs.
fn running(pid: u32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(program_name(exe.file_name()?.to_str()?).to_owned())
}

/// The name a program goes by, from that of its file: an update may have replaced it since it
/// started, and Nix puts a script of its name before it.
fn program_name(file: &str) -> &str {
    let file = file.strip_suffix(" (deleted)").unwrap_or(file);
    let wrapped = file.strip_prefix('.');
    let wrapped = wrapped.and_then(|name| name.strip_suffix("-wrapped"));
    wrapped.unwrap_or(file)
}

/// The name of the program a shell command runs.
fn program(command: &str) -> Option<&str> {
    let mut words = command.split_whitespace();
    let word = words.find(|word| !word.contains('=') && !matches!(*word, "env" | "exec"))?;
    word.rsplit('/').next().filter(|name| !name.is_empty())
}

/// Whether a game has the keyboard.
fn game_has_keyboard(focus: Option<&KeyboardFocusTarget>) -> bool {
    match focus {
        Some(KeyboardFocusTarget::Element(window)) => is_game_window(&window.active_window()),
        Some(KeyboardFocusTarget::Fullscreen(window)) => is_game_window(window),
        _ => false,
    }
}

/// Whether `layer` keeps the keys for the app under it: it wants no input but the keyboard's.
pub fn keeps_keys(layer: &LayerSurface) -> bool {
    is_overlay(layer)
        && with_states(layer.wl_surface(), |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            lets_everything_through(attributes.current().input_region.as_ref())
        })
}

/// Whether `event` ends a pick made with the pointer, a finger or a pen.
pub fn ends_pick<B: InputBackend>(event: &InputEvent<B>) -> bool {
    match event {
        InputEvent::PointerButton { event } => event.state() == ButtonState::Released,
        InputEvent::TouchUp { .. } => true,
        InputEvent::TabletToolTip { event } => event.tip_state() == TabletToolTipState::Up,
        _ => false,
    }
}

impl State {
    fn keyboard_focus(seat: &Seat<State>) -> Option<KeyboardFocusTarget> {
        seat.get_keyboard()?.current_focus()
    }

    /// The keyboard is about to go from `old` to `new`.
    pub fn capture_takes_keyboard(
        &mut self,
        old: Option<&KeyboardFocusTarget>,
        new: Option<&KeyboardFocusTarget>,
    ) {
        if overlay(new).is_some() && overlay(old).is_none() {
            self.under_capture = Some(Under {
                to: old.and_then(To::of),
                copies: self.common.clipboard_state.copies,
                picked: false,
            });
        }
    }

    /// The keyboard went to another surface on `seat`.
    pub fn capture_keyboard_moved(&mut self, seat: &Seat<State>) {
        let focus = Self::keyboard_focus(seat);
        let opening = (self.key_hold.as_ref())
            .filter(|hold| hold.stage == Stage::Opening && hold.seat == *seat)
            .and_then(|hold| hold.opening.as_deref());
        if let Some(command) = opening {
            if is_opened_by(focus.as_ref(), command) {
                self.under_capture = None;
                self.give_keys_to_opened(seat, focus.as_ref().and_then(To::of));
                return;
            }
            if overlay(focus.as_ref()).is_none() {
                self.under_capture = None;
                return;
            }
            // A capture begins, or a password is asked for: neither gets any of them.
            self.drop_key_hold();
        }
        if let Some(layer) = overlay(focus.as_ref()) {
            if keeps_keys(layer) {
                self.keep_keys_under(layer);
                return;
            }
            // One pick follows another: the next has its own end and its own copy.
            if let Some(under) = self.under_capture.as_mut() {
                under.copies = self.common.clipboard_state.copies;
                under.picked = false;
            }
            if (self.key_hold.as_ref())
                .is_some_and(|hold| hold.stage != Stage::Picked || hold.keys.shortcut.is_some())
            {
                self.give_keys_to_next_capture(To::of(&KeyboardFocusTarget::LayerSurface(
                    layer.clone(),
                )));
            }
            return;
        }
        self.under_capture = None;
        let to = focus.as_ref().and_then(To::of);
        let Some(hold) = self.key_hold.as_mut().filter(|hold| hold.seat == *seat) else {
            return;
        };
        if hold.to.is_none() || hold.to != to {
            self.drop_key_hold();
            return;
        }
        if hold.stage == Stage::Copying {
            return;
        }
        self.give_keys_back(seat);
    }

    /// The surface a shortcut opened has the keyboard: it gets what was typed for it.
    fn give_keys_to_opened(&mut self, seat: &Seat<State>, to: Option<To>) {
        if let Some(hold) = self.key_hold.as_mut() {
            hold.to = to;
        }
        self.give_keys_back(seat);
    }

    /// The surface the keys are for has the keyboard, and gets them next.
    fn give_keys_back(&mut self, seat: &Seat<State>) {
        let Some(hold) = self.key_hold.as_mut() else {
            return;
        };
        hold.stage = Stage::Returned;
        if hold.keys.kept.is_empty() && hold.keys.refused.is_empty() {
            self.drop_key_hold();
        } else if seat.input_method().has_instance() {
            self.time_key_hold(INPUT_METHOD);
        } else {
            // Smithay may hold the keyboard's lock here.
            self.time_key_hold(Duration::ZERO);
        }
    }

    /// The pick on a capture overlay ended: a key pressed from now on is most likely for the app
    /// under it, though the overlay has not said so yet.
    pub fn capture_picked(&mut self) {
        let seat = self.common.shell.read().seats.last_active().clone();
        if overlay(Self::keyboard_focus(&seat).as_ref()).is_none()
            || (self.key_hold.as_ref()).is_some_and(|hold| hold.stage != Stage::Picked)
        {
            return;
        }
        let first = (self.under_capture.as_mut())
            .is_some_and(|under| !std::mem::replace(&mut under.picked, true));
        let now = Instant::now();
        let pick = if first {
            Pick::first(now)
        } else if self.key_hold.is_none() {
            Pick::click(now)
        } else {
            return;
        };
        self.begin_key_hold(&seat);
        if let Some(hold) = self.key_hold.as_mut() {
            hold.pick = Some(pick);
            self.time_key_hold(pick.until().saturating_duration_since(now));
        }
    }

    /// `surface` drew something: an overlay that does so after a pick has seen it end.
    pub fn capture_committed(&mut self, surface: &WlSurface) {
        let Some(hold) = (self.key_hold.as_mut()).filter(|hold| hold.stage == Stage::Picked) else {
            return;
        };
        let focus = Self::keyboard_focus(&hold.seat);
        if overlay(focus.as_ref()).is_none_or(|layer| layer.wl_surface() != surface) {
            return;
        }
        let Some(pick) = hold.pick.as_mut() else {
            return;
        };
        let now = Instant::now();
        let before = pick.until();
        pick.committed(now);
        let until = pick.until();
        if until != before {
            self.time_key_hold(until.saturating_duration_since(now));
        }
    }

    /// `layer` has the keyboard and keeps it for the app under it.
    pub fn keep_keys_under(&mut self, layer: &LayerSurface) {
        let id = layer.wl_surface().id();
        let seat = self.common.shell.read().seats.last_active().clone();
        if self.is_locked()
            || self.common.shell.read().given_up_overlays.contains(&id)
            || overlay(Self::keyboard_focus(&seat).as_ref()).is_none()
            || (self.key_hold.as_ref()).is_some_and(|hold| hold.stage == Stage::Held)
        {
            return;
        }
        self.begin_key_hold(&seat);
        let Some(hold) = self.key_hold.as_mut() else {
            return;
        };
        hold.stage = Stage::Held;
        // The keyboard may leave the overlay and come back: that buys it no more time.
        let since = match self.kept_since.take() {
            Some((overlay, since)) if overlay == id => since,
            _ => Instant::now(),
        };
        self.kept_since = Some((id, since));
        self.time_key_hold(LIMIT.saturating_sub(since.elapsed()));
    }

    fn begin_key_hold(&mut self, seat: &Seat<State>) {
        if self.key_hold.is_some() {
            return;
        }
        let Some(under) = self.under_capture.as_ref() else {
            return;
        };
        self.key_hold = Some(KeyHold {
            seat: seat.clone(),
            to: under.to.clone(),
            copies: Some(under.copies),
            keys: Keys::default(),
            stage: Stage::Picked,
            opening: None,
            pick: None,
            timer: None,
        });
    }

    /// A shortcut runs `command`, which opens a shell surface: what is typed in the app until
    /// that has the keyboard is kept for it.
    pub fn hold_keys_for_opening(&mut self, seat: &Seat<State>, command: &str) {
        if let Some(hold) = self.key_hold.as_mut() {
            let opening = (hold.opening.as_mut())
                .filter(|_| hold.stage == Stage::Opening && hold.seat == *seat);
            match opening {
                Some(opening) if opening == command => self.give_kept_keys(),
                // From one view of it to another: it still opens.
                Some(opening) => {
                    command.clone_into(opening);
                    self.time_key_hold(OPENS);
                }
                None => {}
            }
            return;
        }
        let focus = Self::keyboard_focus(seat);
        // With the keyboard in it already, the shortcut closes it. A password prompt keeps its keys.
        if self.is_locked()
            || holds_keyboard(focus.as_ref())
            || is_opened_by(focus.as_ref(), command)
            || game_has_keyboard(focus.as_ref())
        {
            return;
        }
        self.key_hold = Some(KeyHold {
            seat: seat.clone(),
            to: focus.as_ref().and_then(To::of),
            copies: None,
            keys: Keys::default(),
            stage: Stage::Opening,
            opening: Some(command.to_owned()),
            pick: None,
            timer: None,
        });
        self.time_key_hold(OPENS);
    }

    fn time_key_hold(&mut self, after: Duration) {
        if self.key_hold.is_none() {
            return;
        }
        let timer = self.common.event_loop_handle.insert_source(
            Timer::from_duration(after),
            |_, _, state| {
                state.key_hold_timed_out();
                TimeoutAction::Drop
            },
        );
        match timer {
            Ok(timer) => {
                let old = self.key_hold.as_mut().and_then(|h| h.timer.replace(timer));
                if let Some(old) = old {
                    self.common.event_loop_handle.remove(old);
                }
            }
            Err(err) => {
                warn!(?err, "cannot time kept keys, not keeping them");
                self.drop_key_hold();
            }
        }
    }

    fn key_hold_timed_out(&mut self) {
        let Some(hold) = self.key_hold.as_mut() else {
            return;
        };
        // It has fired: nothing is left to remove.
        hold.timer = None;
        if self.settle_key_hold() {
            return;
        }
        let Some(hold) = self.key_hold.as_ref() else {
            return;
        };
        match hold.stage {
            Stage::Picked => {
                let Some(hold) = self.key_hold.take() else {
                    return;
                };
                // The pick goes on, and the keys are the overlay's.
                let given = hold.keys.give(true, true);
                self.play_keys(&hold.seat, given);
            }
            Stage::Opening | Stage::Returned | Stage::Copying | Stage::Settling => {
                self.give_kept_keys();
            }
            Stage::Held => {
                warn!("a capture overlay kept the keyboard too long: giving it to the app");
                let seat = hold.seat.clone();
                let focus = Self::keyboard_focus(&seat).and_then(|f| Some(f.wl_surface()?.id()));
                self.give_up_overlays();
                if let Some(focus) = focus {
                    Common::refocus_off_closed_surface(self, &focus);
                }
                if (self.key_hold.as_ref()).is_some_and(|hold| hold.stage == Stage::Held) {
                    self.drop_key_hold();
                }
            }
        }
    }

    /// The overlays keeping the keys take the keyboard no more.
    fn give_up_overlays(&mut self) {
        let mut shell = self.common.shell.write();
        let overlays = shell
            .outputs()
            .flat_map(|output| {
                layer_map_for_output(output)
                    .layers()
                    .filter(|layer| keeps_keys(layer))
                    .map(|layer| layer.wl_surface().id())
                    .collect::<Vec<ObjectId>>()
            })
            .collect::<Vec<_>>();
        shell.given_up_overlays.extend(overlays);
    }

    /// An input method took the keyboard in the app: it gets the kept keys now.
    pub fn give_kept_keys_to_input_method(&mut self) {
        let ready = (self.key_hold.as_ref()).is_some_and(|hold| {
            // Its grab in the last app counts until it lets go of that, though it hears nothing.
            hold.stage == Stage::Returned
                && hold.seat.input_method().keyboard_grabbed()
                && (hold.seat.get_keyboard()).is_some_and(|keyboard| keyboard.is_grabbed())
        });
        if ready && !self.settle_key_hold() {
            self.give_kept_keys();
        }
    }

    /// Has a kept paste wait while the clipboard is about to change once more.
    fn settle_key_hold(&mut self) -> bool {
        let being_kept = self.common.clipboard_state.is_being_kept();
        let Some(hold) = (self.key_hold.as_mut())
            .filter(|hold| hold.stage.settles(hold.keys.pastes(), being_kept))
        else {
            return false;
        };
        hold.stage = Stage::Settling;
        self.time_key_hold(SETTLED);
        true
    }

    /// The clipboard has the compositor's own copy, or will not get one.
    pub fn clipboard_settled(&mut self) {
        if (self.key_hold.as_ref()).is_some_and(|hold| hold.stage == Stage::Settling) {
            self.time_key_hold(Duration::ZERO);
        }
    }

    fn give_kept_keys(&mut self) {
        let Some(hold) = self.key_hold.take() else {
            return;
        };
        if let Some(timer) = hold.timer {
            self.common.event_loop_handle.remove(timer);
        }
        let focus = Self::keyboard_focus(&hold.seat);
        let to = focus.as_ref().and_then(To::of);
        let copies = self.common.clipboard_state.copies;
        let copied = hold.copies.is_none_or(|before| before != copies);
        let same = to.is_some() && to == hold.to && !self.is_locked();
        let kept = hold.keys.kept.len();
        // Nobody hears that release, and it may be a shortcut's.
        let let_go = (focus.is_none()).then(|| hold.keys.modifiers_down());
        let mut given = hold.keys.give(same, copied);
        (given.withheld).retain(|code| !let_go.iter().flatten().any(|key| key == code));
        info!(
            kept,
            given = given.keys.len(),
            copied,
            opening = hold.opening.is_some(),
            "giving the surface with the keyboard the keys kept for it"
        );
        self.play_keys(&hold.seat, given);
    }

    fn play_keys(&mut self, seat: &Seat<State>, given: Given<(Keymap, InputTime)>) {
        for code in given.withheld {
            seat.supressed_keys().withhold(code.into());
        }
        let Some(keyboard) = seat.get_keyboard() else {
            return;
        };
        let Some(focus) = keyboard.current_focus() else {
            return;
        };
        let mut keymap_changed = false;
        for step in script(given.keys, keyboard.modifier_state()) {
            let serial = SERIAL_COUNTER.next_serial();
            match step {
                Step::Modifiers(modifiers) => {
                    KeyboardTarget::modifiers(&focus, seat, self, modifiers, serial);
                }
                Step::Key(key, modifiers) => {
                    let (keymap, time) = key.with;
                    if keymap(self) {
                        KeyboardTarget::modifiers(&focus, seat, self, key.before, serial);
                        keymap_changed = true;
                    }
                    if key.pastes && key.state == KeyState::Pressed {
                        let surface = WaylandFocus::wl_surface(&focus);
                        crate::clipboard::paste_pressed(seat, surface.as_deref());
                    }
                    keyboard.input_forward_with_modifiers(
                        self,
                        key.code.into(),
                        key.state,
                        serial,
                        time,
                        modifiers,
                    );
                }
            }
        }
        if keymap_changed {
            let now = keyboard.modifier_state();
            let serial = SERIAL_COUNTER.next_serial();
            KeyboardTarget::modifiers(&focus, seat, self, now, serial);
        }
    }

    /// Another capture has the keyboard: it gets what was pressed since the shortcut that opened
    /// it, such as the Escape that calls it off. The rest was for the app and is dropped.
    fn give_keys_to_next_capture(&mut self, to: Option<To>) {
        let Some(hold) = self.key_hold.as_mut() else {
            return;
        };
        let (keys, withheld) = std::mem::take(&mut hold.keys).since_shortcut();
        info!(given = keys.kept.len(), "another capture has started");
        hold.keys = keys;
        hold.to = to;
        hold.stage = Stage::Returned;
        for code in withheld {
            hold.seat.supressed_keys().withhold(code.into());
        }
        self.time_key_hold(Duration::ZERO);
    }

    /// Forgets the kept keys: the session locked, or the focus went elsewhere.
    pub fn drop_key_hold(&mut self) {
        let Some(hold) = self.key_hold.take() else {
            return;
        };
        if let Some(timer) = hold.timer {
            self.common.event_loop_handle.remove(timer);
        }
        self.drop_keys(&hold.seat, hold.keys);
    }

    fn drop_keys(&mut self, seat: &Seat<State>, keys: Keys<(Keymap, InputTime)>) {
        if !keys.kept.is_empty() {
            debug!(kept = keys.kept.len(), "dropping keys kept for an app");
        }
        for code in keys.give(false, false).withheld {
            seat.supressed_keys().withhold(code.into());
        }
    }

    /// A capture of the whole screen was asked for: a paste waits until it is copied.
    pub fn await_copy(&mut self) {
        self.awaited_copy = Some(AwaitedCopy {
            copies: self.common.clipboard_state.copies,
            until: Instant::now() + LIMIT,
        });
    }

    /// Something was copied. The keys go once the clipboard has it, after this event.
    pub fn awaited_copy_came(&mut self) {
        self.awaited_copy = None;
        if let Some(hold) = (self.key_hold.as_mut()).filter(|hold| hold.stage == Stage::Copying) {
            hold.stage = Stage::Returned;
            self.time_key_hold(Duration::ZERO);
        }
    }

    /// Keeps the keys from this paste on, when the picture it is for is still to be copied.
    fn hold_for_copy(&mut self, seat: &Seat<State>, key: &Pressed) {
        let copies = self.common.clipboard_state.copies;
        let now = Instant::now();
        let Some(awaited) = (self.awaited_copy)
            .filter(|awaited| awaited.holds(key.pastes && key.forwarded, copies, now))
        else {
            return;
        };
        let focus = Self::keyboard_focus(seat);
        if self.key_hold.is_some() || self.is_locked() || overlay(focus.as_ref()).is_some() {
            return;
        }
        let Some(to) = focus.as_ref().and_then(To::of) else {
            return;
        };
        self.key_hold = Some(KeyHold {
            seat: seat.clone(),
            to: Some(to),
            copies: Some(awaited.copies),
            keys: Keys::default(),
            stage: Stage::Copying,
            opening: None,
            pick: None,
            timer: None,
        });
        self.time_key_hold(awaited.until.saturating_duration_since(now));
    }

    /// Keeps a key event for the app under the overlay; `false` when it goes on as usual.
    /// `keymap` brings back the keymap of the device it came from.
    pub fn keep_key(&mut self, seat: &Seat<State>, key: Pressed, keymap: Keymap) -> bool {
        self.hold_for_copy(seat, &key);
        let Some(hold) = self.key_hold.as_mut().filter(|hold| hold.seat == *seat) else {
            return false;
        };
        if hold.to.is_none() && hold.stage != Stage::Opening {
            return false;
        }
        if key.state == KeyState::Pressed && !key.forwarded {
            hold.keys.shortcut = Some(hold.keys.kept.len());
            return false;
        }
        // Another window, another tab of a stack or a prompt has the keyboard by now: it is typed
        // in that.
        if hold.stage == Stage::Opening
            && key.state == KeyState::Pressed
            && Self::keyboard_focus(seat).as_ref().and_then(To::of) != hold.to
        {
            return false;
        }
        hold.keys.keep(Key {
            code: key.code.raw(),
            state: key.state,
            pastes: key.pastes,
            before: key.before,
            after: key.after,
            with: (keymap, key.time),
        })
    }

    /// Whether the kept keys go to an X11 window, which would hear them twice if the other X11
    /// clients were told at once.
    pub fn keys_kept_for_x11(&self) -> bool {
        (self.key_hold.as_ref())
            .and_then(|hold| hold.to.as_ref())
            .is_some_and(|to| to.x11)
    }

    /// The person or an app moved the focus to the window `target` while an overlay keeps the
    /// keys: it gets the keyboard, and the keys pressed from now on, once the overlay lets go.
    pub fn capture_keeps_focus(
        &mut self,
        seat: &Seat<State>,
        target: Option<&KeyboardFocusTarget>,
    ) -> bool {
        let Some(target @ (KeyboardFocusTarget::Element(_) | KeyboardFocusTarget::Fullscreen(_))) =
            target
        else {
            return false;
        };
        let Some(hold) = self
            .key_hold
            .as_mut()
            .filter(|hold| hold.seat == *seat && hold.stage == Stage::Held)
        else {
            return false;
        };
        let to = To::of(target);
        if hold.to != to {
            hold.to = to;
            let keys = std::mem::take(&mut hold.keys);
            self.drop_keys(seat, keys);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use smithay::{input::keyboard::SerializedMods, utils::Rectangle};

    use super::*;

    const V: u32 = 55;
    const A: u32 = 38;
    const B: u32 = 56;
    const CTRL: u32 = 37;
    const ESC: u32 = 9;

    fn plain() -> ModifiersState {
        ModifiersState::default()
    }

    fn ctrl() -> ModifiersState {
        ModifiersState {
            ctrl: true,
            serialized: SerializedMods {
                depressed: 4,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn key(code: u32, state: KeyState, before: ModifiersState, after: ModifiersState) -> Key<()> {
        Key {
            code,
            state,
            pastes: code == V && before.ctrl,
            before,
            after,
            with: (),
        }
    }

    fn down(code: u32) -> Key<()> {
        key(code, KeyState::Pressed, plain(), plain())
    }

    fn up(code: u32) -> Key<()> {
        key(code, KeyState::Released, plain(), plain())
    }

    #[test]
    fn only_a_paste_waits_for_a_whole_screen_and_only_until_it_is_copied() {
        let start = Instant::now();
        let awaited = AwaitedCopy {
            copies: 3,
            until: start + LIMIT,
        };
        assert!(awaited.holds(true, 3, start));
        assert!(!awaited.holds(false, 3, start), "typing goes on");
        assert!(!awaited.holds(true, 4, start), "copied");
        assert!(!awaited.holds(true, 3, start + LIMIT), "it never came");
    }

    const MS: Duration = Duration::from_millis(1);

    /// Given to an overlay that has not seen the pick end yet, the keys would be lost.
    #[test]
    fn keys_wait_for_an_overlay_that_is_slow_to_answer() {
        let start = Instant::now();
        let mut pick = Pick::first(start);
        assert_eq!(pick.until(), start + UNANSWERED, "nothing heard yet");
        pick.committed(start + MS * 20);
        assert_eq!(pick.until(), start + UNANSWERED, "drawn before the pick");
        pick.committed(start + MS * 830);
        assert_eq!(pick.until(), start + MS * 830 + ANSWERED);
        pick.committed(start + MS * 900);
        assert_eq!(pick.until(), start + MS * 830 + ANSWERED, "only once");
    }

    /// The overlay goes on with a card, say, and hears its keys.
    #[test]
    fn an_overlay_that_answers_in_time_gets_its_keys_after_the_usual_wait() {
        let start = Instant::now();
        let mut pick = Pick::first(start);
        pick.committed(start + MS * 10);
        pick.committed(start + MS * 30);
        assert_eq!(pick.until(), start + PICKED);
        assert_eq!(Pick::click(start).until(), start + CLICKED);
    }

    #[test]
    fn an_overlay_never_waits_longer_than_the_longest() {
        let start = Instant::now();
        let mut pick = Pick::first(start);
        pick.committed(start);
        pick.committed(start + UNANSWERED - MS);
        assert_eq!(pick.until(), start + UNANSWERED);
    }

    #[test]
    fn only_a_paste_waits_for_the_compositors_own_copy_and_only_once() {
        assert!(Stage::Returned.settles(true, true));
        assert!(!Stage::Returned.settles(false, true), "typing goes on");
        assert!(!Stage::Returned.settles(true, false), "already there");
        assert!(!Stage::Settling.settles(true, true), "waited long enough");
        assert!(!Stage::Held.settles(true, true));
        assert!(paste_then_a().pastes());
    }

    /// Ctrl+V, and an `a` after it.
    fn paste_then_a() -> Keys<()> {
        let mut keys = Keys::default();
        for key in [
            key(CTRL, KeyState::Pressed, plain(), ctrl()),
            key(V, KeyState::Pressed, ctrl(), ctrl()),
            key(V, KeyState::Released, ctrl(), ctrl()),
            key(CTRL, KeyState::Released, ctrl(), plain()),
            down(A),
            up(A),
        ] {
            assert!(keys.keep(key));
        }
        keys
    }

    fn codes(keys: &[Key<()>]) -> Vec<(u32, bool)> {
        keys.iter()
            .map(|key| (key.code, key.state == KeyState::Pressed))
            .collect()
    }

    #[test]
    fn the_app_gets_every_key_once_and_in_order() {
        let given = paste_then_a().give(true, true);
        assert_eq!(
            codes(&given.keys),
            [
                (CTRL, true),
                (V, true),
                (V, false),
                (CTRL, false),
                (A, true),
                (A, false)
            ]
        );
        assert!(given.withheld.is_empty());
    }

    /// Typed text must never land in another app, a password window or the lock screen.
    #[test]
    fn another_surface_gets_none_of_them() {
        let mut keys = paste_then_a();
        assert!(keys.keep(down(B)));
        let given = keys.give(false, true);
        assert!(given.keys.is_empty());
        assert_eq!(given.withheld, [B], "nor the release of one still held");
    }

    /// Two seconds are over on an empty desktop with the shortcut's key down again: its release
    /// still runs the shortcut.
    #[test]
    fn a_modifier_still_held_is_let_go_of_as_usual() {
        const SUPER: u32 = 133;
        let logo = ModifiersState {
            logo: true,
            ..Default::default()
        };
        let mut keys = Keys::default();
        for key in [
            down(A),
            key(CTRL, KeyState::Pressed, plain(), ctrl()),
            key(CTRL, KeyState::Released, ctrl(), plain()),
            key(SUPER, KeyState::Pressed, plain(), logo),
        ] {
            assert!(keys.keep(key));
        }
        assert_eq!(keys.modifiers_down(), [SUPER]);
        assert_eq!(keys.give(false, true).withheld, [A, SUPER]);
    }

    #[test]
    fn the_opened_surface_is_known_by_the_program_the_shortcut_runs() {
        for (command, runs) in [
            ("menu apps", Some("menu")),
            ("/usr/bin/menu", Some("menu")),
            (
                "exec env LANG=C GDK_SCALE=1 /opt/a/menu --toggle",
                Some("menu"),
            ),
            ("LANG=C", None),
            ("", None),
        ] {
            assert_eq!(program(command), runs, "{command}");
        }
        for file in [
            "menu",
            "menu (deleted)",
            ".menu-wrapped",
            ".menu-wrapped (deleted)",
        ] {
            assert_eq!(program_name(file), "menu", "{file}");
        }
        assert_eq!(program_name("menu-wrapped"), "menu-wrapped");
        let own = std::env::current_exe().expect("this program");
        let own = own.file_name().and_then(|name| name.to_str());
        assert_eq!(running(std::process::id()).as_deref(), own);
    }

    #[test]
    fn only_what_opens_for_typing_holds_the_keys() {
        for system in [System::AppLibrary, System::Launcher, System::Spotlight] {
            assert!(opens_for_typing(&system), "{system:?}");
        }
        for system in [
            System::Terminal,
            System::LockScreen,
            System::WindowSwitcher,
            System::WorkspaceOverview,
            System::VolumeRaise,
        ] {
            assert!(!opens_for_typing(&system), "{system:?}");
        }
    }

    /// The picture failed or never came: the typing arrives, the old clipboard is not pasted.
    #[test]
    fn with_nothing_copied_only_the_paste_is_left_out() {
        let given = paste_then_a().give(true, false);
        assert_eq!(
            codes(&given.keys),
            [(CTRL, true), (CTRL, false), (A, true), (A, false)]
        );

        let mut keys = Keys::default();
        assert!(keys.keep(key(V, KeyState::Pressed, ctrl(), ctrl())));
        let given = keys.give(true, false);
        assert!(given.keys.is_empty());
        assert_eq!(given.withheld, [V], "its release comes later");
    }

    /// Print and then Escape: the Escape is for the capture that Print opened.
    #[test]
    fn the_next_capture_hears_what_came_after_its_shortcut() {
        let mut keys = paste_then_a();
        assert!(keys.keep(down(B)));
        keys.shortcut = Some(keys.kept.len());
        assert!(keys.keep(up(B)));
        assert!(keys.keep(down(ESC)));
        let (keys, withheld) = keys.since_shortcut();
        assert_eq!(codes(&keys.kept), [(ESC, true)]);
        assert_eq!(keys.down, [ESC], "it hears that let go");
        assert!(withheld.is_empty(), "B was let go of in the hold");

        let (keys, _) = paste_then_a().since_shortcut();
        assert!(keys.kept.is_empty(), "no shortcut opened it");
    }

    /// The release of a key the overlay heard goes to the overlay, or it sticks there.
    #[test]
    fn a_key_pressed_before_the_hold_is_let_go_of_as_usual() {
        let mut keys = Keys::default();
        assert!(!keys.keep(key(CTRL, KeyState::Released, ctrl(), plain())));
        assert!(keys.kept.is_empty());
    }

    #[test]
    fn a_key_still_down_at_the_end_is_released_by_its_own_release() {
        let mut keys = Keys::default();
        assert!(keys.keep(down(A)));
        let given = keys.give(true, true);
        assert_eq!(codes(&given.keys), [(A, true)]);
        assert!(given.withheld.is_empty(), "the app hears it let go");
    }

    #[test]
    fn a_flood_is_cut_off_with_no_key_left_down() {
        let mut keys = Keys::default();
        for _ in 0..MOST {
            assert!(keys.keep(down(A)));
            assert!(keys.keep(up(A)));
        }
        assert!(keys.keep(down(B)));
        let given = keys.give(true, true);
        assert_eq!(given.keys.len(), MOST);
        assert!(given.keys.last().is_none_or(|key| key.code != B));
        assert_eq!(given.withheld, [B]);
        let pressed = |state| given.keys.iter().filter(|k| k.state == state).count();
        assert_eq!(pressed(KeyState::Pressed), pressed(KeyState::Released));
    }

    /// Ctrl held since before the hold and let go of in it: the V after it is still Ctrl+V.
    #[test]
    fn a_key_comes_with_the_modifiers_it_was_pressed_with() {
        let mut keys = Keys::default();
        assert!(keys.keep(key(V, KeyState::Pressed, ctrl(), ctrl())));
        assert!(keys.keep(key(V, KeyState::Released, ctrl(), ctrl())));
        assert!(!keys.keep(key(CTRL, KeyState::Released, ctrl(), plain())));
        assert!(keys.keep(down(A)));
        let steps = script(keys.give(true, true).keys, plain());
        assert_eq!(
            steps,
            [
                Step::Modifiers(ctrl()),
                Step::Key(key(V, KeyState::Pressed, ctrl(), ctrl()), None),
                Step::Key(key(V, KeyState::Released, ctrl(), ctrl()), None),
                Step::Modifiers(plain()),
                Step::Key(down(A), None),
            ]
        );
    }

    /// Ctrl went down in the hold and is down by the end: V must not become Ctrl+V.
    #[test]
    fn the_modifiers_of_now_come_last() {
        let mut keys = Keys::default();
        assert!(keys.keep(down(V)));
        assert!(keys.keep(up(V)));
        assert!(keys.keep(key(CTRL, KeyState::Pressed, plain(), ctrl())));
        let steps = script(keys.give(true, true).keys, ctrl());
        assert_eq!(
            steps,
            [
                Step::Modifiers(plain()),
                Step::Key(down(V), None),
                Step::Key(up(V), None),
                Step::Key(key(CTRL, KeyState::Pressed, plain(), ctrl()), Some(ctrl())),
            ]
        );
        assert_eq!(
            script(vec![down(A)], ctrl()).last(),
            Some(&Step::Modifiers(ctrl()))
        );
    }

    /// Only an overlay that gave up the pointer keeps keys for the app: one being picked on, or
    /// that never set a region, hears them itself.
    #[test]
    fn an_overlay_that_takes_the_pointer_hears_its_own_keys() {
        let mut region = RegionAttributes::default();
        assert!(lets_everything_through(Some(&region)));
        assert!(!lets_everything_through(None));
        region
            .rects
            .push((RectangleKind::Add, Rectangle::from_size((100, 100).into())));
        assert!(!lets_everything_through(Some(&region)));
    }
}
