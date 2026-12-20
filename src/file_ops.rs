//! Making, renaming and deleting files from the FILES panel.
//!
//! - What's typed is a name in the folder it's typed in, or a path below
//!   it such as `drafts/notes.md`, checked by [`parse`] before anything is
//!   touched: it can't go up out of that folder or into `.git`. Folders it
//!   names that aren't there yet are made.
//! - Nothing that exists is ever replaced. A new file or folder is made
//!   only if its name is free, and a rename fails rather than overwrite,
//!   in one step where the system can ([`crate::copy::rename_new`]). A
//!   rename that changes only case works on disks that ignore case, as
//!   macOS's and Windows' do by default.
//! - Delete moves to the Trash (the Recycle Bin on Windows) through the
//!   `trash` crate, so it can be undone there.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};

use crate::copy::Failure;

/// What the system calls the place deleted files go.
pub const TRASH: &str = if cfg!(windows) {
    "Recycle Bin"
} else {
    "Trash"
};

/// A name typed in the file tree, as a path below the folder it's typed
/// in: `a/b.md` makes `a` there too, but `..` can't leave it.
pub fn parse(typed: &str) -> Result<PathBuf, &'static str> {
    let mut path = PathBuf::new();
    for component in Path::new(typed.trim()).components() {
        match component {
            Component::Normal(name) if crate::paths::reserved(name) => {
                return Err("That name is reserved.");
            }
            Component::Normal(name) => path.push(name),
            Component::CurDir => {}
            Component::ParentDir => return Err("A name can't go up a folder with `..`."),
            Component::RootDir | Component::Prefix(_) => {
                return Err("A name can't start with `/`.");
            }
        }
    }
    if path.as_os_str().is_empty() {
        return Err("Type a name.");
    }
    Ok(path)
}

/// Makes an empty file at `path` in `root`, and the folders above it that
/// aren't there.
pub fn create_file(root: &Path, path: &Path) -> Result<()> {
    let target = crate::paths::worktree_entry(root, path)?;
    make_parents(&target)?;
    fs::File::create_new(&target).map_err(|error| made(error, path))?;
    Ok(())
}

/// Makes a folder at `path` in `root`, and the folders above it.
pub fn create_folder(root: &Path, path: &Path) -> Result<()> {
    let target = crate::paths::worktree_entry(root, path)?;
    make_parents(&target)?;
    fs::create_dir(target).map_err(|error| made(error, path))
}

/// Renames `from` to `to`, both in `root`, making the folders `to` needs.
pub fn rename(root: &Path, from: &Path, to: &Path) -> Result<()> {
    if from == to {
        return Ok(());
    }
    if to.starts_with(from) {
        bail!("A folder can't go inside itself.");
    }
    let full_from = crate::paths::worktree_entry(root, from)?;
    let full_to = crate::paths::worktree_entry(root, to)?;
    if full_from == full_to || full_to.starts_with(&full_from) {
        bail!("Choose a different destination.");
    }
    fs::symlink_metadata(&full_from)
        .with_context(|| format!("{} isn't there anymore", show(from)))?;
    make_parents(&full_to)?;
    let renamed = if case_only_rename(&full_from, &full_to) {
        // Only the case changes, so to the disk the name is taken, by
        // this very file.
        fs::rename(&full_from, &full_to).map_err(Failure::Io)
    } else {
        crate::copy::rename_new(&full_from, &full_to)
    };
    match renamed {
        Ok(()) => Ok(()),
        Err(Failure::Taken) => bail!("{} already exists.", show(to)),
        Err(Failure::Io(error)) => {
            Err(error).with_context(|| format!("couldn't rename {}", show(from)))
        }
    }
}

/// Moves `path` in `root` to the Trash.
pub fn trash(root: &Path, path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        bail!("The worktree's own folder isn't deleted from here.");
    }
    to_trash(&crate::paths::worktree_entry(root, path)?)
        .with_context(|| format!("couldn't move {} to the {TRASH}", show(path)))
}

/// Only a genuinely missing file needs no backup. A directory could
/// contain untracked or ignored files that Git would recursively remove.
pub fn discard_entry(root: &Path, path: &Path) -> Result<Option<fs::Metadata>> {
    let full = crate::paths::worktree_entry(root, path)?;
    match fs::symlink_metadata(full) {
        Ok(info) if info.is_file() || info.is_symlink() => Ok(Some(info)),
        Ok(_) => bail!(
            "{} is not a regular file or link. Move it aside before discarding.",
            show(path)
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("couldn't inspect {}", show(path))),
    }
}

