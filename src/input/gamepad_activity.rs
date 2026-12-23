// SPDX-License-Identifier: GPL-3.0-only

//! Game controllers as user activity. libinput ignores them, so without this someone playing
//! with a pad looks idle. Pads are never grabbed, and what is pressed is neither kept nor logged.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fmt, io,
    os::fd::{AsRawFd, OwnedFd},
    path::Path,
    rc::Rc,
    time::Duration,
};

use anyhow::{Context, Result};
use calloop::{
    Interest, LoopHandle, Mode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use rustix::fs::OFlags;
use smithay::{
    backend::session::{Session, libseat::LibSeatSession},
    reexports::udev,
};
use tracing::{debug, warn};

use crate::state::State;

/// After activity the pad is silent for this long, so playing costs one wakeup a second.
const ACTIVE_PAUSE: Duration = Duration::from_secs(1);
/// After stick noise the axes are silent for this long; buttons still get through.
const NOISE_PAUSE: Duration = Duration::from_millis(250);
/// An axis has to travel 1/8 of its range: a quarter of the way from the centre to the edge.
const TRAVEL_DIVISOR: i64 = 8;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_ABS: u16 = 0x03;
const SYN_DROPPED: u16 = 0x03;
/// The value of a key the kernel repeats because it stays down.
const REPEAT: i32 = 2;
const INPUT_PROP_ACCELEROMETER: u32 = 0x06;

/// Sticks, triggers, wheels, pedals and hats. The rest (pressure, touch, sensors) is not asked for.
const AXES: u64 = 0x00ff_07ff;
const AXIS_COUNT: usize = 24;
const KEY_WORDS: usize = 0x300 / 64;

/// What is held and where the axes are.
#[derive(Clone, PartialEq, Eq)]
struct Snapshot {
    keys: [u64; KEY_WORDS],
    axes: [i32; AXIS_COUNT],
}

/// What a pad may wake the compositor for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Listen {
    Everything,
    Buttons,
    Nothing,
}

/// An open pad; a fake one in the tests.
trait Pad {
    /// Reads what is queued, or `WouldBlock`.
    fn read(&self, events: &mut Vec<Event>) -> io::Result<()>;
    fn snapshot(&self) -> io::Result<Snapshot>;
    fn listen(&self, to: Listen) -> io::Result<()>;
}

#[derive(Clone, Copy)]
struct Event {
    kind: u16,
    code: u16,
    value: i32,
}

#[derive(Debug, PartialEq, Eq)]
struct Verdict {
    active: bool,
    /// Call [`Watch::rested`] after this long.
    rest: Option<Duration>,
}

/// Decides which input of one pad is a person's.
struct Watch {
    /// The range of each axis the pad has, else 0.
    ranges: [i64; AXIS_COUNT],
    /// The pad when it last counted as active. Drift is measured from here, so it never adds up
    /// to activity by staying off-centre.
    seen: Snapshot,
}

impl Watch {
    fn new(pad: &impl Pad, ranges: [i64; AXIS_COUNT]) -> io::Result<Self> {
        pad.listen(Listen::Everything)?;
        Ok(Self {
            ranges,
            seen: pad.snapshot()?,
        })
    }

    fn travelled(&self, axis: usize, value: i32) -> bool {
        let range = self.ranges[axis];
        range > 0
            && (i64::from(value) - i64::from(self.seen.axes[axis])).abs() * TRAVEL_DIVISOR > range
    }

    fn differs(&self, now: &Snapshot) -> bool {
        now.keys != self.seen.keys
            || (0..AXIS_COUNT).any(|axis| self.travelled(axis, now.axes[axis]))
    }

