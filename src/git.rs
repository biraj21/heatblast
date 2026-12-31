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
use std::sync::{Arc, OnceLock, mpsc};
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
    /// Why it's locked (`git worktree lock`), if it is: the reason given,
    /// or `""` for none.
    pub locked: Option<String>,
    pub prunable: bool,
}

impl WorktreeEntry {
    /// What to call this worktree in the UI.
    pub fn label(&self) -> String {
        match (&self.branch, &self.head) {
            (Some(branch), _) => branch.clone(),
            (None, Some(head)) => format!("detached {}", head.get(..7).unwrap_or(head)),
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

/// The locale categories `LC_ALL` sets, apart from `LC_MESSAGES`: the
/// POSIX ones and glibc's own. Setting one a system lacks does nothing.
const LOCALE_CATEGORIES: &[&str] = &[
    "LC_CTYPE",
    "LC_COLLATE",
    "LC_NUMERIC",
    "LC_TIME",
    "LC_MONETARY",
    "LC_PAPER",
    "LC_NAME",
    "LC_ADDRESS",
    "LC_TELEPHONE",
    "LC_MEASUREMENT",
    "LC_IDENTIFICATION",
];

/// Makes Git's messages English, as Heatblast reads some of them ("not a
/// git repository", "index.lock': File exists", "Binary files"), leaving
/// every other part of the locale as inherited. In particular the
/// character set (`LC_CTYPE`) stays, so a hook printing UTF-8, and the
/// programs it runs, work as in a terminal.
///
/// gettext takes messages' language from `LANGUAGE`, unless the messages
/// locale is "C", which ignores it; that locale comes from `LC_ALL`, else
/// `LC_MESSAGES`, else `LANG`. So `LC_MESSAGES=C`, and an inherited
/// `LC_ALL`, which would override it, is replaced by its value for each
/// other category. `inherited` reads the environment Git would inherit.
fn english_messages(cmd: &mut Command, inherited: impl Fn(&str) -> Option<OsString>) {
    if let Some(all) = inherited("LC_ALL").filter(|value| !value.is_empty()) {
        cmd.env_remove("LC_ALL");
        for name in LOCALE_CATEGORIES {
            cmd.env(name, &all);
        }
    }
    cmd.env("LC_MESSAGES", "C").env_remove("LANGUAGE");
}

pub fn command(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for name in REPOSITORY_VARIABLES {
        cmd.env_remove(name);
    }
    english_messages(&mut cmd, |name| std::env::var_os(name));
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

/// How long background refreshes leave a folder alone after its Git ran
/// out of time: 2 minutes, doubling each time it happens again, up to 30.
/// A Git stuck on a network share that stopped answering can't even be
/// killed, and the 30 s poll would otherwise start another every time,
/// each one a process and threads that never go away.
const BACKOFF_FIRST: Duration = Duration::from_secs(2 * 60);
const BACKOFF_MOST: Duration = Duration::from_secs(30 * 60);

/// Folders whose Git ran out of time, and until when they're left alone.
#[derive(Default)]
struct Stalls(HashMap<PathBuf, Stall>);

struct Stall {
    /// How many times in a row it ran out of time.
    times: u32,
    until: Instant,
    /// The Git commands that ran out of time there (`status`) and haven't
    /// finished since. Another one finishing says nothing: on a slow disk
    /// `rev-parse` answers at once while `status` hangs.
    commands: HashSet<String>,
}

impl Stalls {
    /// Notes that `command` in `dir` ran out of time at `now`. Returns how
    /// long the folder is now left alone, unless it already was: several
    /// commands of one refresh time out together, and count once.
    fn timed_out(&mut self, dir: &Path, command: &str, now: Instant) -> Option<Duration> {
        let stall = self.0.entry(dir.to_path_buf()).or_insert(Stall {
            times: 0,
            until: now,
            commands: HashSet::new(),
        });
        // In a folder that's stuck, the next refresh runs out of time too,
        // soon after the wait. This one is trouble of its own: what ran out
        // of time before may be a command that was only ever run once.
        if now.saturating_duration_since(stall.until) > BACKOFF_MOST {
            stall.times = 0;
            stall.commands.clear();
        }
        stall.commands.insert(command.to_string());
        if now < stall.until {
            return None;
        }
        stall.times = stall.times.saturating_add(1);
        let doublings = stall.times.saturating_sub(1).min(5);
        let wait = BACKOFF_FIRST
            .saturating_mul(1 << doublings)
            .min(BACKOFF_MOST);
        stall.until = now + wait;
        Some(wait)
    }

    /// Notes that `command` in `dir` finished in time. Returns whether that
    /// ends the folder's wait: every command that ran out of time has now
    /// finished.
    fn answered(&mut self, dir: &Path, command: &str) -> bool {
        let Some(stall) = self.0.get_mut(dir) else {
            return false;
        };
        stall.commands.remove(command);
        stall.commands.is_empty() && self.0.remove(dir).is_some()
    }

    fn waiting(&self, dir: &Path, now: Instant) -> bool {
        self.0.get(dir).is_some_and(|stall| now < stall.until)
    }
}

static STALLS: std::sync::LazyLock<std::sync::Mutex<Stalls>> =
    std::sync::LazyLock::new(Default::default);

fn stalls() -> std::sync::MutexGuard<'static, Stalls> {
    STALLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Notes that Git's `command` ran out of time in `dir`, so background
/// refreshes of it wait a while (see [`BACKOFF_FIRST`]).
pub(crate) fn stalled(dir: &Path, command: &str) {
    let Some(wait) = stalls().timed_out(dir, command, Instant::now()) else {
        return;
    };
    log::warn!(
        "git {command} in {} didn't finish in {} s; background refreshes of it wait {} min",
        crate::paths::display(dir),
        TIMEOUT.as_secs(),
        wait.as_secs() / 60
    );
}

fn answered(dir: &Path, command: &str) {
    if stalls().answered(dir, command) {
        log::info!("Git in {} answers again", crate::paths::display(dir));
    }
}

/// Whether background refreshes should leave `dir` alone for now, because
/// Git there ran out of time lately. Commands the person asks for still
/// run, and the ones that ran out of time finishing ends the wait.
pub fn backing_off(dir: &Path) -> bool {
    stalls().waiting(dir, Instant::now())
}

/// Ends every wait [`backing_off`] reports, for a refresh the person asked for.
pub fn retry_stalled() {
    stalls().0.clear();
}

/// How long a wait on Git's pipes goes on once Git itself has exited.
/// Something Git started can still hold them: a hook's `indexer &` that
/// didn't redirect its output keeps them open for as long as it runs.
///
/// On Unix the thread reading a pipe takes exactly what Git left in it, then
/// says that's all (see [`until_readable`]), so this only bounds how long a
/// machine under heavy load may take to run that thread. Past it, reading
/// fails: output cut short must never pass for all of it.
///
/// Elsewhere there's no telling, so what's read later than this isn't taken
/// for Git's, and what hasn't come by then isn't waited for.
const AFTER_EXIT: Duration = if cfg!(unix) {
    Duration::from_secs(30)
} else {
    Duration::from_millis(1500)
};

/// How often a wait on Git's pipes looks whether Git has exited.
const EXIT_POLL: Duration = Duration::from_millis(50);

/// The child and all its I/O share one deadline. A helper can keep a pipe
/// open after Git exits, and Git can close its own pipes before exiting.
struct Guarded {
    /// Until Git has exited and been reaped.
    child: Option<Child>,
    /// Git's status, and when its exit was seen.
    exited: Option<(ExitStatus, Instant)>,
    #[cfg(windows)]
    job: Option<WindowsJob>,
    deadline: Instant,
    /// Tells the threads reading Git's pipes when it exited, or stopped
    /// being waited for.
    done: Arc<OnceLock<Instant>>,
    /// The folder Git was run in and which command it is, when running out
    /// of time there counts towards [`backing_off`].
    counted: Option<(PathBuf, String)>,
}

impl Guarded {
    fn spawn(cmd: &mut Command, timeout: Duration) -> Result<(Self, Pipes)> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            cmd.process_group(0);
        }
        // Only the usual deadline says the folder stopped answering; a push
        // or fetch runs out of time on the network, and a commit in its hooks.
        let counted = (timeout == TIMEOUT)
            .then(|| folder_and_command(cmd))
            .flatten();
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
                exited: None,
                #[cfg(windows)]
                job,
                deadline: Instant::now() + timeout,
                done: Arc::default(),
                counted,
            },
            pipes,
        ))
    }

    /// Notes Git's exit if it has happened, without waiting for it.
    fn poll_exit(&mut self) -> io::Result<()> {
        if self.exited.is_none()
            && let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait()?
        {
            self.child = None;
            let now = Instant::now();
            self.exited = Some((status, now));
            let _ = self.done.set(now);
            if let Some((dir, command)) = &self.counted {
                answered(dir, command);
            }
        }
        Ok(())
    }

    /// The error for running out of time, noting it for [`backing_off`].
    fn timed_out(&self) -> io::Error {
        if let Some((dir, command)) = &self.counted {
            stalled(dir, command);
        }
        timed_out()
    }

    /// The next thing `receiver` brings, waiting until the deadline while
    /// Git runs, and [`AFTER_EXIT`] once it has exited; then, where that's
    /// no error, `None`.
    ///
    /// Git's exit and the deadline are looked at before each wait, not only
    /// once nothing comes: something Git started that keeps printing would
    /// put that off for ever.
    fn receive<T>(&mut self, receiver: &mpsc::Receiver<T>) -> io::Result<Option<T>> {
        let started = Instant::now();
        loop {
            self.poll_exit()?;
            let now = Instant::now();
            let until = match self.exited {
                None if now >= self.deadline => return Err(self.timed_out()),
                None => self.deadline.min(now + EXIT_POLL),
                // Counted from when it's waited for: the caller may have
                // been busy with the piece before.
                Some((_, at)) => at.max(started) + AFTER_EXIT,
            };
            match receiver.recv_timeout(until.saturating_duration_since(now)) {
                Ok(value) => return Ok(Some(value)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                Err(mpsc::RecvTimeoutError::Timeout) if self.exited.is_none() => {}
                Err(mpsc::RecvTimeoutError::Timeout) if cfg!(unix) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "git finished, but its output couldn't be read in time",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => return Ok(None),
            }
        }
    }

    /// Everything Git wrote to a pipe read by [`read_bounded`].
    fn collect(&mut self, pieces: &mpsc::Receiver<io::Result<Vec<u8>>>) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        while let Some(piece) = self.receive(pieces)? {
            let piece = piece?;
            if piece.is_empty() {
                break;
            }
            bytes.extend_from_slice(&piece);
        }
        Ok(bytes)
    }

    fn wait(mut self) -> Result<ExitStatus> {
        loop {
            self.poll_exit()?;
            if let Some((status, _)) = self.exited {
                return Ok(status);
            }
            let remaining = self.deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(self.timed_out().into());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
    }
}

/// The folder a command made by [`command`] runs in, which follows its
/// leading `-C`, and which Git command it is: the first argument after
/// Git's own options, of which `-c` takes a value.
fn folder_and_command(cmd: &Command) -> Option<(PathBuf, String)> {
    if cmd.get_program() != "git" {
        return None;
    }
    let mut args = cmd.get_args();
    let dir = match (args.next(), args.next()) {
        (Some(flag), Some(dir)) if flag == "-C" => PathBuf::from(dir),
        _ => return None,
    };
    while let Some(arg) = args.next() {
        if arg == "-c" {
            args.next();
        } else if !arg.as_encoded_bytes().starts_with(b"-") {
            return Some((dir, arg.to_string_lossy().into_owned()));
        }
    }
    None
}

/// How long a Git that's being stopped gets to finish on its own after
/// SIGTERM, which lets it remove its `index.lock`, before SIGKILL.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);

impl Drop for Guarded {
    fn drop(&mut self) {
        let _ = self.done.set(Instant::now());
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
pub(crate) fn exited(pid: libc::pid_t) -> bool {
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

/// Git's end of a pipe, for a thread to read.
#[cfg(unix)]
trait Pipe: io::Read + std::os::fd::AsRawFd + Send + 'static {}
#[cfg(unix)]
impl<T: io::Read + std::os::fd::AsRawFd + Send + 'static> Pipe for T {}
#[cfg(not(unix))]
trait Pipe: io::Read + Send + 'static {}
#[cfg(not(unix))]
impl<T: io::Read + Send + 'static> Pipe for T {}

fn read_on_thread(pipe: impl Pipe, process: &Guarded) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    read_bounded(pipe, process, u64::MAX)
}

/// Reads `pipe` on its own thread, in pieces as they come, for
/// [`Guarded::collect`]: an empty piece says that's all. Past `limit` bytes
/// it stops, with an error.
fn read_bounded(
    pipe: impl Pipe,
    process: &Guarded,
    limit: u64,
) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    let done = process.done.clone();
    read_pieces(pipe, limit, done, move |piece| send.send(piece).is_ok());
    receive
}

/// Waits until `pipe` has something to read, or has closed: `None`. Or, once
/// Git has exited, says how many bytes are in it: the last that Git wrote,
/// however long something it started keeps the pipe open and prints to it.
#[cfg(unix)]
fn until_readable(pipe: &impl Pipe, done: &OnceLock<Instant>) -> io::Result<Option<usize>> {
    let fd = pipe.as_raw_fd();
    loop {
        // Asked before the pipe is looked at, not after: what's in the pipe
        // then includes everything Git wrote.
        if done.get().is_some() {
            let mut waiting: libc::c_int = 0;
            // SAFETY: the pipe is open for the length of the call, which
            // writes one int.
            if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut waiting) } != 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(Some(usize::try_from(waiting).unwrap_or(0)));
        }
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one pollfd, open and writable for the length of the call.
        match unsafe { libc::poll(&mut poll, 1, EXIT_POLL.as_millis() as libc::c_int) } {
            0 => {}
            ready if ready > 0 => return Ok(None),
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }
}

/// Elsewhere a pipe can't be waited on this way, so it's just read, until
/// Git has been gone for [`AFTER_EXIT`].
#[cfg(not(unix))]
fn until_readable(_: &impl Pipe, done: &OnceLock<Instant>) -> io::Result<Option<usize>> {
    let over = done.get().is_some_and(|at| at.elapsed() > AFTER_EXIT);
    Ok(over.then_some(0))
}

/// Reads `pipe` on its own thread, handing each piece to `send` until it
/// closes or holds nothing more from a Git that's `done` (an empty piece),
/// fails, passes `limit` bytes, or `send` says no one is listening.
fn read_pieces(
    mut pipe: impl Pipe,
    limit: u64,
    done: Arc<OnceLock<Instant>>,
    send: impl Fn(io::Result<Vec<u8>>) -> bool + Send + 'static,
) {
    std::thread::spawn(move || {
        let mut buffer = vec![0; 1 << 16];
        let mut total: u64 = 0;
        // How much is left of what Git wrote, once it has exited.
        let mut left: Option<usize> = None;
        loop {
            if left.is_none() {
                left = match until_readable(&pipe, &done) {
                    Ok(left) => left,
                    Err(error) => {
                        send(Err(error));
                        break;
                    }
                };
            }
            if left == Some(0) {
                send(Ok(Vec::new()));
                // Something Git started may go on printing, and closing the
                // pipe would stop it: it's read, for nothing, until then.
                let _ = io::copy(&mut pipe, &mut io::sink());
                break;
            }
            let most = left.unwrap_or(usize::MAX).min(buffer.len());
            match pipe.read(buffer.get_mut(..most).unwrap_or_default()) {
                Ok(0) => {
                    send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    left = left.map(|left| left.saturating_sub(n));
                    total = total.saturating_add(n as u64);
                    if total > limit {
                        send(Err(io::Error::new(
                            io::ErrorKind::FileTooLarge,
                            "output too large for this operation",
                        )));
                        break;
                    }
                    let piece = buffer.get(..n).unwrap_or_default().to_vec();
                    if !send(Ok(piece)) {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    send(Err(error));
                    break;
                }
            }
        }
    });
}

/// Writes `input` to Git on its own thread, as Git may print before it has
/// read it all. It isn't waited for: Git reads what it wants, and how it
/// exits says how that went.
fn write_on_thread(mut pipe: std::process::ChildStdin, input: Vec<u8>) {
    std::thread::spawn(move || {
        let _ = pipe.write_all(&input);
    });
}

/// Git's standard output as it streams, within the process's deadline.
struct TimedReader<'a> {
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    current: io::Cursor<Vec<u8>>,
    process: &'a mut Guarded,
    eof: bool,
}

impl<'a> TimedReader<'a> {
    fn new(pipe: impl Pipe, process: &'a mut Guarded) -> Self {
        // A couple of pieces ahead at most, so a huge output isn't all
        // held at once.
        let (send, chunks) = mpsc::sync_channel(2);
        let done = process.done.clone();
        read_pieces(pipe, u64::MAX, done, move |piece| send.send(piece).is_ok());
        Self {
            chunks,
            current: io::Cursor::default(),
            process,
            eof: false,
        }
    }
}

