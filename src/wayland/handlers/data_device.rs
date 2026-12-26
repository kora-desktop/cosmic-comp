// SPDX-License-Identifier: GPL-3.0-only

use crate::{
    backend::render::animations::motion::Motion,
    state::State,
    utils::prelude::{Global, PointExt, PointGlobalExt, RectGlobalExt, SeatExt},
};
use smithay::{
    desktop::utils::bbox_from_surface_tree,
    input::{
        Seat, SeatHandler,
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType},
        pointer::{CursorImageStatus, CursorImageSurfaceData, Focus},
    },
    reexports::wayland_server::{
        Client, Resource,
        protocol::{
            wl_data_device_manager::DndAction as WlDndAction, wl_data_source::WlDataSource,
            wl_surface::WlSurface,
        },
    },
    utils::{IsAlive, Logical, Point, Rectangle},
    wayland::{
        compositor::{self, SurfaceAttributes},
        seat::WaylandFocus,
        selection::data_device::{
            DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler, default_action_chooser,
        },
    },
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Debug, Clone)]
pub struct DnDIcon {
    pub surface: WlSurface,
    pub offset: Point<i32, Logical>,
    /// Shared by the copies [`get_dnd_icon`] hands out.
    glide: Arc<Mutex<Glide>>,
}

impl DnDIcon {
    fn new(surface: WlSurface, offset: Point<i32, Logical>) -> Self {
        Self {
            surface,
            offset,
            glide: Default::default(),
        }
    }

    /// The icon's offset from the pointer, kept on screen (see [`keep_on_screen`]).
    pub fn placed_offset(
        &self,
        pointer: Point<f64, Global>,
        outputs: &[Rectangle<i32, Global>],
        motion: &Motion,
        now: Instant,
    ) -> Point<i32, Logical> {
        let bbox = bbox_from_surface_tree(&self.surface, self.offset);
        let outputs = outputs.iter().map(|o| o.as_logical()).collect::<Vec<_>>();
        let pointer = pointer.to_i32_round().as_logical();
        let mut glide = self.glide.lock().unwrap();
        let at = glide.place(pointer, bbox, &outputs, motion, now);
        self.offset + (at - bbox.loc)
    }

    /// Whether the icon is changing sides, which takes frames of its own.
    pub fn is_gliding(&self, motion: &Motion, now: Instant) -> bool {
        self.glide.lock().unwrap().is_going(motion, now)
    }
}

/// Which side of the pointer an icon is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Where its client put it, or mirrored across the pointer on either axis.
    Beside { left: bool, above: bool },
    /// Pushed inside the pointer's output.
    Pushed,
}

/// An icon's way from one side of the pointer to the other. Only the way across takes time:
/// the icon follows the pointer at once all along.
#[derive(Debug, Default)]
struct Glide {
    side: Option<Side>,
    /// Where the icon was last shown, relative to the pointer.
    shown: Point<f64, Logical>,
    /// What was left to go when it began, and when that was.
    left: Option<(Point<f64, Logical>, Instant)>,
}

impl Glide {
    fn place(
        &mut self,
        pointer: Point<i32, Logical>,
        icon: Rectangle<i32, Logical>,
        outputs: &[Rectangle<i32, Logical>],
        motion: &Motion,
        now: Instant,
    ) -> Point<i32, Logical> {
        let (side, at) = keep_on_screen(pointer, icon, outputs, self.side);
        let at = at.to_f64();
        if let Some(was) = self.side.replace(side)
            && was != side
        {
            // Pushing starts and ends where the client put the icon, so nothing jumps there.
            let put = Side::Beside {
                left: false,
                above: false,
            };
            let jumps = ![[put, Side::Pushed], [Side::Pushed, put]].contains(&[was, side]);
            self.left = jumps.then(|| (self.shown - at, now));
        }
        if motion.reduced {
            self.left = None;
        }
        self.shown = match self.left {
            Some((way, since)) => {
                let t = now.saturating_duration_since(since).as_secs_f32()
                    / motion.drag_icon.as_secs_f32().max(f32::EPSILON);
                let left = 1.0 - f64::from(motion.ease_out(t.min(1.0)));
                at + way.upscale(left)
            }
            None => at,
        };
        self.shown.to_i32_round()
    }

