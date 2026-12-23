//! Files and folders a workspace holds, reached from outside it. A program in there can put a
//! link in their place that leads to what it may not reach itself.

use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
};

use rustix::{
    fs::{AtFlags, Mode, OFlags, ResolveFlags},
    io::Errno,
};

const FOLDER: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// A folder, open. What is made and named in it stays there, wherever its path leads later.
#[derive(Debug)]
pub struct Folder(OwnedFd);

impl Folder {
    /// Opens the folder at `path`, made if missing. Refused when a link leads it out of its
    /// workspace.
    pub fn make(path: &Path) -> io::Result<Self> {
        Self::make_in(&homes(path), path)
    }

    /// A path in no workspace, one of `homes`, is the person's own.
    fn make_in(homes: &Path, path: &Path) -> io::Result<Self> {
        let mut parts = path.strip_prefix(homes).unwrap_or(Path::new("")).iter();
        let home = parts.next().map_or(path.to_path_buf(), |id| homes.join(id));
        std::fs::create_dir_all(&home)?;
        let home = rustix::fs::open(&home, FOLDER, Mode::empty())?;
        let mut folder = home.try_clone()?;
        let mut way = PathBuf::new();
        for part in parts {
            match rustix::fs::mkdirat(&folder, part, Mode::from_raw_mode(0o777)) {
                Ok(()) | Err(Errno::EXIST) => way.push(part),
                Err(err) => return Err(err.into()),
            }
            let held = ResolveFlags::BENEATH | ResolveFlags::NO_MAGICLINKS;
            folder = match rustix::fs::openat2(&home, &way, FOLDER, Mode::empty(), held) {
                Err(Errno::XDEV) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "a link leads out of the workspace",
                    ));
                }
                opened => opened?,
            };
        }
        Ok(Self(folder))
    }

    /// Whether `name` is in here, a link that leads nowhere included.
    pub fn has(&self, name: impl AsRef<OsStr>) -> bool {
        rustix::fs::statat(&self.0, name.as_ref(), AtFlags::SYMLINK_NOFOLLOW).is_ok()
    }

    /// The new file `name`, open for writing.
    pub fn create(&self, name: impl AsRef<OsStr>) -> io::Result<File> {
        let new = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = Mode::from_raw_mode(0o666);
        Ok(rustix::fs::openat(&self.0, name.as_ref(), new, mode)?.into())
    }

    /// Moves `name` to `to` as `new_name`, copied when they are on different disks.
    pub fn move_to(&self, name: &OsStr, to: &Self, new_name: &str) -> io::Result<()> {
        match rustix::fs::renameat(&self.0, name, &to.0, new_name) {
            Err(Errno::XDEV) => {}
            moved => return Ok(moved?),
        }
        let read = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut from: File = rustix::fs::openat(&self.0, name, read, Mode::empty())?.into();
        let mut kept = to.create(new_name)?;
        io::copy(&mut from, &mut kept)?;
        kept.set_permissions(from.metadata()?.permissions())?;
        Ok(rustix::fs::unlinkat(&self.0, name, AtFlags::empty())?)
    }
}

#[cfg(not(test))]
fn homes(_path: &Path) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    home.unwrap_or_default().join("Workspaces")
}

/// Tests keep workspaces in a scratch folder, not under `HOME`.
#[cfg(test)]
fn homes(path: &Path) -> PathBuf {
    let homes = path.ancestors().find(|at| at.ends_with("Workspaces"));
    homes.unwrap_or(Path::new("/nowhere")).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A workspace `a` with a file, a link to it and links out, beside a file of the person's.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("cosmic-comp-held-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let homes = root.join("Workspaces");
        std::fs::create_dir_all(homes.join("a/docs")).unwrap();
        std::fs::create_dir_all(root.join("own")).unwrap();
        std::fs::write(homes.join("a/docs/plan"), "plan").unwrap();
        std::fs::write(root.join("own/secret"), "secret").unwrap();
        symlink("docs/plan", homes.join("a/near")).unwrap();
        symlink(root.join("own/secret"), homes.join("a/away")).unwrap();
        symlink(root.join("own"), homes.join("a/out")).unwrap();
        (root, homes)
    }

    #[test]
    fn a_folder_is_made_only_inside_its_workspace() {
        let (root, homes) = scratch("make");
        Folder::make_in(&homes, &homes.join("a/new/deeper")).unwrap();
        assert!(homes.join("a/new/deeper").is_dir());
        for led in ["a/out", "a/out/new"] {
            let refused = Folder::make_in(&homes, &homes.join(led)).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{led}");
        }
        assert!(!root.join("own/new").exists());
        Folder::make_in(&homes, &root.join("own/mine")).unwrap();
        assert!(root.join("own/mine").is_dir());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_open_folder_is_not_led_away_later() {
        let (root, homes) = scratch("swap");
        let folder = Folder::make_in(&homes, &homes.join("a/docs")).unwrap();
        std::fs::rename(homes.join("a/docs"), homes.join("a/moved")).unwrap();
        symlink(root.join("own"), homes.join("a/docs")).unwrap();
        folder.create("made").unwrap();
        folder
            .move_to(OsStr::new("plan"), &folder, "named")
            .unwrap();
        assert!(homes.join("a/moved/made").is_file());
        assert!(homes.join("a/moved/named").is_file());
        assert_eq!(std::fs::read_dir(root.join("own")).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
