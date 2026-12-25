// SPDX-License-Identifier: GPL-3.0-only

//! What windows show of an app: its icon, and what its desktop entry says. Both are looked for
//! on threads of their own. A search that finds nothing goes through every icon theme, half a
//! minute on a cold disk, and nothing is drawn and no key counts while the main thread waits.

use std::{
    collections::{HashMap, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, LazyLock, Mutex, OnceLock, Weak},
};

use super::{
    header_bar::AppIcon,
    window::{DesktopOverride, entry_icon, find_desktop_override, resolve_app_icon},
};
use crate::utils::{
    desktop_action::{DesktopApp, for_app},
    iced::wake_loop,
};

/// Searches of each [`Step`] at the same time; the disk is what they wait for.
const SEARCHES: usize = 4;

/// Whose looks are looked for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Of {
    App(String),
    /// An icon asked for by its name.
    Icon(String),
}

#[derive(Debug, Default)]
struct Entry {
    forced: Option<DesktopOverride>,
    app: Option<DesktopApp>,
}

/// The looks of an app, as far as they are known.
#[derive(Debug)]
pub(crate) struct Looks {
    of: Of,
    entry: OnceLock<Entry>,
    icon: OnceLock<Option<AppIcon>>,
}

impl Looks {
    fn new(of: Of) -> Self {
        Self {
            of,
            entry: OnceLock::new(),
            icon: OnceLock::new(),
        }
    }

    pub fn of_app(app_id: &str) -> Arc<Self> {
        FINDER.find(Of::App(app_id.to_owned()))
    }

    /// The looks of the icon `name`, which have no desktop entry.
    pub fn of_icon(name: &str) -> Arc<Self> {
        FINDER.find(Of::Icon(name.to_owned()))
    }

    /// [`Self::of_icon`], looked for on this thread, never the main one.
    pub fn of_icon_here(name: &str) -> Arc<Self> {
        let looks = Self::new(Of::Icon(name.to_owned()));
        looks.find_icon();
        Arc::new(looks)
    }

    pub fn icon(&self) -> Option<AppIcon> {
        self.icon.get().cloned().flatten()
    }

    /// Whether the search found no icon. It may be installed later.
    pub fn has_no_icon(&self) -> bool {
        matches!(self.icon.get(), Some(None))
    }

    pub fn app(&self) -> Option<&DesktopApp> {
        self.entry.get()?.app.as_ref()
    }

    pub(super) fn forced(&self) -> Option<&DesktopOverride> {
        self.entry.get()?.forced.as_ref()
    }

    /// Whether the desktop entry's icon goes before one that a window sets itself. As long as
    /// that is not known too, so that no window shows the wrong one first.
    pub fn forces_icon(&self) -> bool {
        let forces = |forced: &DesktopOverride| forced.forced_icon.is_some();
        self.entry
            .get()
            .is_none_or(|entry| entry.forced.as_ref().is_some_and(forces))
    }

    /// How much of the looks is known.
    fn known(&self) -> u8 {
        u8::from(self.entry.get().is_some()) + u8::from(self.icon.get().is_some())
    }

    /// Reads the disk.
    fn look_up(&self, step: Step) {
        match step {
            Step::Entry => self.read_entry(),
            Step::Icon => self.find_icon(),
        }
    }

    fn read_entry(&self) {
        let Of::App(app_id) = &self.of else {
            return;
        };
        let forced = find_desktop_override(app_id);
        let app = forced.as_ref().and_then(|forced| forced.app.clone());
        let _ = self.entry.set(Entry {
            app: app.or_else(|| for_app(app_id)),
            forced,
        });
    }

    fn find_icon(&self) {
        let icon = match &self.of {
            Of::App(app_id) => {
                let forced = self.forced().and_then(|forced| forced.forced_icon.as_ref());
                resolve_app_icon(forced.unwrap_or(app_id)).or_else(|| entry_icon(self.app()))
            }
            Of::Icon(name) => resolve_app_icon(name),
        };
        let _ = self.icon.set(icon);
    }

    /// Nothing more will be found.
    fn give_up(&self) {
        let _ = self.entry.set(Entry::default());
        let _ = self.icon.set(None);
    }
}

/// The looks of a window, and how much of them it was last drawn with.
#[derive(Debug)]
pub(super) struct Shown {
    pub looks: Arc<Looks>,
    drawn: u8,
}

