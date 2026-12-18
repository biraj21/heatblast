//! Files such as `.env` that every worktree of a project should have.
//!
//! The originals live in the main worktree. Each new worktree gets a symlink
//! to them, or a copy. Either way they are added to the repository's
//! `info/exclude`, so an agent's `git add .` can't commit them: a rule like
//! `node_modules/` in `.gitignore` matches a folder but not a symlink to one.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::git;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    /// Every worktree sees the same file. Good for secrets and caches.
    #[default]
    Link,
    /// Each worktree gets its own copy. Good for a `.env` that needs a
    /// different port per worktree.
    Copy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFile {
    /// Relative to the root of the worktree, with `/` separators.
    pub path: String,
    #[serde(default)]
    pub mode: ShareMode,
}

/// Cleans up a path typed by the user, or explains why it can't be shared.
pub fn normalize(input: &str) -> Result<String> {
    let trimmed = input.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        bail!("enter a path, such as .env");
    }
    let path = Path::new(trimmed);
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => bail!("use a path inside the project, such as .env or config/local.json"),
        }
    }
    if parts.is_empty() {
        bail!("enter a path, such as .env");
    }
    if parts[0] == ".git" {
        bail!(".git can't be shared");
    }
    Ok(parts.join("/"))
}

/// What happened to one shared file in one worktree.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Linked,
    Copied,
    /// Symlinks weren't allowed (common on Windows), so it was copied.
    CopiedInstead,
    AlreadyThere,
    MissingInMain,
}

/// Gives `worktree` each shared file from `main`. Never overwrites anything.
pub fn apply(main: &Path, worktree: &Path, files: &[SharedFile]) -> Vec<(String, Result<Outcome>)> {
    files
        .iter()
        .map(|file| (file.path.clone(), apply_one(main, worktree, file)))
        .collect()
}

fn apply_one(main: &Path, worktree: &Path, file: &SharedFile) -> Result<Outcome> {
    let source = main.join(&file.path);
    let dest = worktree.join(&file.path);
    if fs::symlink_metadata(&source).is_err() {
        return Ok(Outcome::MissingInMain);
    }
    if fs::symlink_metadata(&dest).is_ok() {
        return Ok(Outcome::AlreadyThere);
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", crate::paths::display(parent)))?;
    }
    match file.mode {
        ShareMode::Copy => {
            copy_recursively(&source, &dest)?;
            Ok(Outcome::Copied)
        }
        ShareMode::Link => match symlink(&source, &dest) {
            Ok(()) => Ok(Outcome::Linked),
            Err(_) => {
                copy_recursively(&source, &dest)?;
                Ok(Outcome::CopiedInstead)
            }
        },
    }
}

#[cfg(unix)]
fn symlink(source: &Path, dest: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, dest)
}

#[cfg(windows)]
fn symlink(source: &Path, dest: &Path) -> std::io::Result<()> {
    if source.is_dir() {
        std::os::windows::fs::symlink_dir(source, dest)
    } else {
        std::os::windows::fs::symlink_file(source, dest)
    }
}

/// The links Heatblast made to `path` in `worktrees`: symlinks that point at
/// the main worktree's file. A copy, a real file someone put there, or a
/// link pointing anywhere else isn't one of them.
pub fn links_to(main: &Path, worktrees: &[PathBuf], path: &str) -> Vec<PathBuf> {
    let target = main.join(path);
    worktrees
        .iter()
        .map(|worktree| worktree.join(path))
        .filter(|link| is_link_to(link, &target))
        .collect()
}

/// Removes links found by [`links_to`]. Each is checked again just before,
/// in case something replaced it since, so only a link is ever removed and
/// never what it points to.
pub fn remove_links(main: &Path, path: &str, links: &[PathBuf]) -> Vec<(PathBuf, Result<()>)> {
    let target = main.join(path);
    links
        .iter()
        .map(|link| {
            let result = if is_link_to(link, &target) {
                remove_link(link)
                    .with_context(|| format!("could not remove {}", crate::paths::display(link)))
            } else {
                Err(anyhow::anyhow!(
                    "{} is no longer a link to the main worktree, so it was kept",
                    crate::paths::display(link)
                ))
            };
            (link.clone(), result)
        })
        .collect()
}

