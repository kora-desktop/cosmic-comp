// SPDX-License-Identifier: GPL-3.0-only

//! Kora's answer to a question asked from a game, the one notification drawn over a game.
//! It is told apart by who made it, not only by its namespace, which any app can copy.

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use smithay::{
    desktop::LayerSurface, reexports::wayland_server::Resource, utils::user_data::UserDataMap,
};

use crate::state::ClientState;

/// The namespace the notification daemon gives the reply banner, and nothing else.
pub const NAMESPACE: &str = "kora-notifications-game-reply";

/// Set on a layer surface made by the session's notification daemon with [`NAMESPACE`].
struct GameReplyBanner;

/// Who asked for a layer surface, as far as the banner's check goes.
#[derive(Debug, Clone, Copy, Default)]
struct Maker {
    /// Its executable is the session's notification daemon.
    daemon: bool,
    /// It runs inside a Kora workspace.
    in_workspace: bool,
    /// It connected through a sandbox's security context.
    sandboxed: bool,
}

/// Only the daemon itself, on the machine plane and outside any sandbox, may put up the
/// banner: a workspace could otherwise run the same binary against a bus of its own.
fn is_banner(namespace: &str, maker: Maker) -> bool {
    namespace == NAMESPACE && maker.daemon && !maker.in_workspace && !maker.sandboxed
}

/// Marks `layer` if it is the reply banner. Checked once: a namespace never changes.
pub fn mark(layer: &LayerSurface, namespace: &str) {
    if namespace != NAMESPACE {
        return;
    }
    let client = layer.wl_surface().client();
    let state = client.as_ref().and_then(|c| c.get_data::<ClientState>());
    let maker = state.map_or(Maker::default(), |state| Maker {
        daemon: state.pid.is_some_and(is_daemon),
        in_workspace: state.workspace.is_some(),
        sandboxed: !state.not_sandboxed(),
    });
    if is_banner(namespace, maker) {
        set_banner(layer.user_data());
    } else {
        tracing::warn!(
            ?maker,
            "a layer surface claimed the game reply banner's namespace"
        );
    }
}

/// Whether `layer` is the notification daemon's reply banner.
pub fn is_game_reply(layer: &LayerSurface) -> bool {
    has_banner(layer.user_data())
}

/// Threadsafe: each output renders on its own thread, which would not see a thread-local mark.
fn set_banner(data: &UserDataMap) {
    data.insert_if_missing_threadsafe(|| GameReplyBanner);
}

fn has_banner(data: &UserDataMap) -> bool {
    data.get::<GameReplyBanner>().is_some()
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
    fn the_daemons_reply_banner_is_the_banner() {
        assert!(is_banner(NAMESPACE, DAEMON));
    }

    /// Any app may name its surface after the banner; only the daemon's counts.
    #[test]
    fn a_look_alike_from_another_client_is_not() {
        assert!(!is_banner(NAMESPACE, Maker::default()));
        let in_workspace = Maker {
            in_workspace: true,
            ..DAEMON
        };
        assert!(
            !is_banner(NAMESPACE, in_workspace),
            "the daemon's binary run in a workspace"
        );
        let sandboxed = Maker {
            sandboxed: true,
            ..DAEMON
        };
        assert!(
            !is_banner(NAMESPACE, sandboxed),
            "the daemon's binary run in a sandbox"
        );
    }

    /// The daemon's other surfaces, its routine banners included, stay what they were.
    #[test]
    fn the_daemons_other_surfaces_are_not() {
        for namespace in ["kora-notifications", "kora-notifications-toast", "osd", ""] {
            assert!(!is_banner(namespace, DAEMON), "{namespace}");
        }
    }

    /// Marked on the event loop, read by an output's render thread.
    #[test]
    fn the_mark_is_seen_from_a_render_thread() {
        let data = UserDataMap::new();
        set_banner(&data);
        assert!(has_banner(&data));
        std::thread::scope(|scope| {
            let seen = scope.spawn(|| has_banner(&data)).join().unwrap();
            assert!(seen, "an output's render thread sees the banner");
        });
    }

    #[test]
    fn a_wrapped_daemon_runs_its_libexec_binary() {
        let dir = std::env::temp_dir().join(format!("game-reply-{}", std::process::id()));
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