    fn is_going(&self, motion: &Motion, now: Instant) -> bool {
        // A little longer than the way itself, so every output draws its end.
        const LAST_FRAMES: Duration = Duration::from_millis(50);
        self.left.is_some_and(|(_, since)| {
            now.saturating_duration_since(since) < motion.drag_icon + LAST_FRAMES
        })
    }
}

/// How much further than needed the pointer goes before an icon returns to a side it left,
/// so that it doesn't flip back and forth at the limit.
const ROOM_TO_RETURN: i32 = 24;

/// Where an icon at `icon` (relative to the pointer) goes so the person can see it: where its
/// client put it, else mirrored across the pointer (above, left, or both), else pushed inside
/// the pointer's output. Mirroring, unlike pushing, keeps it off what is under the pointer.
/// An icon that `was` on a side stays there until another it prefers has some room.
pub fn keep_on_screen(
    pointer: Point<i32, Logical>,
    icon: Rectangle<i32, Logical>,
    outputs: &[Rectangle<i32, Logical>],
    was: Option<Side>,
) -> (Side, Point<i32, Logical>) {
    let Rectangle { loc, size } = icon;
    let beside = |left: bool, above: bool| {
        let x = if left { -loc.x - size.w } else { loc.x };
        let y = if above { -loc.y - size.h } else { loc.y };
        (Side::Beside { left, above }, Point::from((x, y)))
    };
    let put = beside(false, false);
    if size.w <= 0 || size.h <= 0 || outputs.is_empty() {
        return put;
    }
    let visible_from = |pointer: Point<i32, Logical>, at: Point<i32, Logical>| {
        let (x, y) = (pointer.x + at.x, pointer.y + at.y);
        let corners = [
            (x, y),
            (x + size.w - 1, y),
            (x, y + size.h - 1),
            (x + size.w - 1, y + size.h - 1),
        ];
        corners
            .into_iter()
            .all(|c| outputs.iter().any(|o| o.contains(Point::from(c))))
    };
    let candidates = [
        put,
        beside(false, true),
        beside(true, false),
        beside(true, true),
    ];
    let current = candidates
        .into_iter()
        .find(|(side, at)| Some(*side) == was && visible_from(pointer, *at));
    let found = candidates.into_iter().find(|candidate| {
        let (_, at) = *candidate;
        let roomy = current.is_none_or(|(_, from)| {
            let towards = |to: i32, from: i32| (to - from).signum() * ROOM_TO_RETURN;
            let further = Point::from((towards(at.x, from.x), towards(at.y, from.y)));
            visible_from(pointer + further, at)
        });
        Some(*candidate) == current || (visible_from(pointer, at) && roomy)
    });
    if let Some(found) = found {
        return found;
    }
    let output = outputs
        .iter()
        .find(|o| o.contains(pointer))
        .unwrap_or(&outputs[0]);
    let x = (pointer.x + loc.x)
        .min(output.loc.x + output.size.w - size.w)
        .max(output.loc.x);
    let y = (pointer.y + loc.y)
        .min(output.loc.y + output.size.h - size.h)
        .max(output.loc.y);
    (Side::Pushed, Point::from((x - pointer.x, y - pointer.y)))
}

pub fn get_dnd_icon(seat: &Seat<State>) -> Option<DnDIcon> {
    let userdata = seat.user_data();
    userdata
        .get::<Mutex<Option<DnDIcon>>>()
        .and_then(|x| x.lock().unwrap().clone())
        .filter(|icon| icon.surface.alive())
}

pub fn on_commit(surface: &WlSurface, seat: &Seat<State>) {
    let userdata = seat.user_data();

    let Some(mut guard) = userdata
        .get::<Mutex<Option<DnDIcon>>>()
        .map(|guard| guard.lock().unwrap())
    else {
        return;
    };

    let Some(icon) = guard.as_mut() else {
        return;
    };

    if &icon.surface == surface {
        compositor::with_states(surface, |states| {
            let buffer_delta = states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .buffer_delta
                .take()
                .unwrap_or_default();
            icon.offset += buffer_delta;
        });
    }
}

impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: smithay::input::dnd::Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: smithay::utils::Serial,
        type_: GrabType,
    ) {
        let writer = list_writer(&seat, &source, type_);
        let source = crate::input::dnd_hover::started(self, &seat, source, writer);
        let user_data = seat.user_data();
        user_data.insert_if_missing_threadsafe::<Mutex<Option<DnDIcon>>, _>(Default::default);

        let offset = if let CursorImageStatus::Surface(ref surface) = seat.cursor_image_status() {
            compositor::with_states(surface, |states| {
                let hotspot = states
                    .data_map
                    .get::<CursorImageSurfaceData>()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .hotspot;
                Point::from((-hotspot.x, -hotspot.y))
            })
        } else {
            (0, 0).into()
        };

        *user_data
            .get::<Mutex<Option<DnDIcon>>>()
            .unwrap()
            .lock()
            .unwrap() = icon.map(|surface| DnDIcon::new(surface, offset));

        match type_ {
            GrabType::Pointer => {
                let pointer = seat.get_pointer().unwrap();
                let start_data = pointer.grab_start_data().unwrap();
                pointer.set_grab(
                    self,
                    DnDGrab::new_pointer(&self.common.display_handle, start_data, source, seat),
                    serial,
                    Focus::Keep,
                );
            }
            GrabType::Touch => {
                let touch = seat.get_touch().unwrap();
                let start_data = touch.grab_start_data().unwrap();
                touch.set_grab(
                    self,
                    DnDGrab::new_touch(&self.common.display_handle, start_data, source, seat),
                    serial,
                );
            }
        }
    }
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        target: Option<DndTarget<'_, Self>>,
        validated: bool,
        seat: Seat<Self>,
        location: Point<f64, Logical>,
    ) {
        clear_dnd_icon(&seat);
        // The target's own drop handed a file list over already: see `DndFocus::drop`.
        if validated && target.is_some() {
            crate::input::dnd_hover::dropped(self, &seat, location.as_global());
        } else {
            crate::input::dnd_hover::ended(self, &seat);
        }
    }

    fn cancelled(&mut self, seat: Seat<Self>, _location: Point<f64, Logical>) {
        crate::input::dnd_hover::ended(self, &seat);
        // A cancelled grab (e.g. the source destroying its data source) never drops, so this is
        // the only chance to drop the icon. Clients commonly keep the icon surface alive for the
        // next drag, so relying on it dying would leave it painted on the cursor.
        clear_dnd_icon(&seat);

        // Unlike a drop, a cancel isn't driven by input, so nothing else damages the cursor plane.
        let outputs = self
            .common
            .shell
            .read()
            .outputs()
            .cloned()
            .collect::<Vec<_>>();
        for output in outputs {
            self.backend.schedule_render(&output);
        }
    }
}

/// The client whose file list a drag of `source` carries: the one that offers it, and only
/// when the press that began the drag landed on a surface of its own.
pub(crate) fn list_writer<D, S>(seat: &Seat<D>, source: &S, type_: GrabType) -> Option<Client>
where
    D: SeatHandler,
    D::PointerFocus: WaylandFocus,
    D::TouchFocus: WaylandFocus,
    S: 'static,
{
    let offered = (source as &dyn std::any::Any)
        .downcast_ref::<WlDataSource>()
        .and_then(Resource::client);
    let pressed = drag_origin(seat, type_).and_then(|surface| surface.client());
    crate::handed_files::drag_writer(
        offered.as_ref().map(|client| client.id()),
        pressed.as_ref().map(|client| client.id()),
    )
    .and(offered)
}

/// The surface the press that began a drag landed on.
fn drag_origin<D>(seat: &Seat<D>, type_: GrabType) -> Option<WlSurface>
where
    D: SeatHandler,
    D::PointerFocus: WaylandFocus,
    D::TouchFocus: WaylandFocus,
{
    let surface = match type_ {
        GrabType::Pointer => seat
            .get_pointer()?
            .grab_start_data()?
            .focus?
            .0
            .wl_surface()?
            .into_owned(),
        GrabType::Touch => seat
            .get_touch()?
            .grab_start_data()?
            .focus?
            .0
            .wl_surface()?
            .into_owned(),
    };
    Some(surface)
}

fn clear_dnd_icon(seat: &Seat<State>) {
    if let Some(icon) = seat.user_data().get::<Mutex<Option<DnDIcon>>>() {
        icon.lock().unwrap().take();
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.common.data_device_state
    }

    // Asked whenever the drop target offers its actions, which it does again as the pointer
    // moves, so a modifier pressed mid-drag takes effect.
    fn action_choice(&mut self, available: WlDndAction, preferred: WlDndAction) -> WlDndAction {
        let modifiers = self
            .common
            .shell
            .read()
            .seats
            .last_active_checked()
            .and_then(|seat| seat.get_keyboard())
            .map(|keyboard| keyboard.modifier_state());
        let (ctrl, shift) = modifiers.map_or((false, false), |m| (m.ctrl, m.shift));
        choose_action(available, preferred, ctrl, shift)
    }
}

