//! The halo's Record: a window's recording through kora-capture-engine.
//!
//! The compositor never owns the recorder process. It asks
//! `inc.kora.CaptureEngine1` to start and stop, keeps the recording id on the
//! window so the halo can show it, and hears every ending through
//! `RecordingStopped` — the halo's own stop and a window that closed alike.
//!
//! The capture app, when there is one, starts it instead, by the person's choices.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::utils::IsAlive;
use tracing::{info, warn};

use crate::{
    dbus::{
        capture::{Button, StopFailure, StopReply, Taken},
        notifications::{Notification, Target, Tone},
    },
    fl,
    shell::element::{CosmicSurface, surface::Recording},
    state::State,
    utils::captures::{self, CaptureKind},
    wayland::{
        handlers::image_copy_capture::WindowCapture,
        protocols::toplevel_info::{foreign_toplevel_identifier, mapped_toplevel_identifier},
    },
};

/// A freedesktop icon name for the toasts.
const NOTIFICATION_ICON: &str = "media-record";
const NOTIFICATION_TIMEOUT_MS: i32 = 5000;

/// What a press on the halo's Record does.
#[derive(Debug, PartialEq, Eq)]
enum Press {
    Nothing,
    Start,
    Stop,
}

/// A press while a start or stop is on the bus would only be refused, and one
/// just after the halo's own stop is the second click of a double-click: the
/// engine can answer a stop in a few milliseconds, well inside that window.
fn press(
    recording: &Recording,
    stop_on_bus: bool,
    stop_pressed: Option<Instant>,
    now: Instant,
) -> Press {
    match recording {
        Recording::Asked | Recording::Starting => Press::Nothing,
        Recording::Idle
            if stop_pressed.is_some_and(|at| {
                now.saturating_duration_since(at) < crate::input::DOUBLE_CLICK
            }) =>
        {
            Press::Nothing
        }
        Recording::Idle => Press::Start,
        Recording::Watched { .. } | Recording::Active { .. } if stop_on_bus => Press::Nothing,
        Recording::Watched { .. } | Recording::Active { .. } => Press::Stop,
    }
}

/// Start recording `surface`, or stop the recording it has.
pub fn toggle(state: &mut State, surface: &CosmicSurface) {
    let recording = surface.recording();
    let stop_on_bus = match &recording {
        Recording::Watched { id } | Recording::Active { id, .. } => {
            state.common.recording_stops.contains(id)
        }
        Recording::Idle | Recording::Asked | Recording::Starting => false,
    };
    let now = Instant::now();
    match press(&recording, stop_on_bus, surface.halo_stop_pressed(), now) {
        Press::Nothing => return,
        Press::Start => return start(state, surface),
        Press::Stop => surface.set_halo_stop_pressed(now),
    }
    match recording {
        Recording::Idle | Recording::Asked | Recording::Starting => {}
        // The app that started it hears RecordingStopped and files the result.
        Recording::Watched { id } => {
            let surface = surface.clone();
            stop(state, id, move |state, reply| {
                if let Err(StopFailure::Failed(error)) = reply {
                    warn!(%error, "Failed to stop another app's recording");
                    fail(state, error.clone(), None);
                }
                surface.set_recording(Recording::Idle);
                refresh_halo(state, &surface);
            });
        }
        Recording::Active { id, since, .. } => {
            let surface = surface.clone();
            let stopping = id.clone();
            stop(state, id, move |state, reply| {
                // The recorder's RecordingStopped may have landed first
                // and already cleared and announced it; one toast, not two.
                if !carries(&surface, &stopping) {
                    return;
                }
                match reply {
                    Ok(path) => {
                        state.common.unfiled_recordings.take(&stopping);
                        finished(state, &surface, path, since);
                    }
                    // It ended unannounced; there is no file to point at.
                    Err(StopFailure::NoSuchRecording) => {
                        surface.set_recording(Recording::Idle);
                        refresh_halo(state, &surface);
                    }
                    Err(StopFailure::Failed(error)) => {
                        warn!(%error, "Failed to stop the recording");
                        surface.set_recording(Recording::Idle);
                        refresh_halo(state, &surface);
                        let folder = captures::Destination::for_surface(
                            state,
                            &surface,
                            CaptureKind::Recording,
                        );
                        fail(state, error.clone(), folder);
                    }
                }
            });
        }
    }
}

