//! Each terminal's own shell history, so the Up arrow brings back what was
//! typed in that terminal: in a restored one, the commands above its prompt,
//! and in a new one, nothing from the other terminals.
//!
//! A shell keeps one history file for every window, `~/.zsh_history` say,
//! and reads it when it starts. Every terminal Heatblast opens or restores
//! would read the same file, so Up showed whatever shell happened to exit
//! last, from any worktree.
//!
//! Each terminal has an id, saved with it, and its history goes in
//! `shell-history/<id>` beside `config.json`. Its shell is told where:
//!
//! - **zsh** reads its history once all its startup files have run, and
//!   `/etc/zshrc` on macOS sets `HISTFILE` after anything a parent sets. So
//!   `ZDOTDIR` points zsh at startup files of Heatblast's own. Each runs the
//!   user's file of the same name, with the user's `ZDOTDIR`, and the last
//!   puts `ZDOTDIR` back and changes `HISTFILE` to the terminal's file. Other
//!   terminal apps start zsh the same way for their shell integration. It's
//!   left alone if the user's files turned history off (no `HISTFILE`, one
//!   that isn't a file, such as `/dev/null`, or `SAVEHIST` 0). Each command
//!   is written when it runs, unless the user chose another way, so a crash
//!   loses nothing. The last also has zsh tell Heatblast each command as it
//!   runs (see [`super::watched`]), of which only the latest is kept, in
//!   memory.
//! - **bash** reads `HISTFILE` from its environment, unless the user's own
//!   startup files set it.
//! - Other shells keep their usual history, as does any shell whose history
//!   can't be set up: the terminal still opens.
//!
//! The user's own history file isn't read or changed by these terminals.
//!
//! A terminal holds a lock on its id while it's open, so two copies of
//! Heatblast restoring the same saved terminal don't share a file: the
//! second gets a copy under a new id.

use std::collections::HashSet;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};

/// zsh's startup files, in the order it reads them.
const ZSH_FILES: [&str; 4] = [".zshenv", ".zprofile", ".zshrc", ".zlogin"];

/// The start of Heatblast's `.zshenv`: what the others use.
const ZSHENV_START: &str = r#"if [[ -n ${HEATBLAST_ZDOTDIR+x} ]]; then
  _heatblast_has_user=1 _heatblast_user=$HEATBLAST_ZDOTDIR
else
  _heatblast_has_user=0
fi
_heatblast_histfile=$HEATBLAST_HISTFILE
builtin unset HEATBLAST_ZDOTDIR HEATBLAST_HISTFILE
# After the user's last startup file: ZDOTDIR goes back, and the terminal
# gets its own history unless the user turned history off.
_heatblast_done() {
  if (( _heatblast_has_user )); then
    ZDOTDIR=$_heatblast_user
  else
    builtin unset ZDOTDIR
  fi
  # Off means no HISTFILE, SAVEHIST 0, or a file that isn't one, such as
  # /dev/null.
  if [[ -o interactive && -n $_heatblast_histfile && -n $HISTFILE ]] \
      && [[ ! -e $HISTFILE || -f $HISTFILE ]] && (( ${SAVEHIST:-0} > 0 )); then
    HISTFILE=$_heatblast_histfile
    if [[ ! -o share_history && ! -o inc_append_history_time ]]; then
      builtin setopt inc_append_history
    fi
  fi
  # Tells Heatblast each command as typed, just before it runs, for one
  # running at quit to be typed back that way.
  if [[ -o interactive ]]; then
    _heatblast_preexec() { builtin printf '\e]133;C;cmdline=%q\a' "$1" >$TTY }
    builtin typeset -ga preexec_functions
    preexec_functions+=(_heatblast_preexec)
  fi
  builtin unset _heatblast_has_user _heatblast_user _heatblast_histfile _heatblast_ours
  builtin unfunction _heatblast_done
}
"#;

