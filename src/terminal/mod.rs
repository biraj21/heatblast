//! A terminal you can type into, drawn with GPUI.
//!
//! The work is split across two threads:
//!
//! - **PTY thread** (alacritty_terminal's `EventLoop`): reads the shell's
//!   output, parses escape codes and updates the `Term` grid of cells.
//! - **UI thread** (this view): draws the grid, turns key presses into bytes
//!   and sends them to the PTY thread.
//!
//! The grid sits behind a mutex both threads share. The PTY thread reports
//! changes through a channel; the view drains it and asks GPUI for a new
//! frame, so a flood of output still costs at most one draw per frame.

pub mod colors;
pub mod env;
pub mod find;
pub mod foreground;
pub mod glyphs;
pub mod keys;
pub mod links;
pub mod mouse;
mod scheme;
pub mod shell_history;
pub mod snapshot;
pub mod status;
mod watched;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, GridCell, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{self, Config as TermConfig, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{
    ClearMode, Color, CursorShape, Handler as _, NamedColor, Processor,
};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::Entity;
#[cfg(test)]
use gpui::Keystroke;
use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, DispatchPhase,
    ElementInputHandler, EntityInputHandler, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    Font, FontFallbacks, FontStyle, FontWeight, HitboxBehavior, Hsla, KeyDownEvent, Modifiers,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent,
    ShapedLine, SharedString, StrikethroughStyle, Subscription, Task, TextAlign, TextRun,
    UTF16Selection, UnderlineStyle, Window, canvas, div, fill, font, outline, point, prelude::*,
    px, size,
};
use unicode_width::UnicodeWidthStr;

#[cfg(unix)]
use foreground::{children, open_file};
pub use shell_history::ShellHistory;

use crate::agents::{self, Agent, Running};
use crate::file_tree::DraggedFile;
use crate::icons::Icon;
use crate::text::{clamp_utf16, utf16_len, utf16_slice};
use crate::text_input::{TextInput, TextInputEvent};
use crate::{paths, theme};
use status::{Heat, Reports};

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 1.35;
const PADDING: f32 = 8.;
/// The smallest grid the terminal resizes to. Smaller than this, it keeps
/// the size it had (see `prepare_frame`).
const MIN_COLS: usize = 20;
const MIN_ROWS: usize = 2;
/// A shell that ends this soon after starting never got going, whatever its
/// exit code says, so its tab stays open to show what it printed.
const STARTUP: Duration = Duration::from_secs(3);

/// Hands terminal events from the PTY thread to the UI thread.
#[derive(Clone)]
struct EventProxy {
    events: mpsc::UnboundedSender<TermEvent>,
    /// Answers to programs' questions queued for the view and not yet sent.
    replies: Arc<AtomicUsize>,
    /// Set once the PTY thread has seen the shell exit, which it reaps as
    /// it does: from then on the shell's id may be another process's.
    exited: Arc<AtomicBool>,
}

/// How many answers can wait for the view at once. A program that asks
/// faster than the view answers (`yes $'\e[6n'`) loses the extra ones
/// rather than queueing them until memory runs out.
const MAX_QUEUED_REPLIES: usize = 256;

impl EventListener for EventProxy {
    fn send_event(&self, event: TermEvent) {
        if matches!(event, TermEvent::Exit) {
            self.exited.store(true, Ordering::Release);
        }
        if is_reply(&event) && self.replies.fetch_add(1, Ordering::Relaxed) >= MAX_QUEUED_REPLIES {
            self.replies.fetch_sub(1, Ordering::Relaxed);
            return;
        }
        let _ = self.events.unbounded_send(event);
    }
}

/// Events that make the view write an answer back to the program.
fn is_reply(event: &TermEvent) -> bool {
    matches!(
        event,
        TermEvent::PtyWrite(_)
            | TermEvent::ColorRequest(..)
            | TermEvent::TextAreaSizeRequest(_)
            | TermEvent::ClipboardLoad(..)
    )
}

/// How many answers the view sends a program. A program that asks without
/// reading the answers leaves them queued on the PTY thread, so past a burst
/// they're limited to a trickle.
struct ReplyBudget {
    tokens: f32,
    at: Instant,
}

impl ReplyBudget {
    const BURST: f32 = 1024.;
    const PER_SECOND: f32 = 64.;

    fn new() -> Self {
        Self {
            tokens: Self::BURST,
            at: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let now = Instant::now();
        let refill = now.duration_since(self.at).as_secs_f32() * Self::PER_SECOND;
        self.tokens = (self.tokens + refill).min(Self::BURST);
        self.at = now;
        if self.tokens < 1. {
            return false;
        }
        self.tokens -= 1.;
        true
    }
}

struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// Where the last frame put the grid, so a mouse position maps to a cell.
#[derive(Clone, Copy, Default)]
struct Layout {
    origin: Point<Pixels>,
    cell_width: Pixels,
    line_height: Pixels,
    cols: usize,
    rows: usize,
}

impl Layout {
    /// The cell under `position`, counted from the top left of the screen,
    /// and which half of it. Outside the grid, the nearest cell.
    fn cell_at(&self, position: Point<Pixels>) -> (usize, usize, Side) {
        if self.cols == 0 || self.rows == 0 {
            return (0, 0, Side::Left);
        }
        let x = ((position.x - self.origin.x) / self.cell_width).max(0.);
        let y = ((position.y - self.origin.y) / self.line_height).max(0.);
        let col = (x.floor() as usize).min(self.cols - 1);
        let row = (y.floor() as usize).min(self.rows - 1);
        let side = if x - col as f32 > 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        (col, row, side)
    }

    /// Whether `position` is over a cell, not the space around them.
    fn contains(&self, position: Point<Pixels>) -> bool {
        let area = size(
            self.cell_width * self.cols as f32,
            self.line_height * self.rows as f32,
        );
        Bounds::new(self.origin, area).contains(&position)
    }

    /// Where the cells at `cols` of row `row` are.
    fn cells(&self, row: usize, cols: Range<usize>) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.origin.x + self.cell_width * cols.start as f32,
                self.origin.y + self.line_height * row as f32,
            ),
            size(self.cell_width * cols.len() as f32, self.line_height),
        )
    }

    /// How many lines a selection dragged to height `y` scrolls by each
    /// [`DRAG_SCROLL_EVERY`]: back (positive) above the text, forward
    /// below it, one more for each line's height further out, at most a
    /// screen; none over the text.
    fn drag_scroll(&self, y: Pixels) -> i32 {
        if self.rows == 0 || self.line_height <= px(0.) {
            return 0;
        }
        let top = self.origin.y;
        let bottom = top + self.line_height * self.rows as f32;
        let (beyond, direction) = if y < top {
            (top - y, 1)
        } else if y >= bottom {
            (y - bottom, -1)
        } else {
            return 0;
        };
        let lines = 1 + (beyond / self.line_height) as usize;
        direction * lines.min(self.rows) as i32
    }
}

/// How often a selection dragged past the top or bottom scrolls.
const DRAG_SCROLL_EVERY: Duration = Duration::from_millis(25);
/// How far a press on a link moves before it's a drag, which opens nothing.
const LINK_SLIP: Pixels = px(5.);

pub enum TerminalEvent {
    /// The shell ended normally, so its tab can close. One that failed, or
    /// ended as soon as it started, stays open with its exit code shown, so
    /// what it printed can be read.
    Exited,
    /// Its flame, or the program it runs, isn't what it was.
    Changed,
}

/// What a terminal's agent is doing, by what the agent itself reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flame {
    pub heat: Heat,
    /// Whose it is, for a sentence: `Claude`.
    pub who: SharedString,
}

pub struct TerminalView {
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    focus_handle: FocusHandle,
    title: Option<SharedString>,
    exited: bool,
    started: Instant,
    exit_status: Option<ExitStatus>,
    last_output: Option<Instant>,
    /// Whether the terminal is the tab on screen. One that isn't doesn't
    /// redraw for output.
    on_screen: bool,
    /// What its program reported, which the PTY thread writes down, and what
    /// that comes to, as last worked out.
    reports: Arc<FairMutex<Reports>>,
    flame: Option<Flame>,
    /// The last command typed, as the shell tells it just before running it,
    /// also written down by the PTY thread. Empty if it doesn't tell.
    typed: Arc<FairMutex<String>>,
    replies: Arc<AtomicUsize>,
    asked_scheme: scheme::Asked,
    reply_budget: ReplyBudget,
    layout: Rc<Cell<Layout>>,
    scroll_remainder: Pixels,
    /// The left button is down making a selection.
    selecting: Option<Drag>,
    marked: Option<Marked>,
    /// The buttons pressed while the program had the mouse, in the order
    /// pressed, so each one's release, and any drag, go to the program too.
    mouse_buttons: Vec<mouse::Button>,
    /// The cell movement was last reported in. Programs hear about movement
    /// from cell to cell, not every pixel.
    mouse_cell: Option<(usize, usize)>,
    /// The link last drawn as one a click opens (see [`links`]): the one
    /// under the mouse while the key for it is held.
    shown_link: Rc<RefCell<Option<links::Link>>>,
    /// The address of the link a click began on, and where that was. It
    /// opens on release, if it's still the link drawn under the mouse.
    pressed_link: Option<(String, Point<Pixels>)>,
    /// Whether the program was last told the terminal has focus.
    has_focus: bool,
    /// The find bar, while it's open (Cmd-F; see [`find`]).
    find: Option<FindBar>,
    /// The main screen's last lines as last copied, to save with it, and
    /// when they were copied. While a full-screen program has the screen,
    /// the copy from before it opened is kept.
    lines: Option<(Arc<str>, Instant)>,
    copying: bool,
    /// The terminal's own shell history (see [`shell_history`]), whose
    /// lock is held while the view lives.
    history: Option<ShellHistory>,
    /// The program in the foreground, as last looked at; `None` at the
    /// shell's prompt.
    foreground: Option<Foreground>,
    /// What a restored terminal had running, typed back at its prompt. It's
    /// saved again until something is typed, so quitting before pressing
    /// Enter doesn't lose it.
    restored: Option<Running>,
    /// A command waiting for the shell's line editor, and until when it may
    /// wait.
    type_back: Option<(String, Instant)>,
    #[cfg(unix)]
    process: (i32, std::fs::File),
    /// Stops the shell when the view goes.
    hangup: Hangup,
    _events: Task<()>,
    _subscriptions: [Subscription; 3],
}

/// A selection being made with the mouse.
struct Drag {
    /// Where the mouse was last seen, which may be outside the terminal or
    /// the window.
    at: Point<Pixels>,
    /// Scrolling while it's past the top or bottom.
    scroll: Option<Task<()>>,
}

/// Text an input method is still composing, such as Japanese before the word
/// is chosen or an accent waiting for its letter. It is drawn at the cursor
/// but only sent once committed.
struct Marked {
    text: String,
    /// The part the input method has selected, in UTF-16.
    selection: Option<Range<usize>>,
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The program in a terminal's foreground, and what to type to get it back.
#[derive(Clone, Debug)]
pub struct Foreground {
    pub process: foreground::Process,
    /// `None` for a program that can't be typed back, such as one whose
    /// arguments aren't text.
    pub running: Option<Running>,
    /// The last command typed when this was worked out.
    typed: String,
}

/// How long a restored terminal waits for its shell's line editor before
/// giving up on typing back what was running.
const TYPE_BACK_WITHIN: Duration = Duration::from_secs(10);

/// The terminal's find bar and what it found.
struct FindBar {
    input: Entity<TextInput>,
    /// Top to bottom.
    matches: Vec<find::Match>,
    current: Option<usize>,
    /// The current match's start, as a line counted from the top of the
    /// scrollback, and a column, to find it again once output has moved
    /// the matches. Scrolling the view doesn't change it.
    anchor: Option<(i64, usize)>,
    /// How much was scrolled back when the matches were read. They're lines
    /// from the top of the screen, so they've moved up by what more is now.
    history: usize,
    /// Reading the matches again, soon or now.
    rerun: Option<Task<()>>,
    /// It has got to searching, so output from here on isn't in it.
    searching: bool,
    /// Output has arrived that no search will see: the terminal is off
    /// screen, where the matches aren't read again until it's drawn, or a
    /// search was under way.
    stale: bool,
    /// The text was laid out again at a new width, so the matches aren't
    /// where they were. None are drawn until they're read again.
    reflowed: bool,
    _events: Subscription,
}

impl FindBar {
    /// Takes what a search found as the matches to draw.
    fn show(&mut self, found: find::Found) {
        self.matches = found.matches;
        self.history = found.history;
        self.reflowed = false;
    }

    /// How many lines the text has moved since the matches were read, less
    /// than 0 for up. Once the scrollback is full it can't be told, and the
    /// matches are off until they're read again.
    fn moved<T>(&self, term: &Term<T>) -> i32 {
        self.history as i32 - term.history_size() as i32
    }
}

/// A shell running in a PTY, before it has a view. Dropping it, or the
/// view made from it, hangs up on the shell (see [`Hangup`]).
pub struct Spawned {
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    events: mpsc::UnboundedReceiver<TermEvent>,
    replies: Arc<AtomicUsize>,
    asked_scheme: scheme::Asked,
    reports: Arc<FairMutex<Reports>>,
    typed: Arc<FairMutex<String>>,
    #[cfg(unix)]
    process: (i32, std::fs::File),
    history: Option<ShellHistory>,
    hangup: Hangup,
}

impl Spawned {
    /// Hangs up on the shell. The same as dropping it, said out loud.
    pub fn stop(self) {
        drop(self);
    }
}

/// The PTY thread, which hands back the PTY when it stops.
#[cfg(unix)]
type PtyThread = std::thread::JoinHandle<(
    EventLoop<watched::Watched, EventProxy>,
    alacritty_terminal::event_loop::State,
)>;

/// Stops a shell when it's dropped. Whatever owns the shell, a [`Spawned`]
/// or the view made from it, holds one, so no path can forget to stop it,
/// and since it moves from one to the other it stops the shell once.
///
/// The PTY thread stops on `Shutdown`, and dropping the PTY sends the shell
/// SIGHUP and then waits for it, for ever if the shell ignores SIGHUP. So
/// on Unix the PTY is dropped here, on a thread of its own, once the shell
/// has had [`HANGUP_GRACE`] to go; one still running then is killed with
/// its process group.
struct Hangup {
    sender: EventLoopSender,
    #[cfg(unix)]
    pty: Option<(PtyThread, i32, Arc<AtomicBool>)>,
    /// Dropped once the shell is gone, for [`TerminalView::watch_shell`].
    #[cfg(unix)]
    gone: Option<std::sync::mpsc::Sender<()>>,
}

/// Hears when a terminal's shell is gone, after the terminal is dropped.
pub struct ShellGone(std::sync::mpsc::Receiver<()>);

/// Waits until `shells`, whose terminals have been dropped, are gone, or
/// have had the time a shell gets to go.
pub fn wait_until_gone(shells: Vec<ShellGone>) {
    let until = Instant::now() + HANGUP_GRACE + Duration::from_secs(1);
    for shell in shells {
        let _ = shell
            .0
            .recv_timeout(until.saturating_duration_since(Instant::now()));
    }
}

/// How long a shell gets to exit after SIGHUP before it's killed.
const HANGUP_GRACE: Duration = Duration::from_secs(3);

impl Drop for Hangup {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
        #[cfg(unix)]
        if let Some((thread, shell, exited)) = self.pty.take() {
            let gone = self.gone.take();
            // If no thread can be had, the PTY thread drops the PTY itself,
            // as it did before there was a deadline.
            let _ = std::thread::Builder::new()
                .name("shell hangup".into())
                .spawn(move || {
                    hang_up(thread, shell, &exited);
                    drop(gone);
                });
        }
    }
}

/// Waits for the PTY thread to stop, then hangs up on `shell`, kills its
/// process group if it's still there after [`HANGUP_GRACE`], and drops the
/// PTY, which reaps it.
#[cfg(unix)]
fn hang_up(thread: PtyThread, shell: i32, exited: &AtomicBool) {
    // It stops as soon as it reads `Shutdown`, or has stopped already.
    let Ok((pty, _)) = thread.join() else {
        return;
    };
    // A shell the PTY thread saw exit was reaped there, so its id may be
    // another process's by now: it gets no signal. Otherwise it hasn't been
    // reaped, and only dropping `pty` below reaps it, so until then its id
    // and its group's can't be anyone else's.
    if !exited.load(Ordering::Acquire) {
        // SAFETY: kill only sends a signal, to a process not yet reaped.
        unsafe { libc::kill(shell, libc::SIGHUP) };
        let deadline = Instant::now() + HANGUP_GRACE;
        while Instant::now() < deadline && !crate::git::exited(shell) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !crate::git::exited(shell) {
            // SAFETY: as above. The shell leads its own session, so its
            // group is its own: jobs it started in other groups hear the
            // hangup from the terminal instead.
            unsafe { libc::killpg(shell, libc::SIGKILL) };
        }
    }
    drop(pty);
}

/// Starts the user's login shell in `cwd`. This is separate from creating
/// the view so a failure can be reported before any view exists.
/// With `history`, the shell keeps its own history there (see
/// [`shell_history`]).
pub fn spawn(cwd: &Path, history: Option<ShellHistory>) -> anyhow::Result<Spawned> {
    spawn_with(cwd, None, login_shell(), history)
}

/// Starts `program` with `args` instead of the login shell, for tests that
/// need a particular shell.
#[cfg(test)]
pub fn spawn_shell(cwd: &Path, program: &str, args: &[&str]) -> anyhow::Result<Spawned> {
    let args = args.iter().map(|a| a.to_string()).collect();
    spawn_with(cwd, None, Some(tty::Shell::new(program.into(), args)), None)
}

/// Starts a shell like [`spawn`], with a restored terminal's saved lines
/// (from [`snapshot::capture`], already checked with [`snapshot::is_safe`])
/// above its prompt, then `note` as a dim line of Heatblast's own.
pub fn spawn_restored(
    cwd: &Path,
    lines: &str,
    note: &str,
    history: Option<ShellHistory>,
) -> anyhow::Result<Spawned> {
    debug_assert!(snapshot::is_safe(lines));
    let note: String = note.chars().filter(|c| !c.is_control()).collect();
    spawn_with(
        cwd,
        Some(format!("{lines}\x1b[0;2m[{note}]\x1b[0m\r\n")),
        login_shell(),
        history,
    )
}

fn spawn_with(
    cwd: &Path,
    preface: Option<String>,
    shell: Option<tty::Shell>,
    history: Option<ShellHistory>,
) -> anyhow::Result<Spawned> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    // The PTY's child ignores a failed `chdir`, so a missing folder would
    // start the shell in Heatblast's own folder instead, where an agent
    // would edit the wrong files.
    anyhow::ensure!(cwd.is_dir(), "there's no folder at {}", paths::display(cwd));

    let (events_tx, events) = mpsc::unbounded();
    let replies = Arc::new(AtomicUsize::new(0));
    let exited = Arc::new(AtomicBool::new(false));
    let proxy = EventProxy {
        events: events_tx,
        replies: replies.clone(),
        exited: exited.clone(),
    };
    let grid = GridSize { cols: 80, rows: 24 };
    let mut term = Term::new(TermConfig::default(), &grid, proxy.clone());
    // Before the PTY thread starts, so the shell's first output lands below.
    if let Some(preface) = preface {
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, preface.as_bytes());
    }
    let term = Arc::new(FairMutex::new(term));

    let mut env = HashMap::from([
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        ("TERM_PROGRAM".to_string(), "Heatblast".to_string()),
        (
            "TERM_PROGRAM_VERSION".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ]);
    // A history that can't be set up leaves the shell's usual one; the
    // terminal still opens.
    if let Some(history) = &history
        && cfg!(unix)
    {
        let user_zdotdir = std::env::var("ZDOTDIR").ok();
        match history.env(&user_shell(), user_zdotdir.as_deref()) {
            Ok(vars) => env.extend(vars),
            Err(error) => log::warn!("couldn't give a terminal its own history: {error:#}"),
        }
    }
    // Windows has one more field, so the default fills it in there.
    #[allow(clippy::needless_update)]
    let options = tty::Options {
        shell,
        working_directory: Some(cwd.to_path_buf()),
        drain_on_exit: true,
        env,
        ..Default::default()
    };
    let window_size = WindowSize {
        num_lines: 24,
        num_cols: 80,
        cell_width: 8,
        cell_height: 18,
    };
    let pty = tty::new(
        &options,
        window_size,
        NEXT_ID.fetch_add(1, Ordering::Relaxed),
    )?;
    #[cfg(unix)]
    let process = (pty.child().id() as i32, pty.file().try_clone()?);

    let asked_scheme = scheme::Asked::default();
    let reports = Arc::new(FairMutex::new(Reports::default()));
    let typed = Arc::new(FairMutex::new(String::new()));
    let pty = watched::Watched::new(
        pty,
        asked_scheme.clone(),
        reports.clone(),
        typed.clone(),
        proxy.clone(),
    );
    let event_loop = EventLoop::new(term.clone(), proxy, pty, true, false)?;
    let sender = event_loop.channel();
    let thread = event_loop.spawn();
    #[cfg(not(unix))]
    drop((thread, exited));
    let hangup = Hangup {
        sender: sender.clone(),
        #[cfg(unix)]
        pty: Some((thread, process.0, exited)),
        #[cfg(unix)]
        gone: None,
    };

    Ok(Spawned {
        term,
        sender,
        events,
        replies,
        asked_scheme,
        reports,
        typed,
        #[cfg(unix)]
        process,
        history,
        hangup,
    })
}

