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
//! - Files dragged into a folder are renamed into it one by one
//!   ([`move_into`]), after a look that every name is free. If one fails
//!   anyway, those before it go back. The folder is never made for them.
//! - Delete moves to the Trash (the Recycle Bin on Windows) through the
//!   `trash` crate, so it can be undone there.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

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

/// Something moved within a worktree, for its tabs to follow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Renamed {
    /// Where it was and is, relative to the worktree.
    pub from: PathBuf,
    pub to: PathBuf,
    /// Where it was, in full, with links in the folders above it resolved.
    /// If it's a link itself, this is the link, not what it points to.
    pub real_from: PathBuf,
}

/// Renames `from` to `to`, both in `root`, making the folders `to` needs.
pub fn rename(root: &Path, from: &Path, to: &Path) -> Result<Renamed> {
    rename_entry(root, from, to, true)
}

/// [`rename`], making the folders `to` needs only if asked.
fn rename_entry(root: &Path, from: &Path, to: &Path, make_folders: bool) -> Result<Renamed> {
    let renamed = |real_from: PathBuf| Renamed {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        real_from,
    };
    if from == to {
        return Ok(renamed(root.join(from)));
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
    if make_folders {
        make_parents(&full_to)?;
    } else if !full_to.parent().is_some_and(Path::is_dir) {
        let folder = to.parent().unwrap_or(Path::new(""));
        bail!("{} isn't there anymore.", show(folder));
    }
    let done = if case_only_rename(&full_from, &full_to) {
        // Only the case changes, so to the disk the name is taken, by
        // this very file.
        fs::rename(&full_from, &full_to).map_err(Failure::Io)
    } else {
        crate::copy::rename_new(&full_from, &full_to)
    };
    match done {
        Ok(()) => Ok(renamed(full_from)),
        Err(Failure::Taken) => bail!("{} already exists.", show(to)),
        Err(Failure::Io(error)) => {
            Err(error).with_context(|| format!("couldn't rename {}", show(from)))
        }
    }
}

/// What [`move_into`] did.
#[derive(Debug, Default)]
pub struct Moved {
    /// What's in its new place.
    pub moved: Vec<Renamed>,
    pub error: Option<anyhow::Error>,
}

/// Moves `paths` into `folder`, which has to be there, all in `root`; an
/// empty `folder` is `root` itself. It's all of them or none: every name is
/// looked at before anything is touched, and if one still can't be moved,
/// those before it are put back. One that can't be, or that something else
/// has replaced or removed since, is left as it is, and the error names it.
///
/// Nothing is ever overwritten, whatever other programs do meanwhile. But
/// no system can check a file and rename it in one step, so one replaced
/// in the moment between the two is taken back in place of what was moved.
pub fn move_into(root: &Path, paths: &[PathBuf], folder: &Path) -> Moved {
    let moves = match plan_moves(root, paths, folder) {
        Ok(moves) => moves,
        Err(error) => {
            return Moved {
                error: Some(error),
                ..Moved::default()
            };
        }
    };
    let mut moved: Vec<(Renamed, Option<Identity>)> = Vec::new();
    for (from, to) in moves {
        #[cfg(test)]
        if let Some(meddle) =
            BEFORE_MOVE.with(|hook| hook.borrow_mut().take_if(|(name, _)| from.ends_with(name)))
        {
            (meddle.1)();
        }
        // Read before the move: if it's replaced in between, it only looks
        // like something else's afterwards, and is left alone.
        let identity = Identity::of(&root.join(&from));
        let error = match rename_entry(root, &from, &to, false) {
            Ok(renamed) => {
                moved.push((renamed, identity));
                continue;
            }
            Err(error) => error,
        };
        moved.retain(|(done, identity)| {
            let ours = identity.is_some() && Identity::of(&root.join(&done.to)) == *identity;
            !ours || rename_entry(root, &done.to, &done.from, false).is_err()
        });
        let moved: Vec<Renamed> = moved.into_iter().map(|(done, _)| done).collect();
        let error = if moved.is_empty() {
            error.context("Nothing was moved")
        } else {
            let names: Vec<String> = moved.iter().map(|done| show(&done.to)).collect();
            error.context(format!(
                "Only some were moved, and couldn't be put back ({})",
                names.join(", ")
            ))
        };
        return Moved {
            moved,
            error: Some(error),
        };
    }
    Moved {
        moved: moved.into_iter().map(|(done, _)| done).collect(),
        error: None,
    }
}

/// Tells whether what's at a path is still what was moved there. A rename
/// keeps all of this. Where it can't tell, as on the few disks that number
/// a file anew when it's moved or even looked at, it says no.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    #[cfg(unix)]
    inode: (u64, u64),
    #[cfg(not(unix))]
    written: (u64, SystemTime, SystemTime),
}

