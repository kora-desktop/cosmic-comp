// SPDX-License-Identifier: GPL-3.0-only

//! Implementation of the click-report protocol (kora_capture_clicks_manager_v1)
//!
//! A recorder that shows mouse clicks learns where presses land inside the
//! source it captures and draws them into its own frames, so the screen and
//! other captures never show them.

pub use generated::{kora_capture_clicks_manager_v1, kora_capture_clicks_v1};

#[allow(non_snake_case, non_upper_case_globals, non_camel_case_types)]
mod generated {
    use smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::*;
    use smithay::reexports::wayland_server;

    pub mod __interfaces {
        use smithay::reexports::wayland_protocols::ext::image_capture_source::v1::server::__interfaces::*;
        use wayland_backend;
        wayland_scanner::generate_interfaces!("resources/protocols/kora-capture-clicks.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("resources/protocols/kora-capture-clicks.xml");
}

use smithay::{
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, backend::GlobalId,
    },
    utils::{Logical, Point, Rectangle},
    wayland::image_capture_source::ImageCaptureSource,
};

use crate::utils::prelude::Global;
use kora_capture_clicks_manager_v1::KoraCaptureClicksManagerV1;
use kora_capture_clicks_v1::KoraCaptureClicksV1;

#[derive(Debug)]
pub struct CaptureClicksState {
    _global: GlobalId,
    reports: Vec<KoraCaptureClicksV1>,
}

/// Which clients see the global: click positions are input, so sandboxed apps get none.
pub struct CaptureClicksGlobalData {
    filter: Box<dyn for<'a> Fn(&'a Client) -> bool + Send + Sync>,
}

pub trait CaptureClicksHandler {
    fn capture_clicks_state(&mut self) -> &mut CaptureClicksState;
}

impl CaptureClicksState {
    pub fn new<D, F>(dh: &DisplayHandle, client_filter: F) -> CaptureClicksState
    where
        D: GlobalDispatch<KoraCaptureClicksManagerV1, CaptureClicksGlobalData>
            + Dispatch<KoraCaptureClicksManagerV1, ()>
            + Dispatch<KoraCaptureClicksV1, ImageCaptureSource>
            + CaptureClicksHandler
            + 'static,
        F: for<'a> Fn(&'a Client) -> bool + Send + Sync + 'static,
    {
        let global = dh.create_global::<D, KoraCaptureClicksManagerV1, _>(
            1,
            CaptureClicksGlobalData {
                filter: Box::new(client_filter),
            },
        );
        CaptureClicksState {
            _global: global,
            reports: Vec::new(),
        }
    }

    /// The live reports, each with the source it reports on.
    pub fn reports(&mut self) -> Vec<(KoraCaptureClicksV1, ImageCaptureSource)> {
        self.reports.retain(|report| report.is_alive());
        self.reports
            .iter()
            .filter_map(|report| {
                let source = report.data::<ImageCaptureSource>()?;
                Some((report.clone(), source.clone()))
            })
            .collect()
    }
}

/// `at` in the logical coordinates of a source shown at `area`, when it lands inside.
pub fn press_in(
    area: Rectangle<i32, Global>,
    at: Point<f64, Global>,
) -> Option<Point<f64, Logical>> {
    let area = area.to_f64();
    let inside = at.x >= area.loc.x
        && at.y >= area.loc.y
        && at.x < area.loc.x + area.size.w
        && at.y < area.loc.y + area.size.h;
    inside.then(|| Point::from((at.x - area.loc.x, at.y - area.loc.y)))
}

impl<D> GlobalDispatch<KoraCaptureClicksManagerV1, CaptureClicksGlobalData, D>
    for CaptureClicksState
where
    D: GlobalDispatch<KoraCaptureClicksManagerV1, CaptureClicksGlobalData>
        + Dispatch<KoraCaptureClicksManagerV1, ()>
        + Dispatch<KoraCaptureClicksV1, ImageCaptureSource>
        + CaptureClicksHandler
        + 'static,
{
    fn bind(
        _state: &mut D,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<KoraCaptureClicksManagerV1>,
        _global_data: &CaptureClicksGlobalData,
        data_init: &mut DataInit<'_, D>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, global_data: &CaptureClicksGlobalData) -> bool {
        (global_data.filter)(&client)
    }
}

