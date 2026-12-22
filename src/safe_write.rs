//! Publishing complete files for the editor, the
//! config and `info/exclude` alike.
//!
//! The bytes go into a temporary file beside the real one, are flushed to
//! disk, then renamed into place, so a crash or power cut leaves the old
//! file or the new one, never a mix. The new file gets what the old one
//! had: its permissions and group, and on macOS its extended attributes and
//! access control list. Where a rename can't keep everything, the file is
//! written in place with a synced recovery copy: when it has other hard
//! links, belongs to someone else, or sits in a folder that can't be written. A link is
//! written through, so it stays a link. A read-only file isn't written.
//!
//! Recovery copies go in `recovery/` beside `config.json`, not the system's
//! temporary folder, which macOS empties after a few days. One is deleted
//! only once its save has finished; one left by a crash is listed by
//! [`leftover_recoveries`].

use std::fs;
use std::io::{Seek as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// Writes `bytes` to `path`. A file that isn't there is made, with
/// `permissions` if given: those it last had, for one that was deleted.
pub fn write(path: &Path, bytes: &[u8], permissions: Option<&fs::Permissions>) -> Result<()> {
    let target = resolve_link(path)?;
    write_to(
        &target,
        bytes,
        permissions,
        false,
        &|| Ok(()),
        &recovery_folder(),
    )
}

/// An editor save stages in a Git-private location and checks the approved
/// disk snapshot again just before publication.
pub fn write_checked(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    write_to(target, bytes, permissions, true, &check, &recovery_folder())
}

/// Where in-place saves keep their recovery copies: `recovery/` beside
/// `config.json`, so `HEATBLAST_CONFIG` moves it too. Tests keep theirs
/// out of the real one.
pub fn recovery_folder() -> PathBuf {
    if cfg!(test) {
        std::env::temp_dir().join("heatblast-test-recovery")
    } else {
        crate::config::Config::default_path().with_file_name("recovery")
    }
}

/// Recovery copies left by a save that didn't finish: Heatblast crashed or
/// lost power while writing a file in place, or couldn't put the old
/// contents back after a failed write. Each is the old contents of a file
/// of the same name. Copies of saves running now aren't listed. The
/// system's temporary folder is looked in too, where copies go when the
/// recovery folder can't be written.
pub fn leftover_recoveries() -> Vec<PathBuf> {
    let mut found = leftovers_in(&recovery_folder());
    found.extend(leftovers_in(&std::env::temp_dir()));
    found
}

fn leftovers_in(folder: &Path) -> Vec<PathBuf> {
    let prefix = crate::git::Staging::Recovery.prefix();
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(folder) else {
        return found;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(prefix)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
        {
            continue;
        }
        let Ok(copies) = fs::read_dir(entry.path()) else {
            continue;
        };
        for copy in copies.flatten() {
            // A save in progress holds a lock on its copy until it's done.
            let in_use = fs::File::open(copy.path())
                .is_ok_and(|file| matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)));
            if !in_use {
                found.push(copy.path());
            }
        }
    }
    found.sort();
    found
}

/// Makes `folder` and any folders above it, and keeps it private to the
/// user (0700) even when it was already there with looser permissions:
/// what goes in it (terminal output, shell history, the old contents of a
/// saved `.env`) can hold secrets.
pub fn private_folder(folder: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(folder)
        .with_context(|| format!("couldn't make {}", crate::paths::display(folder)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if fs::metadata(folder)?.permissions().mode() & 0o777 != 0o700 {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o700)).with_context(|| {
                format!("couldn't make {} private", crate::paths::display(folder))
            })?;
        }
    }
    Ok(())
}