/// The engine promises an answer within about 21 s; past this a stop is
/// given up, so a silent engine cannot keep the next press ignored.
const STOP_ANSWER_WITHIN: Duration = Duration::from_secs(30);

type StopWaiter = Box<dyn FnOnce(&mut State, &StopReply)>;

/// Stop `id` once however many ask while it is on the bus; each asker hears
/// the one answer.
fn stop(state: &mut State, id: String, done: impl FnOnce(&mut State, &StopReply) + 'static) {
    if !state.common.recording_stops.join(&id, Box::new(done)) {
        return;
    }
    let late = id.clone();
    let timer = state
        .common
        .event_loop_handle
        .insert_source(
            Timer::from_duration(STOP_ANSWER_WITHIN),
            move |_, _, state| {
                warn!(id = %late, "The recorder did not answer a stop");
                // This timer goes by returning Drop, not through `answer`.
                state.common.recording_stops.set_timer(&late, None);
                let reply = Err(StopFailure::Failed("the recorder did not answer".into()));
                answer(state, &late, &reply);
                TimeoutAction::Drop
            },
        )
        .ok();
    state.common.recording_stops.set_timer(&id, timer);
    state
        .common
        .dbus_state
        .stop_recording(id.clone(), move |state, reply| answer(state, &id, &reply));
}

fn answer(state: &mut State, id: &str, reply: &StopReply) {
    let (waiters, timer) = state.common.recording_stops.finish(id);
    if let Some(timer) = timer {
        state.common.event_loop_handle.remove(timer);
    }
    if *reply == Err(StopFailure::NoSuchRecording) {
        info!(%id, "The recorder has no such recording; taking it as ended");
        state.common.unfiled_recordings.take(id);
        state.common.dbus_state.forget_recording(id.to_owned());
    }
    for waiter in waiters {
        waiter(state, reply);
    }
}

/// Stops on the bus, by recording id.
#[derive(Default)]
pub struct RecordingStops(InFlight<StopWaiter>);

impl std::fmt::Debug for RecordingStops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.0.keys()).finish()
    }
}

impl RecordingStops {
    fn contains(&self, id: &str) -> bool {
        self.0.0.contains_key(id)
    }

    fn join(&mut self, id: &str, waiter: StopWaiter) -> bool {
        self.0.join(id, waiter)
    }

    fn set_timer(&mut self, id: &str, timer: Option<RegistrationToken>) {
        if let Some(pending) = self.0.0.get_mut(id) {
            pending.1 = timer;
        }
    }

    fn finish(&mut self, id: &str) -> (Vec<StopWaiter>, Option<RegistrationToken>) {
        self.0.finish(id)
    }
}

/// Requests on the bus by id, each with whoever waits on it and its deadline.
struct InFlight<W>(HashMap<String, (Vec<W>, Option<RegistrationToken>)>);

impl<W> Default for InFlight<W> {
    fn default() -> Self {
        Self(HashMap::new())
    }
}

impl<W> InFlight<W> {
    /// Wait on `id`; true when nothing was, so the request has to be sent.
    fn join(&mut self, id: &str, waiter: W) -> bool {
        match self.0.get_mut(id) {
            Some((waiters, _)) => {
                waiters.push(waiter);
                false
            }
            None => {
                self.0.insert(id.to_owned(), (vec![waiter], None));
                true
            }
        }
    }

    fn finish(&mut self, id: &str) -> (Vec<W>, Option<RegistrationToken>) {
        self.0.remove(id).unwrap_or_default()
    }
}

/// Who asked, for how a failure or a start is told.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
    Halo,
    Game,
}

/// kora-capture-engine's audio id for what the default output plays.
const OUTPUT_SOUND: &str = "output";

