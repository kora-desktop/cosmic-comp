// SPDX-License-Identifier: GPL-3.0-only

//! Files the person hands an app by dropping or pasting them. Before the app reads the file
//! list, the workspace registry hears which files went from which program to which app, so the
//! app's folder gate lets those files through without asking about the whole folder.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::mpsc;
use std::time::Duration;

use smithay::reexports::{rustix, wayland_server::Client};
use tracing::debug;

use crate::state::ClientState;

/// The types a file list travels as.
const FILE_LISTS: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];

/// The longest a file list may be; past it, the app gets the list and the gate asks.
const MOST: usize = 1 << 20;

/// How long the app's read waits on the registry before it gets the list anyway.
const WAIT: Duration = Duration::from_secs(2);

/// The program the files come from and the app they go to, by pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ends {
    pub from: u32,
    pub to: u32,
}

/// Whether `mime` carries a file list.
pub fn is_file_list(mime: &str) -> bool {
    FILE_LISTS.contains(&mime)
}

/// A client's pid, when workspaces run.
pub fn pid_of(client: &Client) -> Option<u32> {
    if !crate::dbus::workspaces::enabled() {
        return None;
    }
    client.get_data::<ClientState>().and_then(|state| state.pid)
}

/// The ends of a hand-over from `from` to `to`: only an app the registry boxed has a gate.
pub fn ends(from: Option<u32>, to: &Client) -> Option<Ends> {
    if !crate::display_grants::boxed(to) {
        return None;
    }
    Some(Ends {
        from: from?,
        to: pid_of(to)?,
    })
}

/// The files in a file list `mime` carries.
pub fn uris(mime: &str, bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines().map(str::trim);
    // The first line says whether the files are copied or cut.
    if mime == "x-special/gnome-copied-files" {
        lines.next();
    }
    lines
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Give `fd` what `send` has the source write for `mime`, once the registry heard of its files.
pub fn relay(ends: Ends, mime: &str, fd: OwnedFd, send: impl FnOnce(OwnedFd)) {
    let Ok((read, write)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return;
    };
    send(write);
    let mime = mime.to_string();
    let spawned = std::thread::Builder::new()
        .name("handed-files".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = std::fs::File::from(read)
                .take(MOST as u64 + 1)
                .read_to_end(&mut bytes);
            hand_over(ends, &mime, bytes, fd);
        });
    if let Err(err) = spawned {
        debug!(?err, "could not relay a file list");
    }
}

/// Give `fd` the file list `bytes`, once the registry heard of its files.
pub fn serve(ends: Ends, mime: &str, bytes: Vec<u8>, fd: OwnedFd) {
    let mime = mime.to_string();
    let spawned = std::thread::Builder::new()
        .name("handed-files".into())
        .spawn(move || hand_over(ends, &mime, bytes, fd));
    if let Err(err) = spawned {
        debug!(?err, "could not serve a file list");
    }
}

fn hand_over(ends: Ends, mime: &str, bytes: Vec<u8>, fd: OwnedFd) {
    let uris = uris(mime, &bytes);
    if bytes.len() <= MOST && !uris.is_empty() {
        let (told, heard) = mpsc::channel();
        let asked = std::thread::Builder::new()
            .name("handed-files-tell".into())
            .spawn(move || {
                let _ = told.send(futures_executor::block_on(tell(ends, &uris)));
            });
        match asked.map(|_| heard.recv_timeout(WAIT)) {
            Ok(Ok(Ok(kept))) => debug!(kept, "the registry kept the files handed over"),
            Ok(Ok(Err(err))) => debug!(%err, "the registry did not hear of the files handed over"),
            _ => debug!("the registry did not answer in time; the gate may ask"),
        }
    }
    if let Err(err) = std::fs::File::from(fd).write_all(&bytes) {
        debug!(?err, "could not hand an app its file list");
    }
}

async fn tell(ends: Ends, uris: &[String]) -> zbus::Result<u32> {
    let pidfd = |pid: u32| -> zbus::Result<OwnedFd> {
        let pid = rustix::process::Pid::from_raw(pid as i32)
            .ok_or_else(|| zbus::Error::Failure("no such process".into()))?;
        rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty())
            .map_err(|err| zbus::Error::Failure(err.to_string()))
    };
    let (from, to) = (pidfd(ends.from)?, pidfd(ends.to)?);
    let conn = zbus::Connection::session().await?;
    kora_workspaces_client::display::hand_files(&conn, from.as_fd(), to.as_fd(), uris).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_list_names_its_files_and_skips_comments() {
        let list = b"# from Files\r\nfile:///home/me/a.pdf\r\n\r\nfile:///home/me/b%20c.png\n";
        assert_eq!(
            uris("text/uri-list", list),
            ["file:///home/me/a.pdf", "file:///home/me/b%20c.png"]
        );
    }

    #[test]
    fn a_copied_files_list_starts_with_what_to_do() {
        let list = b"copy\nfile:///home/me/a.pdf";
        assert_eq!(
            uris("x-special/gnome-copied-files", list),
            ["file:///home/me/a.pdf"]
        );
    }

    #[test]
    fn only_file_lists_are_handed_over() {
        assert!(is_file_list("text/uri-list"));
        assert!(is_file_list("x-special/gnome-copied-files"));
        assert!(!is_file_list("text/plain"));
        assert!(!is_file_list("image/png"));
    }

    /// The app gets the list only after the registry heard of it, so its first open does not ask.
    #[test]
    fn the_app_gets_the_list_whole_after_the_relay() {
        let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        let list = b"file:///home/me/a.pdf\n".to_vec();
        let ends = Ends {
            from: u32::MAX,
            to: u32::MAX,
        };
        let sent = list.clone();
        relay(ends, "text/uri-list", write, move |source| {
            std::fs::File::from(source).write_all(&sent).unwrap();
        });
        let mut got = Vec::new();
        std::fs::File::from(read).read_to_end(&mut got).unwrap();
        assert_eq!(got, list);
    }
}
