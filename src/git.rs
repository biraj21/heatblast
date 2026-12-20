//! Everything Heatblast asks of Git, done by running the `git` command.
//!
//! Using the real command means the user's config, hooks and credential
//! helpers all keep working. Every function here blocks, so the UI calls them
//! from background tasks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use crate::diff::FileStatus;
use crate::text;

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

/// Variables that choose a repository, or part of one, for Git: the list
/// `git rev-parse --local-env-vars` prints, which Git itself clears when it
/// moves into another repository. Inherited from whatever started Heatblast
/// (a shell inside a Git hook, say), they would send every command to that
/// repository whatever `-C` says.
const REPOSITORY_VARIABLES: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// The variables a program started for a worktree must not inherit, for
/// the terminal's shells as well as Heatblast's own Git.
pub fn repository_variables() -> &'static [&'static str] {
    REPOSITORY_VARIABLES
}

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for name in REPOSITORY_VARIABLES {
        cmd.env_remove(name);
    }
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

/// How long Heatblast's own Git may run before it's stopped. Reading a big
/// repository from a cold disk takes seconds; minutes means it's stuck, on
/// a network share that went away or a filesystem that stopped answering.
/// The refresh queue only runs a few jobs at once, so a Git left waiting
/// forever would stop every refresh behind it.
pub const TIMEOUT: Duration = Duration::from_secs(120);

/// Pushing talks to a server, and a big upload is slow, so it gets longer.
/// Past this the connection is taken to be hung.
const PUSH_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// The child and all its I/O share one deadline. A helper can keep a pipe
/// open after Git exits, and Git can close its own pipes before exiting.
struct Guarded {
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<WindowsJob>,
    deadline: Instant,
}

impl Guarded {
    fn spawn(cmd: &mut Command, timeout: Duration) -> Result<(Self, Pipes)> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().context("could not run git. Is it installed?")?;
        #[cfg(windows)]
        let job = WindowsJob::assign(&child);
        let pipes = Pipes {
            stdin: child.stdin.take(),
            stdout: child.stdout.take(),
            stderr: child.stderr.take(),
        };
        Ok((
            Self {
                child: Some(child),
                #[cfg(windows)]
                job,
                deadline: Instant::now() + timeout,
            },
            pipes,
        ))
    }

    fn receive<T>(&self, receiver: &mpsc::Receiver<T>) -> io::Result<T> {
        receive(receiver, self.deadline)
    }

    fn wait(mut self) -> Result<ExitStatus> {
        let child = self.child.as_mut().expect("the child is still owned");
        loop {
            if let Some(status) = child.try_wait()? {
                self.child.take();
                return Ok(status);
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out().into());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }
}

/// How long a Git that's being stopped gets to finish on its own after
/// SIGTERM, which lets it remove its `index.lock`, before SIGKILL.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);

impl Drop for Guarded {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            {
                let group = child.id() as libc::pid_t;
                // The child has not been reaped and leads its own group, so
                // the group's id can't have been reused. SIGTERM first: Git
                // removes its lock files on it, and SIGKILL would leave
                // `index.lock` behind, blocking every Git after it.
                unsafe {
                    libc::killpg(group, libc::SIGTERM);
                }
                std::thread::spawn(move || {
                    let deadline = Instant::now() + STOP_GRACE;
                    while Instant::now() < deadline && !exited(group) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    // Still unreaped, so the id is still this group's: stop
                    // whatever is left, helpers included.
                    unsafe {
                        libc::killpg(group, libc::SIGKILL);
                    }
                    let _ = child.wait();
                });
            }
            #[cfg(windows)]
            {
                if let Some(job) = &self.job {
                    job.stop();
                }
                let _ = child.kill();
                // Reap even if the OS is still unwinding the process's I/O.
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
        }
    }
}

/// Whether the child `pid` has exited, without reaping it, so its id stays
/// reserved until it's waited for.
#[cfg(unix)]
fn exited(pid: libc::pid_t) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // WNOWAIT leaves the child waitable; WNOHANG returns at once.
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // With WNOHANG, a child still running leaves si_pid zero.
    result != 0 || unsafe { info.si_pid() } != 0
}

#[cfg(windows)]
struct WindowsJob {
    handle: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl WindowsJob {
    fn assign(child: &Child) -> Option<Self> {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::*;
        // Own the job before assigning the child so the handle closes on failure.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return None;
        }
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        if unsafe { AssignProcessToJobObject(raw, child.as_raw_handle()) } == 0 {
            return None;
        }
        Some(Self { handle: job })
    }

    fn stop(&self) {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // The owned job handle remains valid throughout the call.
        unsafe { TerminateJobObject(self.handle.as_raw_handle(), 1) };
    }
}

struct Pipes {
    stdin: Option<std::process::ChildStdin>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
}

fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "git exceeded its deadline and was stopped",
    )
}

fn receive<T>(receiver: &mpsc::Receiver<T>, deadline: Instant) -> io::Result<T> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(timed_out());
    }
    receiver
        .recv_timeout(remaining)
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => timed_out(),
            mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::UnexpectedEof.into(),
        })
}

fn read_on_thread(pipe: impl io::Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    read_bounded(pipe, u64::MAX)
}

fn read_bounded(
    mut pipe: impl io::Read + Send + 'static,
    limit: u64,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe
            .by_ref()
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .and_then(|_| {
                if bytes.len() as u64 > limit {
                    Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "output too large for this operation",
                    ))
                } else {
                    Ok(bytes)
                }
            });
        let _ = send.send(result);
    });
    receive
}

fn write_on_thread(mut pipe: std::process::ChildStdin, input: Vec<u8>) -> mpsc::Receiver<()> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = pipe.write_all(&input);
        let _ = send.send(());
    });
    receive
}

struct TimedReader {
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    current: io::Cursor<Vec<u8>>,
    deadline: Instant,
    eof: bool,
}

impl TimedReader {
    fn new(mut pipe: impl io::Read + Send + 'static, deadline: Instant) -> Self {
        let (send, chunks) = mpsc::sync_channel(2);
        std::thread::spawn(move || {
            let mut buffer = vec![0; 1 << 16];
            loop {
                match pipe.read(&mut buffer) {
                    Ok(0) => {
                        let _ = send.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(n) if send.send(Ok(buffer[..n].to_vec())).is_ok() => {}
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        let _ = send.send(Err(error));
                        break;
                    }
                }
            }
        });
        Self {
            chunks,
            current: io::Cursor::default(),
            deadline,
            eof: false,
        }
    }
}

impl io::Read for TimedReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.current.read(out)?;
        if n != 0 || out.is_empty() || self.eof {
            return Ok(n);
        }
        let chunk = receive(&self.chunks, self.deadline)??;
        self.eof = chunk.is_empty();
        self.current = io::Cursor::new(chunk);
        self.current.read(out)
    }
}

pub(crate) fn execute(
    cmd: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Output> {
    execute_bounded(cmd, input, timeout, u64::MAX)
}

/// The same deadline covers the child and both pipes, even when a
/// descendant inherits a pipe and outlives its parent.
pub(crate) fn execute_bounded(
    cmd: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    limit: u64,
) -> Result<Output> {
    cmd.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let (process, pipes) = Guarded::spawn(cmd, timeout)?;
    let writer = pipes
        .stdin
        .zip(input)
        .map(|(stdin, input)| write_on_thread(stdin, input));
    let stdout = read_bounded(pipes.stdout.context("no stdout for git")?, limit);
    let stderr = read_bounded(pipes.stderr.context("no stderr for git")?, limit);
    let stdout = process.receive(&stdout)??;
    let stderr = process.receive(&stderr)??;
    if let Some(writer) = writer {
        process.receive(&writer)?;
    }
    let status = process.wait()?;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Runs git and returns its standard output, or its error message.
pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    run_bytes(dir, args).map(|out| String::from_utf8_lossy(&out).into_owned())
}

/// Like [`run`], but keeps the output as bytes: file names don't have to be
/// UTF-8, and `-z` output is split on NUL before decoding.
pub fn run_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = execute(command(dir).args(args), None, TIMEOUT)?;
    check(output, args)
}

/// Runs a Git command and hands each line of its output to `line` as it
/// arrives, so a huge output is never held in memory at once. Lines keep no
/// `\n`, and one longer than `max_line` bytes is cut there (the rest is
/// skipped), with `true` passed to say so. With `hash`, each line also
/// comes with the [`text::fnv1a`] of all of it, cut or not, so what was cut
/// can still be told apart; otherwise that's 0. `args` are what an error
/// names.
pub fn stream_command(
    cmd: &mut Command,
    args: &[&str],
    max_line: usize,
    hash: bool,
    line: &mut dyn FnMut(&[u8], bool, u64),
) -> Result<()> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let (process, pipes) = Guarded::spawn(cmd, TIMEOUT)?;
    let errors = read_on_thread(pipes.stderr.context("no stderr for git")?);
    let stdout = pipes.stdout.context("no stdout for git")?;
    let mut reader =
        io::BufReader::with_capacity(1 << 16, TimedReader::new(stdout, process.deadline));
    let mut buffer = Vec::new();
    let mut cut = false;
    let mut sum = text::FNV_START;
    loop {
        let available = std::io::BufRead::fill_buf(&mut reader)?;
        if available.is_empty() {
            if !buffer.is_empty() || cut {
                line(&buffer, cut, if hash { sum } else { 0 });
            }
            break;
        }
        let (piece, used, ends) = match available.iter().position(|&b| b == b'\n') {
            Some(end) => (&available[..end], end + 1, true),
            None => (available, available.len(), false),
        };
        let room = max_line.saturating_sub(buffer.len());
        buffer.extend_from_slice(&piece[..piece.len().min(room)]);
        cut |= piece.len() > room;
        if hash {
            sum = text::fnv1a(sum, piece);
        }
        std::io::BufRead::consume(&mut reader, used);
        if ends {
            line(&buffer, cut, if hash { sum } else { 0 });
            buffer.clear();
            cut = false;
            sum = text::FNV_START;
        }
    }
    let stderr = process.receive(&errors)??;
    let status = process.wait()?;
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
pub(crate) fn check(output: Output, args: &[&str]) -> Result<Vec<u8>> {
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
pub(crate) fn path_to_bytes(path: &Path) -> Vec<u8> {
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

pub(crate) fn nul_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|&b| b == 0).filter(|field| !field.is_empty())
}

/// Like [`run`], but a failure means "no" instead of an error.
fn succeeds(dir: &Path, args: &[&str]) -> bool {
    execute(command(dir).args(args), None, TIMEOUT).is_ok_and(|out| out.status.success())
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
            b"HEAD" if !value.bytes().all(|byte| byte == b'0') => {
                entry.head = Some(value.into_owned())
            }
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
/// `origin`'s default branch if known, else a local main, master or trunk,
/// else one of those on `origin`. A remembered default that no longer
/// exists (`origin/HEAD` still naming `master` after the remote renamed it
/// and a fetch pruned it) is passed over, not used.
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
        if !remote_head.is_empty() && ref_exists(repo, remote_head) {
            return Some(remote_head.to_string());
        }
    }
    let names = ["main", "master", "trunk"];
    let local = names
        .into_iter()
        .find(|name| ref_exists(repo, &format!("refs/heads/{name}")))
        .map(String::from);
    local.or_else(|| {
        names
            .into_iter()
            .find(|name| ref_exists(repo, &format!("refs/remotes/origin/{name}")))
            .map(|name| format!("origin/{name}"))
    })
}

/// What one worktree's changes are compared with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorktreeBase {
    /// The ref, `refs/heads/release/2.0`, or the project's base as set.
    pub base: Option<String>,
    /// The commit it points at, to notice it moving.
    pub commit: Option<String>,
    /// Why it isn't the branch it was made from, when that's known but gone.
    pub note: Option<String>,
}

/// Limit path arguments by bytes as well as count, including on Windows.
pub(crate) fn argument_batches<T: AsRef<std::ffi::OsStr>>(
    args: &[T],
) -> impl Iterator<Item = &[T]> {
    let mut rest = args;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut bytes = 0;
        let mut n = 0;
        for arg in rest.iter().take(500) {
            bytes += arg.as_ref().len() + 3;
            if n > 0 && bytes > 12 * 1024 {
                break;
            }
            n += 1;
        }
        let (batch, remaining) = rest.split_at(n);
        rest = remaining;
        Some(batch)
    })
}

/// For reftable repositories the table manifest changes even when a
/// branch was recreated at the same commit. Cache only with that key.
#[derive(Default)]
pub struct Reflogs {
    manifest: Option<Vec<u8>>,
    sources: HashMap<String, Option<String>>,
}

