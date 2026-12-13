// SPDX-License-Identifier: GPL-3.0-only

//! Outputs with no connector, for streaming at a remote screen's size and rate.
//!
//! One shows on no screen: it ticks on its own timer and is drawn only into the
//! buffers of the clients capturing it, so it works the same on every backend.

use std::{
    cell::RefCell,
    collections::VecDeque,
    fmt,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use cosmic_comp_config::output::comp::{OutputConfig, OutputState, TransformDef};
use smithay::{
    backend::{
        allocator::{Buffer as _, Fourcc},
        renderer::{
            damage::OutputDamageTracker,
            element::{RenderElement, RenderElementStates},
            utils::{CommitCounter, with_renderer_surface_state},
        },
    },
    desktop::{layer_map_for_output, utils::OutputPresentationFeedback},
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{backend::GlobalId, protocol::wl_surface::WlSurface},
    },
    utils::{Logical, Monotonic, Point, Time, Transform},
    wayland::{
        compositor::with_states,
        dmabuf::get_dmabuf,
        image_copy_capture::{CaptureFailureReason, Frame, SessionRef},
        presentation::Refresh,
    },
};
use tracing::{debug, info, warn};

use crate::{
    backend::{
        kms::Timings,
        render::{
            CursorMode, GlMultiRenderer, RendererRef,
            capture_exclusion::CapturePass,
            element::{AsGlowRenderer, CosmicElement},
            output_elements,
        },
    },
    shell::{CosmicMappedRenderElement, RefitPass, WorkspaceRenderElement},
    state::{BackendData, Common, KmsNodes, State},
    utils::{global::remove_global_with_timer, prelude::OutputExt},
    wayland::handlers::image_copy_capture::{FrameHolder, render_output_capture},
};

const NAME_PREFIX: &str = "VIRTUAL-";

/// Kept in a virtual output's user data, where any backend's render request finds it.
#[derive(Debug, Default)]
struct VirtualMarker {
    dirty: AtomicBool,
    /// A client committed a surface that no draw has shown yet.
    committed: AtomicBool,
    /// A commit already asked for its draw in this turn of the loop.
    asked: AtomicBool,
    /// The surfaces whose commits brought the pictures that draw is for.
    pictures: Mutex<Vec<SurfacePairs>>,
}

pub fn is_virtual(output: &Output) -> bool {
    output.user_data().get::<VirtualMarker>().is_some()
}

/// Whether `name` is one this compositor gives its stream outputs, also once it is gone.
pub fn is_stream_name(name: &str) -> bool {
    name.strip_prefix(NAME_PREFIX)
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
}

/// Has a virtual output draw at its next tick; false for any other output.
pub fn schedule_render(output: &Output) -> bool {
    match output.user_data().get::<VirtualMarker>() {
        Some(marker) => {
            marker.dirty.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// A surface on `output` was committed: when it is a virtual output, the name to draw at once
/// rather than at the next tick. None when this turn of the loop already asked for that draw.
pub fn note_commit(output: &Output, surface: &WlSurface) -> Option<String> {
    is_virtual(output).then(|| note_picture(output, brought_picture(surface)))?
}

/// `COSMIC_STREAM_EVEN_PAIRS=0` draws every picture as it comes.
fn even_pairs_allowed() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    *ALLOWED.get_or_init(|| {
        !matches!(
            std::env::var("COSMIC_STREAM_EVEN_PAIRS").as_deref(),
            Ok("0")
        )
    })
}

/// The rhythm of `surface` when its last commit brought a picture: a game also commits without
/// one.
fn brought_picture(surface: &WlSurface) -> Option<SurfacePairs> {
    #[derive(Default)]
    struct Pictures {
        last: RefCell<Option<CommitCounter>>,
        pairs: SurfacePairs,
    }

    if !even_pairs_allowed() {
        return None;
    }
    let picture = with_renderer_surface_state(surface, |state| state.current_commit());
    with_states(surface, |states| {
        let pictures = states.data_map.get_or_insert(Pictures::default);
        (pictures.last.replace(picture) != picture).then(|| pictures.pairs.clone())
    })
}

fn note_picture(output: &Output, picture: Option<SurfacePairs>) -> Option<String> {
    let marker = output.user_data().get::<VirtualMarker>()?;
    marker.committed.store(true, Ordering::Relaxed);
    marker.pictures.lock().unwrap().extend(picture);
    // One frame of a game can reach the commit handler more than once in a turn of the loop.
    (!marker.asked.swap(true, Ordering::Relaxed)).then(|| output.name())
}

/// The draw `note_commit` asked for runs: the next commit asks again. Returns the surfaces that
/// brought a picture.
fn commit_draw_started(output: &Output) -> Vec<SurfacePairs> {
    let Some(marker) = output.user_data().get::<VirtualMarker>() else {
        return Vec::new();
    };
    marker.asked.store(false, Ordering::Relaxed);
    std::mem::take(&mut *marker.pictures.lock().unwrap())
}

/// A capture request arrived on `output`: the name to draw at once when a commit still waits
/// for one.
pub fn waiting_commit(output: &Output) -> Option<String> {
    let marker = output.user_data().get::<VirtualMarker>()?;
    marker
        .committed
        .load(Ordering::Relaxed)
        .then(|| output.name())
}

/// The size and rate a stream client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamMode {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
}

impl StreamMode {
    const MAX_SIDE: u32 = 8192;
    // A tick must come within a second for the frame clock.
    const MIN_REFRESH_MHZ: u32 = 2_000;
    const MAX_REFRESH_MHZ: u32 = 500_000;

    pub fn new(width: u32, height: u32, refresh_mhz: u32) -> Result<Self, String> {
        if !(1..=Self::MAX_SIDE).contains(&width) || !(1..=Self::MAX_SIDE).contains(&height) {
            return Err(format!(
                "size {width}x{height} is outside 1x1 to {0}x{0}",
                Self::MAX_SIDE
            ));
        }
        if !(Self::MIN_REFRESH_MHZ..=Self::MAX_REFRESH_MHZ).contains(&refresh_mhz) {
            return Err(format!(
                "refresh {refresh_mhz} mHz is outside {} to {} mHz",
                Self::MIN_REFRESH_MHZ,
                Self::MAX_REFRESH_MHZ
            ));
        }
        Ok(StreamMode {
            width,
            height,
            refresh_mhz,
        })
    }

    pub fn interval(&self) -> Duration {
        Duration::from_nanos(1_000_000_000_000 / u64::from(self.refresh_mhz))
    }
}

/// The frame interval a stream output may be asked to run at: within 2% of its mode's, so a
/// streamer can follow a display whose real rate is a little off the mode's. Zero asks for the
/// mode's own interval again.
fn allowed_interval(nominal: Duration, asked_ns: u64) -> Result<Duration, String> {
    if asked_ns == 0 {
        return Ok(nominal);
    }
    let asked = Duration::from_nanos(asked_ns);
    let slack = nominal / 50;
    if asked < nominal - slack || asked > nominal + slack {
        return Err(format!(
            "frame interval {asked_ns} ns is more than 2% from the mode's {} ns",
            nominal.as_nanos()
        ));
    }
    Ok(asked)
}

/// How long before its frame grid a stream output sends frame callbacks. A game that draws on
/// them then commits about on the grid, having read input as late as its own draw time allows.
#[derive(Debug, Default)]
struct FrameLead {
    /// Follow what the game takes, rather than keep a lead that was set.
    follow: bool,
    lead: Duration,
    /// When the last callbacks went out, until a commit answers them.
    asked_at: Option<Duration>,
    /// Callback to commit times of the last frames.
    took: std::collections::VecDeque<Duration>,
}

impl FrameLead {
    const WINDOW: usize = 16;
    const ENOUGH: usize = 8;
    /// Changes under this are noise, and moving the callbacks for them would add jitter.
    const DEAD_BAND: Duration = Duration::from_micros(250);

    /// The longest lead: past it a game has less than a quarter of a frame after the grid.
    fn longest(interval: Duration) -> Duration {
        interval * 3 / 4
    }

    /// `lead_ns` before the grid; 0 for on it, negative to follow the game.
    fn set(&mut self, lead_ns: i64, interval: Duration) {
        self.follow = lead_ns < 0;
        if !self.follow {
            self.lead = Duration::from_nanos(lead_ns as u64).min(Self::longest(interval));
        }
    }

    fn on_callbacks(&mut self, now: Duration) {
        self.asked_at = Some(now);
    }

    /// A commit at `now`: the first one after callbacks says how long the game took.
    fn on_commit(&mut self, now: Duration, interval: Duration) {
        let Some(asked_at) = self.asked_at.take() else {
            return;
        };
        if self.took.len() == Self::WINDOW {
            self.took.pop_front();
        }
        self.took.push_back(now.saturating_sub(asked_at));
        if !self.follow || self.took.len() < Self::ENOUGH {
            return;
        }
        let mut sorted: Vec<_> = self.took.iter().copied().collect();
        sorted.sort_unstable();
        let typical = sorted[sorted.len() / 2].min(Self::longest(interval));
        // A step at a time, so a grid moment is never skipped.
        let step = interval / 16;
        if typical > self.lead + Self::DEAD_BAND {
            self.lead = typical.min(self.lead + step);
        } else if typical + Self::DEAD_BAND < self.lead {
            self.lead = typical.max(self.lead.saturating_sub(step));
        }
    }
}

/// What a stream output does with a commit, or with a capture that asks for a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnCommit {
    /// The frame the game held in its swap: it gets its frame callbacks at once and is not
    /// drawn.
    Answer,
    /// The picture is drawn at the late frame's capture moment.
    Wait,
    Draw,
}