fn write_to(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    private: bool,
    check: &dyn Fn() -> Result<()>,
    recovery: &Path,
) -> Result<()> {
    let shown = || crate::paths::display(target);
    let metadata = match fs::symlink_metadata(target) {
        Ok(metadata) => {
            anyhow::ensure!(metadata.is_file(), "{} is not a regular file", shown());
            anyhow::ensure!(
                !metadata.permissions().readonly(),
                "{} is read-only",
                shown()
            );
            Some(metadata)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("couldn't find {}", shown())),
    };
    let in_place = || {
        write_in_place(target, bytes, check, recovery)
            .with_context(|| format!("couldn't write {}", shown()))
    };
    if metadata
        .as_ref()
        .is_some_and(|metadata| must_write_in_place(target, metadata))
    {
        return in_place();
    }
    let dir = target.parent().context("the file has no folder")?;
    let staging = private.then(|| crate::git::private_staging(dir, crate::git::Staging::Save));
    let stage = match &staging {
        Some(Ok(stage)) => stage.path(),
        Some(Err(error)) if metadata.is_some() => {
            // Git couldn't say where its folder is (a repository it refuses
            // as "dubious ownership" on an external disk, a `.git` file
            // pointing at a folder that moved), or the folder can't be
            // written. Writing in place makes no new name Git could see.
            log::warn!("saving {} in place: no private staging ({error})", shown());
            return in_place();
        }
        // A new file has nothing to write in place: it's staged beside
        // itself, under a name Heatblast's exclude rules hide, as files
        // outside Git are.
        Some(Err(error)) => {
            log::warn!("staging {} beside it: {error}", shown());
            dir
        }
        None => dir,
    };
    let mut temp = match tempfile::Builder::new()
        .prefix(crate::git::Staging::Save.prefix())
        .tempfile_in(stage)
    {
        Ok(temp) => temp,
        Err(error)
            if metadata.is_some() && error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            return in_place();
        }
        Err(error) => return Err(error).with_context(|| format!("couldn't stage {}", shown())),
    };
    temp.write_all(bytes)?;
    if let Some(metadata) = &metadata {
        if carry_over(target, metadata, temp.as_file(), temp.path()).is_err() {
            drop(temp);
            return in_place();
        }
        temp.as_file().set_permissions(metadata.permissions())?;
    } else if let Some(permissions) = permissions {
        temp.as_file().set_permissions(permissions.clone())?;
    }
    flush(temp.as_file())?;
    check()?;
    let published = if metadata.is_some() {
        temp.persist(target)
    } else {
        temp.persist_noclobber(target)
    };
    published
        .map_err(|error| error.error)
        .with_context(|| format!("couldn't publish {}", shown()))?;
    sync_folder(dir);
    Ok(())
}