impl Shown {
    pub fn new(looks: Arc<Looks>) -> Self {
        let drawn = looks.known();
        Self { looks, drawn }
    }

    pub fn is_of_app(&self, app_id: &str) -> bool {
        matches!(&self.looks.of, Of::App(of) if of == app_id)
    }

    /// Whether more is known than when this was last asked.
    pub fn is_news(&mut self) -> bool {
        let known = self.looks.known();
        std::mem::replace(&mut self.drawn, known) != known
    }
}

static FINDER: LazyLock<Finder> = LazyLock::new(|| Finder::new(Looks::look_up));

/// What is looked for, in this order. An icon may take much longer than an entry, so the entries
/// never wait for the icons of other apps.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    Entry,
    Icon,
}

/// Finds the looks that windows show. All windows of an app share one search.
struct Finder {
    look_up: fn(&Looks, Step),
    searches: Mutex<Searches>,
}

#[derive(Default)]
struct Searches {
    shown: HashMap<Of, Weak<Looks>>,
    entries: Queue,
    icons: Queue,
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Weak<Looks>>,
    running: usize,
}

impl Searches {
    fn queue(&mut self, step: Step) -> &mut Queue {
        match step {
            Step::Entry => &mut self.entries,
            Step::Icon => &mut self.icons,
        }
    }
}

impl Finder {
    fn new(look_up: fn(&Looks, Step)) -> Self {
        Self {
            look_up,
            searches: Mutex::default(),
        }
    }

    /// The looks of `of`, which another thread completes. Returns at once.
    fn find(&'static self, of: Of) -> Arc<Looks> {
        let mut searches = self.searches.lock().unwrap();
        if let Some(looks) = searches.shown.get(&of).and_then(Weak::upgrade)
            && !looks.has_no_icon()
        {
            return looks;
        }
        let looks = Arc::new(Looks::new(of));
        let (Of::App(name) | Of::Icon(name)) = &looks.of;
        if name.is_empty() {
            looks.give_up();
            return looks;
        }
        searches.shown.retain(|_, looks| looks.strong_count() > 0);
        searches
            .shown
            .insert(looks.of.clone(), Arc::downgrade(&looks));
        let first = match looks.of {
            Of::App(_) => Step::Entry,
            Of::Icon(_) => Step::Icon,
        };
        self.add(&mut searches, first, &looks);
        looks
    }

    fn add(&'static self, searches: &mut Searches, step: Step, looks: &Arc<Looks>) {
        let queue = searches.queue(step);
        queue.waiting.push_back(Arc::downgrade(looks));
        if queue.running < SEARCHES {
            queue.running += 1;
            std::thread::spawn(move || self.search(step));
        }
    }

    fn search(&'static self, step: Step) {
        while let Some(looks) = self.next(step) {
            // A panic must not end the searches of the other apps.
            let _ = catch_unwind(AssertUnwindSafe(|| (self.look_up)(&looks, step)));
            match step {
                Step::Entry => {
                    let _ = looks.entry.set(Entry::default());
                    self.add(&mut self.searches.lock().unwrap(), Step::Icon, &looks);
                }
                Step::Icon => looks.give_up(),
            }
            wake_loop();
        }
    }

