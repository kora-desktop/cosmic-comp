// SPDX-License-Identifier: GPL-3.0-only

//! A drag held still over a window behind others raises it, so a file can reach
//! a covered window; the drop focuses the window that took it. Passing over
//! windows changes nothing, and focus never moves mid-drag. A capture's drag
//! also tells the preview which app under the pointer takes it.

use std::any::Any;
use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use calloop::{
    LoopHandle, RegistrationToken,
    ping::{Ping, PingSource, make_ping},
    timer::{TimeoutAction, Timer},
};
use futures_channel::mpsc::UnboundedSender;
use smithay::reexports::wayland_server::{Client, Resource, protocol::wl_surface::WlSurface};
use smithay::{
    input::{
        Seat, SeatHandler,
        dnd::{DndAction, Source, SourceMetadata},
    },
    output::Output,
    utils::{IsAlive, Point, SERIAL_COUNTER},
};

use crate::{
    handed_files::{DROP_HOLD, Dragged, Hander},
    shell::{Shell, focus::target::KeyboardFocusTarget},
    state::State,
    utils::prelude::*,
};

/// How long the pointer rests before the window under it comes forward.
pub const HOLD: Duration = Duration::from_millis(650);
/// Movement within this many pixels still counts as resting.
const SLOP: f64 = 6.0;

/// The type the capture preview offers; only its drags name the app under them.
pub const CAPTURE_MIME: &str = "application/x-kora-capture";

#[derive(Default)]
struct Hover {
    dragging: bool,
    pending: Option<Pending>,
    naming: Option<Naming>,
    /// The drag's file list, when it has one to hand over at the drop.
    list: Option<List>,
}

/// A capture drag's ghost label and the channel that carries it to the preview.
pub(crate) struct Naming {
    accepted: Arc<AtomicBool>,
    token: RegistrationToken,
    app_id: Option<String>,
    label: DropLabel,
    tell: UnboundedSender<String>,
}

/// What the ghost reads: the app under the pointer, once that app accepts the drag.
#[derive(Debug, Default)]
struct DropLabel {
    app: Option<String>,
    accepted: bool,
    shown: Option<String>,
}

impl DropLabel {
    /// The name to show when it changed, `""` for none.
    fn update(&mut self) -> Option<String> {
        let now = self.app.clone().filter(|_| self.accepted);
        if now == self.shown {
            return None;
        }
        self.shown.clone_from(&now);
        Some(now.unwrap_or_default())
    }
}

/// A drag's file list: who wrote it, and how to ask its source for it at the drop.
struct List {
    from: Hander,
    writer: Client,
    mime: &'static str,
    fetch: Box<dyn Fn(OwnedFd)>,
    dragged: Arc<Dragged>,
}

/// The drag's source, which also hears whether the target under the pointer accepts it.
pub struct Watched<S> {
    inner: Arc<S>,
    accepted: Arc<AtomicBool>,
    ping: Option<Ping>,
    dragged: Arc<Dragged>,
}

impl<S: IsAlive> IsAlive for Watched<S> {
    fn alive(&self) -> bool {
        self.inner.alive()
    }
}

impl<S: Source> Source for Watched<S> {
    fn is_client_local(&self, target: &dyn Any) -> bool {
        self.inner.is_client_local(target)
    }

    fn metadata(&self) -> Option<SourceMetadata> {
        self.inner.metadata()
    }

    fn accepted(&self, mime_type: Option<String>) {
        self.accepted.store(mime_type.is_some(), Ordering::Relaxed);
        self.inner.accepted(mime_type);
        if let Some(ping) = &self.ping {
            ping.ping();
        }
    }

    fn choose_action(&self, action: DndAction) {
        self.inner.choose_action(action);
    }

    fn send(&self, mime_type: &str, fd: OwnedFd) {
        if crate::handed_files::is_file_list(mime_type) {
            crate::handed_files::read(&self.dragged, fd, |fd| self.inner.send(mime_type, fd));
        } else {
            self.inner.send(mime_type, fd);
        }
    }

    fn drop_performed(&self) {
        self.inner.drop_performed();
    }

    fn cancel(&self) {
        self.inner.cancel();
    }

