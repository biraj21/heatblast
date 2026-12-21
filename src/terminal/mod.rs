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
pub mod mouse;
pub mod shell_history;
pub mod snapshot;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Point as GridPoint, Side};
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
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementInputHandler, EntityInputHandler,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, Font, FontFallbacks, FontStyle,
    FontWeight, Hsla, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle,
    Subscription, Task, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div,
    fill, font, outline, point, prelude::*, px, size,
};
use unicode_width::UnicodeWidthStr;

#[cfg(unix)]
use foreground::{children, open_file};
pub use shell_history::ShellHistory;

use crate::agents::{self, Running};
use crate::file_tree::DraggedFile;
use crate::icons::Icon;
use crate::text::{clamp_utf16, utf16_len, utf16_slice};
use crate::text_input::{TextInput, TextInputEvent};
use crate::{paths, theme};

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 1.35;
const PADDING: f32 = 8.;
/// Output within this long counts as "working" for the status dots.
pub const ACTIVE_FOR: Duration = Duration::from_secs(2);
/// A shell that ends this soon after starting never got going, whatever its
/// exit code says, so its tab stays open to show what it printed.
const STARTUP: Duration = Duration::from_secs(3);

/// Hands terminal events from the PTY thread to the UI thread.
#[derive(Clone)]
struct EventProxy {
    events: mpsc::UnboundedSender<TermEvent>,
    /// Answers to programs' questions queued for the view and not yet sent.
    replies: Arc<AtomicUsize>,
}

/// How many answers can wait for the view at once. A program that asks
/// faster than the view answers (`yes $'\e[6n'`) loses the extra ones
/// rather than queueing them until memory runs out.
const MAX_QUEUED_REPLIES: usize = 256;

