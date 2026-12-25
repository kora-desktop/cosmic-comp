// SPDX-License-Identifier: GPL-3.0-only

use std::{
    borrow::Borrow,
    sync::Mutex,
    time::{Duration, Instant},
};

use calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};

use indexmap::IndexMap;

use smithay::{
    backend::{
        allocator::{Fourcc, Modifier},
        egl::EGLDevice,
        renderer::{
            damage::OutputDamageTracker,
            gles::{Capability, GlesRenderer},
            glow::GlowRenderer,
            utils::with_renderer_surface_state,
        },
    },
    desktop::space::SpaceElement,
    input::{Seat, pointer::PointerHandle},
    output::{Output, OutputModeSource},
    reexports::wayland_server::protocol::{wl_pointer::WlPointer, wl_shm::Format as ShmFormat},
    utils::{Buffer as BufferCoords, Logical, Physical, Point, Scale, Size, Transform},
    wayland::{
        compositor::with_states,
        dmabuf::get_dmabuf,
        fractional_scale::with_fractional_scale,
        image_capture_source::ImageCaptureSource,
        image_copy_capture::{
            BufferConstraints, CaptureFailureReason, CursorSession, CursorSessionRef,
            DmabufConstraints, Frame, FrameRef, ImageCopyCaptureHandler, ImageCopyCaptureState,
            Session, SessionRef,
        },
        seat::WaylandFocus,
    },
};

use crate::{
    shell::{CosmicSurface, CursorGeometry, Shell},
    state::{BackendData, Common, State},
    utils::prelude::{
        OutputExt, PointExt, PointGlobalExt, PointLocalExt, RectExt, RectLocalExt, SeatExt,
    },
    wayland::protocols::{
        image_capture_source::ImageCaptureSourceKind,
        kora_image_capture_size::{capture_size_hint, fit_within},
        workspace::WorkspaceHandle,
    },
};

mod render;
mod user_data;
pub use self::render::*;
use self::user_data::*;
pub use self::user_data::{FrameHolder, ImageCopySessions, SessionData, SessionHolder};

fn default_cursor_size() -> Size<i32, BufferCoords> {
    Size::new(64, 64)
}

fn seat_for_wl_pointer<'a>(shell: &'a Shell, pointer: &WlPointer) -> Option<&'a Seat<State>> {
    let pointer_handle = PointerHandle::<State>::from_resource(pointer)?;
    shell
        .seats
        .iter()
        .find(|seat| seat.get_pointer().is_some_and(|p| p == pointer_handle))
}

pub fn cursor_capture_constraints(cursor_geometry: Option<CursorGeometry>) -> BufferConstraints {
    let size = if let Some(cursor_geometry) = cursor_geometry {
        let mut size = cursor_geometry.geometry.size;
        // Client shouldn't try to allocate 0x0 buffer
        if size == Size::new(0, 0) {
            size = Size::new(1, 1);
        }
        size
    } else {
        default_cursor_size()
    };
    BufferConstraints {
        size,
        shm: vec![ShmFormat::Argb8888],
        dma: None,
    }
}

impl ImageCopyCaptureHandler for State {
    fn image_copy_capture_state(&mut self) -> &mut ImageCopyCaptureState {
        &mut self.common.image_copy_capture_state
    }

    fn capture_constraints(&mut self, source: &ImageCaptureSource) -> Option<BufferConstraints> {
        match ImageCaptureSourceKind::from_source(source) {
            ImageCaptureSourceKind::Output(weak) => weak
                .upgrade()
                .and_then(|output| constraints_for_output(&output, &mut self.backend)),
            ImageCaptureSourceKind::Workspace(handle) => {
                let hint = capture_size_hint(source);
                let shell = self.common.shell.read();
                let output = shell.space_for_handle_any_realm(&handle)?.output().clone();
                drop(shell);
                let size = workspace_capture_size(&output, hint)?;
                constraints_for_output_sized(&output, size, &mut self.backend)
            }
            ImageCaptureSourceKind::Toplevel(window) => {
                if let Some(window) = window.upgrade() {
                    constraints_for_toplevel(&window, capture_size_hint(source), &mut self.backend)
                } else {
                    None
                }
            }
            ImageCaptureSourceKind::Destroyed => None,
        }
    }

