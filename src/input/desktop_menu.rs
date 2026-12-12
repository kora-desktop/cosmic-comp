//! The desktop's menu: a right press on the bare desktop, or Menu or Shift+F10 with nothing
//! focused, asks the panel to open it with one JSON line on the panel's socket.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use smithay::input::keyboard::ModifiersState;
use smithay::output::Output;
use smithay::utils::{Logical, Point};

use crate::utils::prelude::{Global, OutputExt, PointGlobalExt, PointLocalExt};

/// The panel's command socket, under `XDG_RUNTIME_DIR`.
const SOCKET: &str = "kora-panel.sock";
/// The right mouse button, as evdev numbers it.
pub const BTN_RIGHT: u32 = 0x111;
/// A panel that has stopped reading gives up the line after this long.
const WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Whether the keys pressed ask for the menu: Menu alone, or Shift+F10.
pub fn keys_ask(menu: bool, f10: bool, modifiers: &ModifiersState) -> bool {
    let others = modifiers.ctrl || modifiers.alt || modifiers.logo;
    !others && ((menu && !modifiers.shift) || (f10 && modifiers.shift))
}

/// The line the panel reads: where on `output` to open, in its logical pixels.
pub fn line(output: &str, at: Point<f64, Logical>, keyboard: bool) -> String {
    let mut line = serde_json::json!({
        "desktop_menu": { "output": output, "x": at.x, "y": at.y, "keyboard": keyboard }
    })
    .to_string();
    line.push('\n');
    line
}

/// Where on `output` to open for a pointer at `pointer`: under it when it is on that output,
/// else in the output's middle.
pub fn place(output: &Output, pointer: Point<f64, Global>) -> Point<f64, Logical> {
    let geometry = output.geometry().to_f64();
    if geometry.contains(pointer) {
        return pointer.to_local(output).as_logical();
    }
    Point::from((geometry.size.w / 2.0, geometry.size.h / 2.0))
}

/// Asks for the menu off the input path. Without a panel nothing happens.
pub fn request(output: &Output, at: Point<f64, Logical>, keyboard: bool) {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return;
    };
    let path = PathBuf::from(dir).join(SOCKET);
    let line = line(&output.name(), at, keyboard);
    let spawned = std::thread::Builder::new()
        .name("desktop-menu".into())
        .spawn(move || {
            if let Err(err) = send(&path, &line) {
                tracing::debug!(?err, "The panel did not take the desktop menu");
            }
        });
    if let Err(err) = spawned {
        tracing::debug!(?err, "No thread to ask for the desktop menu");
    }
}

fn send(path: &Path, line: &str) -> std::io::Result<()> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::os::unix::net::UnixListener;

    fn mods(shift: bool, ctrl: bool) -> ModifiersState {
        ModifiersState {
            shift,
            ctrl,
            ..ModifiersState::default()
        }
    }

    #[test]
    fn menu_alone_or_shift_f10_ask_for_the_menu() {
        assert!(keys_ask(true, false, &mods(false, false)));
        assert!(keys_ask(false, true, &mods(true, false)));
        assert!(
            !keys_ask(false, true, &mods(false, false)),
            "F10 alone is the app's"
        );
        assert!(!keys_ask(true, false, &mods(false, true)));
        assert!(!keys_ask(false, true, &mods(true, true)));
    }

    #[test]
    fn the_line_names_the_output_and_the_point() {
        let line = line("DP-1", Point::from((12.5, 40.0)), true);
        assert!(line.ends_with('\n') && !line.trim_end().contains('\n'));
        let sent: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "desktop_menu": { "output": "DP-1", "x": 12.5, "y": 40.0, "keyboard": true }
            })
        );
    }

    #[test]
    fn the_panel_reads_one_line_and_no_panel_is_quiet() {
        let dir = std::env::temp_dir().join(format!("desktop-menu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(SOCKET);
        let _ = std::fs::remove_file(&path);
        assert!(
            send(&path, "x\n").is_err(),
            "no panel: an error to drop, no wait"
        );

        let listener = UnixListener::bind(&path).unwrap();
        let sent = line("eDP-1", Point::from((1.0, 2.0)), false);
        send(&path, &sent).unwrap();
        let (stream, _) = listener.accept().unwrap();
        let mut read = String::new();
        BufReader::new(stream).read_line(&mut read).unwrap();
        assert_eq!(read, sent);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