impl EventListener for EventProxy {
    fn send_event(&self, event: TermEvent) {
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
}

pub enum TerminalEvent {
    /// The shell ended normally, so its tab can close. One that failed, or
    /// ended as soon as it started, stays open with its exit code shown, so
    /// what it printed can be read.
    Exited,
    Bell,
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
    /// Whether the terminal is the tab on screen. One that isn't redraws
    /// only when its status dot would change.
    on_screen: bool,
    replies: Arc<AtomicUsize>,
    reply_budget: ReplyBudget,
    layout: Rc<Cell<Layout>>,
    scroll_remainder: Pixels,
    selecting: bool,
    /// Text an input method is still composing, such as Japanese before the
    /// word is chosen or an accent waiting for its letter. It is drawn at the
    /// cursor but only sent once committed.
    marked_text: Option<String>,
    /// The part of `marked_text` the input method has selected, in UTF-16.
    marked_selection: Option<Range<usize>>,
    /// The buttons pressed while the program had the mouse, in the order
    /// pressed, so each one's release, and any drag, go to the program too.
    mouse_buttons: Vec<mouse::Button>,
    /// The cell movement was last reported in. Programs hear about movement
    /// from cell to cell, not every pixel.
    mouse_cell: Option<(usize, usize)>,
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
    _events: Task<()>,
    _subscriptions: [Subscription; 3],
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
    /// Reading the matches again after new output, soon.
    rerun: Option<Task<()>>,
    _events: Subscription,
}

/// A shell running in a PTY, before it has a view.
pub struct Spawned {
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    events: mpsc::UnboundedReceiver<TermEvent>,
    replies: Arc<AtomicUsize>,
    #[cfg(unix)]
    process: (i32, std::fs::File),
    history: Option<ShellHistory>,
}

impl Spawned {
    pub fn stop(self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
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
    let proxy = EventProxy {
        events: events_tx,
        replies: replies.clone(),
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

    let event_loop = EventLoop::new(term.clone(), proxy, pty, true, false)?;
    let sender = event_loop.channel();
    event_loop.spawn();

    Ok(Spawned {
        term,
        sender,
        events,
        replies,
        #[cfg(unix)]
        process,
        history,
    })
}

impl TerminalView {
    pub fn new(spawned: Spawned, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Spawned {
            term,
            sender,
            mut events,
            replies,
            #[cfg(unix)]
            process,
            history,
        } = spawned;

        let events = cx.spawn(async move |this, cx| {
            while let Some(first) = events.next().await {
                // Take everything already waiting, then update once.
                let mut batch = vec![first];
                while let Ok(event) = events.try_recv() {
                    batch.push(event);
                }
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
            replies,
            reply_budget: ReplyBudget::new(),
            layout: Rc::default(),
            scroll_remainder: px(0.),
            selecting: false,
            marked_text: None,
            marked_selection: None,
            mouse_buttons: Vec::new(),
            mouse_cell: None,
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
            _events: events,
            _subscriptions: subscriptions,
        }
    }

    /// The title the running program set, if any. Claude Code and many
    /// shells set one; a plain zsh doesn't.
    pub fn title(&self) -> Option<SharedString> {
        self.title.clone()
    }

    pub fn last_output(&self) -> Option<Instant> {
        self.last_output
    }

    pub fn is_active(&self) -> bool {
        self.last_output.is_some_and(|at| at.elapsed() < ACTIVE_FOR)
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
    /// two system calls; a new one is read and classed once. Returns whether
    /// it changed, and draws the view again then: what runs shows in it,
    /// such as the find bar's note for an agent.
    pub fn poll_foreground(&mut self, cx: &mut Context<Self>) -> bool {
        let changed = self.read_foreground();
        if changed {
            cx.notify();
        }
        changed
    }

    fn read_foreground(&mut self) -> bool {
        #[cfg(unix)]
        if !self.exited {
            let (shell, file) = &self.process;
            if let Some(group) = foreground::foreground_group(file).filter(|g| g != shell) {
                // Never clone a long argv or environment for an unchanged job.
                if let Some(known) = &self.foreground
                    && known.process.pid == group
                    && foreground::start_time(group) == Some(known.process.started)
                {
                    return false;
                }
                if let Some(process) = foreground::process(group) {
                    let running = agents::classify(
                        &process.argv,
                        process.exe.as_deref(),
                        process.env("PATH").map(|p| p.as_os_str()),
                    )
                    .map(|running| {
                        running.with_process(
                            |name| process.env_or_ours(name),
                            || foreground::current_dir(process.pid),
                        )
                    });
                    self.foreground = Some(Foreground { process, running });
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
    /// still the same process.
    pub fn set_session(&mut self, pid: i32, started: std::time::SystemTime, id: String) {
        if let Some(Foreground {
            process,
            running: Some(Running::Agent { agent, session, .. }),
        }) = &mut self.foreground
            && process.pid == pid
            && process.started == started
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
                        TextInputEvent::Changed => this.find_again(true, cx),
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
                    rerun: None,
                    _events: events,
                });
                input
            }
        };
        if let Some(text) = selected {
            input.update(cx, |input, cx| input.set_text(text, cx));
            self.find_again(true, cx);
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

    /// Reads the matches again: for a new query (`fresh`), starting from
    /// the screen; after new output, keeping the match it was on.
    fn find_again(&mut self, fresh: bool, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut() else {
            return;
        };
        let query = bar.input.read(cx).text().to_string();
        let term = self.term.lock();
        bar.matches = find::matches(&term, &query);
        let offset = term.grid().display_offset() as i32;
        let history = term.history_size() as i64;
        bar.current = if fresh {
            find::first_shown(&bar.matches, term.screen_lines() as i32 - 1 - offset)
        } else {
            bar.anchor.and_then(|(line, col)| {
                // As a row on screen, which `nearest` measures in.
                let row = (line - history) as i32 + offset;
                find::nearest(&bar.matches, offset, (row, col))
            })
        };
        drop(term);
        if fresh {
            self.show_current();
        } else {
            self.anchor_current();
        }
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
            let line = found.start().line.0;
            if let Some(wanted) =
                find::offset_showing(line, term.screen_lines(), offset, term.history_size())
            {
                term.scroll_display(Scroll::Delta(wanted as i32 - offset as i32));
            }
        }
        self.anchor_current();
    }

    fn anchor_current(&mut self) {
        let history = self.term.lock().history_size() as i64;
        if let Some(bar) = self.find.as_mut() {
            bar.anchor = bar.current.and_then(|ix| bar.matches.get(ix)).map(|found| {
                (
                    found.start().line.0 as i64 + history,
                    found.start().column.0,
                )
            });
        }
    }

    /// After new output, reads the matches again once it pauses a moment.
    fn find_after_output(&mut self, cx: &mut Context<Self>) {
        let Some(bar) = self.find.as_mut() else {
            return;
        };
        if bar.rerun.is_some() || bar.input.read(cx).text().is_empty() {
            return;
        }
        bar.rerun = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(find::RERUN).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(bar) = this.find.as_mut() {
                    bar.rerun = None;
                }
                this.find_again(false, cx);
            });
        }));
    }

    /// The matches on screen, and whether each is the current one.
    fn matches_on_screen(&self) -> Vec<(find::Match, bool)> {
        let Some(bar) = &self.find else {
            return Vec::new();
        };
        let term = self.term.lock();
        let top = -(term.grid().display_offset() as i32);
        let bottom = top + term.screen_lines() as i32 - 1;
        bar.matches
            .iter()
            .enumerate()
            .filter(|(_, m)| m.end().line.0 >= top && m.start().line.0 <= bottom)
            .map(|(ix, m)| (m.clone(), bar.current == Some(ix)))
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
        div()
            .id("terminal-find")
            .absolute()
            .top_2()
            .right_4()
            .w(px(320.))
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
            })
            .into_any_element()
    }

