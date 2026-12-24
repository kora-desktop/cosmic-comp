// SPDX-License-Identifier: GPL-3.0-only

//! Speech to Text, `inc.kora.SpeechToText1` (contract in `speech-to-text-client`).
//!
//! The binding is held, and its release never reaches the focused client, so the
//! compositor tells the desktop's dictation host when a hold starts, finishes or is
//! called off. Recording, transcribing and typing the words into the field are the
//! host's, through input-method-v2. With no host on the bus the binding is not ours:
//! the key goes to the focused app. A hold over an app that claimed its holds goes to
//! that app alone, which dictates into its own field.
//!
//! The binding is also an app shortcut (Ctrl+Space completes in editors), so a press is
//! a hold only once it has lasted `HOLD_AFTER`. Until then it waits, and a shorter one
//! goes to the focused app as the press and release it was.
//!
//! A second binding asks by voice instead (`inc.kora.AskByVoice1`): its words are a
//! question for the desktop, not text for the focused app. Its holds go to the host that
//! takes them and never to an app's claim, and start on the press, since no app wants it.

use std::time::Duration;

use calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use cosmic_settings_config::shortcuts;
use futures_executor::ThreadPool;
use futures_util::StreamExt;
use kora_stt_client::{
    Announcer, AskAnnouncer, BUS_NAME, Hold, Inline, InlineClaims, OBJECT_PATH, Purpose,
};
use smithay::{
    backend::input::{InputTime, KeyState},
    input::{
        Seat,
        keyboard::{Keycode, Keysym, ModifiersState},
    },
    utils::SERIAL_COUNTER,
};
use tracing::{debug, warn};
use zbus::object_server::SignalEmitter;

use crate::{
    shell::{SeatExt, focus::target::KeyboardFocusTarget},
    state::State,
};

/// How long the binding is down before it is a hold. A shorter press is the focused
/// app's, and a hold is heard from this much later.
pub const HOLD_AFTER: Duration = Duration::from_millis(250);

/// The binding's key going down, kept from the app until it is a hold or a tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Press {
    pub code: Keycode,
    pub time: InputTime,
}

/// What a key or the timer means to a press that waits to be a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Nothing to hand over: no press waits, it goes on waiting, or it became a hold.
    Kept,
    /// It was a tap: this press goes to the focused app, ahead of the key that ended it.
    Tap(Press),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Waiting {
    /// Which wait this is, so the timer of an earlier press starts nothing.
    id: u32,
    press: Press,
    binding: shortcuts::Binding,
    app_id: String,
}

/// What the keyboard filter does with a key pressed or released during a hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The key goes where it would have gone.
    Pass,
    /// The key ends the hold and nobody else sees it.
    Swallow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    session: u32,
    purpose: Purpose,
    /// Over an app that claimed its holds.
    inline: bool,
    key: Keysym,
    modifiers: shortcuts::Modifiers,
}

#[derive(Debug)]
pub struct SpeechToText {
    events: futures_channel::mpsc::UnboundedSender<Step>,
    waiting: Option<Waiting>,
    last_wait: u32,
    hold: Option<Held>,
    last_session: u32,
    /// Whether a dictation host owns its name, so the binding is ours to take.
    host: bool,
    /// Whether a host takes the holds that ask, so that binding is ours too.
    ask_host: bool,
    claims: InlineClaims,
}

/// A hold's step, what the hold is for, and whether it goes to the app that claimed the
/// window instead.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Step {
    hold: Hold,
    purpose: Purpose,
    inline: bool,
}