/// A game that waits in its buffer swap for the frame callback commits, when it comes, a frame
/// drawn from input it read a whole frame earlier. Answering that commit at once lets the game
/// draw a second frame from input read now, and that one is captured: at a set moment after
/// the callbacks, so captures stay evenly spaced whatever each draw takes.
///
/// The game draws twice a frame for it, so one that advances a fixed step per frame runs twice
/// as fast: the stream host turns this on per game. It runs only while the first commit comes
/// within 1 ms of the callbacks and sooner than the game draws a frame, and both draws fit.
/// A client that draws on the callback is held for a few frames before that shows.
#[derive(Debug, Default)]
struct LateFrame {
    /// The stream host asked for it.
    wanted: bool,
    active: bool,
    active_since: Duration,
    /// When the grid's callbacks last went out, and how many commits followed.
    asked_at: Option<Duration>,
    commits: u32,
    /// The first of them was a held frame: answered, not drawn.
    held: bool,
    /// Callback to first commit of the last frames; `Duration::MAX` for a frame with none.
    waited: std::collections::VecDeque<Duration>,
    /// Callback to second commit of the last frames with a held one; `Duration::MAX` when
    /// it did not come.
    took: std::collections::VecDeque<Duration>,
    /// How long after the callbacks the picture is drawn.
    capture_after: Duration,
    /// After it ended for the game's doing it is not tried again before `retry_at`, longer
    /// each time.
    retry_at: Duration,
    retry_after: Duration,
}

impl LateFrame {
    const WINDOW: usize = 16;
    /// A commit this soon after the callbacks was waiting for them.
    const IN_SWAP: Duration = Duration::from_millis(1);
    /// Frames of a window that may say otherwise: a hitch, another surface's commit.
    const ODD: usize = 2;
    /// Second frames it takes to say how long the game draws.
    const ENOUGH: usize = 4;
    /// The picture is drawn this long after the slowest second frame of the window.
    const MARGIN: Duration = Duration::from_micros(300);
    /// The capture moment comes sooner only for more than this, so it does not wander.
    const DEAD_BAND: Duration = Duration::from_micros(250);
    const RETRY: Duration = Duration::from_secs(10);
    const LONGEST_RETRY: Duration = Duration::from_secs(320);

    /// Asking again for what is already set keeps what was learned about the game.
    fn set(&mut self, wanted: bool) {
        if self.wanted != wanted {
            *self = LateFrame {
                wanted,
                ..LateFrame::default()
            };
        }
    }

    /// The latest a second frame may come: its picture is drawn a margin later, and past three
    /// quarters of a frame little of the gain is left. Whether the frame the game will hold is
    /// drawn in time shows in how soon that one comes.
    fn latest(interval: Duration) -> Duration {
        (interval * 3 / 4).saturating_sub(Self::MARGIN)
    }

    /// The grid's callbacks went out at `now`: decide how the frame they start is paced.
    /// `Some` when its picture is drawn that long after `now`, not on a commit or by the tick.
    fn on_callbacks(&mut self, now: Duration, interval: Duration) -> Option<Duration> {
        if !self.wanted {
            return None;
        }
        match (self.asked_at, self.commits) {
            (Some(_), 0) => Self::push(&mut self.waited, Duration::MAX),
            (Some(_), 1) if self.held => Self::push(&mut self.took, Duration::MAX),
            _ => {}
        }
        self.asked_at = Some(now);
        self.commits = 0;
        self.held = false;

        // A frame with no commit says the game stopped drawing; one with a late commit, that
        // the game was still drawing when the callbacks came.
        let silent = self.waited.iter().filter(|w| **w == Duration::MAX).count();
        let late = self.waited.iter().filter(|w| **w > Self::IN_SWAP).count() - silent;
        let in_swap = self.waited.len() == Self::WINDOW && silent + late <= Self::ODD;
        if !self.active {
            if in_swap && now >= self.retry_at {
                self.active = true;
                self.active_since = now;
                self.took.clear();
                // Second frames say where it belongs. Until then held frames are the picture,
                // about when they were drawn before.
                self.capture_after = Self::IN_SWAP + Self::MARGIN;
            }
            return self.active.then_some(self.capture_after);
        }
        let slow = self
            .took
            .iter()
            .filter(|took| **took > Self::latest(interval))
            .count();
        if slow > Self::ODD || late > Self::ODD || !self.drawn_before_callbacks() {
            self.active = false;
            self.retry_after = (self.retry_after * 2).clamp(Self::RETRY, Self::LONGEST_RETRY);
            self.retry_at = now + self.retry_after;
        } else if !in_swap {
            self.active = false;
        } else {
            if now.saturating_sub(self.active_since) >= Self::RETRY {
                self.retry_after = Duration::ZERO;
            }
            self.settle(interval);
        }
        self.active.then_some(self.capture_after)
    }

    /// Whether the first commits come sooner than the game draws a frame, so that they were
    /// drawn before the callbacks. A client that draws on the callback takes as long for both.
    fn drawn_before_callbacks(&self) -> bool {
        match (Self::typical(&self.took), Self::typical(&self.waited)) {
            (Some(took), Some(waited)) => took >= waited * 3,
            _ => true,
        }
    }

    /// The median of the frames that had a commit, once there are enough of them.
    fn typical(window: &std::collections::VecDeque<Duration>) -> Option<Duration> {
        let mut sorted: Vec<_> = window
            .iter()
            .copied()
            .filter(|time| *time != Duration::MAX)
            .collect();
        sorted.sort_unstable();
        (sorted.len() >= Self::ENOUGH).then(|| sorted[sorted.len() / 2])
    }

    /// Move the capture moment to just after the slowest second frame of the window: later at
    /// once, since a second frame that misses it is not shown, and sooner a little at a time.
    fn settle(&mut self, interval: Duration) {
        let fits = |took: &&Duration| **took <= Self::latest(interval);
        let Some(slowest) = self.took.iter().filter(fits).max() else {
            return;
        };
        let wanted = *slowest + Self::MARGIN;
        if wanted > self.capture_after {
            self.capture_after = wanted;
        } else if wanted + Self::DEAD_BAND < self.capture_after {
            // By a small part of what is left: fast from far, and nearly still when close.
            self.capture_after -= (self.capture_after - wanted) / 128;
        }
    }

    /// A commit at `now`, or with `committed` false a capture that asks for a picture.
    fn on_commit(&mut self, now: Duration, committed: bool) -> OnCommit {
        let other = if self.active {
            OnCommit::Wait
        } else {
            OnCommit::Draw
        };
        let (true, Some(asked_at)) = (committed, self.asked_at) else {
            return other;
        };
        self.commits += 1;
        let since = now.saturating_sub(asked_at);
        match self.commits {
            1 => {
                Self::push(&mut self.waited, since);
                self.held = self.active && since <= Self::IN_SWAP;
                if self.held {
                    return OnCommit::Answer;
                }
            }
            2 if self.held => Self::push(&mut self.took, since),
            _ => {}
        }
        other
    }

    /// A held frame was answered and the one drawn after it has not come.
    fn waits_for_fresh(&self) -> bool {
        self.held && self.commits == 1
    }

    fn push(window: &mut std::collections::VecDeque<Duration>, value: Duration) {
        if window.len() == Self::WINDOW {
            window.pop_front();
        }
        window.push_back(value);
    }
}

/// Spaces the pictures of a game that draws two at once and leaves it to a 60 Hz screen to show
/// them a refresh apart. A faster stream output takes both within one of its frames, so the
/// second is held until halfway to the next pair. The first of a pair never waits.
#[derive(Debug, Default)]
struct Pairs {
    /// When the last pictures came.
    came: VecDeque<Duration>,
    active: bool,
}

/// Kept with each surface: two that draw evenly would look like one that draws in pairs.
type SurfacePairs = Arc<Mutex<Pairs>>;

impl Pairs {
    /// An even number of gaps, 0.3 s of a game at 60 a second.
    const WINDOW: usize = 17;
    /// Neighbouring gaps, of the window's 15, that make up a pair for it to start, and to go on.
    const START: usize = 12;
    const KEEP: usize = 8;
    /// Games at 60 a second and up: with slower pictures the wait would be felt.
    const LONGEST: Duration = Duration::from_millis(20);
    /// The stream had a pause, so what came before says nothing.
    const PAUSE: Duration = Duration::from_millis(250);

    /// A picture came at `now`. `Some` when it is to be drawn at that moment, not now.
    fn on_picture(&mut self, now: Duration, interval: Duration) -> Option<Duration> {
        let before = self.came.back().copied();
        if before.is_some_and(|before| now.saturating_sub(before) > Self::PAUSE) {
            *self = Pairs::default();
        }
        if self.came.len() == Self::WINDOW {
            self.came.pop_front();
        }
        self.came.push_back(now);
        let typical = self.settle(interval)?;
        let before = before?;
        (self.active && Self::short(now - before, typical)).then(|| before + typical)
    }

    /// Decide from the window whether the pictures come in pairs. Says the time a picture has
    /// when they are spread evenly, once there are enough of them.
    fn settle(&mut self, interval: Duration) -> Option<Duration> {
        if self.came.len() < Self::WINDOW {
            return None;
        }
        let gaps: Vec<_> = (self.came.iter().zip(self.came.iter().skip(1)))
            .map(|(from, to)| *to - *from)
            .collect();
        let mut pairs: Vec<_> = gaps.windows(2).map(|gap| gap[0] + gap[1]).collect();
        pairs.sort_unstable();
        let typical = pairs[pairs.len() / 2] / 2;
        let alternate = gaps
            .windows(2)
            .filter(|gap| {
                Self::short(gap[0], typical) != Self::short(gap[1], typical)
                    && (gap[0] + gap[1]).abs_diff(typical * 2) < typical / 2
            })
            .count();
        let needed = if self.active { Self::KEEP } else { Self::START };
        self.active =
            alternate >= needed && typical <= Self::LONGEST && typical >= interval * 9 / 10;
        Some(typical)
    }

