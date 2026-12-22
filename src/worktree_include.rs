//! `.worktreeinclude`: the files a new worktree gets its own copy of.
//!
//! It's a convention other tools follow too (Claude Code, Conductor), not
//! part of Git: a file at the root of the main worktree, in `.gitignore`
//! syntax, naming files Git ignores, such as `.env`, that a new worktree
//! should start with. A file is copied only if Git ignores it, in the main
//! worktree and in the new one: a tracked file is already there, and an
//! untracked one would show up as a change someone could commit.
//! Nothing already in the worktree is replaced.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::copy::{self, Failure, TopLink};
use crate::git;

pub const FILE: &str = ".worktreeinclude";

/// What a new `.worktreeinclude` starts as.
pub const STARTER: &str = "\
# Files Git ignores that each new worktree gets a copy of, from the main
# worktree. One pattern per line, as in .gitignore.
.env
";

/// The patterns in the main worktree's `.worktreeinclude`, without blank
/// lines and comments, or `None` when it has none.
pub fn patterns(main: &Path) -> Result<Option<Vec<String>>> {
    let path = main.join(FILE);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("couldn't read {}", crate::paths::display(&path)));
        }
    };
    Ok(Some(
        text.lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(str::to_string)
            .collect(),
    ))
}

/// Something `.worktreeinclude` names in the main worktree: a file, or a
/// folder it names whole, with the files in it Git ignores there.
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    /// Relative to the worktree.
    pub path: PathBuf,
    /// Where its files are read from: `path` in the main worktree, or where
    /// it points when it's a link to a folder.
    pub source: PathBuf,
    /// The files to copy, relative to the worktree: just `path` for a file.
    pub files: Vec<PathBuf>,
    /// It can be copied in one go where the worktree has nothing of it yet:
    /// Git ignores every file in it, and it holds no `.git` to leave out and
    /// no `.gitignore` that could change what Git ignores once it's there.
    pub whole: bool,
}

impl Entry {
    /// Where `file`, one of [`Entry::files`], is read from.
    fn source_of(&self, file: &Path) -> PathBuf {
        match file.strip_prefix(&self.path) {
            Ok(rest) if !rest.as_os_str().is_empty() => self.source.join(rest),
            _ => self.source.clone(),
        }
    }

    /// Whether it's a single file, not a folder.
    fn is_file(&self) -> bool {
        self.files.len() == 1 && self.files[0] == self.path
    }
}

/// What `.worktreeinclude` names in `main` that Git ignores there.
///
/// Whether Git ignores something is always asked file by file: asked about
/// a folder, Git says `cache/` is ignored by a rule `cache/*` though
/// `!cache/keep.txt` brings one file in it back, and says `cache` isn't
/// though every file in it is.
pub fn matching(main: &Path) -> Result<Vec<Entry>> {
    let include = main.join(FILE);
    if !include.is_file() {
        return Ok(Vec::new());
    }
    // Its patterns stand in for the ignore rules, so "ignored" here means
    // "named by it". Tracked files are left out by `--others`, and a folder
    // it names whole comes back as one `name/`.
    let exclude_from = format!("--exclude-from={}", include.to_string_lossy());
    let output = git::run_bytes(
        main,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--directory",
            &exclude_from,
        ],
    )?;
    let named: Vec<PathBuf> = git::nul_fields(&output)
        .map(|field| git::path_from_bytes(field.strip_suffix(b"/").unwrap_or(field)))
        .filter(|path| !path.as_os_str().is_empty() && path != Path::new(FILE))
        .collect();
    let scanned: Vec<Scan> = named.into_iter().map(|path| scan(main, path)).collect();
    // Git sees a link as a file, and refuses to look past it: for a link to
    // a folder, it's the link that's asked about.
    let asked: Vec<PathBuf> = scanned
        .iter()
        .flat_map(|scan| {
            if scan.linked_folder {
                vec![scan.path.clone()]
            } else {
                scan.files.clone()
            }
        })
        .collect();
    let ignored = git::ignored(main, &asked)?;
    let mut found: Vec<Entry> = scanned
        .into_iter()
        .filter_map(|scan| {
            let count = scan.files.len();
            let files: Vec<PathBuf> = if scan.linked_folder {
                if ignored.contains(&scan.path) {
                    scan.files
                } else {
                    Vec::new()
                }
            } else {
                scan.files
                    .into_iter()
                    .filter(|f| ignored.contains(f))
                    .collect()
            };
            let has_rules = files
                .iter()
                .any(|f| f.file_name().is_some_and(|n| n == ".gitignore"));
            (!files.is_empty()).then_some(Entry {
                whole: scan.clean && !has_rules && files.len() == count,
                source: scan.source,
                path: scan.path,
                files,
            })
        })
        .collect();
    found.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(found)
}

