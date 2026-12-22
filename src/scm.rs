//! The worktree's uncommitted changes as Git sees them, Staged and not, and
//! the actions that move them: stage, unstage and discard, a file or a hunk
//! at a time.
//!
//! Reading:
//! - One private copy of the index per refresh ([`git::PrivateIndex`])
//!   feeds `git status`, the staged diff and the unstaged diff, so the
//!   three agree with each other and none of them takes `index.lock` from
//!   an agent committing at the same moment. The review since the branch
//!   it was made from ([`diff::collect_with`]) reads the same copy.
//! - Conflicted files are listed from `status` alone: their diffs are
//!   combined diffs, which the diff parser skips.
//!
//! Writing, all through Git itself, as VS Code, lazygit and magit do:
//! - Paths go on standard input, NUL-separated, as literal pathspecs, so
//!   names like `*`, `-rf`, names with newlines and names that aren't UTF-8
//!   mean only themselves, and long lists never hit argument limits.
//! - Whatever writes the index waits out another Git's `index.lock` for a
//!   moment, then says what Git said. The lock is never deleted.
//! - What a discard overwrites goes to the Trash first.
//! - A hunk is cut byte for byte from a fresh diff of its file and sent to
//!   `git apply` only if it's the hunk that was shown.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::diff::{self, Changes, FileDiff, FileStatus, Hunk};
use crate::git;

/// Where a file's change is: Git's index, or the working tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Staged,
    /// "Changes": the working tree against the index, new files included.
    Unstaged,
}

/// A file with a merge conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub path: PathBuf,
    /// Git's two letters for it: `UU`, `AA`, `DU`…
    pub code: [u8; 2],
}

impl Conflict {
    /// What happened on each side, in words.
    pub fn describe(&self) -> &'static str {
        match &self.code {
            b"DD" => "Deleted by both",
            b"AU" => "Added by us",
            b"UD" => "Deleted by them",
            b"UA" => "Added by them",
            b"DU" => "Deleted by us",
            b"AA" => "Added by both",
            _ => "Changed by both",
        }
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
}

/// What `git status --porcelain=v2` says that the diffs don't.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Whether there's a commit yet. Before the first, there's nothing to
    /// unstage to, and the staged diff is against the empty tree.
    pub born: bool,
    pub conflicts: Vec<Conflict>,
    /// New files Git doesn't ignore, every one listed.
    pub untracked: Vec<PathBuf>,
    /// Submodules with any change, which aren't discarded from here.
    pub submodules: HashSet<PathBuf>,
    /// A merge is under way (`MERGE_HEAD` exists): committing finishes it,
    /// even with nothing staged.
    pub merging: bool,
    /// The commits a push would send.
    pub unpushed: Unpushed,
}

/// What a push would send, beside the push button.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Unpushed {
    /// Not on a branch, no commits yet, or no `origin` to compare with.
    #[default]
    Unknown,
    /// `origin` has the branch: how far ahead of it HEAD is, and behind.
    /// That's `origin/<branch>`, where the push button pushes, whatever
    /// upstream the branch was set to track.
    Tracking {
        upstream: String,
        ahead: u32,
        behind: u32,
    },
    /// The branch isn't on `origin` yet (or was deleted from it): the
    /// commits `origin` has nowhere, which a push publishes.
    NotOnRemote { branch: String, commits: u32 },
}

/// Parses `git status --porcelain=v2 -z --branch`.
///
/// Records, each NUL-terminated:
/// - `# branch.oid <commit>|(initial)` and other headers;
/// - `1 XY sub mH mI mW hH hI path` for an ordinary change;
/// - `2 XY sub mH mI mW hH hI Xscore path`, then its old path, for a rename
///   or copy;
/// - `u XY sub m1 m2 m3 mW h1 h2 h3 path` for a conflict;
/// - `? path` untracked, `! path` ignored.
pub fn parse_status(output: &[u8]) -> Status {
    let mut status = Status {
        born: true,
        ..Status::default()
    };
    let mut head = None;
    let mut records = output.split(|&b| b == 0).filter(|r| !r.is_empty());
    while let Some(record) = records.next() {
        let fields = |n: usize| record.splitn(n, |&b| b == b' ').collect::<Vec<_>>();
        match record.first() {
            Some(b'#') => {
                if record == b"# branch.oid (initial)" {
                    status.born = false;
                } else if let Some(name) = record.strip_prefix(b"# branch.head ")
                    && name != b"(detached)"
                {
                    head = Some(String::from_utf8_lossy(name).into_owned());
                }
            }
            Some(b'1') => {
                let f = fields(9);
                if let [_, _, sub, .., path] = f[..]
                    && f.len() == 9
                    && sub.starts_with(b"S")
                {
                    status.submodules.insert(git::path_from_bytes(path));
                }
            }
            Some(b'2') => {
                let f = fields(10);
                // The old path is the next record.
                records.next();
                if let [_, _, sub, .., path] = f[..]
                    && f.len() == 10
                    && sub.starts_with(b"S")
                {
                    status.submodules.insert(git::path_from_bytes(path));
                }
            }
            Some(b'u') => {
                let f = fields(11);
                if let [_, xy, sub, .., path] = f[..]
                    && f.len() == 11
                    && let [x, y] = xy[..]
                {
                    let path = git::path_from_bytes(path);
                    if sub.starts_with(b"S") {
                        status.submodules.insert(path.clone());
                    }
                    status.conflicts.push(Conflict { path, code: [x, y] });
                }
            }
            Some(b'?') => {
                if let Some(path) = record.strip_prefix(b"? ")
                    // A trailing slash marks a nested repository, not a file.
                    && !path.ends_with(b"/")
                {
                    status.untracked.push(git::path_from_bytes(path));
                }
            }
            _ => {}
        }
    }
    // The branch, to be compared with `origin` by [`against_origin`].
    // The upstream Git reports isn't used: the push button pushes to
    // `origin/<branch>` whatever the branch tracks.
    status.unpushed = match head {
        Some(branch) if status.born => Unpushed::NotOnRemote { branch, commits: 0 },
        _ => Unpushed::Unknown,
    };
    status
}

