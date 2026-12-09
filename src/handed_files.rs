// SPDX-License-Identifier: GPL-3.0-only

//! Files the person hands an app by dropping or pasting them. The workspace registry hears
//! which files went from which program to which app before the app can open them, so the
//! app's folder gate lets those files through without asking about the whole folder.
//!
//! Both ends are named by what the compositor holds for a client since it connected: its
//! workspace and app, or the machine. A drop is handed over from the list its source offers,
//! whatever the target read while the drag hovered. A read of a copied list is handed over
//! only when it is a paste: see [`is_paste`].

use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

pub use kora_workspaces_client::display::{Handed, Hander};
use smithay::reexports::{rustix, wayland_server::Client};
use tracing::debug;

use crate::{display_grants::Subject, state::ClientState};

pub const PASTE_FOLLOWS_KEY_WITHIN: Duration = Duration::from_secs(1);

/// The types a file list travels as, the one asked for at a drop first.
const FILE_LISTS: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];

/// The longest file list handed over. A longer one reaches the app whole, and the gate asks.
const MOST: usize = 1 << 20;

/// How long a read of the list waits on the registry before the app gets the list anyway.
const WAIT: Duration = Duration::from_secs(2);

/// How long a drop is held back for the registry when the target read the list while the drag
/// hovered: such an app does not read again, and opens the files as the drop arrives.
pub const DROP_HOLD: Duration = Duration::from_millis(150);

/// The program the files come from, and the boxed app they go to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ends {
    pub from: Hander,
    pub workspace: String,
    pub app: String,
}

/// Whether `mime` carries a file list.
pub fn is_file_list(mime: &str) -> bool {
    FILE_LISTS.contains(&mime)
}

/// The type to ask a source that offers `mimes` for its file list as.
pub fn file_list_of(mimes: &[String]) -> Option<&'static str> {
    FILE_LISTS
        .into_iter()
        .find(|list| mimes.iter().any(|mime| mime == list))
}

/// Who `client` is when it hands files over, when workspaces run.
pub fn hander_of(client: &Client) -> Option<Hander> {
    if !crate::dbus::workspaces::enabled() {
        return None;
    }
    let state = client.get_data::<ClientState>()?;
    hander(
        state.on_machine,
        state.workspace.as_deref(),
        state.security_context.as_ref().map(Subject::of),
        state.launched_app.as_deref(),
    )
}

/// Who a client is from what its socket said at connect: whether its cgroup was read and names
/// no workspace, its workspace, its tag (`Some(None)` for one the registry did not write) and
/// the app its launch names. `None` for a client nobody can name: it is not the machine.
fn hander(
    on_machine: bool,
    workspace: Option<&str>,
    tag: Option<Option<Subject>>,
    launched: Option<&str>,
) -> Option<Hander> {
    let app = |workspace: &str, app: &str| Hander::App {
        workspace: workspace.to_string(),
        app: app.to_string(),
    };
    match (workspace, tag) {
        (None, None) => on_machine.then_some(Hander::Machine),
        (Some(workspace), None) => Some(app(workspace, launched?)),
        (Some(workspace), Some(Some(Subject::App(id)))) => Some(app(workspace, &id)),
        _ => None,
    }
}

/// The client whose list a drag carries: the one that offers it, when the press that began
/// the drag landed on a window of its own. A list offered over another client's press is
/// nobody's.
pub fn drag_writer<C: PartialEq>(offered: Option<C>, pressed: Option<C>) -> Option<C> {
    offered.filter(|offered| pressed.as_ref() == Some(offered))
}

/// The ends of a hand-over from `from` to `to`: only an app the registry boxed has a gate.
pub fn ends(from: Option<&Hander>, to: &Client) -> Option<Ends> {
    let state = to.get_data::<ClientState>()?;
    let Some(Subject::App(app)) = state.security_context.as_ref().and_then(Subject::of) else {
        return None;
    };
    Some(Ends {
        from: from?.clone(),
        workspace: state.workspace.clone()?,
        app,
    })
}

/// One side of a clipboard read: a connection, and the process and app behind it when known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Party<C> {
    pub client: C,
    pub process: Option<(u32, String, String)>,
}

impl Party<smithay::reexports::wayland_server::backend::ClientId> {
    pub fn of(client: &Client) -> Self {
        let process = client.get_data::<ClientState>().and_then(|state| {
            let Subject::App(app) = state.security_context.as_ref().and_then(Subject::of)? else {
                return None;
            };
            Some((state.pid?, state.workspace.clone()?, app))
        });
        Party {
            client: client.id(),
            process,
        }
    }
}

