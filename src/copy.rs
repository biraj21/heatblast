//! Copying a file or folder to a new name, for pasting and for shared
//! files.
//!
//! Nothing that exists is overwritten, and nothing half-copied is left
//! behind. The copy is made under a temporary name beside the target, then
//! renamed to the target's name in one step that fails if the name was
//! taken meanwhile, so a failed copy leaves nothing and can simply be tried
//! again. Files are cloned where the disk can (APFS), which is instant and
//! takes no space. Links inside a folder are copied as links, so a link
//! loop can't copy forever, and folders keep their permissions. What's
//! copied is on the disk before it gets its name, and the name after, so a
//! power cut can't leave an empty file under the new name.

use std::fs;
use std::io;
use std::path::Path;

/// Why a copy didn't happen.
#[derive(Debug)]
pub enum Failure {
    /// The target's name was taken before the copy could have it.
    Taken,
    Io(io::Error),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Failure::Io(error)
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Taken => f.write_str("something with that name is already there"),
            Failure::Io(error) => error.fmt(f),
        }
    }
}

/// What a `source` that's itself a link is copied as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopLink {
    /// A link to the same place.
    Keep,
    /// What it points to: a copy someone can change on its own.
    Follow,
}

/// Many copies made together, such as a worktree's `.worktreeinclude`
/// files. On its own each asks Git where to stage it and flushes the
/// drive's cache twice, which takes 15 ms or so, over a minute for
/// thousands. Here all are staged in one place, flushed once, and only then
/// given their names, so what [`copy_new`] promises of one holds for each.
pub struct Batch {
    staging: tempfile::TempDir,
    staged: usize,
    flushed: bool,
    /// The folders that got a name, whose lists are flushed at the end.
    changed: std::collections::BTreeSet<std::path::PathBuf>,
}

/// A copy that has yet to get its name.
pub struct Staged(std::path::PathBuf);

impl Batch {
    /// For copies that go in `folder` or below it.
    pub fn new(folder: &Path) -> io::Result<Self> {
        Ok(Self {
            staging: crate::git::private_staging(folder, crate::git::Staging::Copy)?,
            staged: 0,
            flushed: false,
            changed: Default::default(),
        })
    }

    /// Copies `source` to where [`Self::place`] takes it from.
    pub fn stage(&mut self, source: &Path, top: TopLink) -> io::Result<Staged> {
        let metadata = match top {
            TopLink::Keep => fs::symlink_metadata(source)?,
            TopLink::Follow => fs::metadata(source)?,
        };
        let staged = self.staging.path().join(self.staged.to_string());
        self.staged += 1;
        self.flushed = false;
        copy_tree(source, &staged, &metadata)?;
        Ok(Staged(staged))
    }

    /// Gives a copy its name, unless something has it. Everything staged so
    /// far is on the disk first.
    pub fn place(&mut self, staged: Staged, target: &Path) -> Result<(), Failure> {
        if !std::mem::replace(&mut self.flushed, true) {
            crate::safe_write::sync_folder(self.staging.path());
        }
        match rename_new(&staged.0, target) {
            // Below `folder`, but on another disk.
            Err(Failure::Io(error)) if error.kind() == io::ErrorKind::CrossesDevices => {
                copy_new(&staged.0, target, TopLink::Keep)
            }
            placed => {
                placed?;
                self.changed.extend(target.parent().map(Path::to_path_buf));
                Ok(())
            }
        }
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        // The names, then the drive's cache, once, with the last.
        let last = self.changed.pop_last();
        for folder in &self.changed {
            let _ = push_to_disk(folder);
        }
        if let Some(last) = last {
            crate::safe_write::sync_folder(&last);
        }
        // Whatever wasn't placed.
        discard(self.staging.path());
    }
}