    /// A vsynced pair at 60 a second on 120 Hz is half an even gap apart. Single pictures one and
    /// two refreshes apart, as 60 on 90 Hz, are two thirds of one and must not count.
    fn short(gap: Duration, typical: Duration) -> bool {
        gap < typical * 6 / 10
    }
}

/// Until when an output keeps its last picture, for the second one of a pair.
#[derive(Debug, Default)]
struct Hold(Option<Duration>);

impl Hold {
    /// `surfaces` brought pictures at `now`. `Some` when a hold starts: the moment to draw then.
    /// One that runs is never made longer, so a third picture takes the place of the held one.
    fn on_pictures(
        &mut self,
        surfaces: &[SurfacePairs],
        now: Duration,
        interval: Duration,
    ) -> Option<Duration> {
        let until = surfaces
            .iter()
            .filter_map(|pairs| pairs.lock().unwrap().on_picture(now, interval))
            .min();
        if self.holds(now) {
            return None;
        }
        self.0 = until;
        until
    }

    fn holds(&self, now: Duration) -> bool {
        self.0.is_some_and(|until| now < until)
    }
}

/// When to send the next frame callbacks: `lead` before the first moment of the grid (`grid`
/// and every `interval` after) that is still that far ahead of `now`.
fn next_callbacks(grid: Duration, interval: Duration, lead: Duration, now: Duration) -> Duration {
    next_deadline(grid, interval, now + lead) - lead
}

/// Kept in a capture session's user data: the last change of the output it has a picture of.
#[derive(Debug, Default)]
struct SeenChange(std::sync::atomic::AtomicU64);

/// Which captures of a stream output are owed a picture. One that has the last change waits
/// for the next: a picture of nothing new costs an encode and, drawn on a commit, the tick's draw.
#[derive(Debug, Default)]
struct Changes {
    /// Counts the draws that found the output changed.
    count: u64,
    /// When a capture last got a picture.
    last_sent: Duration,
}

impl Changes {
    /// A still output sends a picture this often, which keeps its stream alive.
    const STILL_EVERY: Duration = Duration::from_millis(100);

    fn on_draw(&mut self, changed: bool) {
        if changed {
            self.count += 1;
        }
    }

    /// Whether the capture gets a picture at `now`; it then counts as having the last change.
    fn owed(&self, seen: &SeenChange, now: Duration) -> bool {
        let last = self.count + 1;
        let has_last = seen.0.swap(last, Ordering::Relaxed) == last;
        !has_last || now.saturating_sub(self.last_sent) >= Self::STILL_EVERY
    }

    fn on_sent(&mut self, now: Duration) {
        self.last_sent = now;
    }
}

/// The deadline after `deadline` on its grid of `interval`s that is still ahead of `now`.
fn next_deadline(deadline: Duration, interval: Duration, now: Duration) -> Duration {
    let next = deadline + interval;
    if next > now {
        return next;
    }
    let missed = (now - deadline).as_nanos() / interval.as_nanos();
    deadline + interval * (missed as u32 + 1)
}

struct VirtualOutput {
    output: Output,
    /// The D-Bus connection that asked for it; it goes when that one does.
    owner: String,
    global: GlobalId,
    timer: RegistrationToken,
    timings: Timings,
    damage_tracker: OutputDamageTracker,
    /// The mode's frame interval, and the one the ticks run at now.
    nominal: Duration,
    interval: Duration,
    /// How long before the grid frame callbacks go out, and the lead `deadline` was set with.
    lead: FrameLead,
    lead_applied: Duration,
    late: LateFrame,
    hold: Hold,
    /// Counts the times frame callbacks went out; a surface gets them once each time.
    callbacks: usize,
    changes: Changes,
    /// Which game the pictures wait for, and whether it has shown.
    reveal: Reveal,
    deadline: Duration,
    /// A commit drew since the last tick, so the tick leaves the capture for the next commit.
    drew_on_commit: bool,
    sequence: u64,
    feedback: Option<OutputPresentationFeedback>,
    stats: TickStats,
}

/// Counts over a few seconds: a late tick shows the loop was busy elsewhere.
#[derive(Debug, Default, Clone, PartialEq)]
struct TickStats {
    since: Option<Duration>,
    ticks: u32,
    drawn: u32,
    captures: u32,
    /// Second pictures of a pair that waited for their moment.
    held: u32,
    late_max: Duration,
    late_sum: Duration,
}

impl TickStats {
    const PERIOD: Duration = Duration::from_secs(5);

    fn note(&mut self, late: Duration, captures: usize, drawn: bool) {
        self.ticks += 1;
        self.drawn += u32::from(drawn);
        self.captures += captures as u32;
        self.late_max = self.late_max.max(late);
        self.late_sum += late;
    }

    fn take_if_due(&mut self, now: Duration) -> Option<TickStats> {
        let since = *self.since.get_or_insert(now);
        if now.saturating_sub(since) < Self::PERIOD {
            return None;
        }
        Some(std::mem::replace(
            self,
            TickStats {
                since: Some(now),
                ..Default::default()
            },
        ))
    }
}

impl fmt::Display for TickStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mean = self.late_sum.checked_div(self.ticks).unwrap_or_default();
        write!(
            f,
            "ticks={} drawn={} captures={} held={} late_mean={:.2}ms late_max={:.2}ms",
            self.ticks,
            self.drawn,
            self.captures,
            self.held,
            mean.as_secs_f64() * 1000.0,
            self.late_max.as_secs_f64() * 1000.0
        )
    }
}

#[derive(Default)]
pub struct VirtualOutputs {
    outputs: Vec<VirtualOutput>,
    next_id: u32,
}

impl fmt::Debug for VirtualOutputs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(self.outputs.iter().map(|v| (v.output.name(), &v.owner)))
            .finish()
    }
}

impl VirtualOutputs {
    fn take(&mut self, name: &str) -> Option<VirtualOutput> {
        let index = self.outputs.iter().position(|v| v.output.name() == name)?;
        Some(self.outputs.swap_remove(index))
    }

    pub fn is_empty(&self) -> bool {
        self.outputs.is_empty()
    }

    /// Tell the owner of output `name` when a picture first shows a window of `unit`.
    pub fn await_game(&mut self, name: &str, unit: &str) {
        if let Some(virt) = self.outputs.iter_mut().find(|v| v.output.name() == name) {
            virt.reveal.awaited = Some(unit.to_owned());
        }
    }

    pub fn owner_of(&self, name: &str) -> Option<&str> {
        self.outputs
            .iter()
            .find(|v| v.output.name() == name)
            .map(|v| v.owner.as_str())
    }

    pub fn owned_by(&self, owner: &str) -> Vec<String> {
        self.outputs
            .iter()
            .filter(|v| v.owner == owner)
            .map(|v| v.output.name())
            .collect()
    }
}

fn new_output(name: &str, mode: StreamMode, position: (i32, i32), scale: f64) -> Output {
    let output = Output::new(
        name.to_string(),
        PhysicalProperties {
            size: (0, 0).into(),
            subpixel: Subpixel::Unknown,
            make: "COSMIC".to_string(),
            model: "Stream".to_string(),
            serial_number: name.to_string(),
        },
    );
    let size = (mode.width as i32, mode.height as i32);
    let wl_mode = Mode {
        size: size.into(),
        refresh: mode.refresh_mhz as i32,
    };
    output.add_mode(wl_mode);
    output.set_preferred(wl_mode);
    output.change_current_state(
        Some(wl_mode),
        Some(Transform::Normal),
        Some(Scale::Fractional(scale)),
        Some(position.into()),
    );
    output.user_data().insert_if_missing(VirtualMarker::default);
    output.user_data().insert_if_missing(|| {
        RefCell::new(OutputConfig {
            mode: (size, Some(mode.refresh_mhz)),
            transform: TransformDef::Normal,
            position: (position.0.max(0) as u32, position.1.max(0) as u32),
            scale,
            enabled: OutputState::Enabled,
            ..Default::default()
        })
    });
    output
}

/// A stream output as the shell sees one, for other modules' tests.
#[cfg(test)]
pub fn stream_output_for_tests(name: &str, x: i32) -> Output {
    let mode = StreamMode::new(1600, 720, 60_000).unwrap();
    new_output(name, mode, (x, 0), 1.0)
}

impl Common {
    /// Gives the virtual outputs Xwayland's scale: X has one for every output, and only
    /// at that scale does an X client see a virtual output at its pixel size.
    pub fn scale_virtual_outputs(&self, scale: f64) {
        let changed = self
            .virtual_outputs
            .outputs
            .iter()
            .map(|v| &v.output)
            .filter(|o| o.current_scale().fractional_scale() != scale)
            .cloned()
            .collect::<Vec<_>>();
        if changed.is_empty() {
            return;
        }
        for output in &changed {
            output.change_current_state(None, None, Some(Scale::Fractional(scale)), None);
            output.config_mut().scale = scale;
            layer_map_for_output(output).arrange();
            schedule_render(output);
            info!(name = %output.name(), scale, "virtual output follows the Xwayland scale");
        }
        let mut shell = self.shell.write();
        // A new width moves the ones right of it.
        place_virtual_outputs(shell.outputs());
        shell.workspaces_mut().recalculate();
        shell.refit_fullscreen(RefitPass::Output);
    }

    /// Moves the virtual outputs right of the screens again, after a screen changed size or
    /// place outside an output configuration (a resized winit window).
    pub fn place_virtual_outputs(&self) {
        let mut shell = self.shell.write();
        if !place_virtual_outputs(shell.outputs()) {
            return;
        }
        shell.workspaces_mut().recalculate();
        shell.refit_fullscreen(RefitPass::Output);
        // Same scale, so only the X position changes.
        shell.refit_fullscreen(RefitPass::Xwayland { rescaled: &[] });
    }
}