    fn cursor_capture_constraints(
        &mut self,
        _source: &ImageCaptureSource,
        pointer: &WlPointer,
    ) -> Option<BufferConstraints> {
        let shell = self.common.shell.read();
        let seat = seat_for_wl_pointer(&shell, pointer)?;
        let cursor_geometry = seat.cursor_geometry((0.0, 0.0), self.common.clock.now());
        Some(cursor_capture_constraints(cursor_geometry))
    }

    fn new_session(&mut self, session: Session) {
        match ImageCaptureSourceKind::from_source(&session.source()) {
            ImageCaptureSourceKind::Output(weak) => {
                let Some(mut output) = weak.upgrade() else {
                    session.stop();
                    return;
                };

                session.user_data().insert_if_missing_threadsafe(|| {
                    Mutex::new(SessionUserData::new(OutputDamageTracker::from_output(
                        &output,
                    )))
                });

                output.add_session(session);
            }
            ImageCaptureSourceKind::Workspace(handle) => {
                let hint = capture_size_hint(&session.source());
                let mut shell = self.common.shell.write();
                let Some(workspace) = shell.space_for_handle_any_realm_mut(&handle) else {
                    session.stop();
                    return;
                };
                let Some(size) = workspace_capture_size(workspace.output(), hint) else {
                    session.stop();
                    return;
                };

                session.user_data().insert_if_missing_threadsafe(|| {
                    Mutex::new(SessionUserData::new(workspace_damage_tracker(
                        workspace.output(),
                        size,
                    )))
                });
                workspace.add_session(session);
            }
            ImageCaptureSourceKind::Toplevel(toplevel) => {
                let Some(mut toplevel) = toplevel.upgrade() else {
                    session.stop();
                    return;
                };

                // A window belonging to another workspace is not capturable —
                // refused here rather than blanked later, so nothing of it ever
                // reaches a buffer. This is W-10's promise that a client demo
                // cannot leak another client's work, and it is enforcement
                // rather than advice: the requester is told no.
                //
                // Machine-plane windows (panel, dock, launcher) have no
                // workspace and stay capturable, and with no workspace registry
                // running nothing is refused at all.
                let capturable = toplevel.wl_surface().is_some_and(|surface| {
                    self.common
                        .shell
                        .read()
                        .surface_in_active_workspace(&surface)
                });
                if !capturable {
                    session.stop();
                    return;
                }

                let capture = WindowCapture::of(&toplevel, capture_size_hint(&session.source()));
                session.user_data().insert_if_missing_threadsafe(|| {
                    Mutex::new(SessionUserData::new(capture.damage_tracker()))
                });
                toplevel.add_session(session);
            }
            ImageCaptureSourceKind::Destroyed => {
                session.stop();
            }
        }
    }