impl io::Read for TimedReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.current.read(out)?;
        if n != 0 || out.is_empty() || self.eof {
            return Ok(n);
        }
        // Nothing (`None`) is the end too: see [`AFTER_EXIT`].
        let chunk = self
            .process
            .receive(&self.chunks)?
            .transpose()?
            .unwrap_or_default();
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
/// descendant inherits a pipe and outlives its parent. Such a descendant
/// isn't waited for once Git has exited.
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
    let (mut process, pipes) = Guarded::spawn(cmd, timeout)?;
    if let Some((stdin, input)) = pipes.stdin.zip(input) {
        write_on_thread(stdin, input);
    }
    let stdout = read_bounded(pipes.stdout.context("no stdout for git")?, &process, limit);
    let stderr = read_bounded(pipes.stderr.context("no stderr for git")?, &process, limit);
    let stdout = process.collect(&stdout)?;
    let stderr = process.collect(&stderr)?;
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
    let (mut process, pipes) = Guarded::spawn(cmd, TIMEOUT)?;
    let errors = read_on_thread(pipes.stderr.context("no stderr for git")?, &process);
    let stdout = pipes.stdout.context("no stdout for git")?;
    let mut reader = io::BufReader::with_capacity(1 << 16, TimedReader::new(stdout, &mut process));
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
    drop(reader);
    let stderr = process.collect(&errors)?;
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
                locked: None,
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
            b"locked" => entry.locked = Some(value.trim().to_string()),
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

/// The project a folder someone picked is of: its repository's main
/// worktree, or `None` for a plain folder, which is in no repository. One
/// Git can't read is an error, so a broken repository, or one another user
/// owns, is never taken for a plain folder.
pub fn project_at(path: &Path) -> Result<Option<PathBuf>> {
    let Err(error) = run(path, &["rev-parse", "--git-dir"]) else {
        return main_worktree(path).map(Some);
    };
    // Git says this of an empty or half-deleted `.git` too.
    let none = format!("{error:#}").contains("not a git repository (or any");
    if none && std::fs::symlink_metadata(path.join(".git")).is_err() {
        return Ok(None);
    }
    Err(error.context(format!(
        "Git can't read the repository in {}",
        crate::paths::display(path)
    )))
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
        let mut missing: Vec<_> = branches
            .iter()
            .filter(|b| !self.sources.contains_key(*b))
            .map(|b| format!("refs/heads/{b}"))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        for batch in argument_batches(&missing) {
            let mut cmd = command(repo);
            let args = ["reflog", "show", "--format=%gD%x00%gs"];
            cmd.args(["-c", "core.precomposeunicode=false"])
                .args(args)
                .args(batch)
                .arg("--");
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
pub(crate) fn ref_commits(repo: &Path) -> HashMap<String, String> {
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
pub(crate) fn recorded_bases(repo: &Path) -> HashMap<String, String> {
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
    // Git prints the name it takes it for: `@{-1}` is the branch before this
    // one, so what's checked here wouldn't be what's made.
    let taken_as = run(repo, &["check-ref-format", "--branch", branch]);
    if branch.starts_with('-') || !taken_as.is_ok_and(|name| name.trim_end() == branch) {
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

/// The address of the remote `origin`, with the user's own shorthands
/// (`url.<base>.insteadOf`) written out, or `None` without one.
pub fn origin_url(repo: &Path) -> Option<String> {
    let url = run(repo, &["remote", "get-url", "origin"]).ok()?;
    Some(url.trim().to_string())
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
            "Couldn't record that {branch} started from {}, so it's compared with the \
             project's base branch.",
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

/// What renaming a branch leaves to say.
#[derive(Debug, PartialEq, Eq)]
pub struct BranchRenamed {
    /// `origin` still has it by its old name.
    pub on_origin: bool,
    /// Branches made from it for which its new name couldn't be recorded.
    pub lost: Vec<String>,
}

/// Renames the branch `worktree` is on from `old` to `new`, never over
/// another. `git branch -m` does it, and other branches made from this one are
/// told its new name, which Git doesn't know to do.
///
/// It's refused where Git could take another branch for this one, and undone
/// if something else, such as an agent's Git, kept it from finishing.
pub fn rename_branch(repo: &Path, worktree: &Path, old: &str, new: &str) -> Result<BranchRenamed> {
    check_branch_name(repo, new)?;
    if let Some(remote) = remotes(repo)?
        .into_iter()
        .find(|remote| new.starts_with(&format!("{remote}/")))
    {
        let hides = Checkout::HidesRemote(remote);
        bail!("{}", hides.problem(new).unwrap_or_default());
    }
    let worktrees = list_worktrees(repo)?;
    let on_it = |w: &WorktreeEntry| w.path == worktree && w.branch.as_deref() == Some(old);
    if !worktrees.iter().any(on_it) {
        bail!("{old} isn't checked out here any more");
    }
    // Git lists a worktree by its folder even once another repository has one
    // there.
    if common_dir(worktree)?.canonicalize()? != common_dir(repo)?.canonicalize()? {
        bail!("this folder belongs to another repository now");
    }
    let mut others = local_branches(repo)?;
    let Some(tip) = others.remove(old) else {
        bail!("Git has no commits for {old}, or has it by another spelling");
    };
    // A worktree can be on a branch that has no commits yet, which Git doesn't
    // list, and would put this one on too.
    let checked_out = worktrees.into_iter().filter_map(|w| w.branch);
    let others: Vec<_> = others.into_keys().chain(checked_out).collect();
    if others.iter().any(|other| other == new) {
        bail!("another branch has this name");
    }
    refuse_lookalikes(repo, old, new, &others)?;

    // Read while `old` still exists: a branch Heatblast didn't make has only
    // Git's log to say what it was made from, by a name that's about to go.
    let made_from_it = made_from(repo, old, &others);
    move_branch(repo, old, new, &tip)?;

    let base = format!("refs/heads/{new}");
    let lost = made_from_it
        .into_iter()
        .filter(|branch| {
            // As it's spelled: Git otherwise joins its accents to their letters.
            let spelled = ["-c", "core.precomposeunicode=false"];
            let key = format!("branch.{branch}.{BASE_KEY}");
            let recorded = run(repo, &[&spelled[..], &["config", &key, &base]].concat());
            if let Err(error) = &recorded {
                log::warn!("couldn't record that {branch} was made from {new}: {error:#}");
            }
            recorded.is_err()
        })
        .collect();
    Ok(BranchRenamed {
        on_origin: ref_exists(repo, &format!("refs/remotes/origin/{old}")),
        lost,
    })
}

/// Has Git rename `old`, last seen at `tip`, to `new`, a name that was free.
/// If something else gets in the way, it's put back.
fn move_branch(repo: &Path, old: &str, new: &str, tip: &str) -> Result<()> {
    // Whether Git moved the branch, which it may have even if it then failed.
    let rename = |from: &str, to: &str| -> (bool, Result<()>) {
        let args = ["branch", "-m", "--end-of-options", from, to];
        let output = match execute(command(repo).args(args), None, TIMEOUT) {
            Ok(output) => output,
            Err(error) => return (false, Err(error)),
        };
        if output.status.success() {
            return (true, Ok(()));
        }
        // Its last words when a worktree's HEAD or the settings were locked.
        // Older ones begin with a capital.
        let moved = String::from_utf8_lossy(&output.stderr)
            .to_lowercase()
            .lines()
            .any(|line| {
                line.starts_with("fatal: branch renamed to ")
                    || line.starts_with("fatal: branch is renamed, but ")
            });
        let reason = git_reason(&output, "git branch failed");
        (moved, Err(anyhow::anyhow!(reason)))
    };
    let (moved, renamed) = rename(old, new);
    // Git moves the branch, then the worktrees on it, then its settings, and
    // stops at whichever another Git has locked.
    let now = local_branches(repo)?;
    let checked_out = |name: &str| -> Result<bool> {
        let worktrees = list_worktrees(repo)?;
        Ok(worktrees.iter().any(|w| w.branch.as_deref() == Some(name)))
    };
    if renamed.is_err() || !now.contains_key(new) || checked_out(old)? {
        let reason = renamed.err().map_or_else(
            || "something else changed the branch meanwhile".to_string(),
            |error| {
                let said = format!("{error:#}");
                // Git names the lock's file, which is long and no help here.
                if said.contains(".lock': File exists") || said.contains("could not lock config") {
                    log::warn!("couldn't rename {old} to {new}: {said}");
                    return "another Git has this branch locked, so try again".to_string();
                }
                said
            },
        );
        if !now.contains_key(old) {
            // Something else did, so a `new` that's there now is its own.
            if !moved {
                bail!("something else changed {old} meanwhile. It was at commit {tip}: {reason}");
            }
            // It fails too if the settings are what's locked, but they never
            // left. What counts is where the branch is.
            let (_, undone) = rename(new, old);
            if !local_branches(repo)?.contains_key(old) || checked_out(new)? {
                log::warn!("couldn't undo renaming {old} to {new}: {undone:?}");
                bail!("Git stopped halfway, so {old} may be called {new} now: {reason}");
            }
        }
        bail!("{reason}");
    }
    let has_tip = [
        "merge-base",
        "--is-ancestor",
        tip,
        &format!("refs/heads/{new}"),
    ];
    if !succeeds(repo, &has_tip) {
        bail!("something else changed {new} meanwhile. {old} was at commit {tip}");
    }
    Ok(())
}

/// The local branches and their commits, spelled exactly as they are: on a
/// Mac, Git otherwise lists two as one if they differ only in whether an
/// accent is part of its letter.
fn local_branches(repo: &Path) -> Result<HashMap<String, String>> {
    let args = [
        "-c",
        "core.precomposeunicode=false",
        "for-each-ref",
        "--format=%(refname)%00%(objectname)",
        "refs/heads",
    ];
    let refs = run(repo, &args)?;
    let branches = refs.lines().filter_map(|line| {
        let (name, commit) = line.strip_prefix("refs/heads/")?.split_once('\0')?;
        Some((name.to_string(), commit.to_string()))
    });
    Ok(branches.collect())
}

/// Refuses names that Git could take for another branch's.
///
/// Git keeps a branch in a file by its name, or packed with others in one. So
/// on a disk that ignores case, as a Mac's does, `login` can be packed while
/// `LOGIN` has the file, and Git then takes that file for either: renaming
/// `login` would move `LOGIN`'s commit and drop both. The disk itself is asked
/// which names it takes for the same, with files in a temporary folder.
fn refuse_lookalikes(repo: &Path, old: &str, new: &str, others: &[String]) -> Result<()> {
    let common = common_dir(repo)?;
    for name in [old, new] {
        // Git joins accents to their letters in the names it's given, so it
        // wouldn't find this one.
        let format = format!("--format={}", name.replace('%', "%%"));
        let given = run(repo, &["for-each-ref", "--count=1", &format])?;
        if given.trim_end() != name {
            bail!("{name} has an accent apart from its letter, which Git can mix up");
        }
        let probe = tempfile::Builder::new()
            .prefix(Staging::Copy.prefix())
            .tempdir_in(&common)?;
        let file = probe.path().join(name);
        std::fs::create_dir_all(file.parent().unwrap_or(probe.path()))?;
        std::fs::File::create(file)?;
        let others = others.iter().map(String::as_str).chain([old, new]);
        for other in others.filter(|other| *other != name) {
            if probe.path().join(other).is_file() {
                bail!("this disk can't tell {other} and {name} apart");
            }
        }
    }
    Ok(())
}

/// Which of `branches`, with a worktree or not, were made from `from`.
fn made_from(repo: &Path, from: &str, branches: &[String]) -> Vec<String> {
    let entries: Vec<_> = branches
        .iter()
        .map(|branch| WorktreeEntry {
            path: branch.into(),
            branch: Some(branch.clone()),
            head: None,
            is_main: false,
            is_bare: false,
            locked: None,
            prunable: false,
        })
        .collect();
    let common = common_dir(repo).ok();
    let mut reflogs = Reflogs::default();
    let bases = worktree_bases(repo, &entries, None, common.as_deref(), &mut reflogs);
    let from = format!("refs/heads/{from}");
    let made = bases
        .into_iter()
        .filter(|(_, base)| base.base.as_ref() == Some(&from));
    made.filter_map(|(branch, _)| branch.into_os_string().into_string().ok())
        .collect()
}

/// Deletes a worktree's folder and Git's record of it. Without `force`, Git
/// refuses one with changes or untracked files. It would delete untracked
/// ones where `status.showUntrackedFiles` is `no`, so that's overridden: a
/// file written since [`has_uncommitted`] was asked is still caught.
pub fn remove_worktree(repo: &Path, path: &Path, force: bool) -> Result<()> {
    let mut cmd = command(repo);
    cmd.args(["-c", "status.showUntrackedFiles=all", "worktree", "remove"]);
    if force {
        cmd.arg("--force");
    }
    // As the path it is, not a lossy copy of its name.
    cmd.arg(path);
    check(execute(&mut cmd, None, TIMEOUT)?, &["worktree", "remove"])?;
    Ok(())
}

/// A local branch, and what deleting it would lose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchTip {
    pub name: String,
    /// The commit it's at.
    pub commit: String,
    /// How many of its commits are on no other branch, remote branch or
    /// tag, or `None` if that couldn't be found out.
    pub only_here: Option<u32>,
    /// The branch, such as `main` or `origin/main`, that already has all
    /// its changes, if one of those asked about does (see [`already_in`]).
    pub in_base: Option<String>,
    /// What has to stay where it is for that to hold: the branch that has its
    /// changes, or else refs that keep its commits.
    pub holds: Vec<Hold>,
}

/// A ref by its full name, with the object it's at. Deleting something is
/// only as safe as said while the refs that keep its commits stay there.
pub type Hold = (String, String);

/// Every branch, remote branch and tag that keeps commits by itself, with
/// the object it's at. A symbolic one, such as an alias for another branch,
/// keeps nothing: once the branch it names is deleted it leads nowhere.
pub(crate) fn keepers(repo: &Path) -> Result<HashMap<String, String>> {
    let output = run_bytes(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(symref)",
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ],
    )?;
    Ok(output
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let mut fields = std::str::from_utf8(line).ok()?.split('\0');
            let (full, at, symref) = (fields.next()?, fields.next()?, fields.next()?);
            symref
                .is_empty()
                .then(|| (full.to_string(), at.to_string()))
        })
        .collect())
}

/// How many of the commits `commit` leads to are on none of the refs that
/// `counts` picks, and refs that keep all the others: as long as those stay
/// where they are, no more than that many can be lost.
pub(crate) fn what_keeps(
    repo: &Path,
    commit: &str,
    counts: impl Fn(&str) -> bool,
) -> Result<(usize, Vec<Hold>)> {
    let mut refs = keepers(repo)?;
    refs.retain(|full, _| counts(full));
    let beyond = |from: &[String], known: &mut dyn Iterator<Item = &String>| {
        let mut input: String = from.iter().map(|id| format!("{id}\n")).collect();
        input.extend(known.map(|id| format!("^{id}\n")));
        let args = ["rev-list", "--boundary", "--stdin"];
        let output = execute(command(repo).args(args), Some(input.into_bytes()), TIMEOUT)?;
        let output = check(output, &args)?;
        let output = String::from_utf8_lossy(&output).into_owned();
        let (edge, inside): (Vec<_>, Vec<_>) = output
            .lines()
            .map(String::from)
            .partition(|line| line.starts_with('-'));
        anyhow::Ok((inside, edge))
    };
    let (lost, edge) = beyond(&[commit.to_string()], &mut refs.values())?;
    // The newest ones that are kept, which lead to all the rest.
    let mut left: Vec<String> = match lost.is_empty() {
        true => vec![commit.to_string()],
        false => edge.iter().map(|line| line[1..].to_string()).collect(),
    };
    let mut holds: Vec<Hold> = Vec::new();
    while let Some(next) = left.first() {
        let args = [
            "for-each-ref",
            "--format=%(refname)",
            "--contains",
            next,
            "refs/heads",
            "refs/remotes",
            "refs/tags",
        ];
        let names = run(repo, &args)?;
        let hold = names
            .lines()
            .filter_map(|full| Some((full.to_string(), refs.get(full)?.clone())))
            .find(|hold| !holds.contains(hold))
            .context("what keeps its commits has just changed")?;
        holds.push(hold);
        let known: Vec<String> = holds.iter().map(|(_, at)| at.clone()).collect();
        let inside: HashSet<String> = beyond(&left, &mut known.iter())?.0.into_iter().collect();
        left.retain(|id| inside.contains(id));
    }
    Ok((lost.len(), holds))
}

/// The local branch `name` as it is now, or `None` if there isn't one (one
/// without a commit yet isn't there to delete). `bases` are the branches it
/// may have been merged into.
pub fn branch_tip(repo: &Path, name: &str, bases: &[String]) -> Option<BranchTip> {
    let own = format!("refs/heads/{name}");
    let commit = resolve(repo, &own)?;
    // Before looking at what's in them, so one that moves meanwhile isn't
    // where this says.
    let refs = keepers(repo).unwrap_or_default();
    let pairs: Vec<_> = with_counterparts(repo, bases)
        .into_iter()
        .filter(|base| *base != own && refs.contains_key(base))
        .map(|base| (base, commit.clone()))
        .collect();
    let in_base = already_in(repo, &pairs)
        .iter()
        .position(|&there| there)
        .map(|ix| &pairs[ix].0);
    let (only_here, keep) = match what_keeps(repo, &commit, |full| full != own) {
        Ok((count, holds)) => (u32::try_from(count).ok(), holds),
        Err(error) => {
            log::warn!("couldn't tell what keeps the commits of {name}: {error:#}");
            (None, Vec::new())
        }
    };
    Some(BranchTip {
        name: name.to_string(),
        only_here,
        holds: match in_base {
            Some(full) => vec![(full.clone(), refs[full].clone())],
            None => keep,
        },
        in_base: in_base.map(|full| short_ref(full).to_string()),
        commit,
    })
}

/// The full refs of `bases`, each followed by its other copy: `main`'s
/// upstream `origin/main`, or the local `main` that tracks it. A pull
/// request is merged on the remote, so the local branch often doesn't have
/// it yet; a merge made here isn't on the remote until it's pushed.
///
/// Only the local branch of the same name is a copy: `git switch -c feat
/// origin/main` makes `feat` track `origin/main` too, and that's work of
/// its own.
pub(crate) fn with_counterparts(repo: &Path, bases: &[String]) -> Vec<String> {
    let args = [
        "for-each-ref",
        "--format=%(refname)%00%(upstream)%00%(upstream:remoteref)%00%(symref)",
        "refs/heads",
    ];
    let tracking = run(repo, &args).unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    for base in bases.iter().filter_map(|base| full_ref(repo, base)) {
        let copies = tracking.lines().filter_map(|line| {
            let mut fields = line.split('\0');
            let (local, upstream) = (fields.next()?, fields.next()?);
            let (there, symref) = (fields.next()?, fields.next()?);
            match base.as_str() {
                base if base == local && !upstream.is_empty() => Some(upstream),
                // The branch itself, if `main` is another name for it.
                base if base == upstream && there == local => {
                    Some(if symref.is_empty() { local } else { symref })
                }
                _ => None,
            }
        });
        for full in std::iter::once(base.as_str()).chain(copies) {
            if !found.iter().any(|known| known == full) {
                found.push(full.to_string());
            }
        }
    }
    found
}

/// Whether each of `pairs`, a branch's full ref and a local branch's
/// commit, has all that the commit changed already in the branch: it was
/// merged, or squashed or rebased onto it, which leaves its commits out of
/// the branch's history. That's found with a trial merge, which touches no
/// branch or folder: if merging the commit would leave the branch's files
/// as they are, there's nothing in it that the branch lacks.
///
/// The trial merge is from wtclean, by Ar9av (MIT):
/// <https://github.com/Ar9av/wtclean>.
///
/// Any doubt is a no: a conflict, as when the branch has since changed the
/// same lines, or a Git older than 2.39, which has no `merge-tree --stdin`.
/// That does every trial merge in one process, without the repository's
/// merge drivers (see [`without_merge_drivers`]).
pub(crate) fn already_in(repo: &Path, pairs: &[(String, String)]) -> Vec<bool> {
    // Each base's files, and the local branches in its history.
    let mut bases: HashMap<&str, (String, HashSet<String>)> = HashMap::new();
    for (base, _) in pairs {
        if bases.contains_key(base.as_str()) {
            continue;
        }
        let tree = run(
            repo,
            &["rev-parse", "--verify", &format!("{base}^{{tree}}")],
        );
        let merged = run(
            repo,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &format!("--merged={base}"),
                "refs/heads",
            ],
        );
        if let (Ok(tree), Ok(merged)) = (tree, merged) {
            let merged = merged.lines().map(String::from).collect();
            bases.insert(base, (tree.trim().to_string(), merged));
        }
    }
    let mut found: Vec<bool> = pairs
        .iter()
        .map(|(base, commit)| {
            bases
                .get(base.as_str())
                .is_some_and(|(_, merged)| merged.contains(commit))
        })
        .collect();
    let rest: Vec<usize> = (0..pairs.len())
        .filter(|&ix| !found[ix] && bases.contains_key(pairs[ix].0.as_str()))
        .collect();
    if rest.is_empty() {
        return found;
    }
    let input: String = rest
        .iter()
        .map(|&ix| format!("{} {}\n", pairs[ix].0, pairs[ix].1))
        .collect();
    let mut merge = command(repo);
    if let Err(error) = without_merge_drivers(repo, &mut merge) {
        log::warn!("couldn't tell which branches are merged: {error:#}");
        return found;
    }
    let output = execute(
        merge.args([
            "merge-tree",
            "--write-tree",
            "--stdin",
            "--name-only",
            "--no-messages",
            // Or one such pair ends it for all of them.
            "--allow-unrelated-histories",
        ]),
        Some(input.into_bytes()),
        TIMEOUT,
    );
    // If it stopped partway, what it got to still counts.
    let output = output.map(|output| output.stdout).unwrap_or_default();
    let mut fields = output.split(|&b| b == 0);
    for ix in rest {
        // Each is `1` for a clean merge, its files, the names of any in
        // conflict, then an empty field.
        let (Some(clean), Some(merged)) = (fields.next(), fields.next()) else {
            break;
        };
        for name in fields.by_ref() {
            if name.is_empty() {
                break;
            }
        }
        let (base, commit) = &pairs[ix];
        found[ix] = clean == b"1"
            && merged == bases[base.as_str()].0.as_bytes()
            && changes_since_split(repo, base, commit);
    }
    found
}

/// Makes `cmd` count a file both sides changed as a conflict where the
/// repository has a merge driver for it. A driver may settle it by dropping
/// one side's changes, as `merge=ours` does for lock files and the built-in
/// `union` does for deleted lines, and the merge would then look as if
/// there was nothing to add. It also means none of them is run.
fn without_merge_drivers(repo: &Path, cmd: &mut Command) -> Result<()> {
    let args = [
        "config",
        "-z",
        "--name-only",
        "--get-regexp",
        r"^merge\..*\.driver$",
    ];
    let output = execute(command(repo).args(args), None, TIMEOUT)?;
    // Exits with 1 when there are none.
    let output = match output.status.code() {
        Some(1) => Vec::new(),
        _ => check(output, &args)?,
    };
    let mut keys: Vec<&str> = vec!["merge.union.driver"];
    for key in nul_fields(&output) {
        keys.push(std::str::from_utf8(key).context("a merge driver's name isn't UTF-8")?);
    }
    // Not with `-c`, which takes a name with `=` in it apart there.
    cmd.env("GIT_CONFIG_COUNT", keys.len().to_string());
    for (n, key) in keys.into_iter().enumerate() {
        cmd.env(format!("GIT_CONFIG_KEY_{n}"), key)
            .env(format!("GIT_CONFIG_VALUE_{n}"), "false");
    }
    Ok(())
}

/// Whether `commit` differs from where it split from `base`. Commits that
/// come to no change, such as work that was then undone, aren't in `base`,
/// though merging them would change nothing.
fn changes_since_split(repo: &Path, base: &str, commit: &str) -> bool {
    let args = ["diff-tree", "--quiet", "--merge-base", base, commit];
    // 1 for a difference, and more for an error, such as no shared history.
    execute(command(repo).args(args), None, TIMEOUT).is_ok_and(|out| out.status.code() == Some(1))
}

/// The branch checked out in `worktree`, or `None` with a detached HEAD.
/// Asked of the repository, so it works with the folder gone.
pub fn branch_of(repo: &Path, worktree: &Path, bases: &[String]) -> Option<BranchTip> {
    let entry = list_worktrees(repo)
        .ok()?
        .into_iter()
        .find(|entry| entry.path == worktree)?;
    branch_tip(repo, &entry.branch?, bases)
}

/// A branch to delete, as it was when it was looked at.
#[derive(Clone, Debug)]
pub struct Doomed {
    pub name: String,
    /// The commit it was at.
    pub commit: String,
    /// What has to be where it was for no more to be lost than was said.
    pub holds: Vec<Hold>,
}

/// Deletes a local branch as [`branch_tip`] found it, whether or not it's
/// merged, and not if it or what keeps its work has moved since, or a
/// worktree has it checked out.
pub fn delete_branch(repo: &Path, tip: &BranchTip) -> Result<()> {
    let picked = [Doomed {
        name: tip.name.clone(),
        commit: tip.commit.clone(),
        holds: tip.holds.clone(),
    }];
    match delete_branches(repo, &picked)?.pop().flatten() {
        Some(why) => bail!("{why}"),
        None => Ok(()),
    }
}

const CHECKED_OUT: &str = "it's checked out in a worktree";

/// Deletes local branches, each only if it, and what keeps its work,
/// are still at the commits given. Returns why not for each that's kept, in the same order.
///
/// `git branch -D` deletes a branch wherever it is by then, so a commit
/// made a moment ago could go unseen. `update-ref` compares and deletes in
/// one step, but doesn't mind what's checked out, so that's looked at here.
///
/// A `git switch` to it that's halfway through isn't seen, by `git branch
/// -D` either: no lock covers one. Its worktree is then on a branch without
/// commits, until `git branch <name> <commit>` with the commit in the log.
/// Waiting such a switch out was tried, and only guessed at its timing.
pub fn delete_branches(repo: &Path, picked: &[Doomed]) -> Result<Vec<Option<String>>> {
    let in_use = branches_in_use(repo)?;
    let mut kept: Vec<Option<String>> = picked
        .iter()
        .map(|branch| {
            in_use
                .contains(&branch.name)
                .then(|| CHECKED_OUT.to_string())
        })
        .collect();
    let delete = |some: &[usize]| -> Result<()> {
        let some = || some.iter().map(|&ix| &picked[ix]);
        update_refs(
            repo,
            some()
                .map(|branch| format!("delete refs/heads/{} {}", branch.name, branch.commit))
                .collect(),
            some().flat_map(|branch| &branch.holds),
            // One may have been checked out since.
            || {
                let in_use = branches_in_use(repo)?;
                match some().find(|branch| in_use.contains(&branch.name)) {
                    Some(_) => bail!(CHECKED_OUT),
                    None => Ok(()),
                }
            },
        )
    };
    let free: Vec<usize> = (0..picked.len()).filter(|&ix| kept[ix].is_none()).collect();
    // All or nothing, so if one can't go they're tried one by one.
    if !free.is_empty() && delete(&free).is_err() {
        for ix in free {
            let Err(error) = delete(&[ix]) else {
                continue;
            };
            let branch = &picked[ix];
            // Some may be gone by now, so not knowing why this one isn't
            // mustn't end it for all of them.
            let Ok(now) = keepers(repo) else {
                kept[ix] = Some(format!("{error:#}"));
                continue;
            };
            let full = format!("refs/heads/{}", branch.name);
            let moved = |(full, at): &&Hold| now.get(full) != Some(at);
            kept[ix] = match branch.holds.iter().find(moved) {
                // Deleted elsewhere meanwhile.
                _ if !ref_exists(repo, &full) => None,
                _ if now.get(&full) != Some(&branch.commit) => {
                    Some("it has changed since it was listed".into())
                }
                Some((full, _)) => Some(format!("{} has just changed", short_ref(full))),
                None => Some(format!("{error:#}")),
            };
        }
    }
    let gone: HashSet<&str> = picked
        .iter()
        .zip(&kept)
        .filter(|(_, kept)| kept.is_none())
        .map(|(branch, _)| branch.name.as_str())
        .collect();
    forget_branch_config(repo, &gone);
    Ok(kept)
}

/// Makes `changes`, lines for `git update-ref --stdin`, all in one step and
/// only while each of `holds` is where it was and keeps commits by itself.
///
/// Git locks every ref named first. Then, with nothing able to move them,
/// they're looked at here, and `allowed` is asked, before any is changed:
/// Git's own `verify` compares a ref's object only, so it would take one
/// that has since become an alias for the very branch that's deleted. A
/// ref's name has no space or line break in it.
fn update_refs<'a>(
    repo: &Path,
    changes: Vec<String>,
    holds: impl Iterator<Item = &'a Hold>,
    allowed: impl FnOnce() -> Result<()>,
) -> Result<()> {
    // Once each, as Git takes a ref only once.
    let holds: HashSet<&Hold> = holds.collect();
    let verify = holds.iter().map(|(full, at)| format!("verify {full} {at}"));
    let mut input = vec!["start".to_string()];
    input.extend(changes.into_iter().chain(verify));
    input.push("prepare\n".into());

    let args = ["update-ref", "--no-deref", "--stdin"];
    let mut cmd = command(repo);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut process, pipes) = Guarded::spawn(&mut cmd, TIMEOUT)?;
    let mut stdin = pipes.stdin.context("no stdin for git")?;
    let (say, said) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for text in said {
            if stdin.write_all(text.as_bytes()).is_err() || stdin.flush().is_err() {
                break;
            }
        }
    });
    let stdout = read_bounded(
        pipes.stdout.context("no stdout for git")?,
        &process,
        u64::MAX,
    );
    let stderr = read_bounded(
        pipes.stderr.context("no stderr for git")?,
        &process,
        u64::MAX,
    );
    let _ = say.send(input.join("\n"));
    let mut answer = Vec::new();
    let mut locked = false;
    while let Some(piece) = process.receive(&stdout)? {
        let piece = piece?;
        if piece.is_empty() {
            break;
        }
        answer.extend_from_slice(&piece);
        if answer.ends_with(b"prepare: ok\n") {
            locked = true;
            break;
        }
    }
    let verdict = if locked {
        keepers(repo).and_then(|now| {
            match holds.iter().find(|(full, at)| now.get(full) != Some(at)) {
                Some((full, _)) => bail!("{} has just changed", short_ref(full)),
                None => allowed(),
            }
        })
    } else {
        Ok(())
    };
    if locked {
        // Told to stop, rather than killed, it takes its locks away.
        let end = if verdict.is_ok() {
            "commit\n"
        } else {
            "abort\n"
        };
        let _ = say.send(end.into());
    }
    drop(say);
    let stderr = process.collect(&stderr)?;
    let status = process.wait()?;
    verdict?;
    check(
        Output {
            status,
            stdout: answer,
            stderr,
        },
        &args,
    )?;
    if !locked {
        bail!("git update-ref ended early");
    }
    Ok(())
}

