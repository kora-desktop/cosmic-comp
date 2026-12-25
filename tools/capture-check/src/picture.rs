//! `capture-check picture`: a window of one-pixel stripes, drawn at its display's scale, takes a
//! picture of itself.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    os::fd::AsFd,
};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_pointer::{self, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as SourceManager,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::{
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{self, WpFractionalScaleV1},
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::shell::client::{xdg_surface, xdg_toplevel::XdgToplevel, xdg_wm_base},
};

/// Odd, so that a scale of one and a half has to round.
const WINDOW: (u32, u32) = (321, 201);
const APP_ID: &str = "check.picture";

struct App {
    shm: WlShm,
    scale: f64,
    configured: bool,
    drawn: bool,
    toplevel: Option<ExtForeignToplevelHandleV1>,
    size: Option<(u32, u32)>,
    constrained: bool,
    taken: Option<bool>,
    /// The pointer on the window, in logical pixels.
    pointer: Option<(f64, f64)>,
}

impl App {
    /// A buffer of `size` and its file, filled with `pixels`.
    fn buffer(
        &self,
        qh: &QueueHandle<App>,
        (w, h): (u32, u32),
        pixels: &[u8],
        format: wl_shm::Format,
    ) -> (WlBuffer, File) {
        let dir = std::env::var("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR");
        let path = format!("{dir}/capture-check-picture-{}", std::process::id());
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("shm file");
        std::fs::remove_file(&path).expect("unlink shm file");
        file.write_all(pixels).expect("shm write");
        let (w, h) = (w as i32, h as i32);
        let pool = self.shm.create_pool(file.as_fd(), w * h * 4, qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, format, qh, ());
        pool.destroy();
        (buffer, file)
    }
}

/// Black and white columns, one pixel each: any resampling turns them grey.
fn stripes((w, h): (u32, u32)) -> Vec<u8> {
    let row = (0..w).flat_map(|x| if x % 2 == 0 { [0; 4] } else { [0xff; 4] });
    let row: Vec<u8> = row.collect();
    row.repeat(h as usize)
}

/// Prints `picture WxH, window WxH, N pixels differ`, and where the first of them is. With
/// `cursor` the pointer is in the picture, and its place on the window is printed as well.
/// With `stay` it prints `window WxH` and only stays open.
pub fn picture(cursor: bool, stay: bool) {
    let conn = Connection::connect_to_env().expect("no Wayland display");
    let (globals, mut queue) = registry_queue_init::<App>(&conn).expect("registry");
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 4..=6, ()).expect("compositor");
    let wm_base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 2..=6, ()).expect("xdg_wm_base");
    let viewporter: WpViewporter = globals.bind(&qh, 1..=1, ()).expect("viewporter");
    let scales: WpFractionalScaleManagerV1 = globals.bind(&qh, 1..=1, ()).expect("scales");
    let sources: SourceManager = globals.bind(&qh, 1..=1, ()).expect("window sources");
    let captures: ExtImageCopyCaptureManagerV1 = globals.bind(&qh, 1..=1, ()).expect("captures");
    let seat: WlSeat = globals.bind(&qh, 1..=7, ()).expect("seat");
    let _list: ExtForeignToplevelListV1 = globals.bind(&qh, 1..=1, ()).expect("window list");
    seat.get_pointer(&qh, ());

    let mut app = App {
        shm: globals.bind(&qh, 1..=1, ()).expect("wl_shm"),
        scale: 1.0,
        configured: false,
        drawn: false,
        toplevel: None,
        size: None,
        constrained: false,
        taken: None,
        pointer: None,
    };

    let surface = compositor.create_surface(&qh, ());
    let viewport = viewporter.get_viewport(&surface, &qh, ());
    let _scale = scales.get_fractional_scale(&surface, &qh, ());
    let window = wm_base.get_xdg_surface(&surface, &qh, ());
    let toplevel = window.get_toplevel(&qh, ());
    toplevel.set_app_id(APP_ID.into());
    toplevel.set_title(APP_ID.into());
    surface.commit();
    until(&mut queue, &mut app, |app| app.configured);

    let scaled = |side: u32| (f64::from(side) * app.scale).round() as u32;
    let pixels = (scaled(WINDOW.0), scaled(WINDOW.1));
    let drawn = stripes(pixels);
    let (buffer, _file) = app.buffer(&qh, pixels, &drawn, wl_shm::Format::Xrgb8888);
    viewport.set_destination(WINDOW.0 as i32, WINDOW.1 as i32);
    window.set_window_geometry(0, 0, WINDOW.0 as i32, WINDOW.1 as i32);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, pixels.0 as i32, pixels.1 as i32);
    surface.frame(&qh, ());
    surface.commit();
    until(&mut queue, &mut app, |app| {
        app.drawn && app.toplevel.is_some()
    });
    if stay {
        println!("window {}x{}", pixels.0, pixels.1);
        std::io::stdout().flush().ok();
        until(&mut queue, &mut app, |_| false);
    }
    if cursor {
        until(&mut queue, &mut app, |app| app.pointer.is_some());
    }

    let options = if cursor {
        Options::PaintCursors
    } else {
        Options::empty()
    };
    let source = sources.create_source(app.toplevel.as_ref().unwrap(), &qh, ());
    let session = captures.create_session(&source, options, &qh, ());
    until(&mut queue, &mut app, |app| app.constrained);
    let size = app.size.expect("the picture's size");
    let empty = vec![0; size.0 as usize * size.1 as usize * 4];
    let (buffer, mut file) = app.buffer(&qh, size, &empty, wl_shm::Format::Xbgr8888);
    let frame = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
    frame.capture();
    until(&mut queue, &mut app, |app| app.taken.is_some());
    assert_eq!(app.taken, Some(true), "the picture failed");

    let mut taken = Vec::new();
    file.seek(SeekFrom::Start(0)).expect("seek");
    file.read_to_end(&mut taken).expect("read the picture");
    let differing: Vec<(usize, usize)> = if size == pixels {
        (taken.chunks_exact(4).zip(drawn.chunks_exact(4)).enumerate())
            // Its colours are the same from both ends, so the order of the bytes does not matter.
            .filter(|(_, (a, b))| (0..3).any(|i| a[i].abs_diff(b[i]) > 2))
            .map(|(at, _)| (at % size.0 as usize, at / size.0 as usize))
            .collect()
    } else {
        Vec::new()
    };
    let count = differing.len();
    println!(
        "picture {}x{}, window {}x{}, {count} pixels differ",
        size.0, size.1, pixels.0, pixels.1
    );
    if let Some((x, y)) = app.pointer.filter(|_| cursor) {
        let left = differing.iter().map(|(x, _)| *x).min().unwrap_or_default();
        let top = differing.iter().map(|(_, y)| *y).min().unwrap_or_default();
        let at = (x * app.scale, y * app.scale);
        println!("cursor drawn {left},{top}, pointer {:.0},{:.0}", at.0, at.1);
    }
    std::io::stdout().flush().ok();
}