/// What a push of `branch` to `origin` would send, as the push button
/// pushes it: `git push origin HEAD`, to `origin/<branch>`.
fn against_origin(worktree: &Path, branch: &str) -> Result<Unpushed> {
    let remote = format!("refs/remotes/origin/{branch}");
    let exists = git::execute(
        git::command(worktree).args([
            "rev-parse",
            "--quiet",
            "--verify",
            &format!("{remote}^{{commit}}"),
        ]),
        None,
        git::TIMEOUT,
    )?;
    if !exists.status.success() {
        return Ok(match not_on_origin(worktree)? {
            Some(commits) => Unpushed::NotOnRemote {
                branch: branch.to_string(),
                commits,
            },
            None => Unpushed::Unknown,
        });
    }
    // "2\t1": HEAD's commits the remote lacks, then the remote's HEAD lacks.
    let range = format!("HEAD...{remote}");
    let args = ["rev-list", "--count", "--left-right", range.as_str()];
    let output = git::execute(git::command(worktree).args(args), None, git::TIMEOUT)?;
    let text = String::from_utf8_lossy(&git::check(output, &args)?).into_owned();
    let mut counts = text.split_whitespace().map(str::parse::<u32>);
    let (Some(Ok(ahead)), Some(Ok(behind))) = (counts.next(), counts.next()) else {
        return Ok(Unpushed::Unknown);
    };
    Ok(Unpushed::Tracking {
        upstream: format!("origin/{branch}"),
        ahead,
        behind,
    })
}

/// How many of HEAD's commits `origin` has nowhere, for a branch not on it
/// yet. None if there's no `origin` branch to compare with, when every
/// commit would count.
fn not_on_origin(worktree: &Path) -> Result<Option<u32>> {
    let refs = [
        "for-each-ref",
        "--count=1",
        "--format=x",
        "refs/remotes/origin/",
    ];
    let output = git::execute(git::command(worktree).args(refs), None, git::TIMEOUT)?;
    if git::check(output, &refs)?.is_empty() {
        return Ok(None);
    }
    let count = ["rev-list", "--count", "HEAD", "--not", "--remotes=origin"];
    let output = git::execute(git::command(worktree).args(count), None, git::TIMEOUT)?;
    let text = String::from_utf8_lossy(&git::check(output, &count)?)
        .trim()
        .to_string();
    Ok(text.parse().ok())
}

fn status(worktree: &Path, index: &git::PrivateIndex) -> Result<Status> {
    let args = [
        "status",
        "--porcelain=v2",
        "-z",
        "--branch",
        "--untracked-files=all",
        // A rename is one row, as the staged diff shows it.
        "--renames",
    ];
    let output = git::execute(index.command(worktree).args(args), None, git::TIMEOUT)?;
    let mut status = parse_status(&git::check(output, &args)?);
    // Exit code 1, and nothing printed, when there's no merge.
    let merge = git::execute(
        git::command(worktree).args(["rev-parse", "--quiet", "--verify", "MERGE_HEAD"]),
        None,
        git::TIMEOUT,
    )?;
    status.merging = merge.status.success();
    if let Unpushed::NotOnRemote { branch, .. } = &status.unpushed {
        status.unpushed = against_origin(worktree, &branch.clone())?;
    }
    Ok(status)
}

/// The uncommitted changes, Staged first.
#[derive(Clone, Debug, Default)]
pub struct Local {
    /// Staged files, then unstaged ones, each part in the tree's order.
    pub files: Vec<FileDiff>,
    /// How many of `files` are staged.
    pub staged: usize,
    pub status: Status,
}

#[cfg(test)]
impl Local {
    pub fn staged(&self) -> &[FileDiff] {
        &self.files[..self.staged]
    }

    pub fn unstaged(&self) -> &[FileDiff] {
        &self.files[self.staged..]
    }