/// Ctrl asks for a copy and Shift for a move, when the source and target both allow it;
/// otherwise the target's preference stands.
pub fn choose_action(
    available: WlDndAction,
    preferred: WlDndAction,
    ctrl: bool,
    shift: bool,
) -> WlDndAction {
    match (ctrl, shift) {
        (true, false) if available.contains(WlDndAction::Copy) => WlDndAction::Copy,
        (false, true) if available.contains(WlDndAction::Move) => WlDndAction::Move,
        _ => default_action_chooser(available, preferred),
    }
}

#[cfg(test)]
mod tests {
    use super::{Glide, ROOM_TO_RETURN, Side, WlDndAction, choose_action, keep_on_screen};
    use crate::{backend::render::animations::motion::Motion, comp_theme::CompTheme};
    use std::time::{Duration, Instant};

    #[test]
    fn ctrl_copies_and_shift_moves_when_both_are_allowed() {
        let both = WlDndAction::Copy | WlDndAction::Move;
        let pick = |ctrl, shift| choose_action(both, WlDndAction::Move, ctrl, shift);
        assert_eq!(
            pick(false, false),
            WlDndAction::Move,
            "the target's preference"
        );
        assert_eq!(pick(true, false), WlDndAction::Copy, "Ctrl copies");
        assert_eq!(
            choose_action(both, WlDndAction::Copy, false, true),
            WlDndAction::Move,
            "Shift moves"
        );
        assert_eq!(
            pick(true, true),
            WlDndAction::Move,
            "both held: no override"
        );
    }

    #[test]
    fn ctrl_never_picks_an_action_the_source_refuses() {
        let pick = choose_action(WlDndAction::Move, WlDndAction::Move, true, false);
        assert_eq!(pick, WlDndAction::Move);
    }
    use smithay::utils::{Logical, Rectangle};

