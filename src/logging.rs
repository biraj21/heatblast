//! A log file, so problems can be looked into afterwards: what Git said when
//! it failed, errors shown to the person, panics with where they happened.
//! GPUI's own warnings land here too.
//!
//! - macOS: `~/Library/Logs/Heatblast/heatblast.log`, where Console.app looks
//! - Linux: `$XDG_STATE_HOME/heatblast/heatblast.log`
//! - Windows: `%LOCALAPPDATA%\Heatblast\logs\heatblast.log`
//!
//! `HEATBLAST_LOG=debug` logs more. A file past 5 MB is moved aside, at
//! startup or as it's written, so at most two are kept, however long the
//! app runs.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use log::{LevelFilter, Log, Metadata, Record};

const ROTATE_AT: u64 = 5 * 1024 * 1024;

/// How long the panic hook waits for the log. Another thread writing a
/// line lets go within it; a panic while this thread held the log never
/// would, and waiting for ever would hang instead of ending the app.
const PANIC_WAIT: Duration = Duration::from_secs(1);

struct FileLogger {
    file: Mutex<LogFile>,
    level: LevelFilter,
}

/// The open log. Another copy of Heatblast may be writing the same one, and
/// move it aside.
struct LogFile {
    file: File,
    path: PathBuf,
    /// It's moved aside once it's bigger than this. More than `rotate_at`
    /// after that failed, so it isn't tried for every line.
    limit: u64,
    rotate_at: u64,
}

impl LogFile {
    fn open(path: &Path, rotate_at: u64) -> Option<Self> {
        let mut log = Self {
            file: open(path)?,
            path: path.to_path_buf(),
            limit: rotate_at,
            rotate_at,
        };
        log.move_aside_if_big();
        Some(log)
    }

    fn write(&mut self, line: &[u8]) {
        // Another copy may have moved the log aside since the last line.
        // Lines written to the one it moved would go when that's replaced.
        if !is_at(&self.file, &self.path)
            && let Some(file) = open(&self.path)
        {
            self.file = file;
            self.limit = self.rotate_at;
        }
        let _ = self.file.write_all(line);
        self.move_aside_if_big();
    }

    /// Moves the log aside once it's too big, and starts a new one.
    fn move_aside_if_big(&mut self) {
        // As big as it is, with what other copies wrote.
        let size = self.file.metadata().map_or(0, |m| m.len());
        if size <= self.limit {
            return;
        }
        let _ = self.file.flush();
        // One copy does it: with two at once, the second would move the new
        // log over the old one. Locked by another, that one is doing it.
        #[cfg(unix)]
        if matches!(self.file.try_lock(), Err(fs::TryLockError::WouldBlock)) {
            return;
        }
        // If that fails the old file goes on being written, and is tried
        // again past another `rotate_at`.
        self.limit = size.saturating_add(self.rotate_at);
        if is_at(&self.file, &self.path) {
            let _ = fs::rename(&self.path, self.path.with_extension("old.log"));
        }
        if !is_at(&self.file, &self.path)
            && let Some(file) = open(&self.path)
        {
            self.file = file;
            self.limit = self.rotate_at;
        }
        // The lock goes with the old file's handle, or here if it's kept.
        #[cfg(unix)]
        let _ = self.file.unlock();
    }
}

/// Whether `file` is still what's at `path`. Taken to be if that can't be
/// told, so the log is still written.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(open), Ok(there)) => (open.dev(), open.ino()) == (there.dev(), there.ino()),
        (_, Err(error)) => error.kind() != std::io::ErrorKind::NotFound,
        (Err(_), Ok(_)) => true,
    }
}

#[cfg(windows)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let id = |file: &File| {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the file owns a valid handle and info is writable.
        let read = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        (read != 0).then_some((
            info.dwVolumeSerialNumber,
            info.nFileIndexHigh,
            info.nFileIndexLow,
        ))
    };
    match File::open(path) {
        Ok(there) => id(file) == id(&there),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

#[cfg(not(any(unix, windows)))]
fn is_at(_: &File, path: &Path) -> bool {
    path.exists()
}

impl FileLogger {
    /// The log, or `None` when a panic can't get it in time.
    fn lock(&self) -> Option<MutexGuard<'_, LogFile>> {
        let wait = std::thread::panicking().then_some(PANIC_WAIT);
        lock_within(&self.file, wait)
    }
}

/// `mutex`, waiting for it at most `wait` if given. A poisoned lock is
/// still used: the log is only ever appended to.
fn lock_within<T>(mutex: &Mutex<T>, wait: Option<Duration>) -> Option<MutexGuard<'_, T>> {
    let Some(wait) = wait else {
        return Some(
            mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    };
    let give_up = Instant::now() + wait;
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Some(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => return None,
        }
    }
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        if is_noise(record.target(), &message) {
            return;
        }
        let time = jiff::Zoned::now().strftime("%Y-%m-%d %H:%M:%S%.3f");
        let line = format!(
            "{time} {:<5} {}: {message}\n",
            record.level(),
            record.target(),
        );
        if let Some(mut file) = self.lock() {
            file.write(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Some(mut file) = self.lock() {
            let _ = file.file.flush();
        }
    }
}

/// A warning that says nothing is wrong. At startup the editor's library
/// looks up a font that can't exist, to learn what a missing font falls back
/// to, and GPUI warns that it's missing. Logged every launch, it would teach
/// whoever reads the log to skip warnings.
fn is_noise(target: &str, message: &str) -> bool {
    target == "gpui::text_system" && message.contains("gpui-kit-font-that-is-not-installed")
}