    pub fn section(&self, ix: usize) -> Section {
        if ix < self.staged {
            Section::Staged
        } else {
            Section::Unstaged
        }
    }
}

/// Everything a refresh of the CHANGES panel reads, from one index copy.
pub struct Read {
    pub local: Local,
    pub since: Result<Changes>,
}

/// Reads the uncommitted changes and the review since `base`. Files in the
/// `expanded` sets are kept even when big.
///
/// Every Git process costs its start-up time, tens of milliseconds in a big
/// repository, so the ones that don't need each other run at once: status,
/// the staged diff, the unstaged diff, and the review (where the branch
/// split, then its diff and staged names). All read the same index copy.
pub fn read(
    worktree: &Path,
    base: Option<&str>,
    since_expanded: &HashSet<PathBuf>,
    local_expanded: &HashSet<PathBuf>,
    limits: diff::Limits,
) -> Result<Read> {
    let index = git::PrivateIndex::of(worktree)?;
    let index = &index;
    let diff_of = |extra: &[&str]| -> Result<diff::Parser<'_>> {
        let mut parser = diff::Parser::new(local_expanded, limits).hashing();
        diff::stream_diff(worktree, index, extra, &mut parser)?;
        Ok(parser)
    };
    let (status, staged, unstaged, since) = std::thread::scope(|scope| {
        let status = scope.spawn(|| status(worktree, index));
        // Against HEAD, the usual case; before the first commit there's
        // none, and it's read again against the empty tree below.
        let staged = scope.spawn(|| diff_of(&["--cached", "--end-of-options", "HEAD", "--"]));
        // A file and its copy under a new name are two files here, each of
        // which can be staged; the review shows them as a rename.
        let unstaged = scope.spawn(|| diff_of(&["--no-renames", "--"]));
        let since = git::comparison(worktree, base).and_then(|compared| {
            diff::collect_tracked(worktree, index, compared, since_expanded, limits)
        });
        let join = "reading changes panicked";
        (
            status.join().expect(join),
            staged.join().expect(join),
            unstaged.join().expect(join),
            since,
        )
    });
    let status = status?;
    let staged = if status.born {
        staged?
    } else {
        let empty = git::empty_tree(worktree)?;
        diff_of(&["--cached", "--end-of-options", &empty, "--"])?
    };
    let mut staged = staged.files;
    for file in &mut staged {
        file.new_from_index = true;
    }
    let mut unstaged = unstaged?;
    for path in &status.untracked {
        unstaged.untracked(worktree, path.clone());
    }
    let mut unstaged = unstaged.files;
    crate::change_tree::sort(&mut staged);
    crate::change_tree::sort(&mut unstaged);
    let mut words = diff::WordBudget::new();
    for hunk in staged
        .iter_mut()
        .chain(&mut unstaged)
        .flat_map(|f| &mut f.hunks)
    {
        diff::emphasize(&mut hunk.lines, &mut words);
    }
    let since = since
        .map(|tracked| diff::collect_untracked(worktree, tracked, &status.untracked, &unstaged));
    let count = staged.len();
    staged.extend(unstaged);
    Ok(Read {
        local: Local {
            files: staged,
            staged: count,
            status,
        },
        since,
    })
}

// ---------- Actions ----------

/// How long an action waits for another Git's `index.lock` before giving
/// up with Git's own message.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Runs Git with `input` on its standard input and pathspecs taken
/// literally, trying again while another Git holds `index.lock`.
fn run_writing(worktree: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    write_checked(worktree, args, input, || Ok(()))
}

/// Recheck paths after lock contention. Another Git may have changed
/// their types while we were waiting.
fn write_checked(
    worktree: &Path,
    args: &[&str],
    input: &[u8],
    check: impl Fn() -> Result<()>,
) -> Result<Vec<u8>> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        check()?;
        let mut cmd = git::command(worktree);
        cmd.arg("--literal-pathspecs").args(args);
        let output = git::execute(&mut cmd, Some(input.to_vec()), git::TIMEOUT)?;
        if !output.status.success()
            && lock_busy(&output.stderr)
            && Instant::now() + Duration::from_millis(100) < deadline
        {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        return git::check(output, args);
    }
}

/// Whether Git failed because another Git holds the index lock.
fn lock_busy(stderr: &[u8]) -> bool {
    let message = String::from_utf8_lossy(stderr);
    message.contains("index.lock") && message.contains("File exists")
}

/// Paths as Git reads them from `--pathspec-from-file` with
/// `--pathspec-file-nul`.
fn pathspecs<'a>(paths: impl IntoIterator<Item = &'a Path>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for path in paths {
        bytes.extend(git::path_to_bytes(path));
        bytes.push(0);
    }
    bytes
}

const FROM_STDIN: [&str; 2] = ["--pathspec-from-file=-", "--pathspec-file-nul"];