struct Scan {
    path: PathBuf,
    source: PathBuf,
    files: Vec<PathBuf>,
    /// Nothing was left out.
    clean: bool,
    linked_folder: bool,
}

/// The files at or under `path` in `root`. A link to a folder at `path`
/// itself is followed, so what it holds is seen; links inside are files
/// here, not followed. A `.git` (a repository inside) is left out, so that
/// isn't everything.
fn scan(root: &Path, path: PathBuf) -> Scan {
    let full = root.join(&path);
    let linked_folder = fs::symlink_metadata(&full).is_ok_and(|m| m.is_symlink())
        && fs::metadata(&full).is_ok_and(|m| m.is_dir());
    let source = if linked_folder {
        fs::canonicalize(&full).unwrap_or(full)
    } else {
        full
    };
    if !linked_folder && !fs::symlink_metadata(&source).is_ok_and(|m| m.is_dir()) {
        return Scan {
            files: vec![path.clone()],
            path,
            source,
            clean: true,
            linked_folder,
        };
    }
    let mut clean = true;
    let mut files = Vec::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let Ok(read) = fs::read_dir(source.join(&folder)) else {
            continue;
        };
        for item in read.flatten() {
            if crate::paths::reserved(&item.file_name()) {
                clean = false;
                continue;
            }
            let relative = folder.join(item.file_name());
            match item.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(relative),
                Ok(_) => files.push(path.join(relative)),
                Err(_) => {}
            }
        }
    }
    files.sort();
    Scan {
        path,
        source,
        files,
        clean,
        linked_folder,
    }
}

/// Copies what [`matching`] finds in `main` into each of `worktrees` that
/// doesn't have it yet. Returns what went wrong, as notes for the user; a
/// problem in one worktree doesn't stop the others.
pub fn copy_into(main: &Path, worktrees: &[PathBuf]) -> Result<Vec<String>> {
    let entries = matching(main)?;
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let mut notes = Vec::new();
    for worktree in worktrees {
        if let Err(error) = copy_entries(worktree, &entries, &mut notes) {
            notes.push(format!(
                "Couldn't copy files into {}: {error:#}",
                crate::paths::display(worktree)
            ));
        }
    }
    notes.sort();
    notes.dedup();
    Ok(notes)
}

fn is_rules(file: &Path) -> bool {
    file.file_name().is_some_and(|n| n == ".gitignore")
}