    /// The next looks to look for, past those that no window shows any more.
    fn next(&self, step: Step) -> Option<Arc<Looks>> {
        let mut searches = self.searches.lock().unwrap();
        let queue = searches.queue(step);
        while let Some(looks) = queue.waiting.pop_front() {
            if let Some(looks) = looks.upgrade() {
                return Some(looks);
            }
        }
        queue.running -= 1;
        None
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Condvar, atomic::AtomicUsize, atomic::Ordering},
        time::{Duration, Instant},
    };

    use super::*;

    fn app(app_id: &str) -> Of {
        Of::App(app_id.to_owned())
    }

    fn until(what: &str, is_so: impl Fn() -> bool) {
        let start = Instant::now();
        while !is_so() {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    const ICON: AppIcon = AppIcon::Svg {
        bytes: b"<svg/>",
        symbolic: false,
    };

    #[test]
    fn a_window_does_not_wait_for_a_slow_disk() {
        static DISK: Mutex<bool> = Mutex::new(false);
        static READ: Condvar = Condvar::new();
        static SEARCHED: AtomicUsize = AtomicUsize::new(0);
        static SLOW: LazyLock<Finder> = LazyLock::new(|| {
            Finder::new(|looks, step| {
                if step == Step::Entry {
                    return;
                }
                SEARCHED.fetch_add(1, Ordering::SeqCst);
                let disk = DISK.lock().unwrap();
                drop(READ.wait_while(disk, |has_read| !*has_read).unwrap());
                let _ = looks.icon.set(Some(ICON));
            })
        });

        // The search ends only once this thread says so: a `find` that waited would never end.
        let mut shown = Shown::new(SLOW.find(app("slow")));
        assert!(shown.looks.icon().is_none());
        let second = SLOW.find(app("slow"));
        assert!(Arc::ptr_eq(&shown.looks, &second), "one search for an app");
        until("the entry comes first", || shown.looks.known() == 1);
        assert!(shown.is_news());
        assert!(!shown.is_news());

        // More apps than searches: the entry of each comes, though every search waits.
        let others: Vec<_> = (0..SEARCHES)
            .map(|n| SLOW.find(app(&format!("other{n}"))))
            .collect();
        until("no entry waits for an icon", || {
            others.iter().all(|looks| looks.known() == 1)
        });
        // A window that went is not looked for any more.
        let gone = SLOW.find(app("gone"));
        until("it waits for its icon", || {
            gone.known() == 1 && SLOW.searches.lock().unwrap().entries.running == 0
        });
        drop(gone);
        *DISK.lock().unwrap() = true;
        READ.notify_all();
        until("each search ends", || {
            others.iter().all(|looks| looks.icon().is_some())
                && SLOW.searches.lock().unwrap().icons.running == 0
        });
        assert!(shown.is_news(), "the header is drawn again with its icon");
        assert!(shown.looks.icon().is_some());
        assert_eq!(SEARCHED.load(Ordering::SeqCst), 1 + SEARCHES);
    }

    #[test]
    fn a_window_shows_its_own_icon_once_no_entry_forces_another() {
        let looks = Looks::new(app("a"));
        assert!(looks.forces_icon(), "not known yet");
        for (forced_icon, forces) in [(None, false), (Some("b".to_owned()), true)] {
            let looks = Looks {
                of: app("a"),
                entry: OnceLock::from(Entry {
                    forced: Some(DesktopOverride {
                        forced_icon,
                        ..Default::default()
                    }),
                    app: None,
                }),
                icon: OnceLock::new(),
            };
            assert_eq!(looks.forces_icon(), forces);
        }
    }

    #[test]
    fn an_app_without_an_icon_is_looked_for_again_by_its_next_window() {
        static SEARCHED: AtomicUsize = AtomicUsize::new(0);
        static NONE: LazyLock<Finder> = LazyLock::new(|| {
            Finder::new(|_, step| {
                SEARCHED.fetch_add(usize::from(step == Step::Icon), Ordering::SeqCst);
            })
        });
        let first = NONE.find(app("none"));
        until("the search ends", || first.known() == 2);
        assert!(first.icon().is_none());
        let second = NONE.find(app("none"));
        until("the search ends", || second.known() == 2);
        assert_eq!(SEARCHED.load(Ordering::SeqCst), 2);

        assert_eq!(NONE.find(app("")).known(), 2, "a window without an app id");
        assert_eq!(SEARCHED.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_search_that_panics_ends_only_itself() {
        static BAD: LazyLock<Finder> = LazyLock::new(|| {
            Finder::new(|looks, _| match &looks.of {
                Of::App(good) if good == "good" => drop(looks.icon.set(Some(ICON))),
                _ => panic!("a file that cannot be read"),
            })
        });
        let bad: Vec<_> = (0..SEARCHES)
            .flat_map(|n| [Of::Icon(n.to_string()), app(&n.to_string())])
            .map(|of| BAD.find(of))
            .collect();
        until("they are given up", || {
            bad.iter().all(|looks| looks.known() == 2)
        });
        let good = BAD.find(app("good"));
        until("another app is found", || good.icon().is_some());
    }

    #[test]
    fn a_named_icon_and_an_app_are_two_searches() {
        static ICONS: LazyLock<Finder> = LazyLock::new(|| {
            Finder::new(|looks, step| {
                if step == Step::Icon {
                    let is_named = matches!(looks.of, Of::Icon(_));
                    drop(looks.icon.set(is_named.then_some(ICON)));
                }
            })
        });
        let (named, of_app) = (ICONS.find(Of::Icon("a".into())), ICONS.find(app("a")));
        until("both are found", || named.known() + of_app.known() == 4);
        assert!(named.icon().is_some() && of_app.icon().is_none());
    }
}