/// Heatblast's startup file `name`. The user's runs at the top level, not
/// in a function, so what it declares stays global.
fn zsh_file(name: &str) -> String {
    let mut text = format!(
        "# Written by Heatblast, which points ZDOTDIR here to give each terminal its\n\
         # own history. It runs your own {name}, with your ZDOTDIR.\n"
    );
    if name == ".zshenv" {
        text.push_str(ZSHENV_START);
    }
    text.push_str(&format!(
        r#"_heatblast_ours=$ZDOTDIR
if (( _heatblast_has_user )); then
  ZDOTDIR=$_heatblast_user
else
  builtin unset ZDOTDIR
fi
if [[ -r ${{ZDOTDIR:-$HOME}}/{name} ]]; then
  builtin source -- "${{ZDOTDIR:-$HOME}}/{name}"
fi
# The user's file may have moved ZDOTDIR; the next is read from there.
if [[ -n ${{ZDOTDIR+x}} ]]; then
  _heatblast_has_user=1 _heatblast_user=$ZDOTDIR
else
  _heatblast_has_user=0
fi
ZDOTDIR=$_heatblast_ours
"#
    ));
    // The last file zsh reads: .zshenv for a script, .zshrc for an
    // interactive shell that isn't a login shell, .zlogin for a login one.
    text.push_str(match name {
        ".zshenv" => "if [[ ! -o interactive && ! -o login ]]; then _heatblast_done; fi\n",
        ".zshrc" => "if [[ ! -o login ]]; then _heatblast_done; fi\n",
        ".zlogin" => "_heatblast_done\n",
        _ => "",
    });
    text
}

/// Where a terminal's history goes, and how to tell its shell. Holds the
/// id's lock until dropped.
#[derive(Debug)]
pub struct ShellHistory {
    /// The terminal's id, saved with it.
    pub id: String,
    /// The `shell-history` folder.
    folder: PathBuf,
    /// The lock on the id; `None` if the folder couldn't be used, when the
    /// shell keeps its usual history.
    claim: Option<fs::File>,
}

impl ShellHistory {
    /// The history of a new terminal, or of a restored one saved with
    /// `saved`. One another copy of Heatblast holds is copied to a new id.
    pub fn open(folder: &Path, saved: Option<&str>) -> Self {
        let claim = |id: &str| claim(folder, id).unwrap_or(None);
        let id = saved.filter(|id| is_id(id)).map(String::from);
        if make_folder(folder).is_err() {
            return Self {
                id: id.unwrap_or_else(|| new_id(folder)),
                folder: folder.to_path_buf(),
                claim: None,
            };
        }
        if let Some(id) = id {
            if let Some(lock) = claim(&id) {
                return Self {
                    id,
                    folder: folder.to_path_buf(),
                    claim: Some(lock),
                };
            }
            // Open in another copy: this one goes on from a copy.
            let new = new_id(folder);
            let lock = claim(&new);
            if lock.is_some() {
                let _ = fs::copy(folder.join(&id), folder.join(&new));
            }
            return Self {
                id: new,
                folder: folder.to_path_buf(),
                claim: lock,
            };
        }
        let id = new_id(folder);
        let lock = claim(&id);
        Self {
            id,
            folder: folder.to_path_buf(),
            claim: lock,
        }
    }

    pub fn file(&self) -> PathBuf {
        self.folder.join(&self.id)
    }

    /// The variables that point `shell` (its path, as in `SHELL`) at the
    /// terminal's history, with `zdotdir` the user's own `ZDOTDIR` if they
    /// have one. Nothing for shells it doesn't know, or if the id isn't
    /// this terminal's alone.
    pub fn env(&self, shell: &str, zdotdir: Option<&str>) -> Result<Vec<(String, String)>> {
        let name = shell_name(shell);
        if self.claim.is_none() || !matches!(name, "zsh" | "bash") {
            return Ok(Vec::new());
        }
        let file = self.file().to_string_lossy().into_owned();
        Ok(if name == "zsh" {
            let dir = self.folder.join(".zsh");
            write_zsh_files(&dir)?;
            let mut env = vec![
                ("ZDOTDIR".to_string(), dir.to_string_lossy().into_owned()),
                ("HEATBLAST_HISTFILE".to_string(), file),
            ];
            if let Some(zdotdir) = zdotdir {
                env.push(("HEATBLAST_ZDOTDIR".to_string(), zdotdir.to_string()));
            }
            env
        } else {
            vec![("HISTFILE".to_string(), file)]
        })
    }
}