impl TerminalView {
    pub fn new(spawned: Spawned, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Spawned {
            term,
            sender,
            mut events,
            replies,
            asked_scheme,
            reports,
            typed,
            #[cfg(unix)]
            process,
            history,
            hangup,
        } = spawned;

        let events = cx.spawn(async move |this, cx| {
            while let Some(first) = events.next().await {
                // Take everything already waiting, then update once.
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
                last_clipboard_write_only(&mut batch);
                let updated = this.update(cx, |this, cx| {
                    for event in batch {
                        this.handle_event(event, cx);
                    }
                    this.try_type_back();
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        // Programs that ask are told when the terminal gains or loses focus:
        // the pane being clicked away from, or the window going to the back.
        let focus_handle = cx.focus_handle();
        let subscriptions = [
            cx.on_focus(&focus_handle, window, Self::report_focus),
            cx.on_blur(&focus_handle, window, Self::report_focus),
            cx.observe_window_activation(window, Self::report_focus),
        ];

        Self {
            term,
            sender,
            focus_handle,
            title: None,
            exited: false,
            started: Instant::now(),
            exit_status: None,
            last_output: None,
            on_screen: true,
            reports,
            flame: None,
            typed,
            replies,
            asked_scheme,
            reply_budget: ReplyBudget::new(),
            layout: Rc::default(),
            scroll_remainder: px(0.),
            selecting: None,
            marked: None,
            mouse_buttons: Vec::new(),
            mouse_cell: None,
            shown_link: Rc::default(),
            pressed_link: None,
            has_focus: false,
            find: None,
            lines: None,
            copying: false,
            history,
            foreground: None,
            restored: None,
            type_back: None,
            #[cfg(unix)]
            process,
            hangup,
            _events: events,
            _subscriptions: subscriptions,
        }
    }

    /// For waiting until the shell is gone once this view is dropped, which
    /// only starts it going. `None` where that can't be told.
    pub fn watch_shell(&mut self) -> Option<ShellGone> {
        #[cfg(unix)]
        {
            let (send, receive) = std::sync::mpsc::channel();
            self.hangup.gone = Some(send);
            Some(ShellGone(receive))
        }
        #[cfg(not(unix))]
        None
    }

    /// The title the running program set, if any. Claude Code and many
    /// shells set one; a plain zsh doesn't.
    pub fn title(&self) -> Option<SharedString> {
        self.title.clone()
    }

    pub fn last_output(&self) -> Option<Instant> {
        self.last_output
    }

    /// What its agent is doing, or `None` if no agent is open in it.
    pub fn flame(&self) -> Option<&Flame> {
        self.flame.as_ref()
    }

    /// The terminal is on screen, in the window being used: what finished in
    /// it has been seen.
    pub fn look(&mut self) {
        self.reports.lock().look();
        self.flame = self.work_out_flame();
    }

    fn work_out_flame(&self) -> Option<Flame> {
        let running = self.foreground.as_ref().and_then(|f| f.running.as_ref());
        let agent = match running {
            Some(Running::Agent { agent, .. }) => Some(*agent),
            _ => None,
        };
        let reports = self.reports.lock();
        // An agent that reports nothing, as an old version doesn't, is only
        // known to be open.
        let (heat, app) = reports
            .heat()
            .or_else(|| agent.map(|_| (Heat::Quiet, None)))?;
        let who = match (app, agent) {
            (Some(app), _) => match Agent::from_app(app) {
                Some(agent) => agent.name().into(),
                None => app.to_string().into(),
            },
            (None, Some(agent)) => agent.name().into(),
            (None, None) => "A program".into(),
        };
        Some(Flame { heat, who })
    }

    /// Works the flame out again, and tells the workspace if it changed.
    fn update_flame(&mut self, cx: &mut Context<Self>) {
        let flame = self.work_out_flame();
        if self.flame != flame {
            self.flame = flame;
            cx.emit(TerminalEvent::Changed);
        }
    }

    /// Whether something other than the shell, like an agent, is running:
    /// in the foreground, or in the background (`npm run dev &`).
    pub fn has_running_process(&self) -> bool {
        if self.exited {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let (shell_pid, file) = &self.process;
            // The terminal's foreground process group is the shell itself
            // while it waits at a prompt.
            // SAFETY: the descriptor is the PTY's, open for as long as
            // `file` is.
            let foreground = unsafe { libc::tcgetpgrp(file.as_raw_fd()) };
            (foreground > 0 && foreground != *shell_pid)
                || background_job(*shell_pid, open_file(*shell_pid, 0))
        }
        #[cfg(not(unix))]
        true
    }

    /// The folder the shell is in now, as the OS sees it. `None` if it
    /// can't be known, as on Windows, or once the shell has ended.
    pub fn current_dir(&self) -> Option<PathBuf> {
        if self.exited {
            return None;
        }
        #[cfg(unix)]
        return foreground::current_dir(self.process.0);
        #[cfg(not(unix))]
        None
    }

    fn needs_snapshot(&self) -> bool {
        self.lines
            .as_ref()
            .is_none_or(|(_, copied)| self.last_output.is_some_and(|at| at > *copied))
    }

    /// Coalesce output while one copy is in flight. Never queue behind a
    /// busy PTY on the UI thread or keep a closed view alive for a copy.
    pub fn copy_lines(&mut self, cx: &mut Context<Self>) {
        if self.copying || !self.needs_snapshot() {
            return;
        }
        self.copying = true;
        let term = self.term.clone();
        let at = Instant::now();
        cx.spawn(async move |this, cx| {
            let lines = cx
                .background_spawn(async move {
                    let text = snapshot::capture(&*term.try_lock_unfair()?);
                    text.map(|s| Arc::<str>::from(snapshot::redact(&s)))
                })
                .await;
            let _ = this.update(cx, |view, _| {
                view.copying = false;
                if let Some(lines) = lines
                    && view.lines.as_ref().is_none_or(|(_, last)| *last < at)
                {
                    view.lines = Some((lines, at));
                }
            });
        })
        .detach();
    }

    /// Looks at what's in the foreground again. A program seen before costs
    /// three system calls; a new one is read and classed once. Returns whether
    /// it changed, and draws the view again then: what runs shows in it,
    /// such as the find bar's note for an agent. What a program that's gone
    /// reported goes with it.
    pub fn poll_foreground(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.read_foreground();
        if changed {
            cx.emit(TerminalEvent::Changed);
            cx.notify();
        }
        self.reports.lock().only_from(self.program_in_front());
        self.update_flame(cx);
        changed
    }

    /// The process group in front, or `None` at the shell's prompt, and on
    /// Windows, which has no such thing.
    fn program_in_front(&self) -> Option<i32> {
        if self.exited {
            return None;
        }
        #[cfg(unix)]
        {
            let (shell, file) = &self.process;
            foreground::foreground_group(file).filter(|group| group != shell)
        }
        #[cfg(not(unix))]
        None
    }

    fn read_foreground(&mut self) -> bool {
        #[cfg(unix)]
        if !self.exited {
            let (shell, file) = &self.process;
            if let Some(group) = foreground::foreground_group(file).filter(|g| g != shell) {
                // Never clone a long argv or environment for an unchanged job.
                // One seen before the shell's word of it was read is looked
                // at again.
                let typed = self.typed.lock().clone();
                if let Some(known) = &self.foreground
                    && known.process.id.pid == group
                    && known.process.id.is_current()
                    && known.typed == typed
                {
                    return false;
                }
                if let Some(process) = foreground::process(group) {
                    let running = agents::classify(
                        &agents::as_typed(&process.argv, &typed),
                        process.exe.as_deref(),
                        process.env("PATH").map(|p| p.as_os_str()),
                    )
                    .map(|running| {
                        running.with_process(
                            |name| process.env_or_ours(name),
                            || foreground::current_dir(process.id.pid),
                        )
                    });
                    self.foreground = Some(Foreground {
                        process,
                        running,
                        typed,
                    });
                    return true;
                }
            }
        }
        self.foreground.take().is_some()
    }

    /// The program in the foreground, as last looked at.
    pub fn foreground(&self) -> Option<&Foreground> {
        self.foreground.as_ref()
    }

    /// Records the session an agent is in, found from its files, if it's
    /// still the same program.
    pub fn set_session(&mut self, program: foreground::ProgramId, id: String) {
        if let Some(Foreground {
            process,
            running: Some(Running::Agent { agent, session, .. }),
            ..
        }) = &mut self.foreground
            && process.id == program
            && agent.valid_session(&id)
        {
            *session = Some(id);
        }
    }

    /// What to type back if this terminal is restored: what runs now, or
    /// what was typed back and not yet replaced. Nothing at a prompt.
    pub fn running_to_save(&mut self, cx: &mut Context<Self>) -> Option<Running> {
        self.poll_foreground(cx);
        match &self.foreground {
            Some(foreground) => foreground.running.clone(),
            None => self.restored.clone(),
        }
    }

    /// Types `running`'s command at the prompt once the shell's line editor
    /// is ready, as a paste: the shell shows it and waits for Enter.
    pub fn type_back(&mut self, running: Running) {
        let running = running.rechecked();
        if let Some(line) = running.command_line() {
            self.type_back = Some((line, Instant::now() + TYPE_BACK_WITHIN));
            self.restored = Some(running);
        }
    }

    /// Sends the waiting command once the shell turns bracketed paste on,
    /// which zsh, bash 5.1 and later and fish do when their line editor
    /// starts. A shell that never does (macOS's own bash 3.2) gets nothing.
    fn try_type_back(&mut self) {
        let Some((_, until)) = &self.type_back else {
            return;
        };
        if self.exited || Instant::now() > *until {
            self.type_back = None;
            return;
        }
        if !self.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            return;
        }
        if let Some((line, _)) = self.type_back.take() {
            // Checked once more: nothing but printable text is pasted.
            let line: String = line.chars().filter(|c| !c.is_control()).collect();
            self.write(pasted(line.into_bytes(), true));
        }
    }

    /// Opens the find bar, or selects what's typed in it if it's open. Text
    /// selected in the terminal, on one line, is what's looked for.
    pub fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self
            .term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty() && !text.contains('\n'));
        let input = match &self.find {
            Some(bar) => bar.input.clone(),
            None => {
                let input = cx.new(|cx| TextInput::new("Find", cx).compact());
                let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| {
                    match event {
                        TextInputEvent::Changed => this.find_query(cx),
                        // Up, to older output, as other terminals do.
                        TextInputEvent::Submit => this.find_step(true, cx),
                        TextInputEvent::Cancel => this.close_find(window, cx),
                    }
                });
                self.find = Some(FindBar {
                    input: input.clone(),
                    matches: Vec::new(),
                    current: None,
                    anchor: None,
                    history: 0,
                    rerun: None,
                    searching: false,
                    stale: false,
                    reflowed: false,
                    _events: events,
                });
                input
            }
        };
        if let Some(text) = selected {
            input.update(cx, |input, cx| input.set_text(text, cx));
            self.find_query(cx);
        }
        input.update(cx, |input, cx| {
            let len = input.text().len();
            input.select(0..len, cx);
        });
        window.focus(&input.focus_handle(cx), cx);
        cx.notify();
    }

    /// Closes the find bar, giving the keyboard back to the terminal.
    pub fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.find.take().is_some() {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    /// Finds a new query, starting from the screen. Done at once, so Enter
    /// right after typing steps through what was typed.
    fn find_query(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut() else {
            return;
        };
        let query = bar.input.read(cx).text().to_string();
        let term = self.term.lock();
        let found = find::search(&term, &query);
        let bottom = term.screen_lines() as i32 - 1 - term.grid().display_offset() as i32;
        drop(term);
        bar.current = find::first_shown(&found.matches, bottom);
        // One under way is for the query before.
        bar.rerun = None;
        bar.searching = false;
        bar.stale = false;
        bar.show(found);
        self.show_current();
        cx.notify();
    }

    /// Goes to the next match up (older) or down (newer).
    fn find_step(&mut self, up: bool, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut() else {
            return;
        };
        bar.current = find::step(bar.matches.len(), bar.current, up);
        self.show_current();
        cx.notify();
    }

    /// Scrolls the current match into view if it's off screen.
    fn show_current(&mut self) {
        let Some(bar) = &self.find else {
            return;
        };
        if let Some(found) = bar.current.and_then(|ix| bar.matches.get(ix)) {
            let mut term = self.term.lock();
            let offset = term.grid().display_offset();
            let line = found.start().line.0 + bar.moved(&term);
            if let Some(wanted) =
                find::offset_showing(line, term.screen_lines(), offset, term.history_size())
            {
                term.scroll_display(Scroll::Delta(wanted as i32 - offset as i32));
            }
        }
        self.anchor_current();
    }

    fn anchor_current(&mut self) {
        if let Some(bar) = self.find.as_mut() {
            bar.anchor = bar.current.and_then(|ix| bar.matches.get(ix)).map(|found| {
                (
                    found.start().line.0 as i64 + bar.history as i64,
                    found.start().column.0,
                )
            });
        }
    }

    /// After new output, reads the matches again a moment later, at most
    /// once per [`find::RERUN`]. A terminal off screen, such as an agent's
    /// in another worktree, only notes that its matches are stale.
    fn find_after_output(&mut self, cx: &mut Context<Self>) {
        let on_screen = self.on_screen;
        let Some(bar) = self.find.as_mut() else {
            return;
        };
        if bar.input.read(cx).text().is_empty() {
            return;
        }
        if !on_screen || bar.searching {
            bar.stale = true;
        } else if bar.rerun.is_none() {
            self.find_soon(cx);
        }
    }

    /// The text was laid out again at a new width: the matches are read
    /// again once it holds still, as each step of a window being resized
    /// lays it out again.
    fn find_after_reflow(&mut self, cx: &mut Context<Self>) {
        if let Some(bar) = self.find.as_mut()
            && !bar.input.read(cx).text().is_empty()
        {
            bar.reflowed = true;
            self.find_soon(cx);
        }
    }

    /// Reads the matches again [`find::RERUN`] from now, in place of any
    /// search under way, keeping the match it was on. The search is done in
    /// the background, on a copy, as it reads the whole scrollback.
    fn find_soon(&mut self, cx: &mut Context<Self>) {
        let rerun = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(find::RERUN).await;
            let started = this.update(cx, |this, cx| {
                let on_screen = this.on_screen;
                let bar = this.find.as_mut()?;
                if !on_screen {
                    bar.rerun = None;
                    bar.stale = true;
                    return None;
                }
                bar.searching = true;
                bar.stale = false;
                Some((this.term.clone(), bar.input.read(cx).text().to_string()))
            });
            let Ok(Some((term, query))) = started else {
                return;
            };
            let found = cx
                .background_spawn(async move {
                    let copy = find::copy(&term.lock());
                    find::search(&copy, &query)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(bar) = this.find.as_mut() else {
                    return;
                };
                bar.rerun = None;
                bar.searching = false;
                bar.current = bar.anchor.and_then(|(line, col)| {
                    let line = (line - found.history as i64) as i32;
                    find::nearest(&found.matches, 0, (line, col))
                });
                bar.show(found);
                let missed = bar.stale;
                this.anchor_current();
                if missed {
                    this.find_after_output(cx);
                }
                cx.notify();
            });
        });
        if let Some(bar) = self.find.as_mut() {
            bar.searching = false;
            bar.rerun = Some(rerun);
        }
    }

    /// The matches on screen, and whether each is the current one.
    fn matches_on_screen(&self) -> Vec<(find::Match, bool)> {
        let Some(bar) = &self.find else {
            return Vec::new();
        };
        if bar.reflowed {
            return Vec::new();
        }
        let term = self.term.lock();
        let moved = bar.moved(&term);
        let top = -(term.grid().display_offset() as i32) - moved;
        let bottom = top + term.screen_lines() as i32 - 1;
        bar.matches
            .iter()
            .enumerate()
            .filter(|(_, m)| m.end().line.0 >= top && m.start().line.0 <= bottom)
            .map(|(ix, m)| (find::moved(m, moved), bar.current == Some(ix)))
            .collect()
    }