impl Caller {
    /// A game is recorded with what it plays; the halo's window recordings stay silent.
    fn audio(self) -> Option<String> {
        (self == Caller::Game).then(|| OUTPUT_SOUND.to_owned())
    }
}

/// Offer it to the capture app, and record it here when nobody takes it.
fn start(state: &mut State, surface: &CosmicSurface) {
    let Some(identifier) = foreign_toplevel_identifier(surface) else {
        return start_here(state, surface);
    };
    surface.set_recording(Recording::Asked);
    refresh_halo(state, surface);
    let app_id = surface.app_id();
    let surface = surface.clone();
    let done = move |state: &mut State, taken| {
        // The recorder said that it started, or the window closed.
        if surface.recording() != Recording::Asked || !surface.alive() {
            return;
        }
        surface.set_recording(Recording::Idle);
        refresh_halo(state, &surface);
        match taken {
            Taken::Yes => {}
            Taken::No => start_here(state, &surface),
            Taken::Unknown(error) => {
                warn!(%error, "The capture app was told to record and did not say");
                let folder =
                    captures::Destination::for_surface(state, &surface, CaptureKind::Recording);
                fail(state, error, folder);
            }
        }
    };
    state
        .common
        .dbus_state
        .offer(Button::Record, identifier, app_id, done);
}

fn start_here(state: &mut State, surface: &CosmicSurface) {
    let folder = captures::Destination::for_surface(state, surface, CaptureKind::Recording);
    begin(state, surface, Caller::Halo, |state, result| {
        if let Err(error) = result {
            fail(state, error, folder);
        }
    });
}

/// Record the game on screen for game mode's launcher, through the halo's path.
/// `done` gets a [`failure_code`] or nothing.
pub fn start_game(
    state: &mut State,
    surface: &CosmicSurface,
    done: impl FnOnce(&mut State, Result<(), String>) + 'static,
) {
    if surface.recording() != Recording::Idle {
        done(state, Ok(()));
        return;
    }
    begin(state, surface, Caller::Game, move |state, result| {
        done(
            state,
            result.map_err(|error| failure_code(&error).to_owned()),
        );
    });
}

/// Finish every recording the engine lists; `done` gets a [`failure_code`] or
/// nothing. Each file is filed by `RecordingStopped`, as any other ending is.
pub fn stop_all(state: &mut State, done: impl FnOnce(Result<(), String>) + 'static) {
    let ids = state.common.game_mode_bridge.recording_ids();
    if ids.is_empty() {
        done(Ok(()));
        return;
    }
    let tally = std::rc::Rc::new(std::cell::RefCell::new(Tally::new(ids.len())));
    let done = std::rc::Rc::new(std::cell::Cell::new(Some(done)));
    for id in ids {
        let tally = tally.clone();
        let done = done.clone();
        // A stop already on the bus answers this one too.
        stop(state, id, move |_, reply| {
            if let Some(result) = tally.borrow_mut().add(reply)
                && let Some(done) = done.take()
            {
                done(result);
            }
        });
    }
}

/// The answers to [`stop_all`]'s stops, until the last one is in.
struct Tally {
    left: usize,
    result: Result<(), String>,
}

impl Tally {
    fn new(left: usize) -> Self {
        Self {
            left,
            result: Ok(()),
        }
    }

    /// The outcome once every stop has answered. One the engine no longer has
    /// is over, which is what was asked.
    fn add(&mut self, reply: &StopReply) -> Option<Result<(), String>> {
        if let Err(StopFailure::Failed(error)) = reply {
            warn!(%error, "Failed to stop a recording");
            self.result = Err(failure_code(error).to_owned());
        }
        self.left = self.left.saturating_sub(1);
        (self.left == 0).then(|| std::mem::replace(&mut self.result, Ok(())))
    }
}

/// A recording's error as a code a launcher can act on: `no-space`,
/// `no-permission`, `engine-down` or `failed`.
#[must_use]
pub fn failure_code(error: &str) -> &'static str {
    let has = |needle: &str| error.contains(needle);
    if has("No space left") || has("os error 28") || has("ENOSPC") {
        "no-space"
    } else if has("Permission denied") || has("os error 13") || has("AccessDenied") {
        "no-permission"
    } else if has("ServiceUnknown")
        || has("NameHasNoOwner")
        || has("was not provided")
        || has("NoReply")
        || has("the recorder stopped")
    {
        "engine-down"
    } else {
        "failed"
    }
}

