// SPDX-License-Identifier: GPL-3.0-only

//! The fingers down on a seat's touch screens, so they can be taken off what they hold.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use smithay::{
    backend::input::{InputTime, TouchSlot},
    input::{
        Seat, SeatHandler,
        touch::{DownEvent, MotionEvent, UpEvent},
    },
    utils::{Logical, Point, Serial},
};

/// The press of each finger, and where it was last.
type Held = HashMap<TouchSlot, (Serial, Point<f64, Logical>)>;

#[derive(Default)]
struct Fingers(Mutex<Held>);

fn held<D: SeatHandler + 'static>(seat: &Seat<D>) -> MutexGuard<'_, Held> {
    let fingers = seat.user_data().get_or_insert_threadsafe(Fingers::default);
    fingers.0.lock().unwrap()
}

pub fn down<D: SeatHandler + 'static>(
    seat: &Seat<D>,
    data: &mut D,
    focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
    event: &DownEvent,
) {
    held(seat).insert(event.slot, (event.serial, event.location));
    seat.get_touch().unwrap().down(data, focus, event);
}

pub fn motion<D: SeatHandler + 'static>(
    seat: &Seat<D>,
    data: &mut D,
    focus: Option<(D::TouchFocus, Point<f64, Logical>)>,
    event: &MotionEvent,
) {
    if let Some((_, location)) = held(seat).get_mut(&event.slot) {
        *location = event.location;
    }
    seat.get_touch().unwrap().motion(data, focus, event);
}

/// Whether the finger with that `slot` is down.
pub fn is_down<D: SeatHandler + 'static>(seat: &Seat<D>, slot: TouchSlot) -> bool {
    held(seat).contains_key(&slot)
}

/// Whether `press` is that of a finger that is down.
pub fn holds<D: SeatHandler + 'static>(seat: &Seat<D>, press: Serial) -> bool {
    held(seat).values().any(|(serial, _)| *serial == press)
}

pub fn up<D: SeatHandler + 'static>(seat: &Seat<D>, data: &mut D, event: &UpEvent) {
    held(seat).remove(&event.slot);
    seat.get_touch().unwrap().up(data, event);
}