pub fn path() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        Some(dirs::home_dir()?.join("Library/Logs/Heatblast/heatblast.log"))
    } else if cfg!(windows) {
        Some(dirs::data_local_dir()?.join("Heatblast\\logs\\heatblast.log"))
    } else {
        Some(
            dirs::state_dir()
                .or_else(dirs::data_local_dir)?
                .join("heatblast/heatblast.log"),
        )
    }
}

/// Opens the log for appending.
fn open(path: &Path) -> Option<File> {
    fs::create_dir_all(path.parent()?).ok()?;
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Starts logging to the file, and logs panics before they end the app.
/// Without a place to write, the app runs without a log.
pub fn init() {
    let Some(path) = path() else {
        return;
    };
    let Some(file) = LogFile::open(&path, ROTATE_AT) else {
        return;
    };
    let level = std::env::var("HEATBLAST_LOG")
        .ok()
        .and_then(|level| level.parse().ok())
        .unwrap_or(LevelFilter::Info);
    let logger = FileLogger {
        file: Mutex::new(file),
        level,
    };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level);
    }

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        log::error!("panic: {info}\n{backtrace}");
        log::logger().flush();
        default_hook(info);
    }));
    log::info!(
        "Heatblast {} starting, logging to {}",
        env!("CARGO_PKG_VERSION"),
        crate::paths::display(&path)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_font_probe_is_dropped() {
        let probe = r#"failed to load font Font { family: "gpui-kit-font-that-is-not-installed" }: no font found"#;
        assert!(is_noise("gpui::text_system", probe));
        assert!(!is_noise(
            "gpui::text_system",
            r#"failed to load font Font { family: "Menlo" }: no font found"#
        ));
        assert!(!is_noise("heatblast::git", probe));
    }

    #[test]
    fn writes_lines_at_its_level_and_moves_big_logs_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/heatblast.log");
        let logger = FileLogger {
            file: Mutex::new(LogFile::open(&path, ROTATE_AT).unwrap()),
            level: LevelFilter::Info,
        };
        let record = |level, text| {
            logger.log(
                &Record::builder()
                    .level(level)
                    .target("heatblast::git")
                    .args(format_args!("{text}"))
                    .build(),
            )
        };
        record(log::Level::Warn, "git push failed: rejected");
        record(log::Level::Debug, "not at this level");
        logger.flush();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        // "2026-12-18 05:31:19.978 WARN  heatblast::git: git push failed: rejected"
        assert_eq!(
            lines[0].len(),
            23 + " WARN  heatblast::git: git push failed: rejected".len()
        );
        assert!(lines[0].ends_with(" WARN  heatblast::git: git push failed: rejected"));

        fs::write(&path, vec![b'x'; ROTATE_AT as usize + 1]).unwrap();
        drop(LogFile::open(&path, ROTATE_AT).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        let old = path.with_extension("old.log");
        assert_eq!(fs::metadata(old).unwrap().len(), ROTATE_AT + 1);
    }

    #[test]
    fn moves_the_log_aside_while_running_once_it_grows_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heatblast.log");
        let logger = FileLogger {
            file: Mutex::new(LogFile::open(&path, 100).unwrap()),
            level: LevelFilter::Info,
        };
        let line = |text: &str| {
            logger.log(
                &Record::builder()
                    .level(log::Level::Info)
                    .target("heatblast::git")
                    .args(format_args!("{text}"))
                    .build(),
            )
        };
        line("first, about seventy bytes with the time and target");
        line("second, which takes it past a hundred");
        line("third, in the new file");
        logger.flush();
        let old = fs::read_to_string(path.with_extension("old.log")).unwrap();
        assert_eq!(old.lines().count(), 2);
        let new = fs::read_to_string(&path).unwrap();
        assert_eq!(new.lines().count(), 1);
        assert!(new.ends_with(" third, in the new file\n"));
    }

    /// Two copies of Heatblast write one log. After one had moved it aside
    /// twice, the other was still writing to a file that was gone.
    #[test]
    fn two_copies_sharing_a_log_lose_no_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("heatblast.log");
        let mut one = LogFile::open(&path, 100).unwrap();
        let mut two = LogFile::open(&path, 100).unwrap();
        two.write(b"two is here\n");
        for _ in 0..2 {
            one.write(&[b'x'; 101]);
        }
        let new = || fs::read_to_string(&path).unwrap();
        assert_eq!(new(), "");
        two.write(b"two is still here\n");
        assert_eq!(new(), "two is still here\n");
        // And it counts what the other wrote: the log is moved once it's
        // too big, whoever made it so.
        one.write(&[b'y'; 80]);
        assert!(new().len() > 90);
        two.write(b"over a hundred now\n");
        assert_eq!(new(), "");
        let old = fs::read_to_string(path.with_extension("old.log")).unwrap();
        assert!(old.starts_with("two is still here\n"), "{old}");
        assert!(old.ends_with("over a hundred now\n"), "{old}");
        one.write(b"one again\n");
        assert_eq!(new(), "one again\n");
    }

    #[test]
    fn a_panic_never_waits_for_ever_on_the_log() {
        let mutex = Mutex::new(());
        let held = mutex.lock().unwrap();
        // As if this thread panicked while writing a line.
        let started = Instant::now();
        assert!(lock_within(&mutex, Some(Duration::from_millis(50))).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(held);
        assert!(lock_within(&mutex, Some(Duration::from_millis(50))).is_some());
    }
}