    /// The pad has something to read.
    fn readable(&mut self, pad: &impl Pad) -> io::Result<Verdict> {
        let mut events = Vec::new();
        pad.read(&mut events)?;

        let mut active = false;
        let mut dropped = false;
        let mut moved = false;
        for event in &events {
            match event.kind {
                EV_KEY => active |= event.value != REPEAT,
                EV_ABS if usize::from(event.code) < AXIS_COUNT => {
                    moved = true;
                    active |= self.travelled(event.code.into(), event.value);
                }
                // The queue overran: what was lost shows in the pad's state.
                EV_SYN if event.code == SYN_DROPPED => dropped = true,
                _ => {}
            }
        }
        if !active && dropped {
            active = self.differs(&pad.snapshot()?);
        }

        if active {
            self.pause(pad)
        } else if !moved && !dropped {
            // Only a repeating key, which must not keep the axes silent for as long as it is down.
            self.rested(pad)
        } else {
            pad.listen(Listen::Buttons)?;
            Ok(Verdict {
                active: false,
                rest: Some(NOISE_PAUSE),
            })
        }
    }

    /// The pause is over: listen again, and look at what changed meanwhile.
    fn rested(&mut self, pad: &impl Pad) -> io::Result<Verdict> {
        // Listening comes first, so nothing falls between the two.
        pad.listen(Listen::Everything)?;
        if self.differs(&pad.snapshot()?) {
            self.pause(pad)
        } else {
            Ok(Verdict {
                active: false,
                rest: None,
            })
        }
    }

    fn pause(&mut self, pad: &impl Pad) -> io::Result<Verdict> {
        pad.listen(Listen::Nothing)?;
        self.seen = pad.snapshot()?;
        Ok(Verdict {
            active: true,
            rest: Some(ACTIVE_PAUSE),
        })
    }
}

/// An evdev node opened through the session.
#[derive(Clone)]
struct EvdevPad {
    fd: Rc<OwnedFd>,
    /// The axes it has, of [`AXES`].
    axes: u64,
}

const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;

const fn evioc(direction: u64, number: u64, size: usize) -> libc::c_ulong {
    ((direction << 30) | ((size as u64) << 16) | ((b'E' as u64) << 8) | number) as libc::c_ulong
}

impl EvdevPad {
    /// # Safety
    /// `T` must be plain data of the layout the kernel uses for `number`.
    unsafe fn ioctl<T>(&self, direction: u64, number: u64, data: &mut T) -> io::Result<()> {
        let request = evioc(direction, number, size_of::<T>());
        // SAFETY: the request carries the size of `data`, which outlives the call.
        let result = unsafe { libc::ioctl(self.fd.as_raw_fd(), request as _, data as *mut T) };
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn axis(&self, axis: usize) -> io::Result<libc::input_absinfo> {
        // SAFETY: all-zero is a valid `input_absinfo`, which is what EVIOCGABS fills in.
        unsafe {
            let mut info: libc::input_absinfo = std::mem::zeroed();
            self.ioctl(IOC_READ, 0x40 + axis as u64, &mut info)?;
            Ok(info)
        }
    }

    fn is_motion_sensor(&self) -> io::Result<bool> {
        let mut properties = 0u32;
        // SAFETY: EVIOCGPROP fills in a bitmap of the size asked for.
        unsafe { self.ioctl(IOC_READ, 0x09, &mut properties)? };
        Ok(properties & (1 << INPUT_PROP_ACCELEROMETER) != 0)
    }

    /// Notes the axes it has, and returns their ranges.
    fn find_axes(&mut self) -> io::Result<[i64; AXIS_COUNT]> {
        let mut has = 0u64;
        // SAFETY: EVIOCGBIT(EV_ABS) fills in a bitmap of the size asked for.
        unsafe { self.ioctl(IOC_READ, 0x20 + u64::from(EV_ABS), &mut has)? };
        self.axes = has & AXES;
        let mut ranges = [0; AXIS_COUNT];
        for (axis, range) in ranges.iter_mut().enumerate() {
            if self.axes & (1 << axis) != 0 {
                let info = self.axis(axis)?;
                *range = i64::from(info.maximum) - i64::from(info.minimum);
            }
        }
        Ok(ranges)
    }

    /// Of the events of `kind`, queue only `codes` for us; other readers are not affected.
    fn mask(&self, kind: u16, codes: u64) -> io::Result<()> {
        let mut mask = libc::input_mask {
            type_: kind.into(),
            codes_size: size_of_val(&codes) as u32,
            codes_ptr: &raw const codes as u64,
        };
        // SAFETY: `codes` outlives the call and has the size the mask says.
        unsafe { self.ioctl(IOC_WRITE, 0x93, &mut mask) }
    }
}

impl Pad for EvdevPad {
    fn read(&self, events: &mut Vec<Event>) -> io::Result<()> {
        const SIZE: usize = size_of::<libc::input_event>();
        let mut buffer = [0u8; SIZE * 64];
        loop {
            let read = match rustix::io::read(&*self.fd, &mut buffer) {
                Ok(read) => read,
                Err(rustix::io::Errno::INTR) => continue,
                Err(rustix::io::Errno::AGAIN) => return Ok(()),
                Err(err) => return Err(err.into()),
            };
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            events.extend(buffer[..read].chunks_exact(SIZE).map(|bytes| {
                // SAFETY: the kernel writes whole events, and any bytes make a valid one.
                let event: libc::input_event =
                    unsafe { bytes.as_ptr().cast::<libc::input_event>().read_unaligned() };
                Event {
                    kind: event.type_,
                    code: event.code,
                    value: event.value,
                }
            }));
            if read < buffer.len() {
                return Ok(());
            }
        }
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        let mut now = Snapshot {
            keys: [0; KEY_WORDS],
            axes: [0; AXIS_COUNT],
        };
        // SAFETY: EVIOCGKEY fills in a bitmap of the size asked for.
        unsafe { self.ioctl(IOC_READ, 0x18, &mut now.keys)? };
        for (axis, value) in now.axes.iter_mut().enumerate() {
            if self.axes & (1 << axis) != 0 {
                *value = self.axis(axis)?.value;
            }
        }
        Ok(now)
    }

