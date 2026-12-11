use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use futures_util::StreamExt;

use super::*;
use crate::dbus::private_bus::PrivateBus;

const MANAGER: &str = "org.freedesktop.a11y.Manager";
const SCREEN_READER: &str = "org.gnome.Orca.KeyboardMonitor";

#[zbus::proxy(
    interface = "org.freedesktop.a11y.PointerLocator",
    default_service = "org.freedesktop.a11y.Manager",
    default_path = "/org/freedesktop/a11y/Manager"
)]
trait Locator {
    fn query_pointer(&self) -> zbus::Result<(HashMap<String, OwnedValue>, f64, f64)>;

    #[zbus(signal)]
    fn pointer_position_changed(&self) -> zbus::Result<()>;
}

struct Compositor {
    state: A11yPointerLocatorState,
    under: Arc<Mutex<Option<PointerTarget>>>,
    events: calloop::EventLoop<'static, ()>,
    _conn: zbus::Connection,
}

impl Compositor {
    fn serve(bus: &PrivateBus) -> Self {
        let events = calloop::EventLoop::try_new().unwrap();
        let (executor, scheduler) = calloop::futures::executor().unwrap();
        events
            .handle()
            .insert_source(executor, |_, _, _| {})
            .unwrap();
        let under = Arc::new(Mutex::new(None));
        let answer = under.clone();
        let locate: Locate = Box::new(move |reply| {
            let _ = reply.send(*answer.lock().unwrap());
        });
        let (conn, state) = zbus::block_on(async {
            let conn = bus.connect().await;
            let owners = NameOwners::new(&conn, &scheduler).await.unwrap();
            let state = A11yPointerLocatorState::new(&conn, &owners, &scheduler, locate)
                .await
                .unwrap();
            conn.request_name(MANAGER).await.unwrap();
            (conn, state)
        });
        Self {
            state,
            under,
            events,
            _conn: conn,
        }
    }

    /// Moves the pointer and runs the compositor's loop until `heard` answers or time is up.
    fn move_pointer<T>(&mut self, heard: &mpsc::Receiver<T>, wait: Duration) -> Option<T> {
        self.state.pointer_moved();
        let end = Instant::now() + wait;
        while Instant::now() < end {
            self.events
                .dispatch(Some(Duration::from_millis(20)), &mut ())
                .unwrap();
            if let Ok(value) = heard.try_recv() {
                return Some(value);
            }
        }
        None
    }
}

/// Counts the `PointerPositionChanged` signals `conn` receives, on a thread of its own.
fn listen(conn: zbus::Connection) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready) = mpsc::channel();
    std::thread::spawn(move || {
        zbus::block_on(async move {
            let proxy = LocatorProxy::new(&conn).await.unwrap();
            let mut moves = proxy.receive_pointer_position_changed().await.unwrap();
            let _ = ready_tx.send(());
            while moves.next().await.is_some() {
                if tx.send(()).is_err() {
                    break;
                }
            }
        })
    });
    ready.recv_timeout(Duration::from_secs(10)).unwrap();
    rx
}

#[test]
fn the_screen_reader_learns_what_is_under_the_pointer_and_hears_of_each_move_once() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon; skipping");
        return;
    };
    let mut compositor = Compositor::serve(&bus);
    *compositor.under.lock().unwrap() = Some(PointerTarget {
        pid: 4242,
        x: 12.5,
        y: 30.0,
    });
    let orca = zbus::block_on(async {
        let orca = bus.connect().await;
        orca.request_name(SCREEN_READER).await.unwrap();
        orca
    });
    let moves = listen(orca.clone());
    let proxy = zbus::block_on(LocatorProxy::new(&orca)).unwrap();

    // Nobody asked yet, so a move tells nobody.
    assert_eq!(
        compositor.move_pointer(&moves, Duration::from_millis(300)),
        None
    );

    let (data, x, y) = zbus::block_on(proxy.query_pointer()).unwrap();
    assert_eq!(i32::try_from(&data["pid"]).unwrap(), 4242);
    assert_eq!((x, y), (12.5, 30.0));

    assert_eq!(
        compositor.move_pointer(&moves, Duration::from_secs(10)),
        Some(()),
        "the first move after a query is announced"
    );
    assert_eq!(
        compositor.move_pointer(&moves, Duration::from_millis(300)),
        None,
        "and the next one waits for the screen reader to ask again"
    );
}

#[test]
fn an_app_that_is_not_the_screen_reader_is_refused_and_never_told() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon; skipping");
        return;
    };
    let mut compositor = Compositor::serve(&bus);
    *compositor.under.lock().unwrap() = Some(PointerTarget {
        pid: 1,
        x: 0.0,
        y: 0.0,
    });
    let app = zbus::block_on(bus.connect());
    let moves = listen(app.clone());
    let proxy = zbus::block_on(LocatorProxy::new(&app)).unwrap();

    let err = zbus::block_on(proxy.query_pointer()).unwrap_err();
    assert!(
        matches!(&err, zbus::Error::MethodError(name, ..)
            if name.as_str() == "org.freedesktop.DBus.Error.AccessDenied"),
        "{err:?}"
    );
    assert_eq!(
        compositor.move_pointer(&moves, Duration::from_millis(300)),
        None
    );
}

#[test]
fn nothing_an_app_drew_under_the_pointer_is_an_unknown_toplevel() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon; skipping");
        return;
    };
    let _compositor = Compositor::serve(&bus);
    let orca = zbus::block_on(async {
        let orca = bus.connect().await;
        orca.request_name(SCREEN_READER).await.unwrap();
        orca
    });
    let proxy = zbus::block_on(LocatorProxy::new(&orca)).unwrap();

    let err = zbus::block_on(proxy.query_pointer()).unwrap_err();
    assert!(
        matches!(&err, zbus::Error::MethodError(name, ..)
            if name.as_str() == "org.freedesktop.a11y.UnknownToplevel"),
        "{err:?}"
    );
}

#[test]
fn without_a_screen_reader_a_move_costs_no_lookup() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon; skipping");
        return;
    };
    let compositor = Compositor::serve(&bus);
    assert!(!compositor.state.requesters.waiting());
    assert!(
        !compositor
            .state
            .announces(|| panic!("the device is looked up with nobody listening")),
    );
}

#[test]
fn only_a_real_pointer_wakes_the_screen_reader() {
    let Some(bus) = PrivateBus::start() else {
        eprintln!("no dbus-daemon; skipping");
        return;
    };
    let compositor = Compositor::serve(&bus);
    *compositor.under.lock().unwrap() = Some(PointerTarget {
        pid: 7,
        x: 1.0,
        y: 1.0,
    });
    let orca = zbus::block_on(async {
        let orca = bus.connect().await;
        orca.request_name(SCREEN_READER).await.unwrap();
        orca
    });
    zbus::block_on(async { LocatorProxy::new(&orca).await?.query_pointer().await }).unwrap();

    let path = |p: &'static str| move || Some(std::path::PathBuf::from(p));
    // A stream's uinput pointer or pad moves without a lookup.
    assert!(
        !compositor
            .state
            .announces(path("/sys/devices/virtual/input/input42/event17"))
    );
    assert!(compositor.state.announces(path(
        "/sys/devices/pci0000:00/0000:00:14.0/usb1/1-2/1-2:1.0/input/input5/event5"
    )));
    // A nested session's pointer has no syspath and is the person's.
    assert!(compositor.state.announces(|| None));
}
