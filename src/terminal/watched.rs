//! The PTY, with its output looked through on the way to
//! `alacritty_terminal`, for what that ignores: programs asking to be told
//! of a change of theme (see [`super::scheme`]) and saying what they're
//! doing (see [`super::status`]), and the shell telling what was typed, in
//! the form kitty's shell integration does
//! (<https://sw.kovidgoyal.net/kitty/shell-integration/>).

use std::io::{self, Read};
use std::sync::Arc;

use alacritty_terminal::event::{Event as TermEvent, EventListener as _, OnResize, WindowSize};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::tty::{self, ChildEvent, EventedPty, EventedReadWrite};
use polling::{Event, PollMode, Poller};

use super::EventProxy;
use super::scheme::Asked;
use super::status::{self, Message, Reports};

pub struct Watched {
    pty: tty::Pty,
    scan: Scan,
    asked: Asked,
    reports: Arc<FairMutex<Reports>>,
    typed: Arc<FairMutex<String>>,
    proxy: EventProxy,
}

impl Watched {
    pub fn new(
        pty: tty::Pty,
        asked: Asked,
        reports: Arc<FairMutex<Reports>>,
        typed: Arc<FairMutex<String>>,
        proxy: EventProxy,
    ) -> Self {
        Self {
            pty,
            scan: Scan::default(),
            asked,
            reports,
            typed,
            proxy,
        }
    }
}

/// The process group in front.
fn front(pty: &tty::Pty) -> Option<i32> {
    #[cfg(unix)]
    return super::foreground::foreground_group(pty.file());
    // Windows has no such thing, so there it's whoever asked last.
    #[cfg(not(unix))]
    {
        let _ = pty;
        Some(1)
    }
}