    fn finished(&self) {
        self.inner.finished();
    }
}

pub(crate) struct Pending {
    target: KeyboardFocusTarget,
    at: Point<f64, Global>,
    token: RegistrationToken,
}

fn with<D: SeatHandler, R>(seat: &Seat<D>, f: impl FnOnce(&mut Hover) -> R) -> R {
    seat.user_data()
        .insert_if_missing(RefCell::<Hover>::default);
    let cell = seat.user_data().get::<RefCell<Hover>>().unwrap();
    f(&mut cell.borrow_mut())
}

/// A drag began on `seat`. `writer` is the client whose file list it carries, when the press
/// landed on it. A capture's drag is watched so the preview can name its target.
pub fn started<S: Source>(
    state: &mut State,
    seat: &Seat<State>,
    source: S,
    writer: Option<Client>,
) -> Watched<S> {
    let accepted = Arc::new(AtomicBool::new(false));
    let capture = source
        .metadata()
        .is_some_and(|metadata| metadata.mime_types.iter().any(|m| m == CAPTURE_MIME));
    let mut ping = None;
    let naming = capture
        .then(|| watch(state, seat, &accepted, &mut ping))
        .flatten();
    let writer = writer.and_then(|writer| Some((crate::handed_files::hander_of(&writer)?, writer)));
    let (watched, old) = carry(seat, source, writer, accepted, ping, naming);
    if let Some(old) = old {
        state.common.event_loop_handle.remove(old.token);
    }
    watched
}

/// Keep what the drag of `source` on `seat` carries: its file list when `writer` names who
/// wrote it, and `naming` for a capture. Gives back the last drag's naming to stop.
pub(crate) fn carry<D: SeatHandler, S: Source>(
    seat: &Seat<D>,
    source: S,
    writer: Option<(Hander, Client)>,
    accepted: Arc<AtomicBool>,
    ping: Option<Ping>,
    naming: Option<Naming>,
) -> (Watched<S>, Option<Naming>) {
    let metadata = source.metadata();
    let inner = Arc::new(source);
    let dragged = Arc::new(Dragged::default());
    let list = writer.and_then(|(from, writer)| {
        let mime = crate::handed_files::file_list_of(&metadata?.mime_types)?;
        let source = inner.clone();
        Some(List {
            from,
            writer,
            mime,
            fetch: Box::new(move |fd| source.send(mime, fd)),
            dragged: dragged.clone(),
        })
    });
    let old = with(seat, |hover| {
        hover.dragging = true;
        hover.list = list;
        std::mem::replace(&mut hover.naming, naming)
    });
    let watched = Watched {
        inner,
        accepted,
        ping,
        dragged,
    };
    (watched, old)
}

/// A drop the target accepted is about to reach `surface`: its file list is handed over from
/// what the source offers. Whether the drop is kept for that, as it is from a target that read
/// the list while the drag hovered: `deliver` then sends it, and the leave when told to.
pub fn dropped_on(
    state: &mut State,
    seat: &Seat<State>,
    surface: &WlSurface,
    deliver: impl FnOnce(&mut State, bool) + 'static,
) -> bool {
    let Some(list) = with(seat, |hover| hover.list.take()) else {
        return false;
    };
    // An app dropping on itself gains nothing.
    let Some(to) = surface.client().filter(|to| to.id() != list.writer.id()) else {
        return false;
    };
    let Some(ends) = crate::handed_files::ends(Some(&list.from), &to) else {
        return false;
    };
    let Ok((told, heard)) = make_ping() else {
        return false;
    };
    let bus = state.common.dbus_state.session();
    let peeked = crate::handed_files::at_drop(
        ends,
        list.mime,
        &list.dragged,
        &list.fetch,
        move |ends, uris, how| crate::handed_files::tell_registry(bus, ends, uris, how),
        move || told.ping(),
    );
    let handle = state.common.event_loop_handle.clone();
    peeked && keep(state, &handle, seat, surface, heard, Box::new(deliver))
}

/// A drop kept from its target until the registry heard of its files.
struct Kept<D> {
    surface: WlSurface,
    /// Sends the drop, and the leave after it when the target was not told of it yet.
    deliver: Box<dyn FnOnce(&mut D, bool)>,
    left: bool,
    heard: RegistrationToken,
    late: RegistrationToken,
}