/// Room a game's recording needs on its disk before it starts.
const GAME_RECORDING_MIN_FREE: u64 = 512 * 1024 * 1024;

fn short_of_space(dir: &Path) -> bool {
    rustix::fs::statvfs(dir)
        .is_ok_and(|fs| fs.f_bavail.saturating_mul(fs.f_frsize) < GAME_RECORDING_MIN_FREE)
}

fn begin(
    state: &mut State,
    surface: &CosmicSurface,
    caller: Caller,
    report: impl FnOnce(&mut State, Result<(), String>) + 'static,
) {
    let Some(identifier) = foreign_toplevel_identifier(surface) else {
        report(state, Err(fl!("recording-window-not-capturable")));
        return;
    };
    let Some(destination) =
        captures::Destination::for_surface(state, surface, CaptureKind::Recording)
    else {
        report(state, Err("HOME is not set".into()));
        return;
    };
    let path = match destination.partial(&jiff::Zoned::now()) {
        Ok(path) => path,
        Err(err) => {
            report(state, Err(err.to_string()));
            return;
        }
    };
    if caller == Caller::Game && short_of_space(&destination.save_to) {
        report(state, Err("No space left for a recording".into()));
        return;
    }
    write_poster(state, surface, &destination.poster_of(&path));

    surface.set_recording(Recording::Starting);
    refresh_halo(state, surface);
    let app = app_of(surface);
    let surface = surface.clone();
    let path_string = path.to_string_lossy().into_owned();
    state.common.dbus_state.start_recording(
        identifier,
        path_string,
        caller.audio(),
        move |state, reply| match reply {
            Ok(id) => {
                // Only a request still waiting takes the answer; a window
                // closed meanwhile is Idle and its recording ends on its own.
                if surface.recording() == Recording::Starting {
                    let since = std::time::Instant::now();
                    state.common.unfiled_recordings.started(
                        id.clone(),
                        Filing {
                            destination,
                            app,
                            since,
                        },
                    );
                    surface.set_recording(Recording::Active { id, path, since });
                }
                refresh_halo(state, &surface);
                report(state, Ok(()));
            }
            Err(error) => {
                warn!(%error, "Failed to start a recording");
                surface.set_recording(Recording::Idle);
                refresh_halo(state, &surface);
                report(state, Err(error));
            }
        },
    );
}

/// `RecordingStopped` from the recorder: the halo's stop, a window that
/// closed, or a recording that broke.
pub fn stopped(state: &mut State, id: &str, path: &str, error: &str) {
    let filing = state.common.unfiled_recordings.take(id);
    let Some(surface) = surface_recording(state, id) else {
        if let Some(filing) = filing {
            ended_without_window(state, id, &filing, path, error);
        }
        return;
    };
    let since = match surface.recording() {
        Recording::Active { since, .. } => since,
        // Its own app announces how it ended; the halo only lets go.
        Recording::Watched { .. } => {
            surface.set_recording(Recording::Idle);
            refresh_halo(state, &surface);
            return;
        }
        Recording::Idle | Recording::Asked | Recording::Starting => return,
    };
    if error.is_empty() {
        finished(state, &surface, path, since);
    } else {
        warn!(%id, %error, "Recording ended with an error");
        surface.set_recording(Recording::Idle);
        refresh_halo(state, &surface);
        let folder = filing.map(|filing| filing.destination).or_else(|| {
            captures::Destination::for_surface(state, &surface, CaptureKind::Recording)
        });
        fail(state, error.to_owned(), folder);
    }
}