impl SpeechToText {
    /// Owns `inc.kora.SpeechToText1`, emits each hold in turn and follows the host.
    pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool) -> Self {
        let (presence, heard) = calloop::channel::channel::<(Purpose, bool)>();
        if let Err(err) = handle.insert_source(heard, |event, _, state| {
            if let calloop::channel::Event::Msg((purpose, present)) = event {
                state.common.speech_to_text.set_host(purpose, present);
            }
        }) {
            warn!(?err, "Failed to follow the dictation host");
        }

        let (events, mut queue) = futures_channel::mpsc::unbounded::<Step>();
        let follower = executor.clone();
        let claims = InlineClaims::default();
        let served = claims.clone();
        executor.spawn_ok(async move {
            let conn = match serve(served).await {
                Ok(conn) => conn,
                Err(err) => {
                    warn!(
                        ?err,
                        "Failed to serve {BUS_NAME}; Speech to Text is unavailable"
                    );
                    return;
                }
            };
            debug!("Serving {BUS_NAME}");
            for purpose in [Purpose::Dictate, Purpose::Ask] {
                follower.spawn_ok(follow_host(conn.clone(), purpose, presence.clone()));
            }
            while let Some(step) = queue.next().await {
                let Step {
                    hold,
                    purpose,
                    inline,
                } = step;
                let Ok(emitter) = SignalEmitter::new(&conn, OBJECT_PATH) else {
                    continue;
                };
                let sent = if inline {
                    hold.emit_inline(&emitter).await
                } else {
                    hold.emit_as(purpose, &emitter).await
                };
                if let Err(err) = sent {
                    warn!(
                        ?err,
                        ?hold,
                        ?purpose,
                        inline,
                        "Failed to signal Speech to Text"
                    );
                }
            }
        });
        Self::with_events(events, claims)
    }

    fn with_events(
        events: futures_channel::mpsc::UnboundedSender<Step>,
        claims: InlineClaims,
    ) -> Self {
        Self {
            events,
            waiting: None,
            last_wait: 0,
            hold: None,
            last_session: 0,
            host: false,
            ask_host: false,
            claims,
        }
    }

    /// Whether the keyboard filter leaves `action`'s binding to the focused app.
    pub fn passes_through(&self, action: &shortcuts::Action) -> bool {
        match action {
            shortcuts::Action::SpeechToText => !self.host,
            shortcuts::Action::AskKoraByVoice => !self.ask_host,
            _ => false,
        }
    }

    /// A host came or went. One leaving mid-hold calls its hold off.
    pub fn set_host(&mut self, purpose: Purpose, present: bool) {
        match purpose {
            Purpose::Dictate => self.host = present,
            Purpose::Ask => self.ask_host = present,
        }
        if !present
            && let Some(hold) = &self.hold
            && hold.purpose == purpose
        {
            let session = hold.session;
            self.end(Hold::Cancelled(session));
        }
    }

    pub fn is_holding(&self) -> bool {
        self.hold.is_some()
    }

    pub fn held_key(&self) -> Option<Keysym> {
        self.hold.as_ref().map(|hold| hold.key)
    }

    /// The binding went down over `app_id`. Returns the wait to time: `held` makes it a
    /// hold, a key before that a tap. `None` when nothing can be held, as in `start`.
    pub fn press(
        &mut self,
        binding: &shortcuts::Binding,
        app_id: String,
        press: Press,
    ) -> Option<u32> {
        if binding.key.is_none() || self.hold.is_some() || self.waiting.is_some() || !self.host {
            return None;
        }
        self.last_wait = self.last_wait.wrapping_add(1);
        self.waiting = Some(Waiting {
            id: self.last_wait,
            press,
            binding: binding.clone(),
            app_id,
        });
        Some(self.last_wait)
    }

    /// A key while a press waits. Any but a repeat of the waiting key makes it a tap:
    /// its release, a modifier let go, another key.
    pub fn waiting_key(&mut self, code: Keycode, pressed: bool) -> Waited {
        match self.waiting.take() {
            Some(waiting) if pressed && waiting.press.code == code => {
                self.waiting = Some(waiting);
                Waited::Kept
            }
            Some(waiting) => Waited::Tap(waiting.press),
            None => Waited::Kept,
        }
    }

    /// `HOLD_AFTER` passed for wait `id`: the hold starts. A host gone in between
    /// leaves the key to the app.
    pub fn held(&mut self, id: u32) -> Waited {
        if self.waiting.as_ref().is_none_or(|waiting| waiting.id != id) {
            return Waited::Kept;
        }
        let Some(waiting) = self.waiting.take() else {
            return Waited::Kept;
        };
        if !self.host {
            return Waited::Tap(waiting.press);
        }
        self.start(&waiting.binding, waiting.app_id);
        Waited::Kept
    }

    /// A hold starts over `app_id`. A binding without a key cannot be held, and nothing
    /// is held without a host, even over an app that claimed its holds.
    pub fn start(&mut self, binding: &shortcuts::Binding, app_id: String) {
        let inline = self.claims.claimed(&app_id);
        self.begin(binding, app_id, Purpose::Dictate, inline);
    }

    /// A hold that asks starts, on the press. It is no app's, even over one that claimed
    /// its holds: a question is never typed.
    pub fn ask(&mut self, binding: &shortcuts::Binding, app_id: String) {
        self.begin(binding, app_id, Purpose::Ask, false);
    }

    fn begin(
        &mut self,
        binding: &shortcuts::Binding,
        app_id: String,
        purpose: Purpose,
        inline: bool,
    ) {
        let Some(key) = binding.key else {
            return;
        };
        let host = match purpose {
            Purpose::Dictate => self.host,
            Purpose::Ask => self.ask_host,
        };
        if self.hold.is_some() || !host {
            return;
        }
        self.last_session = self.last_session.wrapping_add(1);
        self.hold = Some(Held {
            session: self.last_session,
            purpose,
            inline,
            key,
            modifiers: binding.modifiers.clone(),
        });
        self.send(Hold::Started {
            session: self.last_session,
            app_id,
        });
    }

    /// A key during a hold. Releasing the binding's key or one of its modifiers
    /// finishes, as Enter does; Escape or any other key calls it off.
    pub fn key(
        &mut self,
        pressed: bool,
        is_binding_key: bool,
        sym: Keysym,
        modifiers: &ModifiersState,
    ) -> KeyOutcome {
        let Some(hold) = &self.hold else {
            return KeyOutcome::Pass;
        };
        let session = hold.session;
        if !pressed {
            if is_binding_key || !still_held(&hold.modifiers, modifiers) {
                self.end(Hold::Finished(session));
            }
            return KeyOutcome::Pass;
        }
        if sym.is_modifier_key() {
            return KeyOutcome::Pass;
        }
        // The held key pressed again is a repeat (winit and some keyboards send them).
        if is_binding_key {
            return KeyOutcome::Swallow;
        }
        match sym {
            Keysym::Escape => {
                self.end(Hold::Cancelled(session));
                KeyOutcome::Swallow
            }
            Keysym::Return | Keysym::KP_Enter => {
                self.end(Hold::Finished(session));
                KeyOutcome::Swallow
            }
            _ => {
                self.end(Hold::Cancelled(session));
                KeyOutcome::Pass
            }
        }
    }

    /// Calls off a hold, or a press waiting to be one: the session locked.
    pub fn cancel(&mut self) {
        self.waiting = None;
        if let Some(session) = self.hold.as_ref().map(|hold| hold.session) {
            self.end(Hold::Cancelled(session));
        }
    }

    fn end(&mut self, hold: Hold) {
        self.send(hold);
        self.hold = None;
    }

    /// Every step of a hold goes where its start went.
    fn send(&self, hold: Hold) {
        let Some(held) = &self.hold else {
            return;
        };
        let _ = self.events.unbounded_send(Step {
            hold,
            purpose: held.purpose,
            inline: held.inline,
        });
    }
}

