//! Each worktree's terminals, saved so they come back the next time
//! Heatblast opens: their tabs, folders and last lines.
//!
//! One file per worktree, `terminals/<hash of its path>.json` beside
//! `config.json`. The path is kept inside the file too, and a file whose
//! path doesn't hash to its name isn't used. The folder is private to the
//! user (0700) since terminals show secrets, and each write goes to a
//! temporary file that's renamed into place, so a crash leaves the old file
//! or the new one.
//!
//! What's read is checked before anything uses it: sizes are capped, and
//! saved lines that hold anything but text and colours are dropped (see
//! `terminal::snapshot::is_safe`).

use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::agents::Running;
use crate::terminal::snapshot;

/// The version this Heatblast writes. A file from a newer one is left alone.
pub const VERSION: u32 = 1;
/// The most terminals restored for one worktree.
pub const MAX_TERMINALS: usize = 32;
/// A bigger file isn't read: 32 terminals' lines at their cap, and room.
const MAX_FILE: u64 = 12 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWorktree {
    pub version: u32,
    /// The worktree, as the workspace knows it.
    pub path: PathBuf,
    /// The main worktree of its project, so files can be pruned once that
    /// project has loaded.
    pub project: PathBuf,
    /// When it was saved, in seconds since 1970.
    pub saved_at: i64,
    /// Which terminal was the tab shown, if one was.
    #[serde(default)]
    pub shown: Option<usize>,
    /// Set if they were in two panes. A field added later: an older
    /// Heatblast shows them all in one, and one that makes no sense is
    /// left out rather than costing the file.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "readable"
    )]
    pub split: Option<SavedSplit>,
    #[serde(default)]
    pub terminals: Vec<SavedTerminal>,
}

/// Terminals in two panes, side by side.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSplit {
    /// How many are on the left: the first ones.
    pub start: usize,
    /// Which one each pane showed, or would if not for a file or a diff.
    pub left: usize,
    pub right: usize,
    /// The left pane's share of the width.
    pub share: f32,
}

impl SavedSplit {
    /// Whether it's a split of this many terminals.
    pub fn fits(&self, terminals: usize) -> bool {
        self.left < self.start && self.start <= self.right && self.right < terminals
    }
}

fn readable<'de, D>(deserializer: D) -> Result<Option<SavedSplit>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedTerminal {
    /// Its number, for its name until the shell sets one ("Terminal 2").
    pub number: usize,
    /// The shell's folder, if it could be known.
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    /// Its last lines, as `terminal::snapshot::capture` wrote them.
    #[serde(default)]
    pub lines: std::sync::Arc<str>,
    /// What it was running, to type back at its prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running: Option<Running>,
    /// The id of its own shell history (see `terminal::shell_history`).
    /// Saves from before there was one have none, and get a new one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<String>,
}

/// Where the files go: a `terminals` folder beside the config.
pub fn folder(config_path: &Path) -> PathBuf {
    config_path.with_file_name("terminals")
}

/// The file that holds `worktree`'s terminals.
pub fn file(folder: &Path, worktree: &Path) -> PathBuf {
    folder.join(format!(
        "{:016x}.json",
        crate::text::fnv1a(
            crate::text::FNV_START,
            worktree.as_os_str().as_encoded_bytes()
        )
    ))
}

/// Every saved worktree in `folder`, by path. Files that can't be read,
/// don't parse, are too big, are from a newer Heatblast or don't match their
/// name are skipped and left as they are.
#[cfg(test)]
pub fn load_all(folder: &Path) -> HashMap<PathBuf, SavedWorktree> {
    load_with_stamps(folder, |_, _| {}).0
}