    fn new_cursor_session(&mut self, session: CursorSession) {
        let (pointer_loc, pointer_size, hotspot) = {
            let shell = self.common.shell.read();
            if let Some(seat) = seat_for_wl_pointer(&shell, &session.pointer()) {
                let pointer = seat.get_pointer().unwrap();
                let pointer_loc = pointer.current_location().to_i32_round().as_global();

                let (pointer_size, hotspot) = if let Some(CursorGeometry { geometry, hotspot }) =
                    seat.cursor_geometry((0.0, 0.0), self.common.clock.now())
                {
                    (geometry.size, hotspot)
                } else {
                    (default_cursor_size(), Point::from((0, 0)))
                };

                (pointer_loc, pointer_size, hotspot)
            } else {
                (Point::new(0, 0), default_cursor_size(), Point::from((0, 0)))
            }
        };

        session.user_data().insert_if_missing_threadsafe(|| {
            Mutex::new(SessionUserData::new(OutputDamageTracker::new(
                pointer_size.to_logical(1, Transform::Normal).to_physical(1),
                1.0,
                Transform::Normal,
            )))
        });

        match ImageCaptureSourceKind::from_source(&session.source()) {
            ImageCaptureSourceKind::Output(weak) => {
                let Some(mut output) = weak.upgrade() else {
                    return;
                };

                if output.geometry().contains(pointer_loc) {
                    let buffer_pos = pointer_loc
                        .to_local(&output)
                        .as_logical()
                        .to_f64()
                        .to_buffer(
                            output.current_scale().fractional_scale(),
                            output.current_transform(),
                            &output
                                .current_mode()
                                .map(|mode| {
                                    mode.size
                                        .to_f64()
                                        .to_logical(output.current_scale().fractional_scale())
                                })
                                .unwrap_or(Size::from((0.0, 0.0))),
                        )
                        .to_i32_round();
                    session.set_cursor_hotspot(hotspot);
                    session.set_cursor_pos(Some(buffer_pos));
                }

                output.add_cursor_session(session);
            }
            ImageCaptureSourceKind::Workspace(handle) => {
                let mut shell = self.common.shell.write();
                let Some(workspace) = shell.space_for_handle_any_realm_mut(&handle) else {
                    return;
                };

                let output = workspace.output().clone();
                if output.geometry().contains(pointer_loc) {
                    let buffer_pos = pointer_loc
                        .to_local(&output)
                        .as_logical()
                        .to_f64()
                        .to_buffer(
                            output.current_scale().fractional_scale(),
                            output.current_transform(),
                            &output
                                .current_mode()
                                .map(|mode| {
                                    mode.size
                                        .to_f64()
                                        .to_logical(output.current_scale().fractional_scale())
                                })
                                .unwrap_or(Size::from((0.0, 0.0))),
                        )
                        .to_i32_round();
                    session.set_cursor_hotspot(hotspot);
                    session.set_cursor_pos(Some(buffer_pos));
                }

                workspace.add_cursor_session(session);
            }
            ImageCaptureSourceKind::Toplevel(toplevel) => {
                let Some(mut toplevel) = toplevel.upgrade() else {
                    return;
                };

                let shell = self.common.shell.read();
                if let Some(element) = shell.element_for_surface(&toplevel)
                    && element.has_active_window(&toplevel)
                    && let Some(workspace) = shell.space_for(element)
                    && let Some(geometry) = workspace.element_geometry(element)
                {
                    let mut surface_geo = element.active_window_geometry().as_local();
                    surface_geo.loc += geometry.loc;
                    let global_geo = surface_geo.to_global(workspace.output());
                    if global_geo.contains(pointer_loc) {
                        let capture =
                            WindowCapture::of(&toplevel, capture_size_hint(&session.source()));
                        let buffer_pos = (pointer_loc - global_geo.loc)
                            .as_logical()
                            .to_f64()
                            .to_buffer(
                                capture.scale,
                                Transform::Normal,
                                &toplevel.geometry().size.to_f64(),
                            )
                            .to_i32_round();
                        session.set_cursor_hotspot(hotspot);
                        session.set_cursor_pos(Some(buffer_pos));
                    }
                }

                toplevel.add_cursor_session(session);
            }
            ImageCaptureSourceKind::Destroyed => {
                session.stop();
            }
        }
    }

    fn frame(&mut self, session: &SessionRef, frame: Frame) {
        // A boxed client's capture waits for its workspace's screen row.
        match session.client() {
            Some(client) => crate::display_grants::request(
                self,
                &client,
                (crate::display_grants::Class::Screen, false),
                crate::display_grants::Held::Frame(session.clone(), frame),
            ),
            None => frame.fail(CaptureFailureReason::Stopped),
        }
    }

    fn cursor_frame(&mut self, session: &CursorSessionRef, frame: Frame) {
        // The pointer's image and place are the screen row's too.
        match smithay::reexports::wayland_server::Resource::client(&session.pointer()) {
            Some(client) => crate::display_grants::request(
                self,
                &client,
                (crate::display_grants::Class::Screen, false),
                crate::display_grants::Held::Cursor(session.clone(), frame),
            ),
            None => frame.fail(CaptureFailureReason::Stopped),
        }
    }

    fn frame_aborted(&mut self, frame: FrameRef) {
        crate::display_grants::frame_aborted(self, &frame);
        self.common.parked_captures.remove_frame(&frame);
        let shell = self.common.shell.read();
        for mut output in shell.outputs().cloned() {
            output.remove_frame(&frame);
        }
    }

    fn session_destroyed(&mut self, session: SessionRef) {
        match ImageCaptureSourceKind::from_source(&session.source()) {
            ImageCaptureSourceKind::Output(weak) => {
                if let Some(mut output) = weak.upgrade() {
                    output.remove_session(&session);
                }
            }
            ImageCaptureSourceKind::Workspace(handle) => {
                self.common.parked_captures.remove_session(&session);
                if let Some(workspace) = self
                    .common
                    .shell
                    .write()
                    .space_for_handle_any_realm_mut(&handle)
                {
                    workspace.remove_session(&session)
                }
            }
            ImageCaptureSourceKind::Toplevel(toplevel) => {
                if let Some(mut toplevel) = toplevel.upgrade() {
                    toplevel.remove_session(&session);
                }
            }
            ImageCaptureSourceKind::Destroyed => {}
        }
    }