    /// What the find bar says while a program has the whole screen: see
    /// [`find::screen_only_note`].
    fn screen_only_note(&self) -> Option<&'static str> {
        if !self.term.lock().mode().contains(TermMode::ALT_SCREEN) {
            return None;
        }
        let agent = match self.foreground.as_ref().and_then(|f| f.running.as_ref()) {
            Some(Running::Agent { agent, .. }) => Some(*agent),
            _ => None,
        };
        Some(find::screen_only_note(agent))
    }

    /// The find bar: the field, how many it found, and its buttons, with a
    /// note under them when only the screen can be searched.
    fn render_find_bar(&self, bar: &FindBar, cx: &mut Context<Self>) -> gpui::AnyElement {
        let query_empty = bar.input.read(cx).text().is_empty();
        let count = match (bar.matches.len(), bar.current) {
            _ if query_empty => String::new(),
            (0, _) => "No results".to_string(),
            (n, current) => {
                let more = if n >= find::MAX_MATCHES { "+" } else { "" };
                match current {
                    Some(ix) => format!("{} of {n}{more}", ix + 1),
                    None => format!("{n}{more}"),
                }
            }
        };
        let button = |id: &'static str, icon: Icon, down: bool| {
            let mut glyph = icon.view(theme::muted());
            if down {
                glyph = glyph.with_transformation(gpui::Transformation::rotate(gpui::radians(
                    std::f32::consts::PI,
                )));
            }
            div()
                .id(id)
                .flex_none()
                .p_1()
                .rounded_md()
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover()))
                .child(glyph)
        };
        let note = self.screen_only_note();
        let row = div()
            .flex()
            .items_center()
            .gap_1()
            .child(div().flex_1().min_w_0().child(bar.input.clone()))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::muted())
                    .child(count),
            )
            .child(
                button("find-previous", Icon::ArrowUp, false)
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(true, cx))),
            )
            .child(
                button("find-next", Icon::ArrowUp, true)
                    .on_click(cx.listener(|this, _, _, cx| this.find_step(false, cx))),
            )
            .child(
                button("find-close", Icon::X, false)
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            );
        let bar = div()
            .id("terminal-find")
            .debug_selector(|| "terminal-find".into())
            .w(px(320.))
            .max_w_full()
            .flex()
            .flex_col()
            .gap_1()
            .pl_2()
            .pr_1()
            .py_1()
            .bg(theme::panel_bg())
            .border_1()
            .border_color(theme::border())
            .rounded_md()
            .shadow_md()
            .occlude()
            // The terminal behind doesn't see clicks here.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(row)
            .when_some(note, |el, note| {
                el.child(
                    div()
                        .id("find-screen-only")
                        .pr_1()
                        .text_xs()
                        .text_color(theme::muted())
                        .child(note),
                )
            });
        // As wide as the terminal at most, beside another tab.
        div()
            .absolute()
            .top_2()
            .left_2()
            .right_4()
            .flex()
            .justify_end()
            .child(bar)
            .into_any_element()
    }

    /// Types `text` into the open find bar, as if typed.
    #[cfg(test)]
    pub fn type_find(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(bar) = &self.find {
            bar.input.update(cx, |input, cx| input.set_text(text, cx));
            self.find_query(cx);
        }
    }

    /// The matches found, and whether they're where a search now would put
    /// them.
    #[cfg(test)]
    pub fn find_matches(&self, cx: &App) -> (Vec<find::Match>, bool) {
        let Some(bar) = &self.find else {
            return (Vec::new(), true);
        };
        let fresh = find::matches(&self.term.lock(), bar.input.read(cx).text());
        (bar.matches.clone(), bar.matches == fresh)
    }

    #[cfg(test)]
    pub fn find_status(&self, cx: &App) -> Option<(String, usize, Option<usize>)> {
        self.find.as_ref().map(|bar| {
            (
                bar.input.read(cx).text().to_string(),
                bar.matches.len(),
                bar.current,
            )
        })
    }

    /// The id of the terminal's own shell history, to save with it.
    pub fn history_id(&self) -> Option<&str> {
        self.history.as_ref().map(|history| history.id.as_str())
    }

    /// Keep the old screen if the shell immediately opens a full-screen app.
    pub fn seed_history(&mut self, lines: Arc<str>) {
        self.lines = Some((lines, self.started));
    }

    /// Periodic saves share the background copy. Only the final flush
    /// needs to synchronously catch output since the last tick.
    pub fn saved_lines(&mut self, flush: bool) -> Arc<str> {
        if flush && self.needs_snapshot() {
            let now = Instant::now();
            let text = snapshot::capture(&self.term.lock());
            if let Some(text) = text {
                self.lines = Some((snapshot::redact(&text).into(), now));
            }
        }
        self.lines
            .as_ref()
            .map(|(text, _)| text.clone())
            .unwrap_or_default()
    }

    /// The terminal's background: the theme's, or one a program set.
    pub fn background(&self) -> Hsla {
        background(&self.term.lock())
    }

    /// Says whether the terminal is the tab on screen.
    pub fn set_on_screen(&mut self, on_screen: bool) {
        // Alacritty allocates scrollback in batches of 1,000 rows. Return
        // the unused rows once when hiding a tab, without waiting on a
        // busy PTY. The visible grid and all history stay intact.
        if self.on_screen
            && !on_screen
            && let Some(mut term) = self.term.try_lock_unfair()
        {
            term.grid_mut().truncate();
        }
        self.on_screen = on_screen;
    }

    fn handle_event(&mut self, event: TermEvent, cx: &mut Context<Self>) {
        if is_reply(&event) {
            self.replies.fetch_sub(1, Ordering::Relaxed);
            if !self.reply_budget.take() {
                return;
            }
        }
        match event {
            TermEvent::Wakeup => {
                self.last_output = Some(Instant::now());
                self.find_after_output(cx);
                self.update_flame(cx);
                if self.on_screen {
                    cx.notify();
                }
            }
            // A program that clears its title on the way out, as Claude Code
            // does, gives the terminal its own name back, not a blank tab.
            TermEvent::Title(title) => {
                let title = title.trim();
                self.set_title((!title.is_empty()).then(|| title.to_string().into()), cx);
            }
            TermEvent::ResetTitle => self.set_title(None, cx),
            // Replies to programs that ask the terminal a question, such as
            // where the cursor is. Some programs wait for the answer.
            TermEvent::PtyWrite(text) => {
                // Programs may check for the mode before turning it on, and
                // `Term` says it doesn't know it: it's on (1) or off (2).
                let text = if text == "\x1b[?2031;0$y" {
                    let state = if self.wants_scheme() { 1 } else { 2 };
                    format!("\x1b[?2031;{state}$y")
                } else {
                    text
                };
                self.write(text.into_bytes())
            }
            TermEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text))
            }
            TermEvent::ClipboardLoad(_, format) => {
                let text = cx
                    .read_from_clipboard()
                    .and_then(|item| item.text())
                    .unwrap_or_default();
                self.write(format(&text).into_bytes());
            }
            TermEvent::ColorRequest(index, format) => {
                let color = colors::lookup(self.term.lock().colors(), index);
                self.write(format(color).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let layout = self.layout.get();
                self.write(format(window_size(&layout)).into_bytes());
            }
            // The exit status comes first, then `Exit` once the last output
            // is read.
            TermEvent::ChildExit(status) => self.exit_status = Some(status),
            TermEvent::Exit => {
                if !self.exited {
                    self.exited = true;
                    match exit_message(self.exit_status, self.started.elapsed()) {
                        Some(message) => self.show_message(&message),
                        None => cx.emit(TerminalEvent::Exited),
                    }
                    self.poll_foreground(cx);
                    cx.notify();
                }
            }
            TermEvent::Bell | TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {}
        }
    }

    /// Redraws only for a new title: shells and agents set the same one
    /// at every prompt or step.
    fn set_title(&mut self, title: Option<SharedString>, cx: &mut Context<Self>) {
        if self.title != title {
            self.title = title;
            cx.notify();
        }
    }

    /// Prints a line of Heatblast's own below the output, dimmed.
    fn show_message(&self, message: &str) {
        let text = format!("\r\n\x1b[0;2m[{message}]\x1b[0m");
        let mut term = self.term.lock();
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *term, text.as_bytes());
    }

    fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            let _ = self.sender.send(Msg::Input(bytes));
        }
    }

    /// The visible screen as text, one line per row. A wide character's
    /// second cell is left out, so `日本` reads as typed.
    #[cfg(test)]
    pub fn screen_text(&self) -> String {
        let term = self.term.lock();
        let grid = term.grid();
        (0..grid.screen_lines())
            .map(|line| {
                let row = &grid[alacritty_terminal::index::Line(line as i32)];
                (0..grid.columns())
                    .map(|c| &row[Column(c)])
                    .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
                    .map(|cell| cell.c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Columns and rows, as last drawn.
    #[cfg(test)]
    pub fn grid_size(&self) -> (usize, usize) {
        let layout = self.layout.get();
        (layout.cols, layout.rows)
    }

    /// Sends text as if typed.
    #[cfg(test)]
    pub fn type_text(&self, text: &str) {
        self.write(text.as_bytes().to_vec());
    }

    /// Whether the shell's line editor is ready: it turns bracketed paste
    /// on when it starts.
    #[cfg(test)]
    pub fn is_ready_for_input(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Sends text the way keys typed by the user are sent.
    #[cfg(test)]
    pub fn type_keys(&mut self, text: &str) {
        self.send_input(text.as_bytes().to_vec());
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        // Blank screen selects as nothing but line breaks. Copying those
        // would lose what was copied before.
        if let Some(text) = self.term.lock().selection_to_string()
            && text.chars().any(|c| c != '\n')
        {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let m = &ks.modifiers;
        let shortcut = |key: &str| {
            if cfg!(target_os = "macos") {
                m.platform && !m.control && !m.alt && ks.key == key
            } else {
                m.control && m.shift && !m.alt && ks.key == key
            }
        };

        if shortcut("f") {
            self.open_find(window, cx);
            cx.stop_propagation();
            return;
        }
        // Keys typed in the find bar are its own, not the shell's. Its field
        // takes Enter (up) and Esc; Shift-Enter goes down.
        if let Some(bar) = &self.find
            && bar.input.focus_handle(cx).is_focused(window)
        {
            if ks.key == "enter" && m.shift && !m.platform && !m.control && !m.alt {
                self.find_step(false, cx);
                cx.stop_propagation();
            }
            return;
        }

        if shortcut("c") {
            self.copy_selection(cx);
            cx.stop_propagation();
            return;
        }
        if shortcut("v") {
            self.paste(cx);
            cx.stop_propagation();
            return;
        }
        if shortcut("k") {
            let mut term = self.term.lock();
            term.clear_screen(ClearMode::Saved);
            term.scroll_display(Scroll::Bottom);
            // A selection could reach into the rows just cleared.
            term.selection = None;
            drop(term);
            // At a prompt, the shell clears the screen and redraws its prompt
            // at the top. A running program would take `^L` as a key.
            if !self.has_running_process() {
                self.write(b"\x0c".as_slice());
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }

        let mode = *self.term.lock().mode();
        if m.shift && !mode.contains(TermMode::ALT_SCREEN) {
            let scroll = match ks.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.term.lock().scroll_display(scroll);
                cx.stop_propagation();
                cx.notify();
                return;
            }
        }

        if let Some(bytes) = keys::to_bytes(ks, mode) {
            self.send_input(bytes);
            window.prevent_default();
            cx.stop_propagation();
            cx.notify();
        } else if cfg!(target_os = "macos")
            && event.is_held
            && self.marked.is_none()
            && let Some(text) = keys::typed_text(ks)
        {
            // Held down, a key repeats. Left to the input handler, macOS
            // would offer accents for it instead, and vim users holding `j`
            // would get nothing. Elsewhere the repeat arrives as text anyway
            // (on Windows whether or not the key is handled here), so this
            // would type it twice.
            self.send_input(text.as_bytes().to_vec());
            cx.stop_propagation();
            cx.notify();
        }
        // Anything else is text, which arrives through the input handler
        // after this, or an app shortcut, which key bindings already had.
    }

    /// Sends what the user typed: jumps back to the live screen and drops
    /// any selection, as terminals do.
    fn send_input(&mut self, bytes: Vec<u8>) {
        // Typing first means the command isn't wanted: it's neither typed
        // back nor saved again.
        self.type_back = None;
        self.restored = None;
        {
            let mut term = self.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.write(bytes);
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.paste_text(&text);
        }
    }

    fn paste_text(&mut self, text: &str) {
        if self.exited {
            return;
        }
        // Terminals send Enter as a carriage return.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        self.send_input(pasted(text.into_bytes(), bracketed));
    }

    /// Types dropped files' paths, quoted for the shell, as other terminals
    /// do. Names with control characters are skipped: typed into a shell,
    /// a newline in one would run whatever came before it.
    pub fn drop_paths(&mut self, paths: &[PathBuf], window: &mut Window, cx: &mut Context<Self>) {
        let quoted: Vec<Vec<u8>> = paths.iter().filter_map(|path| shell_quote(path)).collect();
        if quoted.is_empty() || self.exited {
            return;
        }
        let mut text = quoted.join(&b' ');
        text.push(b' ');
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        self.send_input(pasted(text, bracketed));
        window.focus(&self.focus_handle, cx);
    }

    /// The point in the grid under `position`, scrollback included, and
    /// which half of its cell.
    fn grid_point(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let (col, row, side) = self.layout.get().cell_at(position);
        let display_offset = self.term.lock().grid().display_offset();
        let point = term::viewport_to_point(display_offset, GridPoint::new(row, Column(col)));
        (point, side)
    }

    /// The cell under `position`, counted from the top left of the screen.
    fn cell_at(&self, position: Point<Pixels>) -> (usize, usize) {
        let (col, row, _) = self.layout.get().cell_at(position);
        (col, row)
    }

    /// Whether the program has the mouse. Shift keeps it for selecting.
    fn program_has_mouse(&self, modifiers: &Modifiers) -> Option<TermMode> {
        let mode = *self.term.lock().mode();
        (mouse::wanted(mode) && !modifiers.shift).then_some(mode)
    }

    fn report_mouse(
        &mut self,
        action: mouse::Action,
        button: Option<mouse::Button>,
        position: Point<Pixels>,
        modifiers: &Modifiers,
        mode: TermMode,
    ) {
        let (col, row) = self.cell_at(position);
        let report = mouse::Report {
            action,
            button,
            col,
            row,
            shift: modifiers.shift,
            alt: modifiers.alt,
            control: modifiers.control,
        };
        if let Some(bytes) = mouse::encode(&report, mode) {
            self.write(bytes);
        }
    }

    /// Whether the program in front asked to be told of a change of theme.
    fn wants_scheme(&self) -> bool {
        #[cfg(unix)]
        let front = foreground::foreground_group(&self.process.1);
        #[cfg(not(unix))]
        let front = Some(1);
        !self.exited && self.asked_scheme.by(front)
    }

    /// The theme changed: tells the program in front, if it asked, so it can
    /// change its own colours too.
    pub fn theme_changed(&self) {
        if self.wants_scheme() {
            self.write(scheme::report(theme::current().is_light()).as_bytes());
        }
    }

    /// The address of the link drawn as one a click opens.
    #[cfg(test)]
    pub fn shown_link(&self) -> Option<String> {
        self.shown_link.borrow().as_ref().map(|l| l.url.clone())
    }

    /// Where the first `text` on screen is: the middle of its first cell.
    #[cfg(test)]
    pub fn place_of(&self, text: &str) -> Point<Pixels> {
        let screen = self.screen_text();
        let (row, col) = screen
            .lines()
            .enumerate()
            .find_map(|(row, line)| Some((row, line[..line.find(text)?].chars().count())))
            .unwrap_or_else(|| panic!("no {text:?} in:\n{screen}"));
        self.layout.get().cells(row, col..col + 1).center()
    }

    /// The link to draw with the mouse at `position` and `modifiers` held.
    fn link_at(
        &self,
        position: Point<Pixels>,
        modifiers: &Modifiers,
        window: &Window,
        cx: &App,
    ) -> Option<links::Link> {
        self.shows_links(modifiers, window, cx)
            .then(|| link_under(&self.term.lock(), self.layout.get(), position))
            .flatten()
    }

    /// Whether the link under the mouse is drawn as one: while the key is
    /// held in the window in front, and during a click on one, even with the
    /// key up already or in a window behind.
    fn shows_links(&self, modifiers: &Modifiers, window: &Window, cx: &App) -> bool {
        let held = opens_links(modifiers, cx) && window.is_window_active();
        self.selecting.is_none() && (held || self.pressed_link.is_some())
    }

    /// The mouse moved, over the terminal or not: draws again if that
    /// changes the link shown.
    fn link_moved(
        &mut self,
        over: bool,
        event: &MouseMoveEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let link = over
            .then(|| self.link_at(event.position, &event.modifiers, window, cx))
            .flatten();
        if link != *self.shown_link.borrow() {
            cx.notify();
        }
    }

    /// Cmd or another such key was pressed or let go, wherever the keyboard
    /// is: the link under the mouse shows or stops showing.
    pub fn modifiers_changed(
        &mut self,
        modifiers: &Modifiers,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.shown_link.borrow().is_some()
            || self
                .link_at(window.mouse_position(), modifiers, window, cx)
                .is_some()
        {
            cx.notify();
        }
    }

    fn report_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Letting go of Cmd after Cmd-Tab isn't heard here.
        if self.shown_link.borrow().is_some() {
            cx.notify();
        }
        let focused = crate::focus::has_keyboard(&self.focus_handle, window);
        if focused == self.has_focus {
            return;
        }
        self.has_focus = focused;
        if !self.exited && self.term.lock().mode().contains(TermMode::FOCUS_IN_OUT) {
            self.write(mouse::focus_report(focused));
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        // A click that opens a link is never the program's.
        if event.button == MouseButton::Left {
            // The program may have put another link there since the last
            // frame. With none drawn, as when the key was only just pressed,
            // it has to be by the release.
            self.pressed_link = opens_links(&event.modifiers, cx)
                .then(|| link_under(&self.term.lock(), self.layout.get(), event.position))
                .flatten()
                .filter(|link| {
                    let shown = self.shown_link.borrow();
                    shown.as_ref().is_none_or(|shown| shown.url == link.url)
                })
                .map(|link| (link.url, event.position));
            if self.pressed_link.is_some() {
                cx.notify();
                return;
            }
        }
        if let Some(mode) = self.program_has_mouse(&event.modifiers) {
            let Some(button) = mouse_button(event.button) else {
                return;
            };
            if !self.mouse_buttons.contains(&button) {
                self.mouse_buttons.push(button);
            }
            self.mouse_cell = Some(self.cell_at(event.position));
            self.report_mouse(
                mouse::Action::Press,
                Some(button),
                event.position,
                &event.modifiers,
                mode,
            );
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        let (point, side) = self.grid_point(event.position);
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.term.lock().selection = Some(Selection::new(kind, point, side));
        self.selecting = Some(Drag {
            at: event.position,
            scroll: None,
        });
        cx.notify();
    }

    /// Movement over the terminal, reported to a program that has the
    /// mouse. A selection's drag is [`Self::on_drag`].
    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if self.selecting.is_some() || self.pressed_link.is_some() {
            return;
        }
        if let Some(mode) = self.program_has_mouse(&event.modifiers) {
            let cell = self.cell_at(event.position);
            if self.mouse_cell != Some(cell) {
                self.mouse_cell = Some(cell);
                let button = self.mouse_buttons.first().copied();
                self.report_mouse(
                    mouse::Action::Move,
                    button,
                    event.position,
                    &event.modifiers,
                    mode,
                );
            }
        }
    }

    /// Movement anywhere while selecting, inside the window or out of it:
    /// the selection follows the mouse, and past the top or bottom the
    /// terminal scrolls, for as long as the mouse stays there.
    fn on_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some((_, from)) = self.pressed_link {
            if event.pressed_button != Some(MouseButton::Left) {
                self.pressed_link = None;
            } else if slipped(from, event.position) {
                self.pressed_link = None;
                // Dragged, so it selects, as it would without the key. Not
                // where the program has the mouse: it never heard the press.
                if self.program_has_mouse(&event.modifiers).is_none() {
                    let (point, side) = self.grid_point(from);
                    self.term.lock().selection =
                        Some(Selection::new(SelectionType::Simple, point, side));
                    self.selecting = Some(Drag {
                        at: event.position,
                        scroll: None,
                    });
                }
            }
        }
        let Some(drag) = &mut self.selecting else {
            return;
        };
        // The release went somewhere else, such as a menu that tracked
        // the mouse: the selection ends here rather than stay stuck.
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_selection(cx);
            return;
        }
        drag.at = event.position;
        if self.layout.get().drag_scroll(drag.at.y) == 0 {
            drag.scroll = None;
        } else if drag.scroll.is_none() {
            drag.scroll = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(DRAG_SCROLL_EVERY).await;
                    let more = this.update(cx, |this, cx| this.drag_scroll_step(cx));
                    if !more.unwrap_or(false) {
                        break;
                    }
                }
            }));
        }
        self.extend_selection();
        cx.notify();
    }

    /// One step of scrolling a selection dragged past the top or bottom.
    /// Says whether to go on: not once the mouse is back over the text,
    /// the button is up, the selection was cleared, or the terminal isn't
    /// shown.
    fn drag_scroll_step(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = &mut self.selecting else {
            return false;
        };
        let lines = self.layout.get().drag_scroll(drag.at.y);
        let mut term = self.term.lock();
        if !self.on_screen || lines == 0 || term.selection.is_none() {
            drag.scroll = None;
            return false;
        }
        term.scroll_display(Scroll::Delta(lines));
        drop(term);
        self.extend_selection();
        cx.notify();
        true
    }

    /// Moves the selection's moving end to the cell under the mouse, or
    /// the nearest one on screen when the mouse is outside.
    fn extend_selection(&mut self) {
        let Some(drag) = &self.selecting else {
            return;
        };
        let (point, side) = self.grid_point(drag.at);
        if let Some(selection) = self.term.lock().selection.as_mut() {
            selection.update(point, side);
        }
    }

    /// The left button is up: the selection is made, or dropped if it's
    /// empty, as after a plain click.
    fn end_selection(&mut self, cx: &mut Context<Self>) {
        self.selecting = None;
        let mut term = self.term.lock();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.button == MouseButton::Left
            && let Some((url, from)) = self.pressed_link.take()
        {
            let shown = self.shown_link.borrow().as_ref().map(|link| &link.url) == Some(&url);
            // The second click of two would open it twice.
            if shown && event.click_count < 2 && !slipped(from, event.position) {
                cx.open_url(&url);
            }
            cx.notify();
            return;
        }
        let held = mouse_button(event.button)
            .and_then(|button| self.mouse_buttons.iter().position(|b| *b == button));
        if let Some(ix) = held {
            let button = self.mouse_buttons.remove(ix);
            // Sent even with Shift held, so the program never sees a press
            // without its release.
            let mode = *self.term.lock().mode();
            self.report_mouse(
                mouse::Action::Release,
                Some(button),
                event.position,
                &event.modifiers,
                mode,
            );
            return;
        }
        // Only the left button selects; another's release leaves its drag.
        if event.button == MouseButton::Left {
            self.end_selection(cx);
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let line_height = self.layout.get().line_height;
        if line_height <= px(0.) {
            return;
        }
        self.scroll_remainder += event.delta.pixel_delta(line_height).y;
        let lines = (self.scroll_remainder / line_height) as i32;
        if lines == 0 {
            return;
        }
        self.scroll_remainder -= line_height * lines as f32;

        if let Some(mode) = self.program_has_mouse(&event.modifiers) {
            let button = if lines > 0 {
                mouse::Button::WheelUp
            } else {
                mouse::Button::WheelDown
            };
            for _ in 0..lines.unsigned_abs() {
                self.report_mouse(
                    mouse::Action::Press,
                    Some(button),
                    event.position,
                    &event.modifiers,
                    mode,
                );
            }
            return;
        }

        let mut term = self.term.lock();
        let mode = *term.mode();
        if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            // Full-screen programs like less have no scrollback; they get
            // arrow keys instead.
            drop(term);
            let key = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            self.write(key.repeat(lines.unsigned_abs() as usize).into_bytes());
        } else {
            term.scroll_display(Scroll::Delta(lines));
            drop(term);
            // Scrolling while selecting takes the selection along, to
            // the cell now under the mouse.
            if let Some(drag) = &mut self.selecting {
                drag.at = event.position;
                self.extend_selection();
            }
        }
        cx.notify();
    }
}