fn is_link_to(link: &Path, target: &Path) -> bool {
    let Ok(points_to) = fs::read_link(link) else {
        return false;
    };
    // The link holds the path it was made with. The main worktree may have
    // been reached another way since (`/var` is `/private/var` on a Mac), so
    // where both lead counts too.
    points_to == target
        || fs::canonicalize(link)
            .ok()
            .zip(fs::canonicalize(target).ok())
            .is_some_and(|(a, b)| a == b)
}

/// Removes a symlink itself. On Windows a link to a folder is removed like
/// a folder, which removes only the link; on Unix `remove_file` does both.
fn remove_link(link: &Path) -> std::io::Result<()> {
    match fs::remove_file(link) {
        Err(error) if cfg!(windows) => fs::remove_dir(link).map_err(|_| error),
        result => result,
    }
}

/// Copies a file or folder. Symlinks inside are copied as links, so a link
/// pointing outside the folder never pulls in what it points to.
fn copy_recursively(source: &Path, dest: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(source)?;
        symlink(&target, dest).or_else(|_| fs::copy(source, dest).map(|_| ()))?;
    } else if metadata.is_dir() {
        fs::create_dir(dest)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            copy_recursively(&entry.path(), &dest.join(entry.file_name()))?;
        }
    } else {
        fs::copy(source, dest)
            .with_context(|| format!("could not copy {}", crate::paths::display(source)))?;
    }
    Ok(())
}

const BLOCK_START: &str = "# >>> heatblast shared files (managed by Heatblast)";
const BLOCK_END: &str = "# <<< heatblast shared files";

/// Rewrites Heatblast's section of `info/exclude` to list `files`,
/// leaving the rest of the file alone.
pub fn update_exclude(repo: &Path, files: &[SharedFile]) -> Result<()> {
    let path = git::common_dir(repo)?.join("info").join("exclude");
    let existing = fs::read_to_string(&path).unwrap_or_default();
    let updated = replace_block(&existing, files);
    if updated != existing {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, updated)
            .with_context(|| format!("could not write {}", crate::paths::display(&path)))?;
    }
    Ok(())
}