impl Reflogs {
    fn refresh(&mut self, repo: &Path, branches: &[String], manifest: Option<Vec<u8>>) {
        if manifest.is_none() || self.manifest != manifest {
            self.sources.clear();
            self.manifest = manifest;
        }
        let missing: Vec<_> = branches
            .iter()
            .filter(|b| !self.sources.contains_key(*b))
            .map(|b| format!("refs/heads/{b}"))
            .collect();
        for batch in argument_batches(&missing) {
            let mut cmd = command(repo);
            let args = ["reflog", "show", "--format=%gD%x00%gs"];
            cmd.args(args).args(batch).arg("--");
            let mut oldest: HashMap<String, (u64, Option<String>)> = HashMap::new();
            // Each log's oldest entry has the highest `@{n}`, wherever Git
            // prints it.
            let result = stream_command(&mut cmd, &args, 65536, false, &mut |line, cut, _| {
                let Some(tab) = line.iter().position(|&b| b == 0) else {
                    return;
                };
                let Ok(name) = std::str::from_utf8(&line[..tab]) else {
                    return;
                };
                let Some((full, selector)) = name.rsplit_once("@{") else {
                    return;
                };
                // A selector that isn't a number, which only `--date` gives,
                // counts as older than all before it: the last one wins.
                let n = selector
                    .strip_suffix('}')
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(u64::MAX);
                if oldest.get(full).is_some_and(|(seen, _)| *seen > n) {
                    return;
                }
                let source = if cut {
                    None
                } else {
                    std::str::from_utf8(&line[tab + 1..])
                        .ok()
                        .and_then(creation_source)
                };
                oldest.insert(full.to_string(), (n, source));
            });
            if result.is_ok() {
                for full in batch {
                    self.sources.insert(
                        short_ref(full).to_string(),
                        oldest.remove(full).and_then(|(_, source)| source),
                    );
                }
            }
        }
    }
}

/// Which branch each worktree is compared with: the one it was made from.
///
/// 1. What Heatblast recorded when it made the worktree ([`BASE_KEY`]).
/// 2. Otherwise, Git's reflog for the branch, "Created from X", when X is
///    a branch that still exists. Read the first record directly when
///    possible so a recreated branch never inherits the previous base.
/// 3. Otherwise the project's base. A recorded branch that has since been
///    deleted falls back to it too, with a note saying so.
///
/// Fall back to Git for non-file reflogs.
pub fn worktree_bases(
    repo: &Path,
    worktrees: &[WorktreeEntry],
    project_base: Option<&str>,
    common: Option<&Path>,
    reflogs: &mut Reflogs,
) -> HashMap<PathBuf, WorktreeBase> {
    let refs = ref_commits(repo);
    let recorded = recorded_bases(repo);
    let tables = common.map(|dir| dir.join("reftable/tables.list"));
    let use_git = tables
        .as_ref()
        .is_none_or(|path| path.try_exists().unwrap_or(true));
    if use_git {
        let branches: Vec<_> = worktrees
            .iter()
            .filter_map(|w| w.branch.as_ref())
            .filter(|b| !recorded.contains_key(*b) && refs.contains_key(&format!("refs/heads/{b}")))
            .cloned()
            .collect();
        reflogs.refresh(
            repo,
            &branches,
            tables.and_then(|path| std::fs::read(path).ok()),
        );
    } else {
        *reflogs = Reflogs::default();
    }
    // The project's base, as a ref with its commit, if it is one.
    let as_ref = |name: &str| -> Option<String> {
        if refs.contains_key(name) {
            return Some(name.to_string());
        }
        ["refs/heads/", "refs/remotes/"]
            .iter()
            .map(|prefix| format!("{prefix}{name}"))
            .find(|full| refs.contains_key(full))
    };
    let fallback = |note: Option<String>| WorktreeBase {
        base: project_base.map(str::to_string),
        commit: project_base.and_then(|base| {
            as_ref(base)
                .and_then(|full| refs.get(&full).cloned())
                .or_else(|| resolve(repo, base))
        }),
        note,
    };
    let mut bases = HashMap::new();
    for worktree in worktrees {
        let Some(branch) = &worktree.branch else {
            bases.insert(worktree.path.clone(), fallback(None));
            continue;
        };
        let base = match recorded.get(branch) {
            Some(full) => match refs.get(full) {
                Some(commit) if !is_branch_itself(full, branch) => WorktreeBase {
                    base: Some(full.clone()),
                    commit: Some(commit.clone()),
                    note: None,
                },
                _ => fallback(Some(format!(
                    "{} no longer exists, so changes are compared with {}.",
                    short_ref(full),
                    project_base.map_or("the last commit", short_ref)
                ))),
            },
            None => {
                let created = if use_git {
                    reflogs.sources.get(branch).cloned().flatten()
                } else {
                    common
                        .and_then(|dir| first_reflog_message(dir, branch))
                        .and_then(|m| creation_source(&m))
                };
                match created
                    .and_then(|from| as_ref(&from))
                    .filter(|full| !is_branch_itself(full, branch))
                {
                    Some(full) => WorktreeBase {
                        commit: refs.get(&full).cloned(),
                        base: Some(full),
                        note: None,
                    },
                    None => fallback(None),
                }
            }
        };
        bases.insert(worktree.path.clone(), base);
    }
    bases
}

fn is_branch_itself(full: &str, branch: &str) -> bool {
    full.strip_prefix("refs/heads/") == Some(branch)
}

/// Every branch and remote branch, by full name, with its commit.
fn ref_commits(repo: &Path) -> HashMap<String, String> {
    let Ok(output) = run_bytes(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            "refs/heads",
            "refs/remotes",
        ],
    ) else {
        return HashMap::new();
    };
    output
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let line = std::str::from_utf8(line).ok()?;
            let (name, commit) = line.split_once('\0')?;
            Some((name.to_string(), commit.to_string()))
        })
        .collect()
}

/// The bases Heatblast recorded, by branch.
fn recorded_bases(repo: &Path) -> HashMap<String, String> {
    // Exits with 1 when there are none.
    let Ok(output) = run_bytes(
        repo,
        &[
            "config",
            "-z",
            "--get-regexp",
            &format!(r"^branch\..*\.{BASE_KEY}$"),
        ],
    ) else {
        return HashMap::new();
    };
    nul_fields(&output)
        .filter_map(|record| {
            let record = std::str::from_utf8(record).ok()?;
            let (key, value) = record.split_once('\n')?;
            // Git lowercases the section and key, never the branch.
            let branch = key
                .strip_prefix("branch.")?
                .strip_suffix(&format!(".{BASE_KEY}"))?;
            Some((branch.to_string(), value.trim().to_string()))
        })
        .collect()
}

fn first_reflog_message(common: &Path, branch: &str) -> Option<String> {
    use std::io::BufRead as _;
    let path = common.join("logs/refs/heads").join(branch);
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let mut entry = String::new();
    io::BufReader::new(std::fs::File::open(path).ok()?)
        .take(65536)
        .read_line(&mut entry)
        .ok()?;
    Some(entry.strip_suffix('\n')?.split_once('\t')?.1.to_string())
}

fn creation_source(first: &str) -> Option<String> {
    let from = first.trim().strip_prefix("branch: Created from ")?.trim();
    let is_commit = from.len() >= 7 && from.bytes().all(|b| b.is_ascii_hexdigit());
    (!from.is_empty() && from != "HEAD" && !is_commit && !from.contains(' '))
        .then(|| from.to_string())
}

/// Whether `name` names a commit.
pub fn ref_exists(repo: &Path, name: &str) -> bool {
    resolve(repo, name).is_some()
}

/// The commit `rev` names, if it names one: the one `rev-parse --verify`
/// that every "does this exist" question here comes down to.
pub fn resolve(repo: &Path, rev: &str) -> Option<String> {
    run(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &format!("{rev}^{{commit}}"),
        ],
    )
    .ok()
    .map(|out| out.trim().to_string())
    .filter(|oid| !oid.is_empty())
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

/// A branch a new worktree can start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Branch {
    /// As Git shortens it: `main`, or `origin/main` for a remote one.
    pub name: String,
    /// The full ref: `refs/heads/main`, `refs/remotes/origin/main`.
    pub full: String,
    /// For a remote branch, the remote and the rest of its name:
    /// `("origin", "main")`. Usually the branch's name on the remote too,
    /// but the remote's fetch refspecs decide that; see [`fetch_into`].
    pub upstream: Option<(String, String)>,
    /// For a local branch with a remote upstream, that remote and the
    /// upstream's full ref: `("origin", "refs/remotes/origin/main")`.
    pub tracks: Option<(String, String)>,
}

impl Branch {
    pub fn is_remote(&self) -> bool {
        self.upstream.is_some()
    }
}

/// The repository's remotes, by name.
fn remotes(repo: &Path) -> Result<Vec<String>> {
    Ok(run(repo, &["remote"])?
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(String::from)
        .collect())
}

/// Local branches, then remote ones, each most recently committed first.
/// Remotes' `HEAD` pointers are left out; they only name another branch.
pub fn branches(repo: &Path) -> Result<(Vec<Branch>, Vec<String>)> {
    let output = run(
        repo,
        &[
            "for-each-ref",
            // The last key sorts first: newest commit, then name.
            "--sort=refname",
            "--sort=-committerdate",
            "--format=%(refname)%00%(refname:short)%00%(symref)%00%(upstream:remotename)%00%(upstream)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    let remotes = remotes(repo)?;
    let mut branches: Vec<Branch> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let (full, short, symref) = (fields.next()?, fields.next()?, fields.next()?);
            if !symref.is_empty() {
                return None;
            }
            let (tracks_remote, tracks) =
                (fields.next().unwrap_or(""), fields.next().unwrap_or(""));
            // An upstream of "." is another local branch, not a remote's.
            let tracks = (!tracks_remote.is_empty()
                && tracks_remote != "."
                && tracks.starts_with("refs/remotes/"))
            .then(|| (tracks_remote.to_string(), tracks.to_string()));
            let upstream = match full.strip_prefix("refs/remotes/") {
                // Remote names can hold a slash, so the longest that fits.
                Some(rest) => {
                    let remote = remotes
                        .iter()
                        .filter(|r| rest.starts_with(&format!("{r}/")))
                        .max_by_key(|r| r.len())?;
                    Some((remote.clone(), rest[remote.len() + 1..].to_string()))
                }
                None => None,
            };
            let tracks = if upstream.is_none() { tracks } else { None };
            Some(Branch {
                name: short.to_string(),
                full: full.to_string(),
                upstream,
                tracks,
            })
        })
        .collect();
    branches.sort_by_key(Branch::is_remote);
    Ok((branches, remotes))
}

/// What making a worktree for a branch name does. Both the New Worktree
/// dialog, to say what will happen, and [`add_worktree`], to do it, decide
/// here, so they can't disagree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Checkout {
    /// A local branch, checked out as it is.
    Local(String),
    /// A branch only on a remote: a local branch of the same name is made,
    /// tracking it. `upstream` is the remote branch, as Git shortens it.
    Track { branch: String, upstream: String },
    /// No such branch: a new one, starting where asked.
    New,
    /// A new branch called `origin/x` would make `origin/x` mean the local
    /// branch from then on, hiding the remote's, so it's refused.
    HidesRemote(String),
    /// The explicitly requested remote branch needs a different local name.
    RemoteConflict { branch: String, upstream: String },
}

impl Checkout {
    /// The local branch the worktree ends up on, for a branch typed as
    /// `typed`: `develop` for `origin/develop`.
    pub fn branch<'a>(&'a self, typed: &'a str) -> &'a str {
        match self {
            Checkout::Local(branch) | Checkout::Track { branch, .. } => branch,
            Checkout::New | Checkout::HidesRemote(_) | Checkout::RemoteConflict { .. } => typed,
        }
    }

    /// Whether the branch already exists, so there's nowhere to start it.
    pub fn exists(&self) -> bool {
        matches!(self, Checkout::Local(_) | Checkout::Track { .. })
    }

    pub fn problem(&self, typed: &str) -> Option<String> {
        match self {
            Checkout::HidesRemote(remote) => Some(format!(
                "A branch called {typed} would hide {remote}'s branches. Choose a different name."
            )),
            Checkout::RemoteConflict { branch, upstream } => Some(format!(
                "Local branch {branch} already exists. Enter {branch} to open it, or pick {upstream} under Start from with a new branch name."
            )),
            _ => None,
        }
    }
}

/// What [`add_worktree`] does for `name`, given the repository's branches
/// and remotes. Typing a remote branch as it's listed (`origin/develop`)
/// checks out `develop` tracking it. A branch on several remotes tracks
/// `origin`'s, or else the first listed.
pub fn checkout(branches: &[Branch], remotes: &[String], name: &str) -> Checkout {
    let local = |name: &str| branches.iter().any(|b| !b.is_remote() && b.name == name);
    if let Some((remote, branch)) = branches.iter().find_map(|b| {
        let (remote, branch) = b.upstream.as_ref()?;
        (b.name == name || format!("{remote}/{branch}") == name).then_some((remote, branch))
    }) {
        let upstream = format!("{remote}/{branch}");
        return if local(branch) {
            Checkout::RemoteConflict {
                branch: branch.clone(),
                upstream,
            }
        } else {
            Checkout::Track {
                branch: branch.clone(),
                upstream,
            }
        };
    }
    if local(name) {
        return Checkout::Local(name.to_string());
    }
    let mut on_remotes = branches.iter().filter(|b| {
        b.upstream
            .as_ref()
            .is_some_and(|(_, branch)| branch == name)
    });
    let first = on_remotes.next();
    let chosen = branches
        .iter()
        .find(|b| {
            b.upstream
                .as_ref()
                .is_some_and(|(r, branch)| r == "origin" && branch == name)
        })
        .or(first);
    if let Some(remote) = chosen {
        let (remote, branch) = remote.upstream.as_ref().expect("matched a remote branch");
        return Checkout::Track {
            branch: name.to_string(),
            upstream: format!("{remote}/{branch}"),
        };
    }
    if let Some(remote) = remotes.iter().find(|r| name.starts_with(&format!("{r}/"))) {
        return Checkout::HidesRemote(remote.clone());
    }
    Checkout::New
}