/// The input methods' view of the terminal. A terminal has no document they
/// could read or edit, only the text being composed, so that's all they see.
/// What they commit is sent to the program like typing.
impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let marked = &self.marked.as_ref()?.text;
        let range = clamp_utf16(marked, range);
        *adjusted_range = Some(range.clone());
        Some(utf16_slice(marked, range).to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = self.marked.as_ref().map_or(0..0, |marked| {
            let end = utf16_len(&marked.text);
            marked.selection.clone().unwrap_or(end..end)
        });
        Some(UTF16Selection {
            range,
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked
            .as_ref()
            .map(|marked| 0..utf16_len(&marked.text))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Whatever was being composed was never sent, so replacing it means
        // sending only the result.
        self.marked = None;
        if !self.exited && !text.is_empty() {
            self.send_input(text.as_bytes().to_vec());
        }
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!new_text.is_empty()).then(|| Marked {
            text: new_text.to_string(),
            selection: new_selected_range.map(|r| clamp_utf16(new_text, r)),
        });
        cx.notify();
    }

    /// Where the composed text is, so the input method puts its candidate
    /// window next to it: the cursor's cell, moved along by the composed text
    /// before `range`.
    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.layout.get();
        if layout.cols == 0 {
            return None;
        }
        let term = self.term.lock();
        let grid = term.grid();
        let at = term::point_to_viewport(grid.display_offset(), grid.cursor.point)?;
        drop(term);
        let before = self.marked.as_ref().map_or(0, |marked| {
            utf16_slice(&marked.text, 0..range.start).width()
        });
        let col = (at.column.0 + before).min(layout.cols - 1);
        Some(Bounds::new(
            point(
                layout.origin.x + layout.cell_width * col as f32,
                layout.origin.y + layout.line_height * at.line as f32,
            ),
            size(layout.cell_width, layout.line_height),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    /// Pasting from an input method's menu is a paste like Cmd-V.
    fn paste(&mut self, item: ClipboardItem, _window: &mut Window, _cx: &mut Context<Self>) {
        if let Some(text) = item.text() {
            self.paste_text(&text);
        }
    }
}

/// Drops every clipboard write (OSC 52) in `batch` but the last: each
/// would replace the one before, and a program writing many in a burst
/// would otherwise make the system clipboard take every one.
fn last_clipboard_write_only(batch: &mut Vec<TermEvent>) {
    let is_write = |event: &TermEvent| matches!(event, TermEvent::ClipboardStore(..));
    let Some(last) = batch.iter().rposition(is_write) else {
        return;
    };
    let mut ix = 0;
    batch.retain(|event| {
        let keep = ix >= last || !is_write(event);
        ix += 1;
        keep
    });
}

/// Whether a click with `modifiers` held opens a link: Cmd on a Mac, Ctrl
/// elsewhere, as in editors and other terminals.
fn opens_links(modifiers: &Modifiers, cx: &App) -> bool {
    modifiers.secondary(cx) && !modifiers.alt
}

/// Whether a press on a link at `from` is a drag by the time it's at `to`.
fn slipped(from: Point<Pixels>, to: Point<Pixels>) -> bool {
    (to - from).magnitude() > f64::from(LINK_SLIP)
}

/// The link under `mouse` in `term`, laid out as `layout`. Takes the terminal
/// locked: between two locks its scrollback, and so the point, can go.
fn link_under<T>(term: &Term<T>, layout: Layout, mouse: Point<Pixels>) -> Option<links::Link> {
    if !layout.contains(mouse) {
        return None;
    }
    let (col, row, _) = layout.cell_at(mouse);
    let at = GridPoint::new(row, Column(col));
    links::at(
        term,
        term::viewport_to_point(term.grid().display_offset(), at),
    )
}

/// The button a program hears about for one GPUI reports.
fn mouse_button(button: MouseButton) -> Option<mouse::Button> {
    match button {
        MouseButton::Left => Some(mouse::Button::Left),
        MouseButton::Middle => Some(mouse::Button::Middle),
        MouseButton::Right => Some(mouse::Button::Right),
        _ => None,
    }
}

/// Text to send as a paste. Programs that ask for it get it wrapped in
/// markers, so a pasted newline isn't mistaken for pressing Enter. Inside
/// the markers every ESC and Ctrl-C goes, as in Alacritty: an ESC left in
/// could spell the end marker (removing one `\e[201~` can join the pieces
/// around it into another), and whatever followed would run as typed. Some
/// shells also end a paste at Ctrl-C.
fn pasted(mut text: Vec<u8>, bracketed: bool) -> Vec<u8> {
    if !bracketed {
        return text;
    }
    text.retain(|b| !matches!(b, 0x1b | 0x03));
    let mut out = Vec::with_capacity(text.len() + 12);
    out.extend_from_slice(b"\x1b[200~");
    out.append(&mut text);
    out.extend_from_slice(b"\x1b[201~");
    out
}

/// What to print when the shell exits, if its tab should stay open: it
/// failed, or ended as soon as it started (a `$SHELL` that's no longer
/// installed makes `env` print why and exit). `None` for a shell the user
/// ended, whose tab closes.
fn exit_message(status: Option<ExitStatus>, ran_for: Duration) -> Option<String> {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.and_then(|status| status.signal())
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let code = status.and_then(|status| status.code());
    // 126 and 127: the program couldn't be run, or wasn't found.
    let failed = signal.is_some() || matches!(code, Some(126 | 127));
    if !failed && ran_for >= STARTUP {
        return None;
    }
    Some(match (code, signal) {
        (_, Some(signal)) => format!("The shell was stopped by signal {signal}"),
        (Some(0) | None, _) => "The shell exited".to_string(),
        (Some(code), _) => format!("The shell exited with code {code}"),
    })
}

/// Whether the shell has a background job that's still on its terminal,
/// such as `npm run dev &`: a child in a process group of its own, as job
/// control gives each job, writing to `terminal`, the file the shell reads
/// from. Neither the short-lived children a prompt hook starts, which stay
/// in the shell's own group, nor helpers kept running in the background
/// that write elsewhere (an async prompt's `gitstatusd`) count. When
/// `terminal` can't be known, any job counts: better to ask once too often
/// than to stop one without asking.
#[cfg(unix)]
fn background_job(shell: i32, terminal: Option<(u64, u64)>) -> bool {
    // SAFETY: getpgid only reads the process table.
    let shell_group = unsafe { libc::getpgid(shell) };
    children(shell).into_iter().any(|child| {
        // SAFETY: as above. A child that's gone, or in another session,
        // isn't the shell's job.
        let group = unsafe { libc::getpgid(child) };
        if group <= 0 || group == shell_group {
            return false;
        }
        match terminal {
            Some(terminal) => [1, 2]
                .iter()
                .any(|&fd| open_file(child, fd) == Some(terminal)),
            None => true,
        }
    })
}

/// The user's shell: `SHELL`, or the system's usual one.
fn user_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/bash"
        }
        .into()
    })
}

fn login_shell() -> Option<tty::Shell> {
    if cfg!(windows) {
        return None;
    }
    let shell = user_shell();
    // `env -u` removes variables that would mislead programs here (see
    // `env.rs`), then replaces itself with the shell, so the shell keeps the
    // process ID the PTY was opened for. A login shell reads the user's
    // profile, so PATH and tools are set up even when Heatblast was opened
    // from the Dock.
    let inherited = std::env::vars_os().filter_map(|(name, _)| name.into_string().ok());
    let mut args = Vec::new();
    for name in env::inherited_to_remove(inherited)
        .into_iter()
        .chain(env::SET_BY_ALACRITTY.iter().map(|name| name.to_string()))
    {
        args.push("-u".to_string());
        args.push(name);
    }
    args.push(shell);
    args.push("-l".into());
    Some(tty::Shell::new("/usr/bin/env".into(), args))
}

fn window_size(layout: &Layout) -> WindowSize {
    WindowSize {
        num_lines: layout.rows.max(1) as u16,
        num_cols: layout.cols.max(1) as u16,
        cell_width: f32::from(layout.cell_width) as u16,
        cell_height: f32::from(layout.line_height) as u16,
    }
}

fn terminal_font() -> Font {
    let mut font = font(theme::mono_font());
    font.fallbacks = Some(FontFallbacks::from_fonts(vec![
        "SF Mono".into(),
        "Menlo".into(),
        "DejaVu Sans Mono".into(),
        "Noto Sans Mono".into(),
        "Consolas".into(),
        "Apple Symbols".into(),
        "Apple Color Emoji".into(),
        "Noto Color Emoji".into(),
        "Segoe UI Emoji".into(),
    ]));
    font
}

/// The face of `font` that bold or italic text is drawn in.
fn styled(font: &Font, bold: bool, italic: bool) -> Font {
    Font {
        weight: if bold {
            FontWeight::BOLD
        } else {
            FontWeight::NORMAL
        },
        style: if italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        },
        ..font.clone()
    }
}

#[derive(Clone, Copy, PartialEq)]
struct TextStyle {
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
}

/// Whether `c` is one of the characters fonts made for terminals put icons
/// at: Unicode leaves them to whoever uses them.
fn is_icon(c: char) -> bool {
    matches!(c, '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{ffffd}')
}

/// A run of cells drawn as one piece of text.
struct Batch {
    row: usize,
    col: usize,
    cols: usize,
    text: String,
    style: TextStyle,
    /// An icon the terminal's font lacks, drawn from the one that has it.
    icon: bool,
}

fn background(term: &Term<EventProxy>) -> Hsla {
    colors::to_hsla(colors::resolve(
        Color::Named(NamedColor::Background),
        term.colors(),
    ))
}

/// Which characters the terminal font draws exactly one cell wide, so they
/// can share a run with their neighbours. Asked once per character and face
/// a frame: Menlo's italics lack many symbols its upright face has.
struct FitsGrid<'a> {
    text_system: &'a gpui::WindowTextSystem,
    font: &'a Font,
    font_size: Pixels,
    cell_width: Pixels,
    known: HashMap<(char, bool, bool), bool>,
}

impl FitsGrid<'_> {
    fn check(&mut self, c: char, bold: bool, italic: bool) -> bool {
        if c.is_ascii() {
            return true;
        }
        // Line and paragraph separators take a cell, but shaped in a run
        // they get no width, whatever the font says.
        if matches!(c, '\u{2028}' | '\u{2029}') {
            return false;
        }
        *self.known.entry((c, bold, italic)).or_insert_with(|| {
            // The font's own glyph, not a fallback's: `advance` fails for a
            // character the font lacks.
            let face = self
                .text_system
                .resolve_font(&styled(self.font, bold, italic));
            self.text_system
                .advance(face, self.font_size, c)
                .is_ok_and(|size| (size.width - self.cell_width).abs() < px(0.01))
        })
    }
}

/// What one frame paints, prepared before painting starts.
struct Frame {
    /// The whole terminal's background: the theme's, or one a program set
    /// (OSC 11), which cells with the default background are compared to.
    background: (Bounds<Pixels>, Hsla),
    backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    /// Box-drawing and block characters, drawn as shapes.
    shapes: Vec<(Bounds<Pixels>, glyphs::Shape, Hsla)>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    cursor: Option<(Bounds<Pixels>, CursorShape, Hsla, bool)>,
    /// Text an input method is composing, drawn over everything else.
    composition: Option<(Bounds<Pixels>, ShapedLine)>,
    line_height: Pixels,
    /// The link under the mouse in this very text, and how far the text is
    /// scrolled back.
    link: Option<(links::Link, usize)>,
}

/// A path as the shell in the terminal would need it typed: POSIX quoting
/// on Unix, PowerShell's on Windows (its default shell there).
fn shell_quote(path: &Path) -> Option<Vec<u8>> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.iter().any(|b| b.is_ascii_control()) {
        return None;
    }
    if cfg!(windows) {
        let text = path.to_str()?;
        return Some(format!("'{}'", text.replace('\'', "''")).into_bytes());
    }
    shlex::bytes::try_quote(bytes)
        .ok()
        .map(|quoted| quoted.into_owned())
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shown again after output arrived off screen.
        if self.find.as_ref().is_some_and(|bar| bar.stale) {
            self.find_after_output(cx);
        }
        let term = self.term.clone();
        let sender = self.sender.clone();
        let layout = self.layout.clone();
        let focused = crate::focus::has_keyboard(&self.focus_handle, window);
        let marked = self.marked.as_ref().map(|marked| marked.text.clone());
        let focus_handle = self.focus_handle.clone();
        let view = cx.entity();
        let drawn = view.clone();
        let refind = view.downgrade();
        let grid = self.layout.clone();
        let shown_link = self.shown_link.clone();
        let found = self.matches_on_screen();
        // An arrow while the program has the mouse, as in other terminals.
        let cursor_style = if mouse::wanted(*self.term.lock().mode()) {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };

        let find_bar = self.find.as_ref().map(|bar| self.render_find_bar(bar, cx));
        div()
            .id("terminal")
            .relative()
            .size_full()
            .bg(self.background())
            .track_focus(&self.focus_handle)
            .key_context("Terminal")
            .cursor(cursor_style)
            .on_key_down(cx.listener(Self::on_key_down))
            // What the Edit menu sends; the keys are handled above.
            .on_action(
                cx.listener(|this, _: &gpui_component::input::Copy, _, cx| this.copy_selection(cx)),
            )
            .on_action(cx.listener(|this, _: &gpui_component::input::Paste, _, cx| this.paste(cx)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Middle, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Right, cx.listener(Self::on_mouse_up))
            .on_scroll(cx.listener(Self::on_scroll))
            // Files dragged from the file tree, or from Finder and the like.
            .drag_over::<DraggedFile>(|style, _, _, _| style.opacity(0.85))
            .on_drop(cx.listener(|this, file: &DraggedFile, window, cx| {
                this.drop_paths(&file.full_paths(), window, cx)
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_paths(paths.paths(), window, cx)
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let mouse = drawn
                            .read(cx)
                            .shows_links(&window.modifiers(), window, cx)
                            .then(|| window.mouse_position());
                        let (frame, resized) = prepare_frame(
                            bounds, &term, &sender, &layout, focused, marked, &found, mouse, window,
                        );
                        // Reflow moved the text, so the matches are found
                        // again where it is now.
                        if resized {
                            cx.defer(move |cx| {
                                let _ = refind.update(cx, |view, cx| {
                                    view.find_after_reflow(cx);
                                });
                            });
                        }
                        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                        (frame, hitbox)
                    },
                    move |bounds, (mut frame, hitbox), window, cx| {
                        // Found anew each frame, as output and scrolling move
                        // the text under a mouse that's still. `is_hovered`
                        // would say no after typing, until the mouse moves.
                        let link = frame
                            .link
                            .take()
                            .filter(|_| hitbox.should_handle_scroll(window));
                        if link.is_some() {
                            window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
                        }
                        shown_link.replace(link.as_ref().map(|(link, _)| link.clone()));
                        // A selection's drag is followed wherever the mouse
                        // goes, over other views or out of the window, which
                        // the terminal's own handlers don't hear about.
                        let dragged = view.downgrade();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                            if phase == DispatchPhase::Capture {
                                let over = hitbox.should_handle_scroll(window);
                                let _ = dragged.update(cx, |view, cx| {
                                    view.on_drag(event, cx);
                                    view.link_moved(over, event, window, cx);
                                });
                            }
                        });
                        // Typed text and input methods reach the terminal
                        // through this, while it has focus.
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, view),
                            cx,
                        );
                        paint_frame(frame, window, cx);
                        if let Some((link, scrolled)) = link {
                            let mask = ContentMask { bounds };
                            window.with_content_mask(Some(mask), |window| {
                                paint_link(&link, scrolled, grid.get(), window, cx)
                            });
                        }
                    },
                )
                .size_full(),
            )
            .children(find_bar)
    }
}

