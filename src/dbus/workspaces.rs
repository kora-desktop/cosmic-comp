//! Following the active workspace, and its colour.
//!
//! The registry (`inc.kora.Workspaces1`) owns which workspace is on screen;
//! the compositor is a consumer and does not decide switches. `ListChanged`
//! matters as much as `ActiveChanged` because recolouring the workspace you are
//! standing in changes no active id.
//!
//! Two things gate it: `COSMIC_WORKSPACES` decides whether the session runs
//! workspaces at all, and [`Registry`] says whether one is actually answering.

use std::time::Instant;

use calloop::LoopHandle;
use futures_executor::ThreadPool;
use tracing::{debug, warn};

use crate::shell::ground::{self, Done, Job, Pixels};
use crate::shell::last_wallpaper;
use crate::state::State;

const DEST: &str = "inc.kora.Workspaces1";
const PATH: &str = "/inc/kora/Workspaces1";

/// Whether this session runs workspaces at all.
///
/// Off unless `COSMIC_WORKSPACES` says otherwise, so a build with no registry
/// grows no vertical axis, no switch gesture and no bus connection.
pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::utils::env::bool_var("COSMIC_WORKSPACES").unwrap_or(false))
}

/// The workspace on screen, as the registry describes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveWorkspace {
    pub id: String,
    pub name: String,
    /// Retained independently of transition rendering for workspace styling.
    pub accent: Option<[f32; 3]>,
    /// The glyph chosen in Hive; `None` takes the renderer's default for its id.
    pub icon: Option<String>,
}

/// What the compositor knows about the registry.
///
/// With none the switch gesture is not ours to intercept; one that says nothing
/// is active yet still owns those keys.
#[derive(Debug, Clone, PartialEq)]
pub enum Registry {
    Absent,
    Present {
        active: Option<ActiveWorkspace>,
        /// Every workspace whose services are up, the active one included.
        /// Each needs a realm, or its desktops cannot be shown until visited.
        running: Vec<String>,
        /// Every workspace the registry lists, whatever its tier. A realm for
        /// an id that is NOT in here belongs to a workspace that has been
        /// deleted, and goes with it — `running` cannot say that, since a
        /// workspace going cold leaves it too.
        known: Vec<String>,
        /// Every listed workspace's colour, for a picture of a desktop that is not on screen.
        accents: std::collections::HashMap<String, [f32; 3]>,
    },
}

/// `kiosk`: this compositor shows one program, a greeter, and no workspaces.
pub fn init(handle: &LoopHandle<'static, State>, executor: &ThreadPool, kiosk: bool) {
    if !enabled() {
        debug!("COSMIC_WORKSPACES is not set; workspaces stay off");
        return;
    }

    let (tx, rx) = calloop::channel::channel::<Event>();

    if !kiosk {
        let _ = OPENS_ON_ONE.set(());
        recall_early(tx.clone());
        // Once the state exists, before the first answer can be taken in.
        let done = tx.clone();
        handle.insert_idle(move |state| {
            let mut shell = state.common.shell.write();
            shell.grounds.follow(move |job| work(job, done.clone()));
        });
    }

    if let Err(err) = handle.insert_source(rx, |event, _, state| {
        let calloop::channel::Event::Msg(event) = event else {
            return;
        };
        match event {
            Event::Registry(registry) => {
                debug!(?registry, "workspace registry changed");
                state.set_workspace_registry(registry);
            }
            Event::RegistryStarting => {
                debug!("waiting for the workspace registry to start");
                state.common.shell.write().grounds.registry_starting();
            }
            Event::RegistryThere => {
                let mut shell = state.common.shell.write();
                shell.grounds.registry_there(Instant::now());
            }
            Event::RegistryLeft => {
                debug!("the workspace registry left");
                state.common.shell.write().grounds.registry_left();
            }
            Event::WallpaperChanged(id) => {
                debug!(id, "a workspace's wallpaper changed");
                state.common.shell.write().grounds.wallpaper_changed(&id);
            }
            Event::Ground(done) => state.ground_done(done),
        }
    }) {
        warn!(?err, "Failed to register workspace channel");
        return;
    }

    executor.spawn_ok(async move {
        if let Err(err) = watch(tx).await {
            debug!(%err, "stopped following the workspace registry");
        }
    });
}