/// A name for the ref that keeps `head` while a worktree is deleted. Each
/// removal has its own: another worktree at the same commit may be going at
/// the same time, here or in another copy of Heatblast.
fn pin_name(head: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let process = std::process::id();
    format!("refs/heatblast/removing/{head}-{process}-{now}-{next}")
}

/// Deletes a worktree that's on no branch, at `head`, whose commits are kept
/// by `holds`. Deleting a big folder takes a while and those can go
/// meanwhile, so a ref of Heatblast's own keeps the commits until the folder
/// is gone, and it goes only if they're still there. If not, that becomes a
/// new branch, whose name is returned.
pub fn remove_detached(
    repo: &Path,
    path: &Path,
    force: bool,
    head: &str,
    holds: &[Hold],
) -> Result<Option<String>> {
    let is_there =
        |entry: &WorktreeEntry| entry.branch.is_none() && entry.head.as_deref() == Some(head);
    let pin = pin_name(head);
    update_refs(
        repo,
        vec![format!("create {pin} {head}")],
        [].iter(),
        || Ok(()),
    )?;
    let result = match worktree_entry(repo, path) {
        Ok(Some(entry)) if is_there(&entry) => remove_worktree(repo, path, force),
        Ok(_) => Err(anyhow::anyhow!(
            "it has just moved to another commit or branch"
        )),
        Err(error) => Err(error),
    };
    let Err(error) = result else {
        return Ok(unpin(repo, &pin, head, holds));
    };
    // Git may have dropped its record of the worktree and only then failed,
    // on a file it couldn't delete. Its HEAD keeps nothing any more then.
    let still = worktree_entry(repo, path).is_ok_and(|entry| entry.as_ref().is_some_and(is_there));
    let made = if still {
        // HEAD itself has them, as before.
        let delete = vec![format!("delete {pin} {head}")];
        if let Err(error) = update_refs(repo, delete, [].iter(), || Ok(())) {
            log::warn!("couldn't remove {pin}: {error:#}");
        }
        None
    } else {
        unpin(repo, &pin, head, holds)
    };
    Err(match made {
        Some(name) => error.context(format!("its commits are kept as {name}")),
        None => error,
    })
}

/// Takes away the ref that kept `head`, if `holds` still do. If not, it's
/// made a branch, never one that's there already, and its name returned.
fn unpin(repo: &Path, pin: &str, head: &str, holds: &[Hold]) -> Option<String> {
    let delete = format!("delete {pin} {head}");
    if update_refs(repo, vec![delete.clone()], holds.iter(), || Ok(())).is_ok() {
        return None;
    }
    let short = head.get(..12).unwrap_or(head);
    for n in 1..=50 {
        let branch = match n {
            1 => format!("recovered-{short}"),
            n => format!("recovered-{short}-{n}"),
        };
        let create = format!("create refs/heads/{branch} {head}");
        match update_refs(repo, vec![create, delete.clone()], [].iter(), || Ok(())) {
            Ok(()) => return Some(branch),
            Err(error) => log::warn!("couldn't make the branch {branch}: {error:#}"),
        }
    }
    // Still kept, by a name Git's commands take too.
    Some(pin.to_string())
}