fn shell_name(shell: &str) -> &str {
    let name = shell.rsplit('/').next().unwrap_or(shell);
    name.strip_prefix('-').unwrap_or(name)
}

/// The `shell-history` folder beside the config.
pub fn folder(config_path: &Path) -> PathBuf {
    config_path.with_file_name("shell-history")
}

/// A new terminal's id: 16 hex digits, not already used in `folder`.
fn new_id(folder: &Path) -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    loop {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u64(COUNT.fetch_add(1, Ordering::Relaxed));
        if let Ok(now) = SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            hasher.write_u128(now.as_nanos());
        }
        let id = format!("{:016x}", hasher.finish());
        if !folder.join(&id).exists() && !lock_file(folder, &id).exists() {
            return id;
        }
    }
}

/// Whether `id` is one Heatblast could have made, so a saved one can't name
/// a file outside the folder.
pub fn is_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Not `<id>.lock`: zsh locks its history by making `<id>.LOCK`, the same
/// name on a disk that ignores case, as macOS's does by default.
fn lock_file(folder: &Path, id: &str) -> PathBuf {
    folder.join(format!("{id}.claim"))
}

/// Locks `id` for this process: `None` if another holds it. The lock goes
/// when the file is closed, so also when the process ends however it ends.
///
/// [`prune`] deletes a claim file while holding its lock. A process that
/// opened it just before could lock it just after, on a file no longer
/// there, while a third makes and locks a new one. So a lock counts only
/// if the file locked is still the one at the path, and otherwise it's
/// tried again, a few times (see [`first_lock`]).
fn claim(folder: &Path, id: &str) -> Result<Option<fs::File>> {
    let path = lock_file(folder, id);
    first_lock(|| {
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(&path)?;
        Ok((lock(&file, &path)?, file))
    })
}

/// How many times a claim is tried while its file keeps changing under it.
const CLAIM_TRIES: usize = 8;

/// The file `attempt` locked, or `None` if another holds it. A lock on a
/// file that's gone is tried again, but only [`CLAIM_TRIES`] times: on a
/// disk whose file ids aren't stable (some network or FUSE disks) every
/// lock looks gone, and trying for ever would spin a core. Not claiming
/// leaves the shell its usual history.
fn first_lock(mut attempt: impl FnMut() -> Result<(Lock, fs::File)>) -> Result<Option<fs::File>> {
    for _ in 0..CLAIM_TRIES {
        match attempt()? {
            (Lock::Locked, file) => return Ok(Some(file)),
            (Lock::Held, _) => return Ok(None),
            (Lock::Gone, _) => {}
        }
    }
    Ok(None)
}

#[derive(Debug, PartialEq)]
enum Lock {
    Locked,
    /// Another holds it.
    Held,
    /// Locked, but the file was deleted or replaced since it was opened.
    Gone,
}

/// Locks `file`, opened from `path`, if no one else holds it.
fn lock(file: &fs::File, path: &Path) -> Result<Lock> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::MetadataExt as _;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(Lock::Held);
            }
            return Err(error.into());
        }
        let locked = file.metadata()?;
        let same = fs::symlink_metadata(path)
            .is_ok_and(|now| now.dev() == locked.dev() && now.ino() == locked.ino());
        if !same {
            return Ok(Lock::Gone);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(Lock::Locked)
}

