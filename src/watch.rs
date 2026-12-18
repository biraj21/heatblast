//! Knowing when a worktree changed, instead of asking Git every few seconds.
//!
//! The operating system reports changes under each watched folder (FSEvents
//! on macOS, inotify on Linux, ReadDirectoryChangesW on Windows, all through
//! the `notify` crate). [`Places`] turns each changed path into the worktree
//! it belongs to, or into "Git's own state changed" for paths inside a
//! repository's `.git` folder, which is how new worktrees, commits and
//! branch switches made outside Heatblast are noticed.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use futures::channel::mpsc::UnboundedSender;
use notify::{Config, Event, EventKindMask, PathOp, RecommendedWatcher, Watcher};

pub enum WatchEvent {
    Paths {
        paths: Vec<PathBuf>,
        membership: bool,
    },
    /// Events were lost (the system's queue overflowed), so anything may
    /// have changed.
    Rescan,
    /// Some folders can't be watched (on Linux, past inotify's limit), so
    /// only the slow poll notices changes in them.
    Limited(notify::Error),
}

/// The folders being watched. Each is watched recursively.
pub struct FileWatcher {
    watcher: Option<RecommendedWatcher>,
    watched: BTreeSet<PathBuf>,
}

impl FileWatcher {
    /// A watcher that sends what changed to `events`. If the system has no
    /// watcher to offer, it watches nothing and the slow poll does the work.
    pub fn new(events: UnboundedSender<WatchEvent>) -> (Self, Option<notify::Error>) {
        let handler = move |result: notify::Result<Event>| {
            let event = match result {
                Ok(event) if event.need_rescan() => WatchEvent::Rescan,
                Ok(event) => WatchEvent::Paths {
                    membership: !matches!(
                        event.kind,
                        notify::EventKind::Modify(
                            notify::event::ModifyKind::Data(_)
                                | notify::event::ModifyKind::Metadata(_)
                        )
                    ),
                    paths: event.paths,
                },
                // An error says one watch failed (on Linux, often a folder
                // past inotify's limit), not that events were lost: what it
                // names is looked at again, and the slow poll covers what
                // can't be watched. Taking every error as lost events would
                // refresh everything on each one.
                Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
                    WatchEvent::Limited(error)
                }
                Err(error) => {
                    log::debug!("file watcher: {error}");
                    if error.paths.is_empty() {
                        return;
                    }
                    WatchEvent::Paths {
                        paths: error.paths,
                        membership: true,
                    }
                }
            };
            let _ = events.unbounded_send(event);
        };
        // Only changes, never reads: Git reading files during a refresh must
        // not look like a change, or every refresh would cause another.
        let config = Config::default().with_event_kinds(EventKindMask::CORE);
        match RecommendedWatcher::new(handler, config) {
            Ok(watcher) => (
                Self {
                    watcher: Some(watcher),
                    watched: BTreeSet::new(),
                },
                None,
            ),
            Err(error) => (
                Self {
                    watcher: None,
                    watched: BTreeSet::new(),
                },
                Some(error),
            ),
        }
    }

    /// Watches exactly `folders`, adding and removing watches as needed.
    pub fn watch_only(&mut self, folders: BTreeSet<PathBuf>) -> Result<(), notify::Error> {
        let Some(watcher) = self.watcher.as_mut() else {
            return Ok(());
        };
        let mut ops = Vec::new();
        for gone in self.watched.difference(&folders) {
            ops.push(PathOp::unwatch(gone.clone()));
        }
        // A folder that doesn't exist (a worktree deleted by hand) can't be
        // watched; the next refresh notices it's gone.
        let added: Vec<PathBuf> = folders
            .difference(&self.watched)
            .filter(|path| path.is_dir())
            .cloned()
            .collect();
        for path in &added {
            ops.push(PathOp::watch_recursive(path.clone()));
        }
        if ops.is_empty() {
            return Ok(());
        }
        let result = watcher.update_paths(ops);
        // Whatever happened, remember what is actually watched now.
        self.watched = watcher
            .watched_paths()
            .map(|paths| paths.into_iter().map(|w| w.path).collect())
            .unwrap_or_else(|_| {
                folders
                    .intersection(&self.watched)
                    .cloned()
                    .chain(added)
                    .collect()
            });
        result.map_err(|error| error.source)
    }
}

/// What a changed path means.
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    /// A file in a worktree, relative to it.
    File {
        worktree: PathBuf,
        relative: PathBuf,
    },
    /// Git's own state (refs, HEAD, the list of worktrees) in a project.
    Git { project: PathBuf },
    /// What a worktree has staged: its index.
    Index { worktree: PathBuf },
    /// A shallow clone gained or lost history without HEAD changing.
    Shallow { project: PathBuf },
    /// The ignore rules every worktree of a project shares, in
    /// `info/exclude`.
    Exclude { project: PathBuf },
}