impl<D> Dispatch<KoraCaptureClicksManagerV1, (), D> for CaptureClicksState
where
    D: GlobalDispatch<KoraCaptureClicksManagerV1, CaptureClicksGlobalData>
        + Dispatch<KoraCaptureClicksManagerV1, ()>
        + Dispatch<KoraCaptureClicksV1, ImageCaptureSource>
        + CaptureClicksHandler
        + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        _resource: &KoraCaptureClicksManagerV1,
        request: kora_capture_clicks_manager_v1::Request,
        _data: &(),
        _dhandle: &DisplayHandle,
        data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            kora_capture_clicks_manager_v1::Request::Destroy => {}
            kora_capture_clicks_manager_v1::Request::GetClicks { id, source } => {
                // A source already gone reports nothing; the object still has to exist.
                let source = ImageCaptureSource::from_resource(&source).unwrap_or_default();
                let report = data_init.init(id, source);
                state.capture_clicks_state().reports.push(report);
            }
        }
    }
}

impl<D> Dispatch<KoraCaptureClicksV1, ImageCaptureSource, D> for CaptureClicksState
where
    D: Dispatch<KoraCaptureClicksV1, ImageCaptureSource> + CaptureClicksHandler + 'static,
{
    fn request(
        state: &mut D,
        _client: &Client,
        resource: &KoraCaptureClicksV1,
        request: kora_capture_clicks_v1::Request,
        _data: &ImageCaptureSource,
        _dhandle: &DisplayHandle,
        _data_init: &mut DataInit<'_, D>,
    ) {
        match request {
            kora_capture_clicks_v1::Request::Destroy => {
                state
                    .capture_clicks_state()
                    .reports
                    .retain(|report| report != resource);
            }
        }
    }
}

macro_rules! delegate_kora_capture_clicks {
    ($(@<$( $lt:tt $( : $clt:tt $(+ $dlt:tt )* )? ),+>)? $ty: ty) => {
        smithay::reexports::wayland_server::delegate_global_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::kora_capture_clicks::kora_capture_clicks_manager_v1::KoraCaptureClicksManagerV1: $crate::wayland::protocols::kora_capture_clicks::CaptureClicksGlobalData
        ] => $crate::wayland::protocols::kora_capture_clicks::CaptureClicksState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::kora_capture_clicks::kora_capture_clicks_manager_v1::KoraCaptureClicksManagerV1: ()
        ] => $crate::wayland::protocols::kora_capture_clicks::CaptureClicksState);
        smithay::reexports::wayland_server::delegate_dispatch!($(@< $( $lt $( : $clt $(+ $dlt )* )? ),+ >)? $ty: [
            $crate::wayland::protocols::kora_capture_clicks::kora_capture_clicks_v1::KoraCaptureClicksV1: smithay::wayland::image_capture_source::ImageCaptureSource
        ] => $crate::wayland::protocols::kora_capture_clicks::CaptureClicksState);
    };
}
pub(crate) use delegate_kora_capture_clicks;

#[cfg(test)]
mod tests {
    use super::*;

    fn area(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Global> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_press_inside_is_given_relative_to_the_source() {
        let second_output = area(1280, 0, 1707, 960);
        assert_eq!(
            press_in(second_output, Point::from((1300.5, 40.25))),
            Some(Point::from((20.5, 40.25)))
        );
    }

    #[test]
    fn a_press_outside_or_on_the_far_edge_is_not_reported() {
        let window = area(100, 100, 400, 300);
        assert_eq!(press_in(window, Point::from((99.9, 150.0))), None);
        assert_eq!(press_in(window, Point::from((500.0, 150.0))), None);
        assert_eq!(press_in(window, Point::from((150.0, 400.0))), None);
    }
}
