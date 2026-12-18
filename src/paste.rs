//! Copying files into a folder, for pasting in the file tree: files copied
//! in Heatblast, from any worktree, or in Finder or Explorer.
//!
//! Nothing that exists is ever overwritten. A name that's taken gets
//! ` copy`, then ` copy 2` and so on, as Finder does. The copying itself is
//! [`crate::copy`]'s: a copy appears whole or not at all, even when a file
//! with its name appears meanwhile, and links are copied as links.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};

use crate::copy::{self, Failure, TopLink};

/// Copies each of `sources` into `dir`, in order, stopping at the first
/// failure. Returns what was created, even when something failed.
pub fn paste_into(sources: &[PathBuf], dir: &Path) -> (Vec<PathBuf>, Option<anyhow::Error>) {
    let mut created = Vec::new();
    for source in sources {
        match paste_one(source, dir) {
            Ok(path) => created.push(path),
            Err(error) => return (created, Some(error)),
        }
    }
    (created, None)
}

fn paste_one(source: &Path, dir: &Path) -> Result<PathBuf> {
    let name = source
        .file_name()
        .with_context(|| format!("{} has no name to copy", crate::paths::display(source)))?;
    anyhow::ensure!(!crate::paths::reserved(name), "that name is reserved");
    let display = name.to_string_lossy().into_owned();
    // A folder can't go inside itself: it would copy forever.
    let meta = fs::symlink_metadata(source).with_context(|| format!("couldn't read {display}"))?;
    if meta.is_dir()
        && let (Ok(source), Ok(dir)) = (source.canonicalize(), dir.canonicalize())
        && dir.starts_with(&source)
    {
        bail!("couldn't paste {display}: a folder can't be copied into itself");
    }
    // Another process can take a free name before it's claimed, so try the
    // next one. Only claiming can find a name taken: everything else goes
    // inside what was just claimed.
    for _ in 0..100 {
        let target = free_name(dir, name);
        match copy::copy_new(source, &target, TopLink::Keep) {
            Ok(()) => return Ok(target),
            Err(Failure::Taken) => continue,
            Err(Failure::Io(error)) => {
                return Err(error).with_context(|| format!("couldn't paste {display}"));
            }
        }
    }
    bail!("couldn't paste {display}: no free name for it")
}

/// `name` in `dir`, or the first of `name copy`, `name copy 2`, … that
/// isn't taken. The extension stays at the end: `main copy.rs`.
pub fn free_name(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    let taken = |path: &Path| fs::symlink_metadata(path).is_ok();
    let first = dir.join(name);
    if !taken(&first) {
        return first;
    }
    let path = Path::new(name);
    // `.env` is all name; `archive.tar.gz` keeps only `.gz` apart, as Finder.
    let (stem, extension) = match (path.file_stem(), path.extension()) {
        (Some(stem), Some(extension)) => (stem.to_os_string(), Some(extension.to_os_string())),
        _ => (name.to_os_string(), None),
    };
    (1..)
        .map(|n| {
            let mut candidate: OsString = stem.clone();
            candidate.push(if n == 1 {
                " copy".to_string()
            } else {
                format!(" copy {n}")
            });
            if let Some(extension) = &extension {
                candidate.push(".");
                candidate.push(extension);
            }
            dir.join(candidate)
        })
        .find(|candidate| !taken(candidate))
        .expect("some name is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_files_and_folders_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join(".env"), "PORT=1\n").unwrap();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/deep/a.txt"), "a").unwrap();
        let into = root.join("into");
        fs::create_dir(&into).unwrap();
        fs::write(into.join("main.rs"), "mine\n").unwrap();

        let sources = [root.join("main.rs"), root.join(".env"), root.join("src")];
        let (created, error) = paste_into(&sources, &into);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            created,
            [
                into.join("main copy.rs"),
                into.join(".env"),
                into.join("src")
            ]
        );
        assert_eq!(fs::read_to_string(into.join("main.rs")).unwrap(), "mine\n");
        assert_eq!(
            fs::read_to_string(into.join("main copy.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert_eq!(
            fs::read_to_string(into.join("src/deep/a.txt")).unwrap(),
            "a"
        );

        // Pasting again counts up; a file pasted into its own folder too.
        let (created, _) = paste_into(&[root.join("main.rs")], &into);
        assert_eq!(created, [into.join("main copy 2.rs")]);
        let (created, _) = paste_into(&[root.join(".env")], root);
        assert_eq!(created, [root.join(".env copy")]);
    }

    #[test]
    fn refuses_a_folder_inside_itself() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(src.join("inner")).unwrap();
        let (created, error) = paste_into(std::slice::from_ref(&src), &src.join("inner"));
        assert!(created.is_empty());
        assert!(format!("{:#}", error.unwrap()).contains("into itself"));
        // Into its own parent is fine: that's a duplicate.
        let (created, error) = paste_into(std::slice::from_ref(&src), dir.path());
        assert!(error.is_none());
        assert_eq!(created, [dir.path().join("src copy")]);
    }

    #[cfg(unix)]
    #[test]
    fn copies_links_as_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("loop")).unwrap();
        // A link to its own folder: following it would never end.
        std::os::unix::fs::symlink("..", root.join("loop/up")).unwrap();
        let into = root.join("into");
        fs::create_dir(&into).unwrap();
        let (_, error) = paste_into(&[root.join("loop")], &into);
        assert!(error.is_none(), "{error:?}");
        assert_eq!(
            fs::read_link(into.join("loop/up")).unwrap(),
            Path::new("..")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn files_are_cloned_not_copied_byte_by_byte() {
        // A clone shares the original's blocks, so making one of a big file
        // takes no time and, until either changes, no space.
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.bin");
        let file = fs::File::create(&big).unwrap();
        file.set_len(256 * 1024 * 1024).unwrap();
        drop(file);
        let into = dir.path().join("into");
        fs::create_dir(&into).unwrap();
        let started = std::time::Instant::now();
        let (_, error) = paste_into(std::slice::from_ref(&big), &into);
        assert!(error.is_none(), "{error:?}");
        // Copying a quarter of a gigabyte byte by byte takes far longer.
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert_eq!(
            fs::metadata(into.join("big.bin")).unwrap().len(),
            256 * 1024 * 1024
        );
    }

    #[test]
    fn reports_what_was_copied_before_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a"), "a").unwrap();
        let into = dir.path().join("into");
        fs::create_dir(&into).unwrap();
        let sources = [dir.path().join("a"), dir.path().join("missing")];
        let (created, error) = paste_into(&sources, &into);
        assert_eq!(created, [into.join("a")]);
        assert!(format!("{:#}", error.unwrap()).contains("missing"));
    }
}