pub fn load_with_stamps(
    folder: &Path,
    mut validated: impl FnMut(&Path, Stamp),
) -> (HashMap<PathBuf, SavedWorktree>, Vec<String>) {
    let mut saved = HashMap::new();
    let mut warnings = Vec::new();
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                warnings.push(format!("Couldn't read saved terminals. {error}"));
            }
            return (saved, warnings);
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        match load(&path) {
            Ok(Some((worktree, stamp))) => {
                if file(folder, &worktree.path) == path {
                    if let Some(stamp) = stamp {
                        validated(&worktree.path, stamp);
                    }
                    saved.insert(worktree.path.clone(), worktree);
                } else {
                    warnings.push(format!(
                        "The terminal save at {} belongs to a different worktree.",
                        crate::paths::display(&path)
                    ));
                }
            }
            Ok(None) => warnings.push(format!(
                "{} was saved by a newer Heatblast.",
                crate::paths::display(&path)
            )),
            Err(error) => warnings.push(format!(
                "Couldn't load saved terminals at {}. {error:#}",
                crate::paths::display(&path)
            )),
        }
    }
    (saved, warnings)
}

fn read_save(path: &Path) -> Result<(Vec<u8>, Option<Stamp>)> {
    let metadata = fs::symlink_metadata(path)?;
    anyhow::ensure!(metadata.is_file(), "not a regular terminal save");
    anyhow::ensure!(
        metadata.len() <= MAX_FILE,
        "existing terminal save exceeds the size limit"
    );
    let mut options = fs::File::options();
    options.read(true);
    // Don't follow a link or block on a FIFO swapped in after the metadata check.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let info = file.metadata()?;
    anyhow::ensure!(info.is_file(), "not a regular terminal save");
    let mut bytes = Vec::with_capacity(info.len().min(MAX_FILE) as usize);
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_FILE,
        "existing terminal save exceeds the size limit"
    );
    Ok((bytes, stamp(&info)))
}

fn load(path: &Path) -> Result<Option<(SavedWorktree, Option<Stamp>)>> {
    let (bytes, stamp) = read_save(path)?;
    let mut worktree: SavedWorktree = serde_json::from_slice(&bytes)?;
    if worktree.version > VERSION {
        return Ok(None);
    }
    worktree.terminals.truncate(MAX_TERMINALS);
    for terminal in &mut worktree.terminals {
        // Only one Heatblast could have made, so it names a file in the
        // history folder and no other.
        if terminal
            .history
            .as_deref()
            .is_some_and(|id| !crate::terminal::shell_history::is_id(id))
        {
            terminal.history = None;
        }
        if !snapshot::is_safe(&terminal.lines) {
            log::warn!(
                "dropping the saved lines of terminal {} in {}: they hold more than text",
                terminal.number,
                crate::paths::display(path)
            );
            terminal.lines = Default::default();
        } else {
            let clean = snapshot::redact(&terminal.lines);
            if clean != *terminal.lines {
                terminal.lines = clean.into();
            }
        }
        // Checked again here, and once more before typing: a session id
        // that isn't one, or a line with control characters, is dropped.
        if terminal.running.as_ref().is_some_and(|r| !r.is_valid()) {
            terminal.running = None;
        }
    }
    if worktree
        .shown
        .is_some_and(|shown| shown >= worktree.terminals.len())
    {
        worktree.shown = None;
    }
    let terminals = worktree.terminals.len();
    worktree.split = worktree.split.filter(|split| split.fits(terminals));
    Ok(Some((worktree, stamp)))
}

/// Only reuse validation for the exact file we wrote. A replacement by
/// another instance must be checked again before it can be overwritten.
#[derive(Debug, PartialEq, Eq)]
pub struct Stamp {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn stamp(info: &fs::Metadata) -> Option<Stamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    Some(Stamp {
        len: info.len(),
        modified: info.modified().ok()?,
        #[cfg(unix)]
        identity: (info.dev(), info.ino(), info.ctime(), info.ctime_nsec()),
    })
}