/// Stages the files as they are on disk: changes, new files and deletions.
pub fn stage(worktree: &Path, paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let args = ["add", "--all", FROM_STDIN[0], FROM_STDIN[1]];
    write_checked(
        worktree,
        &args,
        &pathspecs(paths.iter().map(PathBuf::as_path)),
        || check_stage_paths(worktree, paths),
    )
    .map(drop)
    .context("couldn't stage")
}

fn check_stage_paths(worktree: &Path, paths: &[PathBuf]) -> Result<()> {
    // Even literal Git pathspecs recurse into directories. Only an
    // existing gitlink is a directory we can stage as a single entry.
    let mut directories = HashSet::new();
    for path in paths {
        match std::fs::symlink_metadata(worktree.join(path)) {
            Ok(info) if info.is_dir() => {
                directories.insert(path.clone());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if !directories.is_empty() {
        let paths: Vec<_> = directories.iter().cloned().collect();
        for batch in git::argument_batches(&paths) {
            let mut cmd = git::command(worktree);
            let args = ["--literal-pathspecs", "ls-files", "--stage", "-z", "--"];
            cmd.args(args).args(batch);
            let output = git::execute_bounded(&mut cmd, None, git::TIMEOUT, 8 * 1024 * 1024)?;
            for record in git::nul_fields(&git::check(output, &args)?) {
                if record.starts_with(b"160000 ")
                    && let Some(tab) = record.iter().position(|&b| b == b'\t')
                {
                    directories.remove(&git::path_from_bytes(&record[tab + 1..]));
                }
            }
        }
        if let Some(path) = directories.iter().next() {
            bail!(
                "{} is now a folder. Move it aside before staging its deletion.",
                crate::paths::display(path)
            );
        }
    }
    Ok(())
}

/// Takes the files out of what's staged, leaving them on disk as they are.
/// A rename is unstaged by both of its names, which the caller passes.
pub fn unstage(worktree: &Path, paths: &[PathBuf], born: bool) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let input = pathspecs(paths.iter().map(PathBuf::as_path));
    let result = if born {
        let args = ["restore", "--staged", FROM_STDIN[0], FROM_STDIN[1]];
        run_writing(worktree, &args, &input)
    } else {
        // Before the first commit there's nothing to restore from: the
        // files leave the index, and stay on disk. `-f` because what's
        // staged differs from the file, which is the point of unstaging.
        let args = [
            "rm",
            "--cached",
            "-f",
            "-q",
            "--ignore-unmatch",
            FROM_STDIN[0],
            FROM_STDIN[1],
        ];
        run_writing(worktree, &args, &input)
    };
    result.map(drop).context("couldn't unstage")
}

/// What a discard does to one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Discard {
    /// A tracked file goes back to what's staged.
    Restore(PathBuf),
    /// A new file goes to the Trash.
    Trash(PathBuf),
    /// A file added with `git add -N`: it goes to the Trash, and its
    /// placeholder leaves the index.
    TrashIntended(PathBuf),
}

impl Discard {
    /// How a file in Changes is discarded.
    pub fn of(file: &FileDiff) -> Self {
        match file.status {
            FileStatus::Untracked => Discard::Trash(file.path.clone()),
            FileStatus::Added => Discard::TrashIntended(file.path.clone()),
            _ => Discard::Restore(file.path.clone()),
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Discard::Restore(path) | Discard::Trash(path) | Discard::TrashIntended(path) => path,
        }
    }
}

/// Throws away the changes on disk, keeping what's staged. Every file a
/// restore overwrites is copied to the Trash first, and nothing is
/// overwritten if a copy fails.
pub fn discard(worktree: &Path, files: &[Discard]) -> Result<()> {
    // Validate the whole batch before touching any file, including
    // untracked entries that may have been replaced since the prompt.
    for file in files {
        crate::file_ops::discard_entry(worktree, file.path())?;
    }
    let restore: Vec<&Path> = files
        .iter()
        .filter_map(|f| match f {
            Discard::Restore(path) => Some(path.as_path()),
            _ => None,
        })
        .collect();
    if !restore.is_empty() {
        let backup = crate::file_ops::trash_copies(worktree, &restore)?;
        let args = ["restore", "--worktree", FROM_STDIN[0], FROM_STDIN[1]];
        let restored = write_checked(worktree, &args, &pathspecs(restore.iter().copied()), || {
            as_copied(&backup)
        });
        explained(restored, || "couldn't discard".to_string())?;
    }
    let mut intended = Vec::new();
    for file in files {
        match file {
            Discard::Trash(path) => crate::file_ops::trash(worktree, path)?,
            Discard::TrashIntended(path) => {
                crate::file_ops::trash(worktree, path)?;
                intended.push(path.as_path());
            }
            Discard::Restore(_) => {}
        }
    }
    if !intended.is_empty() {
        let args = [
            "rm",
            "--cached",
            "-f",
            "-q",
            "--ignore-unmatch",
            FROM_STDIN[0],
            FROM_STDIN[1],
        ];
        run_writing(worktree, &args, &pathspecs(intended)).context("couldn't discard")?;
    }
    Ok(())
}

/// Fails with [`ChangedSinceShown`] if a file was written since its copy
/// went to the Trash, which happens just before Git runs. An agent's write
/// in between would otherwise be overwritten with no copy anywhere.
fn as_copied(backup: &crate::file_ops::Backup) -> Result<()> {
    match backup.changed()? {
        Some(_) => Err(ChangedSinceShown.into()),
        None => Ok(()),
    }
}

/// Says what failed, except for [`ChangedSinceShown`], which is shown as
/// it is.
fn explained<T>(result: Result<T>, what: impl FnOnce() -> String) -> Result<T> {
    match result {
        Err(error) if error.is::<ChangedSinceShown>() => Err(error),
        result => result.with_context(what),
    }
}

/// Whether the file still has conflict markers: a line starting with
/// `<<<<<<< ` and one starting with `>>>>>>> `.
pub fn has_conflict_markers(worktree: &Path, path: &Path) -> bool {
    use std::io::BufRead as _;
    let full = worktree.join(path);
    match std::fs::symlink_metadata(&full) {
        Ok(info) if info.is_symlink() || info.is_dir() => return false,
        Ok(info) if !info.is_file() => return true,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
        _ => {}
    }
    let Ok(file) = std::fs::File::open(full) else {
        return true;
    };
    let mut reader = std::io::BufReader::new(file);
    let mut open = false;
    let mut prefix = Vec::with_capacity(8);
    loop {
        // Only the first eight bytes matter, even on a multi-GB line.
        prefix.clear();
        use std::io::Read as _;
        match reader.by_ref().take(8).read_until(b'\n', &mut prefix) {
            Ok(0) => return false,
            Err(_) => return true,
            _ => {}
        }
        let line = prefix.trim_ascii_end();
        if line == b"<<<<<<<" {
            open = true;
        }
        if open && line == b">>>>>>>" {
            return true;
        }
        if !prefix.ends_with(b"\n") && reader.skip_until(b'\n').is_err() {
            return true;
        }
    }
}

// ---------- Hunks ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HunkAction {
    /// A hunk of Changes, into what's staged.
    Stage,
    /// A hunk of Staged, back out of it.
    Unstage,
    /// A hunk of Changes, thrown away on disk.
    Discard,
}