/// Adds a worktree for `branch`, as [`checkout`] decides. A new branch starts
/// at `start`, or at `HEAD` when there's none; a `start` that doesn't exist
/// is an error, never a silent fallback, so a typo can't put the work on the
/// wrong commit.
fn worktree_checkout(repo: &Path, branch: &str) -> Result<Checkout> {
    check_branch_name(repo, branch)?;
    let (branches, remotes) = branches(repo)?;
    let decision = checkout(&branches, &remotes, branch);
    if let Some(problem) = decision.problem(branch) {
        bail!("{problem}");
    }
    Ok(decision)
}

/// A worktree just made.
#[derive(Debug)]
pub struct Created {
    pub path: PathBuf,
    /// Set when the branch it was made from couldn't be recorded, so it's
    /// compared with the project's base branch instead.
    pub base_note: Option<String>,
}

pub fn create_worktree(
    repo: &Path,
    home: &Path,
    branch: &str,
    start: Option<&str>,
) -> Result<Created> {
    let checkout = worktree_checkout(repo, branch)?;
    create_worktree_with_checkout(repo, home, branch, start, None, checkout)
}

fn create_worktree_with_checkout(
    repo: &Path,
    home: &Path,
    branch: &str,
    start: Option<&str>,
    base: Option<&str>,
    checkout: Checkout,
) -> Result<Created> {
    let path = default_worktree_path(home, repo, checkout.branch(branch));
    let base_note = add_checkout(repo, &path, branch, start, base, checkout)?;
    Ok(Created {
        path: listed_path(repo, &path),
        base_note,
    })
}

#[cfg(test)]
pub fn add_worktree(repo: &Path, path: &Path, branch: &str, start: Option<&str>) -> Result<()> {
    add_checkout(
        repo,
        path,
        branch,
        start,
        None,
        worktree_checkout(repo, branch)?,
    )
    .map(|_| ())
}

/// The config key, under `branch.<name>.`, that records the branch a
/// worktree's branch was made from, as VS Code keeps one of its own. `git
/// branch -m` carries it over, and deleting the branch removes it.
pub const BASE_KEY: &str = "heatblast-base";

/// Records that `branch` was made from the ref `start`.
pub fn record_base(repo: &Path, branch: &str, start: &str) -> Result<()> {
    run(
        repo,
        &["config", &format!("branch.{branch}.{BASE_KEY}"), start],
    )
    .map(|_| ())
}

/// Adds the worktree. A new branch has the ref it started from recorded,
/// so it's compared with that branch as it moves on; the note says when
/// that couldn't be done. `base` names that ref when `start` is a commit.
fn add_checkout(
    repo: &Path,
    path: &Path,
    branch: &str,
    start: Option<&str>,
    base: Option<&str>,
    checkout: Checkout,
) -> Result<Option<String>> {
    // The ref's name, never its commit: later commits on that branch are
    // then left out of this one's changes. A commit id records nothing.
    let base = match (&checkout, base, start) {
        (Checkout::New, Some(base), _) => Some(base.to_string()),
        (Checkout::New, None, Some(start)) => full_ref(repo, start),
        _ => None,
    }
    .filter(|full| full.starts_with("refs/heads/") || full.starts_with("refs/remotes/"));
    let mut cmd = command(repo);
    cmd.args(["worktree", "add"]);
    match checkout {
        Checkout::Local(branch) => {
            cmd.arg("--end-of-options").arg(path).arg(branch);
        }
        // The remote branch by its full name, so a local branch that happens
        // to be called `origin/x` can't be taken for it.
        Checkout::Track { branch, upstream } => {
            cmd.args(["--track", "-b", &branch, "--end-of-options"])
                .arg(path)
                .arg(format!("refs/remotes/{upstream}"));
        }
        Checkout::New => {
            let start = match start {
                Some(start) => resolve(repo, start)
                    .with_context(|| format!("there's no branch or commit called \"{start}\""))?,
                None => "HEAD".into(),
            };
            // --no-track: a new branch shouldn't push to its starting branch.
            cmd.args(["--no-track", "-b", branch, "--end-of-options"])
                .arg(path)
                .arg(start);
        }
        other => bail!("{}", other.problem(branch).unwrap_or_default()),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", crate::paths::display(parent)))?;
    }
    check(execute(&mut cmd, None, TIMEOUT)?, &["worktree", "add"])?;
    let Some(base) = base else {
        return Ok(None);
    };
    Ok(record_base(repo, branch, &base).err().map(|error| {
        log::warn!("couldn't record where {branch} started: {error:#}");
        format!(
            "Couldn't record that {branch} started from {}, so it's compared with the              project's base branch.",
            short_ref(&base)
        )
    }))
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
    let mut cmd = command(repo);
    cmd.args(["worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    // As the path it is, not a lossy copy of its name.
    cmd.arg(path);
    check(execute(&mut cmd, None, TIMEOUT)?, &["worktree", "remove"])?;
    Ok(())
}

/// Whether the worktree has what `git worktree remove` refuses to delete
/// without `--force`: changes, staged or not, and files that are neither
/// tracked nor ignored. It never takes `index.lock`.
pub fn has_uncommitted(worktree: &Path) -> Result<bool> {
    let output = run_bytes(
        worktree,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--ignore-submodules=none",
        ],
    )?;
    Ok(!output.is_empty())
}

/// Pushes the worktree's branch to a same-named branch on `origin`.
pub fn push(worktree: &Path) -> Result<String> {
    let output = execute(
        command(worktree).args(["push", "--set-upstream", "origin", "HEAD"]),
        None,
        PUSH_TIMEOUT,
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        Ok(stderr)
    } else if stderr.is_empty() {
        bail!("git push failed")
    } else {
        bail!("{stderr}")
    }
}

/// Hooks run on commit, and a project's can lint or test for a while.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Commits what's staged in `worktree` with `message`, given on standard
/// input, so any length and any character are safe. Git keeps the message
/// as typed, apart from blank lines at its ends. On failure, the error is
/// everything Git and its hooks printed, which is where a hook says why.
pub fn commit(worktree: &Path, message: &str) -> Result<()> {
    let output = execute(
        command(worktree).args(["commit", "--file=-"]),
        Some(message.as_bytes().to_vec()),
        COMMIT_TIMEOUT,
    )?;
    if output.status.success() {
        return Ok(());
    }
    let said: Vec<String> = [&output.stderr, &output.stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_string())
        .filter(|text| !text.is_empty())
        .collect();
    if said.is_empty() {
        bail!("git commit failed")
    }
    bail!("{}", said.join("\n"))
}

/// A command that does the same as [`commit`] in a terminal, to paste
/// there when it fails here: with a signing key that asks for its
/// passphrase in the terminal, say. For the shell Heatblast's terminals
/// run: PowerShell on Windows, a POSIX shell (bash, zsh) elsewhere. The
/// message goes as typed, so Git cleans it up the same way in both.
pub fn commit_command(worktree: &Path, message: &str) -> String {
    if cfg!(windows) {
        powershell_commit_command(worktree, message)
    } else {
        posix_commit_command(worktree, message)
    }
}

/// `printf '%s'` sends the message's bytes as they are, as the app does;
/// `-m`, or a here-document, would add a newline, which
/// `commit.cleanup=verbatim` keeps.
#[cfg_attr(windows, allow(dead_code))]
fn posix_commit_command(worktree: &Path, message: &str) -> String {
    format!(
        "printf '%s' {} | git -C {} commit --file=-",
        posix_quote(message),
        posix_quote(&worktree.to_string_lossy())
    )
}

/// The message goes through a file, written as UTF-8 without a byte-order
/// mark: piped to `git`, Windows PowerShell 5 would encode it as ASCII
/// (`café` arriving as `caf?`) and add a newline; passed as an argument, it
/// would drop the `"` in it. The file is written from a literal
/// here-string, whose last line break isn't part of it, so the message
/// goes as typed. A line starting `'@` would end the here-string, so such a
/// message goes as a quoted argument instead.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell_commit_command(worktree: &Path, message: &str) -> String {
    let dir = powershell_quote(&worktree.to_string_lossy());
    if message.lines().any(|line| line.starts_with("'@")) {
        return format!("git -C {dir} commit -m {}", powershell_quote(message));
    }
    format!(
        "$f = New-TemporaryFile; [IO.File]::WriteAllText($f, @'\n{message}\n'@); \
         git -C {dir} commit -F $f; Remove-Item $f"
    )
}

/// `text` as one word for a POSIX shell: in single quotes, inside which
/// only `'` itself needs care.
#[cfg_attr(windows, allow(dead_code))]
fn posix_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// `text` as one word for PowerShell: in single quotes, where a `'` is
/// written twice.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Fetching one branch is small, so a minute without an answer means the
/// connection is hung, or something is waiting for a password nobody can type.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);

/// Why Git failed, in one line: its `fatal:` or `error:` line, which is the
/// reason; the lines after it (`Please make sure you have the correct
/// access rights`, `and the repository exists.`) are advice. Without one,
/// the last line. No final period, as messages here add their own.
fn git_reason(output: &Output, fallback: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    let reason = lines
        .iter()
        .find_map(|line| {
            line.strip_prefix("fatal: ")
                .or_else(|| line.strip_prefix("error: "))
        })
        .or_else(|| lines.last().copied())
        .unwrap_or(fallback);
    reason.trim_end_matches('.').to_string()
}

/// One of a remote's fetch refspecs from its config.
struct Refspec {
    force: bool,
    src: String,
    dst: String,
}

/// Reads eligible remote-tracking mappings and their source exclusions.
/// A short positive source like `main` names `refs/heads/main`.
fn fetch_refspecs(repo: &Path, remote: &str) -> (Vec<Refspec>, Vec<String>) {
    let config = run(
        repo,
        &["config", "--get-all", &format!("remote.{remote}.fetch")],
    )
    .unwrap_or_default();
    let (mut mappings, mut exclusions) = (Vec::new(), Vec::new());
    for line in config.lines().map(str::trim) {
        if let Some(exclusion) = line.strip_prefix('^') {
            exclusions.push(exclusion.to_string());
            continue;
        }
        let (force, line) = match line.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let Some((src, dst)) = line.split_once(':') else {
            continue;
        };
        // Never write a local branch as a side effect of fetching.
        if !dst.starts_with("refs/remotes/") {
            continue;
        }
        let src = if src.starts_with("refs/") || src == "HEAD" {
            src.to_string()
        } else {
            format!("refs/heads/{src}")
        };
        mappings.push(Refspec {
            force,
            src,
            dst: dst.to_string(),
        });
    }
    (mappings, exclusions)
}

/// Returns the part matched by a refspec's wildcard, or an empty match
/// for an exact refspec.
fn match_ref<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => name.strip_prefix(prefix)?.strip_suffix(suffix),
        None => (name == pattern).then_some(""),
    }
}

/// `name` matched against one side of a refspec and rewritten as the other:
/// with `refs/heads/*` → `refs/remotes/origin/*`, `refs/heads/dev` becomes
/// `refs/remotes/origin/dev`.
fn map_ref(from: &str, to: &str, name: &str) -> Option<String> {
    if from.contains('*') != to.contains('*') {
        return None;
    }
    Some(to.replacen('*', match_ref(from, name)?, 1))
}

/// One ref to fetch, and the one remote-tracking ref to keep it in.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fetch {
    source: String,
    tracking: String,
    force: bool,
}

impl Fetch {
    fn is_excluded(&self, exclusions: &[String]) -> bool {
        exclusions
            .iter()
            .any(|pattern| match_ref(pattern, &self.source).is_some())
    }

    /// The refspec that updates `tracking` and nothing else, whatever other
    /// refspecs the remote has for the same source.
    fn refspec(&self) -> String {
        let force = if self.force { "+" } else { "" };
        format!("{force}{}:{}", self.source, self.tracking)
    }
}

/// What fetching the remote-tracking ref `tracking` means: the ref on the
/// remote that it's fetched from, by the remote's refspecs read backwards.
/// Usually `refs/remotes/origin/dev` comes from `refs/heads/dev`, but a
/// remote can be set up to map its branches anywhere.
fn fetch_into(mappings: &[Refspec], tracking: &str) -> Option<Fetch> {
    mappings.iter().find_map(|spec| {
        Some(Fetch {
            source: map_ref(&spec.dst, &spec.src, tracking)?,
            tracking: tracking.to_string(),
            force: spec.force,
        })
    })
}

/// What fetching the remote's `source` means: where its refspecs keep it.
fn fetch_from(mappings: &[Refspec], source: &str) -> Option<Fetch> {
    mappings.iter().find_map(|spec| {
        Some(Fetch {
            tracking: map_ref(&spec.src, &spec.dst, source)?,
            source: source.to_string(),
            force: spec.force,
        })
    })
}

/// The remote a branch that names none would come from: `origin`, or the
/// only remote there is.
fn default_remote(remotes: &[String]) -> Option<String> {
    remotes
        .iter()
        .find(|r| *r == "origin")
        .or_else(|| (remotes.len() == 1).then(|| &remotes[0]))
        .cloned()
}