/// Puts the virtual outputs in a row right of every screen, keeping their order, so a
/// screen that grows, moves or arrives never overlaps one. Only their place changes, so
/// neither a client nor a capture sees a new size. Returns whether one moved.
pub fn place_virtual_outputs<'a>(outputs: impl IntoIterator<Item = &'a Output>) -> bool {
    let (mut streams, screens): (Vec<&Output>, Vec<&Output>) =
        outputs.into_iter().partition(|o| is_virtual(o));
    streams.sort_by_key(|o| o.current_location().x);
    let mut x = screens
        .iter()
        .map(|o| {
            let geometry = o.geometry();
            geometry.loc.x + geometry.size.w
        })
        .max()
        .unwrap_or(0);
    let mut moved = false;
    for output in streams {
        let loc = Point::<i32, Logical>::from((x, 0));
        if output.current_location() != loc {
            output.change_current_state(None, None, None, Some(loc));
            output.config_mut().position = (x.max(0) as u32, 0);
            info!(name = %output.name(), x, "virtual output moved right of the screens");
            moved = true;
        }
        x += output.geometry().size.w;
    }
    moved
}

impl State {
    /// Add an output that shows on no screen, owned by the D-Bus connection `owner`.
    pub fn create_virtual_output(&mut self, mode: StreamMode, owner: String) -> String {
        let virtuals = &mut self.common.virtual_outputs;
        virtuals.next_id += 1;
        let name = format!("{NAME_PREFIX}{}", virtuals.next_id);

        // Right of everything, so it overlaps no screen.
        let x = self
            .common
            .shell
            .read()
            .outputs()
            .map(|o| {
                let geometry = o.geometry();
                geometry.loc.x + geometry.size.w
            })
            .max()
            .unwrap_or(0);
        let scale = self.common.xwayland_target_scale();
        let output = new_output(&name, mode, (x, 0), scale);
        // Its own global rather than an output-configuration head: settings must not save it.
        let global = output.create_global::<State>(&self.common.display_handle);
        self.common.add_output(&output);
        layer_map_for_output(&output).arrange();

        let interval = mode.interval();
        let deadline = Duration::from(self.common.clock.now()) + interval;
        let tick_name = name.clone();
        let timer = self
            .common
            .event_loop_handle
            .insert_source(Timer::from_duration(interval), move |_, _, state| {
                state.tick_virtual_output(&tick_name)
            })
            .expect("a timer source can always be added");

        self.common.virtual_outputs.outputs.push(VirtualOutput {
            output: output.clone(),
            owner,
            global,
            timer,
            timings: Timings::fixed(interval),
            damage_tracker: OutputDamageTracker::from_output(&output),
            nominal: interval,
            interval,
            lead: FrameLead::default(),
            lead_applied: Duration::ZERO,
            late: LateFrame::default(),
            hold: Hold::default(),
            callbacks: 0,
            changes: Changes::default(),
            reveal: Reveal::default(),
            deadline,
            drew_on_commit: false,
            sequence: 0,
            feedback: None,
            stats: TickStats::default(),
        });
        info!(
            %name,
            width = mode.width,
            height = mode.height,
            refresh_mhz = mode.refresh_mhz,
            "virtual output created"
        );
        // With a stream output, closing the lid only turns the screen off.
        self.update_inhibitor_locks();
        name
    }

    /// Remove a virtual output; its windows move to a remaining output.
    pub fn remove_virtual_output(&mut self, name: &str) -> bool {
        // While the game still counts as on it, so the keys reach it.
        crate::shell::focus::stream_hold::release_stream_keys(self, name);
        crate::shell::focus::stream_pointer::release_stream_pointer(self, name);
        let Some(virt) = self.common.virtual_outputs.take(name) else {
            return false;
        };
        self.common.event_loop_handle.remove(virt.timer);
        self.common.shell.write().stream_places.clear_output(name);
        for (_, frame) in virt.output.take_pending_frames() {
            frame.fail(CaptureFailureReason::Stopped);
        }
        self.common.remove_output(&virt.output);
        {
            // The game stays fullscreen, on an output of another size and place.
            let shell = self.common.shell.read();
            shell.refit_fullscreen(RefitPass::Output);
            // Same scale, so only the X position and size change.
            shell.refit_fullscreen(RefitPass::Xwayland { rescaled: &[] });
        }
        remove_global_with_timer::<State>(
            &self.common.display_handle,
            &self.common.event_loop_handle,
            virt.global,
        );
        // X11 games launched from now on see a screen as the desktop again.
        self.common.update_xwayland_primary_output();
        self.keep_pointers_on_outputs();
        let seat = self.common.shell.read().seats.last_active().clone();
        let serial = smithay::utils::SERIAL_COUNTER.next_serial();
        crate::shell::focus::stream_hold::release_unstreamed(self, &seat, None, serial);
        let outputs = self
            .common
            .shell
            .read()
            .outputs()
            .cloned()
            .collect::<Vec<_>>();
        for output in &outputs {
            self.backend.schedule_render(output);
        }
        info!(%name, "virtual output removed");
        self.update_inhibitor_locks();
        true
    }

    /// Remove every virtual output `owner` made, once it left the bus.
    pub fn remove_virtual_outputs_of(&mut self, owner: &str) {
        for name in self.common.virtual_outputs.owned_by(owner) {
            self.remove_virtual_output(&name);
        }
    }

    /// Run the ticks of `owner`'s stream output `name` every `interval_ns` from the next one on.
    /// The mode stays as it is, so the game sees no change.
    pub fn set_virtual_output_frame_interval(
        &mut self,
        name: &str,
        owner: &str,
        interval_ns: u64,
    ) -> Result<(), String> {
        let virt = self
            .common
            .virtual_outputs
            .outputs
            .iter_mut()
            .find(|virt| virt.output.name() == name && virt.owner == owner)
            .ok_or_else(|| format!("no stream output {name} of this connection"))?;
        virt.interval = allowed_interval(virt.nominal, interval_ns)?;
        Ok(())
    }

    /// Send the frame callbacks of `owner`'s stream output `name` `lead_ns` before its frame
    /// grid; 0 for on the grid, negative to follow the running game's callback to commit time.
    pub fn set_virtual_output_frame_lead(
        &mut self,
        name: &str,
        owner: &str,
        lead_ns: i64,
    ) -> Result<(), String> {
        let virt = self
            .common
            .virtual_outputs
            .outputs
            .iter_mut()
            .find(|virt| virt.output.name() == name && virt.owner == owner)
            .ok_or_else(|| format!("no stream output {name} of this connection"))?;
        virt.lead.set(lead_ns, virt.interval);
        Ok(())
    }

    /// Let a game on `owner`'s stream output `name` that waits in its buffer swap draw a second
    /// frame each frame, from input read after the frame callbacks; see `LateFrame`.
    pub fn set_virtual_output_late_frame(
        &mut self,
        name: &str,
        owner: &str,
        on: bool,
    ) -> Result<(), String> {
        let virt = self
            .common
            .virtual_outputs
            .outputs
            .iter_mut()
            .find(|virt| virt.output.name() == name && virt.owner == owner)
            .ok_or_else(|| format!("no stream output {name} of this connection"))?;
        virt.late.set(on);
        Ok(())
    }

    /// One refresh of a virtual output: what was drawn last tick counts as shown now,
    /// as at a vblank, then frame callbacks go out and pending captures are drawn.
    fn tick_virtual_output(&mut self, name: &str) -> TimeoutAction {
        let Some(mut virt) = self.common.virtual_outputs.take(name) else {
            return TimeoutAction::Drop;
        };
        let output = virt.output.clone();
        let deadline = virt.deadline;
        let late = Duration::from(self.common.clock.now()).saturating_sub(deadline);
        let interval = virt.interval;

        if virt.timings.pending_frame.is_some() {
            virt.timings.presented(Time::from(deadline));
            if let Some(mut feedback) = virt.feedback.take() {
                feedback.presented::<Time<Monotonic>, Monotonic>(
                    Time::from(deadline),
                    Refresh::Fixed(interval),
                    virt.sequence,
                    wp_presentation_feedback::Kind::Vsync,
                );
            }
        }
        virt.sequence += 1;
        virt.callbacks += 1;
        self.common.send_frames(&output, Some(virt.callbacks));
        let asked_at = Duration::from(self.common.clock.now());
        virt.lead.on_callbacks(asked_at);
        // With a held frame the picture is drawn once, at its own moment after the callbacks.
        let capture_after = virt.late.on_callbacks(asked_at, interval);
        if let Some(after) = capture_after {
            let name = name.to_string();
            let wait = (asked_at + after).saturating_sub(self.common.clock.now().into());
            let _ = self.common.event_loop_handle.insert_source(
                Timer::from_duration(wait),
                move |_, _, state| {
                    state.draw_virtual_output_late(&name);
                    TimeoutAction::Drop
                },
            );
        }

        // A commit that drew since the last tick has shown what the game made; a later one
        // that did not (too soon after) still waits for this tick, or for its own moment.
        let held = virt.hold.holds(asked_at);
        let waiting = !held
            && output
                .user_data()
                .get::<VirtualMarker>()
                .is_some_and(|marker| marker.committed.swap(false, Ordering::Relaxed));
        let drew = std::mem::take(&mut virt.drew_on_commit);
        let skip = (drew && !waiting) || capture_after.is_some() || held;
        let frames = if skip {
            Vec::new()
        } else {
            output.take_pending_frames()
        };
        let captures = frames.len();
        let dirty = capture_after.is_none()
            && !held
            && output
                .user_data()
                .get::<VirtualMarker>()
                .is_some_and(|marker| marker.dirty.swap(false, Ordering::Relaxed));
        let drawn = !skip && (!frames.is_empty() || dirty);
        if drawn {
            virt.timings.start_render(&self.common.clock);
            match draw(&mut self.backend, &self.common, &mut virt, frames) {
                Some((states, _)) => {
                    self.common.update_primary_output(&output, &states);
                    self.common.send_dmabuf_feedback(&output, &states, |_| None);
                    virt.feedback = Some(
                        self.common
                            .shell
                            .read()
                            .take_presentation_feedback(&output, &states),
                    );
                    virt.timings.submitted_for_presentation(&self.common.clock);
                }
                None => virt.timings.discard_current_frame(),
            }
        }
        let now = Duration::from(self.common.clock.now());
        virt.stats.note(late, captures, drawn);
        if let Some(stats) = virt.stats.take_if_due(now) {
            debug!(%name, %stats, "virtual output rate");
        }
        // `deadline` is when callbacks go out; the grid they aim at is a lead after it.
        let lead = virt.lead.lead;
        virt.deadline = next_callbacks(deadline + virt.lead_applied, interval, lead, now);
        virt.lead_applied = lead;
        let wait = virt.deadline - now;
        self.common.virtual_outputs.outputs.push(virt);
        TimeoutAction::ToDuration(wait)
    }
}