    fn screen() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (1440, 1000).into())
    }
    // The capture ghost: drawn from the pointer with a 16px clear margin on every side.
    fn ghost() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (176, 150).into())
    }

    fn place(x: i32, y: i32, icon: Rectangle<i32, Logical>) -> (i32, i32) {
        let (_, at) = keep_on_screen((x, y).into(), icon, &[screen()], None);
        (at.x, at.y)
    }

    #[test]
    fn an_icon_with_room_stays_where_its_client_put_it() {
        assert_eq!(place(700, 500, ghost()), (0, 0));
        assert_eq!(place(0, 0, ghost()), (0, 0));
    }

    #[test]
    fn over_the_dock_the_icon_goes_above_the_pointer() {
        // A dock icon near the bottom: below the pointer would leave the screen.
        assert_eq!(place(806, 967, ghost()), (0, -150));
    }

    #[test]
    fn at_the_right_edge_the_icon_goes_left_of_the_pointer() {
        assert_eq!(place(1400, 500, ghost()), (-176, 0));
    }

    #[test]
    fn in_the_bottom_right_corner_the_icon_goes_above_and_left() {
        assert_eq!(place(1439, 999, ghost()), (-176, -150));
    }

    #[test]
    fn a_centred_icon_is_pushed_inside_the_screen() {
        // Mirroring a centred icon changes nothing, so it slides inside instead.
        let icon = Rectangle::new((-20, -20).into(), (40, 40).into());
        assert_eq!(place(1430, 995, icon), (-30, -35));
        assert_eq!(place(5, 3, icon), (-5, -3));
    }

    #[test]
    fn an_icon_may_cross_onto_the_next_output() {
        let right = Rectangle::new((1440, 0).into(), (1440, 1000).into());
        let (_, at) = keep_on_screen((1400, 500).into(), ghost(), &[screen(), right], None);
        assert_eq!((at.x, at.y), (0, 0));
    }

    fn motion(reduced: bool) -> Motion {
        Motion {
            reduced,
            ..CompTheme::default().motion
        }
    }

    /// The height of the ghost over the pointer at `y`, `ms` after `start`.
    fn height(glide: &mut Glide, y: i32, start: Instant, ms: u64, motion: &Motion) -> i32 {
        let now = start + Duration::from_millis(ms);
        glide
            .place((700, y).into(), ghost(), &[screen()], motion, now)
            .y
    }

    /// The lowest pointer the ghost fits below of.
    const LIMIT: i32 = 850;

    #[test]
    fn an_icon_glides_to_the_other_side_of_the_pointer() {
        let motion = motion(false);
        assert_eq!(motion.drag_icon, Duration::from_millis(120));
        let (mut glide, start) = (Glide::default(), Instant::now());
        assert_eq!(height(&mut glide, LIMIT, start, 0, &motion), 0);
        assert!(!glide.is_going(&motion, start), "it is where it belongs");
        // The pointer goes on down all the while; only the way across takes time.
        let way: Vec<_> = (0..=16)
            .map(|i| height(&mut glide, LIMIT + 1 + i as i32, start, 8 + i * 8, &motion))
            .collect();
        assert_eq!(way[0], 0, "it leaves from where it was");
        assert!(way.is_sorted_by(|a, b| a >= b), "never back: {way:?}");
        assert!(
            way.iter().filter(|y| (-149..0).contains(*y)).count() > 5,
            "through the places between: {way:?}"
        );
        assert_eq!(way[15], -150, "there after 120 ms");
        assert!(glide.is_going(&motion, start + Duration::from_millis(100)));
        assert!(!glide.is_going(&motion, start + Duration::from_millis(200)));
    }

    #[test]
    fn a_first_place_past_the_limit_is_taken_at_once() {
        let motion = motion(false);
        let (mut glide, start) = (Glide::default(), Instant::now());
        assert_eq!(height(&mut glide, 967, start, 0, &motion), -150);
        assert!(!glide.is_going(&motion, start));
    }

    #[test]
    fn with_reduce_motion_an_icon_changes_sides_at_once() {
        let motion = motion(true);
        let (mut glide, start) = (Glide::default(), Instant::now());
        assert_eq!(height(&mut glide, LIMIT, start, 0, &motion), 0);
        assert_eq!(height(&mut glide, LIMIT + 1, start, 8, &motion), -150);
        assert!(!glide.is_going(&motion, start + Duration::from_millis(8)));
    }

    #[test]
    fn an_icon_turned_back_half_way_goes_on_from_there() {
        let motion = motion(false);
        let (mut glide, start) = (Glide::default(), Instant::now());
        height(&mut glide, LIMIT, start, 0, &motion);
        height(&mut glide, LIMIT + 1, start, 8, &motion);
        let half = height(&mut glide, LIMIT + 1, start, 40, &motion);
        assert!((-149..0).contains(&half));
        let back = LIMIT - ROOM_TO_RETURN;
        assert_eq!(height(&mut glide, back, start, 40, &motion), half);
        assert_eq!(height(&mut glide, back, start, 160, &motion), 0);
    }

    #[test]
    fn an_icon_at_the_limit_stays_on_its_side() {
        let at = |y: i32, was| keep_on_screen((700, y).into(), ghost(), &[screen()], was).0;
        let below = Side::Beside {
            left: false,
            above: false,
        };
        let above = Side::Beside {
            left: false,
            above: true,
        };
        assert_eq!(at(LIMIT, Some(below)), below);
        assert_eq!(at(LIMIT + 1, Some(below)), above);
        assert_eq!(at(LIMIT, Some(above)), above, "a pixel back is not enough");
        assert_eq!(at(LIMIT - ROOM_TO_RETURN + 1, Some(above)), above);
        assert_eq!(at(LIMIT - ROOM_TO_RETURN, Some(above)), below);
        assert_eq!(at(100, Some(above)), below, "above would leave the screen");
    }

    #[test]
    fn a_pushed_icon_follows_the_edge_without_a_glide() {
        let motion = motion(false);
        let icon = Rectangle::new((-20, -20).into(), (40, 40).into());
        let (mut glide, start) = (Glide::default(), Instant::now());
        let mut place = |x: i32| {
            let at = glide.place((x, 500).into(), icon, &[screen()], &motion, start);
            (at.x, glide.is_going(&motion, start))
        };
        assert_eq!(place(1420), (-20, false));
        assert_eq!(place(1430), (-30, false));
        assert_eq!(place(1420), (-20, false));
    }
}

#[cfg(test)]
#[path = "data_device_tests.rs"]
mod drag_tests;
