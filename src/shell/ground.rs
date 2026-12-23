//! What a workspace's desktop stands on until its own wallpaper is up.
//!
//! Each workspace's wallpaper client starts with the workspace and takes
//! seconds to put a picture on screen. The workspace registry has that picture
//! ready for every workspace, so the desktop shows it from the first frame of
//! a switch, and the client's surface takes over without a visible change.
//!
//! Only a descriptor and a small copy are kept per workspace. The full picture
//! is read when a desktop without a wallpaper of its own is about to show, and
//! dropped once that wallpaper is opaque.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Kind;
use smithay::backend::renderer::element::memory::{
    MemoryRenderBuffer, MemoryRenderBufferRenderElement,
};
use smithay::backend::renderer::{ImportAll, ImportMem};
use smithay::output::Output;
use smithay::utils::{Buffer, Logical, Physical, Point, Rectangle, Size, Transform};

use crate::backend::render::element::AsGlowRenderer;
use crate::backend::render::wayland::washed_surface::{
    DesktopWashShader, GroundElement, WashedSurfaceRenderElement,
};
use crate::shell::last_wallpaper;
use crate::utils::prelude::OutputExt;

/// How long one wallpaper takes to become another on a desktop in view.
pub const CROSSFADE: Duration = Duration::from_millis(350);
/// The longest a switch waits for a picture that only has to be read.
pub const SWITCH_WAIT: Duration = Duration::from_millis(120);
/// The longest a new session stays behind the last one's frame for its picture.
pub const REVEAL_WAIT: Duration = Duration::from_secs(8);
/// How much of that a registry gets that is there and says nothing.
pub const REGISTRY_WAIT: Duration = Duration::from_secs(2);
/// The longest a screen keeps its last frame while the wallpaper that was on it
/// is read back.
const READ_BACK: Duration = Duration::from_millis(500);
/// How long another workspace's wallpaper stands in for one that has no picture.
/// By then its own client would have drawn it: the file is gone or damaged.
const NO_PICTURE: Duration = Duration::from_secs(10);
/// How long after a change the wallpaper it replaced may still be on screen.
const REPLACED: Duration = Duration::from_secs(5);
/// The id of a plain colour: never a workspace's wallpaper.
const PLAIN: u64 = 0;
/// The widest a small copy is.
const SMALL: u32 = 640;

/// A wallpaper's size in the pixels its client draws for an output.
pub type Pixels = (u32, u32);

/// A picture in memory, as the renderer takes it.
#[derive(Debug, Clone)]
pub struct Painting {
    pixels: MemoryRenderBuffer,
    size: Size<i32, Logical>,
}

impl Painting {
    /// The whole picture over `fills`, washed with `wash` as the wallpaper it
    /// stands in for is, or the colours would jump as that one takes over.
    pub fn element<R>(
        &self,
        renderer: &mut R,
        location: Point<f64, Physical>,
        fills: Size<i32, Logical>,
        alpha: f32,
        wash: Option<iced_core::Color>,
    ) -> Result<GroundElement<R>, R::Error>
    where
        R: AsGlowRenderer + ImportAll + ImportMem,
        R::TextureId: Send + Clone + 'static,
    {
        let picture = MemoryRenderBufferRenderElement::from_buffer(
            renderer,
            location,
            &self.pixels,
            Some(alpha),
            Some(Rectangle::from_size(self.size.to_f64())),
            Some(fills),
            Kind::Unspecified,
        )?;
        Ok(match wash {
            Some(color) => GroundElement::Washed(WashedSurfaceRenderElement::new(
                picture,
                DesktopWashShader::get(renderer),
                color,
            )),
            None => GroundElement::Plain(picture),
        })
    }
}

/// One workspace's wallpaper at one size.
#[derive(Debug, Clone)]
pub struct Picture {
    pub realm: String,
    id: u64,
    pub buffer: Painting,
}

impl Picture {
    /// One colour for the whole of `realm`'s desktop, where there is no picture.
    fn plain(realm: &str, [r, g, b]: [f32; 3]) -> Self {
        let byte = |channel: f32| (channel.clamp(0.0, 1.0) * 255.0).round() as u8;
        let whole: Size<i32, Buffer> = (1, 1).into();
        let pixels = MemoryRenderBuffer::from_slice(
            &[byte(b), byte(g), byte(r), 255],
            Fourcc::Xrgb8888,
            whole,
            1,
            Transform::Normal,
            Some(vec![Rectangle::from_size(whole)]),
        );
        Self {
            realm: realm.to_string(),
            id: PLAIN,
            buffer: Painting {
                pixels,
                size: (1, 1).into(),
            },
        }
    }

    fn is_wallpaper_of(&self, realm: &str) -> bool {
        self.id != PLAIN && self.realm == realm
    }
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

/// What is under a desktop.
#[derive(Debug, Clone, PartialEq)]
pub enum Under<P> {
    /// The wallpaper surfaces of this realm; the machine's own for `None`.
    Surfaces(Option<String>),
    Picture(P),
}

/// What one output shows in place of a wallpaper of the realm's own.
#[derive(Debug, Clone, PartialEq)]
pub struct Ground<P> {
    pub under: Option<Under<P>>,
    /// Coming in over it, since when.
    pub over: Option<(P, Instant)>,
    /// Since when this realm is in view with another's wallpaper.
    since: Option<Instant>,
}

impl<P> Default for Ground<P> {
    fn default() -> Self {
        Self {
            under: None,
            over: None,
            since: None,
        }
    }
}

impl<P: Clone + PartialEq> Ground<P> {
    /// The realm's own wallpaper is opaque: nothing under it shows.
    pub fn settle(&mut self) -> bool {
        self.since = None;
        self.under.take().is_some() | self.over.take().is_some()
    }

    /// `realm` is about to go off this output, with its own wallpaper up or not.
    pub fn leave(&mut self, realm: &str, own: bool, now: Instant) {
        self.since = Some(now);
        if own {
            self.under = Some(Under::Surfaces(Some(realm.to_string())));
        } else if let Some((over, _)) = &self.over {
            self.under = Some(Under::Picture(over.clone()));
        }
        self.over = None;
    }

    /// Bring `target`, the realm's picture, on: at once where `cut` or where
    /// nothing is shown yet, else over what is.
    pub fn show(&mut self, target: &P, cut: bool, now: Instant) -> bool {
        if self.under.as_ref() == Some(&Under::Picture(target.clone())) {
            return self.over.take().is_some();
        }
        if cut || self.under.is_none() {
            self.under = Some(Under::Picture(target.clone()));
            self.over = None;
            return true;
        }
        match &self.over {
            Some((over, since)) if over == target => {
                if now.duration_since(*since) < CROSSFADE {
                    return false;
                }
                self.under = Some(Under::Picture(target.clone()));
                self.over = None;
            }
            over => {
                if let Some((over, _)) = over {
                    self.under = Some(Under::Picture(over.clone()));
                }
                self.over = Some((target.clone(), now));
            }
        }
        true
    }

    /// How far the one coming in is.
    pub fn over_alpha(&self, now: Instant) -> f32 {
        self.over.as_ref().map_or(0.0, |(_, since)| {
            let t = now.duration_since(*since).as_secs_f32() / CROSSFADE.as_secs_f32();
            let t = t.clamp(0.0, 1.0);
            // Smoothstep: no jump at either end.
            t * t * (3.0 - 2.0 * t)
        })
    }