/// Whether a read of the copied file list is the person pasting into the focused app: the
/// app with the keyboard reads it, on its window's connection or another of the same process
/// (a toolkit's data control), just after a key press went to its own window. A copy alone
/// hands nothing over: a read with no key press, or by anyone else, is not a paste.
pub fn is_paste<C: PartialEq>(
    reader: Option<&Party<C>>,
    focused: &Party<C>,
    key: Option<(&C, Duration)>,
) -> bool {
    let own = reader.is_some_and(|reader| {
        reader.client == focused.client
            || (reader.process.is_some() && reader.process == focused.process)
    });
    own && key
        .is_some_and(|(pressed, ago)| *pressed == focused.client && ago <= PASTE_FOLLOWS_KEY_WITHIN)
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

/// The files of the list `bytes` to hand over: none of a list past [`MOST`], whose cut end
/// could name another file.
fn listed(mime: &str, bytes: &[u8]) -> Option<Vec<String>> {
    let uris = (bytes.len() <= MOST).then(|| uris(mime, bytes))?;
    (!uris.is_empty()).then_some(uris)
}

/// Read `pipe` to its end, keeping one byte past [`MOST`] at most.
fn read_capped(pipe: OwnedFd) -> Vec<u8> {
    let mut pipe = std::fs::File::from(pipe);
    let mut bytes = Vec::new();
    let _ = (&mut pipe).take(MOST as u64 + 1).read_to_end(&mut bytes);
    // The source writes the rest to nobody rather than into a closed pipe.
    let _ = std::io::copy(&mut pipe, &mut std::io::sink());
    bytes
}

/// A drag's file list, from the drag's start to after its drop.
#[derive(Debug, Default)]
pub struct Dragged {
    stage: Mutex<Stage>,
    heard: Condvar,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Stage {
    #[default]
    Hovering,
    /// The target read the list while the drag hovered.
    Peeked,
    /// Dropped: the registry is hearing of the list.
    Telling,
    Told,
}

impl Dragged {
    /// The target read the list. Whether the registry is still hearing of it.
    fn read(&self) -> bool {
        let mut stage = self.stage.lock().unwrap();
        if *stage == Stage::Hovering {
            *stage = Stage::Peeked;
        }
        *stage == Stage::Telling
    }

    /// The drop landed. Whether the target read the list before it.
    fn drop_landed(&self) -> bool {
        std::mem::replace(&mut *self.stage.lock().unwrap(), Stage::Telling) == Stage::Peeked
    }

    fn told(&self) {
        *self.stage.lock().unwrap() = Stage::Told;
        self.heard.notify_all();
    }

    /// Wait until the registry heard of a dropped list, `most` at the longest.
    pub fn wait(&self, most: Duration) {
        let stage = self.stage.lock().unwrap();
        let _ = self
            .heard
            .wait_timeout_while(stage, most, |stage| *stage == Stage::Telling);
    }
}

/// A drop landed on the app at `ends`: ask the source for its list through `fetch` and have
/// `tell` hand its files over, whatever the target read earlier. Whether the target read the
/// list before the drop, so it will open the files without reading again.
pub fn at_drop(
    ends: Ends,
    mime: &'static str,
    dragged: &Arc<Dragged>,
    fetch: impl FnOnce(OwnedFd),
    tell: impl FnOnce(&Ends, Vec<String>, Handed) + Send + 'static,
) -> bool {
    let Ok((read, write)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return false;
    };
    let peeked = dragged.drop_landed();
    fetch(write);
    let hearing = dragged.clone();
    let spawned = std::thread::Builder::new()
        .name("handed-files".into())
        .spawn(move || {
            if let Some(uris) = listed(mime, &read_capped(read)) {
                tell(&ends, uris, Handed::Dropped);
            }
            hearing.told();
        });
    if let Err(err) = spawned {
        debug!(?err, "could not hand a dropped file list over");
        dragged.told();
    }
    peeked
}

/// The target of `dragged` reads a file list: `send` has the source write it. A read made
/// while the registry hears of the dropped list reaches the app only afterwards, whole.
pub fn read(dragged: &Arc<Dragged>, fd: OwnedFd, send: impl FnOnce(OwnedFd)) {
    if !dragged.read() {
        return send(fd);
    }
    let Ok((read, write)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC) else {
        return send(fd);
    };
    send(write);
    let dragged = dragged.clone();
    let spawned = std::thread::Builder::new()
        .name("handed-files".into())
        .spawn(move || {
            dragged.wait(WAIT);
            let (mut read, mut fd) = (std::fs::File::from(read), std::fs::File::from(fd));
            if let Err(err) = std::io::copy(&mut read, &mut fd) {
                debug!(?err, "could not pass an app its file list");
            }
        });
    if let Err(err) = spawned {
        debug!(?err, "could not relay a file list");
    }
}

/// Give `fd` the pasted file list `bytes`, once the registry heard of its files.
pub fn serve(ends: Ends, mime: &str, bytes: Vec<u8>, fd: OwnedFd) {
    let mime = mime.to_string();
    let spawned = std::thread::Builder::new()
        .name("handed-files".into())
        .spawn(move || {
            if let Some(uris) = listed(&mime, &bytes) {
                tell_registry(&ends, uris, Handed::Pasted);
            }
            if let Err(err) = std::fs::File::from(fd).write_all(&bytes) {
                debug!(?err, "could not hand an app its file list");
            }
        });
    if let Err(err) = spawned {
        debug!(?err, "could not serve a file list");
    }
}

/// Tell the registry of the files handed over, and wait for it [`WAIT`] at the longest.
pub fn tell_registry(ends: &Ends, uris: Vec<String>, how: Handed) {
    let (told, heard) = mpsc::channel();
    let ends = ends.clone();
    let asked = std::thread::Builder::new()
        .name("handed-files-tell".into())
        .spawn(move || {
            let _ = told.send(futures_executor::block_on(tell(&ends, &uris, how)));
        });
    match asked.map(|_| heard.recv_timeout(WAIT)) {
        Ok(Ok(Ok(count))) => debug!(count, ?how, "the registry heard of the files handed over"),
        Ok(Ok(Err(err))) => debug!(%err, "the registry did not take the files handed over"),
        _ => debug!("the registry did not answer in time; the gate may ask"),
    }
}

async fn tell(ends: &Ends, uris: &[String], how: Handed) -> zbus::Result<u32> {
    let conn = zbus::Connection::session().await?;
    kora_workspaces_client::display::hand_files(
        &conn,
        &ends.from,
        &ends.workspace,
        &ends.app,
        uris,
        how,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slate() -> Ends {
        Ends {
            from: Hander::Machine,
            workspace: "work".into(),
            app: "slate".into(),
        }
    }

    /// A source that writes `list` to whoever asks, as an app does: from its own thread.
    fn source(list: Vec<u8>) -> impl FnOnce(OwnedFd) {
        move |pipe| {
            std::thread::spawn(move || {
                let _ = std::fs::File::from(pipe).write_all(&list);
            });
        }
    }

    fn read_all(dragged: &Arc<Dragged>, list: &[u8]) -> Vec<u8> {
        let (ours, theirs) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
        read(dragged, theirs, source(list.to_vec()));
        let mut got = Vec::new();
        std::fs::File::from(ours).read_to_end(&mut got).unwrap();
        got
    }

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
        let offered = ["text/plain".to_string(), "text/uri-list".to_string()];
        assert_eq!(file_list_of(&offered), Some("text/uri-list"));
        assert_eq!(file_list_of(&offered[..1]), None);
    }

    /// The pressed app's reach must not be lent to a list another client wrote.
    #[test]
    fn a_list_offered_over_another_clients_press_is_nobodys() {
        let (files, boxed) = (1, 2);
        assert_eq!(drag_writer(Some(files), Some(files)), Some(files));
        assert_eq!(drag_writer(Some(boxed), Some(files)), None);
        assert_eq!(drag_writer(Some(boxed), None), None);
        assert_eq!(drag_writer(None, Some(files)), None);
    }

    /// Each end is what the socket said at connect, and a client nobody can name is not the
    /// machine.
    #[test]
    fn a_client_is_named_by_its_socket_or_not_at_all() {
        let app = |workspace: &str, app: &str| {
            Some(Hander::App {
                workspace: workspace.into(),
                app: app.into(),
            })
        };
        let tagged = |id: &str| Some(Some(Subject::App(id.into())));
        assert_eq!(hander(true, None, None, None), Some(Hander::Machine));
        // Its cgroup could not be read.
        assert_eq!(hander(false, None, None, None), None);
        assert_eq!(hander(false, None, None, Some("slate")), None);
        // A boxed app is the one its socket is tagged for, whatever its launch says.
        assert_eq!(
            hander(false, Some("work"), tagged("slate"), Some("other")),
            app("work", "slate")
        );
        assert_eq!(
            hander(false, Some("work"), None, Some("files")),
            app("work", "files")
        );
        assert_eq!(hander(false, Some("work"), None, None), None);
        // Another sandbox's socket, an agent's, and a tag with no workspace.
        assert_eq!(hander(false, Some("work"), Some(None), Some("files")), None);
        let agent = Some(Some(Subject::Agent("kora".into())));
        assert_eq!(hander(false, Some("work"), agent, None), None);
        assert_eq!(hander(true, None, tagged("slate"), None), None);
    }

    /// A copy alone opens nothing: the focused app must read the list just after a key press
    /// in its own window.
    #[test]
    fn a_read_is_a_paste_only_after_a_key_press_in_the_focused_app() {
        let party = |client: u8, process: Option<u32>| Party {
            client,
            process: process.map(|pid| (pid, "work".to_string(), "chat".to_string())),
        };
        let focused = party(1, Some(40));
        let just = Duration::from_millis(20);
        assert!(is_paste(Some(&focused), &focused, Some((&1, just))));
        // Clicked only, or focused only: no key press.
        assert!(!is_paste(Some(&focused), &focused, None));
        // A key press long ago, or in another app's window.
        let late = PASTE_FOLLOWS_KEY_WITHIN + Duration::from_millis(1);
        assert!(!is_paste(Some(&focused), &focused, Some((&1, late))));
        assert!(!is_paste(Some(&focused), &focused, Some((&2, just))));
        // Another client reading through an offer it kept, or one that is gone.
        let other = party(2, Some(41));
        assert!(!is_paste(Some(&other), &focused, Some((&1, just))));
        assert!(!is_paste(None, &focused, Some((&1, just))));
    }

    /// Some apps read the clipboard through data control, on a second connection of theirs.
    #[test]
    fn a_paste_read_through_data_control_is_the_focused_apps_own() {
        let party = |client: u8, pid: Option<u32>, app: &str| Party {
            client,
            process: pid.map(|pid| (pid, "work".to_string(), app.to_string())),
        };
        let just = Some((&1, Duration::from_millis(20)));
        let chat = party(1, Some(40), "chat");
        assert!(is_paste(Some(&party(2, Some(40), "chat")), &chat, just));
        // A clipboard manager, another app, and two clients nobody can name.
        assert!(!is_paste(Some(&party(2, Some(41), "chat")), &chat, just));
        assert!(!is_paste(Some(&party(2, Some(40), "clips")), &chat, just));
        assert!(!is_paste(
            Some(&party(2, None, "")),
            &party(1, None, ""),
            just
        ));
    }

    /// Some toolkits read every offered type as the drag enters and not again at the drop: the
    /// drop is handed over from what the source offers, not from what was read.
    #[test]
    fn a_list_read_before_the_drop_is_handed_over_at_the_drop() {
        let list = b"file:///home/me/a.pdf\n";
        let dragged = Arc::new(Dragged::default());
        assert_eq!(read_all(&dragged, list), list, "the peek");
        let (told, heard) = mpsc::channel();
        let peeked = at_drop(
            slate(),
            "text/uri-list",
            &dragged,
            source(list.to_vec()),
            move |ends, uris, how| told.send((ends.clone(), uris, how)).unwrap(),
        );
        assert!(peeked, "the drop is held for the registry");
        assert_eq!(
            heard.recv_timeout(WAIT).unwrap(),
            (
                slate(),
                vec!["file:///home/me/a.pdf".to_string()],
                Handed::Dropped
            )
        );
        dragged.wait(WAIT);
        assert_eq!(read_all(&dragged, list), list, "a read after the drop");
    }

    /// An app that reads the list at the drop gets it only once the registry heard, so its
    /// first open does not ask.
    #[test]
    fn a_read_at_the_drop_waits_for_the_registry() {
        let list = b"file:///home/me/a.pdf\n";
        let dragged = Arc::new(Dragged::default());
        let heard = Arc::new(Mutex::new(false));
        let hearing = heard.clone();
        let peeked = at_drop(
            slate(),
            "text/uri-list",
            &dragged,
            source(list.to_vec()),
            move |_, _, _| {
                std::thread::sleep(Duration::from_millis(100));
                *hearing.lock().unwrap() = true;
            },
        );
        assert!(!peeked);
        assert_eq!(read_all(&dragged, list), list);
        assert!(
            *heard.lock().unwrap(),
            "the list came before the registry heard"
        );
    }

    /// A list past the cap is not handed over, and reaches the app as its source wrote it.
    #[test]
    fn a_list_past_the_cap_reaches_the_app_whole_and_is_not_handed_over() {
        let name = b"file:///home/me/Downloads/a-long-enough-name.pdf\n";
        let list: Vec<u8> = name.iter().copied().cycle().take(2 * MOST + 7).collect();
        let dragged = Arc::new(Dragged::default());
        let (told, heard) = mpsc::channel();
        at_drop(
            slate(),
            "text/uri-list",
            &dragged,
            source(list.clone()),
            move |_, uris, _| told.send(uris).unwrap(),
        );
        let got = read_all(&dragged, &list);
        assert_eq!(got.len(), list.len());
        assert!(got == list, "the list arrived changed");
        dragged.wait(WAIT);
        assert!(heard.try_recv().is_err(), "a cut list was handed over");
    }
}