/// The file changed between being shown and the action: nothing was done,
/// and the panel should read it again.
#[derive(Debug)]
pub struct ChangedSinceShown;

impl std::fmt::Display for ChangedSinceShown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "The file changed since it was shown, so nothing was done. It's shown again now.",
        )
    }
}

impl std::error::Error for ChangedSinceShown {}

/// Whether a hunk of `file`, or lines of one, can be staged on their own:
/// a text file whose every line was read. Binary files, Git LFS files,
/// symlinks, submodules and type changes go as whole files, as they do in
/// every Git client; a big file's lines can be once it's shown.
pub fn hunks_allowed(file: &FileDiff) -> bool {
    matches!(
        file.status,
        FileStatus::Modified
            | FileStatus::Added
            | FileStatus::Deleted
            | FileStatus::Renamed
            | FileStatus::Untracked
    ) && !file.special
        && file.whole()
        && file.hunks.iter().all(|h| h.digest != 0)
}

/// The file a hunk action is for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HunkFile {
    pub path: PathBuf,
    /// A staged rename's old name, so its diff is read as the rename shown.
    pub old_path: Option<PathBuf>,
    /// New to Git: its diff is read as if it were added.
    pub untracked: bool,
}

impl HunkFile {
    pub fn of(file: &FileDiff) -> Self {
        Self {
            path: file.path.clone(),
            old_path: file.old_path.clone(),
            untracked: file.status == FileStatus::Untracked,
        }
    }
}

/// Stages, unstages or discards hunk `ix` of the file, `shown` as it was
/// drawn: all of it, or with `picked`, only the changed lines at those
/// places in it. The hunk is cut byte for byte from a fresh diff of the
/// file, and sent only if every byte of it is the one shown; otherwise the
/// error is [`ChangedSinceShown`].
pub fn apply_hunk(
    worktree: &Path,
    file: &HunkFile,
    action: HunkAction,
    born: bool,
    shown: &Hunk,
    ix: usize,
    picked: Option<&BTreeSet<usize>>,
) -> Result<()> {
    let name = || crate::paths::display(&file.path);
    if lfs(worktree, &file.path) {
        bail!(
            "{} is stored with Git LFS, so it's staged as a whole file.",
            name()
        );
    }
    let patch = fresh_patch(worktree, file, action, born)?;
    if binary_patch(&patch) {
        bail!(
            "Git sees {} as binary, so it's staged as a whole file.",
            name()
        );
    }
    let chosen = split_patch(&patch)
        .and_then(|(header, hunks)| pick_hunk(&hunks, shown, ix).map(|hunk| (header, hunk)));
    let Some((header, chosen)) = chosen else {
        // Only while it's still new: one staged since has no diff here
        // because it changed, not because of how Git stages it.
        if file.untracked
            && untracked(worktree, &file.path)?
            && disk_is_shown(worktree, &file.path, shown)
        {
            bail!(
                "Git changes {} as it stages it (a filter or line endings), so it's staged \
                 as a whole file.",
                name()
            );
        }
        return Err(ChangedSinceShown.into());
    };
    let input = build_patch(header, chosen, action, picked)?;
    let (args, backup): (&[&str], _) = match action {
        HunkAction::Stage => (&["apply", "--cached", "--whitespace=nowarn", "-"], None),
        HunkAction::Unstage => (
            &["apply", "--cached", "--reverse", "--whitespace=nowarn", "-"],
            None,
        ),
        HunkAction::Discard => (
            &["apply", "--reverse", "--whitespace=nowarn", "-"],
            Some(crate::file_ops::trash_copies(worktree, &[&file.path])?),
        ),
    };
    let what = if picked.is_some() {
        "the lines"
    } else {
        "the hunk"
    };
    let applied = write_checked(worktree, args, &input, || {
        backup.as_ref().map_or(Ok(()), as_copied)
    });
    explained(applied.map(drop), || {
        format!("couldn't apply {what} to {}", name())
    })
}