/// What "Fetch first" updates for a start, given as listed or as a full
/// ref: the remote, and the remote-tracking ref fetched. A remote branch
/// is its own; a local branch's is its upstream, or without one, a
/// same-named branch on `origin`.
fn fetch_target(branches: &[Branch], start: &str) -> Option<(String, String)> {
    let branch = branches
        .iter()
        .find(|b| b.full == start)
        .or_else(|| branches.iter().find(|b| b.name == start))?;
    if let Some((remote, _)) = &branch.upstream {
        return Some((remote.clone(), branch.full.clone()));
    }
    if let Some(tracks) = &branch.tracks {
        return Some(tracks.clone());
    }
    let local = branch.full.strip_prefix("refs/heads/")?;
    let fallback = format!("refs/remotes/origin/{local}");
    branches
        .iter()
        .any(|b| b.full == fallback)
        .then(|| ("origin".to_string(), fallback))
}

/// The remote "Fetch first" would fetch from, for the dialog to name: the
/// same decision [`fresh_start`] makes, so the two can't disagree.
pub fn fetch_remote(
    branches: &[Branch],
    remotes: &[String],
    checkout: Option<&Checkout>,
    start: Option<&str>,
) -> Option<String> {
    match checkout {
        Some(Checkout::Track { upstream, .. }) => {
            return remote_branch(branches, upstream).and_then(|b| b.upstream.clone().map(|u| u.0));
        }
        Some(Checkout::HidesRemote(remote)) => return Some(remote.clone()),
        _ => {}
    }
    start
        .and_then(|start| fetch_target(branches, start))
        .map(|(remote, _)| remote)
        .or_else(|| default_remote(remotes))
}

/// The remote branch that [`checkout`] calls `upstream` (`origin/dev`),
/// found by its parts: its listed name can differ (`remotes/origin/dev`
/// when a tag or branch is also called `origin/dev`).
fn remote_branch<'a>(branches: &'a [Branch], upstream: &str) -> Option<&'a Branch> {
    branches.iter().find(|b| {
        b.upstream
            .as_ref()
            .is_some_and(|(remote, name)| format!("{remote}/{name}") == upstream)
    })
}

/// The full ref `rev` names, following a symbolic one (`origin/HEAD`) to
/// the branch it points at. `None` for a commit or anything not a ref.
pub fn full_ref(repo: &Path, rev: &str) -> Option<String> {
    let full = run(
        repo,
        // --verify, or --end-of-options is echoed back as if it were a ref.
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            "--end-of-options",
            rev,
        ],
    )
    .ok()?;
    let full = full.trim();
    if full.is_empty() {
        return None;
    }
    Some(
        run(repo, &["symbolic-ref", "--quiet", full])
            .ok()
            .map(|target| target.trim().to_string())
            .filter(|target| !target.is_empty())
            .unwrap_or_else(|| full.to_string()),
    )
}

/// What's left of a deadline that the remote's answers share, so asking
/// and then fetching can't take two full timeouts between them.
fn time_left(deadline: Instant) -> std::result::Result<Duration, String> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err("it didn't answer in time".into())
    } else {
        Ok(left)
    }
}

/// The object IDs the remote advertises for these refs.
fn remote_refs(
    repo: &Path,
    remote: &str,
    refs: &[&str],
    deadline: Instant,
) -> std::result::Result<HashMap<String, String>, String> {
    let mut args = vec!["ls-remote", "--end-of-options", remote];
    args.extend_from_slice(refs);
    let output = execute(command(repo).args(&args), None, time_left(deadline)?)
        .map_err(|error| format!("{error:#}"))?;
    if !output.status.success() {
        return Err(git_reason(&output, "git ls-remote failed"));
    }
    // The patterns match the ends of names, so keep only exact ones.
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, name)| refs.contains(name))
        .map(|(oid, name)| (name.to_string(), oid.to_string()))
        .collect())
}

/// Updates just the named tracking ref and checks it reached the advertised
/// object. Git can exit successfully after rejecting a shallow ref update.
fn fetch_ref(
    repo: &Path,
    remote: &str,
    fetch: &Fetch,
    expected: &str,
    deadline: Instant,
) -> std::result::Result<(), String> {
    let refspec = fetch.refspec();
    // --refmap= because Git otherwise also applies every configured
    // refspec for the same source, even with a destination given here.
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--refmap=",
        "--end-of-options",
        remote,
        &refspec,
    ];
    let output = execute(command(repo).args(args), None, time_left(deadline)?)
        .map_err(|error| format!("{error:#}"))?;
    if !output.status.success() {
        return Err(git_reason(&output, "git fetch failed"));
    }
    let actual = run(
        repo,
        &["rev-parse", "--verify", "--end-of-options", &fetch.tracking],
    );
    if actual.as_deref().is_ok_and(|oid| oid.trim() == expected) {
        return Ok(());
    }
    Err(git_reason(
        &output,
        &format!(
            "couldn't verify the fetched commit for {}. The branch may have moved during the fetch",
            short_ref(&fetch.tracking)
        ),
    ))
}

/// How many commits `a` has that `b` doesn't, and the other way round.
fn ahead_behind(repo: &Path, a: &str, b: &str) -> Result<(usize, usize)> {
    let out = run(
        repo,
        &["rev-list", "--left-right", "--count", &format!("{a}...{b}")],
    )?;
    let mut counts = out.split_whitespace().map(str::parse::<usize>);
    match (counts.next(), counts.next()) {
        (Some(Ok(ahead)), Some(Ok(behind))) => Ok((ahead, behind)),
        _ => bail!("couldn't compare {a} and {b}"),
    }
}

fn commits(n: usize) -> String {
    if n == 1 {
        "1 commit".into()
    } else {
        format!("{n} commits")
    }
}

/// `refs/remotes/origin/dev` as `origin/dev`, for messages.
pub fn short_ref(full: &str) -> &str {
    full.strip_prefix("refs/remotes/")
        .or_else(|| full.strip_prefix("refs/heads/"))
        .unwrap_or(full)
}

/// What a new worktree does after fetching, and what to tell about it.
#[derive(Debug, PartialEq, Eq)]
pub struct FreshStart {
    /// Where a new branch starts.
    start: Option<String>,
    /// The ref `start` came from, when `start` is that ref's commit: what's
    /// recorded as the branch it was made from.
    base: Option<String>,
    checkout: Checkout,
    /// Something worth saying: it started somewhere other than picked, or
    /// nothing could be fetched. `None` when it simply did what was asked.
    pub note: Option<String>,
}

impl FreshStart {
    pub fn create_worktree(&self, repo: &Path, home: &Path, branch: &str) -> Result<Created> {
        // A concurrent fetch can change which names exist. Keep the
        // checkout mode this request chose from its own fetch.
        create_worktree_with_checkout(
            repo,
            home,
            branch,
            self.start.as_deref(),
            self.base.as_deref(),
            self.checkout.clone(),
        )
    }
}

/// What to say when giving up, with the way out.
const UNCHECK: &str = "Or uncheck \"Fetch first\" to use what's already on this Mac.";

/// Brings what a new worktree for `branch` starts from up to date with its
/// remote, as the New Worktree dialog's "Fetch first" asks, and decides
/// where it starts:
///
/// - a remote branch (`origin/dev`) is fetched and used;
/// - a local branch (`dev`) has its remote branch fetched; if `dev` is
///   behind, the fresh remote branch is used instead, and if it's ahead,
///   `dev` is, since it already has everything. If both moved, it stops:
///   either choice would leave out someone's commits. The local branch is
///   never moved; it may be checked out somewhere else;
/// - a branch typed that exists on the remote, even one pushed since the
///   last fetch, and typed as `dev` or `origin/dev`, is fetched and then
///   checked out tracking it, not shadowed by a new local branch.
///
/// Only remote-tracking refs are written, each named in the fetch. The name
/// is checked before anything goes over the network, the remote is asked
/// once what it has, then fetched once, within one shared timeout. When
/// asked to fetch and it can't, it's an error, not a quiet fallback to
/// what's on this Mac: the person asked for the latest. The exception is a
/// local branch whose remote branch is gone; it's still there to start
/// from, and the note says so.
pub fn fresh_start(repo: &Path, branch: &str, start: Option<&str>) -> Result<FreshStart> {
    check_branch_name(repo, branch)?;
    let deadline = Instant::now() + FETCH_TIMEOUT;
    let (branches, remotes) = branches(repo)?;
    let decision = checkout(&branches, &remotes, branch);
    let plain = |note: Option<String>| FreshStart {
        start: start.map(String::from),
        base: None,
        checkout: decision.clone(),
        note,
    };
    let unreachable = |remote: &str, reason: String| {
        anyhow::anyhow!("Couldn't reach {remote}: {reason}. {UNCHECK}")
    };
    let fetch = |remote: &str, wanted: &Fetch, oid: &str| {
        fetch_ref(repo, remote, wanted, oid, deadline)
            .map_err(|reason| anyhow::anyhow!("Couldn't fetch from {remote}: {reason}. {UNCHECK}"))
    };
    let excluded = |remote: &str, wanted: &Fetch| {
        anyhow::anyhow!(
            "{} is excluded by {remote}'s fetch settings. {UNCHECK}",
            short_ref(&wanted.source)
        )
    };
    // What to ask the remote for under the typed name: `dev`, or `dev` on
    // origin for `origin/dev`, which may have been pushed since the last
    // fetch, so it's asked about before the name is refused.
    let (remote_for_typed, typed_there) = match &decision {
        // Checked out as it is; the dialog doesn't offer to fetch.
        Checkout::Local(_) => return Ok(plain(None)),
        Checkout::RemoteConflict { .. } => {
            bail!("{}", decision.problem(branch).unwrap_or_default())
        }
        Checkout::Track { upstream, .. } => {
            let found = remote_branch(&branches, upstream)
                .and_then(|b| Some((b.upstream.clone()?.0, b.full.clone())));
            let Some((remote, tracking)) = found else {
                bail!("Lost track of {upstream}. {UNCHECK}");
            };
            let (mappings, exclusions) = fetch_refspecs(repo, &remote);
            let Some(wanted) = fetch_into(&mappings, &tracking) else {
                bail!("{remote}'s fetch settings don't update {upstream}. {UNCHECK}");
            };
            if wanted.is_excluded(&exclusions) {
                return Err(excluded(&remote, &wanted));
            }
            let advertised = remote_refs(repo, &remote, &[&wanted.source], deadline)
                .map_err(|reason| unreachable(&remote, reason))?;
            let Some(oid) = advertised.get(&wanted.source) else {
                bail!(
                    "{upstream} isn't on {remote} anymore: it was deleted. Choose another \
                     name. {UNCHECK}"
                );
            };
            fetch(&remote, &wanted, oid)?;
            return Ok(plain(None));
        }
        Checkout::HidesRemote(remote) => {
            let rest = &branch[remote.len() + 1..];
            (Some(remote.clone()), rest.to_string())
        }
        Checkout::New => (None, branch.to_string()),
    };
    let hides_remote = matches!(decision, Checkout::HidesRemote(_));

    let start_full = start.and_then(|start| full_ref(repo, start));
    let shown = |full: &str| {
        branches
            .iter()
            .find(|b| b.full == full)
            .map_or_else(|| short_ref(full).to_string(), |b| b.name.clone())
    };
    let target = start_full
        .as_deref()
        .filter(|full| full.starts_with("refs/heads/") || full.starts_with("refs/remotes/"))
        .and_then(|full| fetch_target(&branches, full));
    let is_remote_start = start_full
        .as_deref()
        .is_some_and(|full| full.starts_with("refs/remotes/"));
    let Some(remote) = remote_for_typed
        .clone()
        .or_else(|| target.as_ref().map(|(remote, _)| remote.clone()))
        .or_else(|| default_remote(&remotes))
    else {
        return Ok(plain(Some(
            "There's no remote to fetch from, so it starts from what's on this Mac.".into(),
        )));
    };
    // The start's source, asked about only when it's on the same remote;
    // a typed `origin/dev` that isn't there is refused before its start
    // would matter.
    let (mappings, exclusions) = fetch_refspecs(repo, &remote);
    let wanted = match &target {
        Some((start_remote, tracking)) if *start_remote == remote => {
            match fetch_into(&mappings, tracking) {
                Some(wanted) => Some(wanted),
                None if is_remote_start => bail!(
                    "{start_remote}'s fetch settings don't update {}. {UNCHECK}",
                    short_ref(tracking)
                ),
                None => None,
            }
        }
        _ => None,
    };
    let typed = fetch_from(&mappings, &format!("refs/heads/{typed_there}"));
    let mut ask: Vec<&str> = wanted
        .iter()
        .filter(|w| !w.is_excluded(&exclusions))
        .map(|w| w.source.as_str())
        .collect();
    if let Some(typed) = &typed {
        ask.push(&typed.source);
    }
    let advertised = if ask.is_empty() {
        HashMap::new()
    } else {
        remote_refs(repo, &remote, &ask, deadline).map_err(|reason| unreachable(&remote, reason))?
    };

    // Someone pushed it since the last fetch: open theirs, as the dialog
    // would have said had it known, rather than start a rival branch.
    if let Some(typed) = typed
        && let Some(oid) = advertised.get(&typed.source)
    {
        if typed.is_excluded(&exclusions) {
            return Err(excluded(&remote, &typed));
        }
        if branches
            .iter()
            .any(|b| b.full == format!("refs/heads/{typed_there}"))
        {
            bail!(
                "Local branch {typed_there} already exists. Enter {typed_there} to open it, or \
                 choose a different name."
            );
        }
        fetch(&remote, &typed, oid)?;
        let tracked = short_ref(&typed.tracking).to_string();
        return Ok(FreshStart {
            start: None,
            base: None,
            note: Some(format!(
                "{typed_there} is already on {remote}, so it's checked out tracking {tracked} \
                 instead of starting a new branch."
            )),
            checkout: Checkout::Track {
                branch: typed_there,
                upstream: tracked,
            },
        });
    }
    if hides_remote {
        bail!(
            "{remote} has no branch {typed_there}, and a branch called {branch} would hide \
             {remote}'s branches. Choose a different name."
        );
    }

    let (Some(start), Some(start_full)) = (start, start_full.as_deref()) else {
        return Ok(plain(Some(
            "It starts from the current commit, so there was no branch to fetch.".into(),
        )));
    };
    let Some((start_remote, tracking)) = target else {
        return Ok(plain(Some(if start_full.starts_with("refs/heads/") {
            format!(
                "{start} isn't on a remote, so there was nothing to fetch. It starts from \
                 {start} as it is on this Mac."
            )
        } else {
            format!("{start} isn't a branch, so there was nothing to fetch.")
        })));
    };
    let Some(wanted) = wanted else {
        return Ok(plain(Some(format!(
            "{start_remote}'s fetch settings don't update {}, so it starts from {start} as it \
             is on this Mac.",
            short_ref(&tracking)
        ))));
    };
    if wanted.is_excluded(&exclusions) {
        return Err(excluded(&remote, &wanted));
    }
    let theirs = shown(&tracking);
    let Some(oid) = advertised.get(&wanted.source) else {
        if is_remote_start {
            bail!(
                "{theirs} isn't on {remote} anymore: it was deleted or never pushed. Pick \
                 another branch to start from. {UNCHECK}"
            );
        }
        return Ok(plain(Some(format!(
            "{theirs} isn't on {remote} anymore, so it starts from {start} as it is on this Mac."
        ))));
    };
    fetch(&remote, &wanted, oid)?;
    if is_remote_start {
        return Ok(FreshStart {
            start: Some(oid.clone()),
            base: Some(tracking.clone()),
            checkout: Checkout::New,
            note: None,
        });
    }
    let mine = shown(start_full);
    let local = resolve(repo, start_full)
        .with_context(|| format!("there's no branch or commit called \"{start}\""))?;
    match ahead_behind(repo, &local, oid)? {
        (0, 0) => Ok(FreshStart {
            start: Some(local),
            base: Some(start_full.to_string()),
            ..plain(None)
        }),
        (0, behind) => Ok(FreshStart {
            start: Some(oid.clone()),
            base: Some(tracking.clone()),
            checkout: Checkout::New,
            note: Some(format!(
                "{mine} was {} behind {theirs}, so it starts from {theirs}. Your local {mine} \
                 wasn't changed.",
                commits(behind)
            )),
        }),
        (ahead, 0) => Ok(FreshStart {
            start: Some(local),
            base: Some(start_full.to_string()),
            ..plain(Some(format!(
                "{mine} has {} that aren't on {remote} yet; the worktree has them too.",
                commits(ahead)
            )))
        }),
        (ahead, behind) => bail!(
            "{mine} and {theirs} have both moved: {mine} has {} that {theirs} doesn't, and \
             {theirs} has {} that {mine} doesn't. Pull {mine} to combine them, or pick \
             {theirs} to start from {remote}'s. {UNCHECK}",
            commits(ahead),
            commits(behind)
        ),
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

/// What one of Heatblast's temporary folders holds, which names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Staging {
    /// A copy being built (Paste, shared files).
    Copy,
    /// A file being saved.
    Save,
    /// The old contents of a file written in place.
    Recovery,
}

impl Staging {
    pub const ALL: [Staging; 3] = [Staging::Copy, Staging::Save, Staging::Recovery];

    pub fn prefix(self) -> &'static str {
        match self {
            Staging::Copy => ".heatblast-copy-",
            Staging::Save => ".heatblast-save-",
            Staging::Recovery => ".heatblast-recovery-",
        }
    }
}