    /// `realm` has no picture to show: after a while stop showing another
    /// workspace's as if it were this one's, and show the machine's.
    fn give_up(&mut self, realm: &str, shown: impl Fn(&P) -> bool, now: Instant) -> bool {
        let late = (self.since).is_some_and(|since| now.duration_since(since) >= NO_PICTURE);
        let others = match &self.under {
            Some(Under::Surfaces(Some(of))) => of != realm,
            Some(Under::Picture(under)) => !shown(under),
            Some(Under::Surfaces(None)) | None => false,
        };
        if late && others {
            *self = Self {
                under: Some(Under::Surfaces(None)),
                ..Self::default()
            };
        }
        late && others
    }

    fn shows(&self, is: impl Fn(&P) -> bool) -> bool {
        matches!(&self.under, Some(Under::Picture(under)) if is(under))
    }
}

/// A picture the registry handed over.
#[derive(Debug)]
struct Kept {
    id: u64,
    file: Arc<File>,
    small: Option<Painting>,
    /// The one before it, and when it stopped being the wallpaper.
    replaced: Option<(u64, Arc<File>, Instant)>,
}

/// Something to do off the event loop.
#[derive(Debug)]
pub enum Job {
    /// Ask the registry for `realm`'s picture; `full` to read all of it too.
    Ask {
        realm: String,
        size: Pixels,
        epoch: u64,
        full: bool,
    },
    Read {
        realm: String,
        size: Pixels,
        id: u64,
        file: Arc<File>,
    },
    /// Read the wallpaper that was on a screen of this size last.
    Recall { size: Pixels },
    /// Write down where `realm`'s wallpaper is read from, for the next session.
    Note {
        turn: u64,
        realm: String,
        files: Vec<(Pixels, Arc<File>)>,
    },
}

/// What came of a [`Job`].
#[derive(Debug)]
pub enum Done {
    Asked {
        realm: String,
        size: Pixels,
        epoch: u64,
        /// `None` when the registry has no such picture to give.
        picture: Option<Fetched>,
    },
    /// The registry is one that has no pictures at all.
    Unsupported { realm: String, epoch: u64 },
    Read {
        realm: String,
        size: Pixels,
        id: u64,
        buffer: Option<Painting>,
    },
    Recalled {
        size: Pixels,
        /// Of this workspace.
        last: Option<(String, Painting)>,
    },
}

#[derive(Debug)]
pub struct Fetched {
    pub file: File,
    pub small: Option<Painting>,
    pub full: Option<Painting>,
}

type Key = (String, Pixels);

/// Where asking for a picture stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    Waiting,
    Given,
    /// Until the wallpaper changes or another registry answers.
    Refused,
}

/// The pictures of every workspace, and what each output shows of them.
#[derive(Default)]
pub struct Grounds {
    jobs: Option<Box<dyn Fn(Job) + Send + Sync>>,
    /// Since when `jobs` can be done, or the registry has been there without a word.
    following: Option<Instant>,
    /// Nobody is there yet, but the bus is starting the registry.
    starting: bool,
    /// The registry's workspaces; `None` until it answers.
    known: Option<Vec<String>>,
    /// There is no registry, nor could one be started.
    absent: bool,
    accents: HashMap<String, [f32; 3]>,
    /// The sizes the last session's wallpaper was looked for in, and what was found.
    recalled: HashMap<Pixels, Option<Picture>>,
    /// Whose pictures, by size and id, the next session was left word of.
    noted: Option<(String, Vec<(Pixels, u64)>)>,
    turn: u64,
    /// How many times each one's wallpaper changed.
    epochs: HashMap<String, u64>,
    /// How many registries came before this one: an answer from one of those
    /// is not this one's.
    registries: u64,
    asked: HashMap<Key, Asked>,
    reading: HashSet<(Key, u64)>,
    kept: HashMap<Key, Kept>,
    loaded: HashMap<Key, Picture>,
    /// The realm a switch waits for.
    expected: Option<String>,
    outputs: HashMap<Output, Ground<Picture>>,
    /// Outputs whose own wallpaper went, until the picture of it is read.
    lost: HashMap<Output, Lost>,
    /// The registry has no pictures: every desktop is left as it is.
    unsupported: bool,
    /// Outputs to redraw for something outside [`Self::tend`].
    stale: Vec<Output>,
    next_id: u64,
}

/// The picture an output waits for with its last frame up.
struct Lost {
    key: Key,
    id: u64,
    since: Instant,
}

impl std::fmt::Debug for Grounds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Grounds")
            .field("known", &self.known)
            .field("asked", &self.asked)
            .field("outputs", &self.outputs)
            .finish_non_exhaustive()
    }
}

/// One output as a ground sees it.
pub struct Screen {
    pub output: Output,
    pub realm: String,
    pub size: Pixels,
    /// The realm's own wallpaper is up and opaque.
    pub own: bool,
}

impl Grounds {
    /// A session with workspaces: `jobs` does what the event loop must not.
    pub fn follow(&mut self, jobs: impl Fn(Job) + Send + Sync + 'static) {
        self.jobs = Some(Box::new(jobs));
        self.following = Some(Instant::now());
    }

    /// The registry has no owner yet, and the bus was asked for it: that starts it, and
    /// answers for it if it cannot be started.
    pub fn registry_starting(&mut self) {
        self.starting = true;
    }

    /// The registry is there, and has not said anything yet.
    pub fn registry_there(&mut self, now: Instant) {
        self.starting = false;
        self.following = Some(now);
    }

    pub fn set_accents(&mut self, accents: HashMap<String, [f32; 3]>) {
        self.accents = accents;
    }

    /// The registry answered with these workspaces.
    pub fn set_known(&mut self, known: Vec<String>) {
        self.starting = false;
        self.recalled.clear();
        // What was asked for while there was none came back refused.
        if std::mem::take(&mut self.absent) {
            self.registry_left();
        }
        self.known = Some(known);
    }

    /// The registry is gone; what it gave still stands. The next one is asked
    /// again for what this one refused.
    pub fn registry_left(&mut self) {
        self.asked.clear();
        self.registries += 1;
        self.unsupported = false;
    }

    /// There is no registry to wait for.
    pub fn registry_absent(&mut self) {
        self.registry_left();
        self.starting = false;
        self.absent = true;
    }

    /// Drop everything: with an older registry nothing stands in for anything.
    fn stand_down(&mut self) {
        self.unsupported = true;
        self.asked.clear();
        self.kept.clear();
        self.loaded.clear();
        self.lost.clear();
        self.stale
            .extend(self.outputs.drain().map(|(output, _)| output));
    }

    pub fn wallpaper_changed(&mut self, realm: &str) {
        *self.epochs.entry(realm.to_string()).or_default() += 1;
        self.asked.retain(|(of, _), _| of != realm);
        let now = Instant::now();
        for (_, kept) in self.kept.iter_mut().filter(|((of, _), _)| of == realm) {
            // Until the new one comes this is still what a switch shows.
            kept.replaced = Some((kept.id, kept.file.clone(), now));
        }
    }

    fn epoch(&self, realm: &str) -> u64 {
        self.registries + self.epochs.get(realm).copied().unwrap_or_default()
    }