impl Identity {
    /// Of the entry itself, if it's a link.
    fn of(full: &Path) -> Option<Self> {
        let info = fs::symlink_metadata(full).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            Some(Self {
                inode: (info.dev(), info.ino()),
            })
        }
        // A file number needs an open handle on Windows. These change if
        // it's written to as well, which then only leaves it where it is.
        #[cfg(not(unix))]
        Some(Self {
            written: (info.len(), info.modified().ok()?, info.created().ok()?),
        })
    }
}

/// The renames that move `paths` into `folder`, or why not, with nothing
/// touched. What's in it already is left out, and so is anything inside
/// another of `paths`, which goes along with it.
fn plan_moves(root: &Path, paths: &[PathBuf], folder: &Path) -> Result<Vec<(PathBuf, PathBuf)>> {
    let into = crate::paths::worktree_folder(root, folder)?;
    if !into.is_dir() {
        bail!("{} isn't there anymore.", show(folder));
    }
    let all: HashSet<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut names = HashSet::new();
    let mut taken = Vec::new();
    for from in paths {
        if from.ancestors().skip(1).any(|above| all.contains(above)) {
            continue;
        }
        let full = crate::paths::worktree_entry(root, from)?;
        let name = from.file_name().context("choose what to move")?;
        // The same folder, perhaps through a link to it.
        if full == into.join(name) {
            continue;
        }
        fs::symlink_metadata(&full)
            .with_context(|| format!("{} isn't there anymore", show(from)))?;
        if folder.starts_with(from) || into.starts_with(&full) {
            bail!("{} can't go inside itself.", show(from));
        }
        // Anything but "not there" counts as taken: it can't be told free.
        let free = matches!(
            fs::symlink_metadata(into.join(name)),
            Err(error) if error.kind() == io::ErrorKind::NotFound
        );
        if !names.insert(name) {
            bail!(
                "Nothing was moved: two of them are called {}.",
                name.to_string_lossy()
            );
        }
        if !free {
            taken.push(name.to_string_lossy().into_owned());
        }
        moves.push((from.clone(), folder.join(name)));
    }
    if !taken.is_empty() {
        let place = if folder.as_os_str().is_empty() {
            "the top folder".to_string()
        } else {
            show(folder)
        };
        bail!(
            "Nothing was moved: {} already has {}.",
            place,
            taken.join(", ")
        );
    }
    Ok(moves)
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

/// What a file was when a discard copied it, so a write since is noticed:
/// its copy in the Trash would then not be what Git overwrites. The
/// change time moves on every write, even one that sets the modified time
/// back, and the inode on a replace by rename, as editors and agents save.
#[derive(Clone, Debug)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(unix)]
    inode: (u64, u64),
    /// It had been written within [`COARSEST_TIME`] of being read, or its
    /// times can't be told.
    recent: bool,
}

/// The coarsest any disk keeps a file's times to: FAT's two seconds, and
/// some room for its clock not being this one.
const COARSEST_TIME: Duration = Duration::from_secs(5);

impl Stamp {
    fn of(info: &fs::Metadata, now: SystemTime) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        let modified = info.modified().ok();
        let since = |time: SystemTime| now.duration_since(time).unwrap_or_default();
        #[cfg(unix)]
        let changed = u64::try_from(info.ctime())
            .ok()
            .and_then(|secs| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs)));
        #[cfg(not(unix))]
        let changed = modified;
        let recent = [modified, changed]
            .iter()
            .any(|time| time.is_none_or(|time| since(time) < COARSEST_TIME));
        Self {
            len: info.len(),
            modified,
            #[cfg(unix)]
            changed: (info.ctime(), info.ctime_nsec()),
            #[cfg(unix)]
            inode: (info.dev(), info.ino()),
            recent,
        }
    }

    /// Whether the file is still as it was when this was read, `now` being
    /// what it is now.
    ///
    /// The inode counts only if the file had just been written then. Some
    /// network and FUSE disks make a new one up each time they're asked, and
    /// every discard there was refused. For a file that was older, a write
    /// since moves the times, on any disk; for one just written, the times
    /// may be too coarse to show it, so there the inode has its say.
    fn still(&self, now: &Self) -> bool {
        #[cfg(unix)]
        if self.changed != now.changed || (self.recent && self.inode != now.inode) {
            return false;
        }
        self.len == now.len && self.modified == now.modified
    }
}

