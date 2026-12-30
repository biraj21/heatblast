//! What the OS knows about a terminal's processes, asked without any help
//! from the shell: no hooks or startup scripts, the way Alacritty and Zed
//! find a terminal's folder and program.
//!
//! Each call is a system call or two, or a small file read under `/proc`:
//! microseconds, cheap enough to make every few seconds per terminal.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::SystemTime;

/// A program a process runs, told apart from any other the same process ID
/// has stood for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProgramId {
    pub pid: i32,
    /// When the process started, as its ID may be reused by another.
    pub started: SystemTime,
    /// Another number after each `exec`: a wrapper that ends in one becomes
    /// the program it starts, in the same process, started at the same time.
    exec: u64,
}

impl ProgramId {
    /// Whether it's still what the process runs.
    pub fn is_current(self) -> bool {
        program_id(self.pid) == Some(self)
    }
}

/// A process, as far as knowing what it is goes.
#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub id: ProgramId,
    /// The program's own path, as the kernel ran it. `None` where unknown.
    pub exe: Option<PathBuf>,
    pub argv: Vec<OsString>,
    /// The few environment variables that say where programs are and where
    /// agents keep their sessions: see [`KEPT_ENV`].
    pub env: Vec<(OsString, OsString)>,
}

/// Environment variables kept from a process. The rest may hold secrets and
/// aren't needed.
pub const KEPT_ENV: &[&str] = &["PATH", "HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];

impl Process {
    pub fn env(&self, name: &str) -> Option<&OsString> {
        self.env.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }

    /// A variable as the process has it. macOS hides the environment of its
    /// own protected programs, such as a wrapper run by `/bin/sh`; terminals
    /// inherit Heatblast's, so that's the best guess then.
    pub fn env_or_ours(&self, name: &str) -> Option<OsString> {
        if self.env.is_empty() {
            std::env::var_os(name)
        } else {
            self.env(name).cloned()
        }
    }
}

/// The foreground process group of the terminal open as `pty`: the shell's
/// own while it waits at a prompt, a program's while one runs.
#[cfg(unix)]
pub fn foreground_group(pty: &std::fs::File) -> Option<i32> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for as long as `pty` is.
    let group = unsafe { libc::tcgetpgrp(pty.as_raw_fd()) };
    (group > 0).then_some(group)
}

/// Everything [`Process`] holds about `pid`, or `None` if it's gone, can't
/// be read, or isn't a program yet: see [`program_id`].
#[cfg(unix)]
pub fn process(pid: i32) -> Option<Process> {
    let id = program_id(pid)?;
    let (exe, argv, env) = arguments(pid)?;
    // Checked again: a process that ended and whose ID was reused, or that
    // called `exec`, between the two reads would otherwise mix two programs.
    id.is_current().then_some(Process { id, exe, argv, env })
}

#[cfg(not(unix))]
pub fn process(_pid: i32) -> Option<Process> {
    None
}

/// Not known on Windows, as [`process`] isn't.
#[cfg(not(unix))]
fn program_id(_pid: i32) -> Option<ProgramId> {
    None
}

/// The program `pid` runs. `None` if it's gone, or is a copy of the shell
/// that hasn't become a program: a shell starts one by copying itself, and
/// until the copy calls `exec` it still has the shell's arguments.
#[cfg(target_os = "macos")]
fn program_id(pid: i32) -> Option<ProgramId> {
    // From `<sys/proc_info.h>`; the libc crate doesn't declare it.
    const PROC_FLAG_EXEC: u32 = 0x4000;
    // From XNU's `proc_info_private.h`, the same since macOS 12. Apple's SDK
    // leaves it out, but nothing in the SDK tells two runs of one binary in
    // one process apart. Without an answer, `exec` just goes unnoticed.
    const PROC_PIDUNIQIDENTIFIERINFO: libc::c_int = 17;
    #[repr(C)]
    struct UniqueIdentifiers {
        uuid: [u8; 16],
        process: u64,
        parent: u64,
        version: i32,
        reserved: [u32; 5],
    }
    // SAFETY: each is the struct for what's asked, and all of it numbers.
    let (info, unique) = unsafe {
        (
            pid_info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO)?,
            pid_info::<UniqueIdentifiers>(pid, PROC_PIDUNIQIDENTIFIERINFO),
        )
    };
    (info.pbi_flags & PROC_FLAG_EXEC != 0).then(|| ProgramId {
        pid,
        started: SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(info.pbi_start_tvsec)
            + std::time::Duration::from_micros(info.pbi_start_tvusec),
        exec: unique.map_or(0, |unique| u64::from(unique.version as u32)),
    })
}