    fn cursor_session_destroyed(&mut self, session: CursorSessionRef) {
        match ImageCaptureSourceKind::from_source(&session.source()) {
            ImageCaptureSourceKind::Output(weak) => {
                if let Some(mut output) = weak.upgrade() {
                    output.remove_cursor_session(&session);
                }
            }
            ImageCaptureSourceKind::Workspace(handle) => {
                if let Some(workspace) = self
                    .common
                    .shell
                    .write()
                    .space_for_handle_any_realm_mut(&handle)
                {
                    workspace.remove_cursor_session(&session)
                }
            }
            ImageCaptureSourceKind::Toplevel(toplevel) => {
                if let Some(mut toplevel) = toplevel.upgrade() {
                    toplevel.remove_cursor_session(&session)
                }
            }
            ImageCaptureSourceKind::Destroyed => {}
        }
    }
}

/// Carry out a cursor frame its client may capture.
pub fn capture_cursor(state: &mut State, session: &CursorSessionRef, frame: Frame) {
    if !session.has_cursor() {
        frame.success(Transform::Normal, Vec::new(), state.common.clock.now());
        return;
    }

    let shell = state.common.shell.read();
    if let Some(seat) = seat_for_wl_pointer(&shell, &session.pointer()).cloned() {
        drop(shell);
        render_cursor_to_buffer(state, session, frame, &seat);
    }
}

/// Carry out a frame its client may capture.
pub fn capture_frame(state: &mut State, session: &SessionRef, frame: Frame) {
    // A frame that is neither succeeded nor failed leaves the client's
    // buffer permanently in flight, so a vanished source must still answer.
    match ImageCaptureSourceKind::from_source(&session.source()) {
        ImageCaptureSourceKind::Output(weak) => {
            let Some(mut output) = weak.upgrade() else {
                frame.fail(CaptureFailureReason::Stopped);
                return;
            };

            // Constraints were sent for the mode the session started on; after a mode
            // change, send the new ones so the client reallocates.
            if workspace_capture_size(&output, None)
                != smithay::backend::renderer::buffer_dimensions(&frame.buffer())
            {
                let Some(constraints) = constraints_for_output(&output, &mut state.backend) else {
                    output.remove_session(session);
                    frame.fail(CaptureFailureReason::Stopped);
                    return;
                };
                session.update_constraints(constraints);
                if let Some(data) = session.user_data().get::<SessionData>() {
                    *data.lock().unwrap() =
                        SessionUserData::new(OutputDamageTracker::from_output(&output));
                }
                frame.fail(CaptureFailureReason::BufferConstraints);
                return;
            }

            output.add_frame(session.clone(), frame);
            state.backend.schedule_render(&output);
            if let Some(name) = crate::backend::virtual_output::waiting_commit(&output) {
                state
                    .common
                    .event_loop_handle
                    .insert_idle(move |state| state.draw_virtual_output_on_commit(&name, false));
            }
        }
        ImageCaptureSourceKind::Workspace(handle) => {
            render_workspace_to_buffer(state, session, frame, handle)
        }
        ImageCaptureSourceKind::Toplevel(toplevel) => {
            let Some(toplevel) = toplevel.upgrade() else {
                frame.fail(CaptureFailureReason::Stopped);
                return;
            };

            render_window_to_buffer(state, session, frame, &toplevel)
        }
        ImageCaptureSourceKind::Destroyed => {
            frame.fail(CaptureFailureReason::Stopped);
        }
    }
}

fn constraints_for_output(output: &Output, backend: &mut BackendData) -> Option<BufferConstraints> {
    let size = workspace_capture_size(output, None)?;
    constraints_for_output_sized(output, size, backend)
}

/// Constraints for a capture of `output` into a buffer of `size`.
pub fn constraints_for_output_sized(
    output: &Output,
    size: Size<i32, BufferCoords>,
    backend: &mut BackendData,
) -> Option<BufferConstraints> {
    let mut renderer = backend
        .offscreen_renderer(|kms| {
            kms.target_node_for_output(output)
                .or(*kms.primary_node.read().unwrap())
        })
        .ok()?;
    Some(constraints_for_renderer(size, renderer.as_mut()))
}

