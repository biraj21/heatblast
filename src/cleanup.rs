//! What's left of finished work in a project, for the Clean Up dialog: its
//! worktrees, and the branches whose worktrees went, with what deleting
//! each would lose.
//!
//! A worktree and its branch are one piece of work, so they're one [`Item`].
//!
//! A repository agents work in can have hundreds of branches, so they're
//! looked at all together, in a dozen or so Git processes, not a few for
//! each branch.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::git;

/// Branches a project keeps, whether or not one's checked out.
const LONG_LIVED: &[&str] = &["main", "master", "trunk", "develop"];

/// A branch's work, or a detached worktree's: whatever is left of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// The branch's name, or what a detached worktree is called.
    pub name: String,
    /// Its worktree, if it has one.
    pub folder: Option<Folder>,
    /// The local branch, if it can go: `None` for a detached worktree, and
    /// for a branch another worktree is compared with.
    pub branch: Option<String>,
    /// On no branch, so its commits go with the folder.
    pub detached: bool,
    /// The commit it was at when it was looked at.
    pub commit: String,
    /// When it was last worked on, as far as Git's files tell.
    pub used: i64,
    /// The branch that already has all its changes, such as `origin/main`
    /// (see [`git::already_in`]).
    pub in_base: Option<String>,
    /// What has to stay where it is for that to hold: that branch, or else
    /// refs that keep its commits, which only [`look_again`] finds out.
    pub holds: Vec<git::Hold>,
    /// How many of its commits are on no remote branch or tag, nor on a
    /// branch that isn't listed too: two of those may be deleted together,
    /// so neither counts as keeping the other's commits. `None` if it
    /// couldn't be found out.
    pub unpushed: Option<usize>,
}

/// A worktree's folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Folder {
    pub path: PathBuf,
    /// Nothing has been committed on its branch since it was made, so it's
    /// in its base only because work hasn't begun: it's new, not finished.
    /// `None` if Git kept no record to tell by.
    pub untouched: Option<bool>,
    /// Why it can't be deleted from the dialog, such as "uncommitted
    /// changes". For the caller to fill in.
    pub in_use: Option<String>,
    /// Files Git ignores that are only in it. For the caller to fill in.
    pub only_here: Vec<String>,
}

/// Which item one is. Names don't tell them apart: two detached worktrees
/// at one commit are called the same.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    Worktree(PathBuf),
    Branch(String),
}

/// What someone looking to clean up needs to know first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// Nothing is lost with it.
    Safe,
    /// Something in it isn't merged, or is nowhere else.
    Check,
    /// Not to be deleted as it is.
    InUse,
}

impl Item {
    pub fn key(&self) -> Key {
        match &self.folder {
            Some(folder) => Key::Worktree(folder.path.clone()),
            None => Key::Branch(self.name.clone()),
        }
    }

    /// Whether its worktree is still at the commit, and on the branch, it
    /// was listed with. If not, what was said about it may not hold: a
    /// commit made since on no branch would go with the folder. Asked of the
    /// repository, so it works with the folder gone.
    pub fn is_as_listed(&self, repo: &Path) -> bool {
        let Some(folder) = &self.folder else {
            return false;
        };
        let branch = (!self.detached).then_some(self.name.as_str());
        git::list_worktrees(repo).is_ok_and(|worktrees| {
            worktrees.iter().any(|entry| {
                entry.path == folder.path
                    && entry.head.as_ref() == Some(&self.commit)
                    && entry.branch.as_deref() == branch
            })
        })
    }

    pub fn group(&self) -> Group {
        match &self.folder {
            Some(folder) if folder.in_use.is_some() => Group::InUse,
            Some(folder) if folder.untouched != Some(false) || !folder.only_here.is_empty() => {
                Group::Check
            }
            _ if self.in_base.is_some() => Group::Safe,
            _ => Group::Check,
        }
    }

    /// Whether deleting it may lose work: `with_branch` if a worktree's
    /// branch goes too.
    pub fn loses(&self, with_branch: bool) -> bool {
        let commits_go = match &self.folder {
            Some(_) => self.detached || (with_branch && self.branch.is_some()),
            None => true,
        };
        self.folder
            .as_ref()
            .is_some_and(|folder| !folder.only_here.is_empty())
            || (commits_go && self.in_base.is_none() && self.unpushed != Some(0))
    }
}