/// What the kernel says about `pid` when asked for `what`, if it says all
/// of it.
///
/// # Safety
///
/// `T` must be the struct the kernel answers `what` with, and valid
/// whatever its bits are.
#[cfg(target_os = "macos")]
unsafe fn pid_info<T>(pid: i32, what: libc::c_int) -> Option<T> {
    let mut info = std::mem::MaybeUninit::<T>::zeroed();
    let size = std::mem::size_of::<T>() as libc::c_int;
    // SAFETY: the buffer is valid for `size` bytes; the kernel fills it in
    // and says how many bytes it wrote.
    let written = unsafe { libc::proc_pidinfo(pid, what, 0, info.as_mut_ptr().cast(), size) };
    // SAFETY: the kernel wrote all of it, and the caller promises the rest.
    (written == size).then(|| unsafe { info.assume_init() })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn program_id(pid: i32) -> Option<ProgramId> {
    use std::sync::OnceLock;
    // From the kernel's `sched.h`: copied, and hasn't called `exec`.
    const PF_FORKNOEXEC: u64 = 0x40;
    // Seconds since 1970 the machine booted, and clock ticks a second.
    static BOOT: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    let (boot, ticks) = (*BOOT.get_or_init(|| {
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let boot = stat
            .lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        // SAFETY: sysconf only reads a setting.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        Some((boot, u64::try_from(ticks).ok().filter(|&t| t > 0)?))
    }))?;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name, in brackets, may hold spaces and brackets of its own.
    let after_name = &stat[stat.rfind(')')? + 1..];
    // Fields are counted from 1; the state, field 3, comes first after the
    // name.
    let field = |number: usize| -> Option<u64> {
        let mut fields = after_name.split_whitespace();
        fields.nth(number - 3)?.parse().ok()
    };
    let since_boot = field(22)?;
    (field(9)? & PF_FORKNOEXEC == 0).then_some(ProgramId {
        pid,
        started: SystemTime::UNIX_EPOCH
            + std::time::Duration::from_secs(boot)
            + std::time::Duration::from_secs_f64(since_boot as f64 / ticks as f64),
        // Where its stack starts, which `exec` picks at random.
        exec: field(28)?,
    })
}

type Arguments = (Option<PathBuf>, Vec<OsString>, Vec<(OsString, OsString)>);

/// The program's path, its arguments and the kept environment variables.
#[cfg(target_os = "macos")]
fn arguments(pid: i32) -> Option<Arguments> {
    use std::os::unix::ffi::OsStringExt as _;

    // The most the kernel hands back, the same for every process.
    static ARG_MAX: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let max = *ARG_MAX.get_or_init(|| {
        let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
        let mut max: libc::c_int = 0;
        let mut size = std::mem::size_of::<libc::c_int>();
        // SAFETY: `max` is valid for `size` bytes.
        let ok = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                2,
                (&mut max as *mut libc::c_int).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } == 0;
        if ok && max > 0 {
            max as usize
        } else {
            1024 * 1024
        }
    });
    let mut buffer = vec![0u8; max];
    let mut size = buffer.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: the buffer is valid for `size` bytes; the kernel says how many
    // it wrote.
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    } == 0;
    if !ok {
        return None;
    }
    buffer.truncate(size);
    // The argument count, then the program's path, NULs to pad it, the
    // arguments and the environment, each ending with a NUL.
    let argc = i32::from_ne_bytes(buffer.get(..4)?.try_into().ok()?);
    let rest = &buffer[4..];
    let exe_end = rest.iter().position(|&b| b == 0)?;
    let exe = (exe_end > 0).then(|| PathBuf::from(OsString::from_vec(rest[..exe_end].to_vec())));
    let mut strings = rest[exe_end..]
        .split(|&b| b == 0)
        .skip_while(|s| s.is_empty());
    let argv: Vec<OsString> = strings
        .by_ref()
        .take(usize::try_from(argc).ok()?)
        .map(|s| OsString::from_vec(s.to_vec()))
        .collect();
    let env = strings
        .take_while(|s| !s.is_empty())
        .filter_map(kept_variable)
        .collect();
    Some((exe, argv, env))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn arguments(pid: i32) -> Option<Arguments> {
    use std::os::unix::ffi::OsStringExt as _;
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let argv = cmdline
        .strip_suffix(&[0])
        .unwrap_or(&cmdline)
        .split(|&b| b == 0)
        .map(|s| OsString::from_vec(s.to_vec()))
        .collect();
    let env = std::fs::read(format!("/proc/{pid}/environ"))
        .map(|environ| {
            environ
                .split(|&b| b == 0)
                .filter_map(kept_variable)
                .collect()
        })
        .unwrap_or_default();
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    Some((exe, argv, env))
}