fn until(queue: &mut EventQueue<App>, app: &mut App, done: impl Fn(&App) -> bool) {
    while !done(app) {
        queue.blocking_dispatch(app).expect("dispatch");
    }
}

macro_rules! hears {
    ($proxy:ty, $data:ty, |$app:pat_param, $object:pat_param, $event:pat_param| $body:block) => {
        impl Dispatch<$proxy, $data> for App {
            fn event(
                $app: &mut Self,
                $object: &$proxy,
                $event: <$proxy as wayland_client::Proxy>::Event,
                _: &$data,
                _: &Connection,
                _: &QueueHandle<Self>,
            ) $body
        }
    };
}

hears!(WlRegistry, GlobalListContents, |_, _, _event| {
    let _: wl_registry::Event = _event;
});
hears!(xdg_wm_base::XdgWmBase, (), |_, base, event| {
    if let xdg_wm_base::Event::Ping { serial } = event {
        base.pong(serial);
    }
});
hears!(xdg_surface::XdgSurface, (), |app, window, event| {
    if let xdg_surface::Event::Configure { serial } = event {
        window.ack_configure(serial);
        app.configured = true;
    }
});
hears!(WpFractionalScaleV1, (), |app, _, event| {
    if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
        app.scale = f64::from(scale) / 120.0;
    }
});
hears!(WlCallback, (), |app, _, event| {
    app.drawn |= matches!(event, wl_callback::Event::Done { .. });
});
hears!(WlPointer, (), |app, _, event| {
    if let wl_pointer::Event::Enter {
        surface_x,
        surface_y,
        ..
    }
    | wl_pointer::Event::Motion {
        surface_x,
        surface_y,
        ..
    } = event
    {
        app.pointer = Some((surface_x, surface_y));
    }
});
hears!(ExtForeignToplevelHandleV1, (), |app, handle, event| {
    if let ext_foreign_toplevel_handle_v1::Event::AppId { app_id } = event
        && app_id == APP_ID
    {
        app.toplevel = Some(handle.clone());
    }
});
hears!(ExtImageCopyCaptureSessionV1, (), |app, _, event| {
    match event {
        ext_image_copy_capture_session_v1::Event::BufferSize { width, height } => {
            app.size = Some((width, height));
        }
        ext_image_copy_capture_session_v1::Event::Done => app.constrained = true,
        _ => {}
    }
});
hears!(ExtImageCopyCaptureFrameV1, (), |app, _, event| {
    match event {
        ext_image_copy_capture_frame_v1::Event::Ready => app.taken = Some(true),
        ext_image_copy_capture_frame_v1::Event::Failed { reason } => {
            let _: WEnum<_> = reason;
            app.taken = Some(false);
        }
        _ => {}
    }
});

impl Dispatch<ExtForeignToplevelListV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(App, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlBuffer);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlSeat);
delegate_noop!(App: ignore XdgToplevel);
delegate_noop!(App: WpViewporter);
delegate_noop!(App: WpViewport);
delegate_noop!(App: WpFractionalScaleManagerV1);
delegate_noop!(App: SourceManager);
delegate_noop!(App: ExtImageCaptureSourceV1);
delegate_noop!(App: ExtImageCopyCaptureManagerV1);