/// The branches that aren't leftovers.
#[derive(Clone, Debug, Default)]
pub struct Staying {
    /// What branches are merged into, besides the one each was recorded as
    /// made from. Neither they nor worktrees on them are listed.
    pub bases: Vec<String>,
    /// Those worktrees are compared with.
    pub compared: Vec<String>,
}

/// The project's worktrees, except the main one, and its branches without
/// one, the longest unused first.
pub fn read(repo: &Path, staying: &Staying) -> Result<Vec<Item>> {
    let Staying { bases, compared } = staying;
    let worktrees = git::list_worktrees(repo)?;
    let common = git::common_dir(repo).ok();
    let bases = git::with_counterparts(repo, bases);
    let mut kept: HashSet<String> = LONG_LIVED.iter().map(|name| name.to_string()).collect();
    for full in &bases {
        if let Some(name) = full.strip_prefix("refs/heads/") {
            kept.insert(name.to_string());
        } else if let Some((_, name)) = git::short_ref(full).split_once('/') {
            // `main`, when only `origin/main` is known to be the base.
            kept.insert(name.to_string());
        }
    }
    let compared: HashSet<String> = git::with_counterparts(repo, compared)
        .iter()
        .filter_map(|full| full.strip_prefix("refs/heads/"))
        .map(String::from)
        .collect();
    let mut staying: Vec<String> = Vec::new();
    let mut folders: HashMap<String, &git::WorktreeEntry> = HashMap::new();
    let mut found = Vec::new();
    for entry in &worktrees {
        if entry.is_main || entry.is_bare {
            kept.extend(entry.branch.clone());
        } else if let Some(branch) = &entry.branch {
            folders.insert(branch.clone(), entry);
        } else if let Some(head) = &entry.head {
            found.push(Item {
                name: entry.label(),
                folder: Some(folder(entry, Some(false))),
                branch: None,
                detached: true,
                commit: head.clone(),
                used: last_used(&entry.path).unwrap_or(0),
                in_base: None,
                holds: Vec::new(),
                unpushed: None,
            });
        }
    }

    let output = git::run_bytes(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(symref)",
            "refs/heads",
        ],
    )?;
    let branches: Vec<_> = output
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            // A name that isn't UTF-8 couldn't be given back to Git as it is.
            let mut fields = std::str::from_utf8(line).ok()?.split('\0');
            let name = fields.next()?.strip_prefix("refs/heads/")?;
            Some((name, fields.next()?, fields.next()?, fields.next()?))
        })
        .collect();
    // `main` can be another name for a branch, which is then the one to keep.
    for (name, _, _, symref) in &branches {
        if let Some(target) = symref.strip_prefix("refs/heads/")
            && kept.contains(*name)
        {
            kept.insert(target.to_string());
        }
    }
    for (name, commit, time, symref) in branches {
        let entry = folders.get(name);
        let stays = kept.contains(name) || compared.contains(name);
        // One that only names another branch has nothing of its own, and
        // keeps nothing once that's gone.
        if stays && symref.is_empty() {
            staying.push(commit.to_string());
        }
        if kept.contains(name) || !symref.is_empty() || (stays && entry.is_none()) {
            continue;
        }
        let untouched = || untouched(repo, common.as_deref()?, name);
        found.push(Item {
            name: name.to_string(),
            folder: entry.map(|entry| folder(entry, untouched())),
            branch: (!stays).then(|| name.to_string()),
            detached: false,
            commit: commit.to_string(),
            used: entry
                .and_then(|entry| last_used(&entry.path))
                .or_else(|| time.parse().ok())
                .unwrap_or(0),
            in_base: None,
            holds: Vec::new(),
            unpushed: None,
        });
    }
    if !found.is_empty() {
        find_bases(repo, &mut found, &bases);
        count_unpushed(repo, &mut found, &staying);
        found.sort_by_key(|item| item.used);
    }
    Ok(found)
}