/// Puts a copy of the file `path` in `root` in the Trash, leaving it where
/// it is: what a discard is about to overwrite, so it can be got back.
pub fn trash_copy(root: &Path, path: &Path) -> Result<()> {
    let Some(info) = discard_entry(root, path)? else {
        return Ok(());
    };
    let full = crate::paths::worktree_entry(root, path)?;
    let name = full.file_name().context("a file has a name")?;
    // Beside the worktree's Git folder, on the same disk, so the Trash
    // takes it without copying it again, and where Git never sees it.
    let staging = crate::git::private_staging(root, crate::git::Staging::Copy)
        .with_context(|| format!("couldn't copy {} for the {TRASH}", show(path)))?;
    let copy = staging.path().join(name);
    if info.is_symlink() {
        copy_link(&full, &copy)?;
    } else {
        // A clone on APFS and Btrfs: instant, and no extra space.
        fs::copy(&full, &copy)
            .with_context(|| format!("couldn't copy {} for the {TRASH}", show(path)))?;
    }
    to_trash(&copy).with_context(|| format!("couldn't put a copy of {} in the {TRASH}", show(path)))
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    Ok(())
}

#[cfg(not(unix))]
fn copy_link(from: &Path, to: &Path) -> Result<()> {
    fs::copy(from, to)?;
    Ok(())
}

/// What tests put in the Trash, by name, with what the file held, so a
/// test can check a discard kept a copy.
#[cfg(test)]
pub static TRASHED: std::sync::Mutex<Vec<(std::ffi::OsString, Vec<u8>)>> =
    std::sync::Mutex::new(Vec::new());

/// Tests don't fill the Trash of whoever runs them: what they delete is
/// gone for good. `moves_to_the_real_trash` tries the real thing.
#[cfg(test)]
fn to_trash(full: &Path) -> Result<()> {
    if let (Some(name), Ok(bytes)) = (full.file_name(), fs::read(full)) {
        TRASHED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((name.to_os_string(), bytes));
    }
    if fs::symlink_metadata(full)?.is_dir() {
        fs::remove_dir_all(full)?;
    } else {
        fs::remove_file(full)?;
    }
    Ok(())
}

#[cfg(not(test))]
fn to_trash(full: &Path) -> Result<()> {
    system_trash(full)
}

/// Moves `full` to the system's Trash. A link goes, not what it points to.
fn system_trash(full: &Path) -> Result<()> {
    #[cfg_attr(not(target_os = "macos"), expect(unused_mut))]
    let mut trash = trash::TrashContext::new();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos as _};
        // The system's own call, as apps' Move to Trash is, rather than
        // asking Finder, which needs permission to control it.
        trash.set_delete_method(DeleteMethod::NsFileManager);
    }
    trash.delete(full).map_err(|error| anyhow!("{error}"))
}

/// Makes the folders above `path` that aren't there. One that's a file
/// can't hold anything, and saying so beats the system's "File exists".
fn make_parents(path: &Path) -> Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    fs::create_dir_all(parent).with_context(|| format!("couldn't make the folder {}", show(parent)))
}

/// What failing to make `path` says.
fn made(error: io::Error, path: &Path) -> anyhow::Error {
    if error.kind() == io::ErrorKind::AlreadyExists {
        anyhow!("{} already exists.", show(path))
    } else {
        anyhow!(error).context(format!("couldn't make {}", show(path)))
    }
}

/// Whether `a` and `b`, in one folder, are the same entry: names that
/// differ only in case, on a disk that ignores case.
fn case_only_rename(a: &Path, b: &Path) -> bool {
    let (Some(parent), Some(from), Some(to)) = (a.parent(), a.file_name(), b.file_name()) else {
        return false;
    };
    if Some(parent) != b.parent()
        || from == to
        || from.to_string_lossy().to_lowercase() != to.to_string_lossy().to_lowercase()
        || fs::symlink_metadata(b).is_err()
    {
        return false;
    }
    // On a case-sensitive volume the destination may be a distinct entry,
    // even with the same inode (a hard link). Only the source spelling may
    // be present in the directory.
    let Ok(names) = fs::read_dir(parent) else {
        return false;
    };
    let mut source_exists = false;
    for entry in names {
        let Ok(entry) = entry else { return false };
        let name = entry.file_name();
        if name == to {
            return false;
        }
        source_exists |= name == from;
    }
    source_exists
}