/// Whether Git's index doesn't have `path`: it's still a new file, not
/// one staged since it was shown.
fn untracked(worktree: &Path, path: &Path) -> Result<bool> {
    let args = ["--literal-pathspecs", "ls-files", "-z", "--"];
    let mut cmd = git::command(worktree);
    cmd.args(args).arg(path);
    let output = git::execute(&mut cmd, None, git::TIMEOUT)?;
    Ok(git::check(output, &args)?.is_empty())
}

/// Whether Git LFS stores `path`, whose diff is then of its pointer.
fn lfs(worktree: &Path, path: &Path) -> bool {
    let mut cmd = git::command(worktree);
    cmd.args(["check-attr", "-z", "filter", "--"]).arg(path);
    let Ok(output) = git::execute(&mut cmd, None, git::TIMEOUT) else {
        return false;
    };
    // `path NUL filter NUL value NUL`
    let fields: Vec<&[u8]> = output.stdout.split(|&b| b == 0).collect();
    fields.get(2) == Some(&&b"lfs"[..])
}

/// The diff of the file alone, as the panel read it: the staged diff for
/// Unstage, the working tree's for the others. A new file is marked as
/// intended in a private index copy first, so Git writes its diff.
fn fresh_patch(
    worktree: &Path,
    file: &HunkFile,
    action: HunkAction,
    born: bool,
) -> Result<Vec<u8>> {
    let index = git::PrivateIndex::of(worktree)?;
    let unstage = action == HunkAction::Unstage;
    if file.untracked && !unstage {
        let mut cmd = index.command(worktree);
        cmd.args(["--literal-pathspecs", "add", "--intent-to-add"])
            .args(FROM_STDIN);
        let output = git::execute(
            &mut cmd,
            Some(pathspecs([file.path.as_path()])),
            git::TIMEOUT,
        )?;
        git::check(output, &["add", "--intent-to-add"])?;
    }
    let against = match (unstage, born) {
        (true, true) => Some("HEAD".to_string()),
        (true, false) => Some(git::empty_tree(worktree)?),
        (false, _) => None,
    };
    let mut args: Vec<&str> = diff::DIFF_ARGS.to_vec();
    match &against {
        Some(against) => args.extend(["--cached", "--end-of-options", against]),
        // As the Changes part reads it: a file and its new copy elsewhere
        // are two files, each of which can be staged.
        None => args.push("--no-renames"),
    }
    args.push("--");
    let mut cmd = index.command(worktree);
    cmd.arg("--literal-pathspecs").args(&args);
    if unstage && let Some(old) = &file.old_path {
        cmd.arg(old);
    }
    cmd.arg(&file.path);
    // Keep the raw bytes for git apply, but never buffer an unlimited
    // diff (including a single line truncated by the display parser).
    let output = git::execute_bounded(&mut cmd, None, git::TIMEOUT, 40 * 1024 * 1024)
        .map_err(patch_read_error)?;
    git::check(output, &args)
}

fn patch_read_error(error: anyhow::Error) -> anyhow::Error {
    if error
        .downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::FileTooLarge)
    {
        error.context("The patch exceeds the 40 MiB limit. Try the whole file")
    } else {
        error
    }
}

/// Whether Git wrote the patch's file as binary.
fn binary_patch(patch: &[u8]) -> bool {
    patch
        .split(|&b| b == b'\n')
        .take_while(|line| !line.starts_with(b"@@ "))
        .any(|line| line.starts_with(b"Binary files ") || line == b"GIT binary patch")
}

