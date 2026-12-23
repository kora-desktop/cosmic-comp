//! Files and folders a workspace holds, reached from outside it. A program in there can put a
//! link in their place that leads to what it may not reach itself.

use std::{
    io,
    path::{Path, PathBuf},
};

/// Whether `real`, where `path` led, still lies in the home of the workspace `path` names,
/// one of `homes`. A path in no workspace is the person's own.
fn stays(homes: &Path, path: &Path, real: &Path) -> io::Result<()> {
    let id = path
        .strip_prefix(homes)
        .ok()
        .and_then(|rel| rel.iter().next());
    let Some(id) = id else { return Ok(()) };
    if real.starts_with(homes.join(id).canonicalize()?) {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "a link leads out of the workspace",
    ))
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

/// Makes the folder `dir`, refused when a link leads it out of its workspace.
pub fn make_dir(dir: &Path) -> io::Result<()> {
    make_dir_in(&homes(dir), dir)
}

fn make_dir_in(homes: &Path, dir: &Path) -> io::Result<()> {
    if let Some(there) = dir.ancestors().find(|at| at.exists()) {
        stays(homes, there, &there.canonicalize()?)?;
    }
    std::fs::create_dir_all(dir)?;
    stays(homes, dir, &dir.canonicalize()?)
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
        make_dir_in(&homes, &homes.join("a/new/deeper")).unwrap();
        assert!(homes.join("a/new/deeper").is_dir());
        for led in ["a/out", "a/out/new"] {
            let refused = make_dir_in(&homes, &homes.join(led)).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied, "{led}");
        }
        assert!(!root.join("own/new").exists());
        make_dir_in(&homes, &root.join("own/mine")).unwrap();
        let _ = std::fs::remove_dir_all(root);
    }
}