    /// Take in what a job brought.
    pub fn done(&mut self, done: Done) {
        match done {
            Done::Asked {
                realm,
                size,
                epoch,
                picture,
            } => {
                if epoch != self.epoch(&realm) {
                    return;
                }
                let key = (realm, size);
                let Some(picture) = picture else {
                    self.asked.insert(key, Asked::Refused);
                    return;
                };
                self.asked.insert(key.clone(), Asked::Given);
                self.next_id += 1;
                let id = self.next_id;
                let replaced = self.kept.remove(&key).and_then(|old| old.replaced);
                self.kept.insert(
                    key.clone(),
                    Kept {
                        id,
                        file: Arc::new(picture.file),
                        small: picture.small,
                        replaced,
                    },
                );
                self.loaded.remove(&key);
                if let Some(buffer) = picture.full {
                    let realm = key.0.clone();
                    self.loaded.insert(key, Picture { realm, id, buffer });
                }
            }
            Done::Unsupported { realm, epoch } => {
                if epoch == self.epoch(&realm) {
                    self.stand_down();
                }
            }
            Done::Read {
                realm,
                size,
                id,
                buffer,
            } => {
                let key = (realm, size);
                self.reading.remove(&(key.clone(), id));
                self.found(&key, id, buffer.as_ref());
                let current = self.kept.get(&key).is_some_and(|kept| kept.id == id);
                match buffer {
                    Some(buffer) if current => {
                        let realm = key.0.clone();
                        self.loaded.insert(key, Picture { realm, id, buffer });
                    }
                    // Cut short: not a picture to try again.
                    None if current => {
                        self.kept.remove(&key);
                        self.asked.insert(key, Asked::Refused);
                    }
                    _ => {}
                }
            }
            // Of no use once the registry has answered.
            Done::Recalled { size, last } => {
                if self.known.is_none()
                    && let Some((realm, buffer)) = last
                {
                    self.next_id += 1;
                    let id = self.next_id;
                    let last = Picture { realm, id, buffer };
                    self.recalled.insert(size, Some(last));
                }
            }
        }
    }

    fn read(&mut self, key: &Key) {
        let (Some(jobs), Some(kept)) = (&self.jobs, self.kept.get(key)) else {
            return;
        };
        if self.loaded.contains_key(key) || !self.reading.insert((key.clone(), kept.id)) {
            return;
        }
        jobs(Job::Read {
            realm: key.0.clone(),
            size: key.1,
            id: kept.id,
            file: kept.file.clone(),
        });
    }

    /// Whether a switch to `realm` should wait: its picture is here and only
    /// has to be read. Starts reading it.
    pub fn expect(&mut self, realm: &str, bare: &[Pixels]) -> bool {
        self.expected = Some(realm.to_string());
        let mut wait = false;
        for size in bare {
            let key = (realm.to_string(), *size);
            self.read(&key);
            wait |= !self.loaded.contains_key(&key) && self.kept.contains_key(&key);
        }
        wait
    }

    pub fn leave(&mut self, output: &Output, realm: &str, own: bool) {
        if self.jobs.is_some() && !self.unsupported {
            self.lost.remove(output);
            let ground = self.outputs.entry(output.clone()).or_default();
            ground.leave(realm, own, Instant::now());
        }
    }

    /// `realm`'s own wallpaper went from `output` while it was in view: a new
    /// one is coming, and the one it replaces stays until then. Its picture has
    /// to be read first, and the output keeps its last frame for that long.
    pub fn surface_lost(&mut self, output: &Output, realm: &str, size: Pixels) {
        let key = (realm.to_string(), size);
        let (Some(jobs), Some(kept)) = (&self.jobs, self.kept.get(&key)) else {
            return;
        };
        let (id, file) = match &kept.replaced {
            Some((id, file, since)) if since.elapsed() < REPLACED => (*id, file),
            _ => (kept.id, &kept.file),
        };
        if !(self.lost.values()).any(|lost| lost.id == id && lost.key == key) {
            jobs(Job::Read {
                realm: realm.to_string(),
                size,
                id,
                file: file.clone(),
            });
        }
        let since = Instant::now();
        self.lost.insert(output.clone(), Lost { key, id, since });
    }

    /// Picture `id` was read, or could not be: the outputs it was lost on go on.
    fn found(&mut self, key: &Key, id: u64, buffer: Option<&Painting>) {
        let Self {
            lost,
            outputs,
            stale,
            ..
        } = self;
        lost.retain(|output, lost| {
            if lost.id != id || lost.key != *key {
                return true;
            }
            if let Some(buffer) = buffer {
                let ground = outputs.entry(output.clone()).or_default();
                ground.under = Some(Under::Picture(Picture {
                    realm: key.0.clone(),
                    id,
                    buffer: buffer.clone(),
                }));
                ground.over = None;
            }
            stale.push(output.clone());
            false
        });
    }

    /// The outputs that keep their last frame for now.
    pub fn held(&self) -> impl Iterator<Item = &Output> {
        self.lost.keys()
    }

    /// Bring every output up to date. `cut` shows a picture at once instead of
    /// fading it in. The outputs whose picture changed.
    pub fn tend(&mut self, screens: &[Screen], cut: bool, now: Instant) -> Vec<Output> {
        let mut changed = std::mem::take(&mut self.stale);
        if self.jobs.is_none() || self.unsupported {
            return changed;
        }
        let Some(known) = self.known.clone() else {
            self.open(screens, now, &mut changed);
            return changed;
        };
        self.lost.retain(|output, lost| {
            let wait = now.saturating_duration_since(lost.since) < READ_BACK;
            if !wait {
                changed.push(output.clone());
            }
            wait
        });
        // The switch it waited for is over.
        (self.expected).take_if(|realm| screens.iter().any(|screen| screen.realm == *realm));
        let mut wanted: HashSet<Key> = HashSet::new();
        for screen in screens {
            let key = (screen.realm.clone(), screen.size);
            let mut ground = self.outputs.remove(&screen.output).unwrap_or_default();
            let moved = if screen.own {
                ground.settle()
            } else {
                self.read(&key);
                wanted.insert(key.clone());
                // Opened on, before it was known whose desktop this is.
                let mistaken =
                    ground.since.is_none() && ground.shows(|under| under.realm != screen.realm);
                let open = ground.under.is_none() || mistaken;
                if open {
                    ground.under = Some(if known.contains(&screen.realm) {
                        // Not the machine's wallpaper: it may have chosen another.
                        let accent = self.accents.get(&screen.realm).copied();
                        let color = accent.unwrap_or_default().map(|channel| channel / 3.0);
                        Under::Picture(Picture::plain(&screen.realm, color))
                    } else {
                        Under::Surfaces(None)
                    });
                }
                open | match self.loaded.get(&key) {
                    Some(target) => ground.show(target, cut, now),
                    None if self.asked.get(&key) == Some(&Asked::Refused) => {
                        ground.give_up(&screen.realm, |under| under.realm == screen.realm, now)
                    }
                    None => false,
                }
            };
            if moved {
                changed.push(screen.output.clone());
            }
            self.outputs.insert(screen.output.clone(), ground);
        }
        self.outputs
            .retain(|output, _| screens.iter().any(|screen| screen.output == *output));
        let expected = self.expected.as_deref();
        self.loaded
            .retain(|key, _| wanted.contains(key) || expected == Some(key.0.as_str()));

        let sizes: HashSet<Pixels> = screens.iter().map(|screen| screen.size).collect();
        self.kept
            .retain(|(realm, size), _| known.contains(realm) && sizes.contains(size));
        self.ask(&known, &sizes, &wanted);
        changed
    }

