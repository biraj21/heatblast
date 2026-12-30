//! What the History panel shows: a worktree's commits, newest first, read a
//! page at a time as you ask for more. Only what's on screen is read, and
//! only again when the worktree's HEAD moves, or its base branch does, since
//! nothing else changes what's shown.
//!
//! The commits the base branch doesn't have come first, then the ones it
//! does, with a line between them. That's Git's own order too, unless the
//! base was merged in: by date alone the two would mix.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use gpui::{SharedString, UniformListScrollHandle};

use crate::git::{self, Commit, Divided};

/// How many commits each page reads.
pub const PAGE: usize = 10;
static NEXT_READ: AtomicU64 = AtomicU64::new(1);

/// The branch a worktree's commits are told apart from: its base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Base {
    /// As the line says it: `origin/main`.
    pub name: SharedString,
    pub commit: String,
}

#[derive(Default)]
pub struct History {
    pub commits: Vec<Commit>,
    /// The worktree's HEAD, as the app last heard, when the list was last
    /// asked for. Git's worktree list reports a commit a moment after it
    /// happens, so the list itself reads HEAD from Git instead, and this
    /// only says when to read again.
    asked: Option<String>,
    /// The base when the list was last asked for.
    asked_base: Option<Base>,
    /// The base the commits shown were told apart from.
    base: Option<Base>,
    /// Which commits are new, found with the first page. Later pages read
    /// from it too, so they line up wherever HEAD is by then.
    divided: Option<Arc<Divided>>,
    invalidated: bool,
    /// Pages read ahead from the same snapshot. Growing the read size as
    /// pagination advances avoids running Git once for every small page.
    buffered: VecDeque<Commit>,
    beyond_buffer: bool,
    /// Older commits are left to read.
    pub more: bool,
    /// The read under way, by number, so one overtaken by a newer read is
    /// dropped when it finishes.
    pub reading: Option<u64>,
    pub loaded: bool,
    pub error: Option<SharedString>,
    pub scroll: UniformListScrollHandle,
}

/// A read to run: `count` commits, after the `skip` newest.
#[derive(Clone, Debug)]
pub struct Read {
    id: u64,
    pub skip: usize,
    pub count: usize,
    base: Option<Base>,
    /// Set for the next page, added after what's shown rather than replacing
    /// it.
    divided: Option<Arc<Divided>>,
}

/// What a read found.
pub struct Page {
    commits: Vec<Commit>,
    /// Older commits are left to read.
    more: bool,
    divided: Arc<Divided>,
}

impl History {
    /// Whether the list is out of date for a worktree whose HEAD is `head`
    /// and whose base is `base`: never read, failed, or either moved since.
    pub fn stale(&self, head: Option<&str>, base: Option<&Base>) -> bool {
        let settled = self.reading.is_none() && (!self.loaded || self.error.is_some());
        settled
            || self.invalidated
            || self.asked.as_deref() != head
            || self.asked_base.as_ref() != base
    }

    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    /// Reads the list again from HEAD, as many pages as it shows, so a new
    /// commit doesn't take away pages already read, and a list shown in
    /// full stays in full. That's a few Git commands however long the list.
    /// `head` is HEAD as the app last heard; None means no commits yet, and
    /// nothing to read.
    pub fn reread(&mut self, head: Option<&str>, base: Option<Base>) -> Option<Read> {
        self.asked = head.map(String::from);
        self.asked_base.clone_from(&base);
        self.invalidated = false;
        self.error = None;
        if head.is_none() {
            self.commits.clear();
            self.divided = None;
            self.buffered.clear();
            self.beyond_buffer = false;
            self.more = false;
            self.loaded = true;
            self.reading = None;
            return None;
        }
        let id = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        self.reading = Some(id);
        Some(Read {
            id,
            skip: 0,
            count: self.commits.len().div_ceil(PAGE).max(1) * PAGE,
            base,
            divided: None,
        })
    }

    /// The next page of older commits, unless a read is under way or
    /// there are none.
    pub fn next_page(&mut self) -> Option<Read> {
        if self.reading.is_some() || !self.more {
            return None;
        }
        if !self.buffered.is_empty() {
            self.commits
                .extend(self.buffered.drain(..PAGE.min(self.buffered.len())));
            self.more = self.beyond_buffer || !self.buffered.is_empty();
            return None;
        }
        let divided = self.divided.clone()?;
        let id = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        self.reading = Some(id);
        Some(Read {
            id,
            skip: self.commits.len(),
            count: self.commits.len().max(PAGE),
            base: self.base.clone(),
            divided: Some(divided),
        })
    }

