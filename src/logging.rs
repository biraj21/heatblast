//! A log file, so problems can be looked into afterwards: what Git said when
//! it failed, errors shown to the person, panics with where they happened.
//! GPUI's own warnings land here too.
//!
//! - macOS: `~/Library/Logs/Heatblast/heatblast.log`, where Console.app looks
//! - Linux: `$XDG_STATE_HOME/heatblast/heatblast.log`
//! - Windows: `%LOCALAPPDATA%\Heatblast\logs\heatblast.log`
//!
//! `HEATBLAST_LOG=debug` logs more. A file past 5 MB is moved aside at
//! startup, so at most two are kept.

use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use log::{LevelFilter, Log, Metadata, Record};

const ROTATE_AT: u64 = 5 * 1024 * 1024;

struct FileLogger {
    file: Mutex<File>,
    level: LevelFilter,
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
        if let Ok(mut file) = self.file.lock() {
            let _ = file.write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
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

/// Opens the log for appending, first moving it aside if it's grown too big.
fn open(path: &Path) -> Option<File> {
    fs::create_dir_all(path.parent()?).ok()?;
    if fs::metadata(path).is_ok_and(|m| m.len() > ROTATE_AT) {
        let _ = fs::rename(path, path.with_extension("old.log"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

/// Starts logging to the file, and logs panics before they end the app.
/// Without a place to write, the app runs without a log.
pub fn init() {
    let Some(path) = path() else {
        return;
    };
    let Some(file) = open(&path) else {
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
            file: Mutex::new(open(&path).unwrap()),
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
        drop(open(&path).unwrap());
        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        let old = path.with_extension("old.log");
        assert_eq!(fs::metadata(old).unwrap().len(), ROTATE_AT + 1);
    }
}
