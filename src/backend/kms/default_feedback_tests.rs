// SPDX-License-Identifier: GPL-3.0-only

//! A real client reads the default dma-buf feedback over a socket pair and
//! records the order its tranches arrive in.

use std::{os::unix::net::UnixStream, sync::Arc};

use smithay::{
    backend::allocator::{Format, Fourcc, Modifier, dmabuf::Dmabuf, format::FormatSet},
    reexports::wayland_server::{
        Display,
        backend::{ClientData, ClientId, DisconnectReason},
        protocol::wl_buffer::WlBuffer,
    },
    wayland::{
        buffer::BufferHandler,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
    },
};
use wayland_client::{Connection, EventQueue, QueueHandle, protocol::wl_registry::WlRegistry};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    zwp_linux_dmabuf_feedback_v1::{self as c_feedback, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use super::default_dmabuf_feedback;

const IGPU: libc::dev_t = 0xe280;
const DGPU: libc::dev_t = 0xe281;

struct Server {
    dmabuf: DmabufState,
}
impl BufferHandler for Server {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}
impl DmabufHandler for Server {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf
    }
    fn dmabuf_imported(&mut self, _: &DmabufGlobal, _: Dmabuf, _: ImportNotifier) {}
}
smithay::delegate_dispatch2!(Server);

struct ClientState;
impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

#[derive(Default)]
struct Client {
    dmabuf: Option<ZwpLinuxDmabufV1>,
    /// Version to bind the dma-buf global at.
    version: u32,
    main_device: Option<libc::dev_t>,
    /// Target device of each tranche, in the order they arrived.
    tranches: Vec<libc::dev_t>,
    pending: Option<libc::dev_t>,
    done: bool,
}

fn dev_t(bytes: &[u8]) -> libc::dev_t {
    libc::dev_t::from_ne_bytes(bytes.try_into().unwrap())
}

impl wayland_client::Dispatch<WlRegistry, ()> for Client {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wayland_client::protocol::wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_registry::Event::Global {
            name, interface, ..
        } = event
            && interface == "zwp_linux_dmabuf_v1"
        {
            state.dmabuf = Some(registry.bind(name, state.version, qh, ()));
        }
    }
}
impl wayland_client::Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Client {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: c_feedback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            c_feedback::Event::MainDevice { device } => state.main_device = Some(dev_t(&device)),
            c_feedback::Event::TrancheTargetDevice { device } => {
                state.pending = Some(dev_t(&device))
            }
            c_feedback::Event::TrancheDone => state.tranches.extend(state.pending.take()),
            c_feedback::Event::Done => state.done = true,
            _ => {}
        }
    }
}
wayland_client::delegate_noop!(Client: ignore ZwpLinuxDmabufV1);
wayland_client::delegate_noop!(Client: ignore ZwpLinuxBufferParamsV1);

fn formats(modifiers: &[Modifier]) -> FormatSet {
    modifiers
        .iter()
        .map(|&modifier| Format {
            code: Fourcc::Argb8888,
            modifier,
        })
        .collect()
}

/// Feedback as a client receives it: (main device, tranche targets in order).
fn received(
    version: u32,
    others: Vec<(libc::dev_t, FormatSet)>,
) -> (Option<libc::dev_t>, Vec<libc::dev_t>) {
    let mut display = Display::<Server>::new().unwrap();
    let dh = display.handle();
    let mut server = Server {
        dmabuf: DmabufState::new(),
    };
    // Both GPUs share LINEAR; only the primary has its tiled modifier.
    let primary = formats(&[Modifier::Linear, Modifier::from(0x0200_0000_0000_0001)]);
    let feedback = default_dmabuf_feedback(IGPU, primary, others);
    server
        .dmabuf
        .create_global_with_default_feedback::<Server>(&dh, &feedback);

    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_nonblocking(true).unwrap();
    dh.clone()
        .insert_client(theirs, Arc::new(ClientState))
        .unwrap();
    let conn = Connection::from_socket(ours).unwrap();
    let mut queue: EventQueue<Client> = conn.new_event_queue();
    conn.display().get_registry(&queue.handle(), ());
    let mut client = Client {
        version,
        ..Client::default()
    };
    for _ in 0..10 {
        if let Some(dmabuf) = client.dmabuf.take() {
            dmabuf.get_default_feedback(&queue.handle(), ());
        }
        let _ = conn.flush();
        display.dispatch_clients(&mut server).unwrap();
        display.flush_clients().unwrap();
        if let Some(guard) = queue.prepare_read() {
            let _ = guard.read();
        }
        queue.dispatch_pending(&mut client).unwrap();
        if client.done {
            break;
        }
    }
    assert!(client.done, "no feedback done event");
    (client.main_device, client.tranches)
}

#[test]
fn the_primary_gpus_tranche_comes_before_a_second_gpus() {
    let (_, tranches) = received(6, vec![(DGPU, formats(&[Modifier::Linear]))]);
    assert_eq!(tranches.first(), Some(&IGPU), "tranches: {tranches:x?}");
    let dgpu = tranches
        .iter()
        .position(|&d| d == DGPU)
        .expect("no dGPU tranche");
    assert!(dgpu > 0);
}

#[test]
fn one_gpu_still_gets_its_tranche() {
    let (_, tranches) = received(6, Vec::new());
    assert!(!tranches.is_empty());
    assert!(
        tranches.iter().all(|&d| d == IGPU),
        "tranches: {tranches:x?}"
    );
}

#[test]
fn an_older_client_only_gets_the_primary_gpus_tranche() {
    let (main, tranches) = received(5, vec![(DGPU, formats(&[Modifier::Linear]))]);
    assert_eq!(main, Some(IGPU));
    assert!(
        !tranches.is_empty() && tranches.iter().all(|&d| d == IGPU),
        "tranches: {tranches:x?}"
    );
}