fn folder(entry: &git::WorktreeEntry, untouched: Option<bool>) -> Folder {
    Folder {
        path: entry.path.clone(),
        untouched,
        in_use: None,
        only_here: Vec::new(),
    }
}

/// When something was last committed, checked out or staged in `worktree`,
/// from its own files in the repository. Heatblast's own reading doesn't
/// touch them.
fn last_used(worktree: &Path) -> Option<i64> {
    let dir = git::linked_git_dir(worktree)?;
    ["logs/HEAD", "index"]
        .iter()
        .filter_map(|name| std::fs::metadata(dir.join(name)).ok()?.modified().ok())
        .filter_map(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|since| since.as_secs() as i64)
        .max()
}

/// Whether nothing has been committed on the branch since it was made, from
/// Git's log of it, or `None` without one: reflogs can be turned off. Being
/// brought up to date with its base isn't work.
fn untouched(repo: &Path, common: &Path, branch: &str) -> Option<bool> {
    if let Ok(log) = std::fs::read(common.join("logs/refs/heads").join(branch)) {
        // An empty one had entries that were too old to keep, so the branch
        // isn't new.
        return Some(
            !log.is_empty()
                && String::from_utf8_lossy(&log)
                    .lines()
                    .all(|line| line.split_once('\t').is_some_and(|(_, what)| no_work(what))),
        );
    }
    // Kept elsewhere, as in a reftable repository.
    let full = format!("refs/heads/{branch}");
    let log = git::run(repo, &["reflog", "show", "--format=%gs", &full, "--"]).ok()?;
    (!log.is_empty()).then(|| log.lines().all(no_work))
}

/// Whether a reflog entry is of a branch being made, moved or brought up to
/// date, not of a commit on it.
fn no_work(what: &str) -> bool {
    let what = what.trim().to_ascii_lowercase();
    what.starts_with("branch: ")
        || what.starts_with("reset: ")
        || what.starts_with("rebase")
        || (what.starts_with("pull") && what.contains("(finish)"))
        || what.ends_with(": fast-forward")
}

/// The room `folder` takes on disk, or `None` if `wanted` said to stop.
/// Files with several names, as some package managers make, count once.
pub fn disk_size(folder: &Path, wanted: impl Fn() -> bool) -> Option<u64> {
    let mut total = 0;
    let mut folders = vec![folder.to_path_buf()];
    #[cfg(unix)]
    let mut seen = HashSet::new();
    while let Some(folder) = folders.pop() {
        if !wanted() {
            return None;
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            // Of the link, not what it points to.
            let Ok(info) = entry.metadata() else {
                continue;
            };
            if info.is_dir() {
                folders.push(entry.path());
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if info.nlink() == 1 || seen.insert((info.dev(), info.ino())) {
                    total += info.blocks() * 512;
                }
            }
            #[cfg(not(unix))]
            {
                total += info.len();
            }
        }
    }
    Some(total)
}

/// Fills in [`Item::in_base`], from `bases` and the branch each was
/// recorded as made from. That can't be another leftover, which may be
/// deleted too.
fn find_bases(repo: &Path, found: &mut [Item], bases: &[String]) {
    let names: HashSet<String> = found
        .iter()
        .map(|branch| format!("refs/heads/{}", branch.name))
        .collect();
    let recorded = git::recorded_bases(repo);
    // Before looking at what's in them, so one that moves meanwhile isn't
    // where this says.
    let refs = git::keepers(repo).unwrap_or_default();
    let mut copies: HashMap<&str, Vec<String>> = HashMap::new();
    let candidates: Vec<Vec<String>> = found
        .iter()
        .map(|branch| {
            let mut all = bases.to_vec();
            if let Some(base) = recorded.get(&branch.name) {
                let own = copies.entry(base).or_insert_with(|| {
                    let mut own = git::with_counterparts(repo, std::slice::from_ref(base));
                    own.retain(|full| !names.contains(full));
                    own
                });
                all.extend(own.iter().cloned());
            }
            let mut seen = HashSet::new();
            all.retain(|full| refs.contains_key(full) && seen.insert(full.clone()));
            all
        })
        .collect();
    let most = candidates.iter().map(Vec::len).max().unwrap_or(0);
    // Every branch's first base in one go, then the second for those not in
    // the first, and so on: most are in the first.
    for round in 0..most {
        let (asked, pairs): (Vec<usize>, Vec<(String, String)>) = (0..found.len())
            .filter(|&ix| found[ix].in_base.is_none())
            .filter_map(|ix| {
                let base = candidates[ix].get(round)?;
                Some((ix, (base.clone(), found[ix].commit.clone())))
            })
            .unzip();
        for ((ix, (base, _)), there) in asked
            .into_iter()
            .zip(&pairs)
            .zip(git::already_in(repo, &pairs))
        {
            if there {
                found[ix].in_base = Some(git::short_ref(base).to_string());
                found[ix].holds = vec![(base.clone(), refs[base].clone())];
            }
        }
    }
}