/// A workspace capture's buffer size: the output's mode, or a preview's size
/// fitted to it when the client asked for one.
pub fn workspace_capture_size(
    output: &Output,
    hint: Option<Size<i32, BufferCoords>>,
) -> Option<Size<i32, BufferCoords>> {
    let mode = output
        .current_mode()?
        .size
        .to_logical(1)
        .to_buffer(1, Transform::Normal);
    Some(hint.map_or(mode, |hint| fit_within(mode, hint)))
}

/// The damage tracker of a workspace capture into a buffer of `size`: the
/// output's own at full size, else one of the preview's size that still
/// measures elements at the output's scale (they are shrunk when drawn).
pub fn workspace_damage_tracker(
    output: &Output,
    size: Size<i32, BufferCoords>,
) -> OutputDamageTracker {
    if workspace_capture_size(output, None) == Some(size) {
        OutputDamageTracker::from_output(output)
    } else {
        OutputDamageTracker::new(
            Size::<i32, Physical>::from((size.w, size.h)),
            output.current_scale().fractional_scale(),
            output.current_transform(),
        )
    }
}

/// At most this often is a held capture looked at again: previews are live
/// at up to thirty frames a second.
pub const LIVE_CAPTURE_TICK: Duration = Duration::from_millis(33);

/// Captures waiting for their desktop or window to change. A capture of an
/// unchanged preview is held rather than answered with the same picture, and
/// a tick looks in on the held ones while there are any; nothing is drawn or
/// copied for a preview that stays as it was.
#[derive(Debug, Default)]
pub struct ParkedCaptures {
    frames: Vec<ParkedCapture>,
    tick: Option<RegistrationToken>,
}

#[derive(Debug)]
pub enum ParkedTarget {
    Workspace(WorkspaceHandle),
    Toplevel(CosmicSurface),
}

#[derive(Debug)]
struct ParkedCapture {
    session: SessionRef,
    frame: Frame,
    target: ParkedTarget,
}

impl ParkedCaptures {
    pub fn park(
        &mut self,
        session: SessionRef,
        frame: Frame,
        target: ParkedTarget,
        loop_handle: &LoopHandle<'static, State>,
    ) {
        self.frames.push(ParkedCapture {
            session,
            frame,
            target,
        });
        if self.tick.is_none() {
            self.tick = loop_handle
                .insert_source(Timer::from_duration(LIVE_CAPTURE_TICK), |_, _, state| {
                    retry_parked_captures(state);
                    let parked = &mut state.common.parked_captures;
                    if parked.frames.is_empty() {
                        parked.tick = None;
                        TimeoutAction::Drop
                    } else {
                        TimeoutAction::ToDuration(LIVE_CAPTURE_TICK)
                    }
                })
                .ok();
        }
    }

    pub fn remove_frame(&mut self, frame: &FrameRef) {
        self.frames.retain(|parked| parked.frame != *frame);
    }

    pub fn remove_session(&mut self, session: &SessionRef) {
        self.frames.retain(|parked| parked.session != *session);
    }
}

/// Draw every held capture whose source changed; the rest are held again.
fn retry_parked_captures(state: &mut State) {
    let parked = std::mem::take(&mut state.common.parked_captures.frames);
    for ParkedCapture {
        session,
        frame,
        target,
    } in parked
    {
        match target {
            ParkedTarget::Workspace(handle) => {
                render_workspace_to_buffer(state, &session, frame, handle)
            }
            ParkedTarget::Toplevel(toplevel) => {
                render_window_to_buffer(state, &session, frame, &toplevel)
            }
        }
    }
}

/// How soon a watched window may be asked to draw again: once per live tick,
/// with room for the tick's timer firing a little early.
const ASK_SPACING: Duration = Duration::from_millis(LIVE_CAPTURE_TICK.as_millis() as u64 / 2);

fn asks_to_draw(last_asked: Option<Instant>, now: Instant) -> bool {
    last_asked.is_none_or(|at| now.saturating_duration_since(at) >= ASK_SPACING)
}