#[derive(Debug)]
enum Event {
    Registry(Registry),
    /// Nobody has its name yet, and the bus is asked to start it.
    RegistryStarting,
    /// It has its name now, and no answer was heard yet.
    RegistryThere,
    /// Another may answer already, and has been asked for no wallpaper yet.
    RegistryLeft,
    WallpaperChanged(String),
    Ground(Done),
}

/// Read the last session's wallpapers while the backend starts, which takes longer: the
/// event loop then begins with them.
fn recall_early(tx: calloop::channel::Sender<Event>) {
    let named = std::thread::Builder::new().name("wallpaper".into());
    let started = named.spawn(move || {
        let list = last_wallpaper::list();
        for size in list.map_or_else(Vec::new, |list| last_wallpaper::sizes(&list)) {
            let last = ground::recall_job(size);
            let _ = tx.send(Event::Ground(Done::Recalled { size, last }));
        }
    });
    if let Err(err) = started {
        warn!(?err, "no thread to read the last wallpaper on");
    }
}

/// The connection pictures are asked for on: the one the registry is followed on.
static CONNECTION: std::sync::OnceLock<zbus::Connection> = std::sync::OnceLock::new();

/// Do `job` on a thread of its own: the registry may take seconds to draw a
/// picture, and a file may be slow to read.
fn work(job: Job, tx: calloop::channel::Sender<Event>) {
    let named = std::thread::Builder::new().name("wallpaper".into());
    let started = named.spawn(move || {
        let done = match job {
            Job::Ask {
                realm,
                size,
                epoch,
                full,
            } => {
                let file = futures_executor::block_on(async {
                    let conn = CONNECTION.get().ok_or(zbus::Error::InvalidReply)?;
                    wallpaper(conn, &realm, size).await
                });
                if file.as_ref().is_err_and(is_unsupported) {
                    debug!("the workspace registry has no pictures of wallpapers");
                    Done::Unsupported { realm, epoch }
                } else {
                    let picture = file
                        .map_err(|err| err.to_string())
                        .and_then(|file| {
                            ground::fetched(file, size, full).map_err(|err| err.to_string())
                        })
                        .inspect_err(|err| debug!(err, realm, "no picture of the wallpaper"))
                        .ok();
                    Done::Asked {
                        realm,
                        size,
                        epoch,
                        picture,
                    }
                }
            }
            Job::Read {
                realm,
                size,
                id,
                file,
            } => Done::Read {
                buffer: ground::read_job(&file, size),
                realm,
                size,
                id,
            },
            Job::Recall { size } => Done::Recalled {
                last: ground::recall_job(size),
                size,
            },
            Job::Note { turn, realm, files } => {
                let noted = last_wallpaper::list().map_or(Ok(()), |list| {
                    last_wallpaper::note(&list, turn, &realm, &files)
                });
                if let Err(err) = noted {
                    debug!(?err, "no word of this wallpaper for the next session");
                }
                return;
            }
        };
        let _ = tx.send(Event::Ground(done));
    });
    if let Err(err) = started {
        warn!(?err, "no thread to read a wallpaper on");
    }
}

/// `realm`'s wallpaper as its own client draws it at `size`.
async fn wallpaper(
    conn: &zbus::Connection,
    realm: &str,
    (width, height): Pixels,
) -> zbus::Result<std::fs::File> {
    let reply = conn
        .call_method(
            Some(DEST),
            PATH,
            Some(DEST),
            "Wallpaper",
            &(realm, width, height),
        )
        .await?;
    let fd = reply.body().deserialize::<zbus::zvariant::OwnedFd>()?;
    Ok(std::os::fd::OwnedFd::from(fd).into())
}

/// Set for a session with workspaces: a greeter opens on a picture of its own.
static OPENS_ON_ONE: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Whether this session opens on a workspace, and so on its wallpaper.
pub fn opens_on_one() -> bool {
    OPENS_ON_ONE.get().is_some()
}