/// Keep malformed bytes in a private backup, named for its content so a
/// save that keeps failing after it doesn't keep another copy each time.
/// Returns the backup's path only when it's new. Copying first lets the
/// atomic replacement below leave the original intact on failure.
pub fn check_replace(
    folder: &Path,
    worktree: &Path,
    known: Option<&Stamp>,
) -> Result<Option<PathBuf>> {
    let target = file(folder, worktree);
    let info = match fs::symlink_metadata(&target) {
        Ok(info) => info,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(info.is_file(), "not a regular terminal save");
    if known.is_some() && known == stamp(&info).as_ref() {
        return Ok(None);
    }
    let (bytes, _) = read_save(&target)?;
    match serde_json::from_slice::<SavedWorktree>(&bytes) {
        Ok(existing) => {
            anyhow::ensure!(
                existing.version <= VERSION,
                "terminals saved by a newer Heatblast"
            );
            anyhow::ensure!(
                existing.path == worktree,
                "terminal save belongs to a different worktree"
            );
            return Ok(None);
        }
        Err(_) => {
            // Even a completely different tab schema can have a newer
            // version or a known owner. Check those independently.
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(version) = value.get("version") {
                    anyhow::ensure!(
                        version.as_u64().is_some_and(|v| v <= u64::from(VERSION)),
                        "newer or unknown terminal save version"
                    );
                }
                if let Some(owner) = value.get("path") {
                    anyhow::ensure!(
                        owner.as_str().map(Path::new) == Some(worktree),
                        "terminal save belongs to a different worktree"
                    );
                }
            }
        }
    }
    let stem = target.file_stem().unwrap_or_default().to_string_lossy();
    let hash = crate::text::fnv1a(crate::text::FNV_START, &bytes);
    // A collision must lead to the same fallback on every retry. Bound the
    // search and leave the original untouched if all names are occupied.
    for slot in 0..16 {
        let suffix = if slot == 0 {
            String::new()
        } else {
            format!("-{slot}")
        };
        let named = folder.join(format!("{stem}-{hash:016x}{suffix}.bad"));
        match fs::symlink_metadata(&named) {
            Ok(info) => {
                if info.is_file()
                    && info.len() == bytes.len() as u64
                    && read_save(&named)?.0 == bytes
                {
                    return Ok(None);
                }
                continue;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut backup = tempfile::Builder::new()
            .prefix(&format!("{stem}-"))
            .suffix(".bad")
            .tempfile_in(folder)?;
        backup.write_all(&bytes)?;
        backup.as_file().sync_all()?;
        backup.persist_noclobber(&named)?;
        return Ok(Some(named));
    }
    anyhow::bail!(
        "no available backup name for {}",
        crate::paths::display(&target)
    )
}

/// Only pay for a second serialization if JSON escaping pushed a save
/// over budget. Remove the oldest complete line of the biggest tab until it
/// fits, so a small tab keeps its lines while one huge tab is over.
fn encode(worktree: &SavedWorktree, limit: usize) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(worktree)?;
    if bytes.len() <= limit {
        return Ok(bytes);
    }
    let mut excess = bytes.len() - limit;
    drop(bytes);
    // What each tab's lines take in the JSON, without the quotes around
    // them. Escaping is per character, so a line's share adds up exactly.
    let escaped = |text: &str| -> Result<usize> { Ok(serde_json::to_vec(text)?.len() - 2) };
    let mut tails = worktree
        .terminals
        .iter()
        .map(|t| Ok((&*t.lines, escaped(&t.lines)?)))
        .collect::<Result<Vec<(&str, usize)>>>()?;
    while excess > 0 {
        let Some((tail, size)) = tails
            .iter_mut()
            .filter(|(tail, _)| !tail.is_empty())
            .max_by_key(|(_, size)| *size)
        else {
            anyhow::bail!("terminal metadata alone exceeds the file size limit");
        };
        let len = tail.find('\n').map_or(tail.len(), |n| n + 1);
        let cost = escaped(&tail[..len])?;
        excess = excess.saturating_sub(cost);
        *size -= cost;
        *tail = &tail[len..];
    }
    let mut trimmed = worktree.clone();
    for (tab, (tail, _)) in trimmed.terminals.iter_mut().zip(tails) {
        if tab.lines.len() != tail.len() {
            tab.lines = tail.into();
        }
    }
    Ok(serde_json::to_vec(&trimmed)?)
}

/// Writes `worktree`'s file, replacing what was there.
pub fn save(folder: &Path, worktree: &SavedWorktree) -> Result<Option<Stamp>> {
    crate::safe_write::private_folder(folder)?;
    let target = file(folder, &worktree.path);
    let text = encode(worktree, MAX_FILE as usize)?;
    let mut temp = tempfile::Builder::new()
        .prefix(".saving-")
        .tempfile_in(folder)
        .with_context(|| format!("couldn't save in {}", crate::paths::display(folder)))?;
    temp.write_all(&text)?;
    temp.as_file().sync_all()?;
    let written = temp
        .persist(&target)
        .with_context(|| format!("couldn't save {}", crate::paths::display(&target)))?;
    // Or a power cut could bring back the older save.
    crate::safe_write::sync_folder(folder);
    Ok(written.metadata().ok().and_then(|info| stamp(&info)))
}

/// Deletes `worktree`'s file, if it has one.
pub fn remove(folder: &Path, worktree: &Path) -> Result<()> {
    match fs::remove_file(file(folder, worktree)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// A worktree's folder is really gone: not there, while the folder it was
/// in is. On a disk that isn't mounted, or a network share that's away,
/// the folder above it is missing too, so its saved terminals are kept
/// until the disk is back. A folder that can't be read for now isn't gone.
pub fn is_gone(path: &Path) -> bool {
    let missing =
        matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    missing
        && path
            .parent()
            .is_some_and(|parent| fs::metadata(parent).is_ok_and(|m| m.is_dir()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worktree(path: &str) -> SavedWorktree {
        SavedWorktree {
            version: VERSION,
            path: path.into(),
            project: "/src/app".into(),
            saved_at: 1_797_000_000,
            shown: Some(1),
            split: None,
            terminals: vec![
                SavedTerminal {
                    history: None,
                    number: 1,
                    cwd: Some("/src/app/web".into()),
                    lines: "\x1b[0;1mhello\x1b[0m\r\n".into(),
                    running: Some(Running::Command {
                        line: "pnpm run dev".into(),
                    }),
                },
                SavedTerminal {
                    history: None,
                    number: 3,
                    cwd: None,
                    lines: Default::default(),
                    running: None,
                },
            ],
        }
    }

    #[test]
    fn colourful_saves_trim_only_oldest_lines_and_keep_all_tabs() {
        let mut saved = worktree("/large");
        let mut tab = saved.terminals.remove(0);
        let colourful = "\x1b[0;31mx\x1b[0;32my".repeat(80) + "\x1b[0m\r\n";
        tab.lines = format!("oldest\r\n{}newest\r\n", colourful.repeat(200)).into();
        assert!(snapshot::is_safe(&tab.lines));
        saved.terminals = vec![tab; MAX_TERMINALS];
        saved.shown = Some(31);
        let bytes = encode(&saved, MAX_FILE as usize).unwrap();
        assert!(bytes.len() <= MAX_FILE as usize);
        let mut got: SavedWorktree = serde_json::from_slice(&bytes).unwrap();
        for (tab, original) in got.terminals.iter_mut().zip(&saved.terminals) {
            assert!(!tab.lines.contains("oldest"));
            assert!(tab.lines.ends_with("newest\r\n"));
            assert!(snapshot::is_safe(&tab.lines));
            tab.lines = original.lines.clone();
        }
        assert_eq!(got, saved);
    }

    #[test]
    fn the_biggest_tab_is_trimmed_first() {
        let mut saved = worktree("/large");
        saved.terminals[1].lines = "small\r\n".into();
        let big: String = (0..100)
            .map(|i| format!("{i:03}{}\r\n", "x".repeat(100)))
            .collect();
        saved.terminals[0].lines = big.as_str().into();
        let full = serde_json::to_vec(&saved).unwrap().len();
        let bytes = encode(&saved, full - 500).unwrap();
        assert!(bytes.len() <= full - 500);
        let got: SavedWorktree = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(&*got.terminals[1].lines, "small\r\n");
        let kept = &*got.terminals[0].lines;
        assert!(big.ends_with(kept) && kept.len() < big.len());
        // Only whole lines go, oldest first.
        assert_eq!(kept.len() % 105, 0);
    }

    #[test]
    fn a_damaged_save_is_kept_aside_once() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let worktree = Path::new("/w");
        fs::write(file(folder, worktree), b"{damaged").unwrap();
        let kept = check_replace(folder, worktree, None).unwrap().unwrap();
        assert_eq!(fs::read(&kept).unwrap(), b"{damaged");
        // The save after it failed, say: trying again keeps no second copy.
        assert_eq!(check_replace(folder, worktree, None).unwrap(), None);
        let backups = fs::read_dir(folder)
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "bad"))
            .count();
        assert_eq!(backups, 1);
        // Damaged differently, it's kept too.
        fs::write(file(folder, worktree), b"{other").unwrap();
        assert!(check_replace(folder, worktree, None).unwrap().is_some());
    }

    #[test]
    fn backup_collisions_reuse_a_safe_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let root = Path::new("/w");
        let original = file(folder, root);
        fs::write(&original, b"{damaged").unwrap();
        let backup = || check_replace(folder, root, None).unwrap();
        let first = backup().unwrap();
        fs::write(&first, b"{another").unwrap();
        let second = backup().unwrap();
        assert_eq!(backup(), None);
        assert_eq!(fs::read(first).unwrap(), b"{another");
        fs::File::create(&second)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        let third = backup().unwrap();
        assert_eq!(backup(), None);
        assert_eq!(fs::metadata(second).unwrap().len(), MAX_FILE + 1);
        assert_eq!(fs::read(third).unwrap(), b"{damaged");
        assert_eq!(fs::read(original).unwrap(), b"{damaged");
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_the_damaged_save_is_not_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let root = Path::new("/w");
        let original = file(folder, root);
        fs::write(&original, b"{damaged").unwrap();
        let backup = || check_replace(folder, root, None).unwrap();
        let first = backup().unwrap();
        fs::remove_file(&first).unwrap();
        std::os::unix::fs::symlink(&original, &first).unwrap();
        let kept = backup().unwrap();
        assert_eq!(backup(), None);
        fs::remove_file(original).unwrap();
        assert_eq!(fs::read(kept).unwrap(), b"{damaged");
        assert!(first.is_symlink());
    }

    /// The terminals come back whatever the split says: with none, as older
    /// versions save them, or one that's damaged or doesn't fit.
    #[test]
    fn a_split_never_costs_the_terminals() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let path = Path::new("/w");
        let mut saved = worktree("/w");
        save(folder, &saved).unwrap();
        let text = fs::read_to_string(file(folder, path)).unwrap();
        assert!(!text.contains("split"), "as an older version wrote it");
        assert_eq!(load_all(folder)[path], saved);

        saved.split = Some(SavedSplit {
            start: 1,
            left: 0,
            right: 1,
            share: 0.3,
        });
        save(folder, &saved).unwrap();
        assert_eq!(load_all(folder)[path], saved);
        let good = fs::read_to_string(file(folder, path)).unwrap();
        let split = r#""split":{"start":1,"left":0,"right":1,"share":0.3}"#;
        assert_eq!(good.matches(split).count(), 1, "{good}");
        saved.split = None;
        for bad in [
            "null",
            "7",
            "\"left\"",
            "{}",
            r#"{"start":1,"left":0,"right":1}"#,
            r#"{"start":-1,"left":0,"right":1,"share":0.5}"#,
            r#"{"start":0,"left":0,"right":1,"share":0.5}"#,
            r#"{"start":1,"left":1,"right":1,"share":0.5}"#,
            r#"{"start":1,"left":0,"right":2,"share":0.5}"#,
            r#"{"start":2,"left":0,"right":1,"share":0.5}"#,
            r#"{"start":1,"left":0,"right":1,"share":null}"#,
        ] {
            let text = good.replace(split, &format!(r#""split":{bad}"#));
            fs::write(file(folder, path), text).unwrap();
            assert_eq!(load_all(folder)[path], saved, "{bad}");
            assert_eq!(check_replace(folder, path, None).unwrap(), None, "{bad}");
        }
    }

    #[test]
    fn round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("terminals");
        let saved = worktree("/src/app-feat");
        save(&folder, &saved).unwrap();
        let loaded = load_all(&folder);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[Path::new("/src/app-feat")], saved);

        remove(&folder, Path::new("/src/app-feat")).unwrap();
        assert!(load_all(&folder).is_empty());
        // Removing what isn't there is fine.
        remove(&folder, Path::new("/src/app-feat")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_folder_and_files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("terminals");
        save(&folder, &worktree("/a")).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&file(&folder, Path::new("/a"))), 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_made_public_is_private_again_at_the_next_save() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("terminals");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        save(&folder, &worktree("/a")).unwrap();
        let mode = fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_worktree_on_a_disk_not_mounted_isnt_gone() {
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("app-feat");
        fs::create_dir(&worktree).unwrap();
        assert!(!is_gone(&worktree));
        fs::remove_dir(&worktree).unwrap();
        assert!(is_gone(&worktree));
        // As `/Volumes/External/app-feat` looks with the disk unplugged.
        assert!(!is_gone(&dir.path().join("External/app-feat")));
    }

    #[test]
    fn names_differ_by_path_and_never_change() {
        let folder = Path::new("/x");
        assert_ne!(file(folder, Path::new("/a")), file(folder, Path::new("/b")));
        // FNV-1a of "/a", worked out separately: a change here would orphan
        // everyone's saved terminals.
        assert_eq!(
            file(folder, Path::new("/a")),
            folder.join(format!("{:016x}.json", 0x07d6_6707_b49c_d92du64))
        );
    }

    #[test]
    fn skips_files_that_dont_match_or_are_newer() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        // Named for /a, holding /b: a copied or tampered file.
        let moved = worktree("/b");
        fs::write(
            file(folder, Path::new("/a")),
            serde_json::to_vec(&moved).unwrap(),
        )
        .unwrap();
        let mut newer = worktree("/c");
        newer.version = VERSION + 1;
        save(folder, &newer).unwrap();
        fs::write(folder.join("broken.json"), "{").unwrap();
        assert!(load_all(folder).is_empty());
    }

    #[test]
    fn unsafe_lines_and_bad_indexes_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let mut saved = worktree("/a");
        saved.terminals[0].lines = "hi\x1b[6n".into();
        saved.terminals[0].running = Some(Running::Agent {
            agent: crate::agents::Agent::Claude,
            session: Some("$(rm -rf ~)".into()),
            flags: Vec::new(),
            home: None,
            program: None,
            interpreter: None,
        });
        saved.shown = Some(7);
        save(folder, &saved).unwrap();
        let loaded = &load_all(folder)[Path::new("/a")];
        assert_eq!(&*loaded.terminals[0].lines, "");
        assert_eq!(loaded.terminals[0].running, None);
        assert_eq!(loaded.terminals[0].number, 1);
        assert_eq!(loaded.shown, None);
    }

    #[test]
    fn too_many_terminals_are_cut() {
        let dir = tempfile::tempdir().unwrap();
        let mut saved = worktree("/a");
        saved.terminals = (0..100)
            .map(|number| SavedTerminal {
                history: None,
                number,
                cwd: None,
                lines: Default::default(),
                running: None,
            })
            .collect();
        save(dir.path(), &saved).unwrap();
        assert_eq!(
            load_all(dir.path())[Path::new("/a")].terminals.len(),
            MAX_TERMINALS
        );
    }
}
