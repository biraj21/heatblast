//! Everything Heatblast asks of Git, done by running the `git` command.
//!
//! Using the real command means the user's config, hooks and credential
//! helpers all keep working. Every function here blocks, so the UI calls them
//! from background tasks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context as _, Result, bail};

use crate::diff::FileStatus;

/// One entry of `git worktree list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// Short branch name, or `None` when HEAD is detached.
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
    pub is_bare: bool,
    pub locked: bool,
    pub prunable: bool,
}

impl WorktreeEntry {
    /// What to call this worktree in the UI.
    pub fn label(&self) -> String {
        match (&self.branch, &self.head) {
            (Some(branch), _) => branch.clone(),
            (None, Some(head)) => format!("detached {}", &head[..head.len().min(7)]),
            (None, None) => "detached".into(),
        }
    }
}

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        // Never wait for a password on a terminal we don't have.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Runs git and returns its standard output, or its error message.
pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    run_bytes(dir, args).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Like [`run`], but keeps the output as bytes: file names don't have to be
/// UTF-8, and `-z` output is split on NUL before decoding.
pub fn run_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = command(dir)
        .args(args)
        .output()
        .context("could not run git. Is it installed?")?;
    check(output, args)
}

/// Runs Git and hands each line of its output to `line` as it arrives, so a
/// huge output is never held in memory at once. Lines keep no `\n`.
pub fn stream_lines(dir: &Path, args: &[&str], mut line: impl FnMut(&[u8])) -> Result<()> {
    let mut child = command(dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run git. Is it installed?")?;
    // Read on another thread, so Git can't stall on a full error pipe.
    let mut stderr = child.stderr.take().context("no stderr for git")?;
    let errors = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr, &mut text);
        text
    });
    let stdout = child.stdout.take().context("no stdout for git")?;
    let mut reader = std::io::BufReader::with_capacity(1 << 16, stdout);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if std::io::BufRead::read_until(&mut reader, b'\n', &mut buffer)? == 0 {
            break;
        }
        if buffer.last() == Some(&b'\n') {
            buffer.pop();
        }
        line(&buffer);
    }
    let status = child.wait()?;
    let stderr = errors.join().unwrap_or_default();
    check(
        Output {
            status,
            stdout: Vec::new(),
            stderr,
        },
        args,
    )
    .map(drop)
}

/// Git's output if it succeeded, else its own error message.
fn check(output: Output, args: &[&str]) -> Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr.trim();
    // Some failures are answers ("no such branch"), so only at debug level.
    log::debug!("git {} failed: {message}", args.join(" "));
    if message.is_empty() {
        bail!("git {} failed", args.join(" "));
    }
    bail!("{message}");
}

/// A path from Git's `-z` output. Git writes names as the bytes on disk, so
/// on Unix they become an `OsString` unchanged; Windows names are UTF-8.
pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(OsString::from_vec(bytes.to_vec()))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(OsString::from(String::from_utf8_lossy(bytes).into_owned()))
    }
}

/// A path as the bytes Git expects on its standard input.
fn path_to_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        path.to_string_lossy().replace('\\', "/").into_bytes()
    }
}

fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|&b| b == 0).filter(|field| !field.is_empty())
}