impl State {
    /// The binding went down: it is a hold if it is still down after `HOLD_AFTER`.
    pub fn speech_binding_pressed(
        &mut self,
        seat: &Seat<State>,
        binding: &shortcuts::Binding,
        time: InputTime,
    ) {
        let keyboard = seat.get_keyboard().unwrap();
        let app_id = focused_app(seat);
        // The key that matched the binding, as the keyboard filter matches it.
        let code = binding.key.and_then(|key| {
            keyboard.with_pressed_keysyms(|keys| {
                keys.iter()
                    .find(|pressed| {
                        pressed.raw_syms().contains(&key)
                            || pressed.raw_latin_sym_or_raw_current_sym() == Some(key)
                    })
                    .map(|pressed| pressed.raw_code())
            })
        });
        let Some(code) = code else {
            self.common.speech_to_text.start(binding, app_id);
            return;
        };
        let speech = &mut self.common.speech_to_text;
        let Some(wait) = speech.press(binding, app_id, Press { code, time }) else {
            return;
        };
        let timer = Timer::from_duration(HOLD_AFTER);
        let timed = self
            .common
            .event_loop_handle
            .insert_source(timer, move |_, _, state| {
                if let Waited::Tap(press) = state.common.speech_to_text.held(wait) {
                    let seat = state.common.shell.read().seats.last_active().clone();
                    state.give_speech_press_to_app(&seat, press);
                }
                TimeoutAction::Drop
            });
        if let Err(err) = timed {
            warn!(?err, "Cannot time the Speech to Text hold, starting it now");
            self.common.speech_to_text.held(wait);
        }
    }