/// The wallpaper of the workspace this session opens on, before the event loop runs.
///
/// The first of these waits up to [`ground::REGISTRY_WAIT`], the next ones only for
/// what is left of that.
pub fn opening_wallpaper(size: Pixels) -> Option<Vec<u8>> {
    static UNTIL: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let until = *UNTIL.get_or_init(|| Instant::now() + ground::REGISTRY_WAIT);
    ask_opening_wallpaper(zbus::Connection::session(), size, until)
}

fn ask_opening_wallpaper(
    connection: impl Future<Output = zbus::Result<zbus::Connection>> + Send + 'static,
    size: Pixels,
    until: Instant,
) -> Option<Vec<u8>> {
    in_time(until, move || {
        let file =
            futures_executor::block_on(async { active_wallpaper(&connection.await?, size).await });
        file.map_err(|err| err.to_string())
            .and_then(|file| ground::whole(&file, size).map_err(|err| err.to_string()))
            .inspect_err(|err| debug!(err, "no wallpaper to open on"))
            .ok()
    })
}

/// What `ask` answers by then, on a thread of its own.
pub fn in_time<T: Send + 'static>(
    until: Instant,
    ask: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let named = std::thread::Builder::new().name("wallpaper".into());
    let asked = named.spawn(move || {
        let _ = tx.send(ask());
    });
    asked.ok()?;
    rx.recv_timeout(until.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

async fn active_wallpaper(conn: &zbus::Connection, size: Pixels) -> zbus::Result<std::fs::File> {
    let reply = conn
        .call_method(Some(DEST), PATH, Some(DEST), "Active", &())
        .await?;
    wallpaper(conn, &reply.body().deserialize::<String>()?, size).await
}

/// A registry from before it kept pictures, rather than one without this picture.
fn is_unsupported(err: &zbus::Error) -> bool {
    matches!(err, zbus::Error::MethodError(name, ..)
        if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod")
}

/// Whether `message` says that the registry lost its name. Asking the next one
/// anything starts it, so it is never seen to be absent.
fn is_departure(message: &zbus::Message) -> bool {
    owners(message).is_some_and(|(before, _)| !before.is_empty())
}

/// Who had the registry's name and who has it now, if that is what `message` says.
fn owners(message: &zbus::Message) -> Option<(String, String)> {
    if message.header().member()?.as_str() != "NameOwnerChanged" {
        return None;
    }
    let (_, before, now) = message.body().deserialize::<(String, _, _)>().ok()?;
    Some((before, now))
}

async fn watch(tx: calloop::channel::Sender<Event>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let conn = CONNECTION.get_or_init(|| conn).clone();
    watch_on(&conn, tx).await
}

async fn watch_on(
    conn: &zbus::Connection,
    tx: calloop::channel::Sender<Event>,
) -> zbus::Result<()> {
    use futures_util::future::{Either, select};
    use futures_util::stream::StreamExt;

    // Subscribe before the first read. Watching the name is what stops the
    // start order from mattering — the registry and the compositor come up
    // together — and picks the registry up again when it restarts.
    let mut events = futures_util::stream::select_all([
        // One stream for all of them: a wallpaper that changed is told of right
        // before the switch to it, and two streams would lose that order.
        zbus::MessageStream::for_match_rule(
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender(DEST)?
                .interface(DEST)?
                .build(),
            conn,
            None,
        )
        .await?,
        zbus::MessageStream::for_match_rule(
            zbus::MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.DBus")?
                .interface("org.freedesktop.DBus")?
                .member("NameOwnerChanged")?
                // Only this name; unfiltered, every service coming or going
                // would wake us.
                .add_arg(DEST)?
                .build(),
            conn,
            None,
        )
        .await?,
    ]);

    let bus = zbus::fdo::DBusProxy::new(conn).await?;
    if let Ok(false) = bus.name_has_owner(DEST.try_into()?).await {
        let _ = tx.send(Event::RegistryStarting);
    }
    // The first answer may take as long as the registry does to start, and only the
    // bus says meanwhile that it has.
    let mut first = std::pin::pin!(read(conn));
    let mut meanwhile = Vec::new();
    let registry = loop {
        match select(first.as_mut(), events.next()).await {
            Either::Left((registry, _)) => break registry,
            Either::Right((Some(event), _)) => {
                let now = event.as_ref().ok().and_then(owners);
                if now.is_some_and(|(_, now)| !now.is_empty()) {
                    let _ = tx.send(Event::RegistryThere);
                }
                meanwhile.push(event);
            }
            Either::Right((None, _)) => break first.await,
        }
    };
    let _ = tx.send(Event::Registry(registry));
    let mut events = futures_util::stream::iter(meanwhile).chain(events);

    // ActiveChanged carries only an id; ListChanged carries accent updates.
    while let Some(event) = events.next().await {
        let Ok(message) = event else { continue };
        if is_departure(&message) && tx.send(Event::RegistryLeft).is_err() {
            break;
        }
        let header = message.header();
        let event = match header.member().map(|member| member.as_str()) {
            Some("WallpaperChanged") => match message.body().deserialize() {
                Ok(id) => Event::WallpaperChanged(id),
                Err(_) => continue,
            },
            Some("ActiveChanged" | "ListChanged" | "NameOwnerChanged") => {
                Event::Registry(read(conn).await)
            }
            _ => continue,
        };
        if tx.send(event).is_err() {
            break;
        }
    }

    // The streams end only with the connection. Say so rather than keep hiding
    // clients for a registry we can no longer hear.
    let _ = tx.send(Event::Registry(Registry::Absent));
    Ok(())
}

/// The active workspace and its colour, which workspaces are running, or
/// whether there is a registry at all.
async fn read(conn: &zbus::Connection) -> Registry {
    // Nobody owns the name, or whoever does will not answer — the same thing
    // from here.
    let Ok(reply) = conn
        .call_method(Some(DEST), PATH, Some(DEST), "Active", &())
        .await
    else {
        return Registry::Absent;
    };
    let Ok(id) = reply.body().deserialize::<String>() else {
        return Registry::Absent;
    };

    // id, name, accent, tier, pinned.
    let rows = conn
        .call_method(Some(DEST), PATH, Some(DEST), "List", &())
        .await
        .ok()
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<Vec<(String, String, String, String, bool)>>()
                .ok()
        })
        .unwrap_or_default();
    let running = rows
        .iter()
        .filter(|(_, _, _, tier, _)| tier != "cold")
        .map(|(row_id, ..)| row_id.clone())
        .collect();
    let known: Vec<String> = rows.iter().map(|(row_id, ..)| row_id.clone()).collect();
    let accents = rows
        .iter()
        .filter_map(|(row_id, _, accent, ..)| Some((row_id.clone(), parse_accent(accent)?)))
        .collect();

    // "Nothing active" comes back as an empty string; taken at face value it
    // would tag every client with an id nothing can match.
    if id.is_empty() {
        return Registry::Present {
            active: None,
            running,
            known,
            accents,
        };
    }

    let row = rows.iter().find(|(row_id, ..)| *row_id == id);
    let accent = row.and_then(|(_, _, accent, ..)| parse_accent(accent));
    let name = row.map(|(_, name, ..)| name.clone()).unwrap_or_default();
    // A registry from before icons were kept has none to give.
    let icon = conn
        .call_method(Some(DEST), PATH, Some(DEST), "Icons", &())
        .await
        .ok()
        .and_then(|reply| {
            reply
                .body()
                .deserialize::<std::collections::HashMap<String, String>>()
                .ok()
        })
        .and_then(|mut icons| icons.remove(&id));

    Registry::Present {
        active: Some(ActiveWorkspace {
            id,
            name,
            accent,
            icon,
        }),
        running,
        known,
        accents,
    }
}