/// Like [`run`], but a failure means "no" instead of an error.
fn succeeds(dir: &Path, args: &[&str]) -> bool {
    command(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let output = run_bytes(repo, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(parse_worktree_list(&output))
}

/// Parses `git worktree list --porcelain -z`: one NUL-terminated field per
/// line, with an empty field between worktrees. The first one is the main
/// worktree. Paths are taken as bytes, so unusual names survive.
pub fn parse_worktree_list(output: &[u8]) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<WorktreeEntry> = None;

    for field in output.split(|&b| b == 0) {
        if field.is_empty() {
            entries.extend(current.take());
            continue;
        }
        let (key, value) = match field.iter().position(|&b| b == b' ') {
            Some(space) => (&field[..space], &field[space + 1..]),
            None => (field, &[][..]),
        };
        if key == b"worktree" {
            entries.extend(current.take());
            current = Some(WorktreeEntry {
                path: path_from_bytes(value),
                branch: None,
                head: None,
                is_main: entries.is_empty(),
                is_bare: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        let value = String::from_utf8_lossy(value);
        match key {
            b"HEAD" => entry.head = Some(value.into_owned()),
            b"branch" => {
                entry.branch = Some(
                    value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(&value)
                        .to_string(),
                )
            }
            b"bare" => entry.is_bare = true,
            b"locked" => entry.locked = true,
            b"prunable" => entry.prunable = true,
            _ => {}
        }
    }
    entries.extend(current);
    entries
}

/// Finds the main worktree of the repository containing `path`, so that
/// picking any of a repo's worktrees adds the same project.
pub fn main_worktree(path: &Path) -> Result<PathBuf> {
    if !succeeds(path, &["rev-parse", "--git-dir"]) {
        bail!(
            "{} is not inside a Git repository",
            crate::paths::display(path)
        );
    }
    let worktrees = list_worktrees(path)?;
    // For a bare repository this is the repository itself, which holds no
    // files but lists the worktrees made from it.
    let main = worktrees.first().context("git listed no worktrees")?;
    Ok(main.path.clone())
}

/// The branch new worktrees start from and diffs compare against:
/// `origin`'s default branch if known, else a local main, master or trunk.
pub fn detect_base(repo: &Path) -> Option<String> {
    if let Ok(remote_head) = run(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    ) {
        let remote_head = remote_head.trim();
        if !remote_head.is_empty() {
            return Some(remote_head.to_string());
        }
    }
    ["main", "master", "trunk"]
        .into_iter()
        .find(|name| {
            succeeds(
                repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ],
            )
        })
        .map(String::from)
}

pub fn ref_exists(repo: &Path, name: &str) -> bool {
    succeeds(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{name}^{{commit}}"),
        ],
    )
}

pub fn has_head(dir: &Path) -> bool {
    succeeds(dir, &["rev-parse", "--verify", "--quiet", "HEAD"])
}

pub fn check_branch_name(repo: &Path, branch: &str) -> Result<()> {
    if branch.trim().is_empty() {
        bail!("enter a branch name");
    }
    if branch.starts_with('-') || !succeeds(repo, &["check-ref-format", "--branch", branch]) {
        bail!("\"{branch}\" isn't a valid branch name");
    }
    Ok(())
}

/// The folder new worktrees go in: `~/heatblast/workspaces`, with a folder
/// per project.
pub fn worktrees_home() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("heatblast")
        .join("workspaces")
}

/// Where a new worktree goes: `<home>/<repo>/<branch>`, outside every
/// repository, so it never shows up inside one. A folder that's taken gets
/// a number: `feat-2`.
pub fn default_worktree_path(home: &Path, repo: &Path, branch: &str) -> PathBuf {
    let name = repo
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".into());
    let slug: String = branch
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let base = home.join(name).join(slug);
    let mut path = base.clone();
    let mut n = 2;
    while path.exists() {
        path = base.with_file_name(format!(
            "{}-{n}",
            base.file_name().unwrap_or_default().to_string_lossy()
        ));
        n += 1;
    }
    path
}

/// Creates a worktree at `path`. An existing branch (local, or on a remote)
/// is checked out; otherwise a new branch starts from `base`.
/// A branch a new worktree can start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    /// As Git shortens it: `main`, or `origin/main` for a remote one.
    pub name: String,
    pub remote: bool,
}