fn replace_block(existing: &str, files: &[SharedFile]) -> String {
    let mut kept = Vec::new();
    let mut inside = false;
    for line in existing.lines() {
        if line == BLOCK_START {
            inside = true;
        } else if line == BLOCK_END {
            inside = false;
        } else if !inside {
            kept.push(line);
        }
    }
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    let mut out = kept.join("\n");
    if !files.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(BLOCK_START);
        out.push('\n');
        for file in files {
            // Leading `/` anchors to the root; no trailing `/`, so a symlink
            // to a folder matches too.
            out.push('/');
            out.push_str(&escape_pattern(&file.path));
            out.push('\n');
        }
        out.push_str(BLOCK_END);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn escape_pattern(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Turns the results of [`apply`] into a short note for the user, or `None`
/// when everything went as expected.
pub fn summarize(results: &[(String, Result<Outcome>)]) -> Option<String> {
    let mut notes = Vec::new();
    for (path, result) in results {
        match result {
            Ok(Outcome::MissingInMain) => notes.push(format!("{path} isn't in the main worktree")),
            Ok(Outcome::CopiedInstead) => notes.push(format!(
                "{path} was copied, because symlinks aren't allowed here"
            )),
            Err(error) => notes.push(format!("{path}: {error}")),
            Ok(_) => {}
        }
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};

    fn shared(path: &str, mode: ShareMode) -> SharedFile {
        SharedFile {
            path: path.into(),
            mode,
        }
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(
            normalize(" ./config/local.json ").unwrap(),
            "config/local.json"
        );
        assert_eq!(normalize("node_modules/").unwrap(), "node_modules");
        assert!(normalize("../secrets").is_err());
        assert!(normalize("/etc/passwd").is_err());
        assert!(normalize(".git/config").is_err());
        assert!(normalize("  ").is_err());
    }

    #[test]
    fn exclude_block_is_replaced_not_duplicated() {
        let before = "# user rule\n*.log\n";
        let once = replace_block(before, &[shared(".env", ShareMode::Link)]);
        let twice = replace_block(&once, &[shared("node_modules", ShareMode::Link)]);
        assert!(twice.starts_with("# user rule\n*.log\n\n"));
        assert!(twice.contains("/node_modules\n"));
        assert!(!twice.contains("/.env"));
        assert_eq!(twice.matches(BLOCK_START).count(), 1);
        assert_eq!(replace_block(&twice, &[]), before);
        assert_eq!(escape_pattern("a[1]*.txt"), "a\\[1\\]\\*.txt");
    }

    #[test]
    fn links_and_copies_into_a_worktree_and_keeps_them_out_of_git() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/index.js"), "x").unwrap();
        fs::write(repo.join("local.json"), "{}").unwrap();

        let files = vec![
            shared(".env", ShareMode::Link),
            shared("node_modules", ShareMode::Link),
            shared("local.json", ShareMode::Copy),
            shared("missing.txt", ShareMode::Link),
        ];
        update_exclude(&repo, &files).unwrap();

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        let results = apply(&repo, &worktree, &files);
        let outcomes: Vec<_> = results.iter().map(|(_, r)| r.as_ref().unwrap()).collect();
        if cfg!(unix) {
            assert_eq!(outcomes[0], &Outcome::Linked);
            assert_eq!(outcomes[1], &Outcome::Linked);
        }
        assert_eq!(outcomes[2], &Outcome::Copied);
        assert_eq!(outcomes[3], &Outcome::MissingInMain);
        assert!(summarize(&results).unwrap().contains("missing.txt"));

        assert_eq!(
            fs::read_to_string(worktree.join(".env")).unwrap(),
            "SECRET=1\n"
        );
        // Nothing shared shows up as a change, so `git add .` won't take it.
        assert_eq!(
            git::untracked_files(&worktree).unwrap(),
            Vec::<PathBuf>::new()
        );

        // Running again changes nothing.
        let again = apply(&repo, &worktree, &files);
        assert!(
            again
                .iter()
                .take(3)
                .all(|(_, r)| matches!(r, Ok(Outcome::AlreadyThere)))
        );

        // Removing the worktree deletes the links, never what they point to.
        git::remove_worktree(&repo, &worktree, false).unwrap();
        assert!(repo.join(".env").exists());
        assert!(repo.join("node_modules/pkg/index.js").exists());
        git(&repo, &["status"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_links_back_to_the_main_worktree_are_removed() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("elsewhere"), "x").unwrap();

        let make = |name: &str| {
            let worktree = git::tests::worktree_path(&repo, name);
            git::add_worktree(&repo, &worktree, name, Some("main")).unwrap();
            worktree
        };
        let (linked, copied, own, other) = (make("a"), make("b"), make("c"), make("d"));
        let link = |worktree: &Path, path: &str| {
            apply(&repo, worktree, &[shared(path, ShareMode::Link)]);
        };
        link(&linked, ".env");
        link(&linked, "node_modules");
        apply(&repo, &copied, &[shared(".env", ShareMode::Copy)]);
        fs::write(own.join(".env"), "MINE=1\n").unwrap();
        std::os::unix::fs::symlink(repo.join("elsewhere"), other.join(".env")).unwrap();

        let worktrees = vec![linked.clone(), copied.clone(), own.clone(), other.clone()];
        let found = links_to(&repo, &worktrees, ".env");
        assert_eq!(found, vec![linked.join(".env")]);

        // Something replaced the link since: it's kept.
        let stale = links_to(&repo, &worktrees, "node_modules");
        fs::remove_file(linked.join("node_modules")).unwrap();
        fs::create_dir(linked.join("node_modules")).unwrap();
        let results = remove_links(&repo, "node_modules", &stale);
        assert!(results[0].1.is_err());
        assert!(linked.join("node_modules").is_dir());

        let results = remove_links(&repo, ".env", &found);
        assert!(results.iter().all(|(_, r)| r.is_ok()));
        assert!(fs::symlink_metadata(linked.join(".env")).is_err());
        // The original and everything that wasn't a link to it are intact.
        assert_eq!(fs::read_to_string(repo.join(".env")).unwrap(), "SECRET=1\n");
        assert_eq!(
            fs::read_to_string(copied.join(".env")).unwrap(),
            "SECRET=1\n"
        );
        assert_eq!(fs::read_to_string(own.join(".env")).unwrap(), "MINE=1\n");
        assert!(fs::read_link(other.join(".env")).is_ok());
    }
}