/// Copies into one worktree. Git is asked with the final rules in place
/// before anything else goes in: a `.gitignore` being copied goes first,
/// so the rest is checked against it, and one Git then sees is taken back
/// out before anything else is copied.
fn copy_entries(worktree: &Path, entries: &[Entry], notes: &mut Vec<String>) -> Result<()> {
    // Git refuses a path beyond a link, and nothing can go under a file:
    // what has either in the way in the worktree is left alone.
    let blocked = |file: &Path| {
        file.ancestors()
            .skip(1)
            .filter(|a| !a.as_os_str().is_empty())
            .any(|a| fs::symlink_metadata(worktree.join(a)).is_ok_and(|m| !m.is_dir()))
    };
    // What the worktree has already is kept; only what's missing is
    // copied, so running again fills in what a copy cut short missed.
    let missing: Vec<(&Entry, Vec<&PathBuf>)> = entries
        .iter()
        .filter(|entry| {
            let there = fs::symlink_metadata(worktree.join(&entry.path));
            !blocked(&entry.path) && there.as_ref().map_or(true, |m| m.is_dir())
        })
        .map(|entry| {
            let files = entry
                .files
                .iter()
                .filter(|f| fs::symlink_metadata(worktree.join(f)).is_err() && !blocked(f))
                .collect();
            (entry, files)
        })
        .filter(|(_, files): &(&Entry, Vec<&PathBuf>)| !files.is_empty())
        .collect();
    let asked: Vec<PathBuf> = missing
        .iter()
        .flat_map(|(_, files)| files.iter().map(|f| (*f).clone()))
        .collect();
    if asked.is_empty() {
        return Ok(());
    }

    // The rules first, each only if Git ignores it where it goes.
    let before = git::ignored(worktree, &asked)?;
    let mut placed: Vec<PathBuf> = Vec::new();
    for (entry, files) in &missing {
        for file in files.iter().filter(|f| is_rules(f) && before.contains(**f)) {
            match copy_file(entry, worktree, file) {
                Ok(()) => placed.push((*file).clone()),
                Err(error) => notes.push(format!("{}: {error:#}", file.to_string_lossy())),
            }
        }
    }
    // With them there, ask again; a rule that brings itself back is taken
    // out, which changes the rules, so ask again until none does.
    let ignored = loop {
        let now = git::ignored(worktree, &asked)?;
        let seen: Vec<PathBuf> = placed
            .iter()
            .filter(|f| !now.contains(*f))
            .cloned()
            .collect();
        if seen.is_empty() {
            break now;
        }
        for file in &seen {
            fs::remove_file(worktree.join(file)).with_context(|| {
                format!(
                    "Git sees {} once it's copied, and it couldn't be removed again",
                    file.to_string_lossy()
                )
            })?;
        }
        placed.retain(|f| !seen.contains(f));
    };

    // Each is staged, then all get their names: see `copy::Batch`.
    let mut batch: Option<copy::Batch> = None;
    let mut staged = Vec::new();
    for (entry, files) in missing {
        let passing: Vec<&PathBuf> = files
            .iter()
            .copied()
            .filter(|f| ignored.contains(*f))
            .collect();
        let skipped = files.len() - passing.len();
        if skipped > 0 {
            notes.push(skipped_note(entry, skipped));
        }
        let fresh = fs::symlink_metadata(worktree.join(&entry.path)).is_err();
        let copies: Vec<(PathBuf, &PathBuf, TopLink)> = if entry.whole && fresh && skipped == 0 {
            // One copy of the whole folder, or of what a link points to, so
            // each worktree can change its own.
            vec![(entry.source.clone(), &entry.path, TopLink::Follow)]
        } else {
            passing
                .into_iter()
                .filter(|f| !placed.contains(*f))
                .map(|f| (entry.source_of(f), f, top_link(entry)))
                .collect()
        };
        let result = copies.into_iter().try_for_each(|(source, file, top)| {
            let batch = match &mut batch {
                Some(batch) => batch,
                None => batch.insert(copy::Batch::new(worktree)?),
            };
            let copy = batch
                .stage(&source, top)
                .with_context(|| could_not_copy(&source))?;
            staged.push((entry, source, file, copy));
            Ok::<_, anyhow::Error>(())
        });
        if let Err(error) = result {
            notes.push(format!("{}: {error:#}", entry.path.to_string_lossy()));
        }
    }
    if let Some(mut batch) = batch {
        for (entry, source, file, copy) in staged {
            let placed = free_place(worktree, file).and_then(|dest| match dest {
                Some(dest) => settled(batch.place(copy, &dest), &source),
                None => Ok(()),
            });
            if let Err(error) = placed {
                notes.push(format!("{}: {error:#}", entry.path.to_string_lossy()));
            }
        }
    }
    Ok(())
}

fn skipped_note(entry: &Entry, skipped: usize) -> String {
    let shown = entry.path.to_string_lossy();
    if entry.is_file() {
        format!("{shown} wasn't copied: Git doesn't ignore it in this worktree")
    } else {
        format!(
            "{skipped} of the files in {shown} weren't copied: Git doesn't ignore them in this worktree"
        )
    }
}

/// One file of `entry`. A link inside a folder stays a link, as when the
/// folder is copied whole; a file named on its own that's a link is copied
/// as what it points to.
fn copy_file(entry: &Entry, worktree: &Path, file: &Path) -> Result<()> {
    place(&entry.source_of(file), worktree, file, top_link(entry))
}

fn top_link(entry: &Entry) -> TopLink {
    if entry.is_file() {
        TopLink::Follow
    } else {
        TopLink::Keep
    }
}