/// The window as the recording starts, for the preview to show. Nothing is
/// lost without it: the preview draws a stand-in.
fn write_poster(state: &mut State, surface: &CosmicSurface, poster: &Path) {
    let poster = poster.to_path_buf();
    if let Some(dir) = poster.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = match std::fs::File::create(&poster) {
        Ok(file) => file,
        Err(err) => return warn!(?err, "Failed to create the recording's poster"),
    };
    let scale = WindowCapture::of(surface, None).scale;
    crate::utils::screenshot::write_window(state, surface, scale, file, move |written| {
        if let Err(err) = written {
            warn!(%err, "Failed to write the recording's poster");
            let _ = std::fs::remove_file(&poster);
        }
    });
}

/// The recording is on disk: hand it to the preview, or file it and say so.
fn finished(state: &mut State, surface: &CosmicSurface, path: &str, since: Instant) {
    surface.set_recording(Recording::Idle);
    refresh_halo(state, surface);
    let path = PathBuf::from(path);
    let Some(destination) =
        captures::Destination::for_surface(state, surface, CaptureKind::Recording)
    else {
        return announce(state, &finish(&path));
    };
    let filing = Filing {
        destination,
        app: app_of(surface),
        since,
    };
    let (handoff, poster) = filing.handoff(&path);
    preview_or_file(state, handoff, poster);
}

/// The game quit or the window closed first: its workspace and name went with
/// it, so this files from what [`begin`] kept.
fn ended_without_window(state: &mut State, id: &str, filing: &Filing, path: &str, error: &str) {
    if error.is_empty() {
        let (handoff, poster) = filing.handoff(Path::new(path));
        preview_or_file(state, handoff, poster);
    } else {
        warn!(%id, %error, "Recording ended with an error after its window closed");
        fail(state, error.to_owned(), Some(filing.destination.clone()));
    }
}

fn app_of(surface: &CosmicSurface) -> String {
    crate::utils::screenshot::app_name(&surface.app_id()).unwrap_or_else(|| surface.title())
}

fn preview_or_file(state: &mut State, handoff: captures::Handoff, poster: Option<PathBuf>) {
    state
        .common
        .dbus_state
        .show_capture(handoff, move |state, handoff| {
            if let Some(poster) = poster {
                let _ = std::fs::remove_file(poster);
            }
            match captures::file_into(&handoff.path, &handoff.save_to) {
                Ok(filed) => announce(state, &filed),
                Err(err) => {
                    warn!(?err, "Failed to file the recording");
                    announce(state, &handoff.path);
                }
            }
        });
}

fn announce(state: &State, path: &Path) {
    let notification = notification(fl!("recording-stopped"), path.display().to_string());
    state.common.dbus_state.system_toast_or(
        fl!("recording-stopped-toast"),
        Tone::Neutral,
        notification,
    );
}

/// What a recording needs to be filed, kept from its start.
#[derive(Debug)]
struct Filing {
    destination: captures::Destination,
    app: String,
    since: Instant,
}

impl Filing {
    fn handoff(&self, path: &Path) -> (captures::Handoff, Option<PathBuf>) {
        let poster = Some(self.destination.poster_of(path)).filter(|p| p.is_file());
        let path = finish(path);
        let length = u64::try_from(self.since.elapsed().as_millis()).unwrap_or(u64::MAX);
        let handoff = self
            .destination
            .handoff(&path, &self.app, poster.as_deref(), Some(length));
        (handoff, poster)
    }
}

/// The finished recording under its own name; the partial one if it cannot be renamed.
fn finish(path: &Path) -> PathBuf {
    captures::finish_partial(path).unwrap_or_else(|err| {
        warn!(?err, "Failed to name the finished recording");
        path.to_path_buf()
    })
}

/// This compositor's recordings not yet ended, by id. Outlives the window, which
/// can be gone by the time the recorder says its recording finished.
#[derive(Debug, Default)]
pub struct UnfiledRecordings(HashMap<String, Filing>);

impl UnfiledRecordings {
    fn started(&mut self, id: String, filing: Filing) {
        self.0.insert(id, filing);
    }

    fn take(&mut self, id: &str) -> Option<Filing> {
        self.0.remove(id)
    }
}