/// `NAME=value`, if `NAME` is one of [`KEPT_ENV`].
#[cfg(unix)]
fn kept_variable(entry: &[u8]) -> Option<(OsString, OsString)> {
    use std::os::unix::ffi::OsStringExt as _;
    let eq = entry.iter().position(|&b| b == b'=')?;
    let name = std::str::from_utf8(&entry[..eq]).ok()?;
    KEPT_ENV.contains(&name).then(|| {
        (
            OsString::from(name),
            OsString::from_vec(entry[eq + 1..].to_vec()),
        )
    })
}

/// The folder a process is in: its current directory. `None` where it
/// can't be known (a process that's gone, or on Windows, which has no way
/// to ask for another process's).
#[cfg(target_os = "macos")]
pub fn current_dir(pid: i32) -> Option<PathBuf> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: the buffer is valid for `size` bytes; the kernel fills it in
    // and says how many bytes it wrote.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: the kernel wrote all of it, and every bit pattern is valid.
    let info = unsafe { info.assume_init() };
    vnode_path(&info.pvi_cdir.vip_path)
}

/// A path the kernel wrote into a `MAXPATHLEN` buffer.
#[cfg(target_os = "macos")]
fn vnode_path(path: &[[libc::c_char; 32]; 32]) -> Option<PathBuf> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    // SAFETY: the path is `MAXPATHLEN` bytes, split into rows only because
    // of how the libc crate declares it.
    let bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(path.as_ptr().cast::<u8>(), std::mem::size_of_val(path))
    };
    let end = bytes.iter().position(|&b| b == 0)?;
    (end > 0).then(|| PathBuf::from(OsStr::from_bytes(&bytes[..end])))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn current_dir(pid: i32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(not(unix))]
pub fn current_dir(_pid: i32) -> Option<PathBuf> {
    None
}

/// The process's children.
#[cfg(target_os = "macos")]
pub fn children(pid: i32) -> Vec<i32> {
    let mut children = vec![0 as libc::pid_t; 64];
    loop {
        let size = std::mem::size_of_val(children.as_slice()) as libc::c_int;
        // SAFETY: the buffer is valid for `size` bytes. It returns how many
        // children it wrote, or how many there are if more than fit.
        let count = unsafe { libc::proc_listchildpids(pid, children.as_mut_ptr().cast(), size) };
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        if count < children.len() {
            children.truncate(count);
            return children;
        }
        children.resize(children.len() * 2, 0);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn children(pid: i32) -> Vec<i32> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))
        .map(|list| {
            list.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(unix))]
pub fn children(_pid: i32) -> Vec<i32> {
    Vec::new()
}