impl State {
    /// A surface was committed on a virtual output and a capture waits: draw it now, so the
    /// picture does not sit until the next tick (a game paced by frame callbacks commits just
    /// after one, so that is nearly a whole refresh). At most one commit draw per tick, so a
    /// game committing faster than the output never costs the encoder more than the output's rate.
    /// `committed` is false when a capture request or a held picture's moment asks for the draw.
    pub fn draw_virtual_output_on_commit(&mut self, name: &str, committed: bool) {
        let Some(mut virt) = self.common.virtual_outputs.take(name) else {
            return;
        };
        let output = virt.output.clone();
        let now = Duration::from(self.common.clock.now());
        let interval = virt.interval;
        let pictures = if committed {
            commit_draw_started(&output)
        } else {
            Vec::new()
        };
        let decision = virt.late.on_commit(now, committed);
        if decision == OnCommit::Answer {
            virt.callbacks += 1;
            self.common.send_frames(&output, Some(virt.callbacks));
        } else if committed && !virt.late.waits_for_fresh() {
            // After a held frame, the one drawn after it says how long the game took.
            virt.lead.on_commit(now, interval);
        }
        if !virt.late.active
            && let Some(until) = virt.hold.on_pictures(&pictures, now, interval)
        {
            virt.stats.held += 1;
            let name = name.to_string();
            let _ = self.common.event_loop_handle.insert_source(
                Timer::from_duration(until.saturating_sub(now)),
                move |_, _, state| {
                    state.draw_virtual_output_on_commit(&name, false);
                    TimeoutAction::Drop
                },
            );
        }
        if decision == OnCommit::Draw && !virt.drew_on_commit && !virt.hold.holds(now) {
            let frames = output.take_pending_frames();
            if !frames.is_empty() {
                if let Some(marker) = output.user_data().get::<VirtualMarker>() {
                    marker.committed.store(false, Ordering::Relaxed);
                    marker.dirty.store(false, Ordering::Relaxed);
                }
                if virt.timings.pending_frame.is_some() {
                    virt.timings.presented(Time::from(now));
                    if let Some(mut feedback) = virt.feedback.take() {
                        feedback.presented::<Time<Monotonic>, Monotonic>(
                            Time::from(now),
                            Refresh::Fixed(interval),
                            virt.sequence,
                            wp_presentation_feedback::Kind::empty(),
                        );
                    }
                }
                virt.timings.start_render(&self.common.clock);
                let mut sent = false;
                match draw(&mut self.backend, &self.common, &mut virt, frames) {
                    Some((states, sent_one)) => {
                        sent = sent_one;
                        self.common.update_primary_output(&output, &states);
                        self.common.send_dmabuf_feedback(&output, &states, |_| None);
                        virt.feedback = Some(
                            self.common
                                .shell
                                .read()
                                .take_presentation_feedback(&output, &states),
                        );
                        virt.timings.submitted_for_presentation(&self.common.clock);
                    }
                    None => virt.timings.discard_current_frame(),
                }
                // A commit that changed nothing leaves this tick's draw for one that does.
                virt.drew_on_commit = sent;
            }
        }
        self.common.virtual_outputs.outputs.push(virt);
    }

    /// The capture moment of a frame whose first commit was held: draw what the game has
    /// committed since, as the tick does for other frames.
    fn draw_virtual_output_late(&mut self, name: &str) {
        let Some(mut virt) = self.common.virtual_outputs.take(name) else {
            return;
        };
        let output = virt.output.clone();
        // Turned off since the tick: the next tick draws.
        if !virt.late.active {
            self.common.virtual_outputs.outputs.push(virt);
            return;
        }
        let frames = output.take_pending_frames();
        let dirty = output
            .user_data()
            .get::<VirtualMarker>()
            .is_some_and(|marker| {
                marker.committed.store(false, Ordering::Relaxed);
                marker.dirty.swap(false, Ordering::Relaxed)
            });
        if !frames.is_empty() || dirty {
            virt.timings.start_render(&self.common.clock);
            match draw(&mut self.backend, &self.common, &mut virt, frames) {
                Some((states, _)) => {
                    self.common.update_primary_output(&output, &states);
                    self.common.send_dmabuf_feedback(&output, &states, |_| None);
                    virt.feedback = Some(
                        self.common
                            .shell
                            .read()
                            .take_presentation_feedback(&output, &states),
                    );
                    virt.timings.submitted_for_presentation(&self.common.clock);
                }
                None => virt.timings.discard_current_frame(),
            }
        }
        self.common.virtual_outputs.outputs.push(virt);
    }
}

/// Collect the output's elements once and draw them straight into each pending
/// capture buffer; the states say which surfaces were shown.
fn draw(
    backend: &mut BackendData,
    common: &Common,
    virt: &mut VirtualOutput,
    frames: Vec<(SessionRef, Frame)>,
) -> Option<(RenderElementStates, bool)> {
    let target = frames
        .first()
        .and_then(|(_, frame)| get_dmabuf(&frame.buffer()).ok().cloned());
    let renderer = backend.offscreen_renderer(|kms| {
        let render_node = (*kms.primary_node.read().unwrap())?;
        Some(KmsNodes {
            render_node,
            target_node: target
                .as_ref()
                .and_then(|dmabuf| dmabuf.node())
                .unwrap_or(render_node),
            copy_format: target
                .as_ref()
                .map(|dmabuf| dmabuf.format().code)
                .unwrap_or(Fourcc::Abgr8888),
        })
    });
    match renderer {
        Ok(RendererRef::Glow(renderer)) => draw_with(renderer, common, virt, frames),
        Ok(RendererRef::GlMulti(mut renderer)) => {
            draw_with::<GlMultiRenderer<'_>>(&mut renderer, common, virt, frames)
        }
        Err(err) => {
            warn!(?err, "No renderer for a virtual output");
            for (_, frame) in frames {
                frame.fail(CaptureFailureReason::Unknown);
            }
            None
        }
    }
}

fn draw_with<R>(
    renderer: &mut R,
    common: &Common,
    virt: &mut VirtualOutput,
    frames: Vec<(SessionRef, Frame)>,
) -> Option<(RenderElementStates, bool)>
where
    R: AsGlowRenderer,
    R::TextureId: Send + Clone + 'static,
    CosmicElement<R>: RenderElement<R>,
    CosmicMappedRenderElement<R>: RenderElement<R>,
    WorkspaceRenderElement<R>: RenderElement<R>,
{
    let output = &virt.output;
    let game_drawn = (virt.reveal.awaited.as_deref())
        .is_some_and(|unit| common.shell.read().unit_shows_on(unit, output));
    let was_shown = virt.reveal.shown;
    let showing = virt.reveal.showing(|_| game_drawn);
    // Everything it shows is a capture, so surfaces left out of captures never are.
    let elements = if !showing {
        Ok(Vec::new())
    } else {
        let _capture = CapturePass::begin();
        output_elements(
            None,
            renderer,
            &common.shell,
            common.clock.now(),
            output,
            CursorMode::All,
            None,
            None,
        )
    };
    let elements = match elements {
        Ok(elements) => elements,
        Err(err) => {
            warn!(?err, "Failed to collect a virtual output's elements");
            for (_, frame) in frames {
                frame.fail(CaptureFailureReason::Unknown);
            }
            return None;
        }
    };
    virt.timings.elements_done(&common.clock);
    let (changed, states) = match virt.damage_tracker.damage_output(1, &elements) {
        Ok((damage, states)) => (damage.is_some(), states),
        Err(err) => {
            warn!(?err, "A virtual output lost its mode");
            for (_, frame) in frames {
                frame.fail(CaptureFailureReason::Unknown);
            }
            return None;
        }
    };

    virt.changes.on_draw(changed);
    let now = Duration::from(common.clock.now());
    let transform = output.current_transform();
    let mut sent = false;
    let mut first_presented = None;
    for (session, frame) in frames {
        // A capture that has the last change waits for the next one: a picture of nothing new
        // would cost an encode and, drawn on a commit, the tick's one draw.
        session
            .user_data()
            .insert_if_missing_threadsafe(SeenChange::default);
        let seen = session.user_data().get::<SeenChange>().unwrap();
        if !virt.changes.owed(seen, now) {
            output.clone().add_frame(session, frame);
            continue;
        }
        sent = true;
        match render_output_capture(renderer, &session, frame, transform, &elements) {
            Ok(Some(pending)) => {
                let presented = Duration::from(common.clock.now());
                first_presented.get_or_insert(presented);
                pending.send_success_when_ready(transform, &common.event_loop_handle, presented);
            }
            Ok(None) => {}
            Err(err) => warn!(?err, "Failed to draw a virtual output's capture"),
        }
    }
    if sent {
        virt.changes.on_sent(now);
    }
    virt.timings.draw_done(&common.clock);
    if showing && !was_shown {
        info!(name = %output.name(), "the stream output shows its game, black before");
    }
    if let Some(presented) = first_presented
        && game_drawn
        && let Some(unit) = virt.reveal.awaited.take()
    {
        info!(name = %output.name(), %unit, "the game is in the stream output's picture");
        crate::dbus::stream_output::game_drawn(&virt.owner, &output.name(), presented);
    }
    Some((states, sent))
}