/// Asks a window whose preview waits for a newer picture to draw one. A window
/// behind the overview gets no frame callbacks from any output, and a client
/// that draws only when asked would leave its preview frozen.
pub fn ask_to_draw(common: &Common, session: &SessionRef, toplevel: &CosmicSurface) {
    let Some(data) = session.user_data().get::<SessionData>() else {
        return;
    };
    let now = Instant::now();
    {
        let mut data = data.lock().unwrap();
        if !asks_to_draw(data.last_asked, now) {
            return;
        }
        data.last_asked = Some(now);
    }
    let shell = common.shell.read();
    // Any output does: the callback goes out as an overdue one, not a scanout one.
    let Some(output) = shell.outputs().next() else {
        return;
    };
    toplevel.send_frame(output, common.clock.now(), Some(Duration::ZERO), |_, _| {
        None
    });
}

/// Stop every capture session bound to a toplevel that is going away, so that
/// clients are told rather than left waiting on a window that will never render.
pub fn stop_sessions_for_toplevel(surface: &mut CosmicSurface) {
    for session in surface.sessions() {
        surface.remove_session(&session);
    }
    for session in surface.cursor_sessions() {
        surface.remove_cursor_session(&session);
    }
}

/// How a window is drawn into its captures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowCapture {
    /// The buffer's size.
    pub size: Size<i32, BufferCoords>,
    /// Buffer pixels per logical pixel of the window.
    pub scale: f64,
}

impl WindowCapture {
    /// As sharp as on `window`'s display, or fitted within `hint` so a preview kept live costs a
    /// preview's worth per frame.
    pub fn of(window: &CosmicSurface, hint: Option<Size<i32, BufferCoords>>) -> Self {
        let drawn_at = window.wl_surface().and_then(|surface| {
            with_states(&surface, |states| {
                with_fractional_scale(states, |scale| scale.preferred_scale())
            })
        });
        Self::new(window.geometry().size, drawn_at.unwrap_or(1.0), hint)
    }

    fn new(
        window: Size<i32, Logical>,
        drawn_at: f64,
        hint: Option<Size<i32, BufferCoords>>,
    ) -> Self {
        let Some(bounds) = hint else {
            return Self {
                // Rounded as the window rounds its own buffer.
                size: (window.to_f64().to_buffer(drawn_at, Transform::Normal)).to_i32_round(),
                scale: drawn_at,
            };
        };
        let size = fit_within(window.to_buffer(1, Transform::Normal), bounds);
        let scale = if window.w > 0 {
            f64::from(size.w) / f64::from(window.w)
        } else {
            1.0
        };
        Self { size, scale }
    }

    /// Elements are sized at its scale, so at 1 a preview showed the window's corner unshrunk.
    pub fn damage_tracker(&self) -> OutputDamageTracker {
        OutputDamageTracker::new(
            Size::<i32, Physical>::from((self.size.w, self.size.h)),
            self.scale,
            Transform::Normal,
        )
    }
}

/// Whether `dt` still measures elements at `scale`; a window resized under an
/// unchanged buffer size draws at another.
pub fn tracks_scale(dt: &OutputDamageTracker, scale: f64) -> bool {
    matches!(dt.mode(), OutputModeSource::Static { scale: at, .. } if *at == Scale::from(scale))
}

fn constraints_for_toplevel(
    surface: &CosmicSurface,
    hint: Option<Size<i32, BufferCoords>>,
    backend: &mut BackendData,
) -> Option<BufferConstraints> {
    let size = WindowCapture::of(surface, hint).size;
    let wl_surface = surface.wl_surface()?;

    let mut renderer = backend
        .offscreen_renderer(|kms| {
            let dma_node = with_renderer_surface_state(&wl_surface, |state| {
                let buffer = state.buffer()?;
                let dmabuf = get_dmabuf(buffer).ok()?;
                dmabuf.node()
            })
            .flatten();

            dma_node.or(*kms.primary_node.read().unwrap())
        })
        .unwrap();

    Some(constraints_for_renderer(size, renderer.as_mut()))
}