/// What `<sys/proc_info.h>` says about a descriptor that's a file, which
/// the libc crate doesn't declare.
#[cfg(target_os = "macos")]
#[repr(C)]
struct VnodeFdInfoWithPath {
    file: ProcFileInfo,
    vnode: libc::vnode_info_path,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcFileInfo {
    open_flags: u32,
    status: u32,
    offset: libc::off_t,
    kind: i32,
    guard_flags: u32,
}

/// The file `pid` has open as `fd`, if it's a file at all.
#[cfg(target_os = "macos")]
fn vnode(pid: i32, fd: i32) -> Option<VnodeFdInfoWithPath> {
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;
    let mut info = std::mem::MaybeUninit::<VnodeFdInfoWithPath>::zeroed();
    let size = std::mem::size_of::<VnodeFdInfoWithPath>() as libc::c_int;
    // SAFETY: the buffer is valid for `size` bytes; the kernel fills it in
    // and says how many bytes it wrote.
    let written = unsafe {
        libc::proc_pidfdinfo(
            pid,
            fd,
            PROC_PIDFDVNODEPATHINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    // SAFETY: the kernel wrote all of it, and every bit pattern is valid.
    (written == size).then(|| unsafe { info.assume_init() })
}

/// Which file a process has open as `fd`, by device and inode, if it's a
/// file at all.
#[cfg(target_os = "macos")]
pub fn open_file(pid: i32, fd: i32) -> Option<(u64, u64)> {
    let stat = vnode(pid, fd)?.vnode.vip_vi.vi_stat;
    Some((u64::from(stat.vst_dev), stat.vst_ino))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn open_file(pid: i32, fd: i32) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(format!("/proc/{pid}/fd/{fd}")).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// The paths of the files `pid` has open. Sockets, pipes and the like are
/// left out.
#[cfg(target_os = "macos")]
pub fn open_paths(pid: i32) -> Vec<PathBuf> {
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        256
    ];
    loop {
        let size = std::mem::size_of_val(fds.as_slice()) as libc::c_int;
        // SAFETY: the buffer is valid for `size` bytes; the kernel says how
        // many bytes it wrote.
        let written = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), size)
        };
        let Ok(written) = usize::try_from(written) else {
            return Vec::new();
        };
        let count = written / std::mem::size_of::<libc::proc_fdinfo>();
        // A full buffer may mean more didn't fit.
        if count < fds.len() || fds.len() >= 65536 {
            fds.truncate(count);
            break;
        }
        fds.resize(fds.len() * 4, fds[0]);
    }
    fds.iter()
        .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32)
        .filter_map(|fd| vnode_path(&vnode(pid, fd.proc_fd)?.vnode.vip_path))
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn open_paths(pid: i32) -> Vec<PathBuf> {
    std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| std::fs::read_link(entry.path()).ok())
                .filter(|path| path.is_absolute())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(unix))]
pub fn open_paths(_pid: i32) -> Vec<PathBuf> {
    Vec::new()
}