/// Whether a stream output's picture shows what is on it. Until the game placed on it has drawn
/// it is black, so a stream never starts on the box's wallpaper, shell or other windows.
#[derive(Default)]
struct Reveal {
    /// The unit of the game placed here, until a picture shows it.
    awaited: Option<String>,
    /// A picture has shown the game; from then on the pictures are never black again.
    shown: bool,
}

impl Reveal {
    /// Whether this picture shows what is on the output; `drawn` says if the awaited unit has drawn.
    fn showing(&mut self, drawn: impl Fn(&str) -> bool) -> bool {
        self.shown |= self.awaited.as_deref().is_some_and(drawn);
        self.shown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_names_are_told_from_screens() {
        assert!(is_stream_name("VIRTUAL-136"));
        for name in ["Virtual-1", "VIRTUAL-", "VIRTUAL-1a", "eDP-1", "HDMI-A-1"] {
            assert!(!is_stream_name(name), "{name}");
        }
    }

    #[test]
    fn a_mode_is_refused_outside_what_the_clock_and_renderer_take() {
        assert!(StreamMode::new(2400, 1080, 120_000).is_ok());
        assert!(StreamMode::new(0, 1080, 120_000).is_err());
        assert!(StreamMode::new(2400, 9000, 120_000).is_err());
        assert!(StreamMode::new(2400, 1080, 1_000).is_err());
        assert!(StreamMode::new(2400, 1080, 600_000).is_err());
    }

    #[test]
    fn a_frame_interval_stays_within_two_percent_of_the_mode() {
        let nominal = StreamMode::new(1280, 720, 90_000).unwrap().interval();
        assert_eq!(allowed_interval(nominal, 0), Ok(nominal));
        // A phone's 89.73 Hz, and a slew of half a percent around it.
        for asked in [11_144_545, 11_200_000, 11_090_000] {
            assert_eq!(
                allowed_interval(nominal, asked),
                Ok(Duration::from_nanos(asked))
            );
        }
        assert!(allowed_interval(nominal, 16_666_666).is_err());
        assert!(allowed_interval(nominal, 10_000_000).is_err());
    }

    #[test]
    fn callbacks_go_out_a_lead_before_the_grid() {
        let us = Duration::from_micros;
        let (grid, interval) = (us(100_000), us(10_000));
        assert_eq!(
            next_callbacks(grid, interval, us(0), us(100_100)),
            us(110_000)
        );
        assert_eq!(
            next_callbacks(grid, interval, us(3_000), us(100_100)),
            us(107_000)
        );
        // A lead that grew past the time left aims at the grid moment after.
        assert_eq!(
            next_callbacks(grid, interval, us(9_950), us(100_100)),
            us(110_050)
        );
    }

    #[test]
    fn the_lead_follows_what_the_game_takes_to_draw() {
        let us = Duration::from_micros;
        let interval = us(11_111);
        let mut lead = FrameLead::default();
        let mut now = us(0);
        // Within the dead band counts as there.
        let near =
            |lead: &FrameLead, want: Duration| lead.lead.abs_diff(want) <= FrameLead::DEAD_BAND;
        let mut frames = |lead: &mut FrameLead, took: u64, count: usize| {
            for _ in 0..count {
                now += interval;
                lead.on_callbacks(now);
                lead.on_commit(now + us(took), interval);
                // A second commit in the same frame says nothing.
                lead.on_commit(now + us(took + 500), interval);
            }
        };
        // Not asked to follow: callbacks stay on the grid.
        frames(&mut lead, 3_000, 20);
        assert_eq!(lead.lead, us(0));
        lead.set(-1, interval);
        frames(&mut lead, 3_000, 20);
        assert!(near(&lead, us(3_000)), "{:?}", lead.lead);
        let settled = lead.lead;
        // One slow frame moves nothing; a heavier scene does, within a few frames.
        frames(&mut lead, 30_000, 1);
        assert_eq!(lead.lead, settled);
        frames(&mut lead, 7_000, 30);
        assert!(near(&lead, us(7_000)), "{:?}", lead.lead);
        // A game slower than the output keeps a quarter of a frame after the grid.
        frames(&mut lead, 10_500, 40);
        assert!(near(&lead, interval * 3 / 4), "{:?}", lead.lead);
        assert!(lead.lead <= interval * 3 / 4);
        lead.set(2_000_000, interval);
        frames(&mut lead, 7_000, 20);
        assert_eq!(lead.lead, us(2_000));
        lead.set(0, interval);
        assert_eq!(lead.lead, us(0));
    }

    /// What one frame of a stream output came to.
    #[derive(Debug, Clone, Copy)]
    struct Shown {
        /// The first commit was answered and not drawn.
        held: bool,
        /// When the picture was drawn, after the callbacks; `None` when the tick draws it.
        at: Option<Duration>,
        /// The picture was of the second frame.
        fresh: bool,
    }

    /// One frame of an output, wired as `tick_virtual_output` and
    /// `draw_virtual_output_on_commit` are, around a game that commits `first` after the
    /// callbacks and, when that frame is held, again `second` after them.
    fn late_frame(
        late: &mut LateFrame,
        now: &mut Duration,
        first: Option<u64>,
        second: u64,
    ) -> Shown {
        let us = Duration::from_micros;
        let interval = us(11_111);
        *now += interval;
        let capture = late.on_callbacks(*now, interval);
        let mut shown = Shown {
            held: false,
            at: capture,
            fresh: false,
        };
        let Some(first) = first else {
            return shown;
        };
        match late.on_commit(*now + us(first), true) {
            OnCommit::Answer => {
                shown.held = true;
                assert!(late.waits_for_fresh());
                // A capture that asks for a picture gets none of the held frame.
                assert_eq!(late.on_commit(*now + us(first), false), OnCommit::Wait);
                assert!(late.waits_for_fresh());
                assert_eq!(late.on_commit(*now + us(second), true), OnCommit::Wait);
                shown.fresh = capture.is_some_and(|at| us(second) <= at);
            }
            OnCommit::Wait => assert!(capture.is_some()),
            OnCommit::Draw => {
                assert!(capture.is_none());
                shown.at = Some(us(first));
            }
        }
        assert!(!late.waits_for_fresh());
        shown
    }

    /// `count` such frames. Says how many were held.
    fn late_frames(
        late: &mut LateFrame,
        now: &mut Duration,
        first: Option<u64>,
        second: u64,
        count: usize,
    ) -> usize {
        (0..count)
            .filter(|_| late_frame(late, now, first, second).held)
            .count()
    }

    #[test]
    fn a_game_that_waits_in_its_swap_draws_a_second_frame() {
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        // Not asked for: every commit is drawn, and so is a capture that asks.
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 4_200, 40), 0);
        assert_eq!(late.on_commit(now, false), OnCommit::Draw);
        late.set(true);
        // A window of frames shows the game answers callbacks at once.
        assert_eq!(
            late_frames(&mut late, &mut now, Some(200), 4_200, LateFrame::WINDOW),
            0
        );
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 4_200, 500), 500);
        // A hitch changes nothing.
        assert_eq!(late_frames(&mut late, &mut now, Some(9_000), 0, 1), 0);
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 4_200, 100), 100);
        late.set(false);
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 4_200, 40), 0);
    }

    #[test]
    fn a_game_that_draws_on_the_callback_or_its_own_timer_is_left_alone() {
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        late.set(true);
        assert_eq!(late_frames(&mut late, &mut now, Some(3_000), 0, 200), 0);
        // On its own timer: commits at any moment of the frame, and none in some.
        let mut held = 0;
        for frame in 0..400u64 {
            let first = (frame % 4 != 3).then_some(frame * 2_711 % 11_000);
            held += late_frames(&mut late, &mut now, first, 0, 1);
        }
        assert_eq!(held, 0);
        // One that draws on the callback in 0.6 ms commits as soon as a game in its swap
        // would. Its second frame takes as long as the first, and that ends it.
        let mut late = LateFrame::default();
        late.set(true);
        assert_eq!(
            late_frames(&mut late, &mut now, Some(600), 1_200, 800),
            LateFrame::ENOUGH
        );
    }

    #[test]
    fn two_draws_that_do_not_fit_end_it_for_longer_each_time() {
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        late.set(true);
        fn gap(late: &mut LateFrame, now: &mut Duration, second: u64) -> usize {
            let mut frames = 0;
            while late_frames(late, now, Some(200), second, 1) == 0 {
                frames += 1;
                assert!(frames < 100_000);
            }
            frames
        }
        // Held frames until it stops, the one that ended `gap` included.
        fn tries(late: &mut LateFrame, now: &mut Duration) -> usize {
            1 + late_frames(late, now, Some(200), 8_200, 20)
        }
        // 8.2 ms to the second frame leaves no time to draw the held one in an 11.1 ms frame.
        assert_eq!(gap(&mut late, &mut now, 8_200), LateFrame::WINDOW);
        assert_eq!(tries(&mut late, &mut now), LateFrame::ODD + 1);
        let first = gap(&mut late, &mut now, 8_200);
        assert!((860..=900).contains(&first), "{first}");
        assert_eq!(tries(&mut late, &mut now), LateFrame::ODD + 1);
        let second = gap(&mut late, &mut now, 8_200);
        assert!((1_760..=1_800).contains(&second), "{second}");
        // The wait doubles up to 320 s and no further.
        let mut longest = 0;
        for _ in 0..7 {
            tries(&mut late, &mut now);
            longest = gap(&mut late, &mut now, 8_200);
        }
        assert!((28_700..=28_810).contains(&longest), "{longest}");
        // A lighter scene holds. When it gets heavy again that shows after a few frames, and
        // the wait is the short one again.
        assert_eq!(
            late_frames(&mut late, &mut now, Some(200), 4_200, 1_000),
            1_000
        );
        assert_eq!(
            late_frames(&mut late, &mut now, Some(200), 8_200, 20),
            LateFrame::ODD + 1
        );
        let again = gap(&mut late, &mut now, 8_200);
        assert!((860..=900).contains(&again), "{again}");
    }

    #[test]
    fn a_game_still_drawing_at_the_callbacks_ends_it() {
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        late.set(true);
        late_frames(&mut late, &mut now, Some(200), 4_200, 100);
        // Commits that were not waiting are not held, and a few of them end it.
        assert_eq!(late_frames(&mut late, &mut now, Some(5_300), 0, 3), 0);
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 4_200, 500), 0);
        // A game that stops drawing ends it too: the tick draws again.
        late_frames(&mut late, &mut now, Some(200), 4_200, 1_000);
        assert!(
            late_frame(&mut late, &mut now, Some(200), 4_200)
                .at
                .is_some()
        );
        assert_eq!(late_frames(&mut late, &mut now, None, 0, 4), 0);
        assert!(late_frame(&mut late, &mut now, None, 0).at.is_none());
        // It is not held back for that when it draws again.
        let resumed = late_frames(&mut late, &mut now, Some(200), 4_200, 60);
        assert!((40..60).contains(&resumed), "{resumed}");
    }

    #[test]
    fn captures_stay_evenly_spaced_when_the_draw_time_varies() {
        let us = Duration::from_micros;
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        late.set(true);
        // Draws of 2 to 5 ms, a different one each frame.
        let mut seed = 7u64;
        let mut second = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            2_200 + (seed >> 33) % 3_000
        };
        for _ in 0..400 {
            late_frame(&mut late, &mut now, Some(200), second());
        }
        let shown: Vec<_> = (0..2_000)
            .map(|_| late_frame(&mut late, &mut now, Some(200), second()))
            .collect();
        assert!(shown.iter().all(|frame| frame.held));
        let at = shown.iter().filter_map(|frame| frame.at);
        let (soonest, latest) = (at.clone().min().unwrap(), at.max().unwrap());
        // On a commit they would come anywhere in those 3 ms.
        assert!(latest - soonest <= us(250), "{soonest:?} to {latest:?}");
        assert!(latest <= us(5_200) + LateFrame::MARGIN);
        let stale = shown.iter().filter(|frame| !frame.fresh).count();
        assert_eq!(stale, 0);
    }

    #[test]
    fn asking_again_keeps_what_was_learned() {
        let mut late = LateFrame::default();
        let mut now = Duration::ZERO;
        late.set(true);
        assert_eq!(
            late_frames(&mut late, &mut now, Some(200), 8_200, 40),
            LateFrame::ODD + 1
        );
        // The host says it again: the wait before the next try stays.
        late.set(true);
        assert_eq!(late_frames(&mut late, &mut now, Some(200), 8_200, 400), 0);
        // Off and on is a new start, as for another game.
        late.set(false);
        late.set(true);
        assert_eq!(
            late_frames(&mut late, &mut now, Some(200), 8_200, 40),
            LateFrame::ODD + 1
        );
    }

    #[test]
    fn a_capture_gets_a_picture_of_a_change_or_of_a_still_output_only() {
        let ms = Duration::from_millis;
        let mut changes = Changes::default();
        let seen = SeenChange::default();
        // A new capture's first picture, whatever the output did.
        changes.on_draw(false);
        assert!(changes.owed(&seen, ms(1000)));
        changes.on_sent(ms(1000));
        // The tick's draw 3 ms after a commit's finds nothing new.
        changes.on_draw(false);
        assert!(!changes.owed(&seen, ms(1003)));
        changes.on_draw(true);
        assert!(changes.owed(&seen, ms(1015)));
        changes.on_sent(ms(1015));
        // A second capture has not had that change yet; the first has.
        let other = SeenChange::default();
        changes.on_draw(false);
        assert!(changes.owed(&other, ms(1016)));
        changes.on_sent(ms(1016));
        assert!(!changes.owed(&seen, ms(1017)));
        // Nothing changes any more: one picture every 100 ms.
        changes.on_draw(false);
        assert!(!changes.owed(&seen, ms(1100)));
        assert!(changes.owed(&seen, ms(1116)));
    }

    #[test]
    fn a_120_hz_mode_ticks_every_8_3_ms() {
        let mode = StreamMode::new(2400, 1080, 120_000).unwrap();
        assert_eq!(mode.interval(), Duration::from_nanos(8_333_333));
    }

    #[test]
    fn a_late_tick_keeps_to_the_grid_and_skips_missed_slots() {
        let ms = Duration::from_millis;
        assert_eq!(next_deadline(ms(100), ms(10), ms(101)), ms(110));
        assert_eq!(next_deadline(ms(100), ms(10), ms(110)), ms(120));
        assert_eq!(next_deadline(ms(100), ms(10), ms(135)), ms(140));
    }

    #[test]
    fn tick_counts_are_reported_once_per_period_and_start_over() {
        let ms = Duration::from_millis;
        let mut stats = TickStats::default();
        assert_eq!(stats.take_if_due(ms(0)), None);
        stats.note(ms(1), 1, true);
        stats.note(ms(3), 0, false);
        assert_eq!(stats.take_if_due(ms(4_999)), None);
        let due = stats.take_if_due(ms(5_000)).unwrap();
        assert_eq!((due.ticks, due.drawn, due.captures), (2, 1, 1));
        assert_eq!((due.late_max, due.late_sum), (ms(3), ms(4)));
        assert_eq!(stats.ticks, 0);
        assert_eq!(stats.take_if_due(ms(9_999)), None);
    }

    #[test]
    fn commits_in_one_turn_of_the_loop_ask_for_one_draw() {
        let mode = StreamMode::new(640, 480, 60_000).unwrap();
        let virt = new_output("VIRTUAL-1", mode, (1920, 0), 1.0);
        let game = SurfacePairs::default();
        assert_eq!(
            note_picture(&virt, Some(game.clone())).as_deref(),
            Some("VIRTUAL-1")
        );
        assert_eq!(note_picture(&virt, None), None);
        assert_eq!(waiting_commit(&virt).as_deref(), Some("VIRTUAL-1"));
        let drawn = commit_draw_started(&virt);
        assert!(drawn.len() == 1 && Arc::ptr_eq(&drawn[0], &game));
        assert_eq!(note_picture(&virt, None).as_deref(), Some("VIRTUAL-1"));
        assert!(commit_draw_started(&virt).is_empty());
    }

    /// When each picture of a game is drawn, if it comes at `came` (us): at once, or held.
    fn drawn_at(game: &SurfacePairs, came: impl IntoIterator<Item = u64>) -> Vec<u64> {
        let interval = Duration::from_nanos(8_333_333);
        let mut hold = Hold::default();
        came.into_iter()
            .map(|at| {
                let now = Duration::from_micros(at);
                let until = hold.on_pictures(std::slice::from_ref(game), now, interval);
                assert_eq!(hold.holds(now), until.is_some());
                until.unwrap_or(now).as_micros() as u64
            })
            .collect()
    }

    /// Pairs of pictures every 33.1 ms, the second `apart(pair)` us after the first.
    fn in_pairs(count: u64, apart: impl Fn(u64) -> u64) -> Vec<u64> {
        (0..count)
            .flat_map(|pair| [pair * 33_100, pair * 33_100 + apart(pair)])
            .collect()
    }

    #[test]
    fn two_pictures_drawn_at_once_are_spaced_evenly() {
        // What a streamed game did: 2 ms apart, or up to a 120 Hz refresh when it waits for one.
        for apart in [(|_| 2_000) as fn(u64) -> u64, |pair| {
            500 + pair * 211 % 7_800
        }] {
            let came = in_pairs(60, apart);
            let drawn = drawn_at(&SurfacePairs::default(), came.iter().copied());
            let settled = Pairs::WINDOW + 1;
            for (came, drawn) in came.chunks(2).zip(drawn.chunks(2)) {
                assert_eq!(came[0], drawn[0], "the first of a pair never waits");
            }
            for gap in drawn[settled..].windows(2).map(|at| at[1] - at[0]) {
                assert!(
                    (16_000..=17_100).contains(&gap),
                    "{gap} us between pictures"
                );
            }
        }
    }

    #[test]
    fn a_game_that_draws_one_picture_at_a_time_never_waits() {
        let jitter = |n: u64, by: u64| n * 7_919 % by;
        let even: Vec<u64> = (0..500).map(|n| n * 16_550 + jitter(n, 5_000)).collect();
        assert_eq!(
            drawn_at(&SurfacePairs::default(), even.iter().copied()),
            even
        );
        let fast: Vec<u64> = (0..500).map(|n| n * 8_333 + jitter(n, 3_000)).collect();
        assert_eq!(
            drawn_at(&SurfacePairs::default(), fast.iter().copied()),
            fast
        );
        // More pictures than the output has frames: the tick already takes one of each.
        let pairs_at_240 = (0..500).map(|n| n / 2 * 8_333 + n % 2 * 1_000);
        let came: Vec<u64> = pairs_at_240.collect();
        assert_eq!(
            drawn_at(&SurfacePairs::default(), came.iter().copied()),
            came
        );
    }

    #[test]
    fn pictures_one_and_two_refreshes_apart_never_wait() {
        // Such as 40 a second on 60 Hz, 60 on 90 Hz and 80 on 120 Hz.
        for refresh in [8_333, 11_111, 16_667] {
            let came: Vec<u64> = (0..200).map(|n| (n * 3 / 2) * refresh).collect();
            let drawn = drawn_at(&SurfacePairs::default(), came.iter().copied());
            assert_eq!(drawn, came, "{refresh} us");
        }
    }

    #[test]
    fn pairs_slower_than_a_game_at_60_never_wait() {
        let came: Vec<u64> = (0..200).map(|n| n / 2 * 66_700 + n % 2 * 2_000).collect();
        assert_eq!(
            drawn_at(&SurfacePairs::default(), came.iter().copied()),
            came
        );
    }

    #[test]
    fn two_even_surfaces_are_not_a_pair() {
        let interval = Duration::from_nanos(8_333_333);
        let surfaces = [SurfacePairs::default(), SurfacePairs::default()];
        let mut hold = Hold::default();
        for (n, at) in in_pairs(60, |_| 2_000).into_iter().enumerate() {
            let surface = std::slice::from_ref(&surfaces[n % 2]);
            let now = Duration::from_micros(at);
            assert_eq!(hold.on_pictures(surface, now, interval), None);
        }
    }

    #[test]
    fn a_running_hold_is_never_made_longer() {
        let interval = Duration::from_nanos(8_333_333);
        let games = [SurfacePairs::default(), SurfacePairs::default()];
        let mut hold = Hold::default();
        let mut came: Vec<_> = in_pairs(60, |_| 2_000)
            .into_iter()
            .flat_map(|at| [(at, 0), (at + 9_000, 1)])
            .collect();
        came.sort_unstable();
        let mut held = 0;
        for (at, game) in came {
            let now = Duration::from_micros(at);
            let before = hold.0.filter(|until| now < *until);
            let started = hold.on_pictures(&games[game..=game], now, interval);
            held += started.is_some() as u32;
            assert!(before.is_none() || (started.is_none() && hold.0 == before));
        }
        assert!(held > 30, "{held} holds");
    }

    #[test]
    fn a_game_that_stops_drawing_pairs_stops_waiting() {
        let pairs = SurfacePairs::default();
        let came = in_pairs(40, |_| 2_000);
        assert_ne!(drawn_at(&pairs, came.iter().copied()), came);
        // One slow pair leaves it on.
        let start = 40 * 33_100 + 60_000;
        let more: Vec<u64> = came.iter().take(20).map(|at| at + start).collect();
        assert_ne!(drawn_at(&pairs, more.iter().copied())[1], more[1]);
        assert!(pairs.lock().unwrap().active);
        let start = start + 10 * 33_100;
        let even: Vec<u64> = (0..60).map(|n| start + n * 16_550).collect();
        let drawn = drawn_at(&pairs, even.iter().copied());
        assert_eq!(drawn, even);
        assert!(!pairs.lock().unwrap().active);
        // After a pause the window starts over.
        let later = start + 60 * 16_550 + 400_000;
        assert_eq!(
            drawn_at(&pairs, [later, later + 2_000]),
            [later, later + 2_000]
        );
    }

    #[test]
    fn only_a_virtual_output_takes_its_render_request() {
        let mode = StreamMode::new(640, 480, 60_000).unwrap();
        let virt = new_output("VIRTUAL-1", mode, (1920, 0), 1.0);
        assert!(is_virtual(&virt));
        assert!(schedule_render(&virt));
        let marker = virt.user_data().get::<VirtualMarker>().unwrap();
        assert!(marker.dirty.load(Ordering::Relaxed));

        let screen = Output::new(
            "DP-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        assert!(!is_virtual(&screen));
        assert!(!schedule_render(&screen));
    }

    #[test]
    fn a_stream_output_is_black_until_its_game_draws_and_shows_it_from_then_on() {
        let mut reveal = Reveal {
            awaited: Some("game.scope".to_owned()),
            shown: false,
        };
        assert!(
            !reveal.showing(|_| false),
            "nothing placed has drawn: black"
        );
        assert!(!reveal.showing(|_| false), "still black on the next draw");
        assert!(
            !reveal.showing(|unit| unit == "other.scope"),
            "another unit drawing is not the game"
        );
        assert!(reveal.showing(|_| true), "the game drew: its picture");
        // The draw that saw the game also took the awaited unit.
        reveal.awaited.take();
        assert!(
            reveal.showing(|_| false),
            "later draws do not blank it again"
        );
        let mut none = Reveal::default();
        assert!(!none.showing(|_| true), "no game placed: black");
    }

    #[test]
    fn a_virtual_output_carries_the_asked_mode() {
        let mode = StreamMode::new(2400, 1080, 120_000).unwrap();
        let output = new_output("VIRTUAL-1", mode, (1920, 0), 1.0);
        let current = output.current_mode().unwrap();
        assert_eq!(current.size, (2400, 1080).into());
        assert_eq!(current.refresh, 120_000);
        assert_eq!(output.current_location(), (1920, 0).into());
        assert_eq!(output.config().mode, ((2400, 1080), Some(120_000)));
    }

    fn screen_at(scale: f64) -> Output {
        let screen = Output::new(
            "eDP-1".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        );
        let mode = Mode {
            size: (2560, 1600).into(),
            refresh: 60_000,
        };
        screen.change_current_state(Some(mode), None, Some(Scale::Fractional(scale)), None);
        screen
            .user_data()
            .insert_if_missing(|| RefCell::new(OutputConfig::default()));
        screen
    }

    // The laptop at 150% made X see a 2400x1080 stream output as 3600x1620.
    #[test]
    fn x_sees_a_virtual_output_at_its_pixel_size_whatever_the_screen_scale() {
        use crate::xwayland::xwayland_scale_for;
        use cosmic_comp_config::XwaylandDescaling;

        let mode = StreamMode::new(2400, 1080, 120_000).unwrap();
        for descaling in [XwaylandDescaling::Fractional, XwaylandDescaling::Enabled] {
            for screen_scale in [1.0, 1.25, 1.5, 2.0] {
                let screen = screen_at(screen_scale);
                let stream = new_output("VIRTUAL-1", mode, (1707, 0), 1.0);
                let x_scale = xwayland_scale_for(descaling, [&screen, &stream].into_iter());
                assert_eq!(
                    x_scale,
                    xwayland_scale_for(descaling, std::iter::once(&screen)),
                    "a stream output never sets the X scale"
                );

                let stream = new_output("VIRTUAL-1", mode, (1707, 0), x_scale);
                // What smithay's xdg_output gives a client at X's scale.
                let logical = stream
                    .current_mode()
                    .unwrap()
                    .size
                    .to_f64()
                    .to_logical(stream.current_scale().fractional_scale());
                let in_x = (
                    (logical.w * x_scale).round() as i32,
                    (logical.h * x_scale).round() as i32,
                );
                assert_eq!(in_x, (2400, 1080), "{descaling:?} at {screen_scale}");
            }
        }

        // Lid closed: only the stream output, so X runs at 1.
        let stream = new_output("VIRTUAL-1", mode, (0, 0), 1.0);
        let only = xwayland_scale_for(XwaylandDescaling::Fractional, std::iter::once(&stream));
        assert_eq!(only, 1.0);
    }

    // Logical places are whole, so at 150% the stream starts at 1707 (the screen's rounded width)
    // and X, which scales that to pixels, puts it at 2561 beside a 2560 wide screen. Never worse.
    #[test]
    fn x_sees_a_stream_output_at_most_a_pixel_from_the_screen_edge() {
        let mode = StreamMode::new(2400, 1080, 120_000).unwrap();
        for step in 0..=40 {
            let scale = 1.0 + f64::from(step) * 0.05;
            let screen = screen_at(scale);
            let stream = new_output("VIRTUAL-1", mode, (0, 0), scale);
            place_virtual_outputs([&screen, &stream]);
            let logical_edge = screen.geometry().loc.x + screen.geometry().size.w;
            assert_eq!(stream.current_location().x, logical_edge, "scale {scale}");
            let in_x = (f64::from(stream.current_location().x) * scale).round() as i32;
            assert!((in_x - 2560).abs() <= 1, "scale {scale}: X at {in_x}");
        }
    }

    // A laptop screen going from 150% to 100% grew from 1707 to 2560 wide, over the stream.
    #[test]
    fn a_screen_that_grows_or_arrives_never_overlaps_a_stream_output() {
        let mode = StreamMode::new(2400, 1080, 120_000).unwrap();
        let screen = screen_at(1.5);
        let first = new_output("VIRTUAL-1", mode, (1707, 0), 1.5);
        let second = new_output("VIRTUAL-2", mode, (1707 + 1600, 0), 1.5);
        assert!(!place_virtual_outputs([&second, &screen, &first]));

        let apart = |screens: &[&Output]| {
            for stream in [&first, &second] {
                for screen in screens {
                    assert!(!stream.geometry().overlaps(screen.geometry()));
                }
                assert_eq!(stream.current_mode().unwrap().size, (2400, 1080).into());
                assert_eq!(stream.geometry().size, (1600, 720).into(), "no new size");
            }
            assert!(!first.geometry().overlaps(second.geometry()));
            assert!(first.current_location().x < second.current_location().x);
        };

        screen.change_current_state(None, None, Some(Scale::Fractional(1.0)), None);
        assert!(place_virtual_outputs([&second, &screen, &first]));
        assert_eq!(first.current_location(), (2560, 0).into());
        assert_eq!(second.current_location(), (2560 + 1600, 0).into());
        assert_eq!(first.config().position, (2560, 0));
        apart(&[&screen]);

        let monitor = screen_at(1.0);
        monitor.change_current_state(None, None, None, Some((2560, 400).into()));
        assert!(place_virtual_outputs([&screen, &monitor, &first, &second]));
        assert_eq!(first.current_location(), (2560 * 2, 0).into());
        apart(&[&screen, &monitor]);

        // Back to one screen at 150%: they follow it, with no gap left.
        screen.change_current_state(None, None, Some(Scale::Fractional(1.5)), None);
        assert!(place_virtual_outputs([&screen, &first, &second]));
        assert_eq!(first.current_location(), (1707, 0).into());
        apart(&[&screen]);
    }
}
