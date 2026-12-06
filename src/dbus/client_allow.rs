// SPDX-License-Identifier: GPL-3.0-only

//! The programs allowed to drive game mode, as files to compare a caller's
//! executable with.
//!
//! The list is read on every call, and an entry can name a program instead of one
//! file. A package update replaces the file a unit runs while the compositor stays
//! up, so an entry that pins the old file would refuse the updated program until
//! the next sign-in.

use std::{
    fs::Metadata,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Where the running system's programs are linked, whatever store path they have.
const SYSTEM_BIN_DIR: &str = "/run/current-system/sw/bin";

const STORE: &str = "/nix/store/";

/// Whether `meta` is a program only root could have put there: a user's copy of
/// the binary, in any directory on `PATH`, is not.
pub fn root_owned(meta: &Metadata) -> bool {
    meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0
}

/// `name` when it is a bare program name rather than a path.
fn bare_name(entry: &str) -> Option<&str> {
    (!entry.is_empty() && !entry.contains('/') && entry != "." && entry != "..").then_some(entry)
}

/// The program a `/nix/store/<package>/bin/<program>` path belongs to.
///
/// A store path changes with every build of the package, so the entry stands for
/// the program, not for that build.
fn store_program(entry: &str) -> Option<&str> {
    let mut parts = entry.strip_prefix(STORE)?.split('/');
    let (package, bin, program) = (parts.next()?, parts.next()?, parts.next()?);
    (parts.next().is_none() && !package.is_empty() && bin == "bin" && bare_name(program).is_some())
        .then_some(program)
}

/// Every file named `name` in `dirs` that `trusted` accepts.
pub fn programs_in(
    dirs: &[PathBuf],
    name: &str,
    trusted: impl Fn(&Metadata) -> bool,
) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        let candidate = dir.join(name);
        // `metadata` follows links: what counts is the file a link leads to now.
        if !found.contains(&candidate)
            && std::fs::metadata(&candidate).is_ok_and(|meta| trusted(&meta))
        {
            found.push(candidate);
        }
    }
    found
}

/// The directories to look for a system program in: `PATH`, then the running
/// system's own.
fn system_dirs() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .chain(std::iter::once(PathBuf::from(SYSTEM_BIN_DIR)))
        .collect()
}

/// The files `entry` stands for. A path stands for itself; a bare name, or a
/// store path, also for the root-owned program of that name in `dirs`.
pub fn expand_entry(
    entry: &str,
    dirs: &[PathBuf],
    trusted: impl Fn(&Metadata) -> bool,
) -> Vec<PathBuf> {
    match (bare_name(entry), store_program(entry)) {
        (Some(name), _) => programs_in(dirs, name, trusted),
        (None, Some(name)) => {
            let mut files = vec![PathBuf::from(entry)];
            files.extend(programs_in(dirs, name, trusted));
            files
        }
        (None, None) => vec![Path::new(entry).to_path_buf()],
    }
}

/// [`expand_entry`] for the running system.
pub fn expand_system_entry(entry: &str) -> Vec<PathBuf> {
    expand_entry(entry, &system_dirs(), root_owned)
}

