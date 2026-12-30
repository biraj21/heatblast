//! Finds the Git repositories in a plain folder someone is adding, so they
//! can be added with it, and whose they mostly are.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::{avatars, git, paths};

/// How far down it looks: the folder's own folders, and theirs.
const DEPTH: usize = 2;

/// A repository found in the folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    /// Its main worktree, which is what adding it as a project takes.
    pub root: PathBuf,
    /// Its path from the folder, such as `backup/app`.
    pub name: String,
    /// The GitHub user or organisation it belongs to, if it's there.
    pub owner: Option<String>,
}

/// The repositories in `folder`, by name. Nothing inside a repository is
/// looked at, and a linked worktree counts as the repository it's of. It
/// stops early once `wanted` says no.
pub fn scan(folder: &Path, wanted: impl Fn() -> bool) -> Result<Vec<Found>> {
    let mut places = Vec::new();
    look_in(folder, DEPTH, &mut places)
        .with_context(|| format!("couldn't read {}", paths::display(folder)))?;
    let mut found: Vec<Found> = Vec::new();
    for place in places {
        if !wanted() {
            break;
        }
        // One that Git can't read isn't one to add.
        let Ok(root) = git::main_worktree(&place) else {
            continue;
        };
        if found.iter().any(|repo| repo.root == root) {
            continue;
        }
        // One of its worktrees may be in here and the repository elsewhere.
        let name = paths::display(root.strip_prefix(folder).unwrap_or(&root));
        let owner =
            git::origin_url(&root).and_then(|url| avatars::github_owner(&url, avatars::ssh_host));
        found.push(Found { root, name, owner });
    }
    found.sort_by_cached_key(|repo| repo.name.to_lowercase());
    Ok(found)
}

/// Adds what look like repositories in `folder` to `places`, looking `depth`
/// levels down. Links aren't followed, so it can't go round in circles.
fn look_in(folder: &Path, depth: usize, places: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)?.flatten() {
        let name = entry.file_name();
        let skip = name.to_string_lossy().starts_with('.') || name == "node_modules";
        if skip || !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        let has = |name: &str| std::fs::symlink_metadata(path.join(name)).is_ok();
        // A bare one, such as a mirror, has what's in a `.git` itself.
        if has(".git") || ["HEAD", "objects", "refs"].into_iter().all(has) {
            places.push(path);
        } else if depth > 1 {
            // One that can't be read is passed over.
            let _ = look_in(&path, depth - 1, places);
        }
    }
    Ok(())
}

/// The owner more of the repositories belong to than any other. `None` when
/// two have as many, or none is on GitHub.
pub fn main_owner(found: &[Found]) -> Option<String> {
    let mut counts: HashMap<String, (usize, &str)> = HashMap::new();
    for owner in found.iter().filter_map(|repo| repo.owner.as_deref()) {
        // GitHub ignores case.
        counts.entry(owner.to_lowercase()).or_insert((0, owner)).0 += 1;
    }
    let most = counts.values().map(|(count, _)| *count).max()?;
    let mut leading = counts.values().filter(|(count, _)| *count == most);
    let (_, owner) = leading.next()?;
    leading.next().is_none().then(|| owner.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git as run_git, repo};

    #[test]
    fn finds_repositories_two_levels_down() {
        let (dir, app) = repo();
        let folder = dir.path().canonicalize().unwrap();
        run_git(
            &app,
            &["remote", "add", "origin", "git@github.com:Acme/app.git"],
        );
        let copy = |to: &str| {
            let to = folder.join(to);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            run_git(
                &folder,
                &["clone", "-q", app.to_str().unwrap(), to.to_str().unwrap()],
            );
        };
        copy("Backup/old");
        // Too deep, hidden, in `node_modules` and in another repository.
        copy("a/b/deep");
        copy(".hidden/repo");
        copy("node_modules/dep");
        copy("app/inner");
        // A linked worktree is the repository again.
        run_git(&app, &["worktree", "add", "-q", "../feat", "-b", "feat"]);
        // Not repositories, whatever they look like.
        std::fs::create_dir_all(folder.join("broken/.git")).unwrap();
        for part in ["objects", "refs"] {
            std::fs::create_dir_all(folder.join("lookalike").join(part)).unwrap();
        }
        std::fs::write(folder.join("lookalike/HEAD"), "").unwrap();
        // One without files of its own.
        let bare = folder.join("mirrors/app.git");
        std::fs::create_dir_all(bare.parent().unwrap()).unwrap();
        let (from, to) = (app.to_str().unwrap(), bare.to_str().unwrap());
        run_git(&folder, &["clone", "-q", "--mirror", from, to]);

        let found = scan(&folder, || true).unwrap();
        let names: Vec<_> = found.iter().map(|repo| repo.name.as_str()).collect();
        assert_eq!(names, ["app", "Backup/old", "mirrors/app.git"]);
        assert_eq!(found[0].root, app);
        assert_eq!(found[0].owner.as_deref(), Some("Acme"));
        assert_eq!(found[1].owner, None);
        assert_eq!(found[2].root, bare);

        assert_eq!(scan(&folder, || false).unwrap(), []);
        assert!(scan(&folder.join("gone"), || true).is_err());
    }

    #[test]
    fn the_main_owner_is_the_one_with_most() {
        let owner = |owners: &[&str]| {
            let found: Vec<Found> = owners
                .iter()
                .map(|owner| Found {
                    root: PathBuf::new(),
                    name: String::new(),
                    owner: (!owner.is_empty()).then(|| owner.to_string()),
                })
                .collect();
            main_owner(&found)
        };
        assert_eq!(
            owner(&["acme", "me", "acme", "", "", ""]).as_deref(),
            Some("acme")
        );
        assert_eq!(owner(&["Acme", "acme", "me"]).as_deref(), Some("Acme"));
        assert_eq!(owner(&["acme", "me"]), None);
        assert_eq!(owner(&["", ""]), None);
        assert_eq!(owner(&[]), None);
    }
}