type KeptDrop<D> = RefCell<Option<Kept<D>>>;

/// Keep the drop on `surface` until `heard` fires or [`DROP_HOLD`] passes, whichever is
/// first: the event loop sends it on, so nothing waits here. False when it cannot be kept.
pub(crate) fn keep<D: SeatHandler>(
    state: &mut D,
    handle: &LoopHandle<'static, D>,
    seat: &Seat<D>,
    surface: &WlSurface,
    heard: PingSource,
    deliver: Box<dyn FnOnce(&mut D, bool)>,
) -> bool {
    // A drop still kept from a moment ago goes first.
    release(state, handle, seat, None);
    let (held, loop_handle) = (seat.clone(), handle.clone());
    let Ok(heard) = handle.insert_source(heard, move |_, _, state| {
        release(state, &loop_handle, &held, Some(Released::Heard))
    }) else {
        return false;
    };
    let (held, loop_handle) = (seat.clone(), handle.clone());
    let late = handle.insert_source(Timer::from_duration(DROP_HOLD), move |_, _, state| {
        release(state, &loop_handle, &held, Some(Released::Late));
        TimeoutAction::Drop
    });
    let Ok(late) = late else {
        handle.remove(heard);
        return false;
    };
    seat.user_data().insert_if_missing(KeptDrop::<D>::default);
    let kept = Kept {
        surface: surface.clone(),
        deliver,
        left: false,
        heard,
        late,
    };
    *seat.user_data().get::<KeptDrop<D>>().unwrap().borrow_mut() = Some(kept);
    true
}

/// What sends a kept drop on. Each is an event source that must not remove itself.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Released {
    Heard,
    Late,
}

fn release<D: SeatHandler>(
    state: &mut D,
    handle: &LoopHandle<'static, D>,
    seat: &Seat<D>,
    by: Option<Released>,
) {
    let kept = seat.user_data().get::<KeptDrop<D>>();
    let Some(kept) = kept.and_then(|kept| kept.borrow_mut().take()) else {
        return;
    };
    if by != Some(Released::Heard) {
        handle.remove(kept.heard);
    }
    if by != Some(Released::Late) {
        handle.remove(kept.late);
    }
    (kept.deliver)(state, kept.left);
}

/// The drag left `surface` on `seat`. Whether that is the leave that follows a kept drop:
/// the target hears of it after the drop, not now.
pub fn leaves_after_kept_drop<D: SeatHandler>(seat: &Seat<D>, surface: &WlSurface) -> bool {
    let kept = seat.user_data().get::<KeptDrop<D>>();
    kept.is_some_and(|kept| {
        let mut kept = kept.borrow_mut();
        let Some(kept) = kept.as_mut().filter(|kept| kept.surface == *surface) else {
            return false;
        };
        !std::mem::replace(&mut kept.left, true)
    })
}

fn watch(
    state: &mut State,
    seat: &Seat<State>,
    accepted: &Arc<AtomicBool>,
    ping: &mut Option<Ping>,
) -> Option<Naming> {
    let (pinger, answers) = make_ping().ok()?;
    let held = seat.clone();
    let token = state
        .common
        .event_loop_handle
        .insert_source(answers, move |_, _, _| refresh(&held))
        .ok()?;
    *ping = Some(pinger);
    Some(Naming {
        accepted: accepted.clone(),
        token,
        app_id: None,
        label: DropLabel::default(),
        tell: state.common.dbus_state.capture_drag_targets(),
    })
}

/// Show the app under the pointer on the ghost once it accepts, and only on change.
fn refresh(seat: &Seat<State>) {
    with(seat, |hover| {
        let Some(naming) = hover.naming.as_mut() else {
            return;
        };
        naming.label.accepted = naming.accepted.load(Ordering::Relaxed);
        if let Some(name) = naming.label.update() {
            let _ = naming.tell.unbounded_send(name);
        }
    });
}

