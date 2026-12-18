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

use std::fs;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// Writes `bytes` to `path`. A file that isn't there is made, with
/// `permissions` if given: those it last had, for one that was deleted.
pub fn write(path: &Path, bytes: &[u8], permissions: Option<&fs::Permissions>) -> Result<()> {
    let target = resolve_link(path)?;
    write_to(&target, bytes, permissions, false, &|| Ok(()))
}

/// An editor save stages in a Git-private location and checks the approved
/// disk snapshot again just before publication.
pub fn write_checked(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    write_to(target, bytes, permissions, true, &check)
}

fn write_to(
    target: &Path,
    bytes: &[u8],
    permissions: Option<&fs::Permissions>,
    private: bool,
    check: &dyn Fn() -> Result<()>,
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
        write_in_place(target, bytes, check).with_context(|| format!("couldn't write {}", shown()))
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
        Some(Err(error))
            if metadata.is_some() && error.kind() == std::io::ErrorKind::PermissionDenied =>
        {
            return in_place();
        }
        Some(Err(error)) => anyhow::bail!("couldn't stage {}: {error}", shown()),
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
    temp.as_file().sync_all()?;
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
fn write_in_place(path: &Path, bytes: &[u8], check: &dyn Fn() -> Result<()>) -> Result<()> {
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
    let backup_dir =
        crate::git::private_staging(&std::env::temp_dir(), crate::git::Staging::Recovery)?;
    let backup_path = backup_dir
        .path()
        .join(path.file_name().context("the file has no name")?);
    let mut backup = fs::File::create_new(&backup_path)?;
    // Use a separate reader for restoration; the backup handle is write-only.
    std::io::copy(&mut file, &mut backup)?;
    backup.sync_all()?;
    drop(backup);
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
        .and_then(|()| file.sync_all());
    if let Err(error) = result {
        let restored = (|| -> std::io::Result<()> {
            file.seek(SeekFrom::Start(0))?;
            let size = std::io::copy(&mut fs::File::open(&backup_path)?, &mut file)?;
            file.set_len(size)?;
            file.sync_all()
        })();
        if let Err(restore) = restored {
            anyhow::bail!(
                "{error}; recovery copy at {} (restore failed: {restore})",
                crate::paths::display(&backup_path)
            );
        }
        let _ = fs::remove_dir_all(directory);
        return Err(error.into());
    }
    fs::remove_dir_all(directory).ok();
    Ok(())
}

/// Flushes a folder's list of names, so a rename into it survives a power
/// cut. Best effort: not every system allows it.
fn sync_folder(dir: &Path) {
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