/// Cancels every finger held on `seat`: what is under one hears no more of it.
pub fn cancel<D: SeatHandler + 'static>(seat: &Seat<D>, data: &mut D) {
    let Some(touch) = seat.get_touch() else {
        return;
    };
    let held = std::mem::take(&mut *held(seat));
    if held.is_empty() {
        return;
    }
    // A cancel only reaches fingers with an event since the last frame, so each one first
    // moves to where it already is.
    for (slot, (_, location)) in held {
        let time = InputTime::now();
        touch.motion(
            data,
            None,
            &MotionEvent {
                slot,
                location,
                time,
            },
        );
    }
    touch.cancel(data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::session_lock::end_grabs;
    use smithay::{
        input::{
            SeatState,
            touch::{FrameMarker, OrientationEvent, ShapeEvent, TouchTarget},
        },
        reexports::wayland_server::{Client, protocol::wl_surface::WlSurface},
        utils::{IsAlive, SERIAL_COUNTER},
        wayland::compositor::{CompositorClientState, CompositorHandler, CompositorState},
    };

    struct Compositor {
        seats: SeatState<Self>,
        heard: Vec<(u8, &'static str)>,
        frame: Option<FrameMarker>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Window(u8);

    impl IsAlive for Window {
        fn alive(&self) -> bool {
            true
        }
    }

    impl TouchTarget<Compositor> for Window {
        fn down(&self, _: &Seat<Compositor>, data: &mut Compositor, _: &DownEvent) {
            data.heard.push((self.0, "down"));
        }
        fn up(&self, _: &Seat<Compositor>, data: &mut Compositor, _: &UpEvent) {
            data.heard.push((self.0, "up"));
        }
        fn motion(&self, _: &Seat<Compositor>, data: &mut Compositor, event: &MotionEvent) {
            // Fingers only go to `at(9)` after the lock; a cancel first moves them where they are.
            if event.location == at(9) {
                data.heard.push((self.0, "move"));
            }
        }
        fn frame(&self, _: &Seat<Compositor>, _: &mut Compositor, _: FrameMarker) {}
        fn cancel(&self, _: &Seat<Compositor>, data: &mut Compositor, frame: FrameMarker) {
            data.frame = Some(frame);
            data.heard.push((self.0, "cancel"));
        }
        fn shape(&self, _: &Seat<Compositor>, _: &mut Compositor, _: &ShapeEvent) {}
        fn orientation(&self, _: &Seat<Compositor>, _: &mut Compositor, _: &OrientationEvent) {}
        fn last_frame(&self, _: &Seat<Compositor>, data: &mut Compositor) -> Option<FrameMarker> {
            data.frame
        }
    }

    impl SeatHandler for Compositor {
        type KeyboardFocus = WlSurface;
        type PointerFocus = WlSurface;
        type TouchFocus = Window;

        fn seat_state(&mut self) -> &mut SeatState<Self> {
            &mut self.seats
        }
    }

    impl smithay::wayland::pointer_constraints::PointerConstraintsHandler for Compositor {}

    impl CompositorHandler for Compositor {
        fn compositor_state(&mut self) -> &mut CompositorState {
            unreachable!("no surfaces in these tests")
        }
        fn client_compositor_state<'a>(&self, _: &'a Client) -> &'a CompositorClientState {
            unreachable!("no clients in these tests")
        }
        fn commit(&mut self, _: &WlSurface) {}
    }

    fn at(x: i32) -> Point<f64, Logical> {
        (f64::from(x), 0.0).into()
    }

    /// Locks with a finger down on each of `windows`, `dragged` or not, then moves and lifts them
    /// all. The first window down has every finger until all are up.
    fn heard_after_the_lock(windows: &[u8], dragged: bool, frame: bool) -> Vec<(u8, &'static str)> {
        let mut seats = SeatState::new();
        let mut seat = seats.new_seat("test");
        let touch = seat.add_touch();
        let mut data = Compositor {
            seats,
            heard: Vec::new(),
            frame: None,
        };
        let time = InputTime::from_millis(0);
        let slots = || {
            (0..)
                .zip(windows)
                .map(|(n, w)| (TouchSlot::from(Some(n)), *w))
        };
        for (slot, window) in slots() {
            let event = DownEvent {
                slot,
                location: at(1),
                serial: SERIAL_COUNTER.next_serial(),
                time,
            };
            down(&seat, &mut data, Some((Window(window), at(0))), &event);
        }
        if dragged {
            touch.frame(&mut data);
            for (slot, _) in slots() {
                let event = MotionEvent {
                    slot,
                    location: at(5),
                    time,
                };
                motion(&seat, &mut data, None, &event);
            }
        }
        if frame {
            touch.frame(&mut data);
        }
        data.heard.clear();
        end_grabs(&seat, &mut data);
        assert!(!touch.is_grabbed());
        for (slot, _) in slots() {
            let location = at(9);
            let event = MotionEvent {
                slot,
                location,
                time,
            };
            motion(&seat, &mut data, None, &event);
            touch.frame(&mut data);
            let serial = SERIAL_COUNTER.next_serial();
            up(&seat, &mut data, &UpEvent { slot, serial, time });
            touch.frame(&mut data);
        }
        data.heard.sort();
        data.heard
    }

    #[test]
    fn a_held_finger_is_cancelled_at_the_lock_and_says_no_more() {
        for (dragged, frame) in [(false, false), (false, true), (true, false), (true, true)] {
            for windows in [&[1][..], &[1, 2]] {
                assert_eq!(
                    heard_after_the_lock(windows, dragged, frame),
                    [(1, "cancel")],
                    "dragged {dragged}, frame {frame}, fingers {}",
                    windows.len()
                );
            }
        }
    }
}