/// Local branches, then remote ones, each most recently committed first.
/// Remotes' `HEAD` pointers are left out; they only name another branch.
pub fn branches(repo: &Path) -> Result<Vec<Branch>> {
    let output = run(
        repo,
        &[
            "for-each-ref",
            // The last key sorts first: newest commit, then name.
            "--sort=refname",
            "--sort=-committerdate",
            "--format=%(refname)%00%(refname:short)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let mut branches: Vec<Branch> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let (full, short, symref) = (fields.next()?, fields.next()?, fields.next()?);
            symref.is_empty().then(|| Branch {
                name: short.to_string(),
                remote: full.starts_with("refs/remotes/"),
            })
        })
        .collect();
    branches.sort_by_key(|b| b.remote);
    Ok(branches)
}

/// Adds a worktree for `branch`. An existing branch, local or on `origin`,
/// is checked out as it is. A new one starts at `start`, or at `HEAD` when
/// there's none; a `start` that doesn't exist is an error, never a silent
/// fallback, so a typo can't put the work on the wrong commit.
pub fn add_worktree(repo: &Path, path: &Path, branch: &str, start: Option<&str>) -> Result<()> {
    check_branch_name(repo, branch)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", crate::paths::display(parent)))?;
    }
    let path_arg = path.to_string_lossy();
    let local = ref_exists(repo, &format!("refs/heads/{branch}"));
    let remote = ref_exists(repo, &format!("refs/remotes/origin/{branch}"));
    if local || remote {
        // For a remote-only branch, git creates a local branch tracking it.
        run(repo, &["worktree", "add", &path_arg, branch])?;
    } else {
        let start = match start {
            Some(start) if ref_exists(repo, start) => start,
            Some(start) => bail!("there's no branch or commit called \"{start}\""),
            None => "HEAD",
        };
        // --no-track: a new branch shouldn't push to its starting branch.
        run(
            repo,
            &[
                "worktree",
                "add",
                "--no-track",
                "-b",
                branch,
                &path_arg,
                start,
            ],
        )?;
    }
    Ok(())
}

/// Git's own spelling of a worktree's path. Paths can name the same folder
/// differently (`/var` and `/private/var` on macOS, `C:/` and `C:\` on
/// Windows), and Heatblast compares paths to identify worktrees, so it
/// always uses the one from `git worktree list`.
pub fn listed_path(repo: &Path, path: &Path) -> PathBuf {
    let wanted = path.canonicalize().ok();
    list_worktrees(repo)
        .ok()
        .and_then(|list| {
            list.into_iter()
                .map(|w| w.path)
                .find(|p| wanted.is_some() && p.canonicalize().ok() == wanted)
        })
        .unwrap_or_else(|| path.to_path_buf())
}

pub fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let path_arg = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path_arg);
    run(repo, &args)?;
    Ok(())
}

/// Pushes the worktree's branch to a same-named branch on `origin`.
pub fn push(worktree: &Path) -> Result<String> {
    let output = command(worktree)
        .args(["push", "--set-upstream", "origin", "HEAD"])
        .output()
        .context("could not run git")?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stderr)
    } else if stderr.is_empty() {
        bail!("git push failed")
    } else {
        bail!("{stderr}")
    }
}

/// The repository's shared `.git` folder, which all worktrees use.
pub fn common_dir(repo: &Path) -> Result<PathBuf> {
    let output = run(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(output.trim()))
}

/// What a worktree's changes are compared against: where its branch split
/// from `base`, or HEAD if there is no base or no shared history.
pub fn compare_point(worktree: &Path, base: Option<&str>) -> Option<String> {
    // Usually this is one command: `merge-base` only fails without a HEAD,
    // without the base, or without shared history.
    if let Some(base) = base
        && let Ok(merge_base) = run(worktree, &["merge-base", "HEAD", base])
    {
        let merge_base = merge_base.trim();
        if !merge_base.is_empty() {
            return Some(merge_base.to_string());
        }
    }
    has_head(worktree).then(|| "HEAD".into())
}

/// The commit `rev` names, if it names one.
pub fn resolve(repo: &Path, rev: &str) -> Option<String> {
    run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .ok()
    .map(|out| out.trim().to_string())
    .filter(|oid| !oid.is_empty())
}