/// Staging that Git can't accidentally add. A copy or editor write can
/// contain ignored material even though its temporary name isn't ignored.
/// It goes in the Git folder when that's on the same volume; otherwise
/// beside `dir`, once rules of Heatblast's in `info/exclude` make Git ignore
/// it.
pub fn private_staging(dir: &Path, kind: Staging) -> std::io::Result<tempfile::TempDir> {
    let error = |error: anyhow::Error| std::io::Error::other(format!("{error:#}"));
    let dir = dir.canonicalize()?;
    let mut staging = tempfile::Builder::new();
    staging.prefix(kind.prefix());
    for root in dir.ancestors() {
        match std::fs::symlink_metadata(root.join(".git")) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        let output = run_bytes(root, &["rev-parse", "--absolute-git-dir"]).map_err(error)?;
        let git_dir = output.strip_suffix(b"\n").unwrap_or(&output);
        #[cfg(windows)]
        let git_dir = git_dir.strip_suffix(b"\r").unwrap_or(git_dir);
        let git_dir = path_from_bytes(git_dir).canonicalize()?;
        let same_volume = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                std::fs::metadata(&git_dir)?.dev() == std::fs::metadata(&dir)?.dev()
            }
            #[cfg(not(unix))]
            {
                git_dir.components().next() == dir.components().next()
            }
        };
        let protected = git_dir
            .strip_prefix(root)
            .ok()
            .is_none_or(|relative| relative.starts_with(".git"));
        if same_volume
            && protected
            && let Ok(private) = staging.tempdir_in(&git_dir)
        {
            return Ok(private);
        }
        // A worktree can be on a different volume from its Git directory.
        // A same-volume staging directory is safe only if Git ignores it,
        // which is checked before anything is written in it.
        let private = staging.tempdir_in(&dir)?;
        let relative = private
            .path()
            .strip_prefix(root)
            .map_err(std::io::Error::other)?
            .to_path_buf();
        let hidden = || {
            ignored(root, std::slice::from_ref(&relative))
                .map(|ignored| ignored.contains(&relative))
                .map_err(error)
        };
        if hidden()? {
            return Ok(private);
        }
        crate::shared_files::ignore_staging(root).map_err(error)?;
        if hidden()? {
            return Ok(private);
        }
        return Err(std::io::Error::other(
            "no private staging directory on this volume: a rule in the worktree makes Git \
             see Heatblast's temporary folders",
        ));
    }
    staging.tempdir_in(dir)
}

/// What a worktree's changes are compared against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparison {
    /// The commit where the branch split from the base; HEAD when it can't
    /// be found; the empty tree before the first commit, so everything shows
    /// as new.
    pub point: String,
    /// Why `point` isn't where the branch split from the base, when the base
    /// was asked for but couldn't be used: shown with the changes, so "no
    /// changes" can't be mistaken for "nothing since the base".
    pub problem: Option<String>,
}

/// Where `worktree`'s changes start: where its branch split from `base`.
pub fn comparison(worktree: &Path, base: Option<&str>) -> Result<Comparison> {
    // Usually this is one command: `merge-base` only fails without a HEAD,
    // without the base, or without shared history.
    if let Some(base) = base
        && let Ok(merge_base) = run(worktree, &["merge-base", "--end-of-options", "HEAD", base])
    {
        let merge_base = merge_base.trim();
        if !merge_base.is_empty() {
            return Ok(Comparison {
                point: merge_base.to_string(),
                problem: None,
            });
        }
    }
    let Some(head) = resolve(worktree, "HEAD") else {
        return Ok(Comparison {
            point: empty_tree(worktree)?,
            problem: None,
        });
    };
    let problem = base.map(|full| {
        let base = short_ref(full);
        if ref_exists(worktree, full) {
            format!(
                "{base} shares no history with this branch, so changes are compared with \
                 its last commit."
            )
        } else {
            format!(
                "There's no {base} in this repository, so changes are compared with the last \
                 commit. Pick another base branch in Settings."
            )
        }
    });
    Ok(Comparison {
        point: head,
        problem,
    })
}

/// The id of a tree with nothing in it, as this repository hashes objects:
/// SHA-1 and SHA-256 repositories name it differently.
pub(crate) fn empty_tree(repo: &Path) -> Result<String> {
    let args = ["hash-object", "-t", "tree", "--stdin"];
    let id = check(output_with_input(repo, &args, Vec::new())?, &args)?;
    let id = String::from_utf8_lossy(&id).trim().to_string();
    if id.is_empty() {
        bail!("git hash-object gave no id for the empty tree");
    }
    Ok(id)
}

/// A private copy of a worktree's index for one `git diff` to use.
///
/// Comparing with the working tree, `git diff` refreshes the index's cached
/// file times and writes the index back, holding `index.lock` while it does,
/// whenever a file was touched without changing (a formatter, a checkout,
/// an agent rewriting a file with the same contents). An agent's `git add`
/// or `git commit` at that moment fails with "index.lock: File exists".
/// `GIT_OPTIONAL_LOCKS=0` doesn't stop this one. On a copy, Git refreshes and
/// writes the copy, and gives the same answer.
pub struct PrivateIndex {
    folder: tempfile::TempDir,
}

impl PrivateIndex {
    pub fn of(worktree: &Path) -> Result<Self> {
        let index = match index_path(worktree) {
            Some(index) => index,
            None => {
                let index = run(
                    worktree,
                    &["rev-parse", "--path-format=absolute", "--git-path", "index"],
                )?;
                PathBuf::from(index.trim_end_matches(['\n', '\r']))
            }
        };
        let folder = tempfile::Builder::new()
            .prefix("heatblast-index")
            .tempdir()?;
        // A new name, so on APFS and Btrfs the copy is a clone. No index yet
        // (nothing ever staged) means none to copy.
        match std::fs::copy(&index, folder.path().join("index")) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("could not copy {}", crate::paths::display(&index)));
            }
        }
        Ok(Self { folder })
    }

    /// `git` with the copy as its index. A split index (a rare setting) is
    /// written whole into the copy, not as a new shared file in `.git`.
    /// Commands that only read skip writing the copy back where Git allows,
    /// since several read it at once and it's thrown away after.
    pub fn command(&self, worktree: &Path) -> Command {
        let mut cmd = command(worktree);
        cmd.env("GIT_INDEX_FILE", self.folder.path().join("index"))
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["-c", "core.splitIndex=false"]);
        cmd
    }
}

/// Where a worktree's index is, read from its `.git` without running Git:
/// `.git/index` in a main worktree, and in a linked one the index in the
/// folder its `.git` file points to. `None` when it's laid out otherwise,
/// for Git to answer.
fn index_path(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    let info = std::fs::symlink_metadata(&dot_git).ok()?;
    if info.is_dir() {
        return Some(dot_git.join("index"));
    }
    if !info.is_file() {
        return None;
    }
    // `gitdir: <path>`, absolute or relative to the worktree.
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let dir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if dir.is_empty() {
        return None;
    }
    let dir = worktree.join(dir);
    dir.is_dir().then(|| dir.join("index"))
}

/// Every file that differs from the compare point, committed or not, plus
/// new files Git doesn't ignore: the same set the Changes view shows.
pub fn changed_files(worktree: &Path, base: Option<&str>) -> Result<BTreeMap<PathBuf, FileStatus>> {
    // The new files don't wait for where the branch split.
    let index = PrivateIndex::of(worktree)?;
    let (compared, untracked) = std::thread::scope(|scope| {
        let untracked = scope.spawn(|| untracked_with(&mut index.command(worktree)));
        let compared = comparison(worktree, base);
        (
            compared,
            untracked.join().expect("listing new files panicked"),
        )
    });
    let (compared, untracked) = (compared?, untracked?);
    let args = [
        "diff",
        "--name-status",
        "-z",
        "--find-renames",
        "--no-ext-diff",
        "--end-of-options",
        &compared.point,
        "--",
    ];
    let (output, staged) = std::thread::scope(|scope| {
        let staged = scope.spawn(|| staged_names(&index, worktree, &compared));
        let output = execute(index.command(worktree).args(args), None, TIMEOUT);
        (
            output,
            staged.join().expect("reading staged names panicked"),
        )
    });
    let mut files = parse_name_status(&check(output?, &args)?);
    let staged_only: Vec<PathBuf> = staged?
        .into_iter()
        .filter(|path| !files.contains_key(path))
        .collect();
    for path in staged_only {
        files.insert(path, FileStatus::Staged);
    }
    for path in untracked {
        let status = if files.contains_key(&path) {
            FileStatus::StagedRemoval
        } else {
            FileStatus::Untracked
        };
        files.insert(path, status);
    }
    Ok(files)
}

