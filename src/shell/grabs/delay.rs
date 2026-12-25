use std::sync::{Arc, Weak};

use calloop::LoopHandle;
use smithay::{
    input::{
        Seat, SeatHandler,
        pointer::{
            AxisFrame, ButtonEvent, Focus, GestureHoldBeginEvent, GestureHoldEndEvent,
            GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
            GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
            GrabStartData as PointerGrabStartData, MotionEvent as PointerMotionEvent, PointerGrab,
            PointerInnerHandle, RelativeMotionEvent,
        },
        touch::{
            DownEvent, GrabStartData as TouchGrabStartData, MotionEvent as TouchMotionEvent,
            OrientationEvent, ShapeEvent, TouchGrab, TouchInnerHandle, UpEvent,
        },
    },
    utils::{Logical, Point, Serial},
};

use crate::state::State;

use super::{GrabStartData, MoveGrab};

/// Lives as long as the grab it is part of.
#[derive(Default)]
struct Lasting(Arc<()>);

impl Lasting {
    /// Runs `then` once the loop is idle, unless the grab has ended by then.
    fn once_idle<D>(&self, handle: &LoopHandle<'static, D>, then: impl FnOnce(&mut D) + 'static) {
        let grab: Weak<()> = Arc::downgrade(&self.0);
        handle.insert_idle(move |data| {
            if grab.strong_count() > 0 {
                then(data);
            }
        });
    }
}

pub struct DelayGrab {
    grab_factory: Option<Box<dyn FnOnce(&mut State) -> Option<(MoveGrab, Focus)>>>,
    seat: Seat<State>,
    serial: Serial,
    start_data: GrabStartData,
    lasting: Lasting,
}

unsafe impl Send for DelayGrab {}

impl DelayGrab {
    pub fn new(
        factory: impl FnOnce(&mut State) -> Option<(MoveGrab, Focus)> + 'static,
        seat: Seat<State>,
        serial: Serial,
        start_data: GrabStartData,
    ) -> Self {
        DelayGrab {
            grab_factory: Some(Box::new(factory)),
            seat,
            serial,
            start_data,
            lasting: Lasting::default(),
        }
    }

    /// The press moved to `location`: the move begins with the first pixel.
    fn moved_to(&mut self, data: &mut State, location: Point<f64, Logical>) {
        if self.start_data.distance(location) < 1. {
            return;
        }
        let Some(factory) = self.grab_factory.take() else {
            return;
        };
        let (seat, serial) = (self.seat.clone(), self.serial);
        let handle = &data.common.event_loop_handle;
        self.lasting.once_idle(handle, move |data| {
            if let Some((grab, focus)) = factory(data) {
                if grab.is_touch_grab() {
                    seat.get_touch().unwrap().set_grab(data, grab, serial);
                } else {
                    seat.get_pointer()
                        .unwrap()
                        .set_grab(data, grab, serial, focus);
                }
            }
        });
    }

    pub fn is_touch_grab(&self) -> bool {
        match self.start_data {
            GrabStartData::Touch(_) => true,
            GrabStartData::Pointer(_) => false,
        }
    }
}

impl PointerGrab<State> for DelayGrab {
    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(<State as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &PointerMotionEvent,
    ) {
        handle.motion(data, focus, event);
        self.moved_to(data, event.location);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(<State as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);
        if handle.current_pressed().is_empty() {
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }

    fn start_data(&self) -> &PointerGrabStartData<State> {
        match &self.start_data {
            GrabStartData::Pointer(start_data) => start_data,
            _ => unreachable!(),
        }
    }

    fn unset(&mut self, _data: &mut State) {}
}

impl TouchGrab<State> for DelayGrab {
    fn down(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        focus: Option<(<State as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &DownEvent,
    ) {
        handle.down(data, focus, event);
    }

    fn up(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>, event: &UpEvent) {
        handle.up(data, event);

        if event.slot == TouchGrab::start_data(self).slot {
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        focus: Option<(<State as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &TouchMotionEvent,
    ) {
        handle.motion(data, focus, event);
        if event.slot == TouchGrab::start_data(self).slot {
            self.moved_to(data, event.location);
        }
    }

    fn frame(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.frame(data)
    }

    fn cancel(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &ShapeEvent,
    ) {
        handle.shape(data, event)
    }

    fn orientation(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &OrientationEvent,
    ) {
        handle.orientation(data, event);
    }

    fn start_data(&self) -> &TouchGrabStartData<State> {
        match &self.start_data {
            GrabStartData::Touch(start_data) => start_data,
            _ => unreachable!(),
        }
    }

    fn unset(&mut self, _data: &mut State) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use calloop::EventLoop;
    use std::time::Duration;

    /// With the finger up already, the move began on a pointer that nothing held, and the next
    /// touch ended the session.
    #[test]
    fn a_move_does_not_begin_once_its_press_is_over() {
        for held in [true, false] {
            let mut events = EventLoop::<bool>::try_new().unwrap();
            let mut has_begun = false;
            let grab = Lasting::default();
            grab.once_idle(&events.handle(), |begun| *begun = true);
            let grab = held.then_some(grab);
            events.dispatch(Duration::ZERO, &mut has_begun).unwrap();
            assert_eq!(has_begun, held);
            drop(grab);
        }
    }
}