    fn listen(&self, to: Listen) -> io::Result<()> {
        let kinds = match to {
            Listen::Everything => 1 << EV_KEY | 1 << EV_ABS,
            Listen::Buttons => 1 << EV_KEY,
            Listen::Nothing => 0,
        };
        self.mask(EV_ABS, AXES)?;
        // The mask of EV_SYN is the one of the kinds themselves.
        self.mask(EV_SYN, kinds)
    }
}

struct OpenPad {
    pad: EvdevPad,
    watch: Watch,
    source: RegistrationToken,
    rest: Option<RegistrationToken>,
}

/// The pads of the seat, open while the session is active.
pub struct GamepadActivity {
    session: LibSeatSession,
    loop_handle: LoopHandle<'static, State>,
    pads: HashMap<libc::dev_t, OpenPad>,
}

impl fmt::Debug for GamepadActivity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GamepadActivity")
            .field("pads", &self.pads.len())
            .finish()
    }
}

impl GamepadActivity {
    /// Follows controllers from now on. The ones already there wait for [`Self::resume`].
    pub fn new(session: LibSeatSession, loop_handle: LoopHandle<'static, State>) -> Result<Self> {
        let monitor = udev::MonitorBuilder::new()?
            .match_subsystem("input")?
            .listen()?;
        loop_handle
            .insert_source(
                Generic::new(monitor, Interest::READ, Mode::Level),
                |_, monitor, state| {
                    for event in monitor.iter() {
                        let pads = &mut state.backend.kms().gamepads;
                        match event.event_type() {
                            udev::EventType::Remove => {
                                if let Some(id) = event.devnum() {
                                    pads.close(id);
                                }
                            }
                            _ => pads.found(&event),
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|err| err.error)
            .context("Failed to watch for controllers")?;

        Ok(Self {
            session,
            loop_handle,
            pads: HashMap::new(),
        })
    }

    /// Opens every controller there is.
    pub fn resume(&mut self) {
        // The session revoked what was open, and controllers may have come and gone since.
        self.pause();
        if let Err(err) = self.scan() {
            warn!(?err, "Failed to look for controllers");
        }
    }

    pub fn pause(&mut self) {
        for id in self.pads.keys().copied().collect::<Vec<_>>() {
            self.close(id);
        }
    }

    fn scan(&mut self) -> io::Result<()> {
        let mut devices = udev::Enumerator::new()?;
        devices.match_is_initialized()?;
        devices.match_subsystem("input")?;
        devices.match_property("ID_INPUT_JOYSTICK", "1")?;
        for device in devices.scan_devices()? {
            self.found(&device);
        }
        Ok(())
    }

    fn found(&mut self, device: &udev::Device) {
        let (Some(id), Some(path)) = (device.devnum(), device.devnode()) else {
            return;
        };
        if !device.sysname().as_encoded_bytes().starts_with(b"event")
            || !is_controller(|name| device.property_value(name), &self.session.seat())
        {
            return;
        }
        // An input remapper can move the node away to hide the pad behind its own virtual one.
        if !path.exists() {
            self.close(id);
            return;
        }
        if self.pads.contains_key(&id) || !self.session.is_active() {
            return;
        }
        match self.open(id, path) {
            Ok(true) => debug!(path = %path.display(), "Following a controller"),
            Ok(false) => {}
            Err(err) => warn!(?err, path = %path.display(), "Failed to follow a controller"),
        }
    }

    /// False for a node that is only a motion sensor.
    fn open(&mut self, id: libc::dev_t, path: &Path) -> Result<bool> {
        let fd = self
            .session
            .open(path, OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC)?;
        let mut pad = EvdevPad {
            fd: Rc::new(fd),
            axes: 0,
        };
        let opened = self.follow(id, &mut pad);
        if !matches!(opened, Ok(true)) {
            self.release(pad);
        }
        opened
    }

    fn follow(&mut self, id: libc::dev_t, pad: &mut EvdevPad) -> Result<bool> {
        if pad.is_motion_sensor()? {
            return Ok(false);
        }
        let ranges = pad.find_axes()?;
        let watch = Watch::new(pad, ranges)?;
        let source = self
            .loop_handle
            .insert_source(
                Generic::new(pad.fd.clone(), Interest::READ, Mode::Level),
                move |_, _, state| {
                    Ok(match state.gamepad_input(id, Watch::readable) {
                        Ok(()) => PostAction::Continue,
                        // Unplugged or revoked; the udev event or the session closes it.
                        Err(_) => PostAction::Remove,
                    })
                },
            )
            .map_err(|err| err.error)?;
        self.pads.insert(
            id,
            OpenPad {
                pad: pad.clone(),
                watch,
                source,
                rest: None,
            },
        );
        Ok(true)
    }

    fn close(&mut self, id: libc::dev_t) {
        if let Some(open) = self.pads.remove(&id) {
            self.loop_handle.remove(open.source);
            if let Some(rest) = open.rest {
                self.loop_handle.remove(rest);
            }
            self.release(open.pad);
        }
    }

    fn release(&mut self, pad: EvdevPad) {
        if let Some(fd) = Rc::into_inner(pad.fd)
            && let Err(err) = self.session.close(fd)
        {
            debug!(?err, "Failed to give a controller back to the session");
        }
    }

    /// Runs `step` on a pad and arms the pause it asks for. True when a person used the pad.
    fn step(&mut self, id: libc::dev_t, step: Step) -> io::Result<bool> {
        let Some(open) = self.pads.get_mut(&id) else {
            return Ok(false);
        };
        let verdict = step(&mut open.watch, &open.pad)?;
        if let Some(rest) = open.rest.take() {
            self.loop_handle.remove(rest);
        }
        if let Some(rest) = verdict.rest {
            open.rest = self
                .loop_handle
                .insert_source(Timer::from_duration(rest), move |_, _, state| {
                    // This timer is spent, so the next one has nothing to remove.
                    if let Some(open) = state.backend.kms().gamepads.pads.get_mut(&id) {
                        open.rest = None;
                    }
                    let _ = state.gamepad_input(id, Watch::rested);
                    TimeoutAction::Drop
                })
                .ok();
        }
        Ok(verdict.active)
    }
}

type Step = fn(&mut Watch, &EvdevPad) -> io::Result<Verdict>;

impl State {
    fn gamepad_input(&mut self, id: libc::dev_t, step: Step) -> io::Result<()> {
        if self.backend.kms().gamepads.step(id, step)? {
            let seat = self.common.shell.read().seats.last_active().clone();
            self.common.idle_notifier_state.notify_activity(&seat);
        }
        Ok(())
    }
}

/// Whether udev calls this node a controller of `seat`. The motion sensors of a pad are nodes of
/// their own, and never still.
fn is_controller<'a>(property: impl Fn(&str) -> Option<&'a OsStr>, seat: &str) -> bool {
    let is = |name| property(name).is_some_and(|value| value == "1");
    is("ID_INPUT_JOYSTICK")
        && !is("ID_INPUT_ACCELEROMETER")
        && property("ID_SEAT").unwrap_or(OsStr::new("seat0")) == seat
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const STICK: u16 = 0;
    const HAT: u16 = 0x10;
    const SOUTH: usize = 0x130;

    /// Queues for its reader what the kernel would, mask and overrun included.
    struct FakePad {
        now: RefCell<Snapshot>,
        queue: RefCell<Vec<Event>>,
        listen: Cell<Listen>,
        room: usize,
    }

    impl FakePad {
        fn new() -> (Self, Watch) {
            let pad = Self {
                now: RefCell::new(Snapshot {
                    keys: [0; KEY_WORDS],
                    axes: [0; AXIS_COUNT],
                }),
                queue: RefCell::default(),
                listen: Cell::new(Listen::Nothing),
                room: 64,
            };
            let mut ranges = [0; AXIS_COUNT];
            ranges[usize::from(STICK)] = 65535;
            ranges[usize::from(HAT)] = 2;
            let watch = Watch::new(&pad, ranges).unwrap();
            (pad, watch)
        }

        fn queue(&self, event: Event) {
            let mut queue = self.queue.borrow_mut();
            if queue.len() == self.room {
                queue.clear();
                queue.push(Event {
                    kind: EV_SYN,
                    code: SYN_DROPPED,
                    value: 0,
                });
            }
            queue.push(event);
        }

        fn axis(&self, code: u16, value: i32) {
            self.now.borrow_mut().axes[usize::from(code)] = value;
            if self.listen.get() == Listen::Everything {
                self.queue(Event {
                    kind: EV_ABS,
                    code,
                    value,
                });
            }
        }

        fn button(&self, down: bool) {
            let (word, bit) = (SOUTH / 64, 1 << (SOUTH % 64));
            let keys = &mut self.now.borrow_mut().keys[word];
            *keys = if down { *keys | bit } else { *keys & !bit };
            if self.listen.get() != Listen::Nothing {
                self.queue(Event {
                    kind: EV_KEY,
                    code: SOUTH as u16,
                    value: down.into(),
                });
            }
        }

        fn repeat(&self) {
            if self.listen.get() != Listen::Nothing {
                self.queue(Event {
                    kind: EV_KEY,
                    code: SOUTH as u16,
                    value: REPEAT,
                });
            }
        }

        fn wakes(&self) -> bool {
            !self.queue.borrow().is_empty()
        }
    }

    impl Pad for FakePad {
        fn read(&self, events: &mut Vec<Event>) -> io::Result<()> {
            events.append(&mut self.queue.borrow_mut());
            Ok(())
        }

        fn snapshot(&self) -> io::Result<Snapshot> {
            Ok(self.now.borrow().clone())
        }

        fn listen(&self, to: Listen) -> io::Result<()> {
            self.listen.set(to);
            Ok(())
        }
    }

    const ACTIVE: Verdict = Verdict {
        active: true,
        rest: Some(ACTIVE_PAUSE),
    };
    const NOISE: Verdict = Verdict {
        active: false,
        rest: Some(NOISE_PAUSE),
    };
    const QUIET: Verdict = Verdict {
        active: false,
        rest: None,
    };

    #[test]
    fn a_tap_counts_even_when_read_after_its_release() {
        let (pad, mut watch) = FakePad::new();
        pad.button(true);
        pad.button(false);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
    }

    #[test]
    fn a_drifting_stick_never_counts() {
        let (pad, mut watch) = FakePad::new();
        for tick in 0..10_000 {
            pad.axis(STICK, 6000 + tick % 7 * 300);
            if pad.wakes() {
                assert_eq!(watch.readable(&pad).unwrap(), NOISE);
                assert_eq!(watch.rested(&pad).unwrap(), QUIET);
            }
        }
    }

    #[test]
    fn pushing_a_stick_or_the_hat_counts() {
        let (pad, mut watch) = FakePad::new();
        pad.axis(STICK, 9000);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);

        let (pad, mut watch) = FakePad::new();
        pad.axis(HAT, -1);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
    }

    #[test]
    fn the_full_range_of_an_axis_does_not_overflow() {
        let (pad, mut watch) = FakePad::new();
        watch.ranges[0] = i64::from(i32::MAX) - i64::from(i32::MIN);
        watch.seen.axes[0] = i32::MIN;
        pad.axis(STICK, i32::MAX);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
    }

    #[test]
    fn nothing_wakes_the_compositor_during_the_pause() {
        let (pad, mut watch) = FakePad::new();
        pad.button(true);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
        for value in 0..1000 {
            pad.axis(STICK, value * 30);
        }
        pad.button(false);
        assert!(!pad.wakes());
    }

    #[test]
    fn playing_on_through_the_pause_counts_again_after_it() {
        let (pad, mut watch) = FakePad::new();
        pad.button(true);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
        pad.axis(STICK, 20_000);
        assert_eq!(watch.rested(&pad).unwrap(), ACTIVE);
        assert_eq!(watch.rested(&pad).unwrap(), QUIET);
    }

    #[test]
    fn a_button_that_stays_down_counts_once() {
        let (pad, mut watch) = FakePad::new();
        pad.button(true);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
        assert_eq!(watch.rested(&pad).unwrap(), QUIET);
        assert!(!pad.wakes());
        pad.button(false);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
    }

    #[test]
    fn a_key_that_repeats_while_it_is_stuck_counts_once() {
        let (pad, mut watch) = FakePad::new();
        pad.button(true);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
        assert_eq!(watch.rested(&pad).unwrap(), QUIET);
        for _ in 0..100 {
            pad.repeat();
            assert_eq!(watch.readable(&pad).unwrap(), QUIET);
        }
        pad.axis(STICK, 9000);
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE, "the axes are heard");
    }