/// Every file whose staged version differs from the compare point, renames
/// by their new name. Those the disk diff doesn't show are an edit staged,
/// then undone on disk: comparing the disk with the base shows nothing for
/// them, but `git commit` would still commit the staged edit, so they're
/// listed on their own.
pub fn staged_names(
    index: &PrivateIndex,
    worktree: &Path,
    compared: &Comparison,
) -> Result<Vec<PathBuf>> {
    // The index against a commit reads no files and writes nothing.
    let args = [
        "diff",
        "--cached",
        "--name-only",
        "-z",
        // Renamed as the disk diff renames, so a rename's old name
        // isn't taken for a file of its own.
        "--find-renames",
        "--end-of-options",
        &compared.point,
        "--",
    ];
    let staged = check(
        execute(index.command(worktree).args(args), None, TIMEOUT)?,
        &args,
    )?;
    Ok(nul_fields(&staged).map(path_from_bytes).collect())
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
    untracked_with(&mut command(worktree))
}

pub fn untracked_with(cmd: &mut Command) -> Result<Vec<PathBuf>> {
    let args = ["ls-files", "--others", "--exclude-standard", "-z"];
    let output = check(execute(cmd.args(args), None, TIMEOUT)?, &args)?;
    Ok(nul_fields(&output)
        // A trailing slash marks a nested repository, not a file.
        .filter(|f| !f.ends_with(b"/"))
        .map(path_from_bytes)
        .collect())
}

/// Every file in `worktree` that Git doesn't ignore, relative to it, sorted:
/// tracked files still on disk, and new ones. Submodules, which are folders,
/// are left out.
pub fn files(worktree: &Path) -> Result<Vec<PathBuf>> {
    // `--stage` gives each tracked file's mode, to tell submodules apart.
    let tracked = run_bytes(worktree, &["ls-files", "--stage", "-t", "-z"])?;
    let deleted = run_bytes(worktree, &["ls-files", "--deleted", "-z"])?;
    let deleted: HashSet<&[u8]> = nul_fields(&deleted).collect();
    let mut files: Vec<PathBuf> = nul_fields(&tracked)
        .filter_map(|record| {
            // `<mode> <id> <stage>\t<path>`
            let tab = record.iter().position(|&b| b == b'\t')?;
            let (info, path) = (&record[..tab], &record[tab + 1..]);
            if info.get(2..)?.starts_with(b"160000 ") || deleted.contains(path) {
                return None;
            }
            let path = path_from_bytes(path);
            (!info.starts_with(b"S ") || std::fs::symlink_metadata(worktree.join(&path)).is_ok())
                .then_some(path)
        })
        .chain(untracked_files(worktree)?)
        .collect();
    // A file with a merge conflict is listed once per side.
    files.sort();
    files.dedup();
    Ok(files)
}

/// A commit, as the history list shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub id: String,
    /// The id as Git abbreviates it: as short as stays unique.
    pub short: String,
    pub author: String,
    /// When it was written, in seconds since 1970.
    pub time: i64,
    /// The message's first line.
    pub subject: String,
}

/// Up to `count` commits of the history that ends at `start`, newest first,
/// after leaving out the `skip` newest; and whether older ones are left.
/// Every page comes from the same `start`, so a commit made between two
/// pages doesn't shift the second.
pub fn log(worktree: &Path, start: &str, skip: usize, count: usize) -> Result<(Vec<Commit>, bool)> {
    let skip = format!("--skip={skip}");
    // One more than asked for says whether there are more.
    let max = format!("--max-count={}", count + 1);
    let output = run(
        worktree,
        &[
            "log",
            "--no-color",
            "--no-show-signature",
            // Fields can't hold a NUL, and `%s` is one line.
            "--format=%H%x00%h%x00%aN%x00%at%x00%s",
            &skip,
            &max,
            start,
            "--",
        ],
    )?;
    let mut commits: Vec<Commit> = output.lines().filter_map(parse_commit).collect();
    let more = commits.len() > count;
    commits.truncate(count);
    Ok((commits, more))
}

fn parse_commit(line: &str) -> Option<Commit> {
    let mut fields = line.splitn(5, '\0');
    let (id, short, author, time, subject) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    Some(Commit {
        id: id.to_string(),
        short: short.to_string(),
        author: author.to_string(),
        time: time.parse().ok()?,
        subject: subject.to_string(),
    })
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
        let output = execute(&mut cmd, None, TIMEOUT)?;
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
    execute(command(dir).args(args), Some(input), TIMEOUT)
}