/// Whether the new file on disk still reads as the hunk shown, so Git's
/// diff of it differs only by what Git does to it on the way in.
fn disk_is_shown(worktree: &Path, path: &Path, shown: &Hunk) -> bool {
    let expanded = HashSet::from([path.to_path_buf()]);
    let limits = diff::Limits {
        untracked_total: diff::Limits::DEFAULT.untracked_bytes,
        ..diff::Limits::DEFAULT
    };
    let mut parser = diff::Parser::new(&expanded, limits).hashing();
    parser.untracked(worktree, path.to_path_buf());
    parser
        .files
        .first()
        .and_then(|f| f.hunks.first())
        .is_some_and(|hunk| hunk.digest == shown.digest)
}

/// A one-file patch's header, up to its first hunk, and its hunks, each
/// from its `@@` line to the next. `None` unless it's one ordinary file.
fn split_patch(patch: &[u8]) -> Option<(&[u8], Vec<&[u8]>)> {
    let mut starts = Vec::new();
    let mut files = 0;
    let mut at = 0;
    for line in patch.split_inclusive(|&b| b == b'\n') {
        if starts.is_empty() && line.starts_with(b"diff --git ") {
            files += 1;
        } else if line.starts_with(b"diff --cc ") || line.starts_with(b"diff --combined ") {
            return None;
        } else if line.starts_with(b"@@ ") {
            starts.push(at);
        } else if line.starts_with(b"diff --git ") {
            // A second file after the first one's hunks: a type change.
            return None;
        }
        at += line.len();
    }
    if files != 1 || starts.is_empty() {
        return None;
    }
    let header = &patch[..starts[0]];
    let hunks = starts
        .iter()
        .enumerate()
        .map(|(i, &start)| &patch[start..starts.get(i + 1).copied().unwrap_or(patch.len())])
        .collect();
    Some((header, hunks))
}

/// The hunk in `hunks` that is `shown`: the one at `ix` if it matches,
/// else the only one that does. Repeated lines can make two hunks look
/// alike, so a match elsewhere must be the only one.
fn pick_hunk<'a>(hunks: &[&'a [u8]], shown: &Hunk, ix: usize) -> Option<&'a [u8]> {
    if let Some(hunk) = hunks.get(ix)
        && same_hunk(hunk, shown)
    {
        return Some(hunk);
    }
    let mut matching = hunks.iter().filter(|h| same_hunk(h, shown));
    let first = matching.next()?;
    matching.next().is_none().then_some(*first)
}

/// Whether the raw hunk is the one the parser read into `shown`, every
/// byte of it, long lines and names that aren't UTF-8 included.
fn same_hunk(raw: &[u8], shown: &Hunk) -> bool {
    let mut digest = crate::text::FNV_START;
    let mut lines = 0;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        digest = diff::digest_line(digest, crate::text::fnv1a(crate::text::FNV_START, line));
        lines += 1;
    }
    digest == shown.digest && lines == shown.lines.len() + 1
}