fn constraints_for_renderer(
    size: Size<i32, BufferCoords>,
    renderer: &mut GlowRenderer,
) -> BufferConstraints {
    let mut constraints = BufferConstraints {
        size,
        shm: vec![ShmFormat::Abgr8888, ShmFormat::Xbgr8888],
        dma: None,
    };

    if (renderer as &dyn Borrow<GlesRenderer>)
        .borrow()
        .capabilities()
        .contains(&Capability::_10Bit)
    {
        constraints
            .shm
            .extend([ShmFormat::Abgr2101010, ShmFormat::Xbgr2101010]);
    }

    if let Some(node) = EGLDevice::device_for_display(renderer.egl_context().display())
        .ok()
        .and_then(|device| device.try_get_render_node().ok().flatten())
    {
        let mut formats = renderer
            .egl_context()
            .dmabuf_render_formats()
            .iter()
            .fold(
                IndexMap::<Fourcc, Vec<Modifier>>::new(),
                |mut map, format| {
                    map.entry(format.code).or_default().push(format.modifier);
                    map
                },
            )
            .into_iter()
            .collect::<Vec<_>>();
        formats.sort_by_key(|(code, _)| !is_preferred_capture_format(*code));
        constraints.dma = Some(DmabufConstraints { node, formats });
    }

    constraints
}

/// Formats most screencast consumers handle natively, offered first. WebRTC, for
/// example, swaps RGBA frames to BGRA on the CPU for every captured frame.
fn is_preferred_capture_format(code: Fourcc) -> bool {
    matches!(code, Fourcc::Argb8888 | Fourcc::Xrgb8888)
}

#[cfg(test)]
mod tests {
    use super::{LIVE_CAPTURE_TICK, WindowCapture, asks_to_draw, tracks_scale};
    use smithay::{
        output::OutputModeSource,
        utils::{Logical, Size},
    };
    use std::time::{Duration, Instant};

    /// Window previews showed the window's top-left corner unshrunk: their damage tracker
    /// measured elements at 1 while the buffer was fitted to the preview size.
    #[test]
    fn a_preview_draws_the_whole_window_into_its_buffer() {
        let hint = Size::from((504, 315));
        for window in [
            (1600, 745),
            (520, 830),
            (640, 410),
            (3000, 2000),
            (300, 200),
        ] {
            let window = Size::<i32, Logical>::from(window);
            let dt = WindowCapture::new(window, 1.5, Some(hint)).damage_tracker();
            let OutputModeSource::Static { size, scale, .. } = dt.mode() else {
                panic!("a window capture's tracker has a fixed mode");
            };
            let drawn = window.to_f64().to_physical(*scale).to_i32_round::<i32>();
            assert_eq!(drawn.w, size.w, "{window:?} fills the buffer's width");
            assert!(
                (drawn.h - size.h).abs() <= 1,
                "{window:?} drawn {drawn:?} into {size:?}"
            );
        }
    }

    /// A window resized under an unchanged buffer size needs a tracker at its new scale.
    #[test]
    fn a_resized_window_needs_a_new_tracker() {
        let hint = Some(Size::from((504, 315)));
        let large = WindowCapture::new(Size::from((1600, 1000)), 1.0, hint);
        let small = WindowCapture::new(Size::from((800, 500)), 1.0, hint);
        assert_eq!(large.size, small.size);
        let dt = large.damage_tracker();
        assert!(tracks_scale(&dt, large.scale));
        assert!(!tracks_scale(&dt, small.scale));
    }

    /// A window of 1440 by 1068 pixels on a display at 1.5 was captured at 960 by 712.
    #[test]
    fn a_window_is_captured_with_all_its_pixels() {
        let window = Size::from((960, 712));
        for (scale, pixels) in [(1.0, (960, 712)), (1.5, (1440, 1068)), (2.0, (1920, 1424))] {
            let capture = WindowCapture::new(window, scale, None);
            assert_eq!((capture.size.w, capture.size.h), pixels);
            assert_eq!(capture.scale, scale);
        }
        // An odd side is rounded, and the window still drawn at its own scale.
        let odd = WindowCapture::new(Size::from((961, 713)), 1.5, None);
        assert_eq!((odd.size.w, odd.size.h, odd.scale), (1442, 1070, 1.5));
    }

    /// A clock window behind the overview froze its preview: nothing asked it to draw.
    #[test]
    fn a_waiting_preview_asks_its_window_once_per_tick() {
        let start = Instant::now();
        assert!(asks_to_draw(None, start), "the first wait asks");
        assert!(
            !asks_to_draw(Some(start), start + Duration::from_millis(1)),
            "a frame held again in the same tick does not ask twice"
        );
        let early_tick = start + LIVE_CAPTURE_TICK - Duration::from_millis(5);
        assert!(
            asks_to_draw(Some(start), early_tick),
            "a tick firing early still asks"
        );
    }
}