/// Copies `source` to `target`, which must not exist.
pub fn copy_new(source: &Path, target: &Path, top: TopLink) -> Result<(), Failure> {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(io::Error::other("there's nowhere to copy it").into());
    };
    if fs::symlink_metadata(target).is_ok() {
        return Err(Failure::Taken);
    }
    let metadata = match top {
        TopLink::Keep => fs::symlink_metadata(source)?,
        TopLink::Follow => fs::metadata(source)?,
    };
    let staging = crate::git::private_staging(parent, crate::git::Staging::Copy)?;
    if metadata.is_dir() && staging.path().starts_with(source.canonicalize()?) {
        return Err(io::Error::other("a folder can't be copied into itself").into());
    }
    let staged = staging.path().join(name);
    let copied = copy_tree(source, &staged, &metadata).map_err(Failure::from);
    let placed = copied.and_then(|()| {
        // Everything pushed to the disk by `copy_tree` reaches it before the
        // rename can.
        crate::safe_write::sync_folder(staging.path());
        rename_new(&staged, target)
    });
    if placed.is_err() {
        discard(staging.path());
    } else {
        crate::safe_write::sync_folder(parent);
    }
    placed
}

/// Hands what was written at `path` to the disk. A plain `fsync`: on macOS
/// `sync_all` also flushes the drive's cache each time, which would make
/// pasting a folder of thousands of files take minutes; the folder syncs
/// around the rename do that once for the whole copy. A clone has no bytes
/// to write, so it costs little.
fn push_to_disk(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        // A copy of a file only its group can read can't be opened by its
        // new owner; it's left to the system.
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
            Err(error) => return Err(error),
        };
        crate::safe_write::plain_flush(&file)
    }
    #[cfg(not(unix))]
    {
        // Windows flushes only a handle that can write; a read-only file
        // can't have one, and is left to the system.
        if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
            crate::safe_write::flush(&file)?;
        }
        Ok(())
    }
}

fn copy_tree(source: &Path, target: &Path, metadata: &fs::Metadata) -> io::Result<()> {
    let kind = metadata.file_type();
    if kind.is_symlink() {
        let link = fs::read_link(source)?;
        symlink(&link, target, source)
    } else if kind.is_dir() {
        fs::create_dir(target)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            let path = entry.path();
            copy_tree(
                &path,
                &target.join(entry.file_name()),
                &fs::symlink_metadata(&path)?,
            )?;
        }
        // Its names, then last its permissions, so a read-only folder can
        // still be filled. A folder that can't be opened to sync is left
        // to the system.
        #[cfg(unix)]
        let _ = push_to_disk(target);
        fs::set_permissions(target, metadata.permissions())
    } else if kind.is_file() {
        // Contents and permissions; on macOS a clone where the disk allows,
        // which works because `target` doesn't exist yet.
        fs::copy(source, target)?;
        push_to_disk(target)
    } else {
        // Reading a named pipe would wait for a writer forever.
        Err(io::Error::other(format!(
            "{} isn't a regular file",
            crate::paths::display(source)
        )))
    }
}

/// Removes what a failed copy left, read-only folders included.
fn discard(staging: &Path) {
    fn writable(path: &Path) {
        if let Ok(metadata) = fs::symlink_metadata(path)
            && metadata.is_dir()
        {
            let mut permissions = metadata.permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                writable(&entry.path());
            }
        }
    }
    writable(staging);
    let _ = fs::remove_dir_all(staging);
}

#[cfg(unix)]
fn symlink(link: &Path, target: &Path, _source: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(link, target)
}

#[cfg(windows)]
fn symlink(link: &Path, target: &Path, source: &Path) -> io::Result<()> {
    if fs::metadata(source).is_ok_and(|m| m.is_dir()) {
        std::os::windows::fs::symlink_dir(link, target)
    } else {
        std::os::windows::fs::symlink_file(link, target)
    }
}

/// Renames `from` to `to` only if nothing is at `to`, in one step where the
/// system has one.
pub fn rename_new(from: &Path, to: &Path) -> Result<(), Failure> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt as _;
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let (from, to) = (wide(from), wide(to));
        // Both paths are NUL-terminated; zero flags prohibit replacement.
        if unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
        } != 0
        {
            return Ok(());
        }
        // ERROR_FILE_EXISTS and ERROR_ALREADY_EXISTS are AlreadyExists.
        Err(taken(io::Error::last_os_error()))
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes());
        let (from_c, to_c) = (
            c(from).map_err(io::Error::from)?,
            c(to).map_err(io::Error::from)?,
        );
        // SAFETY: both are valid C strings for the length of the call.
        #[cfg(target_os = "macos")]
        let result = unsafe { libc::renamex_np(from_c.as_ptr(), to_c.as_ptr(), libc::RENAME_EXCL) };
        // SAFETY: as above.
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from_c.as_ptr(),
                libc::AT_FDCWD,
                to_c.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        // A disk that can't do it in one step (exFAT, SMB, NFS) says one of
        // these; ENOTSUP and EOPNOTSUPP differ on macOS.
        let unsupported = [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOSYS];
        if !error
            .raw_os_error()
            .is_some_and(|code| unsupported.contains(&code))
        {
            return Err(taken(error));
        }
    }
    #[cfg(not(windows))]
    {
        rename_claiming(from, to)
    }
}