    #[test]
    fn a_press_gets_through_stick_noise() {
        let (pad, mut watch) = FakePad::new();
        pad.axis(STICK, 500);
        assert_eq!(watch.readable(&pad).unwrap(), NOISE);
        pad.axis(STICK, 900);
        assert!(!pad.wakes(), "the axes are silent");
        pad.button(true);
        assert!(pad.wakes());
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE);
    }

    #[test]
    fn after_an_overrun_the_state_of_the_pad_decides() {
        let (pad, mut watch) = FakePad::new();
        for value in 0..=pad.room {
            pad.axis(STICK, value as i32);
        }
        assert_eq!(watch.readable(&pad).unwrap(), NOISE);
        watch.rested(&pad).unwrap();

        pad.button(true);
        for value in 0..pad.room {
            pad.axis(STICK, value as i32);
        }
        assert_eq!(watch.readable(&pad).unwrap(), ACTIVE, "a button is held");
    }

    #[test]
    fn only_the_controllers_of_the_seat_are_followed() {
        let check = |properties: &[(&str, &'static str)], seat| {
            is_controller(
                |name| {
                    properties
                        .iter()
                        .find(|(key, _)| *key == name)
                        .map(|(_, value)| OsStr::new(*value))
                },
                seat,
            )
        };
        let pad = ("ID_INPUT_JOYSTICK", "1");
        assert!(check(&[pad], "seat0"));
        assert!(!check(&[pad, ("ID_INPUT_ACCELEROMETER", "1")], "seat0"));
        assert!(!check(&[("ID_INPUT_KEYBOARD", "1")], "seat0"));
        assert!(!check(&[pad, ("ID_SEAT", "seat1")], "seat0"));
        assert!(check(&[pad, ("ID_SEAT", "seat1")], "seat1"));
    }

    #[test]
    fn requests_match_the_kernel_headers() {
        assert_eq!(evioc(IOC_READ, 0x18, 96), 0x8060_4518);
        assert_eq!(
            evioc(IOC_READ, 0x40, size_of::<libc::input_absinfo>()),
            0x8018_4540
        );
        assert_eq!(
            evioc(IOC_WRITE, 0x93, size_of::<libc::input_mask>()),
            0x4010_4593
        );
    }
}