/// `WindowRecordingStarted` from the recorder: another app records the window
/// `identifier`, so its halo shows Record on, as if it had been pressed.
pub fn started_elsewhere(state: &mut State, id: &str, identifier: &str) {
    let Some(surface) = surface_with_identifier(state, identifier) else {
        return;
    };
    // The halo's own request hears the same signal; its answer decides.
    if !matches!(surface.recording(), Recording::Idle | Recording::Asked) {
        return;
    }
    surface.set_recording(Recording::Watched { id: id.to_owned() });
    refresh_halo(state, &surface);
}

/// Whether `surface` is recording as `id` right now.
fn carries(surface: &CosmicSurface, id: &str) -> bool {
    match surface.recording() {
        Recording::Active { id: active, .. } | Recording::Watched { id: active } => active == id,
        Recording::Idle | Recording::Asked | Recording::Starting => false,
    }
}

/// The window the recorder knows as `identifier`, mapped or fullscreen.
pub fn surface_with_identifier(state: &State, identifier: &str) -> Option<CosmicSurface> {
    let named = |surface: &CosmicSurface| {
        foreign_toplevel_identifier(surface)
            .or_else(|| mapped_toplevel_identifier(surface))
            .is_some_and(|known| known == identifier)
    };
    let shell = state.common.shell.read();
    shell
        .mapped()
        .flat_map(|mapped| mapped.windows().map(|(window, _)| window))
        .find(named)
        .or_else(|| {
            shell
                .workspaces()
                .spaces()
                .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                .map(|fullscreen| fullscreen.surface.clone())
                .find(named)
        })
}

/// The window whose recording carries `id`, mapped or fullscreen.
fn surface_recording(state: &State, id: &str) -> Option<CosmicSurface> {
    let shell = state.common.shell.read();
    shell
        .mapped()
        .flat_map(|mapped| mapped.windows().map(|(window, _)| window))
        .find(|surface| carries(surface, id))
        .or_else(|| {
            shell
                .workspaces()
                .spaces()
                .flat_map(|workspace| workspace.get_fullscreen_surfaces())
                .map(|fullscreen| fullscreen.surface.clone())
                .find(|surface| carries(surface, id))
        })
}

/// Redraw the halo so its Record glyph shows the new state.
fn refresh_halo(state: &State, surface: &CosmicSurface) {
    crate::shell::element::window::CosmicWindow::refresh_halo(&state.common.shell.read(), surface);
}

/// A failed recording shows in the shell's error toast (design #354, H10-H11), and
/// reaches the inbox too when the person misses the toast.
fn fail(state: &mut State, error: String, folder: Option<captures::Destination>) {
    let message = failure_message(&error);
    let fallback = notification(fl!("recording-failed"), error.clone());
    let inbox = inbox_notification(error, folder.as_ref());
    crate::utils::missed::fail(state, message, fallback, inbox);
}

/// The failure as the inbox keeps it, opening the recordings' folder when there is one.
fn inbox_notification(error: String, folder: Option<&captures::Destination>) -> Notification {
    let target = folder
        .filter(|destination| destination.save_to.is_dir())
        .map(|destination| {
            let path = destination.seen_inside(&destination.save_to);
            Target {
                kind: "folder",
                name: path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                path: path.to_string_lossy().into_owned(),
                workspace: destination.workspace.clone(),
                label: fl!("recording-open-folder"),
            }
        });
    Notification {
        expire_timeout: -1,
        transient: false,
        target,
        ..notification(fl!("recording-failed"), error)
    }
}

/// The failure and its reason, in the one line a toast has.
fn failure_message(error: &str) -> String {
    if error.is_empty() {
        return fl!("recording-failed");
    }
    fl!("recording-failed-because", reason = error)
}