/// The contents of the blobs no bigger than `max` bytes each, by id, with
/// one `cat-file` asking their sizes and one reading them, however many
/// there are. Blobs past `total` bytes in all, and others too big, are left
/// out. Each is read straight into its place, never held twice.
pub fn read_blobs(
    repo: &Path,
    ids: &[String],
    max: u64,
    total: u64,
) -> Result<HashMap<String, Vec<u8>>> {
    let mut blobs = HashMap::new();
    let mut unique: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for id in ids {
        if seen.insert(id.as_str()) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(blobs);
    }
    let lines = |ids: &[&str]| -> Vec<u8> {
        ids.iter()
            .flat_map(|id| [id.as_bytes(), b"\n"])
            .flatten()
            .copied()
            .collect()
    };
    let args = [
        "cat-file",
        "--batch-check=%(objectname) %(objecttype) %(objectsize)",
    ];
    let sizes = check(output_with_input(repo, &args, lines(&unique))?, &args)?;
    let mut budget = total;
    let small: Vec<&str> = String::from_utf8_lossy(&sizes)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split(' ');
            let (id, kind, size) = (parts.next()?, parts.next()?, parts.next()?);
            let size: u64 = size.parse().ok()?;
            let fits = kind == "blob" && size <= max && size <= budget;
            budget -= if fits { size } else { 0 };
            fits.then(|| seen.get(id).copied()).flatten()
        })
        .collect();
    if small.is_empty() {
        return Ok(blobs);
    }
    let args = ["cat-file", "--batch"];
    let mut cmd = command(repo);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (process, pipes) = Guarded::spawn(&mut cmd, TIMEOUT)?;
    let input = lines(&small);
    let writer = pipes.stdin.map(|stdin| write_on_thread(stdin, input));
    let errors = read_on_thread(pipes.stderr.context("no stderr for git")?);
    let stdout = pipes.stdout.context("no stdout for git")?;
    let mut reader = io::BufReader::new(TimedReader::new(stdout, process.deadline));
    // Each is `<id> blob <size>\n`, the contents, and `\n`.
    let mut header = String::new();
    loop {
        header.clear();
        if std::io::BufRead::read_line(&mut reader, &mut header)? == 0 {
            break;
        }
        let mut parts = header.trim_end().split(' ');
        let (Some(id), Some(_), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            break;
        };
        let Ok(size) = size.parse::<usize>() else {
            break;
        };
        let mut contents = vec![0; size];
        reader.read_exact(&mut contents)?;
        let mut newline = [0];
        let _ = reader.read_exact(&mut newline);
        blobs.insert(id.to_string(), contents);
    }
    if let Some(writer) = writer {
        process.receive(&writer)?;
    }
    let stderr = process.receive(&errors)??;
    let status = process.wait()?;
    check(
        Output {
            status,
            stdout: Vec::new(),
            stderr,
        },
        &args,
    )?;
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
            .0
            .into_iter()
            .map(|b| (b.name.clone(), b.is_remote()))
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

    /// A clone of `repo` as `name`, beside it, with `repo` as `origin`.
    fn clone_of(repo: &Path, name: &str) -> PathBuf {
        let clone = repo.with_file_name(name);
        git(
            repo.parent().unwrap(),
            &[
                "clone",
                "-q",
                repo.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        clone
    }

    #[test]
    fn a_remembered_default_branch_that_is_gone_is_passed_over() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "-m", "main", "master"]);
        let clone = clone_of(&repo, "clone");
        assert_eq!(detect_base(&clone).as_deref(), Some("origin/master"));
        // Upstream renames master to main; a pruning fetch leaves
        // origin/HEAD naming a branch that's gone.
        git(&repo, &["branch", "-m", "master", "main"]);
        git(&clone, &["fetch", "-q", "--prune"]);
        git(&clone, &["branch", "-q", "-m", "master", "old"]);
        assert_eq!(detect_base(&clone).as_deref(), Some("origin/main"));
    }

    fn empty_commit(dir: &Path, message: &str) {
        git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    }

    fn head_of(dir: &Path, rev: &str) -> String {
        resolve(dir, rev).unwrap()
    }

    fn bases_of(repo: &Path) -> HashMap<PathBuf, WorktreeBase> {
        let worktrees = list_worktrees(repo).unwrap();
        worktree_bases(
            repo,
            &worktrees,
            Some("main"),
            common_dir(repo).ok().as_deref(),
            &mut Reflogs::default(),
        )
    }

    fn base_for(repo: &Path, path: &Path) -> WorktreeBase {
        let wanted = path.canonicalize().unwrap();
        bases_of(repo)
            .into_iter()
            .find(|(p, _)| p.canonicalize().ok().as_ref() == Some(&wanted))
            .map(|(_, base)| base)
            .unwrap()
    }

    #[test]
    fn a_new_worktree_records_the_branch_it_started_from() {
        let (dir, repo) = repo();
        git(&repo, &["branch", "release/2.0"]);
        let home = dir.path().join("worktrees");
        let created = create_worktree(&repo, &home, "fix", Some("refs/heads/release/2.0")).unwrap();
        assert_eq!(created.base_note, None);
        let base = base_for(&repo, &created.path);
        assert_eq!(base.base.as_deref(), Some("refs/heads/release/2.0"));
        assert_eq!(base.base.as_deref().map(short_ref), Some("release/2.0"));
        assert_eq!(base.commit, resolve(&repo, "release/2.0"));
        assert_eq!(base.note, None);

        // Later commits on release/2.0 move the base along.
        git(&repo, &["switch", "-q", "release/2.0"]);
        empty_commit(&repo, "on release");
        git(&repo, &["switch", "-q", "main"]);
        assert_eq!(
            base_for(&repo, &created.path).commit,
            resolve(&repo, "release/2.0")
        );

        // Renamed, the record goes with it.
        git(&created.path, &["branch", "-m", "fix", "fix2"]);
        assert_eq!(
            base_for(&repo, &created.path).base.as_deref(),
            Some("refs/heads/release/2.0")
        );

        // Deleted, it falls back with a note.
        git(&repo, &["branch", "-D", "release/2.0"]);
        let base = base_for(&repo, &created.path);
        assert_eq!(base.base.as_deref(), Some("main"));
        assert_eq!(base.commit, resolve(&repo, "main"));
        assert!(base.note.unwrap().contains("release/2.0 no longer exists"));

        // Started from a commit id, nothing is recorded.
        let commit = head_of(&repo, "main");
        let from_commit = create_worktree(&repo, &home, "pinned", Some(&commit)).unwrap();
        assert!(!recorded_bases(&repo).contains_key("pinned"));
        let _ = from_commit;
    }

    #[test]
    fn fetch_first_records_the_fresh_remote_branch_it_used() {
        let (dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        // Someone pushes to main; the clone's local main is now behind.
        empty_commit(&repo, "pushed by someone else");
        let fresh = fresh_start(&clone, "feat", Some("main")).unwrap();
        let created = fresh
            .create_worktree(&clone, &dir.path().join("worktrees"), "feat")
            .unwrap();
        let base = base_for(&clone, &created.path);
        assert_eq!(base.base.as_deref(), Some("refs/remotes/origin/main"));
        assert_eq!(head_of(&created.path, "HEAD"), head_of(&repo, "main"));
    }

    #[test]
    fn branches_made_elsewhere_use_the_reflog_then_the_project_base() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "dev"]);
        // `git branch feat dev` says "Created from dev" in feat's reflog.
        git(&repo, &["branch", "feat", "dev"]);
        let feat = worktree_path(&repo, "feat");
        add_worktree(&repo, &feat, "feat", None).unwrap();
        assert!(!recorded_bases(&repo).contains_key("feat"));
        assert_eq!(
            base_for(&repo, &feat).base.as_deref(),
            Some("refs/heads/dev")
        );

        // Made from a commit: nothing to go on, so the project's base.
        let commit = head_of(&repo, "main");
        git(&repo, &["branch", "loose", &commit]);
        let loose = worktree_path(&repo, "loose");
        add_worktree(&repo, &loose, "loose", None).unwrap();
        let base = base_for(&repo, &loose);
        assert_eq!(base.base.as_deref(), Some("main"));
        assert_eq!(base.note, None);

        // The main worktree, on main itself, is compared with main.
        assert_eq!(base_for(&repo, &repo).base.as_deref(), Some("main"));

        git(&repo, &["worktree", "remove", feat.to_str().unwrap()]);
        git(&repo, &["branch", "-D", "feat"]);
        git(&repo, &["branch", "feat", "main"]);
        add_worktree(&repo, &feat, "feat", None).unwrap();
        assert_eq!(
            base_for(&repo, &feat).base.as_deref(),
            Some("refs/heads/main")
        );
    }

    #[test]
    fn reftable_sources_follow_recreated_branches() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // Older Git versions don't support reftable.
        if run(
            &root,
            &["init", "-q", "-b", "main", "--ref-format=reftable"],
        )
        .is_err()
        {
            return;
        }
        git(&root, &["commit", "--allow-empty", "-qm", "first"]);
        git(&root, &["branch", "release"]);
        git(&root, &["branch", "feat", "release"]);
        git(&root, &["switch", "-q", "feat"]);
        let mut logs = Reflogs::default();
        let read = |logs: &mut Reflogs| {
            worktree_bases(
                &root,
                &list_worktrees(&root).unwrap(),
                None,
                Some(&root.join(".git")),
                logs,
            )[&root]
                .base
                .clone()
        };
        assert_eq!(read(&mut logs).as_deref(), Some("refs/heads/release"));
        assert!(logs.manifest.is_some());
        assert_eq!(read(&mut logs).as_deref(), Some("refs/heads/release"));
        git(&root, &["switch", "-q", "main"]);
        git(&root, &["branch", "-D", "feat"]);
        git(&root, &["branch", "feat", "main"]);
        git(&root, &["switch", "-q", "feat"]);
        assert_eq!(read(&mut logs).as_deref(), Some("refs/heads/main"));
    }

    #[test]
    fn reflog_entries_that_name_no_branch_are_ignored() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "a"]);
        let commit = head_of(&repo, "main");
        git(&repo, &["branch", "c", &commit]);
        git(&repo, &["branch", "b", "a"]);
        let mut logs = Reflogs::default();
        let branches = ["b".into(), "c".into()];
        logs.refresh(&repo, &branches, Some(vec![1]));
        assert_eq!(logs.sources["c"], None);
        assert_eq!(logs.sources["b"].as_deref(), Some("a"));
        git(&repo, &["branch", "-D", "b"]);
        git(&repo, &["branch", "b", "main"]);
        logs.refresh(&repo, &branches, Some(vec![2]));
        assert_eq!(logs.sources["b"].as_deref(), Some("main"));
    }

    #[test]
    fn fetch_first_updates_a_remote_start() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        empty_commit(&repo, "pushed by someone else");
        let fresh = fresh_start(&clone, "feat", Some("origin/main")).unwrap();
        assert_eq!(fresh.note, None);
        let path = fresh
            .create_worktree(&clone, &repo.with_file_name("worktrees"), "feat")
            .unwrap()
            .path;
        assert_eq!(head_of(&path, "HEAD"), head_of(&repo, "main"));
    }

    #[test]
    fn fetch_first_keeps_its_commit_and_checkout_after_another_fetch() {
        let (dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        let base = head_of(&repo, "main");
        let fresh = fresh_start(&clone, "feat", Some("origin/main")).unwrap();

        empty_commit(&repo, "new main");
        git(&repo, &["switch", "-qc", "feat"]);
        empty_commit(&repo, "new feat");
        git(&clone, &["fetch", "-q", "origin"]);

        let path = fresh
            .create_worktree(&clone, &dir.path().join("worktrees"), "feat")
            .unwrap()
            .path;
        assert_eq!(head_of(&path, "HEAD"), base);
        assert!(resolve(&path, "@{upstream}").is_none());
    }

    #[test]
    fn fetch_first_compares_a_local_start_with_its_remote() {
        // Behind: the remote's is used, and the local branch stays put.
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        let before = head_of(&clone, "main");
        empty_commit(&repo, "theirs");
        let fresh = fresh_start(&clone, "feat", Some("main")).unwrap();
        assert_eq!(
            fresh.start.as_deref(),
            Some(head_of(&repo, "main").as_str())
        );
        assert!(fresh.note.unwrap().contains("1 commit behind"));
        assert_eq!(head_of(&clone, "main"), before);

        // Ahead: the local branch already has everything.
        let (_dir, repo) = super::tests::repo();
        let clone = clone_of(&repo, "clone");
        empty_commit(&clone, "mine");
        empty_commit(&clone, "mine too");
        let fresh = fresh_start(&clone, "feat", Some("main")).unwrap();
        assert_eq!(
            fresh.start.as_deref(),
            Some(head_of(&clone, "main").as_str())
        );
        assert!(
            fresh
                .note
                .unwrap()
                .contains("2 commits that aren't on origin")
        );

        // Both moved: it stops rather than leave out either side.
        empty_commit(&repo, "theirs");
        let error = fresh_start(&clone, "feat", Some("main")).unwrap_err();
        assert!(format!("{error:#}").contains("both moved"), "{error:#}");

        // Same: nothing to say.
        let (_dir, repo) = super::tests::repo();
        let clone = clone_of(&repo, "clone");
        let fresh = fresh_start(&clone, "feat", Some("main")).unwrap();
        assert_eq!(
            fresh,
            FreshStart {
                start: Some(head_of(&clone, "main")),
                base: Some("refs/heads/main".into()),
                checkout: Checkout::New,
                note: None
            }
        );
    }

    #[test]
    fn fetch_first_says_when_a_branch_is_gone_or_unreachable() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "dev"]);
        let clone = clone_of(&repo, "clone");
        git(&clone, &["branch", "-q", "--track", "dev", "origin/dev"]);
        git(&clone, &["branch", "-q", "solo"]);
        git(&repo, &["branch", "-q", "-D", "dev"]);

        // A remote start that's gone can't be "the latest": an error.
        let error = fresh_start(&clone, "feat", Some("origin/dev")).unwrap_err();
        assert!(
            format!("{error:#}").contains("isn't on origin anymore"),
            "{error:#}"
        );
        // A local start whose remote branch is gone is still there.
        let fresh = fresh_start(&clone, "feat", Some("dev")).unwrap();
        assert_eq!(fresh.start.as_deref(), Some("dev"));
        assert!(fresh.note.unwrap().contains("isn't on origin anymore"));
        // A branch that was never pushed has nothing to fetch.
        let fresh = fresh_start(&clone, "feat", Some("solo")).unwrap();
        assert!(fresh.note.unwrap().contains("isn't on a remote"));

        // Offline, or the remote moved: an error with Git's reason.
        let missing = repo.with_file_name("nowhere");
        git(
            &clone,
            &["remote", "set-url", "origin", missing.to_str().unwrap()],
        );
        let error = fresh_start(&clone, "feat", Some("origin/main")).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("Couldn't reach origin"), "{text}");
        // Git's reason, not its advice, and no doubled period.
        assert!(
            text.contains("does not appear to be a git repository"),
            "{text}"
        );
        assert!(!text.contains(".."), "{text}");
        assert!(text.contains("uncheck"), "{text}");
        // A bad name is refused before anything goes over the network.
        let error = fresh_start(&clone, "bad name", Some("origin/main")).unwrap_err();
        assert!(format!("{error:#}").contains("isn't a valid branch name"));
    }

    #[test]
    fn fetch_first_follows_the_remotes_refspecs() {
        // origin/dev is set up to hold the server's main, not its dev.
        let (_dir, repo) = repo();
        git(&repo, &["branch", "dev"]);
        let clone = clone_of(&repo, "clone");
        git(&clone, &["config", "--unset-all", "remote.origin.fetch"]);
        git(
            &clone,
            &[
                "config",
                "remote.origin.fetch",
                "+refs/heads/main:refs/remotes/origin/dev",
            ],
        );
        git(&clone, &["fetch", "-q", "origin"]);
        git(&repo, &["checkout", "-q", "dev"]);
        empty_commit(&repo, "only on dev");
        git(&repo, &["checkout", "-q", "main"]);
        empty_commit(&repo, "new on main");

        let fresh = fresh_start(&clone, "feat", Some("origin/dev")).unwrap();
        let start = fresh.start.unwrap();
        assert_eq!(head_of(&clone, &start), head_of(&repo, "main"));
        assert_eq!(head_of(&clone, "origin/dev"), head_of(&repo, "main"));
    }

    #[test]
    fn fetch_first_respects_exact_and_wildcard_refspec_exclusions() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "cached"]);
        let clone = clone_of(&repo, "clone");
        git(&repo, &["branch", "private/topic"]);
        for exclusion in ["^refs/heads/cached", "^refs/heads/private/*"] {
            git(
                &clone,
                &["config", "--add", "remote.origin.fetch", exclusion],
            );
        }
        let cached = head_of(&clone, "origin/cached");
        git(&repo, &["switch", "-q", "cached"]);
        empty_commit(&repo, "new cached");

        for (branch, start) in [
            ("feat", "origin/cached"),
            ("cached", "origin/main"),
            ("private/topic", "origin/main"),
        ] {
            let error = fresh_start(&clone, branch, Some(start)).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("excluded by origin's fetch settings")
            );
        }
        assert_eq!(head_of(&clone, "origin/cached"), cached);
        assert!(resolve(&clone, "refs/remotes/origin/private/topic").is_none());
    }

    #[test]
    fn fetch_first_rejects_a_shallow_remote_update_that_git_skips() {
        let (dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        let before = head_of(&clone, "origin/main");
        empty_commit(&repo, "second");
        empty_commit(&repo, "third");
        let shallow = dir.path().join("shallow");
        git(
            &repo,
            &[
                "clone",
                "-q",
                "--no-local",
                "--depth=1",
                repo.to_str().unwrap(),
                shallow.to_str().unwrap(),
            ],
        );
        git(
            &clone,
            &["remote", "set-url", "origin", shallow.to_str().unwrap()],
        );

        let error = fresh_start(&clone, "feat", Some("origin/main")).unwrap_err();
        assert!(error.to_string().contains("shallow roots"), "{error:#}");
        assert_eq!(head_of(&clone, "origin/main"), before);
    }

    /// The command copied when a commit fails makes the same commit, with
    /// the message exactly as the app would have sent it.
    #[cfg(unix)]
    #[test]
    fn the_commit_command_commits_the_same_message() {
        let (_dir, repo) = repo();
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        // Kept byte for byte, so a newline added on the way would show.
        git(&repo, &["config", "commit.cleanup", "verbatim"]);
        let message =
            "  indented first line, it's \"quoted\", café\n\n\tbody with $HOME and `ticks`";
        // The message as stored: what follows the commit's headers.
        let body = |repo: &Path| {
            let raw = run_bytes(repo, &["cat-file", "commit", "HEAD"]).unwrap();
            let at = raw.windows(2).position(|w| w == b"\n\n").unwrap();
            String::from_utf8(raw[at + 2..].to_vec()).unwrap()
        };

        std::fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "a.txt"]);
        commit(&repo, message).unwrap();
        let in_app = body(&repo);

        std::fs::write(repo.join("b.txt"), "b").unwrap();
        git(&repo, &["add", "b.txt"]);
        let command = posix_commit_command(&repo, message);
        let ran = Command::new("sh").arg("-c").arg(&command).output().unwrap();
        assert!(
            ran.status.success(),
            "{}",
            String::from_utf8_lossy(&ran.stderr)
        );
        assert_eq!(in_app, message);
        assert_eq!(body(&repo), in_app);
    }

    /// PowerShell writes the message to a UTF-8 file from a literal
    /// here-string; one that would end the here-string goes as a quoted
    /// argument.
    #[test]
    fn the_commit_command_suits_powershell() {
        let dir = Path::new(r"C:\Users\o'neil\app");
        assert_eq!(
            powershell_commit_command(dir, "it's \"café\"\nbody"),
            "$f = New-TemporaryFile; [IO.File]::WriteAllText($f, @'\nit's \"café\"\nbody\n'@); \
             git -C 'C:\\Users\\o''neil\\app' commit -F $f; Remove-Item $f"
        );
        assert_eq!(
            powershell_commit_command(dir, "a\n'@ b"),
            "git -C 'C:\\Users\\o''neil\\app' commit -m 'a\n''@ b'"
        );
    }

    #[test]
    fn fetch_first_opens_a_branch_pushed_since_the_last_fetch() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        git(&repo, &["branch", "dev"]);
        git(&repo, &["checkout", "-q", "dev"]);
        empty_commit(&repo, "theirs on dev");

        let fresh = fresh_start(&clone, "dev", Some("origin/main")).unwrap();
        assert!(
            fresh
                .note
                .as_deref()
                .unwrap()
                .contains("tracking origin/dev")
        );
        let home = repo.with_file_name("worktrees");
        let path = fresh.create_worktree(&clone, &home, "dev").unwrap().path;
        assert_eq!(head_of(&path, "HEAD"), head_of(&repo, "dev"));
        let upstream = run(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]).unwrap();
        assert_eq!(upstream.trim(), "origin/dev");

        // Typed as listed, origin/dev, before any fetch has seen it.
        let (_dir, repo) = super::tests::repo();
        let clone = clone_of(&repo, "clone");
        git(&repo, &["branch", "dev"]);
        let fresh = fresh_start(&clone, "origin/dev", Some("origin/main")).unwrap();
        assert_eq!(
            fresh.checkout,
            Checkout::Track {
                branch: "dev".into(),
                upstream: "origin/dev".into()
            }
        );
        // And one that isn't there is still refused.
        let error = fresh_start(&clone, "origin/nope", Some("origin/main")).unwrap_err();
        assert!(
            format!("{error:#}").contains("has no branch nope"),
            "{error:#}"
        );
    }

    #[test]
    fn fetch_first_tracks_a_renamed_remote_branch_as_mapped() {
        // The server's dev is kept as origin/alias.
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        git(&clone, &["config", "--unset-all", "remote.origin.fetch"]);
        git(
            &clone,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/dev:refs/remotes/origin/alias",
            ],
        );
        git(
            &clone,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
        );
        git(&repo, &["branch", "dev"]);
        git(&repo, &["checkout", "-q", "dev"]);
        empty_commit(&repo, "on dev");

        let fresh = fresh_start(&clone, "dev", Some("main")).unwrap();
        assert!(
            fresh
                .note
                .as_deref()
                .unwrap()
                .contains("tracking origin/alias")
        );
        let home = repo.with_file_name("worktrees");
        let path = fresh.create_worktree(&clone, &home, "dev").unwrap().path;
        assert_eq!(head_of(&path, "HEAD"), head_of(&repo, "dev"));
        let upstream = run(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]).unwrap();
        assert_eq!(upstream.trim(), "origin/alias");
    }

    #[test]
    fn fetch_first_writes_only_the_remote_tracking_ref_it_names() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        // A config that also copies the server's main into a local branch,
        // and a short source, which Git reads as refs/heads/main.
        git(&clone, &["branch", "-q", "local-copy"]);
        let before = head_of(&clone, "local-copy");
        git(&clone, &["config", "--unset-all", "remote.origin.fetch"]);
        git(
            &clone,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+main:refs/remotes/origin/main",
            ],
        );
        git(
            &clone,
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/heads/local-copy",
            ],
        );
        empty_commit(&repo, "new on main");

        let fresh = fresh_start(&clone, "feat", Some("origin/main")).unwrap();
        assert_eq!(fresh.note, None);
        assert_eq!(head_of(&clone, "origin/main"), head_of(&repo, "main"));
        assert_eq!(head_of(&clone, "local-copy"), before);
    }

    #[test]
    fn fetch_first_understands_full_and_symbolic_starts() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        empty_commit(&repo, "new on main");
        for start in ["refs/remotes/origin/main", "origin/HEAD", "origin"] {
            let fresh = fresh_start(&clone, "feat", Some(start)).unwrap();
            assert_eq!(fresh.note, None, "{start}");
            let start = fresh.start.unwrap();
            assert_eq!(head_of(&clone, &start), head_of(&repo, "main"));
        }

        // A tag with a remote branch's name doesn't confuse tracking it.
        let (_dir, repo) = super::tests::repo();
        git(&repo, &["branch", "dev"]);
        let clone = clone_of(&repo, "clone");
        git(&clone, &["tag", "origin/dev"]);
        fresh_start(&clone, "dev", None).unwrap();
    }

    #[test]
    fn the_dialog_names_the_remote_that_is_fetched() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        git(
            &clone,
            &["remote", "add", "upstream", repo.to_str().unwrap()],
        );
        git(&clone, &["fetch", "-q", "upstream"]);
        git(
            &clone,
            &["branch", "-q", "--set-upstream-to", "upstream/main", "main"],
        );
        let (branches, remotes) = branches(&clone).unwrap();
        let remote = fetch_remote(&branches, &remotes, Some(&Checkout::New), Some("main"));
        assert_eq!(remote.as_deref(), Some("upstream"));
        let remote = fetch_remote(
            &branches,
            &remotes,
            Some(&Checkout::New),
            Some("origin/main"),
        );
        assert_eq!(remote.as_deref(), Some("origin"));
    }

    #[test]
    fn fetch_first_updates_a_remote_branch_before_tracking_it() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "dev"]);
        let clone = clone_of(&repo, "clone");
        git(&repo, &["checkout", "-q", "dev"]);
        empty_commit(&repo, "new on dev");
        fresh_start(&clone, "dev", None).unwrap();
        assert_eq!(head_of(&clone, "origin/dev"), head_of(&repo, "dev"));
    }

    #[test]
    fn remote_branches_are_checked_out_tracking_them() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "develop"]);
        let clone = clone_of(&repo, "clone");
        // A second remote with the same branch, as in a fork.
        git(
            &clone,
            &["remote", "add", "upstream", repo.to_str().unwrap()],
        );
        git(&clone, &["fetch", "-q", "upstream"]);

        let path = worktree_path(&clone, "develop");
        add_worktree(&clone, &path, "develop", Some("main")).unwrap();
        let upstream = run(&path, &["rev-parse", "--abbrev-ref", "@{upstream}"]).unwrap();
        assert_eq!(upstream.trim(), "origin/develop");

        // Typed as listed: the remote branch, not a new local one with
        // that name hiding it.
        let (_dir2, repo2) = super::tests::repo();
        git(&repo2, &["branch", "fix"]);
        let clone2 = clone_of(&repo2, "clone2");
        let path = worktree_path(&clone2, "origin/fix");
        add_worktree(&clone2, &path, "origin/fix", Some("main")).unwrap();
        assert!(!ref_exists(&clone2, "refs/heads/origin/fix"));
        let branch = run(&path, &["branch", "--show-current"]).unwrap();
        assert_eq!(branch.trim(), "fix");
        // And a new branch named like a remote's is refused.
        let error =
            add_worktree(&clone2, &worktree_path(&clone2, "x"), "origin/new", None).unwrap_err();
        assert!(
            format!("{error:#}").contains("would hide origin"),
            "{error:#}"
        );
    }

    #[test]
    fn repository_variables_are_gits_own_list() {
        let listed = run(Path::new("."), &["rev-parse", "--local-env-vars"]).unwrap();
        let mut listed: Vec<&str> = listed.lines().collect();
        let mut ours = REPOSITORY_VARIABLES.to_vec();
        listed.sort();
        ours.sort();
        assert_eq!(ours, listed);
        // And every Git Heatblast runs goes without them.
        let cmd = command(Path::new("."));
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for name in REPOSITORY_VARIABLES {
            assert!(removed.iter().any(|r| r == name), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stuck_command_is_stopped() {
        let started = std::time::Instant::now();
        let error = execute(
            Command::new("sleep").arg("30"),
            None,
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(format!("{error}").contains("was stopped"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        // One that finishes in time isn't.
        let out = execute(Command::new("echo").arg("hi"), None, Duration::from_secs(5)).unwrap();
        assert_eq!(out.stdout, b"hi\n");
    }

    #[cfg(unix)]
    #[test]
    fn the_deadline_stays_armed_after_output_closes() {
        let error = execute(
            Command::new("sh").args(["-c", "exec >/dev/null 2>/dev/null; sleep 1"]),
            None,
            Duration::from_millis(50),
        )
        .unwrap_err();
        assert!(
            error
                .downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::TimedOut)
        );
    }

    #[test]
    fn staged_temporary_contents_stay_out_of_git() {
        let (_dir, repo) = repo();
        let staging = private_staging(&repo, Staging::Save).unwrap();
        std::fs::write(staging.path().join("fixture"), "dummy value").unwrap();
        assert!(untracked_files(&repo).unwrap().is_empty());
    }

    /// Staging beside the file, as when the Git folder is on another volume
    /// or inside the checkout, is hidden by rules in `info/exclude`.
    #[test]
    fn staging_outside_the_git_folder_is_excluded_first() {
        let (_dir, repo) = repo();
        git(&repo, &["init", "-q", "--separate-git-dir", "metadata"]);
        std::fs::create_dir(repo.join("src")).unwrap();
        let visible = |repo: &Path| {
            untracked_files(repo)
                .unwrap()
                .iter()
                .any(|path| path.to_string_lossy().contains(".heatblast-"))
        };
        for kind in [Staging::Save, Staging::Copy] {
            let staging = private_staging(&repo.join("src"), kind).unwrap();
            assert!(
                staging
                    .path()
                    .starts_with(repo.join("src").canonicalize().unwrap())
            );
            std::fs::write(staging.path().join("fixture"), "dummy value").unwrap();
            assert!(!visible(&repo), "{kind:?}");
        }
        // The rules are added once.
        let exclude = std::fs::read_to_string(repo.join("metadata/info/exclude")).unwrap();
        assert_eq!(
            exclude.matches(".heatblast-save-*/").count(),
            1,
            "{exclude}"
        );

        // A rule of the worktree's own that un-ignores them wins: nothing is
        // staged where Git can see it.
        std::fs::write(repo.join(".gitignore"), "!.heatblast-save-*/\n").unwrap();
        assert!(private_staging(&repo.join("src"), Staging::Save).is_err());
        assert!(!visible(&repo));
    }

    #[test]
    fn sparse_checkout_omissions_are_not_search_results() {
        let (_dir, repo) = repo();
        std::fs::create_dir_all(repo.join("selected")).unwrap();
        std::fs::create_dir_all(repo.join("omitted")).unwrap();
        std::fs::write(repo.join("selected/file"), "a").unwrap();
        std::fs::write(repo.join("omitted/file"), "b").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "add sparse fixture"]);
        git(&repo, &["sparse-checkout", "set", "selected"]);
        let paths = files(&repo).unwrap();
        assert!(paths.contains(&PathBuf::from("selected/file")));
        assert!(!paths.contains(&PathBuf::from("omitted/file")));
    }

    #[test]
    fn long_lines_are_cut_as_they_stream() {
        let (_dir, repo) = repo();
        std::fs::write(
            repo.join("long.txt"),
            format!("{}\nshort\n", "x".repeat(10_000)),
        )
        .unwrap();
        let mut lines = Vec::new();
        stream_command(
            command(&repo).args(["show", "HEAD:README.md"]),
            &[],
            3,
            false,
            &mut |line, cut, _| lines.push((line.to_vec(), cut)),
        )
        .unwrap();
        assert_eq!(lines, [(b"hel".to_vec(), true)]);
        git(&repo, &["add", "long.txt"]);
        git(&repo, &["commit", "-qm", "long"]);
        let mut lines = Vec::new();
        stream_command(
            command(&repo).args(["show", "HEAD:long.txt"]),
            &[],
            100,
            true,
            &mut |line, cut, hash| lines.push((line.len(), cut, hash)),
        )
        .unwrap();
        // The cut line's hash is of all of it.
        let whole = crate::text::fnv1a(crate::text::FNV_START, "x".repeat(10_000).as_bytes());
        let short = crate::text::fnv1a(crate::text::FNV_START, b"short");
        assert_eq!(lines, [(100, true, whole), (5, false, short)]);
    }

    #[test]
    fn a_file_named_head_is_a_file() {
        let (_dir, repo) = repo();
        std::fs::write(repo.join("HEAD"), "x\n").unwrap();
        git(&repo, &["add", "HEAD"]);
        std::fs::write(repo.join("HEAD"), "y\n").unwrap();
        // No base, so the comparison is with HEAD, which is also a file.
        let files = changed_files(&repo, None).unwrap();
        assert_eq!(files.get(Path::new("HEAD")), Some(&FileStatus::Added));
    }

    #[test]
    fn a_linked_worktrees_index_is_traced_to_it() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        let path = listed_path(&repo, &path);
        let mut places = crate::watch::Places::default();
        places.add_worktree(&repo, &repo);
        places.add_worktree(&path, &repo);
        places.add_git_dir(&common_dir(&repo).unwrap(), &repo);
        let admin = run(&path, &["rev-parse", "--path-format=absolute", "--git-dir"]).unwrap();
        let admin = PathBuf::from(admin.trim());
        assert_eq!(
            places.classify(&admin.join("index")),
            Some(crate::watch::Change::Index {
                worktree: path.clone()
            })
        );
        assert_eq!(
            places.classify(&admin.join("HEAD")),
            Some(crate::watch::Change::Git {
                project: repo.clone()
            })
        );
        assert_eq!(
            places.classify(&repo.join(".git/index")),
            Some(crate::watch::Change::Index {
                worktree: repo.clone()
            })
        );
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

    #[test]
    fn history_comes_a_page_at_a_time_and_stays_put() {
        let (_dir, repo) = repo();
        for n in 2..=24 {
            git(
                &repo,
                &[
                    "commit",
                    "-q",
                    "--allow-empty",
                    "-m",
                    &format!("commit {n}"),
                ],
            );
        }
        git(
            &repo,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "日本語 \"quoted\" | last",
            ],
        );
        let start = resolve(&repo, "HEAD").unwrap();
        let (first, more) = log(&repo, &start, 0, 10).unwrap();
        assert!(more);
        assert_eq!(first.len(), 10);
        assert_eq!(first[0].subject, "日本語 \"quoted\" | last");
        assert_eq!(first[0].id, start);
        assert!(start.starts_with(&first[0].short) && first[0].short.len() >= 7);
        assert_eq!(first[0].author, "Test");
        assert!(first[0].time > 1_600_000_000);
        assert_eq!(first[1].subject, "commit 24");

        // A commit lands between pages; the next page carries on where the
        // first stopped.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "meanwhile"]);
        let (second, more) = log(&repo, &start, 10, 10).unwrap();
        assert!(more);
        assert_eq!(second[0].subject, "commit 15");
        let (third, more) = log(&repo, &start, 20, 10).unwrap();
        assert!(!more);
        let subjects: Vec<_> = third.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(
            subjects,
            ["commit 5", "commit 4", "commit 3", "commit 2", "first"]
        );
    }

    #[test]
    fn searchable_files_are_the_ones_git_would_show() {
        let (_dir, repo) = repo();
        std::fs::write(repo.join("gone.txt"), "x\n").unwrap();
        std::fs::create_dir(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/main.rs"), "fn main() {}\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "more"]);
        // A submodule, as Git records one: a commit where a folder would be.
        let commit = resolve(&repo, "HEAD").unwrap();
        git(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},sub"),
            ],
        );
        std::fs::remove_file(repo.join("gone.txt")).unwrap();
        std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(repo.join("new.txt"), "new\n").unwrap();
        let files = files(&repo).unwrap();
        let files: Vec<_> = files.iter().map(|p| crate::paths::display(p)).collect();
        assert_eq!(files, [".gitignore", "README.md", "new.txt", "src/main.rs"]);
    }
}