/// Every file that differs from the compare point, committed or not, plus
/// new files Git doesn't ignore: the same set the Changes view shows.
pub fn changed_files(worktree: &Path, base: Option<&str>) -> Result<BTreeMap<PathBuf, FileStatus>> {
    let mut args = vec![
        "diff",
        "--name-status",
        "-z",
        "--find-renames",
        "--no-ext-diff",
    ];
    let point = compare_point(worktree, base);
    match &point {
        Some(point) => args.push(point),
        // No commits yet: what's staged.
        None => args.extend(["--cached", EMPTY_TREE]),
    }
    let mut files = parse_name_status(&run_bytes(worktree, &args)?);
    for path in untracked_files(worktree)? {
        files.insert(path, FileStatus::Untracked);
    }
    Ok(files)
}

/// Parses `git diff --name-status -z`: a status field, then one path, or two
/// for a rename or copy (old, then new).
pub fn parse_name_status(output: &[u8]) -> BTreeMap<PathBuf, FileStatus> {
    let mut files = BTreeMap::new();
    let mut fields = nul_fields(output);
    while let Some(status) = fields.next() {
        let code = status.first().copied();
        // Renames and copies name the old path first, then the new one.
        if matches!(code, Some(b'R' | b'C')) {
            fields.next();
        }
        let status = match code {
            Some(b'A') => FileStatus::Added,
            Some(b'D') => FileStatus::Deleted,
            Some(b'R') => FileStatus::Renamed,
            // A copy leaves the original alone; what's new is the copy.
            Some(b'C') => FileStatus::Added,
            _ => FileStatus::Modified,
        };
        if let Some(path) = fields.next() {
            files.insert(path_from_bytes(path), status);
        }
    }
    files
}