/// The files a discard copied to the Trash, and what each was then; a
/// file that wasn't there is kept as `None`, since Git would write it.
#[must_use]
pub struct Backup {
    root: PathBuf,
    files: Vec<(PathBuf, Option<Stamp>)>,
}

impl Backup {
    /// The first file that isn't as it was copied: written, replaced,
    /// made, or deleted since. Git must not touch it, or the write is lost.
    pub fn changed(&self) -> Result<Option<&Path>> {
        for (path, was) in &self.files {
            let now =
                discard_entry(&self.root, path)?.map(|info| Stamp::of(&info, SystemTime::now()));
            let same = match (was, &now) {
                (Some(was), Some(now)) => was.still(now),
                (None, None) => true,
                _ => false,
            };
            if !same {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }
}

/// Puts copies of the files `paths` in `root` in the Trash, leaving them
/// where they are: what a discard is about to overwrite, so it can be got
/// back. They go together, in one folder named for the worktree and the
/// time (`Heatblast discard api 2026-12-21 10.31.05`), each at its path in
/// the worktree, so a copy is found by where it was, and one call to the
/// Trash takes them all. A file that isn't there has nothing to copy.
///
/// Fails, having put nothing in the Trash, if any copy fails.
pub fn trash_copies(root: &Path, paths: &[&Path]) -> Result<Backup> {
    let mut files = Vec::with_capacity(paths.len());
    // Made for the first file that's there.
    let mut folder: Option<(tempfile::TempDir, PathBuf)> = None;
    for &path in paths {
        let read_at = SystemTime::now();
        let Some(info) = discard_entry(root, path)? else {
            files.push((path.to_path_buf(), None));
            continue;
        };
        let full = crate::paths::worktree_entry(root, path)?;
        let context = || format!("couldn't copy {} for the {TRASH}", show(path));
        let (staging, into) = match folder.take() {
            Some(made) => made,
            None => {
                // Beside the worktree's Git folder, on the same disk, so
                // the Trash takes it without copying it again, and where
                // Git never sees it.
                let staging = crate::git::private_staging(root, crate::git::Staging::Copy)
                    .with_context(context)?;
                let into = staging.path().join(discard_folder_name(root));
                fs::create_dir(&into).with_context(context)?;
                (staging, into)
            }
        };
        // `worktree_entry` took it, so it's only names, and stays inside.
        let copy = into.join(path);
        make_parents(&copy)?;
        if info.is_symlink() {
            copy_link(&full, &copy).with_context(context)?;
        } else {
            // A clone on APFS and Btrfs: instant, and no extra space.
            fs::copy(&full, &copy).with_context(context)?;
        }
        // As it was before the copy, so a write during it counts too.
        files.push((path.to_path_buf(), Some(Stamp::of(&info, read_at))));
        folder = Some((staging, into));
    }
    if let Some((_staging, into)) = &folder {
        to_trash(into).with_context(|| format!("couldn't put the copies in the {TRASH}"))?;
    }
    Ok(Backup {
        root: root.to_path_buf(),
        files,
    })
}

/// `Heatblast discard api 2026-12-21 10.31.05`: what a discard's copies are
/// called in the Trash, by the worktree's folder and the local time. Dots,
/// as a colon shows as a slash in Finder. A long folder name is cut short:
/// a name can have 255 bytes at most, fewer on some disks, and the Trash
/// adds to it.
fn discard_folder_name(root: &Path) -> std::ffi::OsString {
    const LONGEST: usize = 100;
    let mut name = std::ffi::OsString::from("Heatblast discard");
    if let Some(worktree) = root.file_name() {
        name.push(" ");
        if worktree.len() <= LONGEST {
            name.push(worktree);
        } else {
            let worktree = worktree.to_string_lossy();
            let end = worktree.floor_char_boundary(LONGEST);
            name.push(worktree.get(..end).unwrap_or_default());
            name.push("\u{2026}");
        }
    }
    if let Ok(now) = jiff::Timestamp::try_from(SystemTime::now()) {
        let now = now.to_zoned(jiff::tz::TimeZone::system());
        name.push(format!(
            " {:04}-{:02}-{:02} {:02}.{:02}.{:02}",
            now.year(),
            now.month(),
            now.day(),
            now.hour(),
            now.minute(),
            now.second()
        ));
    }
    name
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

/// What tests put in the Trash: each file, by its path there, with what
/// it held, so a test can check a discard kept a copy, and where.
#[cfg(test)]
pub static TRASHED: std::sync::Mutex<Vec<(PathBuf, Vec<u8>)>> = std::sync::Mutex::new(Vec::new());

/// Tests don't fill the Trash of whoever runs them: what they delete is
/// gone for good. `moves_to_the_real_trash` tries the real thing.
#[cfg(test)]
fn to_trash(full: &Path) -> Result<()> {
    fn record(full: &Path, name: PathBuf, into: &mut Vec<(PathBuf, Vec<u8>)>) {
        if fs::symlink_metadata(full).is_ok_and(|info| info.is_dir()) {
            for entry in fs::read_dir(full).into_iter().flatten().flatten() {
                record(&entry.path(), name.join(entry.file_name()), into);
            }
        } else if let Ok(bytes) = fs::read(full) {
            into.push((name, bytes));
        }
    }
    if let Some(name) = full.file_name() {
        let mut trashed = TRASHED.lock().unwrap_or_else(|e| e.into_inner());
        record(full, PathBuf::from(name), &mut trashed);
    }
    if fs::symlink_metadata(full)?.is_dir() {
        fs::remove_dir_all(full)?;
    } else {
        fs::remove_file(full)?;
    }
    if let Some(write) = AFTER_TRASH.with(|hook| hook.borrow_mut().take()) {
        write();
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Runs once, on the test's own thread, right after the next thing
    /// reaches the Trash: an agent writing at the worst moment.
    pub static AFTER_TRASH: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
type Meddle = (&'static str, Box<dyn FnOnce()>);

#[cfg(test)]
thread_local! {
    /// Runs once, on the test's own thread, right before [`move_into`]
    /// moves the file of this name: another program at the worst moment.
    pub static BEFORE_MOVE: std::cell::RefCell<Option<Meddle>> =
        const { std::cell::RefCell::new(None) };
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

    /// Some network and FUSE disks give a file a new inode each time it's
    /// looked at, and every discard there was refused.
    #[cfg(unix)]
    #[test]
    fn a_new_inode_alone_counts_only_for_a_file_just_written() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "text").unwrap();
        let info = fs::symlink_metadata(&file).unwrap();
        let written = info.modified().unwrap();
        let renumbered = |stamp: &Stamp| Stamp {
            inode: (stamp.inode.0, stamp.inode.1 + 1),
            ..stamp.clone()
        };
        let old = Stamp::of(&info, written + Duration::from_secs(60));
        assert!(old.still(&old));
        assert!(old.still(&renumbered(&old)));
        // Just written, a file replaced within the same tick of a coarse
        // clock shows only by its inode. A clock that's behind is as unsure.
        for now in [written, written - Duration::from_secs(60)] {
            let new = Stamp::of(&info, now);
            assert!(new.still(&new));
            assert!(!new.still(&renumbered(&new)));
        }
        // Written since, whatever its age.
        let later = Stamp {
            changed: (old.changed.0, old.changed.1 + 1),
            ..old.clone()
        };
        assert!(!old.still(&later));
    }

    /// The folder's name with the date took a long worktree name past the
    /// 255 bytes a name can have, and the discard failed.
    #[test]
    fn a_long_worktree_name_is_cut_short_in_the_trash() {
        let short = discard_folder_name(Path::new("/src/api"));
        assert!(
            short
                .to_str()
                .unwrap()
                .starts_with("Heatblast discard api 20")
        );
        // Characters of three bytes, so a cut could fall inside one.
        let long = "\u{65e5}".repeat(80);
        let dir = tempfile::tempdir().unwrap();
        let name = discard_folder_name(&Path::new("/src").join(&long));
        assert!(name.len() < 200, "{}", name.len());
        fs::create_dir(dir.path().join(&name)).unwrap();
        let name = name.to_str().unwrap();
        assert!(name.contains("\u{65e5}\u{2026} 20"), "{name}");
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

    fn moves(root: &Path, paths: &[&str], folder: &str) -> (Vec<String>, String) {
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        let done = move_into(root, &paths, Path::new(folder));
        let to = done.moved.iter().map(|done| done.to.display().to_string());
        let error = done.error.map(|e| format!("{e:#}")).unwrap_or_default();
        (to.map(|to| to.replace('\\', "/")).collect(), error)
    }

    #[test]
    fn moves_go_all_together_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for folder in ["src/deep", "docs", "lib"] {
            fs::create_dir_all(root.join(folder)).unwrap();
        }
        for file in ["a", "b", "src/c", "src/deep/d", "docs/a", "lib/c"] {
            fs::write(root.join(file), file).unwrap();
        }
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();

        // One name is taken, so the other stays too, and it's said which.
        let (moved, error) = moves(root, &["a", "b"], "docs");
        assert!(moved.is_empty());
        assert_eq!(error, "Nothing was moved: docs already has a.");
        assert_eq!(
            (read("a"), read("b"), read("docs/a")),
            ("a".into(), "b".into(), "docs/a".into())
        );
        // Two of the same name can't both go.
        let (moved, error) = moves(root, &["src/c", "lib/c"], "docs");
        assert!(
            moved.is_empty() && error.contains("two of them are called c"),
            "{error}"
        );
        // A folder can't go into itself or what's in it.
        for into in ["src", "src/deep"] {
            let (moved, error) = moves(root, &["b", "src"], into);
            assert!(
                moved.is_empty() && error.contains("inside itself"),
                "{error}"
            );
        }
        // Nor anything into a folder that's gone or a file; neither is made.
        assert!(moves(root, &["b"], "gone").1.contains("isn't there"));
        assert!(!root.join("gone").exists());
        assert!(moves(root, &["b"], "a").1.contains("is a file"));
        assert!(
            moves(root, &["b", "nothing"], "docs")
                .1
                .contains("isn't there")
        );
        assert_eq!(read("b"), "b");

        // What's in a folder that's moved goes with it, once, and what's
        // there already stays.
        let (moved, error) = moves(root, &["b", "docs/a", "src", "src/c", "src/deep/d"], "docs");
        assert_eq!(
            (moved, error),
            (vec!["docs/b".into(), "docs/src".into()], String::new())
        );
        assert_eq!(
            (read("docs/src/c"), read("docs/src/deep/d")),
            ("src/c".into(), "src/deep/d".into())
        );
        // And to the top.
        assert_eq!(moves(root, &["docs/b", "docs/src"], "").0, ["b", "src"]);
        assert_eq!(names(root), ["a", "b", "docs", "lib", "src"]);
        assert_eq!(moves(root, &["a", "b"], ""), (Vec::new(), String::new()));
    }

    #[test]
    fn a_move_that_fails_partway_is_undone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("into")).unwrap();
        for file in ["a", "b", "c"] {
            fs::write(root.join(file), file).unwrap();
        }
        // An agent takes c's name after a and b have moved.
        let meddle = root.clone();
        BEFORE_MOVE.set(Some((
            "c",
            Box::new(move || fs::write(meddle.join("into/c"), "agent").unwrap()),
        )));
        let (moved, error) = moves(&root, &["a", "b", "c"], "into");
        assert!(moved.is_empty());
        assert!(
            error.starts_with("Nothing was moved") && error.contains("already exists"),
            "{error}"
        );
        assert_eq!(names(&root), ["a", "b", "c", "into"]);
        assert_eq!(fs::read_to_string(root.join("into/c")).unwrap(), "agent");

        // It takes a's old name too: a stays moved, which is said, and
        // what the agent wrote is kept.
        fs::remove_file(root.join("into/c")).unwrap();
        let meddle = root.clone();
        BEFORE_MOVE.set(Some((
            "c",
            Box::new(move || {
                fs::write(meddle.join("into/c"), "agent").unwrap();
                fs::write(meddle.join("a"), "agent").unwrap();
            }),
        )));
        let (moved, error) = moves(&root, &["a", "b", "c"], "into");
        assert_eq!(moved, ["into/a"]);
        assert!(error.contains("couldn't be put back"), "{error}");
        assert_eq!(names(&root.join("into")), ["a", "c"]);
        assert_eq!(fs::read_to_string(root.join("into/a")).unwrap(), "a");
        assert_eq!(fs::read_to_string(root.join("a")).unwrap(), "agent");
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "b");
    }

    #[test]
    fn a_move_puts_back_only_what_it_moved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("into")).unwrap();
        for file in ["a", "b"] {
            fs::write(root.join(file), file).unwrap();
        }
        // After a has moved, an agent moves it on and writes its own there,
        // and takes b's name, so b fails.
        let meddle = root.clone();
        BEFORE_MOVE.set(Some((
            "b",
            Box::new(move || {
                fs::rename(meddle.join("into/a"), meddle.join("kept")).unwrap();
                fs::write(meddle.join("into/a"), "agent's own").unwrap();
                fs::write(meddle.join("into/b"), "agent").unwrap();
            }),
        )));
        let (moved, error) = moves(&root, &["a", "b"], "into");
        assert_eq!(moved, ["into/a"]);
        assert!(!error.contains("Nothing was moved"), "{error}");
        assert!(error.contains("into/a"), "{error}");
        assert_eq!(names(&root), ["b", "into", "kept"]);
        let read = |path: &str| fs::read_to_string(root.join(path)).unwrap();
        assert_eq!(
            [read("into/a"), read("kept"), read("b")],
            ["agent's own", "a", "b"]
        );
    }

    #[test]
    fn a_move_never_makes_the_folder_it_goes_in() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        fs::create_dir(root.join("into")).unwrap();
        fs::write(root.join("a"), "a").unwrap();
        let meddle = root.clone();
        BEFORE_MOVE.set(Some((
            "a",
            Box::new(move || fs::rename(meddle.join("into"), meddle.join("elsewhere")).unwrap()),
        )));
        let (moved, error) = moves(&root, &["a"], "into");
        assert!(moved.is_empty());
        assert!(error.starts_with("Nothing was moved"), "{error}");
        assert!(error.contains("into isn't there anymore"), "{error}");
        assert_eq!(names(&root), ["a", "elsewhere"]);
        assert!(names(&root.join("elsewhere")).is_empty());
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
        fs::write(root.join("mine"), "mine").unwrap();
        for (path, folder) in [("mine", "linked"), ("linked/existing", "")] {
            let (moved, error) = moves(&root, &[path], folder);
            assert!(
                moved.is_empty() && error.contains("outside the worktree"),
                "{error}"
            );
        }
        assert!(root.join("mine").is_file() && !neighbor.join("mine").exists());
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

    #[test]
    fn a_discards_copies_go_to_the_trash_together_by_path() {
        let (_dir, repo) = crate::git::tests::repo();
        fs::create_dir_all(repo.join("src/deep")).unwrap();
        fs::write(repo.join("src/deep/together-a.rs"), "a").unwrap();
        fs::write(repo.join("together-b.rs"), "b").unwrap();
        let backup = trash_copies(
            &repo,
            &[
                Path::new("src/deep/together-a.rs"),
                Path::new("together-b.rs"),
                Path::new("together-gone.rs"),
            ],
        )
        .unwrap();
        let mut trashed: Vec<(PathBuf, Vec<u8>)> = TRASHED
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| {
                path.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("together-"))
            })
            .cloned()
            .collect();
        trashed.sort();
        // One folder, named for the worktree and when, holding each copy
        // where it was in the worktree.
        let folder = trashed[0].0.components().next().unwrap().as_os_str();
        let worktree = repo.file_name().unwrap().to_string_lossy();
        assert!(
            folder
                .to_string_lossy()
                .starts_with(&format!("Heatblast discard {worktree} 20")),
            "{folder:?}"
        );
        let folder = Path::new(folder);
        assert_eq!(
            trashed,
            [
                (folder.join("src/deep/together-a.rs"), b"a".to_vec()),
                (folder.join("together-b.rs"), b"b".to_vec()),
            ]
        );
        assert_eq!(fs::read(repo.join("together-b.rs")).unwrap(), b"b");

        // A write since, or a file made where there was none, is noticed.
        assert_eq!(backup.changed().unwrap(), None);
        fs::write(repo.join("together-gone.rs"), "new").unwrap();
        assert_eq!(
            backup.changed().unwrap(),
            Some(Path::new("together-gone.rs"))
        );
        fs::remove_file(repo.join("together-gone.rs")).unwrap();
        fs::write(repo.join("together-b.rs"), "b, then an agent's write").unwrap();
        assert_eq!(backup.changed().unwrap(), Some(Path::new("together-b.rs")));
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