    /// The binding that asks by voice went down: listening starts with it.
    pub fn ask_binding_pressed(&mut self, seat: &Seat<State>, binding: &shortcuts::Binding) {
        self.common.speech_to_text.ask(binding, focused_app(seat));
    }

    /// A key arrived: a press still waiting was a tap, and reaches the app ahead of it.
    pub fn end_speech_wait(&mut self, seat: &Seat<State>, code: Keycode, pressed: bool) {
        if let Waited::Tap(press) = self.common.speech_to_text.waiting_key(code, pressed) {
            self.give_speech_press_to_app(seat, press);
        }
    }

    /// The keyboard already counts the key as down, so only the app is told, and the
    /// key's release then follows its press.
    fn give_speech_press_to_app(&mut self, seat: &Seat<State>, press: Press) {
        seat.supressed_keys().forget(press.code);
        let serial = SERIAL_COUNTER.next_serial();
        let keyboard = seat.get_keyboard().unwrap();
        keyboard.input_forward(
            self,
            press.code,
            KeyState::Pressed,
            serial,
            press.time,
            false,
        );
    }
}

/// The app id of the window with the keyboard, empty without one.
fn focused_app(seat: &Seat<State>) -> String {
    match seat
        .get_keyboard()
        .and_then(|keyboard| keyboard.current_focus())
    {
        Some(KeyboardFocusTarget::Element(mapped)) => mapped.active_window().app_id(),
        Some(KeyboardFocusTarget::Fullscreen(surface)) => surface.app_id(),
        _ => String::new(),
    }
}

async fn serve(claims: InlineClaims) -> zbus::Result<zbus::Connection> {
    zbus::connection::Builder::session()?
        .serve_at(OBJECT_PATH, Announcer)?
        .serve_at(OBJECT_PATH, AskAnnouncer)?
        .serve_at(OBJECT_PATH, Inline::new(claims))?
        .name(BUS_NAME)?
        .build()
        .await
}

/// Tells the loop whenever a host for `purpose` comes or goes.
async fn follow_host(
    conn: zbus::Connection,
    purpose: Purpose,
    presence: calloop::channel::Sender<(Purpose, bool)>,
) {
    let present = match purpose {
        Purpose::Dictate => kora_stt_client::host_present(&conn)
            .await
            .map(StreamExt::boxed),
        Purpose::Ask => kora_stt_client::ask_host_present(&conn)
            .await
            .map(StreamExt::boxed),
    };
    let mut present = match present {
        Ok(present) => present,
        Err(err) => {
            warn!(
                ?err,
                "Failed to follow {}; the binding stays with apps",
                purpose.host_name()
            );
            return;
        }
    };
    while let Some(now) = present.next().await {
        debug!(present = now, ?purpose, "Voice host");
        if presence.send((purpose, now)).is_err() {
            return;
        }
    }
}