/// Parse a registry `#rrggbb`, leaving malformed values for styling fallback.
fn parse_accent(accent: &str) -> Option<[f32; 3]> {
    let hex = accent.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let channel = |i: usize| {
        u8::from_str_radix(&hex[i..i + 2], 16)
            .ok()
            .map(|v| f32::from(v) / 255.0)
    };
    Some([channel(0)?, channel(2)?, channel(4)?])
}

/// Ask the registry to step `delta` workspaces along.
///
/// Fire and forget: the switch comes back through `ActiveChanged`, so a
/// keypress and a click on the panel take the same path. The gate is upstream —
/// this is only reachable while a registry is answering.
pub fn cycle(delta: i32) {
    std::thread::spawn(move || {
        let result = futures_executor::block_on(async {
            let conn = zbus::Connection::session().await?;
            conn.call_method(Some(DEST), PATH, Some(DEST), "Cycle", &(delta,))
                .await
        });
        if let Err(err) = result {
            debug!(%err, delta, "workspace cycle went nowhere");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{Event, Registry, ask_opening_wallpaper, is_departure, is_unsupported};
    use super::{parse_accent, watch_on};
    use crate::dbus::private_bus::PrivateBus;
    use std::time::{Duration, Instant};

    /// How long it takes to answer.
    struct Desk(Duration);

    #[zbus::interface(name = "inc.kora.Workspaces1")]
    impl Desk {
        fn active(&self) -> String {
            "home".into()
        }

        fn wallpaper(
            &self,
            workspace: &str,
            width: u32,
            height: u32,
        ) -> zbus::fdo::Result<zbus::zvariant::OwnedFd> {
            std::thread::sleep(self.0);
            if workspace != "home" {
                return Err(zbus::fdo::Error::Failed("another workspace".into()));
            }
            let path = std::env::temp_dir().join(format!("wallpaper-{}", std::process::id()));
            std::fs::write(&path, [7u8; 4].repeat((width * height) as usize)).unwrap();
            let file = std::fs::File::open(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            Ok(std::os::fd::OwnedFd::from(file).into())
        }
    }

    #[test]
    fn a_session_opens_on_its_wallpaper_or_goes_on_without_a_late_registry() {
        let Some(bus) = PrivateBus::start() else {
            eprintln!("no dbus-daemon; skipping");
            return;
        };
        let ask = |size, wait: Duration| {
            let address = bus.address.clone();
            let connection = async move {
                let bus = zbus::connection::Builder::address(address.as_str())?;
                bus.build().await
            };
            let begun = Instant::now();
            let picture = ask_opening_wallpaper(connection, size, begun + wait);
            (picture, begun.elapsed())
        };
        let long = Duration::from_secs(20);
        // None there: known at once, not waited for.
        let (picture, took) = ask((8, 4), long);
        assert!(picture.is_none() && took < long / 2);

        let registry = zbus::block_on(bus.connect());
        let serve = |desk| {
            zbus::block_on(async {
                let server = registry.object_server();
                let _ = server.remove::<Desk, _>(super::PATH).await;
                server.at(super::PATH, desk).await.unwrap();
                registry.request_name(super::DEST).await.unwrap();
            });
        };
        serve(Desk(Duration::ZERO));
        assert_eq!(ask((8, 4), long).0.unwrap(), [7; 8 * 4 * 4]);
        assert!(ask((0, 0), long).0.is_none());
        // Late: the first frame waits for its time and no more, and the next one not at all.
        serve(Desk(Duration::from_secs(5)));
        let (picture, took) = ask((8, 4), Duration::from_millis(100));
        assert!(picture.is_none() && took >= Duration::from_millis(100));
        assert!(took < Duration::from_secs(4), "{took:?}");
        assert!(ask((8, 4), Duration::ZERO).0.is_none());
    }

    /// The next thing `watch_on` says, or nothing for this long.
    fn heard(events: &calloop::channel::Channel<Event>, wait: Duration) -> Option<Event> {
        let until = Instant::now() + wait;
        loop {
            match events.try_recv() {
                Ok(event) => return Some(event),
                Err(_) if Instant::now() >= until => return None,
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn a_registry_that_is_starting_is_told_from_one_that_will_not_come() {
        let long = Duration::from_secs(20);
        let watched = |service| {
            let bus = PrivateBus::with_service(service)?;
            let conn = zbus::block_on(bus.connect());
            let (tx, events) = calloop::channel::channel();
            std::thread::spawn(move || zbus::block_on(watch_on(&conn, tx)));
            assert!(matches!(
                heard(&events, long),
                Some(Event::RegistryStarting)
            ));
            Some((bus, events))
        };
        // Nothing starts it, or what does fails: the bus says so at once.
        for service in [None, Some((super::DEST, "exit 1"))] {
            let Some((_bus, events)) = watched(service) else {
                eprintln!("no dbus-daemon; skipping");
                return;
            };
            let absent = heard(&events, long);
            assert!(matches!(absent, Some(Event::Registry(Registry::Absent))));
        }

        // Its name first, and an answer when it has one.
        let starting = || watched(Some((super::DEST, "sleep 20"))).unwrap();
        let (bus, events) = starting();
        assert!(heard(&events, Duration::from_millis(300)).is_none());
        let silent = zbus::block_on(bus.connect());
        zbus::block_on(silent.request_name(super::DEST)).unwrap();
        assert!(matches!(heard(&events, long), Some(Event::RegistryThere)));
        assert!(heard(&events, Duration::from_millis(300)).is_none());

        let (bus, events) = starting();
        // As the registry does: only a builder listens before it takes the name, and a
        // question that waits for the name is lost on one that does not listen yet.
        let _registry = zbus::block_on(async {
            zbus::connection::Builder::address(bus.address.as_str())?
                .serve_at(super::PATH, Desk(Duration::ZERO))?
                .name(super::DEST)?
                .build()
                .await
        })
        .unwrap();
        let mut answer = heard(&events, long);
        if matches!(answer, Some(Event::RegistryThere)) {
            answer = heard(&events, long);
        }
        let Some(Event::Registry(Registry::Present { active, .. })) = answer else {
            panic!("{answer:?}");
        };
        assert_eq!(active.unwrap().id, "home");
    }

    #[test]
    fn every_registry_that_goes_is_noticed_even_if_the_next_is_there_already() {
        let owner = |before: &str, after: &str| {
            let bus = "org.freedesktop.DBus";
            zbus::Message::signal("/org/freedesktop/DBus", bus, "NameOwnerChanged")
                .unwrap()
                .build(&(super::DEST, before, after))
                .unwrap()
        };
        assert!(is_departure(&owner(":1.5", "")));
        assert!(is_departure(&owner(":1.5", ":1.9")));
        // What the first one is asked meanwhile must not be asked twice.
        assert!(!is_departure(&owner("", ":1.5")));
    }

    #[test]
    fn a_registry_without_pictures_is_told_from_one_without_this_picture() {
        let call = zbus::Message::method_call(super::PATH, "Wallpaper")
            .unwrap()
            .build(&())
            .unwrap();
        let error = |name: &str| {
            let reply = zbus::Message::error(&call.header(), name).unwrap();
            zbus::Error::from(reply.build(&"no").unwrap())
        };
        assert!(is_unsupported(&error(
            "org.freedesktop.DBus.Error.UnknownMethod"
        )));
        assert!(!is_unsupported(&error("org.freedesktop.DBus.Error.Failed")));
        assert!(!is_unsupported(&zbus::Error::InvalidReply));
    }

    #[test]
    fn a_registry_accent_becomes_an_rgb_triple() {
        let c = parse_accent("#7aa2f7").unwrap();
        assert!((c[0] - 0.478).abs() < 0.01);
        assert!((c[1] - 0.635).abs() < 0.01);
        assert!((c[2] - 0.969).abs() < 0.01);
    }

    #[test]
    fn black_and_white_are_the_endpoints() {
        assert_eq!(parse_accent("#000000").unwrap(), [0.0, 0.0, 0.0]);
        assert_eq!(parse_accent("#ffffff").unwrap(), [1.0, 1.0, 1.0]);
    }

    #[test]
    fn anything_malformed_is_refused_rather_than_guessed() {
        for bad in [
            "",
            "#",
            "7aa2f7",
            "#7aa2f",
            "#7aa2f7f",
            "#zzzzzz",
            "rebeccapurple",
        ] {
            assert!(parse_accent(bad).is_none(), "{bad:?} should not parse");
        }
    }
}