    /// What a session shows until the registry answers: the wallpaper it was left with,
    /// else plain black, since nobody knows yet whose desktop this is.
    fn open(&mut self, screens: &[Screen], now: Instant, changed: &mut Vec<Output>) {
        let (Some(jobs), Some(following)) = (&self.jobs, self.following) else {
            return;
        };
        // There are no workspaces: the machine's wallpaper is the right one.
        if self.absent {
            changed.extend(self.outputs.drain().map(|(output, _)| output));
            return;
        }
        let silent = !self.starting && now.saturating_duration_since(following) >= NO_PICTURE;
        for screen in screens {
            let last = self.recalled.entry(screen.size).or_insert_with(|| {
                jobs(Job::Recall { size: screen.size });
                None
            });
            let under = match last {
                Some(last) => Under::Picture(last.clone()),
                None if silent => Under::Surfaces(None),
                None => Under::Picture(Picture::plain("", [0.0; 3])),
            };
            let ground = self.outputs.entry(screen.output.clone()).or_default();
            if ground.under.as_ref() != Some(&under) {
                ground.under = Some(under);
                changed.push(screen.output.clone());
            }
        }
        self.outputs
            .retain(|output, _| screens.iter().any(|screen| screen.output == *output));
    }

    /// Leave word for the next session of the wallpaper `active` has on screens of `sizes`.
    pub fn remember(&mut self, active: &str, sizes: impl Iterator<Item = Pixels>) {
        let Some(jobs) = self.jobs.as_ref().filter(|_| !self.unsupported) else {
            return;
        };
        if !(self.known.iter().flatten()).any(|id| id == active) {
            return;
        }
        let sizes: std::collections::BTreeSet<Pixels> = sizes.collect();
        let kept: Vec<(Pixels, &Kept)> = (sizes.into_iter())
            .filter_map(|size| Some((size, self.kept.get(&(active.to_string(), size))?)))
            .collect();
        // Until this session has one, what the last one left is the best there is.
        if kept.is_empty() && self.noted.is_none() {
            return;
        }
        let ids = kept.iter().map(|(size, kept)| (*size, kept.id)).collect();
        let seen = Some((active.to_string(), ids));
        if self.noted == seen {
            return;
        }
        self.turn += 1;
        jobs(Job::Note {
            turn: self.turn,
            realm: active.to_string(),
            files: (kept.iter())
                .map(|(size, kept)| (*size, kept.file.clone()))
                .collect(),
        });
        self.noted = seen;
    }

    /// The desktops in view first; the rest one at a time behind them.
    fn ask(&mut self, known: &[String], sizes: &HashSet<Pixels>, wanted: &HashSet<Key>) {
        let Some(jobs) = &self.jobs else { return };
        let mut asked = std::mem::take(&mut self.asked);
        asked.retain(|(realm, size), _| known.contains(realm) && sizes.contains(size));
        let ask = |key: &Key, full: bool, asked: &mut HashMap<Key, Asked>| {
            asked.insert(key.clone(), Asked::Waiting);
            jobs(Job::Ask {
                realm: key.0.clone(),
                size: key.1,
                epoch: self.epoch(&key.0),
                full,
            });
        };
        for key in wanted {
            if known.contains(&key.0) && !asked.contains_key(key) {
                ask(key, true, &mut asked);
            }
        }
        if !asked.values().any(|state| *state == Asked::Waiting)
            && let Some(next) = (known.iter())
                .flat_map(|realm| sizes.iter().map(|size| (realm.clone(), *size)))
                .find(|key| !asked.contains_key(key))
        {
            ask(&next, false, &mut asked);
        }
        self.asked = asked;
    }

    /// What `output` shows under `realm`'s desktop: on screen its own ground,
    /// in a picture of another workspace that one's small copy.
    pub fn view(&self, screen: &Screen, shown: &str, now: Instant) -> View {
        if screen.realm != shown {
            let small = (!screen.own)
                .then(|| self.kept.get(&(screen.realm.clone(), screen.size)))
                .flatten()
                .and_then(|kept| kept.small.clone());
            return View {
                pictures: small
                    .map(|buffer| (screen.realm.clone(), buffer, 1.0))
                    .into_iter()
                    .collect(),
                behind: None,
            };
        }
        let Some(ground) = self.outputs.get(&screen.output) else {
            return View::default();
        };
        let mut view = View::default();
        if let Some((over, _)) = &ground.over {
            let alpha = ground.over_alpha(now);
            view.pictures
                .push((over.realm.clone(), over.buffer.clone(), alpha));
        }
        match &ground.under {
            Some(Under::Picture(under)) => {
                view.pictures
                    .push((under.realm.clone(), under.buffer.clone(), 1.0));
            }
            Some(Under::Surfaces(realm)) => view.behind = Some(realm.clone()),
            None => {}
        }
        view
    }

    /// Whether `realm`'s picture is all there is to see on `output`.
    pub fn stands(&self, output: &Output, realm: &str) -> bool {
        self.outputs
            .get(output)
            .is_some_and(|ground| ground.shows(|under| under.is_wallpaper_of(realm)))
    }

    /// Whether some picture fills `output`, or is about to.
    pub fn covers(&self, output: &Output) -> bool {
        self.lost.contains_key(output)
            || (self.outputs.get(output)).is_some_and(|ground| ground.shows(|_| true))
    }

    /// Whether `realm`'s picture may still come. Before the registry answers
    /// nobody knows whose it will be.
    pub fn may_come(&self, realm: &str, size: Pixels, now: Instant) -> bool {
        let Some(following) = self.following.filter(|_| !self.unsupported && !self.absent) else {
            return false;
        };
        match &self.known {
            Some(known) => {
                known.iter().any(|id| id == realm)
                    && self.asked.get(&(realm.to_string(), size)) != Some(&Asked::Refused)
            }
            None => self.starting || now.saturating_duration_since(following) < REGISTRY_WAIT,
        }
    }

    /// Whether a picture is on its way in over another.
    pub fn is_animating(&self) -> bool {
        self.outputs.values().any(|ground| ground.over.is_some())
    }
}

/// What stands under one desktop in one picture, topmost first.
#[derive(Debug, Clone, Default)]
pub struct View {
    /// Whose picture, the picture, and how opaque.
    pub pictures: Vec<(String, Painting, f32)>,
    /// The wallpaper surfaces drawn below those, of a realm or the machine's.
    pub behind: Option<Option<String>>,
}

impl PartialEq for View {
    fn eq(&self, other: &Self) -> bool {
        // A picture is another by being another buffer, which an element's own
        // id tells; whose and how opaque is what decides a layer's visibility.
        let look = |view: &Self| {
            (view.pictures.iter())
                .map(|(realm, _, alpha)| (realm.clone(), *alpha))
                .collect::<Vec<_>>()
        };
        self.behind == other.behind && look(self) == look(other)
    }
}

fn length((width, height): Pixels) -> usize {
    width as usize * height as usize * 4
}