/// Fits the grid to the space available, resizing the terminal if needed,
/// then turns its cells into backgrounds and shaped text. Also says if it
/// resized: `found` was then read before, so it isn't drawn. `mouse` is where
/// to look for a link, if one there is to be drawn.
#[allow(clippy::too_many_arguments)]
fn prepare_frame(
    bounds: Bounds<Pixels>,
    term: &FairMutex<Term<EventProxy>>,
    sender: &EventLoopSender,
    layout_cell: &Cell<Layout>,
    focused: bool,
    marked: Option<String>,
    found: &[(find::Match, bool)],
    mouse: Option<Point<Pixels>>,
    window: &mut Window,
) -> (Frame, bool) {
    let font = terminal_font();
    let font_size = px(FONT_SIZE);
    let text_system = window.text_system().clone();
    let font_id = text_system.resolve_font(&font);
    let cell_width = text_system
        .advance(font_id, font_size, 'm')
        .map(|size| size.width)
        .unwrap_or(px(8.));
    let line_height = (font_size * LINE_HEIGHT).round();
    let origin = bounds.origin + point(px(PADDING), px(PADDING / 2.));
    let fits_cols = ((bounds.size.width - px(PADDING * 2.)) / cell_width).floor() as usize;
    let fits_rows = ((bounds.size.height - px(PADDING)) / line_height).floor() as usize;

    let mut term = term.lock();
    // A canvas squeezed to almost nothing, for a moment in a layout, would
    // reflow the text to a few columns, and alacritty drops for good the
    // scrollback that no longer fits. The grid keeps its size instead, and
    // what doesn't fit is clipped. Each way on its own: in a narrow canvas
    // the rows still follow its height, or the prompt could be below it.
    let cols = if fits_cols >= MIN_COLS {
        fits_cols
    } else {
        term.columns()
    };
    let rows = if fits_rows >= MIN_ROWS {
        fits_rows
    } else {
        term.screen_lines()
    };
    let layout = Layout {
        origin,
        cell_width,
        line_height,
        cols,
        rows,
    };
    let previous = layout_cell.replace(layout);
    let resized = previous.cols != cols || previous.rows != rows;
    if resized {
        term.resize(GridSize { cols, rows });
        let _ = sender.send(Msg::Resize(window_size(&layout)));
    }
    let found = if resized { &[][..] } else { found };
    let link = mouse
        .and_then(|mouse| link_under(&term, layout, mouse))
        .map(|link| (link, term.grid().display_offset()));

    let background = background(&term);
    let content = term.renderable_content();
    let palette = content.colors;
    let default_bg = colors::resolve(Color::Named(NamedColor::Background), palette);
    let mut cursor_color = colors::resolve(Color::Named(NamedColor::Cursor), palette);
    if colors::may_clash(true, palette)
        && colors::is_themes(Color::Named(NamedColor::Cursor), palette)
    {
        cursor_color = colors::readable(cursor_color, default_bg);
    }
    let cursor_color = colors::to_hsla(cursor_color);
    // Not the cursor's, which a program can hide.
    let composed_color = colors::to_hsla(colors::readable(
        colors::resolve(Color::Named(NamedColor::Foreground), palette),
        default_bg,
    ));
    let selection = content.selection;
    let cursor = content.cursor;
    let cursor_at = term::point_to_viewport(content.display_offset, cursor.point);
    // While text is being composed it takes the cursor's place.
    let composing = marked.is_some();
    let block_cursor =
        (focused && !composing && cursor.shape == CursorShape::Block).then_some(cursor.point);

    let cell_bounds = |row: usize, col: usize, cols: usize| {
        Bounds::new(
            point(
                origin.x + cell_width * col as f32,
                origin.y + line_height * row as f32,
            ),
            size(cell_width * cols as f32, line_height),
        )
    };
    // Backgrounds and shapes fill whole cells, so their edges go on device
    // pixels; otherwise two neighbouring cells could leave a faint seam.
    let scale_factor = window.scale_factor();
    let snapped = |row: usize, col: usize, cols: usize| {
        glyphs::snapped_cell(
            origin,
            size(cell_width, line_height),
            row,
            col,
            cols,
            scale_factor,
        )
    };

    let mut fits = FitsGrid {
        text_system: &text_system,
        font: &font,
        font_size,
        cell_width,
        known: HashMap::new(),
    };
    let mut backgrounds: Vec<(usize, usize, usize, Hsla)> = Vec::new();
    let mut shapes = Vec::new();
    let mut batches: Vec<Batch> = Vec::new();
    let mut open: Option<Batch> = None;
    let mut next_match = 0;
    // The last pair checked, as neighbouring cells mostly share theirs.
    let mut last_readable = None;

    // Most rows end in unused cells. Skip them before resolving colours or
    // growing a text run. A blank can still carry a highlight or the cursor.
    let visible = (0..rows).flat_map(|row| {
        let line = Line(row as i32 - content.display_offset as i32);
        let cells = &term.grid()[line][..];
        let len = if selection.is_some_and(|s| s.start.line <= line && line <= s.end.line)
            || !found.is_empty()
            || block_cursor.is_some_and(|p| p.line == line)
        {
            cells.len()
        } else {
            cells
                .iter()
                .rposition(|cell| !cell.is_empty())
                .map_or(0, |i| i + 1)
        };
        cells[..len]
            .iter()
            .enumerate()
            .map(move |(col, cell)| (row, GridPoint::new(line, Column(col)), cell))
    });
    for (row, point, cell) in visible {
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let col = point.column.0;
        let width = if cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        };

        let mut fg = colors::resolve(cell.fg, palette);
        let mut bg = colors::resolve(cell.bg, palette);
        if cell.flags.contains(Flags::DIM) {
            fg = colors::dim(fg);
        }
        if cell.flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        let mut themes = colors::is_themes(cell.fg, palette) || colors::is_themes(cell.bg, palette);
        let mut plain = bg == default_bg;
        if let Some(current) = match_at(found, &mut next_match, point) {
            bg = colors::rgb(if current {
                theme::palette().terminal_find_current
            } else {
                theme::palette().find_match
            });
            (themes, plain) = (true, false);
        }
        // Either half of a wide character selects it, as it does in the text
        // that's copied.
        let next = GridPoint::new(point.line, point.column + 1);
        if selection
            .is_some_and(|range| range.contains(point) || (width == 2 && range.contains(next)))
        {
            bg = colors::rgb(theme::palette().terminal_selection);
            (themes, plain) = (true, false);
        }
        // Blocks and icons are pictures, whose colours can be close on
        // purpose, as where one part of a prompt meets the next. Not in
        // the colour of plain text, though.
        let drawn_in = if cell.flags.contains(Flags::INVERSE) {
            cell.bg
        } else {
            cell.fg
        };
        let picture = || {
            drawn_in != Color::Named(NamedColor::Foreground)
                && (is_icon(cell.c) || glyphs::shape(cell.c).is_some())
        };
        if themes
            && colors::may_clash(plain, palette)
            && !colors::hides(cell.fg, cell.bg)
            && !picture()
        {
            fg = match last_readable {
                Some((text, on, shown)) if (text, on) == (fg, bg) => shown,
                _ => {
                    let shown = colors::readable(fg, bg);
                    last_readable = Some((fg, bg, shown));
                    shown
                }
            };
        }
        let mut bg = (!plain).then(|| colors::to_hsla(bg));
        let mut fg = colors::to_hsla(fg);
        if block_cursor == Some(point) {
            bg = Some(cursor_color);
            fg = background;
        }

        if let Some(color) = bg {
            match backgrounds.last_mut() {
                Some((r, c, n, last)) if *r == row && *c + *n == col && *last == color => {
                    *n += width
                }
                _ => backgrounds.push((row, col, width, color)),
            }
        }

        let style = TextStyle {
            color: fg,
            bold: cell.flags.contains(Flags::BOLD),
            italic: cell.flags.contains(Flags::ITALIC),
            underline: cell.flags.intersects(Flags::ALL_UNDERLINES),
            strikethrough: cell.flags.contains(Flags::STRIKEOUT),
        };
        // A tab is kept in the first of the cells it skips, so that it can be
        // copied, but it's drawn as a blank: shaped with the text around it,
        // it would move what follows to the shaper's own tab stops, away
        // from the cells the mouse selects.
        let c = if cell.flags.contains(Flags::HIDDEN) || cell.c.is_control() {
            ' '
        } else {
            cell.c
        };
        let decorated = style.underline || style.strikethrough;
        // A hyperlink or underline colour also gives a cell extra storage,
        // even when there are no combining marks to shape separately.
        let zerowidth = cell.zerowidth().unwrap_or_default();

        if let Some(shape) = glyphs::shape(c) {
            batches.extend(open.take());
            shapes.push((snapped(row, col, width), shape, fg));
            continue;
        }

        // Cells join runs, which is cheaper to shape: ASCII, and any other
        // character the terminal font has at the grid's width. Anything else
        // is drawn alone at its own cell, because a fallback font may not
        // match the grid's width and would push later characters out of line.
        if width == 1 && zerowidth.is_empty() && fits.check(c, style.bold, style.italic) {
            if let Some(batch) = open.as_mut()
                && batch.row == row
                && batch.col + batch.cols == col
                && batch.style == style
            {
                batch.text.push(c);
                batch.cols += 1;
                continue;
            }
            batches.extend(open.take());
            if c != ' ' || decorated {
                open = Some(Batch {
                    row,
                    col,
                    cols: 1,
                    text: c.to_string(),
                    style,
                    icon: false,
                });
            }
        } else {
            batches.extend(open.take());
            let mut text = c.to_string();
            text.extend(zerowidth);
            batches.push(Batch {
                row,
                col,
                cols: width,
                text,
                style,
                icon: is_icon(c),
            });
        }
    }
    batches.extend(open);

    // Composed text covers the cells from the cursor on.
    let composition = marked
        .zip(cursor_at)
        .filter(|(_, at)| at.line < rows)
        .map(|(text, at)| {
            let col = at.column.0.min(cols - 1);
            let width = text.width().clamp(1, cols - col);
            (snapped(at.line, col, width), text)
        });

    let cursor = match cursor.shape {
        CursorShape::Hidden => None,
        _ if block_cursor.is_some() || composing => None,
        shape => cursor_at
            .filter(|at| at.line < rows && at.column.0 < cols)
            .map(|at| {
                (
                    cell_bounds(at.line, at.column.0, 1),
                    shape,
                    cursor_color,
                    focused,
                )
            }),
    };
    drop(term);

    let lines = batches
        .into_iter()
        .filter_map(|batch| {
            let text = batch.text.trim_end();
            if text.is_empty() && !batch.style.underline && !batch.style.strikethrough {
                return None;
            }
            let text = if batch.style.underline || batch.style.strikethrough {
                batch.text.as_str()
            } else {
                text
            };
            let family = if batch.icon {
                theme::TERMINAL_ICON_FONT.into()
            } else {
                font.family.clone()
            };
            let run = TextRun {
                len: text.len(),
                font: Font {
                    family,
                    ..styled(&font, batch.style.bold, batch.style.italic)
                },
                color: batch.style.color,
                background_color: None,
                underline: batch.style.underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(batch.style.color),
                    wavy: false,
                }),
                strikethrough: batch.style.strikethrough.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(batch.style.color),
                }),
            };
            let shaped = text_system.shape_line(text.into(), font_size, &[run], None);
            Some((cell_bounds(batch.row, batch.col, 1).origin, shaped))
        })
        .collect();

    let composition = composition.map(|(bounds, text)| {
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color: composed_color,
            background_color: None,
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(composed_color),
                wavy: false,
            }),
            strikethrough: None,
        };
        let line = text_system.shape_line(text.into(), font_size, &[run], None);
        (bounds, line)
    });

    let frame = Frame {
        composition,
        background: (bounds, background),
        backgrounds: backgrounds
            .into_iter()
            .map(|(row, col, n, color)| (snapped(row, col, n), color))
            .collect(),
        shapes,
        lines,
        cursor,
        line_height,
        link,
    };
    (frame, resized)
}

/// Whether `point` is in one of `found`'s matches, and if so whether that's
/// the current one. Matches don't overlap and are in order, as the cells of
/// a frame are, so `next`, the first match that may still be ahead, only
/// moves forward: a frame costs one pass over its cells and its matches.
fn match_at(found: &[(find::Match, bool)], next: &mut usize, point: GridPoint) -> Option<bool> {
    while let Some((found, _)) = found.get(*next)
        && *found.end() < point
    {
        *next += 1;
    }
    found
        .get(*next)
        .filter(|(found, _)| found.contains(&point))
        .map(|(_, current)| *current)
}

fn paint_frame(frame: Frame, window: &mut Window, cx: &mut App) {
    // A grid kept larger than its canvas (see `MIN_COLS`) is cut off at it.
    let mask = ContentMask {
        bounds: frame.background.0,
    };
    window.with_content_mask(Some(mask), |window| paint_frame_contents(frame, window, cx));
}

