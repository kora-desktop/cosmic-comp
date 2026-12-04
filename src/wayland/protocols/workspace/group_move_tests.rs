use super::*;
use smithay::reexports::{
    wayland_protocols::ext::workspace::v1::server::{
        ext_workspace_group_handle_v1, ext_workspace_manager_v1,
    },
    wayland_server::{Display, backend::ClientData},
};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::Arc,
    time::Duration,
};

struct Model {
    workspaces: WorkspaceState<Self>,
}

delegate_workspace!(Model);

impl WorkspaceHandler for Model {
    fn workspace_state(&self) -> &WorkspaceState<Self> {
        &self.workspaces
    }
    fn workspace_state_mut(&mut self) -> &mut WorkspaceState<Self> {
        &mut self.workspaces
    }
    fn commit_requests(&mut self, _: &DisplayHandle, _: Vec<Request>) {}
}

struct Peer;
impl ClientData for Peer {}

const MANAGER: u32 = 3;

fn word(value: u32) -> Vec<u8> {
    value.to_ne_bytes().to_vec()
}

fn string(text: &str) -> Vec<u8> {
    let mut bytes = word(text.len() as u32 + 1);
    bytes.extend(text.as_bytes());
    bytes.push(0);
    bytes.resize(bytes.len().next_multiple_of(4), 0);
    bytes
}

/// A client on a private socket that binds ext_workspace_manager_v1 and reads raw events.
struct World {
    display: Display<Model>,
    model: Model,
    socket: UnixStream,
}

impl World {
    fn new() -> Self {
        let display = Display::<Model>::new().unwrap();
        let mut dh = display.handle();
        let model = Model {
            workspaces: WorkspaceState::new(&dh, |_| true),
        };
        let (server, socket) = UnixStream::pair().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        dh.insert_client(server, Arc::new(Peer)).unwrap();
        World {
            display,
            model,
            socket,
        }
    }

    fn send(&mut self, object: u32, opcode: u16, args: &[u8]) {
        let mut message = word(object);
        message.extend(word(((8 + args.len() as u32) << 16) | u32::from(opcode)));
        message.extend(args);
        self.socket.write_all(&message).unwrap();
    }

    /// Every event the compositor sent since the last call, as (object, opcode, arguments).
    fn roundtrip(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
        self.display.dispatch_clients(&mut self.model).unwrap();
        self.display.flush_clients().unwrap();
        let mut events = Vec::new();
        let mut header = [0; 8];
        while self.socket.read_exact(&mut header).is_ok() {
            let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
            let size_and_opcode = u32::from_ne_bytes(header[4..].try_into().unwrap());
            let mut args = vec![0; (size_and_opcode >> 16) as usize - 8];
            self.socket.read_exact(&mut args).unwrap();
            events.push((object, size_and_opcode as u16, args));
        }
        events
    }

    fn bind_manager(&mut self) -> Vec<(u32, u16, Vec<u8>)> {
        // wl_display.get_registry(2), then wl_registry.bind(name, interface, 1, MANAGER).
        self.send(1, 1, &word(2));
        let interface = "ext_workspace_manager_v1";
        let name = self
            .roundtrip()
            .iter()
            .find(|(object, opcode, args)| {
                *object == 2 && *opcode == 0 && args[4..].starts_with(&string(interface))
            })
            .map(|(_, _, args)| u32::from_ne_bytes(args[..4].try_into().unwrap()))
            .unwrap();
        let mut args = word(name);
        args.extend(string(interface));
        args.extend(word(1));
        args.extend(word(MANAGER));
        self.send(2, 0, &args);
        self.roundtrip()
    }
}

/// Two desktops trading groups leave each group's count as it was: the move alone must
/// still end in `done`, or a client keeps showing each desktop on its old output.
#[test]
fn desktops_trading_groups_end_in_done() {
    let mut world = World::new();
    let (groups, desktops) = {
        let mut update = world.model.workspaces.update();
        let groups = [
            update.create_workspace_group(),
            update.create_workspace_group(),
        ];
        let desktops = groups.map(|group| {
            update
                .create_workspace(
                    &group,
                    zcosmic_workspace_handle_v2::TilingState::FloatingOnly,
                    None,
                )
                .unwrap()
        });
        (groups, desktops)
    };
    let bound = world.bind_manager();
    // The group objects, in the order the compositor announced them.
    let group_ids: Vec<u32> = bound
        .iter()
        .filter(|(object, opcode, _)| {
            *object == MANAGER && *opcode == ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE
        })
        .map(|(_, _, args)| u32::from_ne_bytes(args[..4].try_into().unwrap()))
        .collect();
    assert_eq!(group_ids.len(), 2);

    {
        let mut update = world.model.workspaces.update();
        update.move_workspace_to_group(groups[1], desktops[0]);
        update.move_workspace_to_group(groups[0], desktops[1]);
    }
    let events = world.roundtrip();
    let entered: Vec<u32> = events
        .iter()
        .filter(|(_, opcode, _)| {
            *opcode == ext_workspace_group_handle_v1::EVT_WORKSPACE_ENTER_OPCODE
        })
        .map(|(object, _, _)| *object)
        .filter(|object| group_ids.contains(object))
        .collect();
    assert_eq!(entered.len(), 2, "each desktop enters its new group");
    let last_enter = events
        .iter()
        .rposition(|(object, opcode, _)| {
            group_ids.contains(object)
                && *opcode == ext_workspace_group_handle_v1::EVT_WORKSPACE_ENTER_OPCODE
        })
        .unwrap();
    assert!(
        events[last_enter..].iter().any(|(object, opcode, _)| {
            *object == MANAGER && *opcode == ext_workspace_manager_v1::EVT_DONE_OPCODE
        }),
        "a done commits the move"
    );
}