fn is_local(full: &str) -> bool {
    full.starts_with("refs/heads/")
}

/// Fills in [`Item::unpushed`]. `staying` are the commits of what isn't
/// being cleaned up.
fn count_unpushed(repo: &Path, found: &mut [Item], staying: &[String]) {
    let mut input = String::new();
    for branch in found.iter() {
        input.push_str(&format!("{}\n", branch.commit));
    }
    for commit in staying {
        input.push_str(&format!("^{commit}\n"));
    }
    let output = git::keepers(repo).and_then(|keepers| {
        for (_, at) in keepers.iter().filter(|(full, _)| !is_local(full)) {
            input.push_str(&format!("^{at}\n"));
        }
        let args = ["rev-list", "--parents", "--stdin"];
        let output = git::execute(
            git::command(repo).args(args),
            Some(input.into_bytes()),
            git::TIMEOUT,
        )?;
        git::check(output, &args)
    });
    let output = match output {
        Ok(output) => String::from_utf8_lossy(&output).into_owned(),
        Err(error) => {
            log::warn!("couldn't count the branches' unpushed commits: {error:#}");
            return;
        }
    };
    // Only commits that are nowhere else are listed, so following parents
    // within the list stops where something kept begins.
    let parents: HashMap<&str, Vec<&str>> = output
        .lines()
        .filter_map(|line| {
            let mut ids = line.split(' ');
            Some((ids.next()?, ids.collect()))
        })
        .collect();
    for branch in found {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut next = vec![branch.commit.as_str()];
        while let Some(commit) = next.pop() {
            if let Some((&commit, parents)) = parents.get_key_value(commit)
                && seen.insert(commit)
            {
                next.extend(parents);
            }
        }
        branch.unpushed = Some(seen.len());
    }
}

const MORE_LOST: &str = "more of its commits are nowhere else now";

impl Item {
    /// How many commits may be lost with its branch, or its detached HEAD.
    fn at_risk(&self) -> usize {
        match (&self.in_base, self.unpushed) {
            (Some(_), _) => 0,
            (None, Some(n)) => n,
            (None, None) => usize::MAX,
        }
    }

    /// Why deleting its commits would lose more than was said when it was
    /// listed, given how it is `now`. It needn't have moved itself: main can
    /// be reset to before the merge, or a remote branch be pruned.
    fn worse(&self, now: &Item) -> Option<String> {
        if now.commit != self.commit || now.branch != self.branch {
            return Some("it has changed since it was listed".into());
        }
        match &self.in_base {
            Some(base) if now.in_base.is_none() => {
                Some(format!("{base} no longer has its changes"))
            }
            _ if now.at_risk() > self.at_risk() => Some(MORE_LOST.into()),
            _ => None,
        }
    }
}