/// The branches a worktree has checked out, or will go back to once a
/// rebase or bisect in it ends.
fn branches_in_use(repo: &Path) -> Result<HashSet<String>> {
    let mut found: HashSet<String> = list_worktrees(repo)?
        .into_iter()
        .filter_map(|entry| entry.branch)
        .collect();
    let common = common_dir(repo)?;
    let mut dirs = vec![common.clone()];
    match std::fs::read_dir(common.join("worktrees")) {
        Ok(linked) => {
            for entry in linked {
                dirs.push(entry?.path());
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        // Not knowing isn't knowing there are none.
        Err(error) => return Err(error.into()),
    }
    for dir in dirs {
        for file in [
            "rebase-merge/head-name",
            "rebase-merge/update-refs",
            "rebase-apply/head-name",
            "BISECT_START",
        ] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap_or_default();
            // Commits among the lines are no branch's name.
            found.extend(text.lines().map(|line| {
                let line = line.trim();
                line.strip_prefix("refs/heads/").unwrap_or(line).to_string()
            }));
        }
    }
    Ok(found)
}

/// Removes what Git's config says about deleted branches, as `git branch
/// -D` does, so a new one of the same name doesn't take it over.
fn forget_branch_config(repo: &Path, gone: &HashSet<&str>) {
    if gone.is_empty() {
        return;
    }
    let args = [
        "config",
        "--local",
        "-z",
        "--name-only",
        "--get-regexp",
        r"^branch\.",
    ];
    // Exits with 1 when there's nothing.
    let output = run_bytes(repo, &args).unwrap_or_default();
    let sections: HashSet<&str> = nul_fields(&output)
        .filter_map(|key| std::str::from_utf8(key).ok())
        .filter_map(|key| key.strip_prefix("branch.")?.rsplit_once('.'))
        .map(|(name, _)| name)
        .filter(|name| gone.contains(name))
        .collect();
    for name in sections {
        let section = format!("branch.{name}");
        if let Err(error) = run(repo, &["config", "--local", "--remove-section", &section]) {
            log::warn!("couldn't remove the settings of the deleted branch {name}: {error:#}");
        }
    }
}

/// Whether the worktree has what `git worktree remove` refuses to delete
/// without `--force`: changes, staged or not, and files that are neither
/// tracked nor ignored. It never takes `index.lock`.
///
/// Untracked files are always counted: `git worktree remove` follows the
/// user's `status.showUntrackedFiles`, so with `no` it deletes them
/// without `--force`, and only this question stands in the way.
pub fn has_uncommitted(worktree: &Path) -> Result<bool> {
    let output = run_bytes(
        worktree,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--ignore-submodules=none",
            "--untracked-files=all",
        ],
    )?;
    Ok(!output.is_empty())
}

/// What Git has on `worktree`, if it's one of the repository's. Its lock
/// matters to deleting it: `git worktree remove` refuses a locked one unless
/// forced twice, which Heatblast never does. Asked of the repository, not
/// the worktree, whose folder may be on a disk that isn't there: what locks
/// are for.
pub fn worktree_entry(repo: &Path, worktree: &Path) -> Result<Option<WorktreeEntry>> {
    Ok(list_worktrees(repo)?
        .into_iter()
        .find(|entry| entry.path == worktree))
}

/// The commits a detached worktree's HEAD leads to. Those on no branch,
/// remote branch or tag go with the worktree, and Git says nothing of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LooseCommits {
    /// Where HEAD is.
    pub head: String,
    /// How many go, or `None` if that couldn't be found out.
    pub count: Option<u32>,
    /// Refs that keep the others.
    pub holds: Vec<Hold>,
}

/// What's known of the commits of `worktree`, or `None` if it's on a
/// branch, which keeps them.
pub fn loose_commits(repo: &Path, worktree: &WorktreeEntry) -> Option<LooseCommits> {
    if worktree.branch.is_some() {
        return None;
    }
    let head = worktree.head.clone()?;
    let (count, holds) = match what_keeps(repo, &head, |_| true) {
        Ok((count, holds)) => (u32::try_from(count).ok(), holds),
        Err(error) => {
            log::warn!("couldn't tell what keeps the commits at {head}: {error:#}");
            (None, Vec::new())
        }
    };
    Some(LooseCommits { head, count, holds })
}

/// Whether `worktree` has submodules, which makes `git worktree remove`
/// refuse without `--force`. Asked as Git asks it: either its Git folder
/// has a `modules` folder, where the submodules' own repositories are, and
/// stay after `git submodule deinit` or a switch to a branch without them;
/// or a submodule in the index has a `.git` in its folder.
pub fn has_submodules(worktree: &Path) -> Result<bool> {
    let dir = run_bytes(
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )?;
    if path_from_bytes(dir.trim_ascii_end())
        .join("modules")
        .is_dir()
    {
        return Ok(true);
    }
    let staged = run_bytes(worktree, &["ls-files", "--stage", "-z"])?;
    Ok(nul_fields(&staged).any(|record| {
        // `<mode> <id> <stage>\t<path>`
        let Some(tab) = record.iter().position(|&b| b == b'\t') else {
            return false;
        };
        let (info, path) = record.split_at(tab);
        let path = path.get(1..).unwrap_or_default();
        info.starts_with(b"160000 ")
            && std::fs::symlink_metadata(worktree.join(path_from_bytes(path)).join(".git")).is_ok()
    }))
}

/// Files Git ignores in `worktree` that nothing else keeps, relative to it,
/// a folder as `name/`: what deleting the worktree loses for good, such as
/// a `.env.local` made there or a local database. Links (shared files) are
/// left out, as deleting one leaves what it points to, and so is whatever
/// the main worktree has too: a `.worktreeinclude` copy still the same, or
/// what tools make again (see [`MADE_AGAIN`]). A folder both have is looked
/// through; one too big for that is named whole, as it may hold something.
pub fn ignored_only_here(main: &Path, worktree: &Path) -> Result<Vec<String>> {
    ignored_only_here_within(main, worktree, 5_000)
}

/// [`ignored_only_here`], looking at `entries` files and folders at most in
/// each folder both worktrees have.
fn ignored_only_here_within(main: &Path, worktree: &Path, entries: usize) -> Result<Vec<String>> {
    let output = run_bytes(
        worktree,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let mut names = Vec::new();
    for field in nul_fields(&output) {
        let relative = path_from_bytes(field.strip_suffix(b"/").unwrap_or(field));
        let mut look = OnlyHere {
            main,
            worktree,
            entries,
            bytes: 32 << 20,
            names: Vec::new(),
        };
        if look.at(&relative) {
            names.append(&mut look.names);
        } else {
            names.push(format!("{}/", crate::paths::display(&relative)));
        }
    }
    Ok(names)
}

/// Whether `name`, from [`ignored_only_here`], is a folder that installing
/// or building makes again.
pub fn made_again(name: &str) -> bool {
    name.strip_suffix('/')
        .and_then(|folder| folder.rsplit(['/', '\\']).next())
        .is_some_and(|last| MADE_AGAIN.contains(&last))
}

/// Ignored folders that installing or building makes again. The main
/// worktree's differ from another's as a matter of course, by thousands of
/// files, and none of them is work to lose.
const MADE_AGAIN: &[&str] = &[
    "node_modules",
    "target",
    "build",
    "dist",
    "out",
    ".venv",
    "venv",
    "__pycache__",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    ".parcel-cache",
    ".gradle",
    "Pods",
    "DerivedData",
];

/// Looks for what's in `worktree` but not the same in `main`, by name and
/// contents, within limits.
struct OnlyHere<'a> {
    main: &'a Path,
    worktree: &'a Path,
    /// How many more files and folders to look at.
    entries: usize,
    /// How many more bytes to compare.
    bytes: u64,
    names: Vec<String>,
}

impl OnlyHere<'_> {
    /// Names what's only here of `relative`, a file or a folder. False once
    /// past a limit.
    fn at(&mut self, relative: &Path) -> bool {
        let Some(entries) = self.entries.checked_sub(1) else {
            return false;
        };
        self.entries = entries;
        let folder = self.worktree.join(relative);
        let Ok(here) = std::fs::symlink_metadata(&folder) else {
            return true;
        };
        if here.is_symlink() {
            return true;
        }
        let name = crate::paths::display(relative);
        let there = std::fs::symlink_metadata(self.main.join(relative)).ok();
        if !here.is_dir() {
            return match self.same_file(relative, &here, there.as_ref()) {
                Some(true) => true,
                Some(false) => {
                    self.names.push(name);
                    true
                }
                None => false,
            };
        }
        let children = std::fs::read_dir(&folder)
            .and_then(|children| children.map(|c| Ok(c?.file_name())).collect());
        let mut children: Vec<OsString> = match children {
            Ok(children) if there.is_some_and(|there| there.is_dir()) => children,
            // Not in the main worktree, or it can't be read to tell.
            _ => {
                self.names.push(format!("{name}/"));
                return true;
            }
        };
        if relative
            .file_name()
            .is_some_and(|name| MADE_AGAIN.iter().any(|made| name == *made))
        {
            return true;
        }
        children.sort();
        children.iter().all(|child| self.at(&relative.join(child)))
    }

    /// Whether the main worktree's `relative` is a file with the same
    /// contents, or `None` past the limit on bytes. Files over 1 MB aren't
    /// compared, so a big database both have still counts as only here.
    fn same_file(
        &mut self,
        relative: &Path,
        here: &std::fs::Metadata,
        there: Option<&std::fs::Metadata>,
    ) -> Option<bool> {
        const COMPARED: u64 = 1 << 20;
        let same_size = there.is_some_and(|there| there.is_file() && there.len() == here.len());
        if !here.is_file() || !same_size || here.len() > COMPARED {
            return Some(false);
        }
        self.bytes = self.bytes.checked_sub(here.len())?;
        Some(matches!(
            (
                std::fs::read(self.main.join(relative)),
                std::fs::read(self.worktree.join(relative)),
            ),
            (Ok(a), Ok(b)) if a == b
        ))
    }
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
/// Already there, as when several worktrees are made in a row, there's
/// nothing to fetch, and a second trip to the remote is saved.
fn fetch_ref(
    repo: &Path,
    remote: &str,
    fetch: &Fetch,
    expected: &str,
    deadline: Instant,
) -> std::result::Result<(), String> {
    // The ref's own object, not the commit it leads to: a tag left there by
    // another refspec isn't the branch, though it may name the same commit.
    let current = run(repo, &["show-ref", "--verify", "--hash", &fetch.tracking]);
    if current.is_ok_and(|oid| oid.trim() == expected) {
        return Ok(());
    }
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
/// is checked before anything goes over the network. The remote is asked
/// once what it has, then fetched from only if that's news, all within one
/// shared timeout. When asked to fetch and it can't, it's an error, not a
/// quiet fallback to what's on this Mac: the person asked for the latest.
/// The exception is a local branch whose remote branch is gone; it's still
/// there to start from, and the note says so.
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
        // Read and written, not `fs::copy`: on APFS that makes a clone, which
        // macOS reports as a change to the original. Heatblast would take it
        // for something staged, read the changes again with another copy, and
        // never stop. No index yet (nothing ever staged) means none to copy.
        //
        // The copy keeps the index's time. Git compares a file's contents
        // only if it was written no earlier than the index: with a newer
        // time, an edit of the same size in the same second as a `git add`
        // would never show.
        let copied = std::fs::File::open(&index).and_then(|mut index| {
            let written = index.metadata()?.modified()?;
            let mut bytes = Vec::new();
            index.read_to_end(&mut bytes)?;
            let mut copy = std::fs::File::create(folder.path().join("index"))?;
            copy.write_all(&bytes)?;
            copy.set_modified(written)
        });
        match copied {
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
    if std::fs::symlink_metadata(&dot_git).ok()?.is_dir() {
        return Some(dot_git.join("index"));
    }
    linked_git_dir(worktree).map(|dir| dir.join("index"))
}

/// The folder Git keeps a linked worktree's own state in (its HEAD and
/// index), from the `.git` file at its top: `gitdir: <path>`, absolute or
/// relative to the worktree. `None` for a main worktree, whose `.git` is
/// that folder, and for a `.git` that's a link, or doesn't name a folder
/// that exists, which Git would refuse too.
pub fn linked_git_dir(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    if !std::fs::symlink_metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let dir = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    if dir.is_empty() {
        return None;
    }
    let dir = worktree.join(dir);
    dir.is_dir().then_some(dir)
}

/// Whether what's at `worktree`, which the repository whose shared `.git`
/// folder is `common` lists as a linked worktree, is another repository's.
/// Git only looks for a `.git` there, so it goes on listing one that was
/// deleted by hand once something else is cloned or checked out in its place.
pub fn is_anothers(worktree: &Path, common: &Path) -> bool {
    if worktree.join(".git").is_dir() {
        return true;
    }
    let own = common.join("worktrees").canonicalize();
    let dir = linked_git_dir(worktree).and_then(|dir| dir.canonicalize().ok());
    // One that can't be read is left to Git, which says what's wrong.
    matches!((own, dir), (Ok(own), Some(dir)) if dir.parent() != Some(&own))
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

/// Up to `count` commits of the history that ends at `starts`, newest first,
/// after leaving out the `skip` newest; and whether older ones are left.
/// Every page comes from the same `starts`, so a commit made between two
/// pages doesn't shift the second.
pub fn log(
    worktree: &Path,
    starts: &[impl AsRef<str>],
    skip: usize,
    count: usize,
) -> Result<(Vec<Commit>, bool)> {
    let skip = format!("--skip={skip}");
    // One more than asked for says whether there are more.
    let max = format!("--max-count={}", count + 1);
    let mut commits = log_of(worktree, &[&skip, &max], starts)?;
    let more = commits.len() > count;
    commits.truncate(count);
    Ok((commits, more))
}

/// Just the commits `ids` names, in its order.
pub fn read_commits(worktree: &Path, ids: &[String]) -> Result<Vec<Commit>> {
    log_of(worktree, &["--no-walk=unsorted"], ids)
}

fn log_of(worktree: &Path, options: &[&str], revs: &[impl AsRef<str>]) -> Result<Vec<Commit>> {
    // Git would take none to mean HEAD.
    if revs.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec![
        "log",
        "--no-color",
        "--no-show-signature",
        // Fields can't hold a NUL, and `%s` is one line.
        "--format=%H%x00%h%x00%aN%x00%at%x00%s",
    ];
    args.extend(options);
    // There can be more than fit in a command line.
    args.push("--stdin");
    let mut input = String::new();
    for rev in revs {
        input.push_str(rev.as_ref());
        input.push('\n');
    }
    let output = check(
        output_with_input(worktree, &args, input.into_bytes())?,
        &args,
    )?;
    let output = String::from_utf8_lossy(&output);
    Ok(output.lines().filter_map(parse_commit).collect())
}

/// A history told apart by whether a base has its commits too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divided {
    /// The commits the base doesn't have, newest first.
    pub new: Vec<String>,
    /// The commits the rest of the history is read from. There are several
    /// when the base was merged in, and none when the two share nothing.
    pub older: Vec<String>,
}

/// Tells the history of the commit `head` apart by what the commit `base`
/// has. None if they split too far back to look for: over 64,000 commits,
/// counting both histories.
///
/// Not `git log base..head`, which trusts commit dates: after a few commits
/// dated before their own parents, it lists commits `base` has too. So this
/// lists both histories and follows the parents itself, reading further back
/// until they meet.
pub fn divide(worktree: &Path, head: &str, base: &str) -> Result<Option<Divided>> {
    if head == base {
        return Ok(Some(Divided {
            new: Vec::new(),
            older: vec![head.to_string()],
        }));
    }
    for count in [1_000, 8_000, 64_000] {
        let max = format!("--max-count={count}");
        let listed = run(worktree, &["rev-list", "--parents", &max, head, base, "--"])?;
        let all = listed.lines().count() < count;
        if let Some(divided) = divide_listed(&listed, all, head, base) {
            return Ok(Some(divided));
        }
    }
    Ok(None)
}

/// [`divide`], from the newest commits of both histories, each line a commit
/// and its parents. None if that isn't far enough back, unless it's `all`.
fn divide_listed(listed: &str, all: bool, head: &str, base: &str) -> Option<Divided> {
    const HEAD: u64 = 1;
    const BASE: u64 = 2;
    let graph = Graph::new(listed);
    let marks = graph.spread(&[(graph.find(head)?, HEAD), (graph.find(base)?, BASE)]);
    let is_new = |ix: usize| marks[ix] == HEAD;
    let new: Vec<usize> = (0..graph.listed).filter(|&ix| is_new(ix)).collect();
    if !all && !new.is_empty() {
        // What's further back must be in both histories, and must not lead to
        // a commit that looks new: with wrong dates, a commit can be listed
        // long before one made on it. It can't if it's an ancestor of the
        // first new commits, the ones made on none of the others.
        let unread = graph.listed..graph.ids.len();
        if unread.clone().any(|ix| marks[ix] != HEAD | BASE) {
            return None;
        }
        let first: Vec<_> = new
            .iter()
            .filter(|&&ix| !graph.parents(ix).iter().any(|&p| is_new(p)))
            .collect();
        for some in first.chunks(64) {
            let tips: Vec<_> = some.iter().zip(0..).map(|(&&ix, n)| (ix, 1 << n)).collect();
            let every = tips.iter().fold(0, |every, (_, mark)| every | mark);
            let below = graph.spread(&tips);
            if unread.clone().any(|ix| below[ix] != every) {
                return None;
            }
        }
    }
    let mut seen = HashSet::new();
    let mut older: Vec<String> = new
        .iter()
        .flat_map(|&ix| graph.parents(ix))
        .filter(|&&ix| !is_new(ix) && seen.insert(ix))
        .map(|&ix| graph.ids[ix].to_string())
        .collect();
    if new.is_empty() {
        older.push(head.to_string());
    }
    Some(Divided {
        new: new.iter().map(|&ix| graph.ids[ix].to_string()).collect(),
        older,
    })
}

/// Commits and their parents, as `rev-list --parents` lists them.
struct Graph<'a> {
    /// The commits listed, in order, then their parents that aren't.
    ids: Vec<&'a str>,
    listed: usize,
    by_id: HashMap<&'a str, usize>,
    /// Every commit's parents, one commit's after another's.
    parents: Vec<usize>,
    /// Where each listed commit's parents end in `parents`.
    ends: Vec<usize>,
    /// Every commit, each before its parents. They're listed that way too,
    /// but for the ones with wrong dates.
    order: Vec<usize>,
}