/// The same, or `None` for the shell itself. Windows can't tell when a
/// program has gone, so there it's always `None`: only that an agent
/// finished is kept, which stays true.
fn program_in_front(pty: &tty::Pty) -> Option<i32> {
    #[cfg(unix)]
    return front(pty).filter(|group| *group != pty.child().id() as i32);
    #[cfg(not(unix))]
    {
        let _ = pty;
        None
    }
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.pty.reader().read(buf)?;
        let Self {
            pty,
            scan,
            asked,
            reports,
            typed,
            proxy,
        } = self;
        let mut scheme = None;
        // Looked up once for all that's read together.
        let mut program = None;
        scan.look(&buf[..read], |found| match found {
            Found::Scheme(on) => scheme = Some(on),
            Found::Reset => {
                scheme = Some(false);
                reports.lock().reset();
            }
            Found::Status(body) => match status::parse(body) {
                // Queued before the answers to what's asked after it: an
                // agent asks something every terminal answers right behind
                // this, and once that's answered it stops waiting.
                Some(Message::Query) => {
                    proxy.send_event(TermEvent::PtyWrite(status::ANSWER.into()))
                }
                Some(Message::Report(report)) => {
                    let program = *program.get_or_insert_with(|| program_in_front(pty));
                    reports.lock().apply(report, program);
                }
                None => {}
            },
            // Quoted for the shell, which makes it one word.
            Found::Typed(quoted) => {
                let words = shlex::split(&String::from_utf8_lossy(quoted));
                *typed.lock() = match words.as_deref() {
                    Some([line]) => line.clone(),
                    _ => String::new(),
                };
            }
        });
        if let Some(on) = scheme {
            asked.set(if on { front(pty).unwrap_or(0) } else { 0 });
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

/// What [`Scan`] looks for.
#[derive(Debug, PartialEq, Eq)]
enum Found<'a> {
    /// `CSI ? 2031 h` or `l`, alone or among other modes.
    Scheme(bool),
    /// A full reset.
    Reset,
    /// What follows `OSC 7501 ;`.
    Status(&'a [u8]),
    /// The command about to run: what follows `OSC 133 ; C ; cmdline=`.
    Typed(&'a [u8]),
}

/// Finds those wherever the output is cut between two reads.
#[derive(Default)]
struct Scan {
    at: At,
    /// The OSC being read, as long as it can be one of those.
    osc: Vec<u8>,
}

#[derive(Clone, Copy, Default)]
enum At {
    #[default]
    Text,
    Escape,
    Csi,
    Modes {
        number: u32,
        found: bool,
    },
    Osc,
    /// An escape in one, which ends it if a backslash follows.
    OscEscape,
}

const STATUS: &[u8] = b"7501;";
const TYPED: &[u8] = b"133;C;cmdline=";
/// The longest either can be. A longer status is ignored, as the protocol
/// has it, and a longer command isn't known.
const OSC_MAX: usize = 4096;

impl Scan {
    fn look(&mut self, output: &[u8], mut found: impl FnMut(Found)) {
        let mut rest = output;
        while let Some((&byte, after)) = rest.split_first() {
            if matches!(self.at, At::Text) {
                // Most of a flood is text, so it's skipped whole.
                let Some(at) = rest.iter().position(|byte| *byte == 0x1b) else {
                    break;
                };
                rest = &rest[at + 1..];
                self.at = At::Escape;
                continue;
            }
            rest = after;
            self.at = match (self.at, byte) {
                (At::Osc, 0x1b) => At::OscEscape,
                (At::Osc, 0x07) | (At::OscEscape, b'\\') => {
                    if let Some(body) = self.osc.strip_prefix(STATUS) {
                        found(Found::Status(body));
                    } else if let Some(line) = self.osc.strip_prefix(TYPED) {
                        found(Found::Typed(line));
                    }
                    At::Text
                }
                // Cancelled.
                (At::Osc, 0x18 | 0x1a) => At::Text,
                (At::Osc, _) => {
                    self.osc.push(byte);
                    let begins = |wanted: &[u8]| {
                        let read = self.osc.len().min(wanted.len());
                        self.osc[..read] == wanted[..read]
                    };
                    if !begins(STATUS) && !begins(TYPED) {
                        At::Text
                    } else if self.osc.len() > OSC_MAX {
                        // Not the command before it, either.
                        if begins(TYPED) {
                            found(Found::Typed(b""));
                        }
                        At::Text
                    } else {
                        At::Osc
                    }
                }
                (_, 0x1b) => At::Escape,
                (At::Escape | At::OscEscape, b'[') => At::Csi,
                (At::Escape | At::OscEscape, b']') => {
                    self.osc.clear();
                    At::Osc
                }
                (At::Escape | At::OscEscape, b'c') => {
                    found(Found::Reset);
                    At::Text
                }
                (At::Csi, b'?') => At::Modes {
                    number: 0,
                    found: false,
                },
                (At::Modes { number, found }, b'0'..=b'9') => At::Modes {
                    number: number
                        .saturating_mul(10)
                        .saturating_add((byte - b'0') as u32),
                    found,
                },
                (At::Modes { number, found }, b';') => At::Modes {
                    number: 0,
                    found: found || number == 2031,
                },
                (
                    At::Modes {
                        number,
                        found: earlier,
                    },
                    b'h' | b'l',
                ) => {
                    if earlier || number == 2031 {
                        found(Found::Scheme(byte == b'h'));
                    }
                    At::Text
                }
                _ => At::Text,
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What's found in `output`, read in the parts given, as text.
    fn all(parts: &[&[u8]]) -> Vec<String> {
        let mut scan = Scan::default();
        let mut all = Vec::new();
        for part in parts {
            scan.look(part, |found| {
                all.push(match found {
                    Found::Scheme(on) => format!("scheme {on}"),
                    Found::Reset => "reset".into(),
                    Found::Status(body) => String::from_utf8_lossy(body).into_owned(),
                    Found::Typed(line) => format!("typed {}", String::from_utf8_lossy(line)),
                })
            });
        }
        all
    }

    #[test]
    fn finds_each_among_other_output() {
        for (output, expected) in [
            ("\x1b[?2031h", vec!["scheme true"]),
            ("text \x1b[?2031l more", vec!["scheme false"]),
            ("\x1b[?1004;2031;2004h", vec!["scheme true"]),
            (
                "\x1b[?2031h\x1b[31mred\x1b[?2031l",
                vec!["scheme true", "scheme false"],
            ),
            ("\x1b[?2031h\x1bc", vec!["scheme true", "reset"]),
            ("a\x1b]7501;?\x07b", vec!["?"]),
            (
                "\x1b]0;title\x07\x1b]7501;state=idle\x1b\\\x1b[?2031h",
                vec!["state=idle", "scheme true"],
            ),
            // Cut short by another sequence, which still counts.
            ("\x1b]7501;state=id\x1b[?2031h", vec!["scheme true"]),
            (
                "\x1b]7501;state=id\x1b]7501;state=done\x07",
                vec!["state=done"],
            ),
            ("\x1b]7501;state=idle\x18\x07", vec![]),
            (
                "\x1b]133;A\x07\x1b]133;C;cmdline=git\\ pull\x07\x1b]133;C\x07",
                vec!["typed git\\ pull"],
            ),
            ("\x1b]133;C;cmdline=''\x07", vec!["typed ''"]),
            ("?2031h", vec![]),
            ("\x1b[2031h", vec![]),
            ("\x1b[?2031$p", vec![]),
            ("\x1b[?12031h", vec![]),
            ("\x1b[?2004h", vec![]),
            ("\x1b[?99999999999h", vec![]),
            ("7501;state=idle\x07", vec![]),
            ("\x1b]75011;state=idle\x07", vec![]),
            ("\x1b]750\x07", vec![]),
        ] {
            assert_eq!(all(&[output.as_bytes()]), expected, "{output:?}");
        }
    }

    #[test]
    fn finds_them_cut_anywhere() {
        let output = b"\x1b[0m\x1b[?1004;2031h\x1b]7501;state=done:app=codex\x1b\\.";
        for at in 0..output.len() {
            assert_eq!(
                all(&[&output[..at], &output[at..]]),
                ["scheme true", "state=done:app=codex"],
                "{at}"
            );
        }
    }

    #[test]
    fn ignores_one_too_long() {
        let long = format!("\x1b]7501;state=idle:msg={}\x07", "a".repeat(OSC_MAX));
        let output = format!("{long}\x1b]7501;state=done\x07");
        assert_eq!(all(&[output.as_bytes()]), ["state=done"]);
        let long = format!("\x1b]133;C;cmdline={}\x07", "a".repeat(OSC_MAX));
        assert_eq!(all(&[long.as_bytes()]), ["typed "]);
    }
}