/// Looks again at `listed`, whose commits are about to go, and says for each
/// how it is now, with [`Item::holds`], or why it's to be kept. `None` for
/// one that's gone.
pub fn look_again(
    repo: &Path,
    staying: &Staying,
    listed: &[Item],
) -> Result<Vec<Option<Result<Item, String>>>> {
    if listed.is_empty() {
        return Ok(Vec::new());
    }
    let found = read(repo, staying)?;
    // Others that may be deleted too, which keep nothing.
    let leftovers: HashSet<String> = found
        .iter()
        .filter_map(|item| Some(format!("refs/heads/{}", item.branch.as_ref()?)))
        .collect();
    let with_holds = |item: &Item, now: &Item| -> Result<Item, String> {
        let mut now = now.clone();
        if now.in_base.is_none() {
            let (lost, holds) =
                git::what_keeps(repo, &now.commit, |full| !leftovers.contains(full))
                    .map_err(|error| format!("{error:#}"))?;
            if lost > item.at_risk() {
                return Err(MORE_LOST.into());
            }
            now.holds = holds;
        }
        Ok(now)
    };
    Ok(listed
        .iter()
        .map(|item| {
            // A branch whose worktree went is still the same one.
            let same = |now: &&Item| match item.detached {
                true => now.key() == item.key(),
                false => !now.detached && now.name == item.name,
            };
            match found.iter().find(same) {
                Some(now) => Some(match item.worse(now) {
                    Some(why) => Err(why),
                    None => with_holds(item, now),
                }),
                // Not a leftover any more, as when it was made the base.
                None if git::ref_exists(repo, &format!("refs/heads/{}", item.name)) => {
                    Some(Err("it has changed since it was listed".into()))
                }
                None => None,
            }
        })
        .collect())
}