impl<'a> Graph<'a> {
    fn new(listed: &'a str) -> Self {
        let mut ids: Vec<&str> = listed
            .lines()
            .filter_map(|line| line.split(' ').next())
            .collect();
        let mut by_id: HashMap<&str, usize> = ids.iter().copied().zip(0..).collect();
        let count = ids.len();
        let (mut parents, mut ends) = (Vec::with_capacity(count), Vec::with_capacity(count));
        for line in listed.lines() {
            for id in line.split(' ').skip(1) {
                parents.push(*by_id.entry(id).or_insert_with(|| {
                    ids.push(id);
                    ids.len() - 1
                }));
            }
            ends.push(parents.len());
        }
        let mut graph = Self {
            ids,
            listed: count,
            by_id,
            parents,
            ends,
            order: Vec::new(),
        };
        graph.order = graph.children_first();
        graph
    }

    fn children_first(&self) -> Vec<usize> {
        // How many of each commit's children are still to come.
        let mut children = vec![0; self.ids.len()];
        for &parent in &self.parents {
            children[parent] += 1;
        }
        let mut order: Vec<usize> = (0..children.len())
            .filter(|&ix| children[ix] == 0)
            .collect();
        let mut next = 0;
        while let Some(&ix) = order.get(next) {
            next += 1;
            for &parent in self.parents(ix) {
                children[parent] -= 1;
                if children[parent] == 0 {
                    order.push(parent);
                }
            }
        }
        order
    }

    fn find(&self, id: &str) -> Option<usize> {
        self.by_id.get(id).copied()
    }

    /// None, for a commit that isn't listed itself.
    fn parents(&self, ix: usize) -> &[usize] {
        let Some(&end) = self.ends.get(ix) else {
            return &[];
        };
        let start = ix.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.parents[start..end]
    }

    /// Puts each tip's mark on it and all its ancestors, as far as they're
    /// known, and gives every commit's marks.
    fn spread(&self, tips: &[(usize, u64)]) -> Vec<u64> {
        let mut marks = vec![0; self.ids.len()];
        for (ix, mark) in tips {
            marks[*ix] |= mark;
        }
        for &ix in &self.order {
            let mark = marks[ix];
            for &parent in self.parents(ix) {
                marks[parent] |= mark;
            }
        }
        marks
    }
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
    for batch in argument_batches(&outermost) {
        let mut cmd = command(worktree);
        // Paths are names, not patterns: `[` or `*` in one means itself.
        cmd.args(["--literal-pathspecs", "ls-files", "-z", "--cached", "--"]);
        cmd.args(batch);
        let output = execute(&mut cmd, None, TIMEOUT)?;
        tracked.extend(nul_fields(&check(output, &["ls-files"])?).map(path_from_bytes));
    }
    tracked.sort();
    Ok(matched
        .into_iter()
        .filter(|p| !holds_any(&tracked, p))
        .collect())
}

