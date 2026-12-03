// SPDX-License-Identifier: GPL-3.0-only

//! The session notification daemon's surfaces, which draw over a game as anywhere else.
//! They are told apart by who made them: any app can copy a namespace.

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use smithay::{
    desktop::LayerSurface, reexports::wayland_server::Resource, utils::user_data::UserDataMap,
};

use crate::state::ClientState;

/// Set on a layer surface made by the session's notification daemon.
struct DaemonSurface;

/// Who asked for a layer surface, as far as the daemon's check goes.
#[derive(Debug, Clone, Copy, Default)]
struct Maker {
    /// Its executable is the session's notification daemon.
    daemon: bool,
    /// It runs inside a Kora workspace.
    in_workspace: bool,
    /// It connected through a sandbox's security context.
    sandboxed: bool,
}

/// Only the daemon itself, on the machine plane and outside any sandbox, counts: a workspace
/// could otherwise run the same binary against a bus of its own.
fn is_daemons(maker: Maker) -> bool {
    maker.daemon && !maker.in_workspace && !maker.sandboxed
}

/// Marks `layer` if the notification daemon made it. Checked once, when the surface is made.
pub fn mark(layer: &LayerSurface) {
    let client = layer.wl_surface().client();
    let Some(state) = client.as_ref().and_then(|c| c.get_data::<ClientState>()) else {
        return;
    };
    let mut maker = Maker {
        daemon: false,
        in_workspace: state.workspace.is_some(),
        sandboxed: !state.not_sandboxed(),
    };
    // Reading the executable only for a client that could pass.
    if maker.in_workspace || maker.sandboxed {
        return;
    }
    maker.daemon = state.pid.is_some_and(is_daemon);
    if is_daemons(maker) {
        set_mark(layer.user_data());
    }
}

/// Whether the session's notification daemon made `layer`.
pub fn is_notification_banner(layer: &LayerSurface) -> bool {
    has_mark(layer.user_data())
}

/// Threadsafe: each output renders on its own thread, which would not see a thread-local mark.
fn set_mark(data: &UserDataMap) {
    data.insert_if_missing_threadsafe(|| DaemonSurface);
}

fn has_mark(data: &UserDataMap) -> bool {
    data.get::<DaemonSurface>().is_some()
}

/// Whether `pid` runs the session's notification daemon (`SESSION_NOTIFICATIONS`), matched
/// by device and inode as the game-mode callers are, so a look-alike path does not pass.
fn is_daemon(pid: u32) -> bool {
    let Some(name) = std::env::var("SESSION_NOTIFICATIONS")
        .ok()
        .filter(|name| !name.is_empty() && !name.contains('/'))
    else {
        return false;
    };
    let Ok(exe) = std::fs::metadata(format!("/proc/{pid}/exe")) else {
        return false;
    };
    crate::utils::process::which(&name)
        .into_iter()
        .flat_map(|path| daemon_binaries(&path, &name))
        .filter_map(|path| std::fs::metadata(path).ok())
        .any(|daemon| daemon.dev() == exe.dev() && daemon.ino() == exe.ino())
}

/// The files `path`, found for `name` on `PATH`, may run as: itself, or the binary it
/// wraps when it is a wrapper script that keeps the program's name in `libexec/<name>/bin`.
fn daemon_binaries(path: &Path, name: &str) -> Vec<PathBuf> {
    let mut binaries = vec![path.to_path_buf()];
    if let Some(package) = std::fs::canonicalize(path)
        .ok()
        .and_then(|real| Some(real.parent()?.parent()?.to_path_buf()))
    {
        binaries.push(package.join("libexec").join(name).join("bin").join(name));
    }
    binaries
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAEMON: Maker = Maker {
        daemon: true,
        in_workspace: false,
        sandboxed: false,
    };

    #[test]
    fn the_daemons_surfaces_count() {
        assert!(is_daemons(DAEMON));
    }

    /// Any app may name its surface after the daemon's; only the daemon's own count.
    #[test]
    fn a_look_alike_from_another_client_does_not() {
        assert!(!is_daemons(Maker::default()), "another app");
        let in_workspace = Maker {
            in_workspace: true,
            ..DAEMON
        };
        assert!(
            !is_daemons(in_workspace),
            "the daemon's binary run in a workspace"
        );
        let sandboxed = Maker {
            sandboxed: true,
            ..DAEMON
        };
        assert!(
            !is_daemons(sandboxed),
            "the daemon's binary run in a sandbox"
        );
    }

    /// Marked on the event loop, read by an output's render thread.
    #[test]
    fn the_mark_is_seen_from_a_render_thread() {
        let data = UserDataMap::new();
        set_mark(&data);
        assert!(has_mark(&data));
        std::thread::scope(|scope| {
            let seen = scope.spawn(|| has_mark(&data)).join().unwrap();
            assert!(seen, "an output's render thread sees the mark");
        });
    }

    #[test]
    fn a_wrapped_daemon_runs_its_libexec_binary() {
        let dir = std::env::temp_dir().join(format!("notification-banners-{}", std::process::id()));
        let bin = dir.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let wrapper = bin.join("notifier");
        std::fs::write(&wrapper, "#!/bin/sh\n").unwrap();
        let found = daemon_binaries(&wrapper, "notifier");
        let real = std::fs::canonicalize(&dir).unwrap();
        assert_eq!(
            found,
            [wrapper.clone(), real.join("libexec/notifier/bin/notifier")]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