/// The pointer is over `app_id`'s window, or no app's. Read once the grab has moved focus.
fn over_app(state: &mut State, seat: &Seat<State>, app_id: Option<String>) {
    let changed = with(seat, |hover| {
        hover
            .naming
            .as_mut()
            .is_some_and(|naming| naming.app_id != app_id)
    });
    if !changed {
        return;
    }
    let name = app_id
        .as_deref()
        .and_then(crate::utils::screenshot::app_name);
    with(seat, |hover| {
        if let Some(naming) = hover.naming.as_mut() {
            naming.app_id = app_id;
            naming.label.app = name;
        }
    });
    let held = seat.clone();
    state
        .common
        .event_loop_handle
        .insert_idle(move |_| refresh(&held));
}

/// Whether the drag on `seat` carries a file list to hand over at its drop.
#[cfg(test)]
pub(crate) fn carries_list<D: SeatHandler>(seat: &Seat<D>) -> bool {
    with(seat, |hover| hover.list.is_some())
}

/// Whether a drag is in flight on `seat`.
pub fn dragging<D: SeatHandler + 'static>(seat: &Seat<D>) -> bool {
    with(seat, |hover| hover.dragging)
}

/// The drag ended, dropped or not; a pending raise goes with it.
pub fn ended(state: &mut State, seat: &Seat<State>) {
    let (pending, naming) = end(seat);
    if let Some(pending) = pending {
        state.common.event_loop_handle.remove(pending.token);
    }
    if let Some(naming) = naming {
        state.common.event_loop_handle.remove(naming.token);
    }
}

/// Forget the drag that ended on `seat`, and give back what it leaves running. Its list goes
/// too: a drag that never began here, as an X11 app's, must not hand it over at its drop.
pub(crate) fn end<D: SeatHandler>(seat: &Seat<D>) -> (Option<Pending>, Option<Naming>) {
    with(seat, |hover| {
        hover.dragging = false;
        hover.list = None;
        (hover.pending.take(), hover.naming.take())
    })
}

/// The pointer moved under a grab. While dragging, a rest over a window
/// that is not in front starts the clock; moving on restarts it.
pub fn moved(state: &mut State, seat: &Seat<State>, position: Point<f64, Global>, output: &Output) {
    if !with(seat, |hover| hover.dragging) {
        return;
    }
    let under = {
        let shell = state.common.shell.read();
        State::element_under(position, output, &shell, seat)
    };
    let app_id = match &under {
        Some(KeyboardFocusTarget::Element(mapped)) => Some(mapped.active_window().app_id()),
        _ => None,
    };
    over_app(state, seat, app_id.filter(|id| !id.is_empty()));
    let focused = seat.get_keyboard().and_then(|k| k.current_focus());
    let target = under
        .filter(|t| matches!(t, KeyboardFocusTarget::Element(_)) && Some(t) != focused.as_ref());
    let resting = with(seat, |hover| {
        hover.pending.as_ref().is_some_and(|p| {
            Some(&p.target) == target.as_ref()
                && (p.at.x - position.x).hypot(p.at.y - position.y) <= SLOP
        })
    });
    if resting {
        return;
    }
    if let Some(old) = with(seat, |hover| hover.pending.take()) {
        state.common.event_loop_handle.remove(old.token);
    }
    let Some(target) = target else {
        return;
    };
    let held = seat.clone();
    let raised = target.clone();
    let token = state.common.event_loop_handle.insert_source(
        Timer::from_duration(HOLD),
        move |_, _, state| {
            let still = with(&held, |hover| {
                let pending = hover.pending.take();
                hover.dragging && pending.is_some_and(|p| p.target == raised)
            });
            if let (true, KeyboardFocusTarget::Element(mapped)) = (still, &raised) {
                // Focus waits for the drop: a focus change mid-drag ends the drag.
                state.common.shell.write().raise_without_focus(mapped);
                for output in state
                    .common
                    .shell
                    .read()
                    .outputs()
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    state.backend.schedule_render(&output);
                }
            }
            TimeoutAction::Drop
        },
    );
    let Ok(token) = token else {
        return;
    };
    with(seat, |hover| {
        hover.pending = Some(Pending {
            target,
            at: position,
            token,
        })
    });
}