/// Where each worktree and `.git` folder is, so a changed path can be
/// traced back to one. A folder can be reached by several spellings
/// (`/var` and `/private/var` on macOS), and events may use any of them, so
/// each is registered under all it has.
#[derive(Default)]
pub struct Places {
    /// Longest first, so a worktree inside another folder wins.
    entries: Vec<(PathBuf, Place)>,
}

#[derive(Clone)]
enum Place {
    Worktree(PathBuf),
    /// A project's shared `.git` folder, which is also the main worktree's.
    GitDir(PathBuf),
    /// A linked worktree's own folder inside it, `worktrees/<name>`: its
    /// HEAD and index.
    WorktreeGitDir {
        worktree: PathBuf,
        project: PathBuf,
    },
}

impl Places {
    /// A worktree, named by Git's spelling of its path, in `project`.
    pub fn add_worktree(&mut self, path: &Path, project: &Path) {
        self.add(path, Place::Worktree(path.to_path_buf()));
        if let Some(git_dir) = linked_git_dir(path) {
            self.add(
                &git_dir,
                Place::WorktreeGitDir {
                    worktree: path.to_path_buf(),
                    project: project.to_path_buf(),
                },
            );
        }
    }

    /// A project's shared `.git` folder.
    pub fn add_git_dir(&mut self, git_dir: &Path, project: &Path) {
        self.add(git_dir, Place::GitDir(project.to_path_buf()));
    }

    fn add(&mut self, path: &Path, place: Place) {
        let mut spellings = vec![path.to_path_buf()];
        if let Ok(real) = path.canonicalize()
            && real != path
        {
            spellings.push(real);
        }
        for spelling in spellings {
            self.entries.push((spelling, place.clone()));
        }
        self.entries
            .sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    }

    pub fn classify(&self, path: &Path) -> Option<Change> {
        let (relative, place) = self
            .entries
            .iter()
            .find_map(|(root, place)| Some((path.strip_prefix(root).ok()?, place)))?;
        match place {
            // The index here is the main worktree's.
            Place::GitDir(project)
                if [Path::new("index"), Path::new("info/sparse-checkout")].contains(&relative) =>
            {
                Some(Change::Index {
                    worktree: project.clone(),
                })
            }
            Place::GitDir(project) if relative == Path::new("shallow") => Some(Change::Shallow {
                project: project.clone(),
            }),
            Place::GitDir(project) if relative == Path::new("info/exclude") => {
                Some(Change::Exclude {
                    project: project.clone(),
                })
            }
            Place::GitDir(project) => git_state_changed(relative).then(|| Change::Git {
                project: project.clone(),
            }),
            Place::WorktreeGitDir { worktree, project } => {
                if [Path::new("index"), Path::new("info/sparse-checkout")].contains(&relative) {
                    Some(Change::Index {
                        worktree: worktree.clone(),
                    })
                } else {
                    git_state_changed(&Path::new("worktrees/x").join(relative)).then(|| {
                        Change::Git {
                            project: project.clone(),
                        }
                    })
                }
            }
            Place::Worktree(worktree) => {
                // A linked worktree's `.git` is a file pointing at its real
                // Git folder; touching it says nothing about the files.
                if relative.as_os_str().is_empty() || relative == Path::new(".git") {
                    return None;
                }
                Some(Change::File {
                    worktree: worktree.clone(),
                    relative: relative.to_path_buf(),
                })
            }
        }
    }
}

/// The folder Git keeps a linked worktree's own state in, from the `.git`
/// file at its top (`gitdir: /repo/.git/worktrees/feat`). The main
/// worktree's `.git` is a folder, and has none.
fn linked_git_dir(worktree: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let dir = text.strip_prefix("gitdir:")?.trim();
    Some(worktree.join(dir))
}

/// Whether a change inside `.git` can change what Heatblast shows: branches
/// moving, HEAD switching, worktrees coming and going. Objects, logs and
/// lock files churn constantly and don't; the index and ignore rules are
/// told apart by [`Places::classify`].
///
/// Refs are files under `refs/` and in `packed-refs`, or, in a repository
/// that stores them as a reftable (Git 3's default), the tables under
/// `reftable/`, which hold each worktree's HEAD too.
pub fn git_state_changed(relative: &Path) -> bool {
    let parts: Vec<&str> = relative
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => part.to_str(),
            _ => None,
        })
        .collect();
    if parts.last().is_some_and(|name| name.ends_with(".lock")) {
        return false;
    }
    match parts.as_slice() {
        ["HEAD"] | ["packed-refs"] | ["refs", ..] | ["reftable", ..] => true,
        ["info", "exclude"] => true,
        // A worktree added, removed, locked or switched to another branch.
        ["worktrees"] | ["worktrees", _] => true,
        ["worktrees", _, "HEAD" | "locked" | "gitdir"] => true,
        ["worktrees", _, "refs" | "reftable", ..] => true,
        _ => false,
    }
}