pub fn untracked_files(worktree: &Path) -> Result<Vec<PathBuf>> {
    let output = run_bytes(
        worktree,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    Ok(nul_fields(&output)
        // A trailing slash marks a nested repository, not a file.
        .filter(|f| !f.ends_with(b"/"))
        .map(path_from_bytes)
        .collect())
}

/// Which of `paths` (relative to `worktree`) Git ignores, by the same rules
/// as everywhere else in Git: nested `.gitignore` files, `info/exclude` and
/// the global excludes file. A tracked file is never ignored, and neither is
/// a folder with tracked files in it.
///
/// Matching the rules alone (`--no-index`) is about fifteen times faster than
/// letting `check-ignore` look up every path in the index, so tracked files
/// are found afterwards with one `ls-files` over just the matches.
pub fn ignored(worktree: &Path, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    let matched = matching_ignore_rules(worktree, paths)?;
    if matched.is_empty() {
        return Ok(matched);
    }
    // Only the outermost matches need asking about: what's tracked inside
    // `node_modules` covers everything below it.
    let mut outermost: Vec<&PathBuf> = matched
        .iter()
        .filter(|p| !p.ancestors().skip(1).any(|a| matched.contains(a)))
        .collect();
    outermost.sort();
    let mut tracked = Vec::new();
    for chunk in outermost.chunks(500) {
        let mut cmd = command(worktree);
        // Paths are names, not patterns: `[` or `*` in one means itself.
        cmd.args(["--literal-pathspecs", "ls-files", "-z", "--cached", "--"]);
        cmd.args(chunk);
        let output = cmd
            .output()
            .context("could not run git. Is it installed?")?;
        tracked.extend(nul_fields(&check(output, &["ls-files"])?).map(path_from_bytes));
    }
    Ok(matched
        .into_iter()
        .filter(|p| !tracked.iter().any(|t| t.starts_with(p)))
        .collect())
}

/// The paths an ignore rule matches, tracked or not.
fn matching_ignore_rules(worktree: &Path, paths: &[PathBuf]) -> Result<HashSet<PathBuf>> {
    if paths.is_empty() {
        return Ok(HashSet::new());
    }
    let args = ["check-ignore", "--no-index", "--stdin", "-z"];
    let mut input = Vec::new();
    for path in paths {
        input.extend(path_to_bytes(path));
        input.push(0);
    }
    let output = output_with_input(worktree, &args, input)?;
    // Exit code 1 means "nothing is ignored", which isn't a failure.
    if output.status.code() == Some(1) {
        return Ok(HashSet::new());
    }
    let stdout = check(output, &args)?;
    Ok(nul_fields(&stdout).map(path_from_bytes).collect())
}

/// Runs Git with `input` on its standard input.
fn output_with_input(dir: &Path, args: &[&str], input: Vec<u8>) -> Result<Output> {
    let mut child = command(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("could not run git. Is it installed?")?;
    // Written from another thread, so a full output pipe can't deadlock us.
    let mut stdin = child.stdin.take().context("no stdin for git")?;
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let output = child.wait_with_output()?;
    let _ = writer.join();
    Ok(output)
}

/// The contents of the blobs no bigger than `max` bytes, by id, with one
/// `cat-file` asking their sizes and one reading them, however many there
/// are. Others are left out.
pub fn read_blobs(repo: &Path, ids: &[String], max: u64) -> Result<HashMap<String, Vec<u8>>> {
    let mut blobs = HashMap::new();
    if ids.is_empty() {
        return Ok(blobs);
    }
    let lines = |ids: &[&str]| {
        ids.iter()
            .flat_map(|id| [id.as_bytes(), b"\n"])
            .flatten()
            .copied()
            .collect()
    };
    let all: Vec<&str> = ids.iter().map(String::as_str).collect();
    let args = [
        "cat-file",
        "--batch-check=%(objectname) %(objecttype) %(objectsize)",
    ];
    let sizes = check(output_with_input(repo, &args, lines(&all))?, &args)?;
    let small: Vec<&str> = String::from_utf8_lossy(&sizes)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (id, kind, size) = (parts.next()?, parts.next()?, parts.next()?);
            let size: u64 = size.parse().ok()?;
            (kind == "blob" && size <= max).then_some(id)
        })
        .filter_map(|id| all.iter().find(|wanted| **wanted == id).copied())
        .collect();
    if small.is_empty() {
        return Ok(blobs);
    }
    let args = ["cat-file", "--batch"];
    let output = check(output_with_input(repo, &args, lines(&small))?, &args)?;
    // Each is `<id> blob <size>\n`, the contents, and `\n`.
    let mut rest = &output[..];
    while let Some(end) = rest.iter().position(|&b| b == b'\n') {
        let header = String::from_utf8_lossy(&rest[..end]).into_owned();
        rest = &rest[end + 1..];
        let mut parts = header.split(' ');
        let (Some(id), Some(_), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            break;
        };
        let Ok(size) = size.parse::<usize>() else {
            break;
        };
        if rest.len() < size {
            break;
        }
        blobs.insert(id.to_string(), rest[..size].to_vec());
        rest = rest.get(size + 1..).unwrap_or_default();
    }
    Ok(blobs)
}

/// The oldest Git that works: `worktree list --porcelain -z` is from 2.36.
pub const MIN_VERSION: (u32, u32) = (2, 36);