/// Copies `source` to `file` in `worktree`, unless something is there.
fn place(source: &Path, worktree: &Path, file: &Path, top: TopLink) -> Result<()> {
    match free_place(worktree, file)? {
        Some(dest) => settled(copy::copy_new(source, &dest, top), source),
        None => Ok(()),
    }
}

/// Where `file` goes in `worktree`, or `None` if something is there.
/// Folders on the way are made with the usual permissions, so a file put in
/// one can always be removed again.
fn free_place(worktree: &Path, file: &Path) -> Result<Option<PathBuf>> {
    let dest = crate::paths::worktree_entry(worktree, file)?;
    if fs::symlink_metadata(&dest).is_ok() {
        return Ok(None);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", crate::paths::display(parent)))?;
    }
    Ok(Some(dest))
}

/// How a copy of `source` went; a name taken meanwhile is left alone.
fn settled(copied: Result<(), Failure>, source: &Path) -> Result<()> {
    match copied {
        Ok(()) | Err(Failure::Taken) => Ok(()),
        Err(Failure::Io(error)) => Err(error).with_context(|| could_not_copy(source)),
    }
}

fn could_not_copy(source: &Path) -> String {
    format!("could not copy {}", crate::paths::display(source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};

    #[test]
    fn reads_patterns_without_comments() {
        let (_dir, repo) = repo();
        assert_eq!(patterns(&repo).unwrap(), None);
        fs::write(repo.join(FILE), "# env\n.env\n\n.env.*\n").unwrap();
        assert_eq!(patterns(&repo).unwrap().unwrap(), [".env", ".env.*"]);
    }

    #[test]
    fn copies_ignored_matches_and_nothing_else() {
        let (_dir, repo) = repo();
        // `repo()` ignores `.env`; these are ignored too.
        fs::write(repo.join(".gitignore"), ".env*\nnode_modules/\ncache/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore more"]);
        fs::write(
            repo.join(FILE),
            ".env*\n!.env.secret\nnode_modules/\nREADME.md\nloose.txt\n",
        )
        .unwrap();
        fs::write(repo.join(".env"), "A=1\n").unwrap();
        fs::write(repo.join(".env.local"), "B=1\n").unwrap();
        fs::write(repo.join(".env.secret"), "C=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/index.js"), "x").unwrap();
        fs::create_dir_all(repo.join("cache")).unwrap();
        fs::write(repo.join("cache/big"), "x").unwrap();
        // Untracked but not ignored: it would show up as a change.
        fs::write(repo.join("loose.txt"), "x").unwrap();

        let paths: Vec<PathBuf> = matching(&repo)
            .unwrap()
            .into_iter()
            .map(|e| e.path)
            .collect();
        assert_eq!(
            paths,
            [
                PathBuf::from(".env"),
                PathBuf::from(".env.local"),
                PathBuf::from("node_modules"),
            ]
        );

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        fs::write(worktree.join(".env.local"), "MINE=1\n").unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes.is_empty(), "{notes:?}");

        assert_eq!(fs::read_to_string(worktree.join(".env")).unwrap(), "A=1\n");
        // What the worktree had already is kept.
        assert_eq!(
            fs::read_to_string(worktree.join(".env.local")).unwrap(),
            "MINE=1\n"
        );
        assert!(worktree.join("node_modules/pkg/index.js").is_file());
        assert!(!worktree.join(".env.secret").exists());
        assert!(!worktree.join("cache").exists());
        assert!(!worktree.join("loose.txt").exists());
        assert!(git::untracked_files(&worktree).unwrap().is_empty());
    }

    #[test]
    fn skips_what_the_new_worktree_doesnt_ignore() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), ".env\n").unwrap();
        fs::write(repo.join(".env"), "A=1\n").unwrap();
        git(&repo, &["checkout", "-qb", "loud"]);
        fs::write(repo.join(".gitignore"), "").unwrap();
        git(&repo, &["commit", "-qam", "stop ignoring .env"]);
        git(&repo, &["checkout", "-q", "main"]);

        let worktree = git::tests::worktree_path(&repo, "loud-wt");
        git::add_worktree(&repo, &worktree, "loud-wt", Some("loud")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes[0].contains("doesn't ignore"), "{notes:?}");
        assert!(!worktree.join(".env").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_original_is_copied_as_a_file() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), ".env\n").unwrap();
        fs::write(repo.join(".env.development"), "PORT=1\n").unwrap();
        std::os::unix::fs::symlink(".env.development", repo.join(".env")).unwrap();
        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        let copy = worktree.join(".env");
        assert!(
            !fs::symlink_metadata(&copy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&copy).unwrap(), "PORT=1\n");
    }

    /// Rules that ignore a folder's files but bring one back: Git, asked
    /// about the folder, says it's ignored, so each file is asked about.
    #[test]
    fn a_file_the_worktree_brings_back_isnt_copied() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), "cache/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\ncache/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache"]);
        fs::create_dir_all(repo.join("cache")).unwrap();
        fs::write(repo.join("cache/keep.txt"), "k").unwrap();
        fs::write(repo.join("cache/big"), "b").unwrap();
        git(&repo, &["checkout", "-qb", "keep"]);
        fs::write(repo.join(".gitignore"), ".env\ncache/*\n!cache/keep.txt\n").unwrap();
        git(&repo, &["commit", "-qam", "keep one"]);
        git(&repo, &["checkout", "-q", "main"]);

        let worktree = git::tests::worktree_path(&repo, "keep-wt");
        git::add_worktree(&repo, &worktree, "keep-wt", Some("keep")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes[0].contains("1 of the files in cache"), "{notes:?}");
        assert!(worktree.join("cache/big").is_file());
        assert!(!worktree.join("cache/keep.txt").exists());
        assert!(git::untracked_files(&worktree).unwrap().is_empty());
    }

    /// `cache/` named whole, but `.gitignore` ignores its files, not it.
    #[test]
    fn a_folder_whose_files_are_ignored_is_copied() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), "cache/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\ncache/*\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache files"]);
        fs::create_dir_all(repo.join("cache/deep")).unwrap();
        fs::write(repo.join("cache/a"), "a").unwrap();
        fs::write(repo.join("cache/deep/b"), "b").unwrap();
        let entries = matching(&repo).unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(entries[0].whole);

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(worktree.join("cache/deep/b").is_file());
    }

    /// A link already where a folder goes is kept, and the rest is copied:
    /// Git refuses to answer about a path beyond a link.
    #[cfg(unix)]
    #[test]
    fn a_link_in_the_worktree_is_kept_and_the_rest_copied() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), ".env\nnode_modules/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\nnode_modules\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore node_modules"]);
        fs::write(repo.join(".env"), "A=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/index.js"), "x").unwrap();

        let make = |name: &str| {
            let worktree = git::tests::worktree_path(&repo, name);
            git::add_worktree(&repo, &worktree, name, Some("main")).unwrap();
            worktree
        };
        let (linked, plain) = (make("a"), make("b"));
        std::os::unix::fs::symlink(repo.join("node_modules"), linked.join("node_modules")).unwrap();
        let notes = copy_into(&repo, &[linked.clone(), plain.clone()]).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(fs::read_link(linked.join("node_modules")).is_ok());
        assert!(linked.join(".env").is_file());
        assert!(plain.join(".env").is_file());
        assert!(plain.join("node_modules/pkg/index.js").is_file());
    }

    /// A `.gitignore` copied with a folder can bring a file back that was
    /// ignored when it was checked: it's taken back out.
    #[test]
    fn a_copied_gitignore_cant_bring_a_file_back() {
        let (_dir, repo) = repo();
        // The main worktree ignores the folder whole, so Git never reads the
        // `.gitignore` inside it; the branch ignores only what's in it.
        fs::write(repo.join(FILE), "cache/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\ncache/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache"]);
        git(&repo, &["checkout", "-qb", "files"]);
        fs::write(repo.join(".gitignore"), ".env\ncache/*\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache files"]);
        git(&repo, &["checkout", "-q", "main"]);
        fs::create_dir_all(repo.join("cache")).unwrap();
        fs::write(repo.join("cache/data"), "x").unwrap();
        fs::write(repo.join("cache/other"), "y").unwrap();
        fs::write(repo.join("cache/.gitignore"), "!data\n").unwrap();

        let worktree = git::tests::worktree_path(&repo, "files-wt");
        git::add_worktree(&repo, &worktree, "files-wt", Some("files")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(!notes.is_empty());
        assert!(!worktree.join("cache/data").exists());
        assert!(worktree.join("cache/other").is_file());
        assert!(git::untracked_files(&worktree).unwrap().is_empty());
    }

    /// A repository inside a folder named whole isn't copied with it.
    #[test]
    fn a_nested_repository_isnt_copied() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), "vendor/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\nvendor/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore vendor"]);
        let inner = repo.join("vendor/lib");
        fs::create_dir_all(&inner).unwrap();
        git(&inner, &["init", "-q"]);
        fs::write(inner.join("lib.rs"), "x").unwrap();

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(worktree.join("vendor/lib/lib.rs").is_file());
        assert!(!worktree.join("vendor/lib/.git").exists());
    }

    /// A folder already there gets what it's missing, and keeps the rest.
    #[test]
    fn a_folder_already_there_is_filled_in() {
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), "cache/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\ncache/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache"]);
        fs::create_dir_all(repo.join("cache")).unwrap();
        fs::write(repo.join("cache/a"), "main a").unwrap();
        fs::write(repo.join("cache/b"), "main b").unwrap();

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        fs::create_dir_all(worktree.join("cache")).unwrap();
        fs::write(worktree.join("cache/a"), "mine").unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(
            fs::read_to_string(worktree.join("cache/a")).unwrap(),
            "mine"
        );
        assert_eq!(
            fs::read_to_string(worktree.join("cache/b")).unwrap(),
            "main b"
        );
    }

    /// The variant where taking a file back out would fail: a read-only
    /// folder. The rules are in place before the file goes in, so it never
    /// does.
    #[cfg(unix)]
    #[test]
    fn a_file_a_copied_gitignore_brings_back_never_goes_in() {
        use std::os::unix::fs::PermissionsExt;
        let (_dir, repo) = repo();
        fs::write(repo.join(FILE), "cache/\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\ncache/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore cache"]);
        git(&repo, &["checkout", "-qb", "files"]);
        // The folder's files ignored, but not the folder, so Git reads a
        // `.gitignore` in it.
        fs::write(
            repo.join(".gitignore"),
            ".env\ncache/*\n!cache/deep/\ncache/deep/*\n",
        )
        .unwrap();
        git(&repo, &["commit", "-qam", "ignore cache files"]);
        git(&repo, &["checkout", "-q", "main"]);
        fs::create_dir_all(repo.join("cache/deep")).unwrap();
        fs::write(repo.join("cache/deep/data"), "x").unwrap();
        fs::write(repo.join("cache/deep/other"), "y").unwrap();
        fs::write(repo.join("cache/deep/.gitignore"), "!data\n").unwrap();
        let read_only = fs::Permissions::from_mode(0o555);
        fs::set_permissions(repo.join("cache/deep"), read_only).unwrap();

        let worktree = git::tests::worktree_path(&repo, "files-wt");
        git::add_worktree(&repo, &worktree, "files-wt", Some("files")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        fs::set_permissions(repo.join("cache/deep"), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            notes.iter().any(|n| n.contains("1 of the files in cache")),
            "{notes:?}"
        );
        assert!(!worktree.join("cache/deep/data").exists());
        assert!(worktree.join("cache/deep/other").is_file());
        assert!(git::untracked_files(&worktree).unwrap().is_empty());
    }

    /// A link to a folder is copied as what it holds, without its `.git`.
    #[cfg(unix)]
    #[test]
    fn a_linked_repository_is_copied_without_its_git_folder() {
        let (dir, repo) = repo();
        let elsewhere = dir.path().canonicalize().unwrap().join("vendored");
        fs::create_dir_all(&elsewhere).unwrap();
        git(&elsewhere, &["init", "-q"]);
        fs::write(elsewhere.join("lib.rs"), "x").unwrap();
        std::os::unix::fs::symlink(&elsewhere, repo.join("vendor")).unwrap();
        fs::write(repo.join(FILE), "vendor\n").unwrap();
        fs::write(repo.join(".gitignore"), ".env\nvendor\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore vendor"]);

        let entries = matching(&repo).unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(!entries[0].whole);

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        let notes = copy_into(&repo, std::slice::from_ref(&worktree)).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert!(worktree.join("vendor/lib.rs").is_file());
        assert!(
            !fs::symlink_metadata(worktree.join("vendor"))
                .unwrap()
                .is_symlink()
        );
        assert!(!worktree.join("vendor/.git").exists());
    }
}