fn show(path: &Path) -> String {
    crate::paths::display(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn typed_paths_stay_inside_the_worktree() {
        let ok = |typed: &str| parse(typed).unwrap();
        assert_eq!(ok("src/new.rs"), Path::new("src/new.rs"));
        assert_eq!(ok("  notes.md "), Path::new("notes.md"));
        assert_eq!(ok("./docs/drafts/"), Path::new("docs/drafts"));
        assert_eq!(ok(".env.local"), Path::new(".env.local"));
        for bad in [
            "",
            "   ",
            "./",
            "../x",
            "src/../../x",
            "/etc/hosts",
            ".git/config",
            "a/.GIT",
        ] {
            assert!(parse(bad).is_err(), "{bad:?} was taken");
        }
    }

    #[test]
    fn new_files_and_folders_never_replace_anything() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        create_file(root, Path::new("docs/drafts/idea.md")).unwrap();
        assert!(root.join("docs/drafts/idea.md").is_file());
        fs::write(root.join("docs/drafts/idea.md"), "keep me").unwrap();

        let again = create_file(root, Path::new("docs/drafts/idea.md")).unwrap_err();
        assert!(format!("{again:#}").contains("already exists"), "{again:#}");
        assert_eq!(
            fs::read_to_string(root.join("docs/drafts/idea.md")).unwrap(),
            "keep me"
        );
        let folder = create_folder(root, Path::new("docs/drafts")).unwrap_err();
        assert!(
            format!("{folder:#}").contains("already exists"),
            "{folder:#}"
        );

        create_folder(root, Path::new("assets/img")).unwrap();
        assert!(root.join("assets/img").is_dir());
        let inside_a_file = create_file(root, Path::new("docs/drafts/idea.md/x")).unwrap_err();
        assert!(
            format!("{inside_a_file:#}").contains("is a file"),
            "{inside_a_file:#}"
        );
    }

    #[test]
    fn renames_never_replace_and_can_change_only_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();

        let taken = rename(root, Path::new("a.txt"), Path::new("b.txt")).unwrap_err();
        assert!(format!("{taken:#}").contains("already exists"), "{taken:#}");
        assert_eq!(fs::read_to_string(root.join("b.txt")).unwrap(), "b");

        // Into folders that aren't there yet.
        rename(root, Path::new("a.txt"), Path::new("old/notes/a.txt")).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("old/notes/a.txt")).unwrap(),
            "a"
        );
        let inside = rename(root, Path::new("old"), Path::new("old/notes/old")).unwrap_err();
        assert!(
            format!("{inside:#}").contains("inside itself"),
            "{inside:#}"
        );

        // Whether or not the disk ignores case.
        rename(root, Path::new("b.txt"), Path::new("B.txt")).unwrap();
        assert_eq!(names(root), ["B.txt", "old"]);
        assert_eq!(fs::read_to_string(root.join("B.txt")).unwrap(), "b");

        let gone = rename(root, Path::new("nothing.txt"), Path::new("x.txt")).unwrap_err();
        assert!(format!("{gone:#}").contains("isn't there"), "{gone:#}");
    }

    #[cfg(unix)]
    #[test]
    fn mutations_cannot_follow_a_parent_link_outside_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("worktree");
        let neighbor = dir.path().join("outside");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&neighbor).unwrap();
        fs::write(neighbor.join("existing"), "keep").unwrap();
        std::os::unix::fs::symlink(&neighbor, root.join("linked")).unwrap();

        assert!(create_file(&root, Path::new("linked/new")).is_err());
        assert!(create_folder(&root, Path::new("linked/new")).is_err());
        assert!(rename(&root, Path::new("linked/existing"), Path::new("inside")).is_err());
        assert!(trash(&root, Path::new("linked/existing")).is_err());
        assert_eq!(
            fs::read_to_string(neighbor.join("existing")).unwrap(),
            "keep"
        );
        assert!(!neighbor.join("new").exists());
        // Operating on the link itself is allowed.
        trash(&root, Path::new("linked")).unwrap();
        assert!(neighbor.join("existing").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_distinct_hard_link_is_a_rename_collision() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("first"), "keep").unwrap();
        fs::hard_link(root.join("first"), root.join("second")).unwrap();
        assert!(rename(root, Path::new("first"), Path::new("second")).is_err());
        assert!(root.join("first").is_file());
        assert!(root.join("second").is_file());
    }

    /// Puts a file in the Trash of whoever runs it, so it's run by hand:
    /// `cargo test -- --ignored moves_to_the_real_trash`.
    #[test]
    #[ignore]
    fn moves_to_the_real_trash() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("heatblast trash test.txt");
        fs::write(&file, "Heatblast's test put this here. Delete it.").unwrap();
        #[cfg(unix)]
        {
            let link = dir.path().join("heatblast trash test link");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            system_trash(&link).unwrap();
            assert!(fs::symlink_metadata(&link).is_err());
            assert!(file.exists(), "a link goes, not what it points to");
        }
        system_trash(&file).unwrap();
        assert!(!file.exists());
    }
}
