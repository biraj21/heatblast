//! What the History panel shows: a worktree's commits, newest first, read a
//! page at a time as you ask for more. Only what's on screen is read, and
//! only again when the worktree's HEAD moves, since nothing else changes
//! its history.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{SharedString, UniformListScrollHandle};

use crate::git::{self, Commit};

/// How many commits each page reads.
pub const PAGE: usize = 10;
static NEXT_READ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub struct History {
    pub commits: Vec<Commit>,
    /// The commit the list ends at: what HEAD was when the list was read.
    /// Later pages read from it too, so they line up.
    pub start: Option<String>,
    /// The worktree's HEAD, as the app last heard, when the list was last
    /// asked for. Git's worktree list reports a commit a moment after it
    /// happens, so the list itself reads HEAD from Git instead, and this
    /// only says when to read again.
    asked: Option<String>,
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

/// A read to run: `count` commits from `start`, after the `skip` newest.
#[derive(Clone, Debug)]
pub struct Read {
    id: u64,
    pub start: String,
    pub skip: usize,
    pub count: usize,
    /// It's the next page, added after what's shown rather than replacing it.
    next_page: bool,
}

impl History {
    /// Whether the list is out of date for a worktree whose HEAD is `head`:
    /// never read, failed, or HEAD moved since.
    pub fn stale(&self, head: Option<&str>) -> bool {
        let settled = self.reading.is_none() && (!self.loaded || self.error.is_some());
        settled || self.invalidated || self.asked.as_deref() != head
    }

    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    /// Reads the list again from HEAD, as many pages as it shows, so a new
    /// commit doesn't take away pages already read, and a list shown in
    /// full stays in full. That's one `git log` however long the list: about
    /// 60 ms for 2,000 commits, which take 200 clicks to show. `head` is
    /// HEAD as the app last heard; None means no commits yet, and nothing to
    /// read.
    pub fn reread(&mut self, head: Option<&str>) -> Option<Read> {
        self.asked = head.map(String::from);
        self.invalidated = false;
        self.error = None;
        if head.is_none() {
            self.commits.clear();
            self.start = None;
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
            start: "HEAD".to_string(),
            skip: 0,
            count: self.commits.len().div_ceil(PAGE).max(1) * PAGE,
            next_page: false,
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
        let start = self.start.clone()?;
        let id = NEXT_READ.fetch_add(1, Ordering::Relaxed);
        self.reading = Some(id);
        Some(Read {
            id,
            start,
            skip: self.commits.len(),
            count: self.commits.len().max(PAGE),
            next_page: true,
        })
    }

    /// Takes in what `read` found, unless a newer read overtook it. Says
    /// whether anything changed.
    pub fn finish(&mut self, read: &Read, result: anyhow::Result<(Vec<Commit>, bool)>) -> bool {
        if self.reading != Some(read.id) {
            return false;
        }
        self.reading = None;
        self.loaded = true;
        match result {
            Ok((commits, more)) => {
                if read.next_page {
                    let mut commits = commits.into_iter();
                    self.commits.extend(commits.by_ref().take(PAGE));
                    self.buffered = commits.collect();
                } else {
                    // The newest is the commit HEAD was at.
                    self.start = commits.first().map(|c| c.id.clone());
                    self.commits = commits;
                    self.buffered.clear();
                }
                self.beyond_buffer = more;
                self.more = more || !self.buffered.is_empty();
                self.error = None;
            }
            Err(error) => self.error = Some(format!("{error:#}").into()),
        }
        true
    }
}

/// Runs `read`: one `git log` in `worktree`.
pub fn run(worktree: &std::path::Path, read: &Read) -> anyhow::Result<(Vec<Commit>, bool)> {
    git::log(worktree, &read.start, read.skip, read.count)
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

    fn page(range: std::ops::Range<usize>, more: bool) -> anyhow::Result<(Vec<Commit>, bool)> {
        Ok((range.rev().map(commit).collect(), more))
    }

    #[test]
    fn pages_add_up_and_a_moved_head_rereads_as_many() {
        let mut history = History::default();
        assert!(history.stale(Some("a")));
        let first = history.reread(Some("a")).unwrap();
        assert_eq!((first.skip, first.count), (0, PAGE));
        // Asked again while it reads: nothing new to do.
        assert!(!history.stale(Some("a")));
        assert!(history.next_page().is_none());
        assert!(history.finish(&first, page(20..30, true)));

        // Later pages read on from the commit HEAD was at, whatever it is now.
        let second = history.next_page().unwrap();
        assert_eq!(second.start, commit(29).id);
        assert_eq!(second.skip, 10);
        // A second click while it reads doesn't read the page twice.
        assert!(history.next_page().is_none());
        history.finish(&second, page(10..20, true));
        assert_eq!(history.commits.len(), 20);
        assert_eq!(history.commits[10].subject, "commit 19");

        // A commit: the list is read again from it, all 20 shown.
        assert!(history.stale(Some("b")));
        let again = history.reread(Some("b")).unwrap();
        assert_eq!(
            (again.start.as_str(), again.skip, again.count),
            ("HEAD", 0, 20)
        );
        history.finish(&again, page(11..31, true));
        assert_eq!(history.commits[0].subject, "commit 30");
        assert!(!history.stale(Some("b")));

        // However long the list has grown, a commit keeps all of it.
        while history.commits.len() < 500 {
            // From Git, or else from what an earlier read fetched ahead.
            if let Some(read) = history.next_page() {
                let end = 1000 - read.skip;
                history.finish(&read, page(end - read.count..end, true));
            }
        }
        let long = history.reread(Some("c")).unwrap();
        assert_eq!(long.count, history.commits.len().div_ceil(PAGE) * PAGE);
        assert!(long.count >= 500);
    }

    #[test]
    fn an_overtaken_read_is_dropped() {
        let mut history = History::default();
        let first = history.reread(Some("a")).unwrap();
        history.finish(&first, page(0..10, true));
        let next = history.next_page().unwrap();
        // HEAD moves before the next page arrives.
        let again = history.reread(Some("b")).unwrap();
        assert!(!history.finish(&next, page(0..10, false)));
        assert_eq!(history.commits.len(), 10);
        assert!(history.finish(&again, page(1..11, true)));
        assert!(history.more);
    }

    #[test]
    fn older_pages_use_prefetched_commits_and_can_be_invalidated() {
        let mut history = History::default();
        let first = history.reread(Some("tip")).unwrap();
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
        assert!(!history.stale(Some("tip")));
        history.invalidate();
        assert!(history.stale(Some("tip")));
    }

    #[test]
    fn a_failed_read_is_tried_again_and_no_commits_is_no_read() {
        let mut history = History::default();
        let read = history.reread(Some("a")).unwrap();
        history.finish(&read, Err(anyhow::anyhow!("git failed")));
        assert!(history.error.is_some());
        assert!(history.stale(Some("a")));

        assert!(history.reread(None).is_none());
        assert!(history.loaded && history.commits.is_empty() && history.error.is_none());
        assert!(!history.stale(None));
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