    /// Takes in what `read` found, unless a newer read overtook it. Says
    /// whether anything changed.
    pub fn finish(&mut self, read: &Read, result: anyhow::Result<Page>) -> bool {
        if self.reading != Some(read.id) {
            return false;
        }
        self.reading = None;
        self.loaded = true;
        match result {
            Ok(Page {
                commits,
                more,
                divided,
            }) => {
                self.divided = Some(divided);
                if read.divided.is_some() {
                    let mut commits = commits.into_iter();
                    self.commits.extend(commits.by_ref().take(PAGE));
                    self.buffered = commits.collect();
                } else {
                    self.commits = commits;
                    self.buffered.clear();
                    self.base.clone_from(&read.base);
                }
                self.beyond_buffer = more;
                self.more = more || !self.buffered.is_empty();
                self.error = None;
            }
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        true
    }

    /// The row the base's commits begin at, and the base's name, for the line
    /// above it. None without new commits, or while none of the base's are
    /// in the list yet.
    pub fn line(&self) -> Option<(usize, SharedString)> {
        let new = self.divided.as_ref()?.new.len();
        let rows = self.commits.len() + usize::from(self.more);
        let base = self.base.as_ref()?;
        (new > 0 && new < rows).then(|| (new, base.name.clone()))
    }
}

/// Runs `read` in `worktree`.
pub fn run(worktree: &Path, read: &Read) -> anyhow::Result<Page> {
    let divided = match &read.divided {
        Some(divided) => divided.clone(),
        None => Arc::new(divide(worktree, read.base.as_ref())?),
    };
    let new = divided.new.get(read.skip..).unwrap_or_default();
    let mut commits = git::read_commits(worktree, &new[..read.count.min(new.len())])?;
    let more = if new.len() > read.count {
        true
    } else {
        let skip = read.skip.saturating_sub(divided.new.len());
        let (older, more) = git::log(worktree, &divided.older, skip, read.count - new.len())?;
        commits.extend(older);
        more
    };
    Ok(Page {
        commits,
        more,
        divided,
    })
}

fn divide(worktree: &Path, base: Option<&Base>) -> anyhow::Result<Divided> {
    // Once, so a commit made meanwhile can't get into half of the list.
    let head = git::resolve(worktree, "HEAD").context("Git can't read HEAD")?;
    if let Some(base) = base {
        match git::divide(worktree, &head, &base.commit) {
            Ok(Some(divided)) => return Ok(divided),
            Ok(None) => {}
            // A base Git can't read takes away the line, not the history.
            Err(error) => log::debug!("couldn't compare with {}: {error:#}", base.name),
        }
    }
    Ok(Divided {
        new: Vec::new(),
        older: vec![head],
    })
}

/// When a commit was made, as the list says it: "5 minutes ago", "3 days
/// ago", then the date, with the year when it's not this one.
pub fn when(time: i64, now: &jiff::Zoned) -> String {
    let Ok(then) = jiff::Timestamp::from_second(time) else {
        return String::new();
    };
    let seconds = now.timestamp().as_second() - time;
    let ago = |n: i64, unit: &str| {
        let n = n.max(1);
        format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" })
    };
    match seconds {
        // A clock that's a little ahead makes some commits seem to come
        // from the future.
        ..60 => "just now".to_string(),
        60..3_600 => ago(seconds / 60, "minute"),
        3_600..86_400 => ago(seconds / 3_600, "hour"),
        86_400..604_800 => ago(seconds / 86_400, "day"),
        _ => {
            let then = then.to_zoned(now.time_zone().clone());
            let format = if then.year() == now.year() {
                "%-d %b"
            } else {
                "%-d %b %Y"
            };
            then.strftime(format).to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(n: usize) -> Commit {
        Commit {
            id: format!("{n:040}"),
            short: format!("{n:07}"),
            author: "Test".into(),
            time: 0,
            subject: format!("commit {n}"),
        }
    }

    fn page(range: std::ops::Range<usize>, more: bool) -> anyhow::Result<Page> {
        let commits: Vec<_> = range.rev().map(commit).collect();
        let divided = Divided {
            new: Vec::new(),
            older: vec![commits[0].id.clone()],
        };
        Ok(Page {
            commits,
            more,
            divided: Arc::new(divided),
        })
    }

    #[test]
    fn pages_add_up_and_a_moved_head_rereads_as_many() {
        let mut history = History::default();
        assert!(history.stale(Some("a"), None));
        let first = history.reread(Some("a"), None).unwrap();
        assert_eq!((first.skip, first.count), (0, PAGE));
        // Asked again while it reads: nothing new to do.
        assert!(!history.stale(Some("a"), None));
        assert!(history.next_page().is_none());
        assert!(history.finish(&first, page(20..30, true)));

        // Later pages read on from the commit HEAD was at, whatever it is now.
        let second = history.next_page().unwrap();
        assert_eq!(second.divided.as_ref().unwrap().older, [commit(29).id]);
        assert_eq!(second.skip, 10);
        // A second click while it reads doesn't read the page twice.
        assert!(history.next_page().is_none());
        history.finish(&second, page(10..20, true));
        assert_eq!(history.commits.len(), 20);
        assert_eq!(history.commits[10].subject, "commit 19");

        // A commit: the list is read again from it, all 20 shown.
        assert!(history.stale(Some("b"), None));
        let again = history.reread(Some("b"), None).unwrap();
        assert!(again.divided.is_none());
        assert_eq!((again.skip, again.count), (0, 20));
        history.finish(&again, page(11..31, true));
        assert_eq!(history.commits[0].subject, "commit 30");
        assert!(!history.stale(Some("b"), None));

        // However long the list has grown, a commit keeps all of it.
        while history.commits.len() < 500 {
            // From Git, or else from what an earlier read fetched ahead.
            if let Some(read) = history.next_page() {
                let end = 1000 - read.skip;
                history.finish(&read, page(end - read.count..end, true));
            }
        }
        let long = history.reread(Some("c"), None).unwrap();
        assert_eq!(long.count, history.commits.len().div_ceil(PAGE) * PAGE);
        assert!(long.count >= 500);
    }

    #[test]
    fn an_overtaken_read_is_dropped() {
        let mut history = History::default();
        let first = history.reread(Some("a"), None).unwrap();
        history.finish(&first, page(0..10, true));
        let next = history.next_page().unwrap();
        // HEAD moves before the next page arrives.
        let again = history.reread(Some("b"), None).unwrap();
        assert!(!history.finish(&next, page(0..10, false)));
        assert_eq!(history.commits.len(), 10);
        assert!(history.finish(&again, page(1..11, true)));
        assert!(history.more);
    }

    #[test]
    fn older_pages_use_prefetched_commits_and_can_be_invalidated() {
        let mut history = History::default();
        let first = history.reread(Some("tip"), None).unwrap();
        history.finish(&first, page(40..50, true));
        let second = history.next_page().unwrap();
        history.finish(&second, page(30..40, true));
        let older = history.next_page().unwrap();
        assert_eq!((older.skip, older.count), (20, 20));
        history.finish(&older, page(10..30, true));
        assert_eq!(history.commits.len(), 30);
        assert!(
            history.next_page().is_none(),
            "the next ten are already buffered"
        );
        assert_eq!(history.commits.len(), 40);
        assert_eq!(history.commits[39].subject, "commit 10");
        assert!(!history.stale(Some("tip"), None));
        history.invalidate();
        assert!(history.stale(Some("tip"), None));
    }

    #[test]
    fn a_failed_read_is_tried_again_and_no_commits_is_no_read() {
        let mut history = History::default();
        let read = history.reread(Some("a"), None).unwrap();
        history.finish(&read, Err(anyhow::anyhow!("git failed")));
        assert!(history.error.is_some());
        assert!(history.stale(Some("a"), None));

        assert!(history.reread(None, None).is_none());
        assert!(history.loaded && history.commits.is_empty() && history.error.is_none());
        assert!(!history.stale(None, None));
    }

    fn repo_with(commits: usize) -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, repo) = git::tests::repo();
        for n in 2..=commits {
            add(&repo, &format!("main {n}"));
        }
        git::tests::git(&repo, &["switch", "-qc", "feat"]);
        (dir, repo)
    }

    fn add(repo: &Path, subject: &str) {
        git::tests::git(repo, &["commit", "-q", "--allow-empty", "-m", subject]);
    }

    fn base(repo: &Path) -> Base {
        Base {
            name: "main".into(),
            commit: git::resolve(repo, "main").unwrap(),
        }
    }

    /// Reads the list as the panel does: its first page, then `pages` more.
    fn read(repo: &Path, base: Option<Base>, pages: usize) -> History {
        let mut history = History::default();
        let head = git::resolve(repo, "HEAD");
        let first = history.reread(head.as_deref(), base).unwrap();
        assert!(history.finish(&first, run(repo, &first)));
        for _ in 0..pages {
            if let Some(next) = history.next_page() {
                assert!(history.finish(&next, run(repo, &next)));
            }
        }
        assert!(history.error.is_none(), "{:?}", history.error);
        history
    }

    fn subjects(history: &History) -> Vec<&str> {
        history.commits.iter().map(|c| c.subject.as_str()).collect()
    }

    fn line(history: &History) -> Option<usize> {
        history.line().map(|(row, _)| row)
    }

    #[test]
    fn a_line_divides_new_commits_from_the_bases() {
        let (_dir, repo) = repo_with(3);
        // Nothing new yet: no line, and the base's commits as before.
        let history = read(&repo, Some(base(&repo)), 0);
        assert_eq!(subjects(&history), ["main 3", "main 2", "first"]);
        assert_eq!(line(&history), None);

        add(&repo, "feat 1");
        add(&repo, "feat 2");
        let history = read(&repo, Some(base(&repo)), 0);
        assert_eq!(
            subjects(&history),
            ["feat 2", "feat 1", "main 3", "main 2", "first"]
        );
        assert_eq!(history.line(), Some((2, "main".into())));
        assert!(!history.more);

        // Without a base, or with one that's gone, there's only the list.
        let gone = Base {
            name: "gone".into(),
            commit: "1".repeat(40),
        };
        for base in [None, Some(gone)] {
            let history = read(&repo, base, 0);
            assert_eq!(history.commits.len(), 5);
            assert_eq!(line(&history), None);
        }

        // The base catches up: out of date, though HEAD is where it was.
        let head = git::resolve(&repo, "HEAD");
        let old = base(&repo);
        let history = read(&repo, Some(old.clone()), 0);
        assert!(!history.stale(head.as_deref(), Some(&old)));
        git::tests::git(&repo, &["branch", "-qf", "main", "feat"]);
        assert!(history.stale(head.as_deref(), Some(&base(&repo))));
        assert_eq!(line(&read(&repo, Some(base(&repo)), 0)), None);
    }

    #[test]
    fn the_line_comes_with_the_page_that_reaches_it() {
        let (_dir, repo) = repo_with(25);
        for n in 1..=PAGE {
            add(&repo, &format!("feat {n}"));
        }
        // Every commit shown is new, and the next page is all the base's.
        let history = read(&repo, Some(base(&repo)), 0);
        assert_eq!((history.commits.len(), line(&history)), (PAGE, Some(PAGE)));

        add(&repo, "feat 11");
        add(&repo, "feat 12");
        let history = read(&repo, Some(base(&repo)), 0);
        assert!(history.more);
        assert_eq!((history.commits.len(), line(&history)), (PAGE, None));
        let history = read(&repo, Some(base(&repo)), 1);
        assert_eq!((history.commits.len(), line(&history)), (20, Some(12)));

        // To the end: all of them, once each, in Git's own order.
        let history = read(&repo, Some(base(&repo)), 10);
        let all = git::run(&repo, &["log", "--format=%s"]).unwrap();
        assert_eq!(subjects(&history), all.lines().collect::<Vec<_>>());
        assert_eq!(line(&history), Some(12));
        assert!(!history.more);
    }

    #[test]
    fn a_base_merged_in_stays_below_the_line() {
        let (_dir, repo) = repo_with(12);
        let git = |args: &[&str]| git::tests::git(&repo, args);
        add(&repo, "feat 1");
        git(&["switch", "-q", "main"]);
        add(&repo, "main 13");
        git(&["switch", "-q", "feat"]);
        git(&["merge", "-q", "--no-ff", "-m", "merge main", "main"]);
        add(&repo, "feat 2");

        let history = read(&repo, Some(base(&repo)), 10);
        assert_eq!(line(&history), Some(3));
        assert_eq!(
            subjects(&history)[..5],
            ["feat 2", "merge main", "feat 1", "main 13", "main 12"]
        );
        let ids: std::collections::HashSet<_> = history.commits.iter().map(|c| &c.id).collect();
        assert_eq!((ids.len(), history.commits.len()), (16, 16));

        // No history in common: it's all new, so there's nothing to divide.
        git(&["switch", "-q", "--orphan", "apart"]);
        add(&repo, "apart");
        let history = read(&repo, Some(base(&repo)), 0);
        assert_eq!(subjects(&history), ["apart"]);
        assert_eq!((line(&history), history.more), (None, false));
    }

    #[test]
    fn times_read_like_a_person_would_say_them() {
        let tz = jiff::tz::TimeZone::UTC;
        let now = jiff::Timestamp::from_second(1_797_000_000)
            .unwrap()
            .to_zoned(tz);
        let at = |seconds_ago: i64| when(1_797_000_000 - seconds_ago, &now);
        assert_eq!(at(-30), "just now");
        assert_eq!(at(20), "just now");
        assert_eq!(at(60), "1 minute ago");
        assert_eq!(at(59 * 60), "59 minutes ago");
        assert_eq!(at(3_600), "1 hour ago");
        assert_eq!(at(5 * 3_600), "5 hours ago");
        assert_eq!(at(86_400), "1 day ago");
        assert_eq!(at(6 * 86_400), "6 days ago");
        // Now is 11 December 2026, in UTC.
        assert_eq!(at(8 * 86_400 + 3_600), "3 Dec");
        assert_eq!(at(373 * 86_400 + 3_600), "3 Dec 2025");
    }
}