/// A drop landed at `position`: the window under it takes focus.
pub fn dropped(state: &mut State, seat: &Seat<State>, position: Point<f64, Global>) {
    ended(state, seat);
    let output = seat.active_output();
    let under = {
        let shell = state.common.shell.read();
        State::element_under(position, &output, &shell, seat)
    };
    if let Some(target @ KeyboardFocusTarget::Element(_)) = under {
        Shell::set_focus(
            state,
            Some(&target),
            seat,
            Some(SERIAL_COUNTER.next_serial()),
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn label(app: Option<&str>, accepted: bool, shown: Option<&str>) -> DropLabel {
        DropLabel {
            app: app.map(str::to_owned),
            accepted,
            shown: shown.map(str::to_owned),
        }
    }

    #[test]
    fn names_the_app_once_it_accepts() {
        let mut over = label(Some("Explorer"), false, None);
        assert_eq!(over.update(), None);
        over.accepted = true;
        assert_eq!(over.update().as_deref(), Some("Explorer"));
        assert_eq!(over.update(), None, "only a change is sent");
    }

    #[test]
    fn a_refusing_window_or_the_shell_names_nothing() {
        let mut over = label(Some("Explorer"), true, Some("Explorer"));
        over.accepted = false;
        assert_eq!(over.update().as_deref(), Some(""));
        let mut shell = label(None, true, Some("Slate"));
        assert_eq!(shell.update().as_deref(), Some(""));
    }

    #[test]
    fn moving_between_apps_renames() {
        let mut over = label(Some("Slate"), true, Some("Explorer"));
        assert_eq!(over.update().as_deref(), Some("Slate"));
    }

    struct Fake(Arc<AtomicBool>);

    impl IsAlive for Fake {
        fn alive(&self) -> bool {
            true
        }
    }

    impl Source for Fake {
        fn metadata(&self) -> Option<SourceMetadata> {
            None
        }
        fn accepted(&self, mime_type: Option<String>) {
            self.0.store(mime_type.is_some(), Ordering::Relaxed);
        }
        fn choose_action(&self, _: DndAction) {}
        fn send(&self, _: &str, _: OwnedFd) {}
        fn drop_performed(&self) {}
        fn cancel(&self) {}
        fn finished(&self) {}
    }

    #[test]
    fn the_source_still_hears_what_the_target_accepts() {
        let heard = Arc::new(AtomicBool::new(false));
        let (ping, _answers) = make_ping().unwrap();
        let watched = Watched {
            inner: Arc::new(Fake(heard.clone())),
            accepted: Arc::new(AtomicBool::new(false)),
            ping: Some(ping),
            dragged: Arc::default(),
        };
        watched.accepted(Some(CAPTURE_MIME.to_owned()));
        assert!(heard.load(Ordering::Relaxed));
        assert!(watched.accepted.load(Ordering::Relaxed));
        watched.accepted(None);
        assert!(!heard.load(Ordering::Relaxed));
        assert!(!watched.accepted.load(Ordering::Relaxed));
    }

    /// A source that writes one file list.
    struct Lists;

    impl IsAlive for Lists {
        fn alive(&self) -> bool {
            true
        }
    }

    impl Source for Lists {
        fn metadata(&self) -> Option<SourceMetadata> {
            None
        }
        fn accepted(&self, _: Option<String>) {}
        fn choose_action(&self, _: DndAction) {}
        fn send(&self, _: &str, fd: OwnedFd) {
            use std::io::Write;
            std::fs::File::from(fd).write_all(b"file:///a\n").unwrap();
        }
        fn drop_performed(&self) {}
        fn cancel(&self) {}
        fn finished(&self) {}
    }

    /// A file list read while the drag hovers goes straight from the source to the target.
    #[test]
    fn a_hovering_drags_file_list_reaches_the_target() {
        use smithay::reexports::rustix::pipe::{PipeFlags, pipe_with};
        use std::io::Read;
        let watched = Watched {
            inner: Arc::new(Lists),
            accepted: Arc::default(),
            ping: None,
            dragged: Arc::default(),
        };
        let (read, write) = pipe_with(PipeFlags::CLOEXEC).unwrap();
        watched.send("text/uri-list", write);
        let mut got = String::new();
        std::fs::File::from(read).read_to_string(&mut got).unwrap();
        assert_eq!(got, "file:///a\n");
    }
}