/// Makes the folder, private to the user since history holds secrets.
fn make_folder(folder: &Path) -> Result<()> {
    fs::create_dir_all(folder)
        .with_context(|| format!("couldn't make {}", crate::paths::display(folder)))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes zsh's startup files into `dir` unless they're there already.
/// Runs in the background as a shell starts; still, nothing here waits on
/// another program.
fn write_zsh_files(dir: &Path) -> Result<()> {
    make_folder(dir)?;
    for name in ZSH_FILES {
        let path = dir.join(name);
        let text = zsh_file(name);
        if !holds(&path, &text) {
            // Heatblast's own folder: whatever else is at the name, a link
            // or a pipe, goes.
            if fs::symlink_metadata(&path).is_ok_and(|info| !info.is_file() && !info.is_dir()) {
                fs::remove_file(&path)?;
            }
            crate::safe_write::write(&path, text.as_bytes(), None)
                .with_context(|| format!("couldn't write {}", crate::paths::display(&path)))?;
        }
    }
    Ok(())
}

/// Whether `path` is a regular file holding exactly `text`. Only a regular
/// file of the right size is read, and opened so it can't block, should a
/// pipe be swapped in after the check.
fn holds(path: &Path, text: &str) -> bool {
    use std::io::Read as _;
    let small_file = |info: &fs::Metadata| info.is_file() && info.len() == text.len() as u64;
    if !fs::symlink_metadata(path).is_ok_and(|info| small_file(&info)) {
        return false;
    }
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(file) = options.open(path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|info| small_file(&info)) {
        return false;
    }
    let mut bytes = Vec::with_capacity(text.len());
    file.take(text.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes == text.as_bytes()
}

/// How long a history no saved terminal names is kept after it was last
/// written. A terminal whose first save failed, or that was lost to a crash
/// before it, isn't restored, but what its shell wrote can still be found.
pub const UNUSED_KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Deletes the histories in `folder` that no terminal in `keep` names, none
/// holds, in this copy of Heatblast or another, and that weren't written in
/// the last `kept`: those of closed terminals, and of saved ones since
/// forgotten.
pub fn prune(folder: &Path, keep: &HashSet<String>, kept: Duration) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let ids: HashSet<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name.strip_suffix(".claim").unwrap_or(&name);
            is_id(id).then(|| id.to_string())
        })
        .collect();
    let now = SystemTime::now();
    let recent = |path: PathBuf| {
        fs::symlink_metadata(path)
            .and_then(|info| info.modified())
            .is_ok_and(|modified| now.duration_since(modified).map_or(true, |age| age < kept))
    };
    for id in ids.difference(keep) {
        // Checked before claiming, which would touch the claim file.
        if recent(folder.join(id)) || recent(lock_file(folder, id)) {
            continue;
        }
        // Held while deleting, so no copy starts using it meanwhile.
        if let Ok(Some(_lock)) = claim(folder, id) {
            let _ = fs::remove_file(folder.join(id));
            let _ = fs::remove_file(lock_file(folder, id));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_new_and_valid() {
        let dir = tempfile::tempdir().unwrap();
        let a = new_id(dir.path());
        let b = new_id(dir.path());
        assert!(is_id(&a) && is_id(&b));
        assert_ne!(a, b);
        assert!(!is_id("../../etc/passwd"));
        assert!(!is_id("0123456789abcdeg"));
    }

    #[test]
    fn prune_deletes_only_unnamed_unheld_histories() {
        let dir = tempfile::tempdir().unwrap();
        let held = ShellHistory::open(dir.path(), None);
        for name in [
            "00000000000000aa",
            "00000000000000bb",
            "00000000000000cc.claim",
            "notes.txt",
        ] {
            fs::write(dir.path().join(name), "x").unwrap();
        }
        fs::write(held.file(), "x").unwrap();
        fs::create_dir(dir.path().join(".zsh")).unwrap();
        let keep = HashSet::from(["00000000000000aa".to_string()]);
        prune(dir.path(), &keep, UNUSED_KEPT);
        assert!(
            dir.path().join("00000000000000bb").exists(),
            "written just now"
        );
        prune(dir.path(), &keep, Duration::ZERO);
        assert!(dir.path().join("00000000000000aa").exists(), "named");
        assert!(held.file().exists(), "held by an open terminal");
        assert!(!dir.path().join("00000000000000bb").exists());
        assert!(!dir.path().join("00000000000000cc.claim").exists());
        assert!(dir.path().join("notes.txt").exists());
        assert!(dir.path().join(".zsh").exists());
        drop(held);
    }

    /// A saved terminal restored in two copies at once: the second goes on
    /// from a copy under a new id, and the first's id is free once it's
    /// closed.
    #[test]
    fn a_held_history_is_copied_not_shared() {
        let dir = tempfile::tempdir().unwrap();
        let id = "00000000000000aa";
        fs::write(dir.path().join(id), "echo saved\n").unwrap();
        let first = ShellHistory::open(dir.path(), Some(id));
        assert_eq!(first.id, id);
        let second = ShellHistory::open(dir.path(), Some(id));
        assert_ne!(second.id, id);
        assert_eq!(fs::read_to_string(second.file()).unwrap(), "echo saved\n");
        assert!(!second.env("/bin/zsh", None).unwrap().is_empty());
        drop(first);
        // A shell another test forks at that moment holds a copy of the
        // lock until it starts, for a moment, or longer on a busy machine.
        // So it's opened until it gets the id: checking that the lock is free
        // first would take it, and another shell could copy it then.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while ShellHistory::open(dir.path(), Some(id)).id != id {
            assert!(std::time::Instant::now() < until, "the lock stayed held");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // A saved id that isn't one gets a new one.
        assert!(is_id(&ShellHistory::open(dir.path(), Some("../x")).id));
    }

    /// A folder that can't be used leaves the shell's history as it is,
    /// rather than keeping the terminal from opening.
    #[test]
    fn an_unusable_folder_leaves_history_alone() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("shell-history");
        fs::write(&blocked, "a file, not a folder").unwrap();
        let history = ShellHistory::open(&blocked, Some("00000000000000aa"));
        assert_eq!(history.id, "00000000000000aa", "kept for next time");
        assert!(history.env("/bin/zsh", None).unwrap().is_empty());
        assert!(history.env("/bin/bash", None).unwrap().is_empty());
    }

    #[test]
    fn env_per_shell() {
        let dir = tempfile::tempdir().unwrap();
        let history = ShellHistory::open(dir.path(), Some("00000000000000aa"));
        let file = dir.path().join("00000000000000aa");
        let bash = history.env("/bin/bash", None).unwrap();
        assert_eq!(
            bash,
            vec![("HISTFILE".into(), file.to_string_lossy().into())]
        );
        assert!(history.env("/usr/local/bin/fish", None).unwrap().is_empty());
        assert!(!dir.path().join(".zsh").exists(), "only for zsh");
        let zsh = history.env("/bin/zsh", Some("/home/me/zsh")).unwrap();
        assert!(zsh.contains(&("HEATBLAST_ZDOTDIR".into(), "/home/me/zsh".into())));
        for name in ZSH_FILES {
            let text = fs::read_to_string(dir.path().join(".zsh").join(name)).unwrap();
            assert_eq!(text, zsh_file(name));
        }
    }

    /// Runs an interactive zsh in a new pseudo-terminal with `env` and HOME
    /// at `home`, types each of `input` after a pause, and returns all it
    /// printed.
    #[cfg(unix)]
    fn zsh(home: &Path, env: &[(String, String)], input: &[&str]) -> String {
        use std::io::{Read as _, Write as _};
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::os::unix::process::CommandExt as _;
        use std::time::{Duration, Instant};

        let (mut leader, mut follower) = (0, 0);
        let opened = unsafe {
            libc::openpty(
                &mut leader,
                &mut follower,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(opened, 0);
        let (leader, follower) =
            unsafe { (OwnedFd::from_raw_fd(leader), OwnedFd::from_raw_fd(follower)) };
        let mut command = std::process::Command::new("/bin/zsh");
        command
            .arg("-il")
            .env_clear()
            .env("HOME", home)
            .env("TERM", "xterm")
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(follower.try_clone().unwrap())
            .stdout(follower.try_clone().unwrap())
            .stderr(follower.try_clone().unwrap());
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        drop(follower);
        let mut reader = std::fs::File::from(leader.try_clone().unwrap());
        let mut writer = std::fs::File::from(leader);
        unsafe {
            let fd = std::os::fd::AsRawFd::as_raw_fd(&reader);
            libc::fcntl(
                fd,
                libc::F_SETFL,
                libc::fcntl(fd, libc::F_GETFL) | libc::O_NONBLOCK,
            );
        }
        let mut out = Vec::new();
        let mut read_for = |out: &mut Vec<u8>, ms: u64| {
            let until = Instant::now() + Duration::from_millis(ms);
            let mut buf = [0; 4096];
            while Instant::now() < until {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => out.extend_from_slice(&buf[..n]),
                    Err(_) => std::thread::sleep(Duration::from_millis(10)),
                }
            }
        };
        read_for(&mut out, 1500);
        for line in input {
            writer.write_all(line.as_bytes()).unwrap();
            read_for(&mut out, 700);
        }
        let _ = child.kill();
        let _ = child.wait();
        String::from_utf8_lossy(&out).into_owned()
    }

    /// A home folder whose `.zshenv` moves `ZDOTDIR` to `zdot`, where
    /// `.zshrc` is `zshrc` with a plain prompt, and a history of its own.
    #[cfg(unix)]
    fn zsh_home(zshrc: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        fs::write(home.join(".zshenv"), "export ZDOTDIR=$HOME/zdot\n").unwrap();
        let zdot = home.join("zdot");
        fs::create_dir(&zdot).unwrap();
        fs::write(zdot.join(".zshrc"), format!("PROMPT='> '\n{zshrc}")).unwrap();
        fs::write(zdot.join(".zlogin"), "export FROM_ZLOGIN=yes\n").unwrap();
        fs::write(
            home.join(".zsh_history"),
            "echo from-the-users-own-history\n",
        )
        .unwrap();
        let folder = home.join("shell-history");
        (dir, home, folder)
    }

    /// The real thing: each terminal's Up brings back its own commands,
    /// even with a `.zshrc` that sets `HISTFILE` and replaces every precmd
    /// hook, and the user's own history file is left alone.
    #[cfg(unix)]
    #[test]
    fn zsh_keeps_each_terminals_history() {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        let (_dir, home, folder) = zsh_home(
            "HISTFILE=$HOME/.zsh_history\nSAVEHIST=100\nHISTSIZE=100\n\
             precmd_functions=()\ntypeset -A from_zshrc=(k yes)\n",
        );
        let first = ShellHistory::open(&folder, None);
        let first_env = first.env("/bin/zsh", None).unwrap();
        let out = zsh(
            &home,
            &first_env,
            &[
                "echo one-${from_zshrc[k]}-$FROM_ZLOGIN-$ZDOTDIR\r",
                "echo two\r",
            ],
        );
        let zdot = home.join("zdot");
        let ran = format!("one-yes-yes-{}", zdot.display());
        assert!(
            out.contains(&ran),
            "the user's files ran, with their ZDOTDIR: {out}"
        );
        // Killed, not exited: each command was written when it ran.
        let saved = fs::read_to_string(first.file()).unwrap();
        assert!(saved.contains("echo two"), "{saved}");
        let users = fs::read_to_string(home.join(".zsh_history")).unwrap();
        assert_eq!(users, "echo from-the-users-own-history\n");

        // Restored: Up brings back its last command.
        let out = zsh(&home, &first_env, &["\x1b[A"]);
        let after_prompt = out.rsplit("> ").next().unwrap_or_default();
        assert!(after_prompt.contains("echo two"), "{out:?}");

        // Another terminal: nothing of the first's, nor the user's file.
        let second = ShellHistory::open(&folder, None);
        let out = zsh(&home, &second.env("/bin/zsh", None).unwrap(), &["\x1b[A"]);
        assert!(!out.contains("echo two"), "{out:?}");
        assert!(!out.contains("from-the-users-own-history"), "{out:?}");
    }

    /// A user who turned history off keeps it off.
    #[cfg(unix)]
    #[test]
    fn zsh_history_turned_off_stays_off() {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        for zshrc in [
            "SAVEHIST=100\nunset HISTFILE\n",
            "HISTFILE=$HOME/.zsh_history\nSAVEHIST=0\n",
        ] {
            let (_dir, home, folder) = zsh_home(zshrc);
            let history = ShellHistory::open(&folder, None);
            let out = zsh(
                &home,
                &history.env("/bin/zsh", None).unwrap(),
                &["echo ran-$FROM_ZLOGIN\r"],
            );
            assert!(out.contains("ran-yes"), "{out}");
            assert!(!history.file().exists(), "{zshrc:?}");
            let users = fs::read_to_string(home.join(".zsh_history")).unwrap();
            assert_eq!(users, "echo from-the-users-own-history\n", "{zshrc:?}");
        }
    }

    /// `HISTFILE=/dev/null` is history turned off too.
    #[cfg(unix)]
    #[test]
    fn zsh_history_to_dev_null_stays_off() {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        let (_dir, home, folder) = zsh_home("SAVEHIST=100\nHISTFILE=/dev/null\n");
        let history = ShellHistory::open(&folder, None);
        let out = zsh(
            &home,
            &history.env("/bin/zsh", None).unwrap(),
            &["echo ran-$HISTFILE\r"],
        );
        assert!(out.contains("ran-/dev/null"), "{out}");
        assert!(!history.file().exists());
    }

    /// A pipe put where a startup file goes is replaced, not read, so
    /// opening a terminal can't wait on it.
    #[cfg(unix)]
    #[test]
    fn a_pipe_for_a_startup_file_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let history = ShellHistory::open(dir.path(), None);
        let zsh = dir.path().join(".zsh");
        make_folder(&zsh).unwrap();
        let pipe =
            std::ffi::CString::new(zsh.join(".zshenv").as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o600) }, 0);
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            done.send(history.env("/bin/zsh", None).map(|_| ()))
                .unwrap()
        });
        let result = finished.recv_timeout(std::time::Duration::from_secs(5));
        assert!(matches!(result, Ok(Ok(()))), "{result:?}");
        let info = fs::symlink_metadata(zsh.join(".zshenv")).unwrap();
        assert!(info.is_file());
        assert_eq!(
            fs::read_to_string(zsh.join(".zshenv")).unwrap(),
            zsh_file(".zshenv")
        );
    }

    /// A claim file deleted while someone else had it open doesn't let two
    /// hold the same id: a lock on the old file doesn't count.
    #[cfg(unix)]
    #[test]
    fn a_claim_on_a_deleted_file_doesnt_count() {
        let dir = tempfile::tempdir().unwrap();
        let id = "00000000000000aa";
        // Opened by another copy, which hasn't locked it yet.
        let early = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_file(dir.path(), id))
            .unwrap();
        // Pruned meanwhile, then claimed afresh.
        prune(dir.path(), &HashSet::new(), Duration::ZERO);
        assert!(!lock_file(dir.path(), id).exists());
        let owner = claim(dir.path(), id).unwrap();
        assert!(owner.is_some());
        // The early opener gets the lock on its old file, which doesn't
        // count, and a claim through the path sees the new one is held.
        // (A shell another test forks may hold a copy of prune's lock for
        // a moment.)
        let path = lock_file(dir.path(), id);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got = lock(&early, &path).unwrap();
        while got == Lock::Held && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
            got = lock(&early, &path).unwrap();
        }
        assert_eq!(got, Lock::Gone);
        assert!(claim(dir.path(), id).unwrap().is_none());
    }

    /// On a disk whose file ids change, every lock looks gone: claiming
    /// gives up after a few tries instead of spinning.
    #[test]
    fn a_claim_that_always_looks_gone_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let mut tries = 0;
        let claimed = first_lock(|| {
            tries += 1;
            Ok((Lock::Gone, fs::File::create(dir.path().join("x"))?))
        })
        .unwrap();
        assert!(claimed.is_none());
        assert_eq!(tries, CLAIM_TRIES);
    }
}