/// Checks that Git can be run and is new enough, with a message to show if
/// not.
pub fn check_version() -> Result<(), String> {
    let output = std::process::Command::new("git")
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            format!("Heatblast needs Git, and couldn't run it ({error}). Install Git and restart.")
        })?;
    let text = String::from_utf8_lossy(&output.stdout);
    match parse_version(&text) {
        Some(version) if version >= MIN_VERSION => Ok(()),
        Some((major, minor)) => Err(format!(
            "Heatblast needs Git {}.{} or later, and this is Git {major}.{minor}. Update Git \
             and restart.",
            MIN_VERSION.0, MIN_VERSION.1
        )),
        // Such as Apple's stand-in when the developer tools aren't installed.
        None => Err(format!(
            "Heatblast needs Git, and `git --version` said: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
    }
}

/// `git version 2.39.3 (Apple Git-146)` gives (2, 39).
fn parse_version(text: &str) -> Option<(u32, u32)> {
    let version = text.trim().strip_prefix("git version ")?;
    let mut parts = version.split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// Git's hash for a tree with nothing in it.
pub const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// A repository with one commit on `main`, inside a temporary folder.
    /// Where a test's new worktree goes: beside its repository, in the
    /// test's own temporary folder, never in the real `~/heatblast/workspaces`.
    pub fn worktree_path(repo: &Path, branch: &str) -> PathBuf {
        default_worktree_path(&repo.with_file_name("worktrees"), repo, branch)
    }

    pub fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("app");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "first"]);
        (dir, repo)
    }

    #[test]
    fn parses_worktree_list() {
        let output = "worktree /src/app\0HEAD aaaa\0branch refs/heads/main\0\0\
                      worktree /src/app.worktrees/feat\0HEAD bbbbbbbbbb\0detached\0locked\0\0";
        let entries = parse_worktree_list(output.as_bytes());
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_main);
        assert_eq!(entries[0].branch.as_deref(), Some("main"));
        assert!(!entries[1].is_main);
        assert_eq!(entries[1].branch, None);
        assert!(entries[1].locked);
        assert_eq!(entries[1].label(), "detached bbbbbbb");
    }

    #[test]
    fn new_worktrees_go_in_heatblast_workspaces() {
        let home = worktrees_home();
        assert!(home.ends_with("heatblast/workspaces"), "{home:?}");
        let path = default_worktree_path(&home, Path::new("/src/app"), "feat/login");
        assert_eq!(path, home.join("app").join("feat-login"));
    }

    #[test]
    fn creates_lists_and_removes_worktrees() {
        let (_dir, repo) = repo();
        assert_eq!(detect_base(&repo).as_deref(), Some("main"));

        let path = worktree_path(&repo, "feat/login");
        assert!(path.ends_with("worktrees/app/feat-login"));
        add_worktree(&repo, &path, "feat/login", Some("main")).unwrap();

        // Any worktree leads back to the same project.
        assert_eq!(main_worktree(&path).unwrap(), repo);

        let worktrees = list_worktrees(&repo).unwrap();
        assert_eq!(worktrees.len(), 2);
        assert_eq!(worktrees[1].branch.as_deref(), Some("feat/login"));
        assert_eq!(
            worktrees[1].path.canonicalize().unwrap(),
            path.canonicalize().unwrap()
        );

        // An existing branch is checked out, not recreated.
        remove_worktree(&repo, &path, false).unwrap();
        add_worktree(&repo, &path, "feat/login", Some("main")).unwrap();

        std::fs::write(path.join("new.txt"), "x").unwrap();
        assert_eq!(changed_files(&path, Some("main")).unwrap().len(), 1);
        assert!(
            remove_worktree(&repo, &path, false).is_err(),
            "untracked file should block"
        );
        remove_worktree(&repo, &path, true).unwrap();
        assert_eq!(list_worktrees(&repo).unwrap().len(), 1);
    }

    #[test]
    fn starts_new_branches_where_asked() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "dev"]);
        std::fs::write(repo.join("dev.txt"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "dev"]);
        git(&repo, &["switch", "-q", "main"]);
        let head = |dir: &Path| run(dir, &["rev-parse", "HEAD"]).unwrap();

        let from_dev = worktree_path(&repo, "feat/a");
        add_worktree(&repo, &from_dev, "feat/a", Some("dev")).unwrap();
        assert_eq!(head(&from_dev), run(&repo, &["rev-parse", "dev"]).unwrap());

        // A typo is refused, and nothing is created.
        let typo = worktree_path(&repo, "feat/b");
        let error = add_worktree(&repo, &typo, "feat/b", Some("deev")).unwrap_err();
        assert!(format!("{error:#}").contains("deev"), "{error:#}");
        assert!(!ref_exists(&repo, "refs/heads/feat/b"));
        assert_eq!(list_worktrees(&repo).unwrap().len(), 2);
    }

    #[test]
    fn lists_branches_local_first_without_remote_heads() {
        let (dir, repo) = repo();
        git(&repo, &["branch", "dev"]);
        // A clone gives remote branches and `origin/HEAD`.
        let clone = dir.path().canonicalize().unwrap().join("clone");
        git(
            dir.path(),
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        git(&clone, &["branch", "local-only"]);

        let names: Vec<_> = branches(&clone)
            .unwrap()
            .into_iter()
            .map(|b| (b.name, b.remote))
            .collect();
        assert_eq!(
            names,
            [
                ("local-only".to_string(), false),
                ("main".to_string(), false),
                ("origin/dev".to_string(), true),
                ("origin/main".to_string(), true),
            ]
        );
    }

    #[test]
    fn ignored_matches_git_but_never_hides_tracked_files() {
        let (_dir, repo) = repo();
        std::fs::write(repo.join(".gitignore"), "target/\n*.log\n").unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/.gitignore"), "local/\n").unwrap();
        std::fs::create_dir_all(repo.join("target/debug")).unwrap();
        std::fs::create_dir_all(repo.join("sub/local")).unwrap();
        std::fs::create_dir_all(repo.join("vendor")).unwrap();
        // Ignored by a pattern, but tracked anyway.
        std::fs::write(repo.join("kept.log"), "x").unwrap();
        git(&repo, &["add", "-f", "kept.log"]);
        git(&repo, &["add", ".gitignore", "sub/.gitignore"]);
        git(&repo, &["commit", "-qm", "ignores"]);
        let exclude = common_dir(&repo).unwrap().join("info/exclude");
        std::fs::write(&exclude, "vendor/\n").unwrap();

        let ask: Vec<PathBuf> = [
            "target",
            "target/debug/app",
            "sub/local",
            "sub/local/x",
            "vendor",
            "new.log",
            "kept.log",
            "src/main.rs",
            "a [weird] *name*.log",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let ignored = ignored(&repo, &ask).unwrap();
        let mut ignored: Vec<_> = ignored
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        ignored.sort();
        assert_eq!(
            ignored,
            [
                "a [weird] *name*.log",
                "new.log",
                "sub/local",
                "sub/local/x",
                "target",
                "target/debug/app",
                "vendor"
            ]
        );
    }

    #[test]
    fn reads_git_versions() {
        assert_eq!(
            parse_version("git version 2.39.3 (Apple Git-146)\n"),
            Some((2, 39))
        );
        assert_eq!(parse_version("git version 2.47.1.windows.2"), Some((2, 47)));
        assert_eq!(parse_version("git version 3.0.0"), Some((3, 0)));
        assert_eq!(parse_version("bash: git: command not found"), None);
        assert!(parse_version("git version 2.35.1").unwrap() < MIN_VERSION);
        // The Git these tests run with is new enough.
        assert_eq!(check_version(), Ok(()));
    }

    #[test]
    fn rejects_bad_branch_names() {
        let (_dir, repo) = repo();
        assert!(check_branch_name(&repo, "").is_err());
        assert!(check_branch_name(&repo, "has space").is_err());
        assert!(check_branch_name(&repo, "-x").is_err());
        assert!(check_branch_name(&repo, "fix/auth").is_ok());
    }

    #[test]
    fn counts_committed_and_uncommitted_changes_since_base() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        std::fs::write(path.join("a.txt"), "a").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "a"]);
        std::fs::write(path.join("README.md"), "changed\n").unwrap();
        // One committed, one uncommitted.
        assert_eq!(changed_files(&path, Some("main")).unwrap().len(), 2);
    }
}