fn still_held(binding: &shortcuts::Modifiers, now: &ModifiersState) -> bool {
    (!binding.ctrl || now.ctrl)
        && (!binding.alt || now.alt)
        && (!binding.shift || now.shift)
        && (!binding.logo || now.logo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    type Queue = futures_channel::mpsc::UnboundedReceiver<Step>;

    fn speech() -> (SpeechToText, Queue) {
        let (mut speech, queue) = without_host();
        speech.set_host(Purpose::Dictate, true);
        (speech, queue)
    }

    fn without_host() -> (SpeechToText, Queue) {
        let (events, queue) = futures_channel::mpsc::unbounded();
        (
            SpeechToText::with_events(events, InlineClaims::default()),
            queue,
        )
    }

    fn sent(queue: &mut Queue) -> Vec<Hold> {
        std::iter::from_fn(|| queue.try_recv().ok().map(|step| step.hold)).collect()
    }

    fn steps(queue: &mut Queue) -> Vec<Step> {
        std::iter::from_fn(|| queue.try_recv().ok()).collect()
    }

    fn ctrl(held: bool) -> ModifiersState {
        ModifiersState {
            ctrl: held,
            ..Default::default()
        }
    }

    fn ctrl_space() -> shortcuts::Binding {
        shortcuts::Binding::from_str("Ctrl+space").unwrap()
    }

    #[test]
    fn releasing_the_key_finishes() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), "inc.kora.Mail".into());
        let outcome = speech.key(false, true, Keysym::space, &ctrl(true));
        assert_eq!(outcome, KeyOutcome::Pass);
        assert!(!speech.is_holding());
        assert_eq!(
            sent(&mut queue),
            [
                Hold::Started {
                    session: 1,
                    app_id: "inc.kora.Mail".into()
                },
                Hold::Finished(1)
            ]
        );
    }

    #[test]
    fn releasing_a_modifier_first_finishes() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), String::new());
        speech.key(false, false, Keysym::Control_L, &ctrl(false));
        assert!(!speech.is_holding());
        assert_eq!(sent(&mut queue).last(), Some(&Hold::Finished(1)));
        // The key's own release afterwards belongs to no hold.
        assert_eq!(
            speech.key(false, true, Keysym::space, &ctrl(false)),
            KeyOutcome::Pass
        );
        assert!(sent(&mut queue).is_empty());
    }

    #[test]
    fn escape_cancels_and_enter_finishes_without_reaching_the_app() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            speech.key(true, false, Keysym::Escape, &ctrl(true)),
            KeyOutcome::Swallow
        );
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            speech.key(true, false, Keysym::Return, &ctrl(true)),
            KeyOutcome::Swallow
        );
        let events = sent(&mut queue);
        assert_eq!(events[1], Hold::Cancelled(1));
        assert_eq!(events[3], Hold::Finished(2));
    }

    #[test]
    fn another_key_cancels_and_still_reaches_the_app() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            speech.key(true, false, Keysym::Shift_L, &ctrl(true)),
            KeyOutcome::Pass
        );
        assert!(speech.is_holding(), "a modifier joining is not another key");
        assert_eq!(
            speech.key(true, false, Keysym::v, &ctrl(true)),
            KeyOutcome::Pass
        );
        assert!(!speech.is_holding());
        assert_eq!(sent(&mut queue).last(), Some(&Hold::Cancelled(1)));
    }

    #[test]
    fn a_repeat_of_the_held_key_keeps_listening() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            speech.key(true, true, Keysym::space, &ctrl(true)),
            KeyOutcome::Swallow
        );
        assert!(speech.is_holding());
        assert_eq!(sent(&mut queue).len(), 1);
    }

    #[test]
    fn a_second_press_while_holding_starts_nothing() {
        let (mut speech, mut queue) = speech();
        speech.start(&ctrl_space(), String::new());
        speech.start(&ctrl_space(), String::new());
        assert_eq!(sent(&mut queue).len(), 1);
    }

    /// Without a host the binding is not the compositor's: Ctrl+Space reaches the app.
    #[test]
    fn without_a_host_the_key_passes_through() {
        let (mut speech, mut queue) = without_host();
        assert!(speech.passes_through(&shortcuts::Action::SpeechToText));
        speech.start(&ctrl_space(), "inc.kora.Mail".into());
        assert!(!speech.is_holding());
        assert!(sent(&mut queue).is_empty());
    }

    #[test]
    fn with_a_host_the_key_is_held() {
        let (mut speech, mut queue) = speech();
        assert!(!speech.passes_through(&shortcuts::Action::SpeechToText));
        speech.start(&ctrl_space(), String::new());
        assert!(speech.is_holding());
        assert_eq!(sent(&mut queue).len(), 1);
    }

    #[test]
    fn only_speech_to_text_waits_for_a_host() {
        let (speech, _queue) = without_host();
        assert!(!speech.passes_through(&shortcuts::Action::WindowCommands));
    }

    /// A host leaving mid-hold must not leave the hold swallowing keys.
    #[test]
    fn the_host_coming_and_going_mid_session() {
        let (mut speech, mut queue) = without_host();
        speech.set_host(Purpose::Dictate, true);
        speech.start(&ctrl_space(), String::new());
        assert!(speech.is_holding());

        speech.set_host(Purpose::Dictate, false);
        assert!(!speech.is_holding());
        assert!(speech.passes_through(&shortcuts::Action::SpeechToText));
        assert_eq!(
            sent(&mut queue),
            [
                Hold::Started {
                    session: 1,
                    app_id: String::new()
                },
                Hold::Cancelled(1)
            ]
        );
        assert_eq!(
            speech.key(true, false, Keysym::v, &ctrl(true)),
            KeyOutcome::Pass
        );

        speech.set_host(Purpose::Dictate, true);
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            sent(&mut queue),
            [Hold::Started {
                session: 2,
                app_id: String::new()
            }]
        );
    }

    #[test]
    fn a_host_leaving_between_holds_announces_nothing() {
        let (mut speech, mut queue) = speech();
        speech.set_host(Purpose::Dictate, false);
        assert!(sent(&mut queue).is_empty());
    }

    #[test]
    fn a_hold_over_a_claimed_app_goes_to_it_alone() {
        let (mut speech, mut queue) = speech();
        speech.claims.add("inc.kora.Game", ":1.7");
        speech.start(&ctrl_space(), "inc.kora.Game".into());
        speech.key(false, true, Keysym::space, &ctrl(true));
        speech.start(&ctrl_space(), "inc.kora.Mail".into());
        speech.key(true, false, Keysym::Escape, &ctrl(true));
        let step = |hold, inline| Step {
            hold,
            purpose: Purpose::Dictate,
            inline,
        };
        let started = |session, app_id: &str| Hold::Started {
            session,
            app_id: app_id.into(),
        };
        assert_eq!(
            steps(&mut queue),
            [
                step(started(1, "inc.kora.Game"), true),
                step(Hold::Finished(1), true),
                step(started(2, "inc.kora.Mail"), false),
                step(Hold::Cancelled(2), false),
            ]
        );
    }

    /// A host leaving mid-hold cancels a claimed hold where it started, too.
    #[test]
    fn a_claimed_hold_is_cancelled_inline_when_the_host_goes() {
        let (mut speech, mut queue) = speech();
        speech.claims.add("inc.kora.Game", ":1.7");
        speech.start(&ctrl_space(), "inc.kora.Game".into());
        speech.set_host(Purpose::Dictate, false);
        let inline: Vec<bool> = steps(&mut queue).iter().map(|s| s.inline).collect();
        assert_eq!(inline, [true, true]);
    }

    /// The claim does not take the binding: with no host, Ctrl+Space stays the app's.
    #[test]
    fn without_a_host_a_claimed_app_still_gets_the_key() {
        let (mut speech, mut queue) = without_host();
        speech.claims.add("inc.kora.Game", ":1.7");
        assert!(speech.passes_through(&shortcuts::Action::SpeechToText));
        speech.start(&ctrl_space(), "inc.kora.Game".into());
        assert!(!speech.is_holding());
        assert!(sent(&mut queue).is_empty());
    }

    const SPACE: u32 = 65;
    const CTRL: u32 = 37;

    fn space_down() -> Press {
        Press {
            code: Keycode::new(SPACE),
            time: InputTime::from_millis(100),
        }
    }

    fn key(code: u32) -> Keycode {
        Keycode::new(code)
    }

    /// Ctrl+Space tapped in an editor: the app gets the press, then the release, once
    /// each, and nobody is told to listen.
    #[test]
    fn a_short_press_goes_to_the_app_and_starts_nothing() {
        let (mut speech, mut queue) = speech();
        assert!(
            speech
                .press(&ctrl_space(), "dev.zed.Zed".into(), space_down())
                .is_some()
        );
        assert!(!speech.is_holding(), "a press is not yet a hold");

        // Its release: the press is handed over first, and the release is no hold's.
        assert_eq!(
            speech.waiting_key(key(SPACE), false),
            Waited::Tap(space_down())
        );
        assert_eq!(
            speech.key(false, true, Keysym::space, &ctrl(true)),
            KeyOutcome::Pass
        );
        assert_eq!(speech.waiting_key(key(CTRL), false), Waited::Kept);
        assert!(sent(&mut queue).is_empty());
    }

    /// Held past the wait: the hold starts, and the app is handed neither the press nor
    /// anything after it.
    #[test]
    fn a_press_held_long_enough_starts_a_hold_the_app_never_sees() {
        let (mut speech, mut queue) = speech();
        let wait = speech
            .press(&ctrl_space(), "inc.kora.Mail".into(), space_down())
            .unwrap();
        assert_eq!(speech.held(wait), Waited::Kept);
        assert!(speech.is_holding());
        assert_eq!(speech.waiting_key(key(SPACE), false), Waited::Kept);
        speech.key(false, true, Keysym::space, &ctrl(true));
        assert_eq!(
            sent(&mut queue),
            [
                Hold::Started {
                    session: 1,
                    app_id: "inc.kora.Mail".into()
                },
                Hold::Finished(1)
            ]
        );
    }

    /// A repeat of the key is neither a tap while it waits nor anything during the hold.
    #[test]
    fn a_repeat_of_the_key_never_reaches_the_app() {
        let (mut speech, mut queue) = speech();
        let wait = speech
            .press(&ctrl_space(), String::new(), space_down())
            .unwrap();
        assert_eq!(speech.waiting_key(key(SPACE), true), Waited::Kept);
        assert!(sent(&mut queue).is_empty());
        assert_eq!(
            speech.held(wait),
            Waited::Kept,
            "the repeat kept it waiting"
        );
        assert_eq!(speech.waiting_key(key(SPACE), true), Waited::Kept);
        assert_eq!(
            speech.key(true, true, Keysym::space, &ctrl(true)),
            KeyOutcome::Swallow
        );
        assert_eq!(sent(&mut queue).len(), 1, "one hold, started once");
    }

    /// Ctrl let go before Space, or another key typed: the press goes to the app ahead
    /// of that key, so the app sees them in the order they were typed.
    #[test]
    fn a_modifier_let_go_or_another_key_hands_the_press_over_first() {
        let (mut speech, mut queue) = speech();
        speech.press(&ctrl_space(), String::new(), space_down());
        assert_eq!(
            speech.waiting_key(key(CTRL), false),
            Waited::Tap(space_down())
        );
        let wait = speech.press(&ctrl_space(), String::new(), space_down());
        assert_eq!(speech.waiting_key(key(38), true), Waited::Tap(space_down()));
        // The first press's timer must not start a hold for a press already handed over.
        assert_eq!(speech.held(wait.unwrap()), Waited::Kept);
        assert!(!speech.is_holding());
        assert!(sent(&mut queue).is_empty());
    }

    #[test]
    fn the_timer_of_an_earlier_press_does_not_start_the_next_one() {
        let (mut speech, mut queue) = speech();
        let first = speech
            .press(&ctrl_space(), String::new(), space_down())
            .unwrap();
        speech.waiting_key(key(SPACE), false);
        let second = speech
            .press(&ctrl_space(), String::new(), space_down())
            .unwrap();
        assert_eq!(speech.held(first), Waited::Kept);
        assert!(!speech.is_holding());
        assert_eq!(speech.held(second), Waited::Kept);
        assert!(speech.is_holding());
        assert_eq!(sent(&mut queue).len(), 1);
    }

    /// The key was withheld for a host that then left: it must not be lost.
    #[test]
    fn the_host_leaving_during_the_wait_leaves_the_press_to_the_app() {
        let (mut speech, mut queue) = speech();
        let wait = speech
            .press(&ctrl_space(), String::new(), space_down())
            .unwrap();
        speech.set_host(Purpose::Dictate, false);
        assert_eq!(speech.held(wait), Waited::Tap(space_down()));
        assert!(!speech.is_holding());
        assert!(sent(&mut queue).is_empty());
    }

    #[test]
    fn nothing_waits_without_a_host_or_during_a_hold() {
        let (mut speech, _queue) = without_host();
        assert_eq!(
            speech.press(&ctrl_space(), String::new(), space_down()),
            None
        );
        speech.set_host(Purpose::Dictate, true);
        speech.start(&ctrl_space(), String::new());
        assert_eq!(
            speech.press(&ctrl_space(), String::new(), space_down()),
            None
        );
        assert_eq!(speech.waiting_key(key(SPACE), false), Waited::Kept);
    }

    fn asking() -> (SpeechToText, Queue) {
        let (mut speech, queue) = without_host();
        speech.set_host(Purpose::Ask, true);
        (speech, queue)
    }

    fn super_alt_space() -> shortcuts::Binding {
        shortcuts::Binding::from_str("Super+Alt+space").unwrap()
    }

    fn super_alt(logo: bool, alt: bool) -> ModifiersState {
        ModifiersState {
            logo,
            alt,
            ..Default::default()
        }
    }

    /// Whichever key comes up first, the question is finished once.
    #[test]
    fn letting_go_of_any_key_finishes_a_question() {
        for (binding_key, sym, left) in [
            (true, Keysym::space, super_alt(true, true)),
            (false, Keysym::Super_L, super_alt(false, true)),
            (false, Keysym::Alt_L, super_alt(true, false)),
        ] {
            let (mut speech, mut queue) = asking();
            speech.ask(&super_alt_space(), String::new());
            assert!(speech.is_holding(), "listening starts on the press");
            speech.key(false, binding_key, sym, &left);
            speech.key(false, false, Keysym::Alt_L, &super_alt(false, false));
            let steps = steps(&mut queue);
            assert!(steps.iter().all(|step| step.purpose == Purpose::Ask));
            assert_eq!(steps.len(), 2);
            assert_eq!(steps[1].hold, Hold::Finished(1));
        }
    }

    /// An app that dictates into its own field never gets a question.
    #[test]
    fn a_question_ignores_an_apps_claim() {
        let (events, mut queue) = futures_channel::mpsc::unbounded();
        let claims = InlineClaims::default();
        let mut speech = SpeechToText::with_events(events, claims.clone());
        speech.set_host(Purpose::Dictate, true);
        speech.set_host(Purpose::Ask, true);
        claims.add("inc.kora.Write", ":1.7");

        speech.ask(&super_alt_space(), "inc.kora.Write".into());
        speech.cancel();
        speech.start(&ctrl_space(), "inc.kora.Write".into());
        let went: Vec<_> = steps(&mut queue)
            .iter()
            .map(|step| (step.purpose, step.inline))
            .collect();
        assert_eq!(
            went,
            [
                (Purpose::Ask, false),
                (Purpose::Ask, false),
                (Purpose::Dictate, true)
            ]
        );
    }

    /// Each binding is ours only while its own host is there.
    #[test]
    fn each_binding_waits_for_its_own_host() {
        let (mut speech, mut queue) = speech();
        assert!(!speech.passes_through(&shortcuts::Action::SpeechToText));
        assert!(speech.passes_through(&shortcuts::Action::AskKoraByVoice));
        speech.ask(&super_alt_space(), String::new());
        assert!(!speech.is_holding());

        speech.set_host(Purpose::Ask, true);
        assert!(!speech.passes_through(&shortcuts::Action::AskKoraByVoice));
        speech.ask(&super_alt_space(), String::new());
        speech.set_host(Purpose::Dictate, false);
        assert!(speech.is_holding(), "dictation leaving is not its end");
        speech.set_host(Purpose::Ask, false);
        assert!(!speech.is_holding());
        assert_eq!(sent(&mut queue).last(), Some(&Hold::Cancelled(1)));
    }

    #[test]
    fn escape_calls_a_question_off_and_a_repeat_does_not() {
        let (mut speech, mut queue) = asking();
        speech.ask(&super_alt_space(), String::new());
        let held = super_alt(true, true);
        assert_eq!(
            speech.key(true, true, Keysym::space, &held),
            KeyOutcome::Swallow
        );
        assert!(speech.is_holding());
        assert_eq!(
            speech.key(true, false, Keysym::Escape, &held),
            KeyOutcome::Swallow
        );
        assert_eq!(sent(&mut queue).last(), Some(&Hold::Cancelled(1)));
    }
}