    /// Types `text` into the open find bar, as if typed.
    #[cfg(test)]
    pub fn type_find(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(bar) = &self.find {
            bar.input.update(cx, |input, cx| input.set_text(text, cx));
            self.find_again(true, cx);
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
                let was_active = self.is_active();
                self.last_output = Some(Instant::now());
                self.find_after_output(cx);
                // Off screen, output only shows as the status dot turning on.
                // The workspace's timer turns it off again.
                if self.on_screen || !was_active {
                    cx.notify();
                }
            }
            // A program that clears its title on the way out, as Claude Code
            // does, gives the terminal its own name back, not a blank tab.
            TermEvent::Title(title) => {
                let title = title.trim();
                self.title = (!title.is_empty()).then(|| title.to_string().into());
                cx.notify();
            }
            TermEvent::ResetTitle => {
                self.title = None;
                cx.notify();
            }
            TermEvent::Bell => cx.emit(TerminalEvent::Bell),
            // Replies to programs that ask the terminal a question, such as
            // where the cursor is. Some programs wait for the answer.
            TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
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
                    cx.notify();
                }
            }
            TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {}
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
        if let Some(text) = self.term.lock().selection_to_string() {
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
            && self.marked_text.is_none()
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

    fn report_focus(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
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
        self.selecting = true;
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting
            && let Some(mode) = self.program_has_mouse(&event.modifiers)
        {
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
            return;
        }
        if !self.selecting || event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let (point, side) = self.grid_point(event.position);
        if let Some(selection) = self.term.lock().selection.as_mut() {
            selection.update(point, side);
        }
        cx.notify();
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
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
        self.selecting = false;
        let mut term = self.term.lock();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
        }
        cx.notify();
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
        let marked = self.marked_text.as_deref()?;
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
        let end = self.marked_text.as_deref().map_or(0, utf16_len);
        Some(UTF16Selection {
            range: self.marked_selection.clone().unwrap_or(end..end),
            reversed: false,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_text.as_deref().map(|text| 0..utf16_len(text))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_text = None;
        self.marked_selection = None;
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
        self.marked_text = None;
        self.marked_selection = None;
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
        if new_text.is_empty() {
            self.marked_text = None;
            self.marked_selection = None;
        } else {
            self.marked_selection = new_selected_range.map(|r| clamp_utf16(new_text, r));
            self.marked_text = Some(new_text.to_string());
        }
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
        let before = self
            .marked_text
            .as_deref()
            .map_or(0, |text| utf16_slice(text, 0..range.start).width());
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

impl Drop for TerminalView {
    fn drop(&mut self) {
        // Stops the PTY thread, which hangs up on the shell.
        let _ = self.sender.send(Msg::Shutdown);
    }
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
    let mut font = font(theme::MONO_FONT);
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

#[derive(Clone, Copy, PartialEq)]
struct TextStyle {
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: bool,
    strikethrough: bool,
}

/// A run of cells drawn as one piece of text.
struct Batch {
    row: usize,
    col: usize,
    cols: usize,
    text: String,
    style: TextStyle,
}

fn background(term: &Term<EventProxy>) -> Hsla {
    colors::to_hsla(colors::resolve(
        Color::Named(NamedColor::Background),
        term.colors(),
    ))
}

/// Which characters the terminal font draws exactly one cell wide, so they
/// can share a run with their neighbours. Asked once per character a frame.
struct FitsGrid<'a> {
    text_system: &'a gpui::WindowTextSystem,
    font_id: gpui::FontId,
    font_size: Pixels,
    cell_width: Pixels,
    known: HashMap<char, bool>,
}

impl FitsGrid<'_> {
    fn check(&mut self, c: char) -> bool {
        if c.is_ascii() {
            return true;
        }
        *self.known.entry(c).or_insert_with(|| {
            // The font's own glyph, not a fallback's: `advance` fails for a
            // character the font lacks.
            self.text_system
                .advance(self.font_id, self.font_size, c)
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
    cursor: Option<(Bounds<Pixels>, CursorShape, bool)>,
    /// Text an input method is composing, drawn over everything else.
    composition: Option<(Bounds<Pixels>, ShapedLine)>,
    line_height: Pixels,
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
        let term = self.term.clone();
        let sender = self.sender.clone();
        let layout = self.layout.clone();
        let focused = crate::focus::has_keyboard(&self.focus_handle, window);
        let marked = self.marked_text.clone();
        let focus_handle = self.focus_handle.clone();
        let view = cx.entity();
        let refind = view.downgrade();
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
                this.drop_paths(std::slice::from_ref(&file.0), window, cx)
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_paths(paths.paths(), window, cx)
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let (frame, resized) = prepare_frame(
                            bounds, &term, &sender, &layout, focused, marked, &found, window,
                        );
                        // Reflow moved the text, so the matches are found
                        // again where it is now.
                        if resized {
                            cx.defer(move |cx| {
                                let _ = refind.update(cx, |view, cx| {
                                    if view.find.is_some() {
                                        view.find_again(false, cx);
                                    }
                                });
                            });
                        }
                        frame
                    },
                    move |bounds, frame, window, cx| {
                        // Typed text and input methods reach the terminal
                        // through this, while it has focus.
                        window.handle_input(
                            &focus_handle,
                            ElementInputHandler::new(bounds, view),
                            cx,
                        );
                        paint_frame(frame, window, cx)
                    },
                )
                .size_full(),
            )
            .children(find_bar)
    }
}

/// Fits the grid to the space available, resizing the terminal if needed,
/// then turns its cells into backgrounds and shaped text. Also says if it
/// resized: `found` was then read before, so it isn't drawn.
#[allow(clippy::too_many_arguments)]
fn prepare_frame(
    bounds: Bounds<Pixels>,
    term: &FairMutex<Term<EventProxy>>,
    sender: &EventLoopSender,
    layout_cell: &Cell<Layout>,
    focused: bool,
    marked: Option<String>,
    found: &[(find::Match, bool)],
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
    let cols = (((bounds.size.width - px(PADDING * 2.)) / cell_width).floor() as usize).max(2);
    let rows = (((bounds.size.height - px(PADDING)) / line_height).floor() as usize).max(1);

    let layout = Layout {
        origin,
        cell_width,
        line_height,
        cols,
        rows,
    };
    let previous = layout_cell.replace(layout);

    let mut term = term.lock();
    let resized = previous.cols != cols || previous.rows != rows;
    if resized {
        term.resize(GridSize { cols, rows });
        let _ = sender.send(Msg::Resize(window_size(&layout)));
    }
    let found = if resized { &[][..] } else { found };

    let background = background(&term);
    let content = term.renderable_content();
    let palette = content.colors;
    let default_bg = colors::resolve(Color::Named(NamedColor::Background), palette);
    let cursor_color = colors::to_hsla(colors::resolve(Color::Named(NamedColor::Cursor), palette));
    let selection = content.selection;
    let cursor = content.cursor;
    let cursor_at = term::point_to_viewport(content.display_offset, cursor.point);
    // While text is being composed it takes the cursor's place.
    let composing = marked.is_some();
    let block_cursor = focused && !composing && cursor.shape == CursorShape::Block;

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
        font_id,
        font_size,
        cell_width,
        known: HashMap::new(),
    };
    let mut backgrounds: Vec<(usize, usize, usize, Hsla)> = Vec::new();
    let mut shapes = Vec::new();
    let mut batches: Vec<Batch> = Vec::new();
    let mut open: Option<Batch> = None;

    for indexed in content.display_iter {
        let Some(at) = term::point_to_viewport(content.display_offset, indexed.point) else {
            continue;
        };
        if at.line >= rows || at.column.0 >= cols {
            continue;
        }
        let cell = indexed.cell;
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let (row, col) = (at.line, at.column.0);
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
        let mut bg = (bg != default_bg).then(|| colors::to_hsla(bg));
        let mut fg = colors::to_hsla(fg);
        if let Some((_, current)) = found.iter().find(|(m, _)| m.contains(&indexed.point)) {
            bg = Some(if *current {
                theme::terminal_find_current()
            } else {
                theme::terminal_find_match()
            });
        }
        if selection.is_some_and(|range| range.contains(indexed.point)) {
            bg = Some(theme::terminal_selection());
        }
        if block_cursor && cursor_at == Some(at) {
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
        let c = if cell.flags.contains(Flags::HIDDEN) {
            ' '
        } else {
            cell.c
        };
        let decorated = style.underline || style.strikethrough;
        let zerowidth = cell.zerowidth();

        if let Some(shape) = glyphs::shape(c) {
            batches.extend(open.take());
            shapes.push((snapped(row, col, width), shape, fg));
            continue;
        }

        // Cells join runs, which is cheaper to shape: ASCII, and any other
        // character the terminal font has at the grid's width. Anything else
        // is drawn alone at its own cell, because a fallback font may not
        // match the grid's width and would push later characters out of line.
        if width == 1 && zerowidth.is_none() && fits.check(c) {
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
                });
            }
        } else {
            batches.extend(open.take());
            let mut text = c.to_string();
            text.extend(zerowidth.into_iter().flatten());
            batches.push(Batch {
                row,
                col,
                cols: width,
                text,
                style,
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
        _ if block_cursor || composing => None,
        shape => cursor_at
            .filter(|at| at.line < rows && at.column.0 < cols)
            .map(|at| (cell_bounds(at.line, at.column.0, 1), shape, focused)),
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
            let run = TextRun {
                len: text.len(),
                font: Font {
                    weight: if batch.style.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if batch.style.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                    ..font.clone()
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
            let shaped = text_system.shape_line(text.to_string().into(), font_size, &[run], None);
            Some((cell_bounds(batch.row, batch.col, 1).origin, shaped))
        })
        .collect();

    let composition = composition.map(|(bounds, text)| {
        let run = TextRun {
            len: text.len(),
            font: font.clone(),
            color: theme::text(),
            background_color: None,
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(theme::text()),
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
    };
    (frame, resized)
}

fn paint_frame(frame: Frame, window: &mut Window, cx: &mut App) {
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
    if let Some((bounds, shape, focused)) = frame.cursor {
        let color = theme::terminal_cursor();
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
        cx.simulate_keystrokes("s l e e p space 3 0 enter");
        cx.simulate_keystrokes("ctrl-c");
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
