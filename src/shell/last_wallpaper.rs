// SPDX-License-Identifier: GPL-3.0-only

//! Where the wallpaper of the workspace on screen was last read from, so that the
//! next session has it even if the registry is slow to start.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use super::ground::Pixels;

#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Seen {
    workspace: String,
    size: Pixels,
    path: PathBuf,
}

/// Kept in the state folder of whoever is signed in.
pub fn list() -> Option<PathBuf> {
    xdg::BaseDirectories::new()
        .place_state_file("cosmic-comp/wallpapers.ron")
        .ok()
}

/// Replaces what `list` says. Each call comes from a thread of its own, so an older
/// `turn` may arrive after a newer one.
pub fn note(
    list: &Path,
    turn: u64,
    workspace: &str,
    files: &[(Pixels, Arc<File>)],
) -> io::Result<()> {
    static LATEST: Mutex<u64> = Mutex::new(0);
    let mut latest = LATEST.lock().unwrap_or_else(PoisonError::into_inner);
    if turn <= *latest {
        return Ok(());
    }
    *latest = turn;
    let seen: Vec<Seen> = (files.iter())
        .filter_map(|(size, file)| {
            let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
            Some(Seen {
                workspace: workspace.to_string(),
                size: *size,
                path,
            })
        })
        .collect();
    let new = list.with_extension("new");
    std::fs::write(&new, ron::to_string(&seen).map_err(io::Error::other)?)?;
    std::fs::rename(new, list)
}

/// The screens `list` has a wallpaper for.
pub fn sizes(list: &Path) -> Vec<Pixels> {
    let text = std::fs::read_to_string(list).unwrap_or_default();
    let seen: Vec<Seen> = ron::from_str(&text).unwrap_or_default();
    seen.into_iter().map(|seen| seen.size).collect()
}

/// The workspace that was on screen last and its wallpaper for a screen of `size`,
/// unless that was changed since: its file is gone then.
pub fn recall(list: &Path, size: Pixels) -> Option<(String, File)> {
    let seen: Vec<Seen> = ron::from_str(&std::fs::read_to_string(list).ok()?).ok()?;
    let last = seen.into_iter().find(|seen| seen.size == size)?;
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(last.path)
        .ok()?;
    file.metadata()
        .ok()?
        .is_file()
        .then_some((last.workspace, file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::ground::whole;

    #[test]
    fn the_last_wallpaper_is_found_again_without_a_registry() {
        let dir = std::env::temp_dir().join(format!("last-wallpaper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let list = dir.join("wallpapers.ron");
        let picture = |name: &str, value: u8| {
            let path = dir.join(name);
            std::fs::write(&path, [value; 8 * 4 * 4]).unwrap();
            Arc::new(File::open(path).unwrap())
        };
        assert!(recall(&list, (8, 4)).is_none(), "the first session of all");
        assert!(sizes(&list).is_empty());

        let (home, work) = (picture("home", 1), picture("work", 2));
        note(&list, 2, "work", &[((8, 4), work)]).unwrap();
        note(&list, 1, "home", &[((8, 4), home)]).unwrap();
        let (workspace, file) = recall(&list, (8, 4)).unwrap();
        assert_eq!(workspace, "work", "the older one came last");
        assert_eq!(sizes(&list), [(8, 4)]);
        assert_eq!(whole(&file, (8, 4)).unwrap(), [2; 8 * 4 * 4]);
        assert!(recall(&list, (4, 8)).is_none(), "another screen");

        std::fs::remove_file(dir.join("work")).unwrap();
        assert!(recall(&list, (8, 4)).is_none(), "changed since");
        std::os::unix::fs::symlink(dir.join("home"), dir.join("work")).unwrap();
        assert!(recall(&list, (8, 4)).is_none(), "not the file it was");
        std::fs::write(&list, "[(").unwrap();
        assert!(recall(&list, (8, 4)).is_none(), "cut short");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