/// `pid` and its descendants, nearest first, at most `limit` of them: an
/// agent started through a wrapper does its work in a child.
pub fn process_tree(pid: i32, limit: usize) -> Vec<i32> {
    let mut found = vec![pid];
    let mut next = 0;
    while next < found.len() && found.len() < limit {
        let kids = children(found[next]);
        found.extend(kids.into_iter().take(limit - found.len()));
        next += 1;
    }
    found
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn wait_until<T>(mut check: impl FnMut() -> Option<T>) -> Option<T> {
        let started = Instant::now();
        loop {
            if let Some(found) = check() {
                return Some(found);
            }
            if started.elapsed() > Duration::from_secs(5) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn finds_another_process_folder() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "cd \"$1\" && read _", "sh"])
            .arg(dir.path())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let want = dir.path().canonicalize().unwrap();
        let found = wait_until(|| current_dir(child.id() as i32).filter(|d| *d == want));
        drop(child.stdin.take());
        let _ = child.wait();
        assert_eq!(found, Some(want));
    }

    #[test]
    fn a_process_that_is_gone_has_no_folder() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert_eq!(current_dir(pid), None);
        assert_eq!(process(pid), None);
    }

    #[test]
    fn reads_arguments_and_start_time() {
        let before = SystemTime::now() - Duration::from_secs(2);
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = child.id() as i32;
        let found = wait_until(|| process(pid).filter(|p| p.argv.len() == 2));
        child.kill().unwrap();
        let _ = child.wait();
        let found = found.expect("the process");
        assert_eq!(found.argv, ["sleep", "30"]);
        assert!(found.exe.as_ref().is_some_and(|e| e.ends_with("sleep")));
        assert!(found.id.started >= before && found.id.started <= SystemTime::now());
    }

    /// A shell starts a program by copying itself, and the copy then becomes
    /// the program. Until it does, it isn't one.
    #[test]
    fn a_copy_of_the_shell_is_not_a_program_yet() {
        let mut child = Command::new("sh")
            .args(["-c", "(read _; exec sleep 30); true"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let copy = wait_until(|| children(child.id() as i32).first().copied());
        let before = copy.map(|pid| (current_dir(pid), process(pid)));
        // Lets it go on to become `sleep`.
        drop(child.stdin.take());
        let after = copy.and_then(|pid| wait_until(|| process(pid)));
        child.kill().unwrap();
        let _ = child.wait();
        let copy = copy.expect("the shell's copy");
        // SAFETY: kill with a real pid; the copy is ours.
        unsafe { libc::kill(copy, libc::SIGKILL) };
        let (folder, before) = before.unwrap();
        assert!(folder.is_some());
        assert_eq!(before, None);
        assert_eq!(after.expect("the program").argv, ["sleep", "30"]);
    }

    /// A wrapper that ends in `exec` becomes the program it starts: the same
    /// process, started at the same time. Here it's the same binary too.
    #[test]
    fn a_wrapper_is_told_apart_from_the_program_it_becomes() {
        let mut child = Command::new("sh")
            .args(["-c", "echo; read _; exec sh -c 'echo; read _' second"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        // Each prints a line once it runs, then waits for one.
        lines.next().unwrap().unwrap();
        let wrapper = process(pid).unwrap();
        let unchanged = wrapper.id.is_current();
        stdin.write_all(b"\n").unwrap();
        lines.next().unwrap().unwrap();
        let program = process(pid).unwrap();
        let replaced = !wrapper.id.is_current();
        drop(stdin);
        let _ = child.wait();
        assert_eq!(program.argv.last().unwrap(), "second");
        assert_eq!(program.exe, wrapper.exe);
        assert_eq!(program.id.started, wrapper.id.started);
        assert!(unchanged && replaced);
    }

    /// macOS hides the environment of its own protected programs, such as
    /// `sleep`, but not of programs like the agents, or this test.
    #[test]
    fn keeps_only_the_environment_it_needs() {
        let me = process(std::process::id() as i32).expect("this process");
        assert_eq!(me.env("HOME"), std::env::var_os("HOME").as_ref());
        assert!(
            me.env
                .iter()
                .all(|(name, _)| KEPT_ENV.contains(&name.to_str().unwrap()))
        );
        assert!(!me.argv.is_empty());
    }

    #[test]
    fn lists_open_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("open.txt");
        std::fs::write(&file, "x").unwrap();
        let mut child = Command::new("sh")
            .args(["-c", "exec 3<\"$1\"; read _", "sh"])
            .arg(&file)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let want = file.canonicalize().unwrap();
        let found = wait_until(|| {
            open_paths(child.id() as i32)
                .into_iter()
                .find(|p| p.canonicalize().ok().as_ref() == Some(&want))
        });
        drop(child.stdin.take());
        let _ = child.wait();
        assert!(found.is_some());
    }

    #[test]
    fn walks_a_process_tree() {
        let mut child = Command::new("sh")
            .args(["-c", "sleep 30 & wait"])
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let tree = wait_until(|| Some(process_tree(pid, 8)).filter(|t| t.len() >= 2));
        child.kill().unwrap();
        let _ = child.wait();
        let tree = tree.expect("a child");
        assert_eq!(tree[0], pid);
        for kid in &tree[1..] {
            // SAFETY: kill with a real pid; the sleep is ours.
            unsafe { libc::kill(*kid, libc::SIGKILL) };
        }
    }
}