fn paint_frame_contents(frame: Frame, window: &mut Window, cx: &mut App) {
    let (bounds, background) = frame.background;
    window.paint_quad(fill(bounds, background));
    for (bounds, color) in frame.backgrounds {
        window.paint_quad(fill(bounds, color));
    }
    let scale_factor = window.scale_factor();
    for (bounds, shape, color) in frame.shapes {
        for piece in glyphs::layout(shape, bounds, scale_factor) {
            match piece {
                glyphs::Piece::Rect { bounds, alpha } => {
                    window.paint_quad(fill(bounds, color.opacity(alpha)))
                }
                glyphs::Piece::Curve {
                    start,
                    corner,
                    end,
                    width,
                } => {
                    // Straight in from each edge, then a quarter turn whose
                    // radius is the shorter of the two arms.
                    let radius = (start - corner).magnitude().min((end - corner).magnitude());
                    let toward = |from: Point<Pixels>| {
                        let d = from - corner;
                        let length = d.magnitude().max(f64::EPSILON);
                        corner + d * (radius / length) as f32
                    };
                    let mut path = gpui::PathBuilder::stroke(width);
                    path.move_to(start);
                    path.line_to(toward(start));
                    path.curve_to(toward(end), corner);
                    path.line_to(end);
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
        }
    }
    for (origin, line) in frame.lines {
        let _ = line.paint(origin, frame.line_height, TextAlign::Left, None, window, cx);
    }
    if let Some((bounds, shape, color, focused)) = frame.cursor {
        let quad = match shape {
            CursorShape::Beam if focused => fill(
                Bounds::new(bounds.origin, size(px(2.), bounds.size.height)),
                color,
            ),
            CursorShape::Underline if focused => fill(
                Bounds::new(
                    point(
                        bounds.origin.x,
                        bounds.origin.y + bounds.size.height - px(2.),
                    ),
                    size(bounds.size.width, px(2.)),
                ),
                color,
            ),
            _ => outline(bounds, color, gpui::BorderStyle::Solid),
        };
        window.paint_quad(quad);
    }
    if let Some((bounds, line)) = frame.composition {
        let width = bounds.size.width.max(line.width);
        window.paint_quad(fill(
            Bounds::new(bounds.origin, size(width, bounds.size.height)),
            background,
        ));
        let _ = line.paint(
            bounds.origin,
            frame.line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
}

/// Underlines a link a click would open. One whose text isn't its address
/// also gets the address, in a box under it, or above on the last row.
fn paint_link(
    link: &links::Link,
    scrolled: usize,
    layout: Layout,
    window: &mut Window,
    cx: &mut App,
) {
    let row_of = |line: alacritty_terminal::index::Line| {
        let row = line.0 + scrolled as i32;
        (0..layout.rows as i32)
            .contains(&row)
            .then_some(row as usize)
    };
    for (line, cols) in &link.spans {
        let Some(row) = row_of(*line) else {
            continue;
        };
        let mut under = layout.cells(row, cols.clone());
        under.origin.y += under.size.height - px(2.);
        under.size.height = px(1.);
        window.paint_quad(fill(under, theme::accent()));
    }
    let (Some((first, cols)), Some((last, _))) = (link.spans.first(), link.spans.last()) else {
        return;
    };
    if !link.hides || layout.cols < 3 {
        return;
    }
    let row = match row_of(*last) {
        Some(row) if row + 1 < layout.rows => row + 1,
        _ => row_of(*first).unwrap_or(0).saturating_sub(1),
    };
    // A cell of space each side.
    let text = links::shorten(&link.url, layout.cols - 2);
    let width = text.chars().count() + 2;
    let col = cols.start.min(layout.cols.saturating_sub(width));
    let bounds = layout.cells(row, col..col + width);
    window.paint_quad(
        fill(bounds, theme::panel_bg())
            .border_widths(px(1.))
            .border_color(theme::border()),
    );
    let run = TextRun {
        len: text.len(),
        font: terminal_font(),
        color: theme::text(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(text.into(), px(FONT_SIZE), &[run], None);
    let origin = bounds.origin + point(layout.cell_width, px(0.));
    let _ = line.paint(
        origin,
        layout.line_height,
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

#[cfg(all(test, target_os = "macos"))]
mod programs_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};

    /// A window holding one focused terminal, running a shell in a temporary
    /// folder.
    async fn open(cx: &mut TestAppContext) -> (Entity<TerminalView>, VisualTestContext) {
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.keep();
        let window = cx
            .update(|cx| {
                cx.open_window(Default::default(), move |window, cx| {
                    let view =
                        cx.new(|cx| TerminalView::new(spawn(&path, None).unwrap(), window, cx));
                    window.focus(&view.read(cx).focus_handle.clone(), cx);
                    view
                })
            })
            .await
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let view = window.root(&mut cx).unwrap();
        (view, cx)
    }

    #[gpui::test]
    async fn background_snapshots_share_the_same_buffer_until_output_changes(
        cx: &mut TestAppContext,
    ) {
        let (view, mut cx) = open(cx).await;
        view.update(&mut cx, |view, _| {
            view.type_text("echo snapshot-$((21+21))\r")
        });
        wait_for_screen(&view, &mut cx, "echo", |s| {
            s.lines().any(|line| line == "snapshot-42")
        });
        let start = Instant::now();
        let first = loop {
            view.update(&mut cx, |v, cx| v.copy_lines(cx));
            cx.run_until_parked();
            let lines = view.update(&mut cx, |v, _| v.saved_lines(false));
            if lines.contains("snapshot-42") {
                break lines;
            }
            assert!(start.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        };
        let second = view.update(&mut cx, |v, _| v.saved_lines(false));
        assert!(Arc::ptr_eq(&first, &second));
    }

    fn wait_for_screen(
        view: &Entity<TerminalView>,
        cx: &mut VisualTestContext,
        what: &str,
        done: impl Fn(&str) -> bool,
    ) -> String {
        let started = Instant::now();
        loop {
            cx.run_until_parked();
            let screen = view.read_with(cx, |view, _| view.screen_text());
            if done(&screen) {
                return screen;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "timed out waiting for {what}:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn lines_equal(screen: &str, text: &str) -> usize {
        screen.lines().filter(|line| *line == text).count()
    }

    #[gpui::test]
    async fn runs_a_shell_and_shows_its_output(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        view.update(&mut cx, |view, _| view.type_text("echo hello-$((40+2))\r"));
        wait_for_screen(&view, &mut cx, "the output", |s| s.contains("hello-42"));
    }

    #[gpui::test]
    async fn a_cleared_title_gives_the_terminal_its_name_back(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        let title = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.title());
        // What an agent does: name the tab while it runs...
        view.update(&mut cx, |view, _| {
            view.type_text("printf '\\e]0;Claude Code\\a'; echo named-$((1+1))\r")
        });
        wait_for_screen(&view, &mut cx, "the title", |s| s.contains("named-2"));
        // The title comes as an event of its own, which can follow the text.
        wait_for_title(&mut cx, &title, Some("Claude Code"));
        // ...and blank it on the way out.
        view.update(&mut cx, |view, _| {
            view.type_text("printf '\\e]0; \\a'; echo cleared-$((1+1))\r")
        });
        wait_for_screen(&view, &mut cx, "the blank", |s| s.contains("cleared-2"));
        wait_for_title(&mut cx, &title, None);
    }

    fn wait_for_title(
        cx: &mut VisualTestContext,
        title: &dyn Fn(&mut VisualTestContext) -> Option<SharedString>,
        want: Option<&str>,
    ) {
        let started = Instant::now();
        loop {
            cx.run_until_parked();
            let now = title(cx);
            if now.as_deref() == want {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "title {now:?}, not {want:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[gpui::test]
    async fn typed_keys_arrive_once(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        // Letters go through the input handler, Enter and Ctrl-C through the
        // key handler. Neither path may send a key the other already sent.
        cx.simulate_keystrokes("e c h o space a b c enter");
        wait_for_screen(&view, &mut cx, "echo abc", |s| lines_equal(s, "abc") == 1);
        // Ctrl-C can reach the shell before it hands the PTY to sleep.
        // Wait for both handoffs so each key goes to the intended program.
        let wait_for_job = |cx: &mut VisualTestContext, running: bool| {
            if !cfg!(unix) {
                return;
            }
            let started = Instant::now();
            while view.read_with(cx, |v, _| v.has_running_process()) != running {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "expected job running: {running}"
                );
                std::thread::sleep(Duration::from_millis(10));
                cx.run_until_parked();
            }
        };
        cx.simulate_keystrokes("s l e e p space 3 0 enter");
        wait_for_job(&mut cx, true);
        cx.simulate_keystrokes("ctrl-c");
        wait_for_job(&mut cx, false);
        cx.simulate_keystrokes("e c h o space d o n e enter");
        let screen = wait_for_screen(&view, &mut cx, "Ctrl-C", |s| lines_equal(s, "done") == 1);
        assert!(!screen.contains("aabbcc"), "{screen}");

        // A held key repeats rather than waiting for macOS's accent menu.
        // Elsewhere the platform types repeats like any other key.
        if cfg!(target_os = "macos") {
            cx.simulate_keystrokes("e c h o space");
            for _ in 0..3 {
                cx.simulate_event(KeyDownEvent {
                    keystroke: Keystroke::parse("x").unwrap().with_simulated_ime(),
                    is_held: true,
                    prefer_character_input: false,
                });
            }
            cx.simulate_keystrokes("enter");
            wait_for_screen(&view, &mut cx, "the held key", |s| {
                lines_equal(s, "xxx") == 1
            });
        }
    }

    #[gpui::test]
    async fn composed_text_is_shown_but_only_sent_when_committed(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        cx.simulate_keystrokes("e c h o space");
        wait_for_screen(&view, &mut cx, "echo", |s| s.contains("echo"));

        // Japanese input: the reading is composed, then the word committed.
        view.update_in(&mut cx, |view, window, cx| {
            view.replace_and_mark_text_in_range(None, "にほん", Some(3..3), window, cx);
            assert_eq!(view.marked_text_range(window, cx), Some(0..3));
            assert_eq!(
                view.text_for_range(1..3, &mut None, window, cx).as_deref(),
                Some("ほん")
            );

            // The candidate window goes at the cursor, after the text before
            // the range: two cells per character here.
            let layout = view.layout.get();
            let cursor = view
                .bounds_for_range(0..0, Bounds::default(), window, cx)
                .unwrap();
            let after_one = view
                .bounds_for_range(1..1, Bounds::default(), window, cx)
                .unwrap();
            let moved = f32::from(after_one.origin.x - cursor.origin.x);
            assert!(
                (moved - f32::from(layout.cell_width) * 2.).abs() < 0.01,
                "{moved}"
            );
            assert_eq!(cursor.size.height, layout.line_height);
        });
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(200));
        let screen = view.read_with(&cx, |view, _| view.screen_text());
        assert!(
            !screen.contains("にほん"),
            "composed text was sent:\n{screen}"
        );

        view.update_in(&mut cx, |view, window, cx| {
            view.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(view.marked_text_range(window, cx), None);
            // An accent dead key, then its letter.
            view.replace_and_mark_text_in_range(None, "´", None, window, cx);
            view.replace_text_in_range(Some(0..1), "é", window, cx);
        });
        cx.simulate_keystrokes("enter");
        wait_for_screen(&view, &mut cx, "the committed text", |s| {
            lines_equal(s, "日本é") == 1
        });
    }

    /// A program that asked hears of each change of theme, and gets the new
    /// background when it asks for that. The shell after it hears nothing.
    #[cfg(unix)]
    #[gpui::test]
    async fn programs_that_ask_are_told_the_theme_changed(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        let change = |cx: &mut VisualTestContext, theme| {
            view.update(cx, |view, _| {
                theme::set(theme, Default::default());
                view.theme_changed();
            })
        };
        // Nobody asked yet, so nothing is typed at the prompt.
        change(&mut cx, theme::Theme::HeatblastLight);
        view.update(&mut cx, |view, _| {
            view.type_text("clear; sh -c \"printf '\\033[?2031h\\033[?2031\\044preadyx'; cat\"\r")
        });
        wait_for_screen(&view, &mut cx, "the mode's state", |s| {
            s.contains("^[[?2031;1$y")
        });
        change(&mut cx, theme::Theme::HeatblastDark);
        wait_for_screen(&view, &mut cx, "dark", |s| s.contains("^[[?997;1n"));
        change(&mut cx, theme::Theme::CatppuccinLatte);
        wait_for_screen(&view, &mut cx, "light", |s| s.contains("^[[?997;2n"));

        // Killed, so it never turned the mode off.
        view.update(&mut cx, |view, _| view.type_text("\x03"));
        view.update(&mut cx, |view, _| view.type_text("clear; echo ne''xt\r"));
        wait_for_screen(&view, &mut cx, "the shell", |s| {
            s.contains("next") && !s.contains("997")
        });
        change(&mut cx, theme::Theme::HeatblastDark);
        view.update(&mut cx, |view, _| view.type_text("echo do''ne\r"));
        wait_for_screen(&view, &mut cx, "no report", |s| {
            s.contains("done") && !s.contains("997")
        });
    }

    #[gpui::test]
    async fn programs_that_ask_get_the_mouse_and_focus(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        cx.update(|window, _| window.activate_window());
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        // Drags and SGR encoding, plus focus reports. `cat` lets the
        // terminal's echo show what arrived, ESC as `^[`.
        view.update(&mut cx, |view, _| {
            view.type_text("clear; printf '\\e[?1002h\\e[?1006h\\e[?1004h'; cat\r")
        });
        let term = view.read_with(&cx, |view, _| view.term.clone());
        let started = Instant::now();
        while !term.lock().mode().contains(TermMode::SGR_MOUSE) {
            assert!(started.elapsed() < Duration::from_secs(10), "no mouse mode");
            std::thread::sleep(Duration::from_millis(25));
            cx.run_until_parked();
        }
        let layout = view.read_with(&cx, |view, _| view.layout.get());
        let cell = |col: f32, row: f32| {
            point(
                layout.origin.x + layout.cell_width * col,
                layout.origin.y + layout.line_height * row,
            )
        };
        let none = Modifiers::default();
        cx.simulate_mouse_down(cell(2.5, 5.5), MouseButton::Left, none);
        cx.simulate_mouse_move(cell(3.5, 5.5), MouseButton::Left, none);
        cx.simulate_mouse_up(cell(3.5, 5.5), MouseButton::Left, none);
        // Movement without a button isn't wanted in drag mode.
        cx.simulate_mouse_move(cell(9.5, 9.5), None, none);
        cx.simulate_event(ScrollEvent {
            position: cell(1.5, 1.5),
            delta: gpui::ScrollDelta::Lines(point(0., 1.)),
            ..Default::default()
        });
        wait_for_screen(&view, &mut cx, "the reports", |s| {
            s.contains("^[[<0;3;6M^[[<32;4;6M^[[<0;4;6m^[[<64;2;2M")
        });

        // Two buttons at once: each release is the button lifted.
        cx.simulate_mouse_down(cell(1.5, 2.5), MouseButton::Left, none);
        cx.simulate_mouse_down(cell(1.5, 2.5), MouseButton::Right, none);
        cx.simulate_mouse_up(cell(1.5, 2.5), MouseButton::Left, none);
        cx.simulate_mouse_up(cell(1.5, 2.5), MouseButton::Right, none);
        wait_for_screen(&view, &mut cx, "both releases", |s| {
            s.contains("^[[<0;2;3M^[[<2;2;3M^[[<0;2;3m^[[<2;2;3m")
        });

        // With Shift the mouse selects, and the program hears nothing.
        let shift = Modifiers::shift();
        cx.simulate_mouse_down(cell(0., 0.5), MouseButton::Left, shift);
        cx.simulate_mouse_move(cell(6., 0.5), MouseButton::Left, shift);
        cx.simulate_mouse_up(cell(6., 0.5), MouseButton::Left, shift);
        let selected = term.lock().selection_to_string();
        assert!(selected.is_some_and(|text| !text.is_empty()));

        cx.deactivate_window();
        let screen = wait_for_screen(&view, &mut cx, "the focus report", |s| s.contains("^[[O"));
        assert_eq!(screen.matches("^[[<").count(), 8, "{screen}");
    }

    /// Cmd-click (Ctrl-click elsewhere) opens the link under the mouse,
    /// which shows as one while the key is held. Without it, or on other
    /// text, a click does what it did.
    #[gpui::test]
    async fn a_click_with_the_key_held_opens_a_link(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        cx.update(|window, _| window.activate_window());
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        view.update(&mut cx, |view, _| {
            view.type_text("clear; echo; echo 'on http://localhost:3000/a or'\\ not\r")
        });
        wait_for_screen(&view, &mut cx, "the link", |s| {
            s.lines()
                .any(|line| line == "on http://localhost:3000/a or not")
        });
        let held = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let none = Modifiers::none();
        let link = view.read_with(&cx, |view, _| view.place_of("calhost"));
        let beside = view.read_with(&cx, |view, _| view.place_of("or not"));
        let shown = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            view.read_with(cx, |view, _| view.shown_link())
        };
        let url = Some("http://localhost:3000/a".to_string());

        // The key alone shows it, with the mouse still and after typing.
        cx.simulate_mouse_move(link, None, none);
        assert_eq!(shown(&mut cx), None);
        cx.simulate_keystrokes("x");
        let press = |modifiers, cx: &mut VisualTestContext| {
            cx.simulate_modifiers_change(modifiers);
            view.update_in(cx, |view, window, cx| {
                view.modifiers_changed(&modifiers, window, cx)
            });
        };
        press(held, &mut cx);
        assert_eq!(shown(&mut cx), url);
        press(none, &mut cx);
        assert_eq!(shown(&mut cx), None);
        // So does moving onto it, and off it.
        cx.simulate_mouse_move(link, None, held);
        assert_eq!(shown(&mut cx), url);
        cx.simulate_mouse_move(beside, None, held);
        assert_eq!(shown(&mut cx), None);
        cx.simulate_mouse_move(point(px(-5.), px(-5.)), None, held);
        assert_eq!(shown(&mut cx), None);

        // Only with the key, on the link, pressed and let go.
        cx.simulate_click(link, none);
        cx.simulate_click(beside, held);
        cx.simulate_mouse_move(link, None, held);
        cx.run_until_parked();
        cx.simulate_mouse_down(link, MouseButton::Left, held);
        assert_eq!(cx.opened_url(), None);
        cx.simulate_mouse_up(link, MouseButton::Left, held);
        assert_eq!(cx.opened_url(), url);
        cx.update(|_, cx| cx.open_url("about:blank"));

        // Dragged, it selects instead.
        let term = view.read_with(&cx, |view, _| view.term.clone());
        assert_eq!(term.lock().selection_to_string(), None);
        cx.simulate_mouse_down(link, MouseButton::Left, held);
        cx.simulate_mouse_move(link + point(px(3.), px(0.)), MouseButton::Left, held);
        assert_eq!(term.lock().selection_to_string(), None);
        cx.simulate_mouse_move(beside, MouseButton::Left, held);
        cx.simulate_mouse_up(beside, MouseButton::Left, held);
        let selected = term.lock().selection_to_string().unwrap();
        assert!(selected.contains("host:3000/a"), "{selected:?}");
        assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));
    }

    /// What opens is what was on screen when the button went down, even if
    /// the program has just put another link there.
    #[gpui::test]
    async fn a_click_opens_only_the_link_it_showed(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        cx.update(|window, _| window.activate_window());
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        view.update(&mut cx, |view, _| {
            view.type_text("clear; echo re''ady; sleep 30\r")
        });
        wait_for_screen(&view, &mut cx, "sleep", |s| lines_equal(s, "ready") == 1);
        let term = view.read_with(&cx, |view, _| view.term.clone());
        // Without a frame: the screen has changed, what's drawn hasn't.
        let put = |text: &str| {
            let mut parser: Processor = Processor::new();
            parser.advance(&mut *term.lock(), format!("\x1b[2J\x1b[H{text}").as_bytes());
        };
        let marked = |url: &str| format!("\x1b]8;;{url}\x1b\\the link\x1b]8;;\x1b\\");
        let draw = |cx: &mut VisualTestContext| {
            view.update(cx, |_, cx| cx.notify());
            cx.run_until_parked();
        };
        let held = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let none = Modifiers::none();
        put(&marked("https://a.dev"));
        draw(&mut cx);
        let link = view.read_with(&cx, |view, _| view.place_of("link"));

        cx.simulate_mouse_move(link, None, held);
        cx.run_until_parked();
        put(&marked("https://b.dev"));
        cx.simulate_click(link, held);
        assert_eq!(cx.opened_url(), None);
        // Seen, it opens.
        draw(&mut cx);
        cx.simulate_click(link, held);
        assert_eq!(cx.opened_url().as_deref(), Some("https://b.dev"));

        // The key pressed just before the button, with no frame between, and
        // let go just before it: the link shows while the button is down.
        for url in ["https://c.dev", "https://d.dev"] {
            cx.simulate_mouse_move(link, None, none);
            put(&marked(url));
            draw(&mut cx);
            cx.update(|window, cx| {
                let modifiers = gpui::ModifiersChangedEvent {
                    modifiers: held,
                    capslock: Default::default(),
                };
                let press = MouseDownEvent {
                    button: MouseButton::Left,
                    position: link,
                    modifiers: held,
                    click_count: 1,
                    first_mouse: false,
                };
                window.dispatch_event(gpui::PlatformInput::ModifiersChanged(modifiers), cx);
                window.dispatch_event(gpui::PlatformInput::MouseDown(press), cx);
            });
            cx.run_until_parked();
            cx.simulate_modifiers_change(none);
            cx.run_until_parked();
            cx.simulate_mouse_up(link, MouseButton::Left, none);
            assert_eq!(cx.opened_url().as_deref(), Some(url));
        }
        cx.run_until_parked();
        assert_eq!(view.read_with(&cx, |view, _| view.shown_link()), None);
    }

    /// A program that has the mouse hears nothing of a click that opens a
    /// link, and all of any other with the same key. In a window behind,
    /// too, where links don't show until one is pressed.
    #[gpui::test]
    async fn links_open_while_a_program_has_the_mouse(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        wait_for_screen(&view, &mut cx, "the prompt", |s| !s.trim().is_empty());
        view.update(&mut cx, |view, _| {
            view.type_text(
                "clear; printf '\\e[?1002h\\e[?1006h\\e]8;;https://a.dev/7\\e\\\\PR-%d\\e]8;;\\e\\\\ x' 7; cat\r",
            )
        });
        let term = view.read_with(&cx, |view, _| view.term.clone());
        wait_for_screen(&view, &mut cx, "the link", |s| s.contains("PR-7 x"));
        assert!(term.lock().mode().contains(TermMode::SGR_MOUSE));
        let held = cx.update(|_, cx| Modifiers::secondary_key(cx));
        let link = view.read_with(&cx, |view, _| view.place_of("PR-7"));
        cx.simulate_mouse_down(link, MouseButton::Left, held);
        cx.simulate_mouse_move(link + point(px(1.), px(0.)), MouseButton::Left, held);
        cx.simulate_mouse_up(link, MouseButton::Left, held);
        assert_eq!(cx.opened_url().as_deref(), Some("https://a.dev/7"));

        // Dragged along it, it doesn't open, and as the program didn't hear
        // of the press, it hears of none of the rest.
        cx.update(|_, cx| cx.open_url("about:blank"));
        cx.simulate_mouse_down(link, MouseButton::Left, held);
        cx.simulate_mouse_move(link + point(px(9.), px(0.)), MouseButton::Left, held);
        cx.simulate_mouse_up(link + point(px(9.), px(0.)), MouseButton::Left, held);
        assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));
        // Even if only the release is heard to be further on.
        cx.simulate_mouse_down(link, MouseButton::Left, held);
        cx.simulate_mouse_up(link + point(px(9.), px(0.)), MouseButton::Left, held);
        assert_eq!(cx.opened_url().as_deref(), Some("about:blank"));

        // Beside it, the program gets the press and the release.
        let beside = view.read_with(&cx, |view, _| view.place_of(" x"));
        cx.simulate_click(beside, held);
        let screen = wait_for_screen(&view, &mut cx, "the click", |s| s.contains('m'));
        assert_eq!(screen.matches("^[[<").count(), 2, "{screen}");
    }

    #[test]
    fn pasted_text_cannot_end_the_paste() {
        // Removing one end marker used to leave another behind it.
        let payload = b"X\x1b[20\x1b[201~1~\rtouch pwned\r".to_vec();
        let sent = pasted(payload.clone(), true);
        assert_eq!(sent, b"\x1b[200~X[20[201~1~\rtouch pwned\r\x1b[201~");
        assert_eq!(pasted(b"a\x03b".to_vec(), true), b"\x1b[200~ab\x1b[201~");
        // Without bracketed paste the program can't tell a paste from
        // typing anyway.
        assert_eq!(pasted(payload.clone(), false), payload);
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_that_fails_keeps_its_tab() {
        use std::os::unix::process::ExitStatusExt;
        let code = |code: i32| Some(ExitStatus::from_raw(code << 8));
        let long = Duration::from_secs(60);
        let soon = Duration::from_millis(100);
        assert_eq!(
            exit_message(code(127), long).as_deref(),
            Some("The shell exited with code 127")
        );
        assert_eq!(
            exit_message(Some(ExitStatus::from_raw(9)), long).as_deref(),
            Some("The shell was stopped by signal 9")
        );
        assert_eq!(
            exit_message(code(0), soon).as_deref(),
            Some("The shell exited")
        );
        // Ended by the user, even after a command that failed.
        assert_eq!(exit_message(code(0), long), None);
        assert_eq!(exit_message(code(1), long), None);
    }

    #[test]
    fn a_missing_folder_gets_no_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let error = spawn(&dir.path().join("gone"), None).err().unwrap();
        assert!(format!("{error}").contains("no folder"), "{error}");
    }

    /// A history folder that can't be made leaves the shell its usual
    /// history; the terminal still opens.
    #[test]
    fn an_unusable_history_folder_still_opens_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("shell-history");
        std::fs::write(&blocked, "a file, not a folder").unwrap();
        let history = ShellHistory::open(&blocked, None);
        spawn(dir.path(), Some(history)).unwrap().stop();
    }

    #[cfg(unix)]
    #[test]
    fn background_jobs_count_as_running() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::process::CommandExt;
        // This test's process stands in for the shell, and a file for its
        // terminal; other tests' children write elsewhere.
        let dir = tempfile::tempdir().unwrap();
        let tty = dir.path().join("tty");
        let metadata = std::fs::File::create(&tty).unwrap().metadata().unwrap();
        let terminal = Some((metadata.dev(), metadata.ino()));
        let me = std::process::id() as i32;
        let sleep = |own_group: bool, to_terminal: bool| {
            let mut cmd = std::process::Command::new("sleep");
            cmd.arg("30");
            if own_group {
                cmd.process_group(0);
            }
            if to_terminal {
                cmd.stdout(std::fs::OpenOptions::new().append(true).open(&tty).unwrap());
            } else {
                cmd.stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
            cmd.spawn().unwrap()
        };
        // A prompt hook's child, in the shell's group, and a helper kept
        // running that writes elsewhere: neither is a job on the terminal.
        let mut quiet = [sleep(false, true), sleep(true, false)];
        assert!(!background_job(me, terminal));
        // `npm run dev &`: its own group, printing to the terminal.
        let mut job = sleep(true, true);
        assert!(background_job(me, terminal));
        assert_eq!(open_file(job.id() as i32, 1), terminal);
        for child in quiet.iter_mut().chain([&mut job]) {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn dropped_paths_are_quoted_for_the_shell() {
        let quote = |p: &str| shell_quote(Path::new(p)).map(|q| String::from_utf8(q).unwrap());
        assert_eq!(quote("/src/main.rs").as_deref(), Some("/src/main.rs"));
        assert_eq!(quote("/evil\nrm -rf ~"), None);
        // Each name comes back unchanged from an interactive shell, where
        // `!` would expand history inside double quotes.
        let names = [
            "/a b/it's",
            "/$HOME/`x`",
            "/wow!/x",
            "/tab\\here/\"q\"",
            "/日本語/file (1).txt",
        ];
        for name in names {
            let quoted = quote(name).unwrap();
            // Without anyone's startup files, which could print anything.
            for (shell, no_rc) in [("bash", "--norc"), ("zsh", "-f")] {
                let Ok(output) = std::process::Command::new(shell)
                    .args([no_rc, "-i", "-c", &format!("printf %s {quoted}")])
                    .env("HISTFILE", "/dev/null")
                    .output()
                else {
                    continue;
                };
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    name,
                    "{shell}: {quoted}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[gpui::test]
    async fn dropped_files_are_typed_as_paths(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        wait_for_screen(&view, &mut cx, "a prompt", |s| !s.trim().is_empty());
        view.update_in(&mut cx, |view, window, cx| {
            view.type_text("printf '[%s]' ");
            view.drop_paths(&[PathBuf::from("/tmp/a b/it's.txt")], window, cx);
            view.type_text("\r");
        });
        wait_for_screen(&view, &mut cx, "the path", |s| {
            s.contains("[/tmp/a b/it's.txt]")
        });
    }

    /// A window holding one focused terminal running `program`.
    async fn open_shell(
        cx: &mut TestAppContext,
        program: &str,
        args: &[&str],
    ) -> (Entity<TerminalView>, VisualTestContext) {
        cx.executor().allow_parking();
        let path = tempfile::tempdir().unwrap().keep();
        let (program, args) = (
            program.to_string(),
            args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
        );
        let window = cx
            .update(|cx| {
                cx.open_window(Default::default(), move |window, cx| {
                    let args: Vec<&str> = args.iter().map(String::as_str).collect();
                    let spawned = spawn_shell(&path, &program, &args).unwrap();
                    let view = cx.new(|cx| TerminalView::new(spawned, window, cx));
                    window.focus(&view.read(cx).focus_handle.clone(), cx);
                    view
                })
            })
            .await
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let view = window.root(&mut cx).unwrap();
        (view, cx)
    }

    /// Holding focus in a window behind another isn't having the keyboard,
    /// so the cursor goes hollow there.
    #[gpui::test]
    async fn only_the_window_in_front_has_the_keyboard(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        let has = |cx: &mut VisualTestContext| {
            cx.update(|window, app| {
                crate::focus::has_keyboard(&view.read(app).focus_handle, window)
            })
        };
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(has(&mut cx));
        cx.deactivate_window();
        assert!(!has(&mut cx), "another window is in front");
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(has(&mut cx));
    }

    /// A program that takes the whole screen keeps its own history, and
    /// the find bar says so.
    #[gpui::test]
    async fn find_says_when_only_the_screen_can_be_searched(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(
            cx,
            "/bin/sh",
            &[
                "-c",
                "echo ready; read _; printf '\\033[?1049hfull'; sleep 30",
            ],
        )
        .await;
        wait_for_screen(&view, &mut cx, "the program", |s| s.contains("ready"));
        assert_eq!(view.read_with(&cx, |v, _| v.screen_only_note()), None);
        view.update(&mut cx, |view, _| view.type_keys("\r"));
        wait_for_screen(&view, &mut cx, "the whole screen", |s| s.contains("full"));
        assert_eq!(
            view.read_with(&cx, |v, _| v.screen_only_note()),
            Some(find::screen_only_note(None))
        );
    }

    fn command(line: &str) -> Running {
        Running::Command { line: line.into() }
    }

    /// The command is typed at the prompt, not run, and runs on Enter.
    async fn types_back_without_running(view: Entity<TerminalView>, mut cx: VisualTestContext) {
        view.update(&mut cx, |view, _| {
            view.type_back(command("echo typed-$((6*7))"))
        });
        wait_for_screen(&view, &mut cx, "the command at the prompt", |s| {
            s.contains("echo typed-$((6*7))")
        });
        // Given time to run, it doesn't.
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        let screen = view.read_with(&cx, |view, _| view.screen_text());
        assert_eq!(lines_equal(&screen, "typed-42"), 0, "{screen}");
        // Kept to save again, since nothing was typed yet.
        assert_eq!(
            view.update(&mut cx, |view, cx| view.running_to_save(cx)),
            Some(command("echo typed-$((6*7))"))
        );
        view.update(&mut cx, |view, _| view.type_keys("\r"));
        wait_for_screen(&view, &mut cx, "it to run", |s| {
            lines_equal(s, "typed-42") == 1
        });
        assert_eq!(
            view.update(&mut cx, |view, cx| view.running_to_save(cx)),
            None
        );
    }

    #[gpui::test]
    async fn zsh_gets_the_command_typed_back(cx: &mut TestAppContext) {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        let (view, cx) = open_shell(cx, "/bin/zsh", &["-f", "-i"]).await;
        types_back_without_running(view, cx).await;
    }

    /// bash turns bracketed paste on from 5.1. macOS's own is 3.2, which
    /// never does, so a newer one is looked for.
    #[gpui::test]
    async fn bash_gets_the_command_typed_back(cx: &mut TestAppContext) {
        let bash = [
            "/opt/homebrew/bin/bash",
            "/usr/local/bin/bash",
            "/usr/bin/bash",
            "/bin/bash",
        ]
        .into_iter()
        .find(|bash| {
            std::process::Command::new(bash)
                .args([
                    "-c",
                    "(( BASH_VERSINFO[0] * 100 + BASH_VERSINFO[1] >= 501 ))",
                ])
                .status()
                .is_ok_and(|s| s.success())
        });
        let Some(bash) = bash else {
            eprintln!("no bash 5.1 or later; skipping");
            return;
        };
        let (view, cx) = open_shell(cx, bash, &["--norc", "--noprofile", "-i"]).await;
        types_back_without_running(view, cx).await;
    }

    #[gpui::test]
    async fn typing_first_skips_the_command(cx: &mut TestAppContext) {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        let (view, mut cx) = open_shell(cx, "/bin/zsh", &["-f", "-i"]).await;
        view.update(&mut cx, |view, _| {
            view.type_back(command("echo typed-back"));
            view.type_keys("echo first-$((1+1))\r");
        });
        wait_for_screen(&view, &mut cx, "the typed command", |s| {
            lines_equal(s, "first-2") == 1
        });
        std::thread::sleep(Duration::from_millis(300));
        cx.run_until_parked();
        let screen = view.read_with(&cx, |view, _| view.screen_text());
        assert!(!screen.contains("typed-back"), "{screen}");
        assert_eq!(
            view.update(&mut cx, |view, cx| view.running_to_save(cx)),
            None
        );
    }

    /// Writes `text` into the terminal as if its program printed it.
    fn feed(view: &Entity<TerminalView>, cx: &VisualTestContext, text: &str) {
        let term = view.read_with(cx, |view, _| view.term.clone());
        let mut term = term.lock();
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *term, text.as_bytes());
    }

    /// A terminal whose program prints nothing, holding `lines` lines,
    /// most of them scrolled back.
    async fn scrolled_terminal(
        cx: &mut TestAppContext,
        lines: usize,
    ) -> (Entity<TerminalView>, VisualTestContext) {
        let (view, cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        let text: String = (0..lines).map(|n| format!("line {n}\r\n")).collect();
        feed(&view, &cx, &text);
        cx.run_until_parked();
        (view, cx)
    }

    /// The characters of `text` that macOS draws away from the cells they're
    /// selected and copied from, or doesn't draw at all, in `font`.
    #[cfg(target_os = "macos")]
    fn misplaced(font: theme::MonoFont, text: &str) -> Vec<String> {
        use std::collections::BTreeMap;

        let mut cx =
            gpui::HeadlessAppContext::new(Arc::new(gpui_platform_apple::AppleTextSystem::new()));
        cx.allow_parking();
        cx.update(|cx| cx.text_system().add_fonts(theme::bundled_fonts()))
            .unwrap();
        let before = theme::current();
        theme::set(before, font);
        let path = tempfile::tempdir().unwrap().keep();
        let spawned = spawn_shell(&path, "/bin/cat", &[]).unwrap();
        let window = cx
            .open_window(size(px(900.), px(400.)), move |window, cx| {
                cx.new(|cx| TerminalView::new(spawned, window, cx))
            })
            .unwrap();
        cx.run_until_parked();
        let view = cx.update(|cx| window.entity(cx).unwrap());
        let (term, sender, layout) = cx.update(|cx| {
            let view = view.read(cx);
            (view.term.clone(), view.sender.clone(), view.layout.clone())
        });
        let mut parser: Processor = Processor::new();
        parser.advance(&mut *term.lock(), text.as_bytes());
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(900.), px(400.)));
        let (frame, _) = cx
            .update_window(window.into(), |_, window, _| {
                prepare_frame(
                    bounds,
                    &term,
                    &sender,
                    &layout,
                    false,
                    None,
                    &[],
                    None,
                    window,
                )
            })
            .unwrap();
        theme::set(before, theme::MonoFont::default());

        let (term, at) = (term.lock(), layout.get());
        let mut wrong = Vec::new();
        // The text of each cell that glyphs were made for.
        let mut drawn = BTreeMap::new();
        for (origin, line) in &frame.lines {
            let row = ((origin.y - at.origin.y) / at.line_height).round() as i32;
            let first = ((origin.x - at.origin.x) / at.cell_width).round() as usize;
            // Each cell's bytes in the line, zero-width characters included.
            let mut cells: Vec<(usize, Range<usize>)> = Vec::new();
            let mut next = first;
            for (ix, c) in line.text.char_indices() {
                let end = ix + c.len_utf8();
                match unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) {
                    0 => cells.last_mut().unwrap().1.end = end,
                    width => {
                        cells.push((next, ix..end));
                        next += width;
                    }
                }
            }
            for (cell, bytes) in cells {
                let text = &line.text[bytes.clone()];
                if text.trim().is_empty() {
                    continue;
                }
                // The line keeps its text even where shaping made no glyph,
                // so it's the glyphs that say what's seen, and where.
                let glyph = line
                    .runs
                    .iter()
                    .flat_map(|run| run.glyphs.iter())
                    .find(|glyph| bytes.contains(&glyph.index));
                let Some(glyph) = glyph else {
                    continue;
                };
                let x = first as f32 + glyph.position.x / at.cell_width;
                if (x - cell as f32).abs() > 0.05 {
                    wrong.push(format!("{text:?} of {:?} at {x:.2}, not {cell}", line.text));
                }
                drawn.insert((row, cell), text.to_string());
            }
        }
        // And everything there is to see in the grid is drawn, where it is.
        let mut expected = BTreeMap::new();
        for indexed in term.grid().display_iter() {
            let cell = indexed.cell;
            if cell.c.is_whitespace() {
                continue;
            }
            let mut text = cell.c.to_string();
            text.extend(cell.zerowidth().into_iter().flatten());
            expected.insert((indexed.point.line.0, indexed.point.column.0), text);
        }
        assert!(!expected.is_empty());
        for (at, text) in &expected {
            if drawn.get(at) != Some(text) {
                wrong.push(format!("{text:?} at {at:?} drawn as {:?}", drawn.get(at)));
            }
        }
        for (at, text) in &drawn {
            if !expected.contains_key(at) {
                wrong.push(format!("{text:?} drawn at {at:?}, where there's nothing"));
            }
        }
        wrong
    }

    /// What's drawn has to be in the cells it's selected and copied from,
    /// or the text under the mouse isn't the text that's copied.
    #[test]
    #[cfg(target_os = "macos")]
    fn text_is_drawn_in_its_own_cells() {
        let mut wrong = Vec::new();
        for font in theme::MonoFont::ALL {
            for text in [
                // `ls` lines its columns up with tabs.
                "agents.rs\t\ticons\ttheme.rs",
                // Invisible, but the shaper gives them no width.
                "soft\u{ad}hyphen line\u{2028}end paragraph\u{2029}end",
                // Menlo has these upright, but not in italics.
                "\x1b[3m✻ Thinking ★ and ✓ done ❯ go\x1b[0m",
                "\x1b[1m✻ Thinking ★ and ✓ done ❯ go\x1b[0m",
                "日本語 text 🎉 done é e\u{301} שלום مرحبا end",
            ] {
                wrong.extend(misplaced(font, text).first().map(|w| (font, w.clone())));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[gpui::test]
    async fn copied_tabs_are_still_tabs(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "agents.rs\t\ticons\ttheme.rs\r\n");
        select(&view, &cx, (0, Side::Left), (39, Side::Right));
        view.update(&mut cx, |view, cx| view.copy_selection(cx));
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some("agents.rs\t\ticons\ttheme.rs"));
    }

    fn test_frame(
        view: &Entity<TerminalView>,
        cx: &mut VisualTestContext,
        found: &[(find::Match, bool)],
    ) -> (Frame, Layout) {
        let (term, sender, layout) = view.read_with(cx, |view, _| {
            (view.term.clone(), view.sender.clone(), view.layout.clone())
        });
        let at = layout.get();
        let bounds = Bounds::new(
            at.origin - point(px(PADDING), px(PADDING / 2.)),
            size(
                at.cell_width * (at.cols as f32 + 0.5) + px(PADDING * 2.),
                at.line_height * (at.rows as f32 + 0.5) + px(PADDING),
            ),
        );
        let (frame, resized) = cx.update(|window, _| {
            prepare_frame(
                bounds, &term, &sender, &layout, true, None, found, None, window,
            )
        });
        assert!(!resized);
        (frame, at)
    }

    fn text_runs(frame: &Frame) -> Vec<&str> {
        frame
            .lines
            .iter()
            .map(|(_, line)| line.text.as_str())
            .collect()
    }

    #[gpui::test]
    async fn linked_text_shares_a_run_but_combining_marks_stay_with_their_cell(
        cx: &mut TestAppContext,
    ) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(
            &view,
            &cx,
            "\x1b]8;;https://example.com\x1b\\cafe\u{301}.rs\x1b]8;;\x1b\\",
        );
        let (frame, _) = test_frame(&view, &mut cx, &[]);
        assert_eq!(text_runs(&frame), ["caf", "e\u{301}", ".rs"]);
    }

    #[gpui::test]
    async fn trailing_blanks_keep_their_decoration_and_highlights(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(
            &view,
            &cx,
            "x  y\r\n\x1b[44m   \x1b[0m\r\n\x1b[4m   \x1b[0m\r\n\x1b[10G",
        );
        select(&view, &cx, (6, Side::Left), (8, Side::Right));
        let (frame, at) = test_frame(&view, &mut cx, &[]);
        assert_eq!(text_runs(&frame), ["x  y", "   "]);
        let spans = |frame: &Frame| {
            frame
                .backgrounds
                .iter()
                .map(|(bounds, _)| {
                    let col = ((bounds.origin.x - at.origin.x) / at.cell_width).round() as usize;
                    let row = ((bounds.origin.y - at.origin.y) / at.line_height).round() as usize;
                    let width = (bounds.size.width / at.cell_width).round() as usize;
                    (row, col..col + width)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(spans(&frame), [(0, 6..9), (1, 0..3), (3, 9..10)]);
        let point = |col| GridPoint::new(Line(4), Column(col));
        let (frame, _) = test_frame(&view, &mut cx, &[(point(2)..=point(4), true)]);
        assert_eq!(spans(&frame).last(), Some(&(4, 2..5)));
    }

    /// A selection from the second half of a wide character copies it, so
    /// it's shown as selected too.
    #[gpui::test]
    async fn a_wide_character_is_highlighted_when_its_copied(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "日本 ok\r\n");
        select(&view, &cx, (1, Side::Left), (3, Side::Right));
        let term = view.read_with(&cx, |view, _| view.term.clone());
        assert_eq!(term.lock().selection_to_string().as_deref(), Some("日本"));
        let (frame, at) = test_frame(&view, &mut cx, &[]);
        let selected = colors::to_hsla(colors::rgb(theme::palette().terminal_selection));
        let highlighted: f32 = frame
            .backgrounds
            .iter()
            .filter(|(_, color)| *color == selected)
            .map(|(bounds, _)| bounds.size.width / at.cell_width)
            .sum();
        assert_eq!(highlighted.round(), 4.);
    }

    /// Copying a selection of blank screen keeps what was copied before.
    #[gpui::test]
    async fn copying_nothing_keeps_the_clipboard(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "ok\r\n");
        cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
        let mut copy = |kind, from: (i32, usize), to: (i32, usize)| {
            let at =
                |(line, col)| GridPoint::new(alacritty_terminal::index::Line(line), Column(col));
            let mut selection = Selection::new(kind, at(from), Side::Left);
            selection.update(at(to), Side::Right);
            let term = view.read_with(&cx, |view, _| view.term.clone());
            term.lock().selection = Some(selection);
            view.update(&mut cx, |view, cx| view.copy_selection(cx));
            cx.read_from_clipboard().and_then(|item| item.text())
        };
        let before = Some("before".to_string());
        // Past the end of a line, over three blank rows, and a triple click
        // on one.
        assert_eq!(copy(SelectionType::Simple, (0, 10), (0, 20)), before);
        assert_eq!(copy(SelectionType::Simple, (2, 0), (4, 20)), before);
        assert_eq!(copy(SelectionType::Lines, (3, 5), (3, 5)), before);
        // Blank rows after text are copied with it.
        let text = copy(SelectionType::Simple, (0, 0), (2, 5));
        assert_eq!(text.as_deref(), Some("ok\n"));
    }

    /// Selects between two places on the screen's first line.
    fn select(
        view: &Entity<TerminalView>,
        cx: &VisualTestContext,
        from: (usize, Side),
        to: (usize, Side),
    ) {
        let term = view.read_with(cx, |view, _| view.term.clone());
        let at = |col| GridPoint::new(alacritty_terminal::index::Line(0), Column(col));
        let mut selection = Selection::new(SelectionType::Simple, at(from.0), from.1);
        selection.update(at(to.0), to.1);
        term.lock().selection = Some(selection);
    }

    fn selection_range(term: &FairMutex<Term<EventProxy>>) -> Option<(GridPoint, GridPoint)> {
        let term = term.lock();
        let range = term.selection.as_ref()?.to_range(&*term)?;
        Some((range.start, range.end))
    }

    #[test]
    fn a_drag_scrolls_faster_further_out() {
        let layout = Layout {
            origin: point(px(0.), px(10.)),
            cell_width: px(8.),
            line_height: px(20.),
            cols: 80,
            rows: 10,
        };
        // Over the text: no scrolling.
        assert_eq!(layout.drag_scroll(px(10.)), 0);
        assert_eq!(layout.drag_scroll(px(209.)), 0);
        // Above it, back; one more line per line's height out.
        assert_eq!(layout.drag_scroll(px(9.)), 1);
        assert_eq!(layout.drag_scroll(px(-31.)), 3);
        // Below it, forward, at most a screen at a time.
        assert_eq!(layout.drag_scroll(px(210.)), -1);
        assert_eq!(layout.drag_scroll(px(10_000.)), -10);
    }

    #[gpui::test]
    async fn a_selection_dragged_past_the_edges_scrolls(cx: &mut TestAppContext) {
        let (view, mut cx) = scrolled_terminal(cx, 300).await;
        let term = view.read_with(&cx, |view, _| view.term.clone());
        let layout = view.read_with(&cx, |view, _| view.layout.get());
        assert!(layout.rows > 5, "{}", layout.rows);
        let cell = |col: f32, row: f32| {
            point(
                layout.origin.x + layout.cell_width * col,
                layout.origin.y + layout.line_height * row,
            )
        };
        let none = Modifiers::default();
        let offset = || term.lock().grid().display_offset();
        let step = |cx: &mut VisualTestContext, steps: usize| {
            for _ in 0..steps {
                cx.executor().advance_clock(DRAG_SCROLL_EVERY);
                cx.run_until_parked();
            }
        };

        // Out of the window, above it: scrolling goes on while the button
        // is held there, and the selection reaches the top line shown.
        cx.simulate_mouse_down(cell(2.5, 3.5), MouseButton::Left, none);
        let above = point(cell(2.5, 0.).x, px(-30.));
        cx.simulate_mouse_move(above, MouseButton::Left, none);
        step(&mut cx, 5);
        let scrolled = offset();
        assert!(scrolled >= 5, "scrolled {scrolled}");
        let (start, _) = selection_range(&term).unwrap();
        assert_eq!(start.line.0, -(scrolled as i32));
        step(&mut cx, 5);
        assert!(offset() > scrolled, "stopped at {scrolled}");

        // Below the text, it scrolls forward again.
        let below = point(cell(2.5, 0.).x, cell(0., layout.rows as f32).y + px(5.));
        let before = offset();
        cx.simulate_mouse_move(below, MouseButton::Left, none);
        step(&mut cx, 3);
        assert!(offset() < before, "{} not under {before}", offset());

        // Released out of the window: the selection is made and scrolling
        // stops.
        cx.simulate_mouse_up(above, MouseButton::Left, none);
        assert!(view.read_with(&cx, |view, _| view.selecting.is_none()));
        let released = offset();
        step(&mut cx, 5);
        assert_eq!(offset(), released);
        let text = term.lock().selection_to_string().unwrap_or_default();
        assert!(text.lines().count() > 3, "{text}");
    }

    #[gpui::test]
    async fn the_wheel_takes_a_selection_along(cx: &mut TestAppContext) {
        let (view, mut cx) = scrolled_terminal(cx, 300).await;
        let term = view.read_with(&cx, |view, _| view.term.clone());
        let layout = view.read_with(&cx, |view, _| view.layout.get());
        let cell = |col: f32, row: f32| {
            point(
                layout.origin.x + layout.cell_width * col,
                layout.origin.y + layout.line_height * row,
            )
        };
        let none = Modifiers::default();
        cx.simulate_mouse_down(cell(2.5, 4.5), MouseButton::Left, none);
        cx.simulate_mouse_move(cell(4.5, 2.5), MouseButton::Left, none);
        cx.simulate_event(ScrollEvent {
            position: cell(4.5, 2.5),
            delta: gpui::ScrollDelta::Lines(point(0., 10.)),
            ..Default::default()
        });
        assert_eq!(term.lock().grid().display_offset(), 10);
        // The moving end is the cell under the mouse now, ten lines back.
        let (start, end) = selection_range(&term).unwrap();
        assert_eq!(start.line.0, 2 - 10);
        assert_eq!(end.line.0, 4);
        cx.simulate_mouse_up(cell(4.5, 2.5), MouseButton::Left, none);
        assert!(view.read_with(&cx, |view, _| view.selecting.is_none()));
    }

    #[gpui::test]
    async fn hiding_a_terminal_keeps_its_history_and_scroll_position(cx: &mut TestAppContext) {
        let (view, mut cx) = scrolled_terminal(cx, 300).await;
        let term = view.read_with(&cx, |view, _| view.term.clone());
        term.lock().scroll_display(Scroll::Delta(17));
        let history = || {
            let term = term.lock();
            (
                term.history_size(),
                term.grid().display_offset(),
                find::matches(&term, "line "),
            )
        };
        let before = history();
        assert_eq!(before.2.len(), 300);
        view.update(&mut cx, |view, _| view.set_on_screen(false));
        assert_eq!(history(), before);
        feed(&view, &cx, "line 300\r\n");
        view.update(&mut cx, |view, _| view.set_on_screen(true));
        let after = history();
        assert_eq!((after.0, after.1), (before.0 + 1, before.1 + 1));
        assert_eq!(after.2.len(), 301);
    }

    #[gpui::test]
    async fn an_empty_find_does_not_copy_scrollback_on_resize(cx: &mut TestAppContext) {
        let (view, mut cx) = scrolled_terminal(cx, 300).await;
        view.update_in(&mut cx, |view, window, cx| {
            view.open_find(window, cx);
            view.find_after_reflow(cx);
            assert!(view.find.as_ref().unwrap().rerun.is_none());
        });
    }

    #[gpui::test]
    async fn a_tiny_canvas_keeps_the_grid_and_its_scrollback(cx: &mut TestAppContext) {
        let (view, cx) = scrolled_terminal(cx, 300).await;
        let term = view.read_with(&cx, |view, _| view.term.clone());
        let before = view.read_with(&cx, |view, _| view.grid_size());
        let history = term.lock().history_size();
        cx.simulate_resize(size(px(60.), px(30.)));
        cx.run_until_parked();
        assert_eq!(view.read_with(&cx, |view, _| view.grid_size()), before);
        assert_eq!(term.lock().columns(), before.0);
        assert_eq!(term.lock().history_size(), history);
    }

    /// Too narrow to lay the text out again, the rows didn't follow the
    /// height either, so the last lines, the prompt's, were cut off.
    #[gpui::test]
    async fn a_narrow_canvas_still_follows_the_height(cx: &mut TestAppContext) {
        let (view, cx) = scrolled_terminal(cx, 300).await;
        let grid = |cx: &VisualTestContext| view.read_with(cx, |view, _| view.grid_size());
        let (cols, rows) = grid(&cx);
        cx.simulate_resize(size(px(60.), px(200.)));
        cx.run_until_parked();
        let (narrow_cols, narrow_rows) = grid(&cx);
        assert_eq!(narrow_cols, cols);
        assert!(
            (MIN_ROWS..rows).contains(&narrow_rows),
            "{narrow_rows} of {rows}"
        );
        let line = (px(FONT_SIZE) * LINE_HEIGHT).round();
        assert!(line * narrow_rows as f32 <= px(200.));
    }

    /// Searching again after output held up the UI, so it's done in the
    /// background; what comes while it's under way must still be found.
    #[gpui::test]
    async fn output_during_a_search_is_searched_too(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "match one\r\n");
        view.update_in(&mut cx, |view, window, cx| {
            view.open_find(window, cx);
            view.type_find("match", cx);
        });
        let output = |view: &Entity<TerminalView>, cx: &mut VisualTestContext, text: &str| {
            feed(view, cx, text);
            view.update(cx, |view, cx| view.handle_event(TermEvent::Wakeup, cx));
        };
        let count = |cx: &VisualTestContext| {
            view.read_with(cx, |view, _| view.find.as_ref().unwrap().matches.len())
        };
        output(&view, &mut cx, "match two\r\n");
        // Not while the output is handled: a moment later, in the background.
        cx.run_until_parked();
        assert_eq!(count(&cx), 1);
        // One task at a time, to stop with the search under way.
        let executor = cx.executor();
        let clock = executor.dispatcher().as_test().unwrap();
        while !view.read_with(&cx, |view, _| view.find.as_ref().unwrap().searching) {
            assert!(
                executor.tick() || clock.advance_clock_to_next_timer(),
                "no search started"
            );
        }
        output(&view, &mut cx, "match three\r\n");
        view.update(&mut cx, |view, _| {
            assert!(view.find.as_ref().unwrap().stale);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(find::RERUN * 2);
        cx.run_until_parked();
        let (found, fresh) = view.read_with(&cx, |view, cx| view.find_matches(cx));
        assert_eq!((found.len(), fresh), (3, true));
    }

    /// Matches are drawn where the text is now, between the output that
    /// moves it and the search that finds it there.
    #[gpui::test]
    async fn matches_move_with_the_text_until_theyre_read_again(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "needle\r\n");
        view.update_in(&mut cx, |view, window, cx| {
            view.open_find(window, cx);
            view.type_find("needle", cx);
        });
        let rows = view.read_with(&cx, |view, _| view.grid_size().1);
        // Three more lines than fit: the match is scrolled back.
        feed(&view, &cx, &"more\r\n".repeat(rows + 1));
        view.read_with(&cx, |view, _| assert!(view.matches_on_screen().is_empty()));
        view.update(&mut cx, |view, _| {
            view.term.lock().scroll_display(Scroll::Top);
            let shown = view.matches_on_screen();
            let term = view.term.lock();
            let fresh = find::matches(&term, "needle");
            assert_eq!(shown.len(), 1);
            assert_eq!(shown[0].0, fresh[0]);
        });
    }

    /// Dropping a terminal only starts its shell going, and one can write
    /// on its way out.
    #[cfg(unix)]
    #[gpui::test]
    async fn a_dropped_terminals_shell_can_be_waited_for(cx: &mut TestAppContext) {
        let script = "trap 'sleep 0.3; exit' HUP; echo ready; while :; do sleep 0.05; done";
        let (view, mut cx) = open_shell(cx, "/bin/sh", &["-c", script]).await;
        wait_for_screen(&view, &mut cx, "the trap", |screen| {
            screen.contains("ready")
        });
        let (pid, gone) = view.update(&mut cx, |view, _| (view.process.0, view.watch_shell()));
        let started = Instant::now();
        // As the view does when it's dropped.
        view.update(&mut cx, |view, _| {
            let gone = view.hangup.gone.take();
            let pty = view.hangup.pty.take();
            drop(Hangup {
                sender: view.hangup.sender.clone(),
                pty,
                gone,
            });
        });
        wait_until_gone(gone.into_iter().collect());
        // SAFETY: signal 0 only checks the process exists.
        assert_ne!(unsafe { libc::kill(pid, 0) }, 0, "it's still there");
        assert!(started.elapsed() >= Duration::from_millis(250));
    }

    #[gpui::test]
    async fn find_waits_while_the_terminal_is_off_screen(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        feed(&view, &cx, "match one\r\n");
        view.update_in(&mut cx, |view, window, cx| {
            view.open_find(window, cx);
            view.type_find("match", cx);
        });
        let rerun = |cx: &mut VisualTestContext| {
            cx.executor().advance_clock(find::RERUN * 2);
            cx.run_until_parked();
        };
        // Off screen, output doesn't search the scrollback again.
        view.update(&mut cx, |view, _| view.set_on_screen(false));
        feed(&view, &cx, "match two\r\n");
        view.update(&mut cx, |view, cx| view.handle_event(TermEvent::Wakeup, cx));
        rerun(&mut cx);
        let (found, fresh) = view.read_with(&cx, |view, cx| view.find_matches(cx));
        assert_eq!((found.len(), fresh), (1, false));
        // Shown again, it does, once.
        view.update(&mut cx, |view, cx| {
            view.set_on_screen(true);
            cx.notify();
        });
        cx.run_until_parked();
        rerun(&mut cx);
        let (found, fresh) = view.read_with(&cx, |view, cx| view.find_matches(cx));
        assert_eq!((found.len(), fresh), (2, true));
    }

    #[test]
    fn matches_are_found_in_one_pass() {
        use alacritty_terminal::index::Line;
        let p = |line: i32, col: usize| GridPoint::new(Line(line), Column(col));
        let found = vec![
            (p(-1, 3)..=p(0, 1), false),
            (p(0, 4)..=p(0, 4), true),
            (p(2, 0)..=p(2, 5), false),
        ];
        let mut next = 0;
        for line in -2..4 {
            for col in 0..8 {
                let point = p(line, col);
                let each = found
                    .iter()
                    .find(|(m, _)| m.contains(&point))
                    .map(|(_, current)| *current);
                assert_eq!(match_at(&found, &mut next, point), each, "{point:?}");
            }
        }
    }

    #[test]
    fn only_the_last_clipboard_write_is_made() {
        use alacritty_terminal::term::ClipboardType;
        let store = |text: &str| TermEvent::ClipboardStore(ClipboardType::Clipboard, text.into());
        let mut batch = vec![store("a"), TermEvent::Wakeup, store("b"), TermEvent::Bell];
        last_clipboard_write_only(&mut batch);
        let stored: Vec<&str> = batch
            .iter()
            .filter_map(|event| match event {
                TermEvent::ClipboardStore(_, text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(stored, ["b"]);
        assert_eq!(batch.len(), 3);
    }

    #[gpui::test]
    async fn an_unchanged_title_doesnt_redraw(cx: &mut TestAppContext) {
        let (view, mut cx) = open_shell(cx, "/bin/cat", &[]).await;
        cx.run_until_parked();
        let notified = Rc::new(Cell::new(0));
        let count = notified.clone();
        cx.update(|_, cx| {
            cx.observe(&view, move |_, _| count.set(count.get() + 1))
                .detach()
        });
        let send = |cx: &mut VisualTestContext, event: TermEvent| {
            view.update(cx, |view, cx| view.handle_event(event, cx));
            cx.run_until_parked();
        };
        for _ in 0..3 {
            send(&mut cx, TermEvent::Title("agent".into()));
        }
        assert_eq!(notified.get(), 1);
        send(&mut cx, TermEvent::ResetTitle);
        send(&mut cx, TermEvent::ResetTitle);
        assert_eq!(notified.get(), 2);
    }

    /// Whether `pid` is gone, reaped, within `within`.
    #[cfg(unix)]
    fn gone_within(pid: i32, within: Duration) -> bool {
        let started = Instant::now();
        loop {
            // SAFETY: signal 0 only checks the process exists.
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            if started.elapsed() > within {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A shell dropped before it got a view, without `stop`, still stops.
    #[cfg(unix)]
    #[test]
    fn a_dropped_shell_is_hung_up() {
        let dir = tempfile::tempdir().unwrap();
        let shell = spawn_shell(dir.path(), "/bin/sleep", &["30"]).unwrap();
        let pid = shell.process.0;
        drop(shell);
        assert!(gone_within(pid, Duration::from_secs(10)));
    }

    #[cfg(unix)]
    #[test]
    fn a_shell_that_ignores_hangups_is_killed() {
        let dir = tempfile::tempdir().unwrap();
        let script = "trap '' HUP; echo ready; sleep 30; sleep 30";
        let shell = spawn_shell(dir.path(), "/bin/sh", &["-c", script]).unwrap();
        let pid = shell.process.0;
        // Only once the trap is set does the shell ignore SIGHUP.
        let started = Instant::now();
        loop {
            let term = shell.term.lock();
            let row = &term.grid()[alacritty_terminal::index::Line(0)];
            let text: String = (0..5).map(|c| row[Column(c)].c).collect();
            drop(term);
            if text == "ready" {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{text:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(shell);
        assert!(
            !gone_within(pid, Duration::from_secs(1)),
            "it ignores SIGHUP"
        );
        assert!(gone_within(pid, HANGUP_GRACE + Duration::from_secs(5)));
    }

    /// Stands in for an agent: it reports each line typed to it.
    #[gpui::test]
    async fn its_flame_is_what_the_program_reports(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        let wait_for_flame = |cx: &mut VisualTestContext, expected: Option<(Heat, &str)>| {
            let started = Instant::now();
            loop {
                cx.run_until_parked();
                let flame = view.update(cx, |view, cx| {
                    view.poll_foreground(cx);
                    view.flame().map(|flame| (flame.heat, flame.who.clone()))
                });
                if flame == expected.map(|(heat, who)| (heat, who.to_string().into())) {
                    return;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "{flame:?}, not {expected:?}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        let say = |cx: &mut VisualTestContext, text: &str| {
            view.update(cx, |view, _| view.type_text(&format!("{text}\r")))
        };
        // Output alone, and another program, light nothing.
        say(&mut cx, "echo hello-$((40+2))");
        wait_for_screen(&view, &mut cx, "the output", |s| s.contains("hello-42"));
        wait_for_flame(&mut cx, None);

        let agent = r#"sh -c 'stty -echo; echo start-$((40+2)); while read -r l; do printf "\033]7501;%s\033\\" "$l"; done'"#;
        say(&mut cx, agent);
        wait_for_screen(&view, &mut cx, "the agent", |s| s.contains("start-42"));
        wait_for_flame(&mut cx, None);
        say(&mut cx, "state=idle:app=claude-code");
        wait_for_flame(&mut cx, Some((Heat::Quiet, "Claude")));
        say(&mut cx, "state=working:app=claude-code");
        wait_for_flame(&mut cx, Some((Heat::Working, "Claude")));
        // Silence isn't the end of it.
        std::thread::sleep(Duration::from_millis(2500));
        wait_for_flame(&mut cx, Some((Heat::Working, "Claude")));
        view.update(&mut cx, |view, _| view.look());
        say(&mut cx, "state=blocked:kind=permission:app=claude-code");
        wait_for_flame(&mut cx, Some((Heat::NeedsYou, "Claude")));
        view.update(&mut cx, |view, _| view.look());
        wait_for_flame(&mut cx, Some((Heat::NeedsYou, "Claude")));
        // Declined, which isn't done.
        say(&mut cx, "state=idle:app=claude-code");
        wait_for_flame(&mut cx, Some((Heat::Quiet, "Claude")));
        say(&mut cx, "state=done:app=claude-code");
        wait_for_flame(&mut cx, Some((Heat::Done, "Claude")));
        view.update(&mut cx, |view, _| view.look());
        wait_for_flame(&mut cx, Some((Heat::Quiet, "Claude")));

        // Killed while it works, it can't say so.
        say(&mut cx, "state=working:app=codex");
        wait_for_flame(&mut cx, Some((Heat::Working, "Codex")));
        view.update(&mut cx, |view, _| view.type_keys("\x03"));
        wait_for_flame(&mut cx, None);
    }

    /// An agent stops waiting for the answer once a later question, which
    /// every terminal knows, is answered.
    #[gpui::test]
    async fn answers_whether_reports_are_understood_first(cx: &mut TestAppContext) {
        let (view, mut cx) = open(cx).await;
        view.update(&mut cx, |view, _| {
            view.type_text("clear; sh -c 'printf \"\\033]7501;?\\033\\134\\033[c\"; cat'\r")
        });
        let screen = wait_for_screen(&view, &mut cx, "the answers", |s| s.contains("[?6c"));
        let screen: String = screen.lines().map(str::trim_end).collect();
        assert!(
            screen.contains(r"^[]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth^[\^[[?6c"),
            "{screen}"
        );
        view.update(&mut cx, |view, _| view.type_keys("\x03"));
    }

    /// A launcher that hands over by a full path, as pnpm's does, comes back
    /// as it was typed. The same program by its path comes back by that.
    #[gpui::test]
    async fn a_launcher_comes_back_as_it_was_typed(cx: &mut TestAppContext) {
        if !user_shell().ends_with("/zsh") {
            return;
        }
        cx.executor().allow_parking();
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("bin/hb-tool");
        std::fs::create_dir(tool.parent().unwrap()).unwrap();
        let program = dir.path().join("bin/../global/v1/hb-tool");
        let program = program.to_str().unwrap();
        std::fs::create_dir_all(dir.path().join("global/v1")).unwrap();
        std::os::unix::fs::symlink("/bin/sleep", program).unwrap();
        std::fs::write(&tool, format!("#!/bin/sh\nexec '{program}' \"$@\"\n")).unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let history = ShellHistory::open(&dir.path().join("history"), None);
        let spawned = spawn(dir.path(), Some(history)).unwrap();
        let window = cx
            .update(|cx| {
                cx.open_window(Default::default(), move |window, cx| {
                    cx.new(|cx| TerminalView::new(spawned, window, cx))
                })
            })
            .await
            .unwrap();
        let view = window.root(cx).unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let bin = tool.parent().unwrap().display();
        view.update(&mut cx, |view, _| {
            view.type_text(&format!(
                "path=('{bin}' $path); setopt hist_ignore_space hist_ignore_dups\r"
            ))
        });
        let mut runs = |typed: &str, expected: &str| {
            view.update(&mut cx, |view, _| view.type_text(&format!("{typed}\r")));
            let started = Instant::now();
            loop {
                cx.run_until_parked();
                let running = view.update(&mut cx, |view, cx| view.running_to_save(cx));
                // Not the launcher, which is there first.
                let handed_over = view.read_with(&cx, |view, _| {
                    let argv = view.foreground().map(|f| &f.process.argv);
                    argv.is_some_and(|argv| argv[0] == *program)
                });
                if handed_over {
                    assert_eq!(running, Some(command(expected)));
                    break;
                }
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "{running:?}, not {expected}"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            view.update(&mut cx, |view, _| view.type_keys("\x03"));
            // Gone before the next, which can look just like it.
            while view.update(&mut cx, |view, cx| {
                view.poll_foreground(cx);
                view.foreground().is_some()
            }) {
                assert!(started.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        // Twice, though zsh's history only has the first.
        runs("hb-tool 30", "hb-tool 30");
        runs("hb-tool 30", "hb-tool 30");
        // The history leaves this out, for the space before it.
        let by_path = shlex::try_join([program, "30"]).unwrap();
        runs(&format!(" '{program}' 30"), &by_path);
        runs("hb-tool 30", "hb-tool 30");
    }

    #[gpui::test]
    async fn knows_the_program_in_the_foreground(cx: &mut TestAppContext) {
        if !Path::new("/bin/zsh").exists() {
            return;
        }
        let (view, mut cx) = open_shell(cx, "/bin/zsh", &["-f", "-i"]).await;
        // The line editor is ready once it turns bracketed paste on.
        let started = Instant::now();
        while !view.read_with(&cx, |view, _| {
            view.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
        }) {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(25));
            cx.run_until_parked();
        }
        assert_eq!(
            view.update(&mut cx, |view, cx| view.running_to_save(cx)),
            None
        );
        view.update(&mut cx, |view, _| {
            view.type_keys("perl -e 'sleep 30' 'a b'\r")
        });
        let started = Instant::now();
        loop {
            cx.run_until_parked();
            let running = view.update(&mut cx, |view, cx| view.running_to_save(cx));
            if running == Some(command("perl -e 'sleep 30' 'a b'")) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{running:?}");
            std::thread::sleep(Duration::from_millis(25));
        }
        // Ctrl-C: back at the prompt, nothing to type back.
        view.update(&mut cx, |view, _| view.type_keys("\x03"));
        let started = Instant::now();
        while view
            .update(&mut cx, |view, cx| view.running_to_save(cx))
            .is_some()
        {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(25));
            cx.run_until_parked();
        }
    }
}