/// Resolves the file written through a link, including a dangling link.
pub fn resolve_link(path: &Path) -> Result<PathBuf> {
    let mut target = path.to_path_buf();
    for _ in 0..40 {
        match fs::canonicalize(&target) {
            Ok(path) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = target
                    .parent()
                    .filter(|dir| !dir.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                match fs::symlink_metadata(&target) {
                    Ok(metadata) if metadata.is_symlink() => {
                        target = parent.join(fs::read_link(&target)?);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        return Ok(parent
                            .canonicalize()?
                            .join(target.file_name().context("the file has no name")?));
                    }
                    Err(error) => return Err(error.into()),
                    Ok(_) => return Err(error.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    anyhow::bail!("too many links resolving {}", crate::paths::display(path))
}

/// Preserves the inode. Keep a recovery copy through the in-place write,
/// and restore it if a write or sync fails.
fn write_in_place(
    path: &Path,
    bytes: &[u8],
    check: &dyn Fn() -> Result<()>,
    recovery: &Path,
) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    anyhow::ensure!(
        file.metadata()?.is_file(),
        "the target is no longer a regular file"
    );
    let name = path.file_name().context("the file has no name")?;
    let (backup_dir, mut backup) = match recovery_copy(&mut file, name, recovery) {
        Ok(made) => made,
        // The config folder can be read-only, or full, or on a disk that
        // went away. None of that is the file's fault, which can be saved
        // as long as its old contents are kept somewhere.
        Err(error) => {
            let instead = std::env::temp_dir();
            log::warn!(
                "keeping the old contents of {} in {} while it's saved: {error:#}",
                crate::paths::display(path),
                crate::paths::display(&instead)
            );
            recovery_copy(&mut file, name, &instead)?
        }
    };
    let backup_path = backup_dir.path().join(name);
    check()?;
    file.rewind()?;
    sync_folder(backup_dir.path());
    if let Some(parent) = backup_dir.path().parent() {
        sync_folder(parent);
    }
    let directory = backup_dir.keep();
    let result = file
        .write_all(bytes)
        .and_then(|()| file.set_len(bytes.len() as u64))
        .and_then(|()| flush(&file));
    if let Err(error) = result {
        if let Err(restore) = restore(&mut backup, &mut file) {
            anyhow::bail!(
                "{error}; recovery copy at {} (restore failed: {restore})",
                crate::paths::display(&backup_path)
            );
        }
        // Put back as it was, so the copy isn't needed. Closed first, as
        // Windows can't delete an open file.
        drop(backup);
        let _ = fs::remove_dir_all(directory);
        return Err(error.into());
    }
    // Only now, with the new contents on disk, is the copy not needed.
    drop(backup);
    fs::remove_dir_all(directory).ok();
    Ok(())
}

/// Copies `file`'s contents to `name` in a new private folder in `folder`,
/// on the disk before it returns. The copy is open for reading too, for
/// [`restore`].
fn recovery_copy(
    file: &mut fs::File,
    name: &std::ffi::OsStr,
    folder: &Path,
) -> Result<(tempfile::TempDir, fs::File)> {
    // The system's own folder is shared, and stays as it is; what's made in
    // it is private.
    if folder != std::env::temp_dir() {
        private_folder(folder)?;
    }
    let dir = tempfile::Builder::new()
        .prefix(crate::git::Staging::Recovery.prefix())
        .tempdir_in(folder)?;
    let mut copy = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(dir.path().join(name))?;
    // Held until the save is over, so `leftover_recoveries` doesn't take
    // this copy for a crash's. The lock goes with the handle, at the end.
    // Not every disk has locks (some network ones don't); without one, the
    // worst is that another Heatblast starting right now names this copy.
    if let Err(error) = copy.lock() {
        log::debug!("couldn't lock a recovery copy: {error}");
    }
    file.rewind()?;
    std::io::copy(file, &mut copy)?;
    flush(&copy)?;
    Ok((dir, copy))
}

/// Puts a [`recovery_copy`] back in `file`. Through the copy's own handle:
/// on Windows its lock keeps every other one from reading it, this
/// program's too.
fn restore(copy: &mut fs::File, file: &mut fs::File) -> std::io::Result<()> {
    copy.rewind()?;
    file.rewind()?;
    let size = std::io::copy(copy, file)?;
    file.set_len(size)?;
    flush(file)
}

/// Hands what was written to `file` to the disk, as far as the disk can: a
/// network one may have no way to flush its cache, or to flush at all, and
/// what's written there is no less written. Any other failure is one.
pub fn flush(file: &fs::File) -> std::io::Result<()> {
    match file.sync_all() {
        // On macOS that also flushes the drive's cache, which some disks
        // that can do a plain `fsync` can't.
        #[cfg(unix)]
        Err(error) if cant_flush(&error) => plain_flush(file),
        Err(error) if cant_flush(&error) => Ok(()),
        done => done,
    }
}

/// A plain `fsync`, where the disk has one. On macOS that's the file's
/// bytes without the drive's cache, which `sync_all` flushes each time.
#[cfg(unix)]
pub fn plain_flush(file: &fs::File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open for the length of the call.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    if cant_flush(&error) {
        Ok(())
    } else {
        Err(error)
    }
}

/// Whether flushing failed because the disk has no such thing, not because
/// the bytes couldn't be written (`EIO`, `ENOSPC`).
fn cant_flush(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        let unsupported = [
            libc::EINVAL,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::ENOTTY,
        ];
        error
            .raw_os_error()
            .is_some_and(|code| unsupported.contains(&code))
    }
    #[cfg(not(unix))]
    {
        // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED.
        matches!(error.raw_os_error(), Some(1 | 50))
    }
}

/// Flushes a folder's list of names, so a rename into it survives a power
/// cut. Best effort: not every system allows it. On macOS this also flushes
/// the drive's own cache, so everything synced before it is on the disk.
pub fn sync_folder(dir: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// Whether replacing the file with a new one would lose something: its
/// other hard links, or its owner.
#[cfg(unix)]
fn must_write_in_place(_: &Path, metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid can't fail and touches no memory.
    let me = unsafe { libc::geteuid() };
    metadata.nlink() > 1 || metadata.uid() != me
}

#[cfg(windows)]
fn must_write_in_place(path: &Path, _: &fs::Metadata) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };

    let Ok(file) = fs::File::open(path) else {
        return true;
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the file owns a valid handle and info is writable.
    let read = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    read == 0 || info.nNumberOfLinks > 1
}

#[cfg(not(any(unix, windows)))]
fn must_write_in_place(_: &Path, _: &fs::Metadata) -> bool {
    false
}

/// Gives the new file `to` what the old file `from` has besides its bytes
/// and permissions: its group, and on macOS its extended attributes and
/// access control list. Not its times: the new file is newer.
#[cfg(unix)]
fn carry_over(from: &Path, metadata: &fs::Metadata, to: &fs::File, to_path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    if to.metadata()?.gid() != metadata.gid() {
        std::os::unix::fs::fchown(to, None, Some(metadata.gid()))?;
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to_path.as_os_str().as_bytes())?;
        // SAFETY: both are valid C strings; a null state is allowed.
        let copied = unsafe {
            libc::copyfile(
                from.as_ptr(),
                to.as_ptr(),
                std::ptr::null_mut(),
                libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
            )
        };
        anyhow::ensure!(copied == 0, std::io::Error::last_os_error());
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (from, to_path);
    Ok(())
}

#[cfg(not(unix))]
fn carry_over(_: &Path, _: &fs::Metadata, _: &fs::File, _: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destination_created_during_publication_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file");
        let saved = write_checked(&target, b"editor", None, || {
            fs::write(&target, "outside edit")?;
            Ok(())
        });
        assert!(saved.is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "outside edit");
    }

    /// A config folder that can't be written, or a disk without locks, made
    /// every save of a hard-linked file fail.
    #[test]
    fn an_in_place_save_goes_on_without_the_recovery_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("linked.txt");
        fs::write(&file, "one\n").unwrap();
        fs::hard_link(&file, dir.path().join("other.txt")).unwrap();
        // A file where the folder should go, so it can't be made.
        let recovery = dir.path().join("recovery");
        fs::write(&recovery, "in the way").unwrap();
        let held = std::cell::Cell::new(false);
        let check = || {
            // What was there is kept meanwhile, where a crash's is found.
            held.set(fs::read_dir(std::env::temp_dir())?.flatten().any(|entry| {
                fs::read_to_string(entry.path().join("linked.txt")).is_ok_and(|t| t == "one\n")
            }));
            Ok(())
        };
        write_to(&file, b"two\n", None, false, &check, &recovery).unwrap();
        assert!(held.get(), "no copy of the old contents");
        assert_eq!(fs::read_to_string(&file).unwrap(), "two\n");
        assert_eq!(
            fs::read_to_string(dir.path().join("other.txt")).unwrap(),
            "two\n"
        );
    }

    /// Windows lets only the handle that holds the lock read the copy, so
    /// it's put back through that one. Elsewhere this shows it can be.
    #[test]
    fn the_old_contents_go_back_through_the_locked_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, "the old contents").unwrap();
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let (_kept, mut copy) =
            recovery_copy(&mut file, "file".as_ref(), &dir.path().join("recovery")).unwrap();
        // A write that failed part of the way, longer than what was there.
        file.rewind().unwrap();
        file.write_all(b"new contents, cut short by a full disk")
            .unwrap();
        restore(&mut copy, &mut file).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "the old contents");
    }

    #[cfg(unix)]
    #[test]
    fn a_disk_that_cant_flush_isnt_a_failed_write() {
        use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _};
        let failed = |code| cant_flush(&std::io::Error::from_raw_os_error(code));
        assert!(failed(libc::ENOTSUP) && failed(libc::EINVAL) && failed(libc::ENOSYS));
        assert!(!failed(libc::EIO) && !failed(libc::ENOSPC));
        // A pipe can't be flushed: the system really says so.
        let (pipe, _held) = std::io::pipe().unwrap();
        // SAFETY: the descriptor was just let go of, so it's the file's own.
        let pipe = unsafe { fs::File::from_raw_fd(pipe.into_raw_fd()) };
        // SAFETY: the descriptor is open for the length of the call.
        assert_eq!(unsafe { libc::fsync(pipe.as_raw_fd()) }, -1);
        plain_flush(&pipe).unwrap();
    }

    #[test]
    fn saving_keeps_links_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared.env");
        fs::write(&shared, "A=1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o600)).unwrap();
            let link = dir.path().join(".env");
            std::os::unix::fs::symlink(&shared, &link).unwrap();
            write(&link, b"A=2\n", None).unwrap();
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&shared).unwrap(), "A=2\n");
            let mode = fs::metadata(&shared).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        write(&shared, b"A=3\n", None).unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "A=3\n");
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.to_string_lossy().starts_with(".heatblast"))
        );

        // A file that was deleted is made again, as private as it was.
        let gone = dir.path().join("gone.txt");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let private = fs::Permissions::from_mode(0o600);
            write(&gone, b"back\n", Some(&private)).unwrap();
            let mode = fs::metadata(&gone).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        write(&gone, b"back\n", None).unwrap();
        assert_eq!(fs::read_to_string(&gone).unwrap(), "back\n");
        assert!(write(&dir.path().join("no/such/folder.txt"), b"x", None).is_err());

        // A read-only file is left alone.
        let locked = dir.path().join("locked.txt");
        fs::write(&locked, "mine\n").unwrap();
        let mut permissions = fs::metadata(&locked).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&locked, permissions).unwrap();
        let error = write(&locked, b"x", None).unwrap_err();
        assert!(format!("{error:#}").contains("read-only"), "{error:#}");
        assert_eq!(fs::read_to_string(&locked).unwrap(), "mine\n");
    }

    #[test]
    fn saving_works_when_git_cannot_read_the_repository() {
        // A `.git` file pointing at a folder that moved: `git rev-parse`
        // fails, as it does for a repository Git calls dubious.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".git"), "gitdir: /nonexistent/heatblast\n").unwrap();
        let file = dir.path().join("notes.txt");
        fs::write(&file, "old\n").unwrap();
        write_checked(&file, b"new\n", None, || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new\n");
        let made = dir.path().join("made.txt");
        write_checked(&made, b"made\n", None, || Ok(())).unwrap();
        assert_eq!(fs::read_to_string(&made).unwrap(), "made\n");
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".heatblast"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn recovery_copies_are_kept_beside_the_config_until_the_save_is_done() {
        let dir = tempfile::tempdir().unwrap();
        let recovery = dir.path().join("config/recovery");
        let file = dir.path().join("a.txt");
        fs::write(&file, "one\n").unwrap();
        fs::hard_link(&file, dir.path().join("b.txt")).unwrap();
        let write = |check: &dyn Fn() -> Result<()>| {
            write_to(&file, b"two\n", None, false, check, &recovery)
        };
        // A save that stops before writing leaves no copy.
        assert!(write(&|| anyhow::bail!("changed")).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "one\n");
        assert!(leftovers_in(&recovery).is_empty());
        // During the save the copy is there, but in use, so not listed.
        write(&|| {
            let copies: Vec<_> = fs::read_dir(&recovery)?
                .flatten()
                .flat_map(|dir| fs::read_dir(dir.path()).into_iter().flatten().flatten())
                .collect();
            anyhow::ensure!(copies.len() == 1, "{} copies", copies.len());
            anyhow::ensure!(fs::read(copies[0].path())? == b"one\n");
            anyhow::ensure!(leftovers_in(&recovery).is_empty());
            Ok(())
        })
        .unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two\n");
        assert!(leftovers_in(&recovery).is_empty());
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 0);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&recovery).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        // One left by a crash is listed.
        let crashed = recovery.join(".heatblast-recovery-x");
        fs::create_dir(&crashed).unwrap();
        fs::write(crashed.join(".env"), "SECRET=1\n").unwrap();
        assert_eq!(leftovers_in(&recovery), [crashed.join(".env")]);
    }

    #[cfg(unix)]
    #[test]
    fn a_private_folder_is_made_private_again() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("terminals");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        private_folder(&folder).unwrap();
        let mode = fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn saving_keeps_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        let other = dir.path().join("b.txt");
        fs::write(&file, "one\n").unwrap();
        fs::hard_link(&file, &other).unwrap();
        write(&file, b"two\n", None).unwrap();
        assert_eq!(fs::read_to_string(&other).unwrap(), "two\n");
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_attributes_and_works_in_unwritable_folders() {
        let dir = tempfile::tempdir().unwrap();

        // Extended attributes come along.
        #[cfg(target_os = "macos")]
        {
            let tagged = dir.path().join("tagged.txt");
            fs::write(&tagged, "x\n").unwrap();
            let set = std::process::Command::new("xattr")
                .args(["-w", "com.example.heatblast", "kept"])
                .arg(&tagged)
                .status()
                .unwrap();
            assert!(set.success());
            write(&tagged, b"y\n", None).unwrap();
            let read = std::process::Command::new("xattr")
                .args(["-p", "com.example.heatblast"])
                .arg(&tagged)
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&read.stdout).trim(), "kept");
        }

        // A folder that can't be written still lets its files be saved.
        use std::os::unix::fs::PermissionsExt;
        let sealed = dir.path().join("sealed");
        fs::create_dir(&sealed).unwrap();
        let inside = sealed.join("config.txt");
        fs::write(&inside, "old\n").unwrap();
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o555)).unwrap();
        let result = write(&inside, b"new\n", None);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(fs::read_to_string(&inside).unwrap(), "new\n");
    }
}