fn buffer(size: Pixels, fill: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Painting> {
    let whole: Size<i32, Buffer> = (size.0.cast_signed(), size.1.cast_signed()).into();
    let opaque = vec![Rectangle::from_size(whole)];
    let mut pixels =
        MemoryRenderBuffer::new(Fourcc::Xrgb8888, whole, 1, Transform::Normal, Some(opaque));
    pixels.render().draw(|pixels| {
        fill(pixels)?;
        Ok::<_, io::Error>(vec![Rectangle::from_size(whole)])
    })?;
    Ok(Painting {
        pixels,
        size: (whole.w, whole.h).into(),
    })
}

/// Read, not mapped: whoever holds the file may still cut it short.
fn read(file: &File, size: Pixels) -> io::Result<Painting> {
    buffer(size, |pixels| file.read_exact_at(pixels, 0))
}

/// A copy small enough to keep, for pictures of a workspace off screen.
fn small(file: &File, size: Pixels) -> io::Result<Painting> {
    let step = size.0.div_ceil(SMALL).max(1) as usize;
    let stride = size.0 as usize * 4;
    let (w, h) = (size.0 as usize / step, size.1 as usize / step);
    let small = (w.max(1) as u32, h.max(1) as u32);
    let mut rows = vec![0; stride * step];
    buffer(small, |pixels| {
        for (y, out) in pixels.chunks_exact_mut(w * 4).take(h).enumerate() {
            file.read_exact_at(&mut rows, (y * step * stride) as u64)?;
            for (x, out) in out.chunks_exact_mut(4).enumerate() {
                for (channel, out) in out.iter_mut().enumerate() {
                    let sum: usize = (0..step * step)
                        .map(|i| {
                            let (dx, dy) = (i % step, i / step);
                            usize::from(rows[dy * stride + (x * step + dx) * 4 + channel])
                        })
                        .sum();
                    *out = (sum / (step * step)) as u8;
                }
            }
        }
        Ok(())
    })
}

/// The whole of a picture of `size` the registry handed over.
pub fn whole(file: &File, size: Pixels) -> io::Result<Vec<u8>> {
    if size.0 == 0 || size.1 == 0 || file.metadata()?.len() != length(size) as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut pixels = vec![0; length(size)];
    file.read_exact_at(&mut pixels, 0)?;
    Ok(pixels)
}

/// What the registry handed over, if it is a picture of `size`.
pub fn fetched(file: File, size: Pixels, full: bool) -> io::Result<Fetched> {
    if file.metadata()?.len() != length(size) as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Fetched {
        // The one a desktop is waiting for comes first; its small copy can too,
        // since nobody pictures the desktop they are on from it.
        full: full.then(|| read(&file, size)).transpose()?,
        small: Some(small(&file, size)?),
        file,
    })
}

/// [`Job::Recall`], off the event loop.
pub fn recall_job(size: Pixels) -> Option<(String, Painting)> {
    let (realm, file) = last_wallpaper::recall(&last_wallpaper::list()?, size)?;
    Some((realm, fetched(file, size, true).ok()?.full?))
}

/// [`Job::Read`], off the event loop.
pub fn read_job(file: &File, size: Pixels) -> Option<Painting> {
    read(file, size)
        .inspect_err(|error| tracing::warn!(%error, "could not read a wallpaper"))
        .ok()
}

