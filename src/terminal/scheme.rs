//! Telling programs when the theme turns light or dark. One that adapts, as
//! Claude Code does with its theme on auto, asks for the background colour
//! when it starts, then turns on mode 2031 to be told of changes
//! (<https://contour-terminal.org/vt-extensions/color-palette-update-notifications/>).
//! `alacritty_terminal` ignores that mode, so it's picked out of the output
//! here, on the way to it.

use std::io::{self, Read};
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

use alacritty_terminal::event::{OnResize, WindowSize};
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use polling::{Event, PollMode, Poller};

/// What a program that asked is sent.
pub fn report(light: bool) -> &'static str {
    if light {
        "\x1b[?997;2n"
    } else {
        "\x1b[?997;1n"
    }
}

/// Which program asked to be told, by its process group, or 0 for none.
/// One that died without turning it off mustn't leave the shell being sent
/// reports, which it would show as typed text.
#[derive(Clone, Default)]
pub struct Asked(Arc<AtomicI32>);

impl Asked {
    /// Whether the program in front, of process group `front`, asked.
    pub fn by(&self, front: Option<i32>) -> bool {
        let asked = self.0.load(Ordering::Relaxed);
        asked != 0 && Some(asked) == front
    }
}

/// The PTY, with its output looked through as it's read.
pub struct Watched {
    pty: tty::Pty,
    scan: Scan,
    asked: Asked,
}

impl Watched {
    pub fn new(pty: tty::Pty, asked: Asked) -> Self {
        Self {
            pty,
            scan: Scan::default(),
            asked,
        }
    }

    fn front(&self) -> Option<i32> {
        #[cfg(unix)]
        return super::foreground::foreground_group(self.pty.file());
        // Windows has no such thing, so there it's whoever asked last.
        #[cfg(not(unix))]
        Some(1)
    }
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.pty.reader().read(buf)?;
        if let Some(on) = self.scan.last_set(&buf[..read]) {
            let group = if on { self.front().unwrap_or(0) } else { 0 };
            self.asked.0.store(group, Ordering::Relaxed);
        }
        Ok(read)
    }
}

impl EventedReadWrite for Watched {
    type Reader = Self;
    type Writer = <tty::Pty as EventedReadWrite>::Writer;

    unsafe fn register(
        &mut self,
        poll: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        // SAFETY: the caller keeps `self`, and so the PTY in it, for as
        // long as it's registered.
        unsafe { self.pty.register(poll, interest, mode) }
    }

    fn reregister(
        &mut self,
        poll: &Arc<Poller>,
        interest: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        self.pty.reregister(poll, interest, mode)
    }

    fn deregister(&mut self, poll: &Arc<Poller>) -> io::Result<()> {
        self.pty.deregister(poll)
    }

    fn reader(&mut self) -> &mut Self {
        self
    }

    fn writer(&mut self) -> &mut Self::Writer {
        self.pty.writer()
    }
}

impl EventedPty for Watched {
    fn next_child_event(&mut self) -> Option<ChildEvent> {
        self.pty.next_child_event()
    }
}

impl OnResize for Watched {
    fn on_resize(&mut self, size: WindowSize) {
        self.pty.on_resize(size);
    }
}

/// Finds `CSI ? 2031 h` and `l`, alone or among other modes, wherever the
/// output is cut between two reads.
#[derive(Default)]
enum Scan {
    #[default]
    Text,
    Escape,
    Csi,
    Modes {
        number: u32,
        found: bool,
    },
}

impl Scan {
    /// Whether `output` last turned the mode on or off, if it did.
    fn last_set(&mut self, output: &[u8]) -> Option<bool> {
        let mut set = None;
        let mut rest = output;
        while let Some((&byte, after)) = rest.split_first() {
            if matches!(self, Self::Text) {
                // Most of a flood is text, so it's skipped whole.
                let Some(at) = rest.iter().position(|byte| *byte == 0x1b) else {
                    break;
                };
                rest = &rest[at + 1..];
                *self = Self::Escape;
                continue;
            }
            rest = after;
            *self = match (&*self, byte) {
                (_, 0x1b) => Self::Escape,
                (Self::Escape, b'[') => Self::Csi,
                // A full reset.
                (Self::Escape, b'c') => {
                    set = Some(false);
                    Self::Text
                }
                (Self::Csi, b'?') => Self::Modes {
                    number: 0,
                    found: false,
                },
                (&Self::Modes { number, found }, b'0'..=b'9') => Self::Modes {
                    number: number
                        .saturating_mul(10)
                        .saturating_add((byte - b'0') as u32),
                    found,
                },
                (&Self::Modes { number, found }, b';') => Self::Modes {
                    number: 0,
                    found: found || number == 2031,
                },
                (&Self::Modes { number, found }, b'h' | b'l') => {
                    if found || number == 2031 {
                        set = Some(byte == b'h');
                    }
                    Self::Text
                }
                _ => Self::Text,
            };
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_mode_among_other_output() {
        let last = |output: &str| Scan::default().last_set(output.as_bytes());
        assert_eq!(last("\x1b[?2031h"), Some(true));
        assert_eq!(last("text \x1b[?2031l more"), Some(false));
        assert_eq!(last("\x1b[?1004;2031;2004h"), Some(true));
        assert_eq!(last("\x1b[?2031h\x1b[31mred\x1b[?2031l"), Some(false));
        assert_eq!(last("\x1b[?2031h\x1bc"), Some(false));
        for other in [
            "?2031h",
            "\x1b[2031h",
            "\x1b[?2031$p",
            "\x1b[?12031h",
            "\x1b[?2004h",
            "\x1b[?99999999999h",
        ] {
            assert_eq!(last(other), None, "{other:?}");
        }
    }

    #[test]
    fn finds_the_mode_cut_anywhere() {
        let output = b"\x1b[0m\x1b[?1004;2031h";
        for at in 0..output.len() {
            let mut scan = Scan::default();
            let first = scan.last_set(&output[..at]);
            assert_eq!(first.or(scan.last_set(&output[at..])), Some(true), "{at}");
        }
    }

    /// Only the program that asked is told, not the shell after it's gone.
    #[test]
    fn only_the_program_that_asked_counts() {
        let asked = Asked::default();
        assert!(!asked.by(None) && !asked.by(Some(7)));
        asked.0.store(7, Ordering::Relaxed);
        assert!(asked.by(Some(7)));
        assert!(!asked.by(Some(8)) && !asked.by(None));
    }
}