/// Deletes the branches of `picked`, except any that would lose more than
/// was said when it was listed. Returns how many are gone, and why any are
/// not.
pub fn delete_branches(repo: &Path, staying: &Staying, picked: &[Item]) -> (usize, Vec<String>) {
    let mut problems = Vec::new();
    let mut going = Vec::new();
    let again = match look_again(repo, staying, picked) {
        Ok(again) => again,
        Err(error) => return (0, vec![format!("Kept the branches: {error:#}")]),
    };
    for (item, now) in picked.iter().zip(again) {
        match now {
            Some(Ok(now)) => going.push(git::Doomed {
                name: now.name,
                commit: now.commit,
                holds: now.holds,
            }),
            Some(Err(why)) => problems.push(format!("Kept the branch {}: {why}.", item.name)),
            // Deleted elsewhere meanwhile.
            None => {}
        }
    }
    let kept = match git::delete_branches(repo, &going) {
        Ok(kept) => kept,
        Err(error) => {
            problems.push(format!("Kept the branches: {error:#}"));
            return (0, problems);
        }
    };
    let mut count = 0;
    for (branch, kept) in going.iter().zip(kept) {
        let git::Doomed { name, commit, .. } = branch;
        if let Some(why) = kept {
            problems.push(format!("Kept the branch {name}: {why}."));
        } else {
            // Enough to bring it back: `git branch <name> <commit>`.
            log::info!("deleted the branch {name}, at {commit}");
            count += 1;
        }
    }
    (count, problems)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo, worktree_path};

    fn commit(repo: &Path, name: &str) {
        std::fs::write(repo.join(name), format!("{name}\n")).unwrap();
        git(repo, &["add", name]);
        git(repo, &["commit", "-qm", name]);
    }

    fn add_worktree(repo: &Path, name: &str, args: &[&str]) -> PathBuf {
        let path = worktree_path(repo, name);
        let mut all = vec!["worktree", "add", "-q"];
        all.extend(args);
        all.push(path.to_str().unwrap());
        // Without a new branch or none, the branch it's named after.
        if args.is_empty() {
            all.push(name);
        }
        git(repo, &all);
        path
    }

    fn named<'a>(found: &'a [Item], name: &str) -> &'a Item {
        found.iter().find(|item| item.name == name).unwrap()
    }

    fn on_main() -> Staying {
        Staying {
            bases: vec!["main".into()],
            compared: Vec::new(),
        }
    }

    #[test]
    fn branches_say_what_deleting_each_would_lose() {
        let (_dir, repo) = repo();
        // Two unpushed commits, and a branch on top with one more.
        git(&repo, &["switch", "-qc", "work"]);
        commit(&repo, "one");
        commit(&repo, "two");
        git(&repo, &["switch", "-qc", "on-top"]);
        commit(&repo, "three");
        // Pushed, not merged.
        git(&repo, &["switch", "-qc", "pushed", "main"]);
        commit(&repo, "four");
        git(&repo, &["update-ref", "refs/remotes/origin/pushed", "HEAD"]);
        // Squashed, and merged as it is.
        git(&repo, &["switch", "-qc", "squashed", "main"]);
        commit(&repo, "five");
        commit(&repo, "six");
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["merge", "-q", "--squash", "squashed"]);
        git(&repo, &["commit", "-qm", "squashed (#1)"]);
        git(&repo, &["branch", "-q", "merged"]);
        // Not listed: one something is compared with, and `develop`.
        git(&repo, &["branch", "-q", "release/2.0"]);
        git(&repo, &["branch", "-q", "develop"]);
        // Shares no history with main, which mustn't stop the rest.
        git(&repo, &["switch", "-q", "--orphan", "pages"]);
        commit(&repo, "index.html");
        git(&repo, &["switch", "-q", "main"]);

        let found = read(
            &repo,
            &Staying {
                compared: vec!["release/2.0".into()],
                ..on_main()
            },
        )
        .unwrap();
        assert_eq!(found.len(), 6, "{found:?}");
        let about = |name: &str| {
            let item = named(&found, name);
            assert_eq!(item.branch.as_deref(), Some(name));
            (item.group(), item.unpushed, item.loses(false))
        };
        assert_eq!(about("merged"), (Group::Safe, Some(0), false));
        assert_eq!(about("squashed"), (Group::Safe, Some(2), false));
        assert_eq!(about("pushed"), (Group::Check, Some(0), false));
        assert_eq!(about("pages"), (Group::Check, Some(1), true));
        // `on-top` has them too, but may be deleted with it.
        assert_eq!(about("work"), (Group::Check, Some(2), true));
        assert_eq!(about("on-top"), (Group::Check, Some(3), true));
    }

    #[test]
    fn a_worktree_and_its_branch_are_one_item() {
        let (_dir, repo) = repo();
        // Merged; new, with nothing in it yet; and with work of its own.
        let done = add_worktree(&repo, "done", &["-b", "done"]);
        commit(&done, "one");
        git(&repo, &["merge", "-q", "--squash", "done"]);
        git(&repo, &["commit", "-qm", "done (#1)"]);
        add_worktree(&repo, "new", &["-b", "new"]);
        let busy = add_worktree(&repo, "busy", &["-b", "busy"]);
        commit(&busy, "two");
        // On no branch, with a commit only it has.
        let loose = add_worktree(&repo, "loose", &["--detach"]);
        commit(&loose, "three");
        // A long-lived branch's isn't listed.
        git(&repo, &["branch", "-q", "develop"]);
        add_worktree(&repo, "develop", &[]);

        let found = read(
            &repo,
            &Staying {
                compared: vec!["busy".into()],
                ..on_main()
            },
        )
        .unwrap();
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found.iter().all(|item| item.folder.is_some()));
        assert_eq!(named(&found, "done").group(), Group::Safe);
        assert_eq!(named(&found, "new").group(), Group::Check);
        assert!(named(&found, "new").in_base.is_some());
        // Another worktree is compared with it, so the branch stays.
        let busy = named(&found, "busy");
        assert_eq!((busy.branch.as_deref(), busy.loses(true)), (None, false));
        let loose = found.iter().find(|item| item.detached).unwrap();
        assert_eq!((loose.unpushed, loose.loses(false)), (Some(1), true));

        // With the branch kept, a worktree's commits are too.
        let found = read(&repo, &on_main()).unwrap();
        let mut busy = named(&found, "busy").clone();
        assert_eq!((busy.loses(false), busy.loses(true)), (false, true));
        // Not a file that's nowhere else, though.
        let folder = busy.folder.as_mut().unwrap();
        folder.only_here = vec![".env.local".into()];
        assert!(busy.loses(false));
        let mut done = named(&found, "done").clone();
        done.folder.as_mut().unwrap().in_use = Some("uncommitted changes".into());
        assert_eq!(done.group(), Group::InUse);
    }

    /// Just made, perhaps for work that starts tomorrow: not finished, even
    /// once it's brought up to date.
    #[test]
    fn a_new_worktree_isnt_called_finished() {
        let (_dir, repo) = repo();
        let new = add_worktree(&repo, "new", &["-b", "new"]);
        let done = add_worktree(&repo, "done", &["-b", "done"]);
        commit(&done, "one");
        git(&repo, &["merge", "-q", "done"]);
        let untouched = |name: &str| {
            let found = read(&repo, &on_main()).unwrap();
            let item = named(&found, name);
            assert!(item.in_base.is_some());
            (item.group(), item.folder.as_ref().unwrap().untouched)
        };
        assert_eq!(untouched("new"), (Group::Check, Some(true)));
        assert_eq!(untouched("done"), (Group::Safe, Some(false)));
        git(&new, &["merge", "-q", "main"]);
        assert_eq!(untouched("new"), (Group::Check, Some(true)));
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "more"]);
        git(&new, &["rebase", "-q", "main"]);
        git(&new, &["reset", "-q", "--hard", "main"]);
        assert_eq!(untouched("new"), (Group::Check, Some(true)));
        // Without a log there's no telling, so it isn't called finished.
        std::fs::remove_file(repo.join(".git/logs/refs/heads/done")).unwrap();
        assert_eq!(untouched("done"), (Group::Check, None));
    }

    /// Git 3's way to keep branches has no log file for each.
    #[test]
    fn a_new_worktree_is_known_in_a_reftable_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&repo).unwrap();
        // Older Git versions don't support it.
        if git::run(
            &repo,
            &["init", "-q", "-b", "main", "--ref-format=reftable"],
        )
        .is_err()
        {
            return;
        }
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.com"]);
        commit(&repo, "first");
        add_worktree(&repo, "new", &["-b", "new"]);
        let done = add_worktree(&repo, "done", &["-b", "done"]);
        commit(&done, "one");
        git(&repo, &["merge", "-q", "done"]);
        let found = read(&repo, &on_main()).unwrap();
        assert_eq!(named(&found, "new").group(), Group::Check);
        assert_eq!(named(&found, "done").group(), Group::Safe);
    }

    #[test]
    fn a_worktree_that_moved_isnt_as_listed() {
        let (_dir, repo) = repo();
        let work = add_worktree(&repo, "work", &["-b", "work"]);
        let one = add_worktree(&repo, "one", &["--detach"]);
        let two = add_worktree(&repo, "two", &["--detach"]);
        let found = read(&repo, &on_main()).unwrap();
        assert!(found.iter().all(|item| item.is_as_listed(&repo)));
        // At one commit, so called the same, but not the same.
        let at = |path: &Path| {
            let is_it = |item: &&Item| item.folder.as_ref().unwrap().path == path;
            found.iter().find(is_it).unwrap()
        };
        assert_eq!(at(&one).name, at(&two).name);
        assert_ne!(at(&one).key(), at(&two).key());
        // Off its branch, where a commit would be nowhere else.
        git(&work, &["switch", "-q", "--detach"]);
        assert!(!at(&work).is_as_listed(&repo));
        git(&one, &["commit", "-q", "--allow-empty", "-m", "new"]);
        assert!(!at(&one).is_as_listed(&repo));
        // Its folder deleted by hand, there's only Git's record of it left.
        std::fs::remove_dir_all(&two).unwrap();
        assert!(at(&two).is_as_listed(&repo));
    }

    /// A branch merged into the branch it was made from, not into main.
    #[test]
    fn a_branch_can_be_in_the_one_it_was_made_from() {
        let (_dir, repo) = repo();
        for name in ["release", "parent"] {
            git(&repo, &["switch", "-qc", name, "main"]);
            commit(&repo, name);
        }
        git(&repo, &["branch", "-q", "fix", "release"]);
        git(&repo, &["branch", "-q", "child", "parent"]);
        git(&repo, &["switch", "-q", "main"]);
        git::record_base(&repo, "fix", "refs/heads/release").unwrap();
        git::record_base(&repo, "child", "refs/heads/parent").unwrap();
        let in_base = |name: &str| {
            let found = read(&repo, &on_main()).unwrap();
            named(&found, name).in_base.clone()
        };
        // `release` and `parent` are listed as well, so they keep nothing.
        assert_eq!(in_base("fix"), None);
        assert_eq!(in_base("child"), None);
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/release", "release"],
        );
        git::record_base(&repo, "fix", "refs/remotes/origin/release").unwrap();
        assert_eq!(in_base("fix").as_deref(), Some("origin/release"));
    }

    #[test]
    fn deleting_keeps_what_changed_since_it_was_listed() {
        let (_dir, repo) = repo();
        for name in ["gone", "moved", "taken", "elsewhere"] {
            git(&repo, &["branch", "-q", name]);
        }
        let picked = read(&repo, &on_main()).unwrap();
        assert_eq!(picked.len(), 4);
        git(&repo, &["switch", "-q", "moved"]);
        commit(&repo, "new");
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["branch", "-q", "-D", "elsewhere"]);
        add_worktree(&repo, "taken", &[]);

        let (count, problems) = delete_branches(&repo, &on_main(), &picked);
        let problems = problems.join("\n");
        assert_eq!(count, 1);
        assert!(
            problems.contains("branch moved: it has changed"),
            "{problems}"
        );
        assert!(problems.contains("taken"), "{problems}");
        assert!(!problems.contains("elsewhere"), "{problems}");
        let exists = |name: &str| git::ref_exists(&repo, &format!("refs/heads/{name}"));
        assert!(!exists("gone") && exists("moved") && exists("taken"));
    }

    /// The branch hasn't moved, but what kept its work has: main was reset to
    /// before the merge, or the remote's copy pruned.
    #[test]
    fn deleting_keeps_what_nothing_else_has_any_more() {
        let (_dir, repo) = repo();
        for name in ["squashed", "pushed", "agreed"] {
            git(&repo, &["switch", "-qc", name, "main"]);
            commit(&repo, name);
        }
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/pushed", "pushed"],
        );
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["merge", "-q", "--squash", "squashed"]);
        git(&repo, &["commit", "-qm", "squashed (#1)"]);
        let picked = read(&repo, &on_main()).unwrap();
        assert_eq!(picked.len(), 3);
        assert_eq!(named(&picked, "squashed").group(), Group::Safe);
        assert!(!named(&picked, "pushed").loses(true));
        git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        git(&repo, &["update-ref", "-d", "refs/remotes/origin/pushed"]);

        let (count, problems) = delete_branches(&repo, &on_main(), &picked);
        let problems = problems.join("\n");
        // What was said to be lost, and picked anyway, still goes.
        assert_eq!(count, 1, "{problems}");
        assert!(
            problems.contains("squashed: main no longer has"),
            "{problems}"
        );
        assert!(
            problems.contains("pushed: more of its commits"),
            "{problems}"
        );
        let exists = |name: &str| git::ref_exists(&repo, &format!("refs/heads/{name}"));
        assert!(exists("squashed") && exists("pushed") && !exists("agreed"));
    }

    #[test]
    fn an_alias_keeps_nothing_and_what_main_stands_for_stays() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "work"]);
        commit(&repo, "one");
        git(
            &repo,
            &["symbolic-ref", "refs/heads/alias", "refs/heads/work"],
        );
        git(&repo, &["switch", "-q", "main"]);
        let found = read(&repo, &on_main()).unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].unpushed, Some(1));
        assert!(found[0].loses(false));
        // Deleting it would leave `develop` leading nowhere.
        git(
            &repo,
            &["symbolic-ref", "refs/heads/develop", "refs/heads/work"],
        );
        assert!(read(&repo, &on_main()).unwrap().is_empty());
    }

    #[test]
    fn a_folders_size_is_added_up_until_told_to_stop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        for name in ["a", "sub/b"] {
            std::fs::write(dir.path().join(name), vec![1; 100_000]).unwrap();
        }
        let size = disk_size(dir.path(), || true).unwrap();
        assert!((200_000..300_000).contains(&size), "{size}");
        // Another name for the same file takes no more room.
        #[cfg(unix)]
        {
            std::fs::hard_link(dir.path().join("a"), dir.path().join("c")).unwrap();
            assert_eq!(disk_size(dir.path(), || true), Some(size));
        }
        assert_eq!(disk_size(dir.path(), || false), None);
    }
}