/// Whether `caller` is the same file as one of `allowed`.
///
/// Compared by (device, inode), not by path: a path can be pointed at an
/// impostor by a link or a mount, a file's identity cannot.
pub fn same_file_as_any(caller: &Metadata, allowed: &[PathBuf]) -> bool {
    allowed.iter().any(|path| {
        std::fs::metadata(path)
            .is_ok_and(|file| file.dev() == caller.dev() && file.ino() == caller.ino())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A scratch directory, unique to the test.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "cosmic-comp-client-allow-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self, rel: &str) -> PathBuf {
            self.0.join(rel)
        }

        fn dir(&self, rel: &str) -> PathBuf {
            let dir = self.path(rel);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// A copy of this test binary: a program a process can run as.
        fn program(&self, rel: &str) -> PathBuf {
            let path = self.path(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::copy(std::env::current_exe().unwrap(), &path).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Stands in for "owned by root", which a test cannot have: what a store file is.
    fn read_only(meta: &Metadata) -> bool {
        meta.mode() & 0o222 == 0
    }

    fn anyone(_: &Metadata) -> bool {
        true
    }

    #[test]
    fn a_name_is_not_a_path() {
        assert_eq!(bare_name("kora-stream-hostd"), Some("kora-stream-hostd"));
        for entry in ["", ".", "..", "bin/x", "/usr/bin/x"] {
            assert_eq!(bare_name(entry), None, "{entry}");
        }
    }

    #[test]
    fn a_store_path_names_its_program() {
        assert_eq!(
            store_program("/nix/store/abc123-kora-stream-hostd-1.2.0/bin/kora-stream-hostd"),
            Some("kora-stream-hostd")
        );
        for entry in [
            "/nix/store/abc123-x/libexec/x",
            "/nix/store/abc123-x/bin/sub/x",
            "/nix/store/abc123-x/bin",
            "/nix/store//bin/x",
            "/usr/bin/x",
            "/home/me/nix/store/abc-x/bin/x",
        ] {
            assert_eq!(store_program(entry), None, "{entry}");
        }
    }

    /// The update: the system's link moves to the new build while the compositor
    /// runs. The old build is refused, the new one passes, with no restart.
    #[test]
    fn the_allowed_program_follows_an_update() {
        let scratch = Scratch::new("update");
        let old = scratch.program("store/old/bin/hostd");
        let new = scratch.program("store/new/bin/hostd");
        let sw = scratch.dir("sw/bin");
        let link = sw.join("hostd");
        symlink(&old, &link).unwrap();

        // The compositor's list holds the old build's store path, from sign-in.
        let entry = format!("{STORE}aaaa-hostd/bin/hostd");
        let dirs = [sw.clone()];
        let allowed = || expand_entry(&entry, &dirs, anyone);

        // The hostd running now was started from the new build.
        let running = std::fs::metadata(&new).unwrap();
        assert!(!same_file_as_any(&running, &allowed()), "before the update");
        let previous = std::fs::metadata(&old).unwrap();
        assert!(same_file_as_any(&previous, &allowed()));

        std::fs::remove_file(&link).unwrap();
        symlink(&new, &link).unwrap();
        assert!(same_file_as_any(&running, &allowed()), "after the update");
        assert!(!same_file_as_any(&previous, &allowed()));
    }

    /// A copy is another file, wherever it is put, and a user's file in a
    /// directory ahead of the system's is not a candidate at all.
    #[test]
    fn a_copy_of_the_program_is_refused() {
        let scratch = Scratch::new("copy");
        let real = scratch.program("store/real/bin/hostd");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o555)).unwrap();
        let sw = scratch.dir("sw/bin");
        symlink(&real, sw.join("hostd")).unwrap();
        let mine = scratch.dir("home/bin");
        let copy = scratch.program("home/bin/hostd");
        let renamed = scratch.program("home/bin/other");

        let dirs = [mine, sw];
        let copied = std::fs::metadata(&copy).unwrap();
        let moved = std::fs::metadata(&renamed).unwrap();
        let program = std::fs::metadata(&real).unwrap();

        // Any file named like the program counts: the copy is listed, the
        // renamed one never is, since only the name is looked up.
        let allowed = expand_entry("hostd", &dirs, anyone);
        assert!(same_file_as_any(&program, &allowed));
        assert!(!same_file_as_any(&moved, &allowed));

        // The compositor lists only what root owns. A test cannot make such
        // a file, so a read-only one stands in: the copy is not listed.
        let allowed = expand_entry("hostd", &dirs, read_only);
        assert!(same_file_as_any(&program, &allowed));
        assert!(!same_file_as_any(&copied, &allowed));
        assert!(!same_file_as_any(&moved, &allowed));
    }

    #[test]
    fn only_root_owned_files_nobody_else_writes_count() {
        let scratch = Scratch::new("owner");
        let file = scratch.program("p");
        let mode = |bits| std::fs::set_permissions(&file, std::fs::Permissions::from_mode(bits));
        let meta = || std::fs::metadata(&file).unwrap();
        // Whoever runs the test, a file someone else can write is not trusted.
        mode(0o775).unwrap();
        assert!(!root_owned(&meta()));
        mode(0o757).unwrap();
        assert!(!root_owned(&meta()));
        // Read-only, it is trusted exactly when root owns it.
        mode(0o555).unwrap();
        assert_eq!(root_owned(&meta()), meta().uid() == 0);
        assert!(!root_owned(&std::fs::metadata(scratch.dir("d")).unwrap()));
    }

    /// A path that is not a store path keeps its meaning: itself, whatever
    /// else is installed under its name.
    #[test]
    fn a_plain_path_stands_for_itself() {
        let scratch = Scratch::new("plain");
        let sw = scratch.dir("sw/bin");
        symlink(scratch.program("store/x/bin/hostd"), sw.join("hostd")).unwrap();
        let dev = scratch.path("dev/hostd");
        assert_eq!(
            expand_entry(dev.to_str().unwrap(), &[sw], anyone),
            vec![dev]
        );
    }
}
