//! Keeping Git work bounded: what to refresh, how many at once, and never
//! the same thing twice at the same time.
//!
//! Refreshes are requested from many places (file events, the slow poll,
//! the user), often in bursts. The queue folds repeats together: a job
//! already waiting isn't added again, and one requested while it runs is run
//! once more afterwards, since what it read may already be stale.
//!
//! A job for a folder whose Git recently ran out of time is dropped for a
//! while ([`crate::git::backing_off`]) rather than started again.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use gpui::SharedString;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Job {
    /// Re-read a project's list of worktrees and its base branch.
    Project(PathBuf),
    /// Re-read which files a worktree changed.
    Worktree(PathBuf),
}

impl Job {
    /// The folder its Git runs in.
    fn dir(&self) -> &Path {
        match self {
            Job::Project(dir) | Job::Worktree(dir) => dir,
        }
    }
}

pub struct Queue {
    waiting: VecDeque<Job>,
    running: HashSet<Job>,
    again: HashSet<Job>,
    limit: usize,
}

impl Queue {
    /// At most `limit` jobs run at once.
    pub fn new(limit: usize) -> Self {
        Self {
            waiting: VecDeque::new(),
            running: HashSet::new(),
            again: HashSet::new(),
            limit: limit.max(1),
        }
    }

    pub fn request(&mut self, job: Job) {
        if self.running.contains(&job) {
            self.again.insert(job);
        } else if !self.waiting.contains(&job) {
            // A project's list decides which worktrees need work, so it goes
            // first.
            match job {
                Job::Project(_) => self.waiting.push_front(job),
                Job::Worktree(_) => self.waiting.push_back(job),
            }
        }
    }

    /// The next job to start, if one may start now. A job whose folder
    /// Git is backing off from is dropped: what it shows stays as last
    /// read, and the slow poll asks again later.
    pub fn next(&mut self) -> Option<Job> {
        if self.running.len() >= self.limit {
            return None;
        }
        while let Some(job) = self.waiting.pop_front() {
            if crate::git::backing_off(job.dir()) {
                continue;
            }
            self.running.insert(job.clone());
            return Some(job);
        }
        None
    }

    pub fn finished(&mut self, job: &Job) {
        self.running.remove(job);
        if self.again.remove(job) {
            self.request(job.clone());
        }
    }

    /// Forgets a job that no longer makes sense, such as a removed worktree.
    pub fn cancel(&mut self, job: &Job) {
        self.waiting.retain(|j| j != job);
        self.again.remove(job);
    }

    #[cfg(test)]
    pub fn is_idle(&self) -> bool {
        self.waiting.is_empty() && self.running.is_empty()
    }
}

/// Work done one at a time: asked for again while it runs, it runs once more
/// afterwards, since what it read may already be stale.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Turn {
    #[default]
    Idle,
    Running,
    RunAgain,
}

impl Turn {
    /// Whether to start now. If it's running already, it's to run again.
    pub fn start(&mut self) -> bool {
        let idle = self.is_idle();
        *self = if idle { Turn::Running } else { Turn::RunAgain };
        idle
    }

    /// It's done. Says whether it was asked for again meanwhile.
    pub fn finish(&mut self) -> bool {
        std::mem::take(self) == Turn::RunAgain
    }

    pub fn is_idle(self) -> bool {
        self == Turn::Idle
    }
}

/// How the last read of something went.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Load {
    #[default]
    Never,
    Done,
    /// Why it couldn't be read. What was read before may still be shown.
    Failed(SharedString),
}

impl Load {
    pub fn error(&self) -> Option<&SharedString> {
        match self {
            Load::Failed(error) => Some(error),
            Load::Never | Load::Done => None,
        }
    }
}

/// How many refreshes run at once. Each runs a few Git processes that are
/// mostly waiting on the disk, so a handful in parallel is a good use of a
/// machine, while more would just compete with the agents for it.
pub fn default_limit() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get() / 2)
        .unwrap_or(2)
        .clamp(2, 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(name: &str) -> Job {
        Job::Worktree(PathBuf::from(name))
    }

    #[test]
    fn runs_a_bounded_number_at_once() {
        let mut queue = Queue::new(2);
        for name in ["a", "b", "c"] {
            queue.request(w(name));
        }
        assert_eq!(queue.next(), Some(w("a")));
        assert_eq!(queue.next(), Some(w("b")));
        assert_eq!(queue.next(), None, "two are running");
        queue.finished(&w("a"));
        assert_eq!(queue.next(), Some(w("c")));
        queue.finished(&w("b"));
        queue.finished(&w("c"));
        assert!(queue.is_idle());
    }

    #[test]
    fn what_is_asked_for_while_it_runs_runs_once_more() {
        let mut turn = Turn::default();
        assert!(turn.start());
        assert!(!turn.finish() && turn.is_idle());
        assert!(turn.start());
        assert!(!turn.start() && !turn.start());
        assert!(turn.finish() && turn.is_idle());
    }

    #[test]
    fn never_runs_one_job_twice_at_once() {
        let mut queue = Queue::new(4);
        queue.request(w("a"));
        queue.request(w("a"));
        assert_eq!(queue.next(), Some(w("a")));
        assert_eq!(queue.next(), None, "a repeat while waiting is folded in");
        // Asked for while running: runs once more afterwards, not alongside.
        queue.request(w("a"));
        queue.request(w("a"));
        assert_eq!(queue.next(), None);
        queue.finished(&w("a"));
        assert_eq!(queue.next(), Some(w("a")));
        queue.finished(&w("a"));
        assert_eq!(queue.next(), None);
    }

    #[test]
    fn a_folder_whose_git_timed_out_is_left_alone_until_it_answers() {
        // A folder no other test uses, as the record is shared.
        let stuck = PathBuf::from("/heatblast-test/refresh/stuck-mount");
        let mut queue = Queue::new(4);
        crate::git::stalled(&stuck, "status");
        queue.request(Job::Worktree(stuck.clone()));
        queue.request(w("a"));
        assert_eq!(queue.next(), Some(w("a")), "the stuck one is passed over");
        assert_eq!(queue.next(), None);
        queue.finished(&w("a"));
        assert!(queue.is_idle());

        crate::git::retry_stalled();
        queue.request(Job::Worktree(stuck.clone()));
        assert_eq!(queue.next(), Some(Job::Worktree(stuck)));
    }

    #[test]
    fn projects_go_first_and_cancelled_jobs_go_away() {
        let mut queue = Queue::new(1);
        queue.request(w("a"));
        queue.request(Job::Project("p".into()));
        queue.request(w("b"));
        queue.cancel(&w("b"));
        assert_eq!(queue.next(), Some(Job::Project("p".into())));
        queue.finished(&Job::Project("p".into()));
        assert_eq!(queue.next(), Some(w("a")));
        queue.finished(&w("a"));
        assert_eq!(queue.next(), None);
    }
}