/// Every folder above `relative`, nearest last: `a/b/c.txt` gives `a` and
/// `a/b`. A path inside an ignored folder is ignored, so these are what to
/// ask Git about to learn which folders can be skipped from then on.
pub fn ancestors(relative: &Path) -> impl Iterator<Item = &Path> {
    let mut all: Vec<&Path> = relative
        .ancestors()
        .skip(1)
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    all.reverse();
    all.into_iter()
}

/// Whether `relative` is in `ignored`, or inside a folder that is.
pub fn is_ignored(ignored: &std::collections::HashSet<PathBuf>, relative: &Path) -> bool {
    ignored.contains(relative) || ancestors(relative).any(|folder| ignored.contains(folder))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_traced_to_their_worktree_or_git_folder() {
        let mut places = Places::default();
        let app = Path::new("/src/app");
        places.add_worktree(app, app);
        places.add_git_dir(Path::new("/src/app/.git"), app);
        // A worktree that lives inside the main one.
        places.add_worktree(Path::new("/src/app/.claude/worktrees/x"), app);
        places.add_worktree(Path::new("/src/app.worktrees/feat"), app);

        let file = |worktree: &str, relative: &str| {
            Some(Change::File {
                worktree: worktree.into(),
                relative: relative.into(),
            })
        };
        assert_eq!(
            places.classify(Path::new("/src/app/src/main.rs")),
            file("/src/app", "src/main.rs")
        );
        assert_eq!(
            places.classify(Path::new("/src/app/.claude/worktrees/x/a.txt")),
            file("/src/app/.claude/worktrees/x", "a.txt")
        );
        assert_eq!(
            places.classify(Path::new("/src/app.worktrees/feat/b.txt")),
            file("/src/app.worktrees/feat", "b.txt")
        );
        let git = Some(Change::Git {
            project: "/src/app".into(),
        });
        assert_eq!(
            places.classify(Path::new("/src/app/.git/refs/heads/main")),
            git
        );
        assert_eq!(
            places.classify(Path::new("/src/app/.git/objects/ab/cdef")),
            None
        );
        assert_eq!(
            places.classify(Path::new("/src/app/.git/index")),
            Some(Change::Index {
                worktree: app.into()
            })
        );
        assert_eq!(
            places.classify(Path::new("/src/app/.git/info/exclude")),
            Some(Change::Exclude {
                project: app.into()
            })
        );
        assert_eq!(
            places.classify(Path::new("/src/app.worktrees/feat/.git")),
            None
        );
        assert_eq!(places.classify(Path::new("/elsewhere/file")), None);
    }

    #[test]
    fn only_git_state_that_matters_counts() {
        let yes = [
            "HEAD",
            "packed-refs",
            "refs/heads/feat/x",
            "refs/remotes/origin/main",
        ];
        let more_yes = [
            "worktrees/feat",
            "worktrees/feat/HEAD",
            "worktrees/feat/locked",
            "info/exclude",
            "reftable/tables.list",
            "reftable/0x000000000001-0x000000000002-5c3e0d0a.ref",
            "worktrees/feat/reftable/tables.list",
        ];
        for path in yes.iter().chain(&more_yes) {
            assert!(git_state_changed(Path::new(path)), "{path}");
        }
        let no = [
            "objects/ab/cdef",
            "logs/HEAD",
            "index",
            "worktrees/feat/index",
            "refs/heads/main.lock",
            "HEAD.lock",
            "reftable/tables.list.lock",
            "COMMIT_EDITMSG",
            "FETCH_HEAD",
        ];
        for path in no {
            assert!(!git_state_changed(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn ancestors_run_from_the_top() {
        let all: Vec<_> = ancestors(Path::new("a/b/c.txt")).collect();
        assert_eq!(all, [Path::new("a"), Path::new("a/b")]);
        assert_eq!(ancestors(Path::new("top.txt")).count(), 0);
    }

    #[test]
    fn notices_a_change_on_disk() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (tx, mut rx) = futures::channel::mpsc::unbounded();
        let (mut watcher, error) = FileWatcher::new(tx);
        assert!(error.is_none());
        watcher.watch_only([root.clone()].into()).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/new.txt"), "x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(WatchEvent::Paths { paths, .. }) => {
                    seen = paths.iter().any(|p| p.ends_with("sub/new.txt"))
                }
                Ok(WatchEvent::Rescan | WatchEvent::Limited(_)) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(seen, "no event for the new file");
        watcher.watch_only(BTreeSet::new()).unwrap();
    }
}
