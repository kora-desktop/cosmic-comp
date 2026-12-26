// SPDX-License-Identifier: GPL-3.0-only

//! Keeps the text console under the session from reading the keyboard too.
//!
//! logind turns that off when we take control of the session. An earlier compositor on the same
//! console that ends after that gets the console restored, and Ctrl+C then ends our session.

use std::{fs::File, io, os::fd::AsRawFd, time::Duration};

use calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use tracing::{debug, warn};

// <linux/kd.h>
const KDGKBMODE: libc::c_ulong = 0x4B44;
const KDSKBMODE: libc::c_ulong = 0x4B45;
const K_OFF: libc::c_int = 0x04;

/// Nothing tells us when the earlier compositor is gone, and a slow one needs over a second.
const LOOKS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
];

trait Console {
    fn keyboard_mode(&self) -> io::Result<libc::c_int>;
    fn set_keyboard_mode(&self, mode: libc::c_int) -> io::Result<()>;
}

impl Console for File {
    fn keyboard_mode(&self) -> io::Result<libc::c_int> {
        let mut mode: libc::c_int = 0;
        // SAFETY: the request writes one int.
        match unsafe { libc::ioctl(self.as_raw_fd(), KDGKBMODE, &mut mode) } {
            0 => Ok(mode),
            _ => Err(io::Error::last_os_error()),
        }
    }

    fn set_keyboard_mode(&self, mode: libc::c_int) -> io::Result<()> {
        // SAFETY: the request takes the mode by value.
        match unsafe {
            libc::ioctl(
                self.as_raw_fd(),
                KDSKBMODE,
                libc::c_ulong::from(mode as u32),
            )
        } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// Looks a few times after the start, each time once.
pub fn watch_start<D: 'static>(handle: &LoopHandle<'static, D>) {
    look_after(handle, &LOOKS, keep_keyboard_off);
}

/// Turns the console's keyboard off again if it is on.
pub fn keep_keyboard_off() {
    // Our own terminal: its device file belongs to root once the console was restored.
    match File::open("/dev/tty").and_then(|console| turn_off(&console)) {
        Ok(true) => warn!("The text console was reading the keyboard; turned that off again"),
        Ok(false) => {}
        // Usually: not started from a text console.
        Err(err) => debug!(?err, "Could not look at the text console"),
    }
}

/// Whether it had to be turned off.
fn turn_off(console: &impl Console) -> io::Result<bool> {
    if console.keyboard_mode()? == K_OFF {
        return Ok(false);
    }
    console.set_keyboard_mode(K_OFF)?;
    Ok(true)
}

fn look_after<D: 'static>(
    handle: &LoopHandle<'static, D>,
    delays: &[Duration],
    look: impl Fn() + Clone + 'static,
) {
    for delay in delays {
        let look = look.clone();
        let timer = Timer::from_duration(*delay);
        if let Err(err) = handle.insert_source(timer, move |_, _, _| {
            look();
            TimeoutAction::Drop
        }) {
            warn!(?err, "Not looking after the text console");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        os::fd::FromRawFd,
        rc::Rc,
    };

    const K_UNICODE: libc::c_int = 0x03;

    struct Fake {
        mode: Cell<libc::c_int>,
        set: RefCell<Vec<libc::c_int>>,
    }

    impl Fake {
        fn new(mode: libc::c_int) -> Rc<Self> {
            Rc::new(Self {
                mode: Cell::new(mode),
                set: RefCell::default(),
            })
        }
    }

    impl Console for Fake {
        fn keyboard_mode(&self) -> io::Result<libc::c_int> {
            Ok(self.mode.get())
        }

        fn set_keyboard_mode(&self, mode: libc::c_int) -> io::Result<()> {
            self.set.borrow_mut().push(mode);
            self.mode.set(mode);
            Ok(())
        }
    }

    /// Runs the start with an earlier compositor that ends `end` milliseconds into it.
    fn start_with_earlier_ending(end: u64) -> Rc<Fake> {
        let console = Fake::new(K_OFF);
        let mut event_loop = calloop::EventLoop::<()>::try_new().unwrap();
        let handle = event_loop.handle();
        let restored = console.clone();
        look_after(&handle, &[Duration::from_millis(end)], move || {
            restored.mode.set(K_UNICODE);
        });
        let ours = console.clone();
        let looks = LOOKS.map(|delay| delay / 100);
        look_after(&handle, &looks, move || {
            turn_off(&*ours).unwrap();
        });
        let started = std::time::Instant::now();
        while started.elapsed() < Duration::from_millis(150) {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), &mut ())
                .unwrap();
        }
        console
    }

    #[test]
    fn earlier_compositor_ending_late_leaves_the_keyboard_off() {
        for end in [2, 20, 60] {
            let console = start_with_earlier_ending(end);
            assert_eq!(console.mode.get(), K_OFF, "ended after {end} ms");
            assert_eq!(*console.set.borrow(), [K_OFF], "ended after {end} ms");
        }
    }

    #[test]
    fn keyboard_that_is_off_is_left_alone() {
        let console = Fake::new(K_OFF);
        assert!(!turn_off(&*console).unwrap());
        assert!(console.set.borrow().is_empty());
    }

    /// Started from a terminal window there is no console keyboard to turn off.
    #[test]
    fn other_terminals_are_left_alone() {
        let terminal = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(terminal >= 0);
        let terminal = unsafe { File::from_raw_fd(terminal) };
        assert!(turn_off(&terminal).is_err());
    }
}