/// Whether `sorted` has `path` or anything inside it. Paths sort by their
/// parts, so those come together, right where `path` would go: `a`, `a/b`,
/// then `a-b`.
fn holds_any(sorted: &[PathBuf], path: &Path) -> bool {
    let at = sorted.partition_point(|p| p.as_path() < path);
    sorted.get(at).is_some_and(|p| p.starts_with(path))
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
    let mut unique: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for id in ids {
        if seen.insert(id.as_str()) {
            unique.push(id);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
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
        return Ok(HashMap::new());
    }
    let mut cmd = command(repo);
    cmd.args(["cat-file", "--batch"]);
    read_batch(&mut cmd, lines(&small), TIMEOUT)
}

/// Runs `cmd`, a `cat-file --batch`, asking for the objects in `input` and
/// reading each one straight into its place. An object that's gone since
/// it was asked about is passed over; output that isn't what's expected
/// ends the reading there, with Git stopped, and what was read is kept.
fn read_batch(
    cmd: &mut Command,
    input: Vec<u8>,
    timeout: Duration,
) -> Result<HashMap<String, Vec<u8>>> {
    let args = ["cat-file", "--batch"];
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut process, pipes) = Guarded::spawn(cmd, timeout)?;
    if let Some(stdin) = pipes.stdin {
        write_on_thread(stdin, input);
    }
    let errors = read_on_thread(pipes.stderr.context("no stderr for git")?, &process);
    let stdout = pipes.stdout.context("no stdout for git")?;
    let mut reader = io::BufReader::new(TimedReader::new(stdout, &mut process));
    let mut blobs = HashMap::new();
    // Each is `<id> blob <size>\n`, the contents, and `\n`; or
    // `<id> missing\n` with nothing after.
    let mut header = String::new();
    let complete = loop {
        header.clear();
        if std::io::BufRead::read_line(&mut reader, &mut header)? == 0 {
            break true;
        }
        let mut parts = header.trim_end().split(' ');
        let (id, kind, size) = (parts.next(), parts.next(), parts.next());
        if matches!(kind, Some("missing" | "ambiguous")) && size.is_none() {
            continue;
        }
        let (Some(id), Some(_), Some(Ok(size))) = (id, kind, size.map(str::parse::<usize>)) else {
            break false;
        };
        let mut contents = vec![0; size];
        reader.read_exact(&mut contents)?;
        let mut newline = [0];
        let _ = reader.read_exact(&mut newline);
        blobs.insert(id.to_string(), contents);
    };
    drop(reader);
    if !complete {
        // Git may still have more to write, and would wait for it to be
        // read until the deadline; dropping `process` stops it.
        log::warn!(
            "git cat-file --batch printed {:?}; stopped reading",
            header.trim_end()
        );
        return Ok(blobs);
    }
    let stderr = process.collect(&errors)?;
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

    /// Where a test's new worktree goes: beside its repository, in the
    /// test's own temporary folder, never in the real `~/heatblast/workspaces`.
    pub fn worktree_path(repo: &Path, branch: &str) -> PathBuf {
        default_worktree_path(&repo.with_file_name("worktrees"), repo, branch)
    }

    /// A repository with one commit on `main`, inside a temporary folder.
    ///
    /// Git makes it once and each test gets a copy: some 170 tests want one,
    /// and three `git`s for each was most of what the suite started. To Git
    /// the copy's files have been touched but not changed.
    pub fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().canonicalize().unwrap().join("app");
        std::fs::create_dir(&repo).unwrap();
        for (path, file) in first_commit() {
            let path = repo.join(path);
            match file {
                None => std::fs::create_dir(path).unwrap(),
                Some((bytes, permissions)) => {
                    std::fs::write(&path, bytes).unwrap();
                    std::fs::set_permissions(&path, permissions.clone()).unwrap();
                }
            }
        }
        (dir, repo)
    }

    /// A file's contents and permissions, or `None` for a folder.
    type Copied = Option<(Vec<u8>, std::fs::Permissions)>;

    /// What [`repo`] copies: everything in a new repository with one commit,
    /// each folder before what's in it. Kept in memory, so nothing is left
    /// in the temporary folder. Git's sample hooks are left out.
    fn first_commit() -> &'static [(PathBuf, Copied)] {
        static MADE: OnceLock<Vec<(PathBuf, Copied)>> = OnceLock::new();
        MADE.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path();
            git(repo, &["init", "-q"]);
            std::fs::write(repo.join("README.md"), "hello\n").unwrap();
            std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
            git(repo, &["add", "."]);
            git(repo, &["commit", "-qm", "first"]);
            let mut made = Vec::new();
            let mut folders = vec![PathBuf::new()];
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(repo.join(&folder)).unwrap() {
                    let entry = entry.unwrap();
                    let path = folder.join(entry.file_name());
                    let info = entry.metadata().unwrap();
                    if info.is_dir() {
                        made.push((path.clone(), None));
                        folders.push(path);
                    } else if path.extension().is_none_or(|kind| kind != "sample") {
                        let bytes = std::fs::read(entry.path()).unwrap();
                        made.push((path, Some((bytes, info.permissions()))));
                    }
                }
            }
            made
        })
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
        assert_eq!(entries[1].locked.as_deref(), Some(""));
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
    fn a_plain_folder_is_told_from_a_broken_repository() {
        let (dir, repo) = repo();
        std::fs::create_dir(repo.join("src")).unwrap();
        assert_eq!(project_at(&repo.join("src")).unwrap(), Some(repo.clone()));
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(project_at(&plain).unwrap(), None);
        // An empty `.git`, and one that names a folder that's gone.
        std::fs::create_dir(plain.join(".git")).unwrap();
        assert!(project_at(&plain).is_err());
        std::fs::remove_dir(plain.join(".git")).unwrap();
        std::fs::write(plain.join(".git"), "gitdir: /gone\n").unwrap();
        assert!(project_at(&plain).is_err());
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

    /// Every branch, with its commit, and the worktrees' branches.
    fn names(repo: &Path) -> (String, Vec<Option<String>>) {
        let refs = ["for-each-ref", "--format=%(refname) %(objectname)"];
        let worktrees = list_worktrees(repo).unwrap().into_iter();
        (
            run(repo, &refs).unwrap(),
            worktrees.map(|w| w.branch).collect(),
        )
    }

    #[test]
    fn renaming_a_branch_tells_the_ones_made_from_it() {
        let (dir, repo) = repo();
        let home = dir.path().join("worktrees");
        let make = |branch: &str, start: &str| {
            let start = format!("refs/heads/{start}");
            create_worktree(&repo, &home, branch, Some(&start))
                .unwrap()
                .path
        };
        let feat = make("feat", "main");
        let child = make("child", "feat");
        // Made from it by hand, which only Git's log says, and one recorded
        // whose worktree is gone.
        let by_hand = repo.with_file_name("by-hand");
        let at = by_hand.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "hand", at, "feat"]);
        git(&repo, &["branch", "bare", "feat"]);
        record_base(&repo, "bare", "refs/heads/feat").unwrap();
        // And one by hand that never had a worktree.
        git(&repo, &["branch", "quiet", "feat"]);

        let renamed = rename_branch(&repo, &feat, "feat", "ui/login").unwrap();
        assert_eq!(renamed.lost, [""; 0]);
        assert!(!renamed.on_origin);
        let entry = worktree_entry(&repo, &feat).unwrap().unwrap();
        assert_eq!(entry.branch.as_deref(), Some("ui/login"));
        assert!(!ref_exists(&repo, "refs/heads/feat"));
        for path in [&child, &by_hand] {
            let base = base_for(&repo, path);
            assert_eq!(base.base.as_deref(), Some("refs/heads/ui/login"));
            assert_eq!(base.note, None);
        }
        for branch in ["bare", "quiet"] {
            assert_eq!(recorded_bases(&repo)[branch], "refs/heads/ui/login");
        }
        // Its own is as it was, and so is one made from another branch.
        let base = base_for(&repo, &feat);
        assert_eq!(base.base.as_deref(), Some("refs/heads/main"));

        git(
            &repo,
            &["update-ref", "refs/remotes/origin/ui/login", "main"],
        );
        let renamed = rename_branch(&repo, &feat, "ui/login", "login").unwrap();
        assert!(renamed.on_origin);
        assert!(ref_exists(&repo, "refs/remotes/origin/ui/login"));
    }

    #[test]
    fn renaming_a_branch_never_replaces_another() {
        let (_dir, repo) = repo();
        let feat = worktree_path(&repo, "feat");
        add_worktree(&repo, &feat, "feat", Some("main")).unwrap();
        let feat = listed_path(&repo, &feat);
        empty_commit(&feat, "only on feat");
        git(&repo, &["branch", "taken"]);
        git(&repo, &["remote", "add", "origin", "nowhere"]);
        // Then `@{-1}` is short for `gone`, which is free.
        git(&repo, &["switch", "-qc", "gone"]);
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["branch", "-qD", "gone"]);
        // One without commits yet is only in its worktree's HEAD.
        let spare = worktree_path(&repo, "spare");
        git(
            &repo,
            &["worktree", "add", "-q", "--detach", spare.to_str().unwrap()],
        );
        git(&spare, &["switch", "-q", "--orphan", "empty"]);
        let before = names(&repo);
        let refused = |old: &str, new: &str| {
            let error = rename_branch(&repo, &feat, old, new).unwrap_err();
            assert_eq!(names(&repo), before, "{new}");
            format!("{error:#}")
        };
        let said = refused("feat", "taken");
        assert_eq!(said, "another branch has this name");
        let said = refused("feat", "taken/more");
        assert!(said.contains("cannot create"), "{said}");
        let said = refused("feat", "two words");
        assert!(said.contains("isn't a valid branch name"), "{said}");
        let said = refused("feat", "@{-1}");
        assert!(said.contains("isn't a valid branch name"), "{said}");
        let said = refused("feat", "origin/feat");
        assert!(said.contains("would hide origin's branches"), "{said}");
        let said = refused("feat", "empty");
        assert_eq!(said, "another branch has this name");
        // It has moved to another branch since.
        let said = refused("taken", "other");
        assert!(said.contains("isn't checked out here any more"), "{said}");
    }

    /// Commits a new file, so that a branch has something to lose.
    fn commit_file(path: &Path, name: &str) -> String {
        std::fs::write(path.join(name), name).unwrap();
        git(path, &["add", name]);
        let id = ["-c", "user.name=T", "-c", "user.email=t@example.invalid"];
        run(path, &[&id[..], &["commit", "-qm", name]].concat()).unwrap();
        head_of(path, "HEAD")
    }

    /// Two branches whose names the disk takes for one, with one of them
    /// packed: Git would take the other's commit for its own and drop both.
    /// Where the disk tells them apart, they're like any others.
    #[test]
    fn a_branch_the_disk_takes_for_another_isnt_renamed() {
        for (name, alias) in [("login", "LOGIN"), ("caf\u{e9}", "cafe\u{301}")] {
            let (_dir, repo) = repo();
            let path = worktree_path(&repo, "wt");
            add_worktree(&repo, &path, name, Some("main")).unwrap();
            let path = listed_path(&repo, &path);
            let tip = commit_file(&path, "new.txt");
            let one_name = |a: &str, b: &str| {
                let files = tempfile::tempdir_in(&repo).unwrap();
                std::fs::write(files.path().join(a), "").unwrap();
                files.path().join(b).exists()
            };
            if one_name(name, alias) {
                // Changing only that isn't supported there.
                rename_branch(&repo, &path, name, alias).unwrap_err();
            }
            git(&repo, &["pack-refs", "--all"]);
            let main = head_of(&repo, "main");
            let file = repo.join(".git/refs/heads").join(alias);
            std::fs::write(file, format!("{main}\n")).unwrap();
            let before = local_branches(&repo).unwrap();
            assert_eq!((&before[name], &before[alias]), (&tip, &main));
            let renamed = rename_branch(&repo, &path, name, "other");
            let after = local_branches(&repo).unwrap();
            if one_name(name, alias) {
                let said = format!("{:#}", renamed.unwrap_err());
                assert!(said.contains("can't tell"), "{said}");
                assert_eq!(after, before);
            } else {
                renamed.unwrap();
                assert_eq!((&after["other"], &after[alias]), (&tip, &main));
            }
        }
    }

    /// While another Git has a lock that the rename needs, it's refused, and
    /// everything is as it was. After, it works.
    #[test]
    fn a_rename_that_meets_a_lock_leaves_everything_as_it_was() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        let path = listed_path(&repo, &path);
        commit_file(&path, "new.txt");
        git(&repo, &["config", "branch.feat.description", "kept"]);
        let state = || {
            let config = std::fs::read_to_string(repo.join(".git/config")).unwrap();
            (names(&repo), config)
        };
        let before = state();
        let git_dir = linked_git_dir(&path).unwrap();
        for lock in [
            git_dir.join("HEAD.lock"),
            repo.join(".git/config.lock"),
            repo.join(".git/refs/heads/feat.lock"),
            repo.join(".git/packed-refs.lock"),
        ] {
            std::fs::write(&lock, "").unwrap();
            let error = rename_branch(&repo, &path, "feat", "login").unwrap_err();
            std::fs::remove_file(&lock).unwrap();
            let said = format!("{error:#}");
            assert!(
                said.starts_with("another Git has this branch locked"),
                "{said}"
            );
            assert_eq!(state(), before, "{lock:?}");
            assert_eq!(run(&path, &["status", "--porcelain"]).unwrap(), "");
        }
        rename_branch(&repo, &path, "feat", "login").unwrap();
        let kept = run(&repo, &["config", "branch.login.description"]).unwrap();
        assert_eq!(kept.trim(), "kept");
    }

    /// Just before Git is asked, something else moves the branch away and
    /// makes one by the new name. That one isn't this one, to be put back,
    /// even at the same commit.
    #[test]
    fn a_failed_rename_leaves_anothers_branch_alone() {
        for start in ["main", "moved"] {
            let (_dir, repo) = repo();
            let path = worktree_path(&repo, "feat");
            add_worktree(&repo, &path, "feat", Some("main")).unwrap();
            let tip = commit_file(&path, "new.txt");
            git(&repo, &["branch", "-m", "feat", "moved"]);
            git(&repo, &["branch", "login", start]);
            let before = local_branches(&repo).unwrap();
            let error = move_branch(&repo, "feat", "login", &tip).unwrap_err();
            assert_eq!(local_branches(&repo).unwrap(), before, "from {start}");
            // It says where the work is.
            assert!(format!("{error:#}").contains(&tip), "{error:#}");
        }
    }

    /// Git still lists a worktree whose folder is another repository's by now.
    #[test]
    fn a_rename_is_refused_in_another_repositorys_folder() {
        let (dir, ours) = repo();
        let theirs = clone_of(&ours, "theirs");
        let path = dir.path().join("wt");
        add_worktree(&ours, &path, "feat", Some("main")).unwrap();
        let path = listed_path(&ours, &path);
        std::fs::remove_dir_all(&path).unwrap();
        add_worktree(&theirs, &path, "feat", Some("main")).unwrap();
        let before = (names(&ours), names(&theirs));
        let error = rename_branch(&ours, &path, "feat", "login").unwrap_err();
        assert!(
            format!("{error:#}").contains("another repository"),
            "{error:#}"
        );
        assert_eq!((names(&ours), names(&theirs)), before);
    }

    /// A branch made from this one can have an accent apart from its letter,
    /// as one from another system can.
    #[test]
    fn a_rename_tells_a_branch_with_its_accents_apart() {
        let (_dir, repo) = repo();
        let feat = worktree_path(&repo, "feat");
        add_worktree(&repo, &feat, "feat", Some("main")).unwrap();
        let feat = listed_path(&repo, &feat);
        let child = "cafe\u{301}";
        let at = repo.with_file_name("child");
        let args = [
            "worktree",
            "add",
            "-q",
            "-b",
            child,
            at.to_str().unwrap(),
            "feat",
        ];
        let spelled = ["-c", "core.precomposeunicode=false"];
        run(&repo, &[&spelled[..], &args].concat()).unwrap();
        let entry = worktree_entry(&repo, &at).unwrap().unwrap();
        assert_eq!(entry.branch.as_deref(), Some(child));
        for (old, new) in [("feat", "login"), ("login", "ui")] {
            let renamed = rename_branch(&repo, &feat, old, new).unwrap();
            assert_eq!(renamed.lost, [""; 0]);
            let base = base_for(&repo, &at);
            assert_eq!(base.base, Some(format!("refs/heads/{new}")));
            assert_eq!(base.note, None);
        }
    }

    /// Into a folder of its own name and back; but not into one the disk has
    /// by another spelling, where Git would list it as `Feat/login`.
    #[test]
    fn a_branch_is_renamed_into_a_folder() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        let path = listed_path(&repo, &path);
        for (old, new) in [("feat", "feat/x"), ("feat/x", "feat"), ("feat", "login")] {
            rename_branch(&repo, &path, old, new).unwrap();
            let branches = local_branches(&repo).unwrap();
            assert!(
                branches.contains_key(new) && branches.len() == 2,
                "{branches:?}"
            );
        }
        git(&repo, &["branch", "Feat/other", "main"]);
        let before = names(&repo);
        let ignores_case = repo.join(".git/head").exists();
        let renamed = rename_branch(&repo, &path, "login", "feat/login");
        assert_eq!(renamed.is_err(), ignores_case);
        assert_eq!(names(&repo) == before, ignores_case);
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
    fn fetch_first_fetches_only_what_the_remote_has_new() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        // Every fetch writes this file, and cloning doesn't.
        let fetched = common_dir(&clone).unwrap().join("FETCH_HEAD");
        assert!(!fetched.exists());

        for start in ["origin/main", "main"] {
            let fresh = fresh_start(&clone, "feat", Some(start)).unwrap();
            assert_eq!(fresh.start, Some(head_of(&repo, "main")));
            assert!(!fetched.exists(), "fetched {start} with nothing new");
        }

        empty_commit(&repo, "pushed by someone else");
        let fresh = fresh_start(&clone, "feat", Some("origin/main")).unwrap();
        assert_eq!(fresh.start, Some(head_of(&repo, "main")));
        assert!(fetched.exists());
    }

    #[test]
    fn fetch_first_replaces_a_tag_left_as_the_remote_branch() {
        let (_dir, repo) = repo();
        let clone = clone_of(&repo, "clone");
        let tip = head_of(&repo, "main");
        // A tag of the very commit the branch is at.
        git(&clone, &["tag", "-a", "old", "-m", "old", "origin/main"]);
        let tag = run(&clone, &["rev-parse", "refs/tags/old"]).unwrap();
        assert_ne!(tag.trim(), tip);
        let tracking = "refs/remotes/origin/main";
        git(&clone, &["update-ref", tracking, tag.trim()]);

        let fresh = fresh_start(&clone, "feat", Some("origin/main")).unwrap();
        assert_eq!(fresh.start.as_deref(), Some(tip.as_str()));
        let now = run(&clone, &["rev-parse", tracking]).unwrap();
        assert_eq!(now.trim(), tip);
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
        let (first, more) = log(&repo, &[&start], 0, 10).unwrap();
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
        let (second, more) = log(&repo, &[&start], 10, 10).unwrap();
        assert!(more);
        assert_eq!(second[0].subject, "commit 15");
        let (third, more) = log(&repo, &[&start], 20, 10).unwrap();
        assert!(!more);
        let subjects: Vec<_> = third.iter().map(|c| c.subject.as_str()).collect();
        assert_eq!(
            subjects,
            ["commit 5", "commit 4", "commit 3", "commit 2", "first"]
        );
    }

    /// With commits made on `main` after `feat` left it, but dated before.
    #[test]
    fn a_history_is_divided_right_whatever_the_dates_say() {
        let (_dir, repo) = repo();
        let commit = |subject: &str, time: u32| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(["-c", "commit.gpgsign=false"])
                .args(["commit", "-q", "--allow-empty", "-m", subject])
                .env("GIT_COMMITTER_DATE", format!("{time} +0000"))
                .status()
                .unwrap();
            assert!(status.success());
            resolve(&repo, "HEAD").unwrap()
        };
        let shared = commit("shared", 1_900_000_000);
        git(&repo, &["switch", "-qc", "feat"]);
        let feat = commit("feat", 1_900_000_100);
        git(&repo, &["switch", "-q", "main"]);
        let mut main = String::new();
        for n in 0..7 {
            main = commit("main", 1_600_000_000 + n);
        }
        // Git alone gets this wrong, which is why `divide` doesn't ask it.
        let git_says = run(&repo, &["rev-list", "main..feat"]).unwrap();
        assert!(git_says.contains(&shared), "{git_says}");
        let divided = divide(&repo, &feat, &main).unwrap().unwrap();
        assert_eq!(
            (divided.new, divided.older),
            (vec![feat.clone()], vec![shared.clone()])
        );

        // With main merged in, where leaving out the merge base fails too.
        git(&repo, &["switch", "-q", "feat"]);
        git(&repo, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merge = resolve(&repo, "HEAD").unwrap();
        let divided = divide(&repo, &merge, &main).unwrap().unwrap();
        assert_eq!(divided.new, [merge, feat]);
        assert_eq!(
            divided.older.iter().collect::<HashSet<_>>(),
            HashSet::from([&main, &shared])
        );
    }

    #[test]
    fn dividing_reads_on_until_the_histories_meet() {
        // Newest first: `new` commits of head's, then what both have.
        let listed = |new: usize, shared: usize| -> String {
            (0..new + shared)
                .map(|n| format!("c{n} c{}\n", n + 1))
                .collect()
        };
        assert_eq!(divide_listed(&listed(9, 0), false, "c0", "c0"), {
            let older = vec!["c0".to_string()];
            Some(Divided { new: vec![], older })
        });
        // The base is listed, but main has a commit that leads elsewhere.
        let apart = format!("{}m x\n", listed(9, 0));
        assert_eq!(divide_listed(&apart, false, "c0", "m"), None);
        let divided = divide_listed(&listed(9, 1), false, "c0", "c9").unwrap();
        assert_eq!((divided.new.len(), divided.older), (9, vec!["c9".into()]));
        // Behind its base: nothing new, and it goes on from head itself.
        let divided = divide_listed(&listed(9, 1), false, "c5", "c0").unwrap();
        assert_eq!((divided.new.len(), divided.older), (0, vec!["c5".into()]));

        // main was merged in, and its commit `late`, made on `shared`, is
        // dated so long ago that it's not listed yet: `shared` isn't new.
        let mut listed = "merge feat main\nfeat shared\nmain late\nshared c0\n".to_string();
        listed.extend((0..2_000).map(|n| format!("c{n} c{}\n", n + 1)));
        assert_eq!(divide_listed(&listed, false, "merge", "main"), None);
        listed.push_str("late shared\n");
        let divided = divide_listed(&listed, false, "merge", "main").unwrap();
        assert_eq!(divided.new, ["merge", "feat"]);
        assert_eq!(divided.older, ["main", "shared"]);
    }

    /// Every parent dated after the commit made on it: once a scan of the
    /// whole list per commit, which would make this test very slow.
    #[test]
    fn a_history_listed_backwards_is_divided_in_one_pass() {
        let count = 50_000;
        let mut listed = "c0\n".to_string();
        listed.extend((1..count).map(|n| format!("c{n} c{}\n", n - 1)));
        let head = format!("c{}", count - 1);
        let divided = divide_listed(&listed, true, &head, "c0").unwrap();
        assert_eq!(divided.new.len(), count - 1);
        assert_eq!(divided.older, ["c0"]);
    }

    /// Made-up histories with made-up dates, listed as Git does and cut off
    /// anywhere: the answer is right, or there's none yet.
    #[test]
    fn a_history_cut_off_anywhere_is_never_divided_wrong() {
        let mut state = 1u64;
        let mut random = |below: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 33) as usize % below
        };
        let mut answered = 0;
        for round in 0..400 {
            // Commit n's parents come before it. Some dates are wrong.
            let count = 30;
            let parents: Vec<Vec<usize>> = (0..count)
                .map(|n| {
                    let some = if n == 0 { 0 } else { 1 + random(5) / 4 };
                    let set: HashSet<_> = (0..some).map(|_| n - 1 - random(n.min(4))).collect();
                    set.into_iter().collect()
                })
                .collect();
            let wrong = 2 + round % 10;
            let dates: Vec<usize> = (0..count)
                .map(|n| if random(wrong) == 0 { random(count) } else { n })
                .collect();
            let (head, base) = (count - 1, count - 2 - random(8));
            let history = |tips: &[usize]| {
                let mut waiting = tips.to_vec();
                let (mut seen, mut listed) = (HashSet::new(), Vec::new());
                while let Some(at) = (0..waiting.len()).max_by_key(|&i| dates[waiting[i]]) {
                    let n = waiting.swap_remove(at);
                    if seen.insert(n) {
                        listed.push(n);
                        waiting.extend(&parents[n]);
                    }
                }
                listed
            };
            let theirs: HashSet<_> = history(&[base]).into_iter().collect();
            let listed = history(&[head, base]);
            let lines: Vec<String> = listed
                .iter()
                .map(|&n| {
                    let ids = std::iter::once(&n).chain(&parents[n]);
                    ids.map(|n| format!("c{n}")).collect::<Vec<_>>().join(" ") + "\n"
                })
                .collect();
            let right: Vec<_> = listed
                .iter()
                .filter(|n| !theirs.contains(n))
                .map(|n| format!("c{n}"))
                .collect();
            let (head, base) = (format!("c{head}"), format!("c{base}"));
            for cut in 0..=lines.len() {
                let all = cut == lines.len();
                let divided = divide_listed(&lines[..cut].concat(), all, &head, &base);
                assert!(divided.is_some() || !all);
                if let Some(divided) = divided {
                    assert_eq!(divided.new, right, "round {round}, cut at {cut}");
                    answered += usize::from(!all);
                }
            }
        }
        assert!(answered > 1_000, "it hardly ever stops early: {answered}");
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

    #[test]
    fn removing_refuses_untracked_files_whatever_status_shows() {
        let (_dir, repo) = repo();
        git(&repo, &["config", "status.showUntrackedFiles", "no"]);
        let path = worktree_path(&repo, "feat");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat",
                path.to_str().unwrap(),
            ],
        );
        std::fs::write(path.join("draft.md"), "not committed\n").unwrap();
        assert!(remove_worktree(&repo, &path, false).is_err());
        assert!(path.join("draft.md").is_file());
        remove_worktree(&repo, &path, true).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_branch_knows_which_commits_only_it_has() {
        let (_dir, repo) = repo();
        // A name that starts as the branch's does isn't taken for it.
        git(&repo, &["branch", "feat/one"]);
        let path = worktree_path(&repo, "feat/one");
        git(
            &repo,
            &["worktree", "add", "-q", path.to_str().unwrap(), "feat/one"],
        );
        let only_here = || branch_tip(&repo, "feat/one", &[]).unwrap().only_here;
        assert_eq!(only_here(), Some(0));
        git(&path, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "b"]);
        assert_eq!(only_here(), Some(2));
        assert_eq!(
            branch_of(&repo, &path, &[]),
            branch_tip(&repo, "feat/one", &[])
        );
        git(&repo, &["branch", "feat/one-more", "feat/one~1"]);
        assert_eq!(only_here(), Some(1));
        // Pushed counts as kept.
        git(
            &repo,
            &["update-ref", "refs/remotes/origin/feat/one", "feat/one"],
        );
        assert_eq!(only_here(), Some(0));

        let tip = branch_tip(&repo, "feat/one", &[]).unwrap();
        assert!(delete_branch(&repo, &tip).is_err(), "checked out");
        git(&path, &["switch", "-q", "--detach"]);
        assert_eq!(branch_of(&repo, &path, &[]), None);
        delete_branch(&repo, &tip).unwrap();
        assert_eq!(branch_tip(&repo, "feat/one", &[]), None);
        assert!(branch_tip(&repo, "feat/one-more", &[]).is_some());
    }

    #[test]
    fn a_squashed_branch_is_known_to_be_in_its_base() {
        let (_dir, repo) = repo();
        let write = |name: &str, text: &str| {
            std::fs::write(repo.join(name), text).unwrap();
            git(&repo, &["add", name]);
            git(&repo, &["commit", "-qm", name]);
        };
        let in_base = |branch: &str| {
            branch_tip(&repo, branch, &["main".into(), "main".into()])
                .unwrap()
                .in_base
        };
        git(&repo, &["switch", "-qc", "feat"]);
        write("a.txt", "a\n");
        write("b.txt", "b\n");
        assert_eq!(in_base("feat"), None);

        // Squashed, with other work on main after it.
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["merge", "-q", "--squash", "feat"]);
        git(&repo, &["commit", "-qm", "feat (#1)"]);
        write("later.txt", "later\n");
        assert_eq!(in_base("feat").as_deref(), Some("main"));
        assert_eq!(branch_tip(&repo, "feat", &[]).unwrap().in_base, None);
        // Never found in itself.
        assert_eq!(in_base("main"), None);

        // One more commit, not on main.
        git(&repo, &["switch", "-q", "feat"]);
        write("c.txt", "c\n");
        assert_eq!(in_base("feat"), None);
        git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);

        // Main then took the work out again, so only the branch has it.
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["rm", "-q", "a.txt"]);
        git(&repo, &["commit", "-qm", "drop a"]);
        assert_eq!(in_base("feat"), None);

        // Work done and undone isn't on main, though merging it is a no-op.
        git(&repo, &["switch", "-qc", "undone"]);
        write("try.txt", "try\n");
        git(&repo, &["revert", "--no-edit", "HEAD"]);
        assert_eq!(in_base("undone"), None);

        // A plain merge counts, as does a branch with nothing of its own.
        git(&repo, &["branch", "-q", "plain", "main"]);
        assert_eq!(in_base("plain").as_deref(), Some("main"));
    }

    /// One that's moved on since is kept, as is one a rebase goes back to.
    /// What Git's config said about a deleted one goes with it.
    #[test]
    fn a_branch_is_deleted_only_at_the_commit_that_was_looked_at() {
        let (_dir, repo) = repo();
        let at = |name: &str| resolve(&repo, name).unwrap();
        for name in ["gone", "gone.too", "moved", "rebasing", "elsewhere"] {
            git(&repo, &["branch", "-q", name]);
            record_base(&repo, name, "refs/heads/main").unwrap();
        }
        let picked: Vec<_> = ["gone", "moved", "rebasing", "gone.too", "elsewhere"]
            .map(|name| Doomed {
                name: name.to_string(),
                commit: at(name),
                holds: Vec::new(),
            })
            .to_vec();
        git(&repo, &["switch", "-q", "moved"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "new"]);
        git(&repo, &["switch", "-q", "main"]);
        let rebase = common_dir(&repo).unwrap().join("rebase-merge");
        std::fs::create_dir(&rebase).unwrap();
        std::fs::write(rebase.join("head-name"), "refs/heads/rebasing\n").unwrap();
        git(&repo, &["branch", "-qD", "elsewhere"]);

        let kept = delete_branches(&repo, &picked).unwrap();
        assert_eq!((&kept[0], &kept[3]), (&None, &None));
        // Someone else deleted it, so it isn't said to be kept.
        assert_eq!(kept[4], None);
        assert!(kept[1].as_ref().unwrap().contains("changed"), "{kept:?}");
        assert!(kept[2].as_ref().unwrap().contains("checked out"));
        let exists = |name: &str| ref_exists(&repo, &format!("refs/heads/{name}"));
        assert!(!exists("gone") && !exists("gone.too"));
        assert!(exists("moved") && exists("rebasing"));
        let mut recorded: Vec<_> = recorded_bases(&repo).into_keys().collect();
        recorded.sort();
        assert_eq!(recorded, ["moved", "rebasing"]);
    }

    /// Squashed onto main, and main then taken back to before that.
    #[test]
    fn a_branch_is_kept_once_its_base_has_moved() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "feat"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-qm", "a"]);
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["merge", "-q", "--squash", "feat"]);
        git(&repo, &["commit", "-qm", "a (#1)"]);
        let tip = branch_tip(&repo, "feat", &["main".into()]).unwrap();
        assert_eq!(tip.in_base.as_deref(), Some("main"));
        git(&repo, &["reset", "-q", "--hard", "HEAD~1"]);
        let error = delete_branch(&repo, &tip).unwrap_err().to_string();
        assert_eq!(error, "main has just changed");
        assert!(ref_exists(&repo, "refs/heads/feat"));
        git(&repo, &["merge", "-q", "feat"]);
        let tip = branch_tip(&repo, "feat", &["main".into()]).unwrap();
        delete_branch(&repo, &tip).unwrap();
        assert!(!ref_exists(&repo, "refs/heads/feat"));
    }

    /// The one ref that kept a branch's commits is pruned after the last
    /// look, before the delete.
    #[test]
    fn a_branch_is_kept_once_what_kept_its_commits_is_gone() {
        let (_dir, repo) = repo();
        for name in ["topic", "partly"] {
            git(&repo, &["switch", "-qc", name, "main"]);
            git(&repo, &["commit", "-q", "--allow-empty", "-m", name]);
            let remote = format!("refs/remotes/origin/{name}");
            git(&repo, &["update-ref", &remote, name]);
        }
        // One more, which was said to be lost, on top of one that's kept.
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "more"]);
        git(&repo, &["switch", "-q", "main"]);
        for (name, count) in [("topic", 0), ("partly", 1)] {
            let tip = branch_tip(&repo, name, &["main".into()]).unwrap();
            assert_eq!((&tip.in_base, tip.only_here), (&None, Some(count)));
            let remote = format!("refs/remotes/origin/{name}");
            assert_eq!(tip.holds.len(), 1);
            assert_eq!(tip.holds[0].0, remote);
            git(&repo, &["update-ref", "-d", &remote]);
            let error = delete_branch(&repo, &tip).unwrap_err().to_string();
            assert_eq!(error, format!("origin/{name} has just changed"));
            assert!(ref_exists(&repo, &format!("refs/heads/{name}")));
            // Looked at again, it says so, and that's agreed to.
            let tip = branch_tip(&repo, name, &["main".into()]).unwrap();
            assert_eq!(tip.only_here, Some(count + 1));
            delete_branch(&repo, &tip).unwrap();
        }
    }

    /// History that takes more than one ref to keep.
    #[test]
    fn every_ref_a_branchs_commits_need_is_held() {
        let (_dir, repo) = repo();
        for name in ["a", "b"] {
            git(&repo, &["switch", "-qc", name, "main"]);
            git(&repo, &["commit", "-q", "--allow-empty", "-m", name]);
            git(&repo, &["tag", "-am", name, &format!("v-{name}")]);
        }
        git(&repo, &["switch", "-qc", "both", "a"]);
        git(&repo, &["merge", "-q", "--no-ff", "-m", "both", "b"]);
        git(&repo, &["switch", "-q", "main"]);
        git(&repo, &["branch", "-qD", "a", "b"]);
        let tip = branch_tip(&repo, "both", &[]).unwrap();
        assert_eq!(tip.only_here, Some(1));
        let mut held: Vec<_> = tip.holds.iter().map(|(full, _)| full.as_str()).collect();
        held.sort();
        assert_eq!(held, ["refs/tags/v-a", "refs/tags/v-b"]);
        git(&repo, &["tag", "-d", "v-b"]);
        assert!(delete_branch(&repo, &tip).is_err());
        let tip = branch_tip(&repo, "both", &[]).unwrap();
        assert_eq!(tip.only_here, Some(2));
        delete_branch(&repo, &tip).unwrap();
    }

    /// A detached worktree's commits were on a remote branch, which was
    /// pruned while the folder was being deleted.
    #[test]
    fn a_detached_worktrees_commits_are_kept_if_nothing_else_does() {
        let (_dir, repo) = repo();
        let ours = || run(&repo, &["for-each-ref", "refs/heatblast"]).unwrap();
        for pruned in [false, true] {
            let path = worktree_path(&repo, "loose");
            let to = path.to_str().unwrap();
            git(&repo, &["worktree", "add", "-q", "--detach", to]);
            git(&path, &["commit", "-q", "--allow-empty", "-m", "work"]);
            let head = resolve(&path, "HEAD").unwrap();
            git(&repo, &["update-ref", "refs/remotes/origin/work", &head]);
            let entry = worktree_entry(&repo, &path).unwrap().unwrap();
            let loose = loose_commits(&repo, &entry).unwrap();
            assert_eq!(loose.count, Some(0));
            // Refused, it's as it was.
            std::fs::write(path.join("new"), "x").unwrap();
            assert!(remove_detached(&repo, &path, false, &head, &loose.holds).is_err());
            assert_eq!(ours(), "");
            std::fs::remove_file(path.join("new")).unwrap();
            if pruned {
                git(&repo, &["update-ref", "-d", "refs/remotes/origin/work"]);
            }
            let made = remove_detached(&repo, &path, false, &head, &loose.holds).unwrap();
            assert!(!path.exists());
            assert_eq!(made.is_some(), pruned);
            assert_eq!(
                made.and_then(|name| resolve(&repo, &name)),
                pruned.then_some(head)
            );
            assert_eq!(ours(), "");
        }
    }

    /// The ref that kept a branch's commits became another name for that
    /// branch after the last look: it's at the same commit, and keeps nothing.
    #[test]
    fn a_ref_that_became_an_alias_doesnt_count_as_a_backup() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "topic"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        git(&repo, &["switch", "-q", "main"]);
        let backup = "refs/remotes/origin/topic";
        git(&repo, &["update-ref", backup, "topic"]);
        let tip = branch_tip(&repo, "topic", &[]).unwrap();
        assert_eq!(tip.only_here, Some(0));
        git(&repo, &["symbolic-ref", backup, "refs/heads/topic"]);
        let error = delete_branch(&repo, &tip).unwrap_err().to_string();
        assert_eq!(error, "origin/topic has just changed");
        assert_eq!(resolve(&repo, "refs/heads/topic"), Some(tip.commit.clone()));
        // Nothing is left locked, and with a real one again it goes.
        git(&repo, &["symbolic-ref", "-d", backup]);
        git(&repo, &["update-ref", backup, "topic"]);
        delete_branch(&repo, &tip).unwrap();
        assert!(!ref_exists(&repo, "refs/heads/topic"));
    }

    /// While Heatblast has the refs locked, nothing else can change them.
    #[test]
    fn refs_cant_move_between_the_last_look_and_the_change() {
        let (_dir, repo) = repo();
        git(&repo, &["branch", "topic"]);
        git(&repo, &["update-ref", "refs/remotes/origin/topic", "topic"]);
        let at = resolve(&repo, "topic").unwrap();
        let hold = ("refs/remotes/origin/topic".to_string(), at.clone());
        let delete = || vec![format!("delete refs/heads/topic {at}")];
        update_refs(&repo, delete(), [&hold].into_iter(), || {
            for args in [
                ["update-ref", "-d", "refs/remotes/origin/topic"].as_slice(),
                &["symbolic-ref", &hold.0, "refs/heads/topic"],
                &["branch", "-f", "topic", "main"],
            ] {
                assert!(run(&repo, args).is_err(), "{args:?}");
            }
            Ok(())
        })
        .unwrap();
        assert!(!ref_exists(&repo, "refs/heads/topic"));
        assert!(ref_exists(&repo, &hold.0));
        // Not allowed, nothing changes and nothing stays locked.
        let delete = vec![format!("delete {} {at}", hold.0)];
        assert!(update_refs(&repo, delete, [].iter(), || bail!("no")).is_err());
        git(&repo, &["update-ref", "-d", &hold.0]);
    }

    /// Recovered commits get a branch of their own, not one that's there,
    /// and a removal leaves another's ref for the same commit alone.
    #[test]
    fn recovering_commits_touches_nothing_that_was_there() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "loose");
        let to = path.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "--detach", to]);
        git(&path, &["commit", "-q", "--allow-empty", "-m", "work"]);
        let head = resolve(&path, "HEAD").unwrap();
        let taken = format!("recovered-{}", &head[..12]);
        git(&repo, &["branch", &taken, "main"]);
        let main = resolve(&repo, "main");
        assert_ne!(pin_name(&head), pin_name(&head));
        let others = pin_name(&head);
        git(&repo, &["update-ref", &others, &head]);

        std::fs::write(path.join("new"), "x").unwrap();
        assert!(remove_detached(&repo, &path, false, &head, &[]).is_err());
        assert_eq!(resolve(&repo, &others).as_ref(), Some(&head));
        std::fs::remove_file(path.join("new")).unwrap();
        // What kept them isn't there.
        let gone = [("refs/remotes/origin/gone".to_string(), head.clone())];
        let made = remove_detached(&repo, &path, false, &head, &gone).unwrap();
        assert_eq!(made, Some(format!("{taken}-2")));
        assert_eq!(resolve(&repo, &format!("{taken}-2")).as_ref(), Some(&head));
        assert_eq!(resolve(&repo, &taken), main);
        let ours = run(
            &repo,
            &["for-each-ref", "--format=%(refname)", "refs/heatblast"],
        );
        assert_eq!(ours.unwrap().trim(), others);
    }

    /// Git drops its record of a worktree even when it can't delete all of
    /// the folder, and then says it failed.
    #[cfg(unix)]
    #[test]
    fn a_half_deleted_worktrees_commits_are_kept() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "loose");
        let to = path.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "--detach", to]);
        let stuck = path.join("stuck");
        std::fs::create_dir(&stuck).unwrap();
        std::fs::write(stuck.join("file"), "x").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", "work"]);
        let head = resolve(&path, "HEAD").unwrap();
        let allow = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&stuck, mode).unwrap();
        };
        allow(0o555);
        let gone = [("refs/remotes/origin/gone".to_string(), head.clone())];
        let result = remove_detached(&repo, &path, false, &head, &gone);
        allow(0o755);
        let error = format!("{:#}", result.unwrap_err());
        let entry = worktree_entry(&repo, &path).unwrap();
        let kept = resolve(&repo, &format!("recovered-{}", &head[..12]));
        match entry {
            // Its own HEAD still has them.
            Some(entry) => assert_eq!(entry.head, Some(head)),
            None => {
                assert_eq!(kept, Some(head), "{error}");
                assert!(
                    error.contains("its commits are kept as recovered-"),
                    "{error}"
                );
            }
        }
    }

    /// Another name for a branch leads nowhere once the branch is gone.
    #[test]
    fn an_alias_doesnt_keep_a_branchs_commits() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "feat"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "a"]);
        for alias in [
            "refs/heads/alias",
            "refs/remotes/o/alias",
            "refs/tags/alias",
        ] {
            git(&repo, &["symbolic-ref", alias, "refs/heads/feat"]);
        }
        git(
            &repo,
            &["symbolic-ref", "refs/heads/again", "refs/heads/alias"],
        );
        let only_here = || branch_tip(&repo, "feat", &[]).unwrap().only_here;
        assert_eq!(only_here(), Some(1));
        // With the branch there, an alias is nothing to lose.
        assert_eq!(branch_tip(&repo, "alias", &[]).unwrap().only_here, Some(0));
        // A ref of its own does keep them.
        git(&repo, &["update-ref", "refs/remotes/o/feat", "feat"]);
        assert_eq!(only_here(), Some(0));
    }

    /// A merge driver can drop what the branch changed, which then looks
    /// like there was nothing to merge.
    #[test]
    fn a_merge_driver_doesnt_make_a_branch_look_merged() {
        for (driver, ours, theirs) in [
            // Keeps the base's side, as is common for lock files. Its name
            // mustn't be taken apart at the `=`.
            ("keep=ours", "a\nBASE\nc\n", "a\nTOPIC\nc\n"),
            // Built in: keeps both sides' lines, so a deleted one is back.
            ("union", "a\nBASE\nc\n", "a\nc\n"),
        ] {
            let (_dir, repo) = repo();
            let write = |text: &str| {
                std::fs::write(repo.join("lock"), text).unwrap();
                git(&repo, &["add", "."]);
                git(&repo, &["commit", "-qm", "lock"]);
            };
            if driver != "union" {
                git(&repo, &["config", "merge.keep=ours.driver", "true"]);
            }
            let info = common_dir(&repo).unwrap().join("info");
            std::fs::create_dir_all(&info).unwrap();
            std::fs::write(info.join("attributes"), format!("lock merge={driver}\n")).unwrap();
            write("a\nb\nc\n");
            git(&repo, &["switch", "-qc", "topic"]);
            write(theirs);
            git(&repo, &["switch", "-q", "main"]);
            write(ours);
            let tip = branch_tip(&repo, "topic", &["main".into()]).unwrap();
            assert_eq!((tip.in_base, tip.only_here), (None, Some(1)), "{driver}");
        }
    }

    /// Git makes a branch started from `origin/main` track it.
    #[test]
    fn a_branch_that_tracks_the_base_isnt_a_copy_of_it() {
        let (_dir, repo) = repo();
        git(&repo, &["remote", "add", "origin", "."]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "main"]);
        git(&repo, &["branch", "-q", "feat"]);
        for name in ["main", "feat"] {
            git(
                &repo,
                &["config", &format!("branch.{name}.remote"), "origin"],
            );
            let merge = format!("branch.{name}.merge");
            git(&repo, &["config", &merge, "refs/heads/main"]);
        }
        assert_eq!(
            with_counterparts(&repo, &["origin/main".into()]),
            ["refs/remotes/origin/main", "refs/heads/main"]
        );
        assert_eq!(
            with_counterparts(&repo, &["main".into()]),
            ["refs/heads/main", "refs/remotes/origin/main"]
        );
    }

    /// GitHub squashes onto `origin/main`; the local `main` is behind it.
    #[test]
    fn a_branch_squashed_on_the_remote_is_found_there() {
        let (_dir, repo) = repo();
        git(&repo, &["switch", "-qc", "feat"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&repo, &["add", "a.txt"]);
        git(&repo, &["commit", "-qm", "a"]);
        git(&repo, &["switch", "-qc", "merged", "main"]);
        git(&repo, &["merge", "-q", "--squash", "feat"]);
        git(&repo, &["commit", "-qm", "a (#1)"]);
        git(&repo, &["remote", "add", "origin", "."]);
        git(&repo, &["update-ref", "refs/remotes/origin/main", "merged"]);
        git(&repo, &["config", "branch.main.remote", "origin"]);
        git(&repo, &["config", "branch.main.merge", "refs/heads/main"]);
        let in_base = |base: &str| branch_tip(&repo, "feat", &[base.into()]).unwrap().in_base;
        assert_eq!(in_base("main").as_deref(), Some("origin/main"));
        assert_eq!(in_base("origin/main").as_deref(), Some("origin/main"));
        // The other way: squashed here, and not pushed.
        git(&repo, &["update-ref", "refs/remotes/origin/main", "main"]);
        git(&repo, &["update-ref", "refs/heads/main", "merged"]);
        assert_eq!(in_base("origin/main").as_deref(), Some("main"));
    }

    #[test]
    fn submodules_count_even_once_deinitialized_as_git_counts_them() {
        let (dir, repo) = repo();
        let lib = dir.path().join("lib");
        std::fs::create_dir(&lib).unwrap();
        git(&lib, &["init", "-q"]);
        git(&lib, &["commit", "-q", "--allow-empty", "-m", "lib"]);
        let file = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
        let add = ["add", lib.to_str().unwrap(), "sub"];
        git(&repo, &[&file[..], &add].concat());
        git(&repo, &["commit", "-qm", "a submodule"]);
        let path = worktree_path(&repo, "feat");
        git(
            &repo,
            &["worktree", "add", "-qb", "feat", path.to_str().unwrap()],
        );
        assert!(!has_submodules(&path).unwrap(), "none checked out yet");
        git(&path, &[&file[..], &["update", "--init"]].concat());
        assert!(has_submodules(&path).unwrap());
        // Its folder is empty again and nothing is uncommitted, but its
        // repository stays in the worktree's Git folder.
        git(&path, &["submodule", "--quiet", "deinit", "-f", "sub"]);
        assert!(!path.join("sub/.git").exists());
        assert!(!has_uncommitted(&path).unwrap());
        assert!(has_submodules(&path).unwrap());
        let refused = remove_worktree(&repo, &path, false).unwrap_err();
        assert!(
            format!("{refused:#}").contains("containing submodules"),
            "{refused:#}"
        );
        remove_worktree(&repo, &path, true).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_lock_is_found_even_with_the_folder_missing() {
        let (_dir, repo) = repo();
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        let path = listed_path(&repo, &path);
        let lock_reason = || worktree_entry(&repo, &path).unwrap().unwrap().locked;
        assert_eq!(lock_reason(), None);
        let lock = ["worktree", "lock", "--reason", "on a USB disk"];
        git(&repo, &[&lock[..], &[path.to_str().unwrap()]].concat());
        std::fs::remove_dir_all(&path).unwrap();
        let reason = lock_reason();
        assert_eq!(reason.as_deref(), Some("on a USB disk"));
    }

    #[test]
    fn a_detached_label_never_cuts_a_character_in_two() {
        let entry = |head: &str| WorktreeEntry {
            path: PathBuf::from("/src/app"),
            branch: None,
            head: Some(head.into()),
            is_main: false,
            is_bare: false,
            locked: None,
            prunable: false,
        };
        assert_eq!(entry("0123456789abcdef").label(), "detached 0123456");
        assert_eq!(entry("abc").label(), "detached abc");
        // Byte 7 falls inside the fourth `é`.
        assert_eq!(entry("éééééé").label(), "detached éééééé");
    }

    #[test]
    fn a_base_that_couldnt_be_recorded_is_said_plainly() {
        let (_dir, repo) = repo();
        // Git won't write its config while another writer holds the lock.
        let lock = common_dir(&repo).unwrap().join("config.lock");
        std::fs::write(&lock, "").unwrap();
        let path = worktree_path(&repo, "feat");
        let note = add_checkout(&repo, &path, "feat", Some("main"), None, Checkout::New)
            .unwrap()
            .unwrap();
        assert_eq!(
            note,
            "Couldn't record that feat started from main, so it's compared with the \
             project's base branch."
        );
    }

    /// What `english_messages` sets, as `(name, value)`, `None` for removed.
    fn locale_of(inherited: &[(&str, &str)]) -> Vec<(String, Option<String>)> {
        let mut cmd = Command::new("git");
        english_messages(&mut cmd, |name| {
            inherited
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, value)| OsString::from(value))
        });
        let mut envs: Vec<_> = cmd
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().into_owned(),
                    value.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        envs.sort();
        envs
    }

    #[test]
    fn git_messages_are_english_but_the_character_set_stays() {
        let set = |name: &str, value: &str| (name.to_string(), Some(value.to_string()));
        let removed = |name: &str| (name.to_string(), None);
        // LANG alone: only the messages change, and LANGUAGE, which "C"
        // ignores anyway, goes.
        assert_eq!(
            locale_of(&[("LANG", "de_DE.UTF-8"), ("LANGUAGE", "de")]),
            [removed("LANGUAGE"), set("LC_MESSAGES", "C")]
        );
        // LC_ALL would override LC_MESSAGES, so it becomes each category.
        let envs = locale_of(&[("LC_ALL", "de_DE.UTF-8"), ("LC_CTYPE", "C")]);
        assert!(envs.contains(&removed("LC_ALL")));
        assert!(envs.contains(&set("LC_CTYPE", "de_DE.UTF-8")));
        assert!(envs.contains(&set("LC_COLLATE", "de_DE.UTF-8")));
        assert!(envs.contains(&set("LC_MESSAGES", "C")));
        // An empty LC_ALL counts as unset.
        assert_eq!(
            locale_of(&[("LC_ALL", "")]),
            [removed("LANGUAGE"), set("LC_MESSAGES", "C")]
        );
    }

    /// Checked against a Git that translates its messages, where there's
    /// one; Apple's Git, for one, doesn't.
    #[test]
    fn a_translating_git_speaks_english() {
        let dir = tempfile::tempdir().unwrap();
        let german = [
            ("LANG", "de_DE.UTF-8"),
            ("LC_ALL", "de_DE.UTF-8"),
            ("LANGUAGE", "de"),
        ];
        let said = |english: bool| {
            let mut cmd = Command::new("git");
            cmd.envs(german).arg("-C").arg(dir.path());
            if english {
                english_messages(&mut cmd, |name| {
                    german
                        .iter()
                        .find(|(n, _)| *n == name)
                        .map(|(_, value)| OsString::from(value))
                });
            }
            let output = cmd.args(["rev-parse", "--git-dir"]).output().unwrap();
            String::from_utf8_lossy(&output.stderr).into_owned()
        };
        if said(false).contains("not a git repository") {
            eprintln!("skipped: this Git doesn't translate its messages");
            return;
        }
        assert!(
            said(true).contains("not a git repository"),
            "{}",
            said(true)
        );
    }

    #[test]
    fn unexpected_batch_output_stops_git_and_keeps_what_was_read() {
        // One blob, a line that isn't a header, then more than a pipe holds,
        // which a Git left running would block on.
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(
            "printf 'aaa blob 3\\nabc\\n'; echo 'warning: odd'; \
             head -c 1000000 /dev/zero; sleep 60",
        );
        let started = Instant::now();
        let blobs = read_batch(&mut cmd, Vec::new(), Duration::from_secs(30)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs.get("aaa").map(Vec::as_slice), Some(&b"abc"[..]));
    }

    #[test]
    fn a_blob_gone_since_it_was_asked_about_is_passed_over() {
        let (_dir, repo) = repo();
        let readme = run(&repo, &["rev-parse", "HEAD:README.md"]).unwrap();
        let readme = readme.trim();
        let input = format!("{}\n{readme}\n", "1".repeat(40));
        let mut cmd = command(&repo);
        cmd.args(["cat-file", "--batch"]);
        let blobs = read_batch(&mut cmd, input.into_bytes(), TIMEOUT).unwrap();
        assert_eq!(blobs.len(), 1);
        assert_eq!(blobs.get(readme).map(Vec::as_slice), Some(&b"hello\n"[..]));
    }

    #[cfg(unix)]
    #[test]
    fn something_left_running_with_gits_pipes_doesnt_hold_up_the_result() {
        // As a hook's `indexer &` does: its output still goes to the pipes.
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 20 & echo done; echo said >&2");
        let started = Instant::now();
        let output = execute(&mut cmd, Some(Vec::new()), Duration::from_secs(15)).unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert!(output.status.success());
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(output.stderr, b"said\n");

        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("sleep 20 & printf 'a\\nb\\n'");
        let mut lines = Vec::new();
        let started = Instant::now();
        stream_command(&mut cmd, &["sh"], 100, false, &mut |line, _, _| {
            lines.push(line.to_vec())
        })
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(lines, [b"a".to_vec(), b"b".to_vec()]);
    }

    #[cfg(unix)]
    #[test]
    fn a_hook_that_starts_something_in_the_background_doesnt_hold_up_commit() {
        use std::os::unix::fs::PermissionsExt as _;
        let (_dir, repo) = repo();
        git(&repo, &["config", "user.name", "Test"]);
        git(&repo, &["config", "user.email", "test@example.invalid"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        let hook = common_dir(&repo).unwrap().join("hooks/post-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\nsleep 20 &\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "a.txt"]);
        let started = Instant::now();
        commit(&repo, "with a hook").unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_folder_whose_git_timed_out_is_left_alone_for_longer_each_time() {
        let dir = Path::new("/mnt/gone");
        let minutes = |n: u64| Duration::from_secs(n * 60);
        let mut stalls = Stalls::default();
        let mut now = Instant::now();
        assert!(!stalls.waiting(dir, now));
        let mut waits = Vec::new();
        for _ in 0..6 {
            waits.push(stalls.timed_out(dir, "status", now).unwrap());
            // The refresh's other commands, timing out with it, count once.
            let soon = now + Duration::from_secs(1);
            assert_eq!(stalls.timed_out(dir, "status", soon), None);
            assert!(stalls.waiting(dir, now + waits[waits.len() - 1] - Duration::from_secs(1)));
            now += waits[waits.len() - 1];
            assert!(!stalls.waiting(dir, now));
        }
        assert_eq!(
            waits,
            [2, 4, 8, 16, 30, 30].map(minutes),
            "doubling, at most half an hour"
        );
        assert!(!stalls.waiting(Path::new("/elsewhere"), now));
        // Answering in time starts again from the shortest.
        stalls.timed_out(dir, "status", now);
        assert!(stalls.answered(dir, "status"));
        assert!(!stalls.waiting(dir, now));
        assert_eq!(stalls.timed_out(dir, "status", now), Some(minutes(2)));
    }

    #[test]
    fn only_gits_own_folder_and_command_count_for_backing_off() {
        let mut cmd = command(Path::new("/src/app"));
        assert_eq!(folder_and_command(&cmd), None, "no command yet");
        // Git's own options come before the command.
        cmd.args(["-c", "status.showUntrackedFiles=all"]);
        cmd.args(["--no-optional-locks", "status", "--porcelain"]);
        assert_eq!(
            folder_and_command(&cmd),
            Some((PathBuf::from("/src/app"), "status".into()))
        );
        assert_eq!(
            folder_and_command(Command::new("opencode").args(["-C", "/x", "run"])),
            None
        );
    }

    /// On a slow disk `rev-parse` answers at once while `status` hangs, and
    /// that ended every wait, so none ever grew.
    #[test]
    fn a_wait_ends_only_when_what_ran_out_of_time_finishes() {
        let dir = Path::new("/mnt/slow");
        let minutes = |n: u64| Some(Duration::from_secs(n * 60));
        let mut stalls = Stalls::default();
        let now = Instant::now();
        assert_eq!(stalls.timed_out(dir, "status", now), minutes(2));
        assert!(!stalls.answered(dir, "rev-parse"));
        assert!(stalls.waiting(dir, now));
        let later = now + Duration::from_secs(121);
        assert_eq!(stalls.timed_out(dir, "status", later), minutes(4));
        // Two that hang both have to finish.
        assert_eq!(stalls.timed_out(dir, "diff", later), None);
        assert!(!stalls.answered(dir, "status"));
        assert!(stalls.answered(dir, "diff"));
        assert!(!stalls.waiting(dir, later));
        // One that never runs again doesn't count against the folder later.
        assert_eq!(stalls.timed_out(dir, "worktree", now), minutes(2));
        assert!(!stalls.answered(dir, "status"));
        let tomorrow = now + Duration::from_secs(24 * 60 * 60);
        assert_eq!(stalls.timed_out(dir, "status", tomorrow), minutes(2));
        assert!(stalls.answered(dir, "status"));
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_keeps_printing_doesnt_hold_up_the_result() {
        // What a hook's `npm run watch &` does: it prints every 50 ms, for
        // 5 s here, after what started it has gone. Git's own output is all
        // that's taken, and at once. Perl, as it can wait between lines
        // itself, where a shell would start a `sleep` for each.
        let mut cmd = Command::new("perl");
        cmd.arg("-e").arg(
            "$| = 1; if (fork) { print \"done\\n\"; exit } \
             for (1..100) { print \"noise\\n\"; select(undef, undef, undef, 0.05) }",
        );
        let started = Instant::now();
        let output = execute(&mut cmd, None, Duration::from_secs(60)).unwrap();
        let took = started.elapsed();
        assert!(took < Duration::from_secs(3), "{took:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.lines().any(|line| line == "done"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn what_git_started_isnt_stopped_by_a_closed_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let finished = dir.path().join("finished");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg("(for i in 1 2 3 4 5 6; do echo noise || exit; sleep 0.1; done; echo > \"$0\") &")
            .arg(&finished);
        execute(&mut cmd, None, Duration::from_secs(60)).unwrap();
        assert!(!finished.exists(), "it was waited for");
        let started = Instant::now();
        while !finished.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "it was stopped"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_last_of_the_output_is_read_after_git_has_exited() {
        use std::io::Write as _;
        // Git exits with a pipe full, still held open by something it
        // started, and the thread reading it runs only then.
        let (pipe, mut held) = std::io::pipe().unwrap();
        let wrote = vec![b'x'; 60_000];
        held.write_all(&wrote).unwrap();
        let (send, pieces) = mpsc::channel();
        let done = Arc::new(OnceLock::from(Instant::now()));
        read_pieces(pipe, u64::MAX, done, move |piece| send.send(piece).is_ok());
        let mut read = Vec::new();
        loop {
            let piece = pieces
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .unwrap();
            if piece.is_empty() {
                break;
            }
            read.extend(piece);
        }
        assert_eq!(read.len(), wrote.len());
        drop(held);
    }

    #[test]
    fn ignored_files_are_found_inside_folders_both_worktrees_have() {
        let (_dir, repo) = repo();
        std::fs::write(repo.join(".gitignore"), "data/\nnode_modules/\nbig/\n").unwrap();
        git(&repo, &["commit", "-qam", "ignore"]);
        let path = worktree_path(&repo, "feat");
        add_worktree(&repo, &path, "feat", Some("main")).unwrap();
        let write = |root: &Path, file: &str, text: &str| {
            let file = root.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        };
        for root in [&repo, &path] {
            write(root, "data/seed.sql", "the same");
            write(root, "node_modules/lib/index.js", "installed");
        }
        assert!(ignored_only_here(&repo, &path).unwrap().is_empty());
        // Only here, or not the same here, however deep; but not what an
        // install makes again.
        write(&path, "data/dev.sqlite", "work");
        write(&path, "data/notes/mine.txt", "work");
        write(&repo, "data/deep/a.txt", "one");
        write(&path, "data/deep/a.txt", "two");
        write(&path, "node_modules/other/index.js", "installed");
        assert_eq!(
            ignored_only_here(&repo, &path).unwrap(),
            ["data/deep/a.txt", "data/dev.sqlite", "data/notes/"]
        );
        // Too many to look through: the folder is named, not passed over.
        for root in [&repo, &path] {
            for i in 0..20 {
                write(root, &format!("big/{i}"), "");
            }
        }
        let names = |entries| ignored_only_here_within(&repo, &path, entries).unwrap();
        assert!(
            !names(21).contains(&"big/".to_string()),
            "the folder and 20"
        );
        let names = names(20);
        assert!(names.contains(&"big/".to_string()), "{names:?}");
        assert!(names.contains(&"data/dev.sqlite".to_string()), "{names:?}");
    }

    #[test]
    fn whats_tracked_inside_a_folder_is_found_by_its_parts() {
        let mut tracked: Vec<PathBuf> = ["a-b/x", "a/b/c", "ab", "z"]
            .iter()
            .map(PathBuf::from)
            .collect();
        tracked.sort();
        assert!(holds_any(&tracked, Path::new("a")));
        assert!(holds_any(&tracked, Path::new("a/b")));
        assert!(holds_any(&tracked, Path::new("a-b")));
        assert!(holds_any(&tracked, Path::new("z")));
        assert!(!holds_any(&tracked, Path::new("a/c")));
        assert!(!holds_any(&tracked, Path::new("a-")));
        assert!(!holds_any(&tracked, Path::new("y")));
        assert!(!holds_any(&[], Path::new("a")));
    }

    #[test]
    fn a_linked_worktrees_git_folder_is_read_as_git_reads_it() {
        let (dir, repo) = repo();
        assert_eq!(linked_git_dir(&repo), None, "the main worktree's is .git");
        let state = common_dir(&repo).unwrap().join("worktrees/feat");
        std::fs::create_dir_all(&state).unwrap();
        let linked = dir.path().canonicalize().unwrap().join("feat");
        std::fs::create_dir(&linked).unwrap();
        let dot_git = linked.join(".git");
        // Relative to the worktree, with Windows line endings and a line after.
        std::fs::write(&dot_git, "gitdir: ../app/.git/worktrees/feat\r\nmore\n").unwrap();
        let found = linked_git_dir(&linked).unwrap();
        assert_eq!(found.canonicalize().unwrap(), state.canonicalize().unwrap());
        assert_eq!(index_path(&linked), Some(found.join("index")));
        std::fs::write(&dot_git, format!("gitdir: {}\n", state.to_str().unwrap())).unwrap();
        assert_eq!(linked_git_dir(&linked), Some(state.clone()));
        // A folder that isn't there isn't Git's.
        std::fs::write(&dot_git, "gitdir: /nowhere/at/all\n").unwrap();
        assert_eq!(linked_git_dir(&linked), None);
        assert_eq!(index_path(&linked), None);
        std::fs::write(&dot_git, "not a pointer\n").unwrap();
        assert_eq!(linked_git_dir(&linked), None);
    }

    #[test]
    fn a_worktrees_path_can_be_another_repositorys_since() {
        let (dir, repo) = repo();
        let common = common_dir(&repo).unwrap();
        let other = dir.path().join("other");
        let path = dir.path().canonicalize().unwrap().join("feat");
        let at = path.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", "feat", at]);
        assert!(!is_anothers(&path, &common));
        std::fs::remove_dir_all(&path).unwrap();
        assert!(!is_anothers(&path, &common), "it's gone");

        let from = repo.to_str().unwrap();
        git(&repo, &["clone", "-q", from, other.to_str().unwrap()]);
        git(&other, &["worktree", "add", "-q", "-b", "theirs", at]);
        assert!(is_anothers(&path, &common));
        assert!(!is_anothers(&path, &common_dir(&other).unwrap()));

        std::fs::remove_dir_all(&path).unwrap();
        git(&repo, &["clone", "-q", from, at]);
        assert!(is_anothers(&path, &common));
    }
}