/// The patch that does `action` to the hunk with only the `picked` changed
/// lines (all of them without), as `git add -p` and git-gui build one.
/// Only the side being written changes: staging, a line not picked is left
/// out if it's added and kept as context if it's removed; unstaging and
/// discarding, which apply in reverse, the other way round. The side Git
/// matches against stays exactly as it was read.
///
/// The header keeps only what `git apply` needs for the content: a mode
/// change stays with the file, and a rename's lines apply to its new name,
/// so the rename stays as it is. A new or deleted file stays one only while
/// all of it is taken.
fn build_patch(
    header: &[u8],
    hunk: &[u8],
    action: HunkAction,
    picked: Option<&BTreeSet<usize>>,
) -> Result<Vec<u8>> {
    let lines: Vec<&[u8]> = hunk
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        .collect();
    let Some((at, body)) = lines.split_first() else {
        bail!("an empty hunk");
    };
    let (old_start, new_start, context) = hunk_numbers(at).context("a hunk without numbers")?;
    // Staging writes the new side, so an added line not picked is left out;
    // the reverse actions write the old side.
    let forward = action == HunkAction::Stage;
    let mut out: Vec<(u8, &[u8])> = Vec::new();
    let mut changed = 0;
    let mut previous_kept = false;
    for (ix, line) in body.iter().enumerate() {
        let (kind, text) = match line.split_first() {
            Some((&kind, text)) => (kind, text),
            None => (b' ', &line[..0]),
        };
        match kind {
            b'\\' => {
                if previous_kept {
                    out.push((kind, text));
                }
                continue;
            }
            b'+' | b'-' if !picked.is_none_or(|p| p.contains(&ix)) => {
                if (kind == b'+') == forward {
                    previous_kept = false;
                    continue;
                }
                out.push((b' ', text));
            }
            b'+' | b'-' => {
                changed += 1;
                out.push((kind, text));
            }
            _ => out.push((b' ', text)),
        }
        previous_kept = true;
    }
    if changed == 0 {
        bail!("No changed lines were picked.");
    }
    check_final_lines(&out)?;
    let old_count = out.iter().filter(|(k, _)| matches!(k, b' ' | b'-')).count();
    let new_count = out.iter().filter(|(k, _)| matches!(k, b' ' | b'+')).count();

    let header_lines: Vec<&[u8]> = header
        .split_inclusive(|&b| b == b'\n')
        .map(|line| line.strip_suffix(b"\n").unwrap_or(line))
        .collect();
    let find = |prefix: &[u8]| -> Option<&[u8]> {
        header_lines.iter().find_map(|l| l.strip_prefix(prefix))
    };
    let new_file = find(b"new file mode ").is_some();
    let deleted = find(b"deleted file mode ").is_some();
    let renamed = find(b"rename from ").is_some() || find(b"copy from ").is_some();
    let minus = find(b"--- ").context("a patch without its --- line")?;
    let plus = find(b"+++ ").context("a patch without its +++ line")?;

    let mut patch = Vec::new();
    let mut push = |parts: &[&[u8]]| {
        for part in parts {
            patch.extend_from_slice(part);
        }
        patch.push(b'\n');
    };
    if (new_file && old_count == 0) || (deleted && new_count == 0) {
        // Still all of a new or deleted file: its header as Git wrote it.
        for line in &header_lines {
            if line.starts_with(b"diff --git ")
                || line.starts_with(b"new file mode ")
                || line.starts_with(b"deleted file mode ")
                || line.starts_with(b"--- ")
                || line.starts_with(b"+++ ")
            {
                push(&[line]);
            }
        }
    } else if new_file || deleted || renamed {
        // Part of a new or deleted file, or a rename's lines: a change to
        // the one name that exists on both sides of what's written.
        let (a, b) = if deleted {
            (minus.to_vec(), swap_prefix(minus, b'a', b'b'))
        } else {
            (swap_prefix(plus, b'b', b'a'), plus.to_vec())
        };
        let bare = |name: &[u8]| name.strip_suffix(b"\t").unwrap_or(name).to_vec();
        push(&[b"diff --git ", &bare(&a), b" ", &bare(&b)]);
        push(&[b"--- ", &a]);
        push(&[b"+++ ", &b]);
    } else {
        for line in &header_lines {
            if line.starts_with(b"diff --git ")
                || line.starts_with(b"--- ")
                || line.starts_with(b"+++ ")
            {
                push(&[line]);
            }
        }
    }
    // The side Git matches keeps its numbers; the side written may have
    // lost all its lines, and then names the line before, as Git does.
    let start = |start: u32, count: usize, kept: bool| {
        if count == 0 && !kept {
            start.saturating_sub(1)
        } else {
            start
        }
    };
    let old = start(old_start, old_count, forward || old_count != 0);
    let new = start(new_start, new_count, !forward || new_count != 0);
    let numbers = format!("@@ -{old},{old_count} +{new},{new_count} @@");
    push(&[numbers.as_bytes(), context]);
    for (kind, text) in out {
        if kind == b'\\' {
            push(&[b"\\", text]);
        } else {
            push(&[&[kind], text]);
        }
    }
    Ok(patch)
}

/// `@@ -12,5 +14,7 @@ fn main()` gives 12, 14 and ` fn main()`.
fn hunk_numbers(line: &[u8]) -> Option<(u32, u32, &[u8])> {
    let rest = line.strip_prefix(b"@@ -")?;
    let end = rest.windows(3).position(|w| w == b" @@")?;
    let numbers = std::str::from_utf8(&rest[..end]).ok()?;
    let (old, new) = numbers.split_once(" +")?;
    let first = |part: &str| part.split(',').next()?.parse().ok();
    Some((first(old)?, first(new)?, &rest[end + 3..]))
}

/// `b/name` as `a/name`, quoted or not, keeping any tab Git put after it.
fn swap_prefix(name: &[u8], from: u8, to: u8) -> Vec<u8> {
    let mut name = name.to_vec();
    let at = usize::from(name.first() == Some(&b'"'));
    if name.get(at) == Some(&from) && name.get(at + 1) == Some(&b'/') {
        name[at] = to;
    }
    name
}

/// A line marked as having no newline must still end its side once the
/// lines not picked are taken out; otherwise there's no file it describes.
fn check_final_lines(out: &[(u8, &[u8])]) -> Result<()> {
    for (ix, &(kind, _)) in out.iter().enumerate() {
        if out.get(ix + 1).is_none_or(|(next, _)| *next != b'\\') {
            continue;
        }
        let later = out[ix + 2..]
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| *k != b'\\');
        let fine = match kind {
            b' ' => later.count() == 0,
            b'-' => later.into_iter().all(|k| k == b'+'),
            _ => later.into_iter().all(|k| k == b'-'),
        };
        if !fine {
            bail!(
                "These lines can't be taken on their own: a line beside them has no newline at \
                 the end of the file. Pick that line too, or take the whole hunk."
            );
        }
    }
    Ok(())
}

/// The names to unstage a staged file by: both names of a rename.
pub fn unstage_names(file: &FileDiff) -> impl Iterator<Item = PathBuf> + '_ {
    std::iter::once(file.path.clone()).chain(file.old_path.clone())
}

#[cfg(test)]
#[path = "scm_tests.rs"]
mod tests;