fn notification(summary: String, body: String) -> Notification {
    Notification {
        app_name: fl!("recording-app-name"),
        app_icon: NOTIFICATION_ICON.to_owned(),
        summary,
        body,
        expire_timeout: NOTIFICATION_TIMEOUT_MS,
        transient: true,
        target: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_toast_carries_its_reason_on_one_line() {
        let message = crate::dbus::notifications::plain(failure_message("No space left"));
        assert_eq!(message, "Recording failed. No space left");
        assert_eq!(failure_message(""), fl!("recording-failed"));
    }

    #[test]
    fn a_missed_failure_opens_the_recordings_folder_in_its_workspace() {
        let home = scratch("missed-failure");
        let destination = captures::Destination::new(
            CaptureKind::Recording,
            &home,
            Some("gameframe"),
            false,
            None,
        );
        std::fs::create_dir_all(&destination.save_to).unwrap();
        let inbox = inbox_notification("No space left".into(), Some(&destination));
        assert!(!inbox.transient);
        assert_eq!(inbox.summary, fl!("recording-failed"));
        assert_eq!(inbox.body, "No space left");
        let target = inbox.target.unwrap();
        assert_eq!(target.kind, "folder");
        let inside = destination.seen_inside(&destination.save_to);
        assert_eq!(Path::new(&target.path), inside);
        assert_eq!(target.workspace.as_deref(), Some("gameframe"));
        // A folder that was never made has nothing to open.
        std::fs::remove_dir_all(&home).unwrap();
        let inbox = inbox_notification(String::new(), Some(&destination));
        assert!(inbox.target.is_none());
    }

    #[test]
    fn a_game_is_recorded_with_its_sound_and_a_window_without() {
        assert_eq!(Caller::Game.audio().as_deref(), Some("output"));
        assert_eq!(Caller::Halo.audio(), None);
    }

    fn scratch(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cosmic-comp-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn recording_in(home: &Path, unfiled: &mut UnfiledRecordings, id: &str) -> PathBuf {
        let destination = captures::Destination::new(
            CaptureKind::Recording,
            home,
            Some("gameframe"),
            false,
            None,
        );
        let mut destination = destination;
        destination.posters = home.join("posters");
        std::fs::create_dir_all(&destination.save_to).unwrap();
        std::fs::create_dir_all(&destination.posters).unwrap();
        let path = destination.save_to.join("Screen Recording.mp4.part");
        std::fs::write(&path, b"video").unwrap();
        std::fs::write(destination.poster_of(&path), b"poster").unwrap();
        unfiled.started(
            id.to_owned(),
            Filing {
                destination,
                app: "A Game".to_owned(),
                since: Instant::now(),
            },
        );
        path
    }

    // The window's workspace is unknowable by now, so it must come from the start.
    #[test]
    fn a_recording_whose_game_quit_goes_to_the_game_s_captures() {
        let home = scratch("rec-quit");
        let mut unfiled = UnfiledRecordings::default();
        let path = recording_in(&home, &mut unfiled, "rec-1");

        let filing = unfiled.take("rec-1").expect("started here, so still known");
        let (handoff, poster) = filing.handoff(&path);

        let expected = home.join("Workspaces/gameframe/Captures/Recordings");
        assert_eq!(handoff.save_to, expected);
        assert_eq!(handoff.capture.app.as_deref(), Some("A Game"));
        assert_eq!(
            poster,
            Some(home.join("posters/Screen Recording.mp4.poster.png"))
        );
        assert_eq!(
            handoff.path,
            expected.join("Screen Recording.mp4"),
            "named once it ends"
        );
        assert!(!path.exists(), "no partial file stays");

        let filed = captures::file_into(&handoff.path, &handoff.save_to).unwrap();
        assert_eq!(filed, handoff.path, "already saved, it stays put");
        assert!(filed.is_file());
        std::fs::remove_dir_all(&home).unwrap();
    }

    // The stop's answer and `RecordingStopped` both report one ending; the file moves once.
    #[test]
    fn an_ending_is_filed_once_and_another_app_s_not_at_all() {
        let home = scratch("rec-once");
        let mut unfiled = UnfiledRecordings::default();
        recording_in(&home, &mut unfiled, "rec-1");

        assert!(unfiled.take("rec-1").is_some());
        assert!(unfiled.take("rec-1").is_none());
        assert!(unfiled.take("kora-capture-7").is_none());
        std::fs::remove_dir_all(&home).unwrap();
    }

    // A second Stop while the first is on the bus must not reach the engine,
    // which already let go of the id and would answer "no recording".
    #[test]
    fn a_stop_already_on_the_bus_takes_every_later_asker() {
        let mut stops = InFlight::default();
        assert!(stops.join("rec-1", "halo"), "the first sends");
        assert!(!stops.join("rec-1", "halo again"), "a second press waits");
        assert!(!stops.join("rec-1", "game mode"), "so does game mode");
        assert!(stops.join("rec-2", "halo"), "another recording is its own");

        let (waiters, _) = stops.finish("rec-1");
        assert_eq!(waiters, ["halo", "halo again", "game mode"]);
        assert!(stops.finish("rec-1").0.is_empty(), "answered once");
        assert!(stops.join("rec-1", "halo"), "a later press sends again");
    }

    fn active(id: &str) -> Recording {
        Recording::Active {
            id: id.to_owned(),
            path: PathBuf::from("/r.mp4"),
            since: Instant::now(),
        }
    }

    // The device round: the engine answered the halo's stop in 35 ms and the
    // second click of the double press came 211 ms after the first.
    #[test]
    fn a_double_press_on_stop_does_not_start_again() {
        let pressed = Instant::now();
        let ms = |n| pressed + Duration::from_millis(n);
        assert_eq!(press(&active("rec-1"), false, None, pressed), Press::Stop);
        assert_eq!(
            press(&active("rec-1"), true, Some(pressed), ms(20)),
            Press::Nothing,
            "while the stop is on the bus"
        );
        assert_eq!(
            press(&Recording::Idle, false, Some(pressed), ms(211)),
            Press::Nothing,
            "the engine already answered"
        );
        assert_eq!(
            press(&Recording::Idle, false, Some(pressed), ms(400)),
            Press::Start,
            "a later press records again"
        );
    }

    // The toolbar, the panel and an engine that died end it without the halo's
    // stop: RecordingStopped or the engine leaving the bus set it idle, and the
    // next press starts at once.
    #[test]
    fn a_press_after_a_stop_from_elsewhere_starts_at_once() {
        let now = Instant::now();
        assert_eq!(press(&Recording::Idle, false, None, now), Press::Start);
        let long_ago = now - Duration::from_secs(60);
        assert_eq!(
            press(&Recording::Idle, false, Some(long_ago), now),
            Press::Start
        );
    }

    #[test]
    fn another_app_s_recording_stops_once_and_a_start_waits_for_its_answer() {
        let now = Instant::now();
        let watched = Recording::Watched {
            id: "kora-capture-7".to_owned(),
        };
        assert_eq!(press(&watched, false, None, now), Press::Stop);
        assert_eq!(press(&watched, true, Some(now), now), Press::Nothing);
        assert_eq!(
            press(&Recording::Starting, false, None, now),
            Press::Nothing
        );
    }

    #[test]
    fn game_mode_s_stop_of_a_recording_the_engine_lost_succeeds() {
        let mut tally = Tally::new(2);
        assert_eq!(tally.add(&Err(StopFailure::NoSuchRecording)), None);
        assert_eq!(tally.add(&Ok("/r.mp4".into())), Some(Ok(())));

        let mut tally = Tally::new(2);
        let _ = tally.add(&Err(StopFailure::Failed("No space left".into())));
        assert_eq!(
            tally.add(&Err(StopFailure::NoSuchRecording)),
            Some(Err("no-space".into())),
            "a real failure still says so"
        );
    }

    #[test]
    fn failures_become_codes_a_launcher_can_act_on() {
        for (error, code) in [
            ("No space left on device (os error 28)", "no-space"),
            ("No space left for a recording", "no-space"),
            ("Permission denied (os error 13)", "no-permission"),
            (
                "org.freedesktop.DBus.Error.AccessDenied: no",
                "no-permission",
            ),
            (
                "org.freedesktop.DBus.Error.ServiceUnknown: gone",
                "engine-down",
            ),
            ("the recorder stopped", "engine-down"),
            ("the compositor stopped the session", "failed"),
        ] {
            assert_eq!(failure_code(error), code, "{error}");
        }
    }
}