/// An error saying something is already at the destination is
/// [`Failure::Taken`].
fn taken(error: io::Error) -> Failure {
    match error.kind() {
        io::ErrorKind::AlreadyExists => Failure::Taken,
        _ => Failure::Io(error),
    }
}

/// [`rename_new`] on a disk without a rename that refuses to replace. Each
/// step takes the name `to` only if nothing has it, so nothing that was
/// there is replaced: a file gets the new name as a second one, then loses
/// the old; anything else takes the name with an empty placeholder and is
/// renamed over it.
#[cfg(not(windows))]
fn rename_claiming(from: &Path, to: &Path) -> Result<(), Failure> {
    use std::os::unix::fs::MetadataExt as _;
    let metadata = fs::symlink_metadata(from)?;
    if metadata.is_file() {
        match fs::hard_link(from, to) {
            Ok(()) => {
                return fs::remove_file(from).map_err(|error| {
                    // Back as it was: only the new name goes.
                    let _ = fs::remove_file(to);
                    Failure::Io(error)
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(Failure::Taken);
            }
            // No hard links on this disk: a placeholder, as below.
            Err(_) => {}
        }
    }
    if metadata.is_dir() {
        fs::create_dir(to).map_err(taken)?;
        // A folder replaces only an empty one, so if anything was put in
        // the placeholder meanwhile, this fails and it's kept.
        return fs::rename(from, to).map_err(|error| {
            let _ = fs::remove_dir(to);
            match error.kind() {
                io::ErrorKind::DirectoryNotEmpty => Failure::Taken,
                _ => taken(error),
            }
        });
    }
    let placeholder = fs::File::create_new(to)
        .map_err(taken)?
        .metadata()
        .inspect_err(|_| {
            let _ = fs::remove_file(to);
        })?;
    let ours = || {
        fs::symlink_metadata(to).is_ok_and(|now| {
            now.dev() == placeholder.dev() && now.ino() == placeholder.ino() && now.len() == 0
        })
    };
    // Only the placeholder is replaced. The moment between this check and
    // the rename is the one gap on such a disk.
    if !ours() {
        return Err(Failure::Taken);
    }
    fs::rename(from, to).map_err(|error| {
        if ours() {
            let _ = fs::remove_file(to);
        }
        Failure::Io(error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_without_overwriting_or_leaving_pieces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/deep/a.txt"), "a").unwrap();
        copy_new(&root.join("src"), &root.join("copy"), TopLink::Keep).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("copy/deep/a.txt")).unwrap(),
            "a"
        );

        fs::write(root.join("taken"), "mine").unwrap();
        assert!(matches!(
            copy_new(&root.join("src"), &root.join("taken"), TopLink::Keep),
            Err(Failure::Taken)
        ));
        assert_eq!(fs::read_to_string(root.join("taken")).unwrap(), "mine");

        // A copy that fails partway leaves nothing, so it can be tried again.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = root.join("src/locked.txt");
            fs::write(&locked, "x").unwrap();
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // Root can read anything, so there's nothing to see as root.
            if fs::read(&locked).is_err() {
                assert!(copy_new(&root.join("src"), &root.join("half"), TopLink::Keep).is_err());
                assert!(fs::symlink_metadata(root.join("half")).is_err());
            }
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        }
        let left: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".heatblast"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn a_batch_gives_names_only_when_asked_and_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        fs::create_dir_all(from.join("folder")).unwrap();
        fs::create_dir(&to).unwrap();
        for name in ["a", "b", "c", "folder/d"] {
            fs::write(from.join(name), name).unwrap();
        }
        let listed = |dir: &Path| {
            let mut names: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        };
        let mut batch = Batch::new(&to).unwrap();
        let mut stage = |name: &str| batch.stage(&from.join(name), TopLink::Keep).unwrap();
        let (a, b, _never, folder) = (stage("a"), stage("b"), stage("c"), stage("folder"));
        assert!(batch.stage(&from.join("missing"), TopLink::Keep).is_err());
        assert!(!to.join("a").exists());
        fs::write(to.join("b"), "mine").unwrap();
        batch.place(a, &to.join("a")).unwrap();
        assert!(matches!(batch.place(b, &to.join("b")), Err(Failure::Taken)));
        batch.place(folder, &to.join("folder")).unwrap();
        drop(batch);
        // Nothing left of what had no name, or of the staging.
        assert_eq!(listed(&to), ["a", "b", "folder"]);
        assert_eq!(fs::read_to_string(to.join("a")).unwrap(), "a");
        assert_eq!(fs::read_to_string(to.join("b")).unwrap(), "mine");
        assert_eq!(fs::read_to_string(to.join("folder/d")).unwrap(), "folder/d");
        assert_eq!(listed(dir.path()), ["from", "to"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_kept_inside_and_followed_on_top_when_asked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("vault.env"), "SECRET=1\n").unwrap();
        std::os::unix::fs::symlink("vault.env", root.join(".env")).unwrap();
        copy_new(
            &root.join(".env"),
            &root.join("copied.env"),
            TopLink::Follow,
        )
        .unwrap();
        let copied = root.join("copied.env");
        assert!(
            !fs::symlink_metadata(&copied)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&copied).unwrap(), "SECRET=1\n");

        // Inside a folder, links stay links, and the folder keeps its mode.
        let secrets = root.join("secrets");
        fs::create_dir(&secrets).unwrap();
        std::os::unix::fs::symlink("..", secrets.join("up")).unwrap();
        fs::set_permissions(&secrets, fs::Permissions::from_mode(0o700)).unwrap();
        copy_new(&secrets, &root.join("secrets copy"), TopLink::Follow).unwrap();
        let copy = root.join("secrets copy");
        assert_eq!(fs::read_link(copy.join("up")).unwrap(), Path::new(".."));
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// What a disk without a rename that refuses to replace gets instead:
    /// files, folders and links move, and nothing at the new name is lost.
    #[cfg(unix)]
    #[test]
    fn renames_without_a_no_replace_rename_never_replace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("file"), "moved").unwrap();
        fs::create_dir_all(root.join("folder/inside")).unwrap();
        fs::write(root.join("folder/inside/a.txt"), "a").unwrap();
        std::os::unix::fs::symlink("file", root.join("link")).unwrap();
        fs::write(root.join("taken"), "keep").unwrap();
        fs::create_dir(root.join("taken folder")).unwrap();

        for name in ["file", "folder", "link"] {
            for target in ["taken", "taken folder"] {
                assert!(
                    matches!(
                        rename_claiming(&root.join(name), &root.join(target)),
                        Err(Failure::Taken)
                    ),
                    "{name} onto {target}"
                );
                assert!(fs::symlink_metadata(root.join(name)).is_ok(), "{name} kept");
            }
        }
        assert_eq!(fs::read_to_string(root.join("taken")).unwrap(), "keep");
        assert_eq!(fs::read_dir(root.join("taken folder")).unwrap().count(), 0);

        rename_claiming(&root.join("folder"), &root.join("folder 2")).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("folder 2/inside/a.txt")).unwrap(),
            "a"
        );
        rename_claiming(&root.join("link"), &root.join("link 2")).unwrap();
        assert_eq!(
            fs::read_link(root.join("link 2")).unwrap(),
            Path::new("file")
        );
        rename_claiming(&root.join("file"), &root.join("file 2")).unwrap();
        assert_eq!(fs::read_to_string(root.join("file 2")).unwrap(), "moved");
        for gone in ["file", "folder", "link"] {
            assert!(
                fs::symlink_metadata(root.join(gone)).is_err(),
                "{gone} moved"
            );
        }
    }
}