/// The pixels a wallpaper client draws for `output`: its size there times the
/// scale it is told, in 120ths, rounded down.
pub fn pixels(output: &Output) -> Pixels {
    let size = output.geometry().size;
    let scale = (output.current_scale().fractional_scale().max(1.0) * 120.0).round() as u32;
    let drawn = |length: i32| length.max(0).cast_unsigned() * scale / 120;
    (drawn(size.w), drawn(size.h))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn after(now: Instant, ms: u64) -> Instant {
        now + Duration::from_millis(ms)
    }

    #[test]
    fn a_ready_picture_is_there_from_the_first_frame_of_a_switch() {
        let (mut ground, now) = (Ground::default(), Instant::now());
        ground.leave("home", true, now);
        assert!(ground.show(&7, true, now));
        assert_eq!(ground.under, Some(Under::Picture(7)));
        assert_eq!(ground.over, None);
        // And stays until the wallpaper itself is up.
        assert!(!ground.show(&7, false, after(now, 5000)));
        assert!(ground.settle());
        assert_eq!(ground, Ground::default());
        assert!(!ground.settle());
    }

    #[test]
    fn a_picture_still_being_made_leaves_the_last_wallpaper_up_and_fades_in_over_it() {
        let (mut ground, now) = (Ground::<u32>::default(), Instant::now());
        ground.leave("home", true, now);
        assert_eq!(ground.under, Some(Under::Surfaces(Some("home".into()))));
        assert!(ground.show(&7, false, now));
        assert_eq!(ground.under, Some(Under::Surfaces(Some("home".into()))));
        assert_eq!(ground.over_alpha(now), 0.0);
        let half = after(now, 175);
        assert!((ground.over_alpha(half) - 0.5).abs() < 0.01);
        assert!(!ground.show(&7, false, half));
        let done = now + CROSSFADE;
        assert_eq!(ground.over_alpha(done), 1.0);
        assert!(ground.show(&7, false, done));
        assert_eq!(ground.under, Some(Under::Picture(7)));
        assert_eq!(ground.over, None);
    }

    #[test]
    fn a_wallpaper_change_goes_from_the_old_picture_to_the_new() {
        let (mut ground, now) = (Ground::default(), Instant::now());
        ground.under = Some(Under::Picture(1));
        assert!(ground.show(&2, false, now));
        assert_eq!(ground.under, Some(Under::Picture(1)));
        assert_eq!(ground.over, Some((2, now)));
    }

    #[test]
    fn leaving_halfway_keeps_a_whole_picture_under_the_next_desktop() {
        let (mut ground, now) = (Ground::default(), Instant::now());
        ground.leave("home", true, now);
        ground.show(&7, false, now);
        // On to a third workspace before the second one's was whole.
        ground.leave("work", false, now);
        assert_eq!(ground.under, Some(Under::Picture(7)));
        assert_eq!(ground.over, None);
    }

    #[test]
    fn a_workspace_whose_picture_is_gone_does_not_wear_anothers_for_good() {
        let (mut ground, now) = (Ground::<u32>::default(), Instant::now());
        ground.leave("home", true, now);
        assert!(!ground.give_up("work", |_| false, after(now, 9_000)));
        assert!(ground.give_up("work", |_| false, now + NO_PICTURE));
        assert_eq!(ground.under, Some(Under::Surfaces(None)));
        assert!(!ground.give_up("work", |_| false, now + NO_PICTURE * 2));
        // Its own last picture, after a change to one that cannot be drawn, stays.
        ground.under = Some(Under::Picture(7));
        ground.since = Some(now);
        assert!(!ground.give_up("work", |_| true, now + NO_PICTURE));
    }

    fn file(size: Pixels, pixel: impl Fn(u32, u32) -> [u8; 4]) -> File {
        use std::io::Write;
        let memory = rustix::fs::memfd_create("ground", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        let mut file = File::from(memory);
        for y in 0..size.1 {
            for x in 0..size.0 {
                file.write_all(&pixel(x, y)).unwrap();
            }
        }
        file
    }

    fn jobs(grounds: &mut Grounds) -> std::sync::mpsc::Receiver<Job> {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        grounds.follow(move |job| tx.lock().unwrap().send(job).unwrap());
        rx
    }

    fn look(mut buffer: Painting) -> Vec<u8> {
        let mut pixels = Vec::new();
        let _ = buffer.pixels.render().draw(|p| {
            pixels = p.to_vec();
            Ok::<_, ()>(Vec::new())
        });
        pixels
    }

    fn answer(grounds: &mut Grounds, job: Job) {
        match job {
            Job::Ask {
                realm,
                size,
                epoch,
                full,
            } => {
                let picture = fetched(file(size, |_, _| [1, 2, 3, 0]), size, full).ok();
                grounds.done(Done::Asked {
                    realm,
                    size,
                    epoch,
                    picture,
                });
            }
            Job::Read {
                realm,
                size,
                id,
                file,
            } => {
                let buffer = read_job(&file, size);
                grounds.done(Done::Read {
                    realm,
                    size,
                    id,
                    buffer,
                });
            }
            Job::Recall { .. } | Job::Note { .. } => panic!("{job:?}"),
        }
    }

    fn output(name: &str) -> Output {
        use smithay::output::{PhysicalProperties, Subpixel};
        Output::new(
            name.into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: String::new(),
                model: String::new(),
                serial_number: String::new(),
            },
        )
    }

    fn screen(output: &Output, realm: &str, own: bool) -> Screen {
        Screen {
            output: output.clone(),
            realm: realm.into(),
            size: (8, 4),
            own,
        }
    }

    #[test]
    fn the_desktop_in_view_is_asked_for_first_and_every_workspace_after_it() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        assert!(
            grounds.may_come("home", (8, 4), now),
            "nobody has said whose yet"
        );
        grounds.set_known(vec!["work".into(), "home".into()]);
        let bare = [screen(&output, "home", false)];
        grounds.tend(&bare, true, now);
        let first = asked.try_recv().unwrap();
        assert!(matches!(&first, Job::Ask { realm, full: true, .. } if realm == "home"));
        assert!(asked.try_recv().is_err(), "one at a time");
        assert!(!grounds.stands(&output, "home"));
        answer(&mut grounds, first);
        assert_eq!(grounds.tend(&bare, true, now), vec![output.clone()]);
        assert!(grounds.stands(&output, "home"));
        let second = asked.try_recv().unwrap();
        assert!(matches!(&second, Job::Ask { realm, full: false, .. } if realm == "work"));
        answer(&mut grounds, second);

        // Its own wallpaper up: only the files and small copies are kept.
        let up = [screen(&output, "home", true)];
        assert_eq!(grounds.tend(&up, false, now), vec![output.clone()]);
        assert!(grounds.loaded.is_empty());
        assert_eq!(grounds.kept.len(), 2);

        // A switch waits for what only has to be read, and then cuts to it.
        assert!(grounds.expect("work", &[(8, 4)]));
        answer(&mut grounds, asked.try_recv().unwrap());
        assert!(!grounds.expect("work", &[(8, 4)]));
        grounds.leave(&output, "home", true);
        let work = [screen(&output, "work", false)];
        grounds.tend(&work, true, now);
        assert!(grounds.stands(&output, "work"));
        let view = grounds.view(&work[0], "work", now);
        assert_eq!(view.pictures.len(), 1);
        assert_eq!(view.behind, None);
        // The desktop left behind, pictured in a switcher once it stopped.
        let other = grounds.view(&bare[0], "work", now);
        assert_eq!(other.pictures[0].0, "home");
    }

    #[test]
    fn a_picture_that_is_not_there_yet_holds_nothing_up() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        grounds.set_known(vec!["home".into(), "new".into()]);
        grounds.tend(&[screen(&output, "home", true)], false, now);
        let _never_answered = asked.try_recv().unwrap();
        assert!(!grounds.expect("new", &[(8, 4)]));
        grounds.leave(&output, "home", true);
        let new = [screen(&output, "new", false)];
        grounds.tend(&new, true, now);
        let view = grounds.view(&new[0], "new", now);
        assert_eq!(view.behind, Some(Some("home".into())));
        assert!(!grounds.stands(&output, "new"));
        assert!(grounds.may_come("new", (8, 4), now));
    }

    #[test]
    fn a_changed_wallpaper_is_asked_for_again_and_the_old_answer_is_dropped() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        grounds.set_known(vec!["home".into()]);
        let up = [screen(&output, "home", true)];
        grounds.tend(&up, false, now);
        answer(&mut grounds, asked.try_recv().unwrap());
        let before = grounds.kept.values().next().unwrap().id;
        grounds.wallpaper_changed("home");
        grounds.tend(&up, false, now);
        let late = asked.try_recv().unwrap();
        grounds.wallpaper_changed("home");
        answer(&mut grounds, late);
        assert_eq!(grounds.kept.values().next().unwrap().id, before);
        grounds.tend(&up, false, now);
        answer(&mut grounds, asked.try_recv().unwrap());
        assert_ne!(grounds.kept.values().next().unwrap().id, before);

        // The client drops its surface for the change: the old picture stays
        // whole, and the new one comes in over it.
        // Reading that is not the event loop's to do: the last frame stays.
        grounds.surface_lost(&output, "home", (8, 4));
        assert!(grounds.held().eq([&output]));
        assert!(grounds.covers(&output), "nothing to freeze the screen for");
        let bare = [screen(&output, "home", false)];
        grounds.tend(&bare, false, now);
        let old = asked.try_recv().unwrap();
        assert!(matches!(&old, Job::Read { id, .. } if *id == before));
        answer(&mut grounds, old);
        assert_eq!(grounds.held().count(), 0);
        assert!(grounds.tend(&bare, false, now).contains(&output));
        answer(&mut grounds, asked.try_recv().unwrap());
        grounds.tend(&bare, false, now);
        let ground = &grounds.outputs[&output];
        assert!(ground.shows(|under| under.id == before));
        assert!(ground.over.is_some());
        assert!(grounds.is_animating());
        assert!(grounds.covers(&output), "nothing to freeze the screen for");
    }

    #[test]
    fn a_refusal_or_a_file_of_another_size_is_not_waited_for() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        grounds.set_known(vec!["home".into()]);
        let bare = [screen(&output, "home", false)];
        grounds.tend(&bare, false, Instant::now());
        let Job::Ask {
            realm, size, epoch, ..
        } = asked.try_recv().unwrap()
        else {
            panic!()
        };
        let picture = fetched(file((8, 3), |_, _| [0; 4]), size, true).ok();
        assert!(picture.is_none());
        grounds.done(Done::Asked {
            realm,
            size,
            epoch,
            picture,
        });
        assert!(!grounds.may_come("home", (8, 4), Instant::now()));
        grounds.tend(&bare, false, Instant::now());
        assert!(asked.try_recv().is_err(), "not asked over and over");
        // A new registry may know better.
        grounds.registry_left();
        grounds.tend(&bare, false, Instant::now());
        assert!(asked.try_recv().is_ok());
    }

    #[test]
    fn a_wallpaper_that_cannot_be_read_back_does_not_hold_the_screen() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        grounds.set_known(vec!["home".into()]);
        grounds.tend(&[screen(&output, "home", true)], false, now);
        answer(&mut grounds, asked.try_recv().unwrap());
        grounds.surface_lost(&output, "home", (8, 4));
        let bare = [screen(&output, "home", false)];
        grounds.tend(&bare, false, now);
        assert_eq!(grounds.held().count(), 1);
        let late = Instant::now() + READ_BACK;
        assert!(grounds.tend(&bare, false, late).contains(&output));
        assert_eq!(grounds.held().count(), 0);
    }

    #[test]
    fn another_registry_is_asked_for_every_wallpaper_again() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        grounds.set_known(vec!["home".into(), "work".into()]);
        let up = [screen(&output, "home", true)];
        for _ in 0..2 {
            grounds.tend(&up, false, now);
            answer(&mut grounds, asked.try_recv().unwrap());
        }
        grounds.tend(&up, false, now);
        assert!(asked.try_recv().is_err(), "it has them all");

        // It tells of no change to a wallpaper it was never asked for.
        grounds.registry_left();
        assert_eq!(grounds.kept.len(), 2, "what the last one gave still stands");
        let mut again = Vec::new();
        for _ in 0..2 {
            grounds.tend(&up, false, now);
            let job = asked.try_recv().unwrap();
            if let Job::Ask { realm, .. } = &job {
                again.push(realm.clone());
            }
            answer(&mut grounds, job);
        }
        again.sort();
        assert_eq!(again, ["home", "work"]);
    }

    #[test]
    fn a_session_does_not_wait_for_a_registry_that_is_absent_or_silent() {
        let mut grounds = Grounds::default();
        let _asked = jobs(&mut grounds);
        let now = Instant::now();
        assert!(grounds.may_come("home", (8, 4), now));
        assert!(!grounds.may_come("home", (8, 4), now + REGISTRY_WAIT));
        grounds.registry_absent();
        assert!(!grounds.may_come("home", (8, 4), now));
        // Late is not never: its pictures are waited for from then on.
        grounds.set_known(vec!["home".into()]);
        assert!(grounds.may_come("home", (8, 4), now + REGISTRY_WAIT));
    }

    #[test]
    fn a_registry_that_is_starting_is_waited_for_and_one_that_cannot_start_is_not() {
        let mut grounds = Grounds::default();
        let _asked = jobs(&mut grounds);
        let now = Instant::now();
        let later = now + Duration::from_secs(7);
        grounds.registry_starting();
        assert!(grounds.may_come("home", (8, 4), later));
        // Its two seconds to say something are from when it could.
        grounds.registry_there(later);
        assert!(grounds.may_come("home", (8, 4), later + REGISTRY_WAIT / 2));
        assert!(!grounds.may_come("home", (8, 4), later + REGISTRY_WAIT));
        grounds.registry_starting();
        grounds.registry_absent();
        assert!(!grounds.may_come("home", (8, 4), now));
    }

    #[test]
    fn a_session_opens_on_what_the_last_one_left_or_on_its_colour() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        let on = |realm: &str| [screen(&output, realm, false)];
        let shown = |grounds: &Grounds, realm: &str| {
            let view = grounds.view(&on(realm)[0], realm, now);
            let pictures = view.pictures.into_iter();
            let pictures = pictures.map(|(_, picture, _)| look(picture)[..3].to_vec());
            (view.behind, pictures.collect::<Vec<_>>())
        };

        // Nobody knows whose desktop it is: black, not the machine's wallpaper.
        grounds.tend(&on("default"), true, now);
        let recall = asked.try_recv().unwrap();
        assert!(matches!(recall, Job::Recall { size: (8, 4) }));
        assert_eq!(shown(&grounds, "default"), (None, vec![vec![0, 0, 0]]));
        assert!(!grounds.stands(&output, "default"));
        let left = read(&file((8, 4), |_, _| [1, 2, 3, 0]), (8, 4)).unwrap();
        grounds.done(Done::Recalled {
            size: (8, 4),
            last: Some(("home".into(), left)),
        });
        grounds.tend(&on("default"), true, now);
        assert!(asked.try_recv().is_err(), "looked for once");
        assert_eq!(shown(&grounds, "default"), (None, vec![vec![1, 2, 3]]));

        // It was this one's: there it stays, even if the registry has none to give.
        grounds.set_known(vec!["home".into(), "work".into()]);
        let red = [0.6, 0.0, 0.0];
        grounds.set_accents([("work".to_string(), red)].into());
        grounds.tend(&on("home"), false, now);
        assert!(grounds.stands(&output, "home"));

        // It was another's: the colour of the one it is, until there is a picture.
        grounds.tend(&on("work"), false, now);
        assert_eq!(shown(&grounds, "work"), (None, vec![vec![0, 0, 51]]));
        assert!(!grounds.stands(&output, "work"));
        let Job::Ask { realm, .. } = asked.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(realm, "home");
        let Job::Ask {
            realm, size, epoch, ..
        } = asked.try_recv().unwrap()
        else {
            panic!()
        };
        grounds.done(Done::Asked {
            realm,
            size,
            epoch,
            picture: None,
        });
        grounds.tend(&on("work"), false, now + NO_PICTURE * 2);
        assert_eq!(shown(&grounds, "work").1, [[0, 0, 51]], "none to give");

        // The registry says that there is no such workspace: the machine's own desktop.
        grounds.tend(&on("default"), false, now);
        assert_eq!(shown(&grounds, "default"), (Some(None), vec![]));
    }

    #[test]
    fn a_wallpaper_read_before_the_first_look_is_up_from_it() {
        let mut grounds = Grounds::default();
        let left = read(&file((8, 4), |_, _| [1, 2, 3, 0]), (8, 4)).unwrap();
        grounds.done(Done::Recalled {
            size: (8, 4),
            last: Some(("home".into(), left)),
        });
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        let screens = [screen(&output, "default", false)];
        grounds.tend(&screens, true, now);
        assert!(asked.try_recv().is_err(), "it is there already");
        let view = grounds.view(&screens[0], "default", now);
        let mut pictures = view.pictures.into_iter();
        let (_, picture, _) = pictures.next().unwrap();
        assert_eq!(look(picture)[..3], [1, 2, 3]);
        assert!(pictures.next().is_none());
    }

    #[test]
    fn without_a_registry_a_session_shows_the_machines_wallpaper() {
        let mut grounds = Grounds::default();
        let _asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        let bare = [screen(&output, "default", false)];
        grounds.registry_there(now);
        grounds.tend(&bare, false, now);
        assert!(grounds.covers(&output));
        // One that is there and never says a word.
        grounds.tend(&bare, false, now + NO_PICTURE);
        let view = grounds.view(&bare[0], "default", now);
        assert_eq!(view.behind, Some(None));
        // None at all.
        grounds.registry_absent();
        assert_eq!(grounds.tend(&bare, false, now), vec![output.clone()]);
        assert_eq!(grounds.view(&bare[0], "default", now), View::default());
    }

    #[test]
    fn the_wallpaper_on_screen_is_noted_once_for_the_next_session() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        let sizes = || [(8, 4), (8, 4)].into_iter();
        let bare = [screen(&output, "home", false)];
        grounds.set_known(vec!["home".into()]);
        grounds.tend(&bare, true, now);
        grounds.remember("home", sizes());
        let ask = asked.try_recv().unwrap();
        assert!(asked.try_recv().is_err(), "what the last one left stays");
        answer(&mut grounds, ask);
        grounds.remember("home", sizes());
        grounds.remember("home", sizes());
        grounds.remember("gone", sizes());
        let Job::Note { turn, realm, files } = asked.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!((realm.as_str(), files.len()), ("home", 1));
        assert!(asked.try_recv().is_err(), "once");

        grounds.wallpaper_changed("home");
        grounds.tend(&bare, true, now);
        answer(&mut grounds, asked.try_recv().unwrap());
        grounds.remember("home", sizes());
        let next = asked.try_recv().unwrap();
        assert!(matches!(next, Job::Note { turn: next, .. } if next > turn));
    }

    #[test]
    fn a_registry_that_comes_back_is_asked_for_what_was_refused_without_it() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        let bare = [screen(&output, "home", false)];
        grounds.set_known(vec!["home".into()]);
        grounds.registry_absent();
        grounds.tend(&bare, false, now);
        let Job::Ask {
            realm, size, epoch, ..
        } = asked.try_recv().unwrap()
        else {
            panic!()
        };
        let refused = |epoch| Done::Asked {
            realm: realm.clone(),
            size,
            epoch,
            picture: None,
        };
        grounds.done(refused(epoch));
        grounds.set_known(vec!["home".into()]);
        // One more of those, late.
        grounds.done(refused(epoch));
        grounds.tend(&bare, false, now);
        answer(&mut grounds, asked.try_recv().unwrap());
        // It says so with every switch: that is no reason to ask again.
        grounds.set_known(vec!["home".into()]);
        grounds.tend(&bare, true, now);
        assert!(asked.try_recv().is_err());
        assert!(grounds.stands(&output, "home"));
    }

    #[test]
    fn with_a_registry_that_has_no_pictures_a_switch_is_as_it_was() {
        let mut grounds = Grounds::default();
        let asked = jobs(&mut grounds);
        let output = output("a");
        let now = Instant::now();
        grounds.set_known(vec!["home".into(), "work".into()]);
        grounds.tend(&[screen(&output, "home", true)], false, now);
        let Job::Ask { realm, epoch, .. } = asked.try_recv().unwrap() else {
            panic!()
        };
        // Left before it said so: what stood in goes.
        grounds.leave(&output, "home", true);
        let work = [screen(&output, "work", false)];
        grounds.tend(&work, true, now);
        assert!(grounds.view(&work[0], "work", now).behind.is_some());
        let _on_its_way = asked.try_recv().unwrap();
        let unsupported = Done::Unsupported { realm, epoch };
        grounds.done(unsupported);
        assert_eq!(grounds.tend(&work, false, now), vec![output.clone()]);
        assert_eq!(grounds.view(&work[0], "work", now), View::default());

        // And from then on nothing does, nor is anything waited or asked for.
        assert!(!grounds.expect("home", &[(8, 4)]));
        grounds.leave(&output, "work", true);
        let home = [screen(&output, "home", false)];
        assert!(grounds.tend(&home, true, now).is_empty());
        assert_eq!(grounds.view(&home[0], "home", now), View::default());
        assert!(!grounds.may_come("home", (8, 4), now));
        assert!(asked.try_recv().is_err());

        // A newer one that takes its place is asked.
        grounds.registry_left();
        grounds.tend(&home, false, now);
        assert!(asked.try_recv().is_ok());
    }

    #[test]
    fn a_session_without_workspaces_waits_for_nothing() {
        let mut grounds = Grounds::default();
        assert!(!grounds.may_come("default", (8, 4), Instant::now()));
        let output = output("a");
        grounds.leave(&output, "default", true);
        assert!(
            grounds
                .tend(&[screen(&output, "x", false)], true, Instant::now())
                .is_empty()
        );
        assert!(grounds.outputs.is_empty());
    }

    #[test]
    fn a_small_copy_averages_and_a_full_one_is_the_file() {
        let size = (1280, 8);
        let picture = file(size, |x, _| {
            if x % 2 == 0 {
                [0, 0, 0, 0]
            } else {
                [200, 100, 50, 0]
            }
        });
        let got = fetched(picture, size, true).unwrap();
        let small = look(got.small.unwrap());
        assert_eq!(small.len(), 640 * 4 * 4);
        assert_eq!(small[..4], [100, 50, 25, 0]);
        let full = look(got.full.unwrap());
        assert_eq!(full.len(), length(size));
        assert_eq!(full[..8], [0, 0, 0, 0, 200, 100, 50, 0]);
    }

    /// The surface that takes over is drawn one pixel of its own to one of the
    /// screen; so must this be, at every scale, wherever the output is.
    #[test]
    #[ignore = "requires surfaceless EGL (Mesa llvmpipe or a GPU driver)"]
    fn every_pixel_of_the_picture_is_one_of_the_screen() -> anyhow::Result<()> {
        use smithay::backend::egl::{EGLContext, EGLDisplay, native::EGLSurfacelessDisplay};
        use smithay::backend::renderer::{
            Bind, ExportMem, Offscreen, TextureMapping, damage::OutputDamageTracker,
            gles::GlesRenderbuffer, glow::GlowRenderer,
        };

        // SAFETY: a fresh surfaceless context, used only on this test thread.
        let display = unsafe { EGLDisplay::new(EGLSurfacelessDisplay)? };
        let context = EGLContext::new(&display)?;
        let mut renderer = unsafe { GlowRenderer::new(context)? };
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let logical: Size<i32, Logical> = (160, 80).into();
            let size = [logical.w, logical.h].map(|length| (f64::from(length) * scale) as u32);
            let size = (size[0], size[1]);
            // A checkerboard: any resampling at all greys it.
            let pixel = |x: u32, y: u32| {
                let v = if (x + y).is_multiple_of(2) { 255 } else { 0 };
                [v, (x % 256) as u8, (y % 256) as u8, 0]
            };
            let picture = read(&file(size, pixel), size)?;
            let element = picture.element(&mut renderer, (0.0, 0.0).into(), logical, 1.0, None)?;
            let whole: Size<i32, Buffer> = (size.0 as i32, size.1 as i32).into();
            let mut target = <GlowRenderer as Offscreen<GlesRenderbuffer>>::create_buffer(
                &mut renderer,
                Fourcc::Abgr8888,
                whole,
            )?;
            let mut fb = renderer.bind(&mut target)?;
            let output: Size<i32, Physical> = (whole.w, whole.h).into();
            OutputDamageTracker::new(output, scale, Transform::Normal).render_output(
                &mut renderer,
                &mut fb,
                0,
                &[element],
                [1.0, 0.0, 1.0, 1.0],
            )?;
            let mapping =
                renderer.copy_framebuffer(&fb, Rectangle::from_size(whole), Fourcc::Abgr8888)?;
            let flipped = mapping.flipped();
            let bytes = renderer.map_texture(&mapping)?;
            for y in 0..size.1 {
                let row = if flipped { y } else { size.1 - 1 - y };
                for x in 0..size.0 {
                    let at = ((row * size.0 + x) * 4) as usize;
                    let [b, g, r, _] = pixel(x, y);
                    assert_eq!(bytes[at..at + 4], [r, g, b, 255], "{x},{y} at {scale}");
                }
            }
        }
        Ok(())
    }
}
