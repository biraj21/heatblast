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
pub mod glyphs;
pub mod keys;
pub mod mouse;

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{self, Config as TermConfig, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementInputHandler, EntityInputHandler,
    EventEmitter, ExternalPaths, FocusHandle, Focusable, Font, FontFallbacks, FontStyle,
    FontWeight, Hsla, KeyDownEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, ShapedLine, SharedString, StrikethroughStyle,
    Subscription, Task, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div,
    fill, font, outline, point, prelude::*, px, size,
};
#[cfg(test)]
use gpui::{Entity, Keystroke};
use unicode_width::UnicodeWidthStr;

use crate::file_tree::DraggedFile;

use crate::theme;

const FONT_SIZE: f32 = 13.;
const LINE_HEIGHT: f32 = 1.35;
const PADDING: f32 = 8.;
/// Output within this long counts as "working" for the status dots.
pub const ACTIVE_FOR: Duration = Duration::from_secs(2);

/// Hands terminal events from the PTY thread to the UI thread.
#[derive(Clone)]
struct EventProxy(mpsc::UnboundedSender<TermEvent>);

impl EventListener for EventProxy {
    fn send_event(&self, event: TermEvent) {
        let _ = self.0.unbounded_send(event);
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

pub enum TerminalEvent {
    Exited,
    Bell,
}

pub struct TerminalView {
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    focus_handle: FocusHandle,
    title: Option<SharedString>,
    exited: bool,
    last_output: Option<Instant>,
    layout: Rc<Cell<Layout>>,
    scroll_remainder: Pixels,
    selecting: bool,
    /// Text an input method is still composing, such as Japanese before the
    /// word is chosen or an accent waiting for its letter. It is drawn at the
    /// cursor but only sent once committed.
    marked_text: Option<String>,
    /// The part of `marked_text` the input method has selected, in UTF-16.
    marked_selection: Option<Range<usize>>,
    /// The button pressed while the program had the mouse, so its release
    /// and any drag go to the program too.
    mouse_button: Option<mouse::Button>,
    /// The cell movement was last reported in. Programs hear about movement
    /// from cell to cell, not every pixel.
    mouse_cell: Option<(usize, usize)>,
    /// Whether the program was last told the terminal has focus.
    has_focus: bool,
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

/// A shell running in a PTY, before it has a view.
pub struct Spawned {
    term: Arc<FairMutex<Term<EventProxy>>>,
    sender: EventLoopSender,
    events: mpsc::UnboundedReceiver<TermEvent>,
    #[cfg(unix)]
    process: (i32, std::fs::File),
}

/// Starts the user's login shell in `cwd`. This is separate from creating
/// the view so a failure can be reported before any view exists.
pub fn spawn(cwd: &Path) -> anyhow::Result<Spawned> {
    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    let (events_tx, events) = mpsc::unbounded();
    let proxy = EventProxy(events_tx);
    let grid = GridSize { cols: 80, rows: 24 };
    let term = Term::new(TermConfig::default(), &grid, proxy.clone());
    let term = Arc::new(FairMutex::new(term));

    let env = HashMap::from([
        ("TERM".to_string(), "xterm-256color".to_string()),
        ("COLORTERM".to_string(), "truecolor".to_string()),
        ("TERM_PROGRAM".to_string(), "Heatblast".to_string()),
        (
            "TERM_PROGRAM_VERSION".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ]);
    // Windows has one more field, so the default fills it in there.
    #[allow(clippy::needless_update)]
    let options = tty::Options {
        shell: login_shell(),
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
        #[cfg(unix)]
        process,
    })
}

impl TerminalView {
    pub fn new(spawned: Spawned, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let Spawned {
            term,
            sender,
            mut events,
            #[cfg(unix)]
            process,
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
            last_output: None,
            layout: Rc::default(),
            scroll_remainder: px(0.),
            selecting: false,
            marked_text: None,
            marked_selection: None,
            mouse_button: None,
            mouse_cell: None,
            has_focus: false,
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

    /// Whether something other than the shell, like an agent, is running.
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
            let foreground = unsafe { libc::tcgetpgrp(file.as_raw_fd()) };
            foreground > 0 && foreground != *shell_pid
        }
        #[cfg(not(unix))]
        true
    }

    fn handle_event(&mut self, event: TermEvent, cx: &mut Context<Self>) {
        match event {
            TermEvent::Wakeup => {
                self.last_output = Some(Instant::now());
                cx.notify();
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
                let color = self.term.lock().colors()[index]
                    .unwrap_or_else(|| colors::default_color(index));
                self.write(format(color).into_bytes());
            }
            TermEvent::TextAreaSizeRequest(format) => {
                let layout = self.layout.get();
                self.write(format(window_size(&layout)).into_bytes());
            }
            TermEvent::ChildExit(_) | TermEvent::Exit => {
                if !self.exited {
                    self.exited = true;
                    cx.emit(TerminalEvent::Exited);
                    cx.notify();
                }
            }
            TermEvent::MouseCursorDirty | TermEvent::CursorBlinkingChange => {}
        }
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
                let row = &grid[Line(line as i32)];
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

    /// Sends text as if typed.
    #[cfg(test)]
    /// Columns and rows, as last drawn.
    #[cfg(test)]
    pub fn grid_size(&self) -> (usize, usize) {
        let layout = self.layout.get();
        (layout.cols, layout.rows)
    }

    #[cfg(test)]
    pub fn type_text(&self, text: &str) {
        self.write(text.as_bytes().to_vec());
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

        if shortcut("c") {
            if let Some(text) = self.term.lock().selection_to_string() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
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
            term.grid_mut().clear_history();
            term.scroll_display(Scroll::Bottom);
            drop(term);
            // Ask the shell to redraw its prompt at the top too.
            self.write(b"\x0c".as_slice());
            cx.stop_propagation();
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
        // Terminals send Enter as a carriage return.
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        let bracketed = self.term.lock().mode().contains(TermMode::BRACKETED_PASTE);
        if bracketed {
            // Programs that ask for it get pasted text wrapped in markers, so
            // a pasted newline isn't mistaken for pressing Enter. A marker
            // inside the text could end the paste early, so it's removed.
            let text = text.replace("\x1b[201~", "");
            self.write(format!("\x1b[200~{text}\x1b[201~").into_bytes());
        } else {
            self.write(text.into_bytes());
        }
        self.term.lock().scroll_display(Scroll::Bottom);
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
        if self.term.lock().mode().contains(TermMode::BRACKETED_PASTE) {
            text.splice(0..0, *b"\x1b[200~");
            text.extend(b"\x1b[201~");
        }
        self.send_input(text);
        window.focus(&self.focus_handle, cx);
    }

    fn grid_point(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let layout = self.layout.get();
        if layout.cols == 0 || layout.rows == 0 {
            return (GridPoint::new(Line(0), Column(0)), Side::Left);
        }
        let x = ((position.x - layout.origin.x) / layout.cell_width).max(0.);
        let y = ((position.y - layout.origin.y) / layout.line_height).max(0.);
        let col = (x.floor() as usize).min(layout.cols - 1);
        let row = (y.floor() as usize).min(layout.rows - 1);
        let side = if x - col as f32 > 0.5 {
            Side::Right
        } else {
            Side::Left
        };
        let display_offset = self.term.lock().grid().display_offset();
        let point = term::viewport_to_point(display_offset, GridPoint::new(row, Column(col)));
        (point, side)
    }

    /// The cell under `position`, counted from the top left of the screen.
    fn cell_at(&self, position: Point<Pixels>) -> (usize, usize) {
        let layout = self.layout.get();
        if layout.cols == 0 || layout.rows == 0 {
            return (0, 0);
        }
        let x = ((position.x - layout.origin.x) / layout.cell_width).max(0.);
        let y = ((position.y - layout.origin.y) / layout.line_height).max(0.);
        (
            (x.floor() as usize).min(layout.cols - 1),
            (y.floor() as usize).min(layout.rows - 1),
        )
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
        let focused = self.focus_handle.is_focused(window) && window.is_window_active();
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
            let button = match event.button {
                MouseButton::Left => mouse::Button::Left,
                MouseButton::Middle => mouse::Button::Middle,
                MouseButton::Right => mouse::Button::Right,
                _ => return,
            };
            self.mouse_button = Some(button);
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
                let button = self.mouse_button;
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
        if let Some(button) = self.mouse_button.take() {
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

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `range` limited to `text`, with both ends moved onto character
/// boundaries.
fn clamp_utf16(text: &str, range: Range<usize>) -> Range<usize> {
    let len = utf16_len(text);
    let start = range.start.min(len);
    let end = range.end.clamp(start, len);
    let to_utf16 = |offset| utf16_len(utf16_slice(text, 0..offset));
    to_utf16(start)..to_utf16(end)
}

/// The part of `text` between two UTF-16 offsets. An offset inside a
/// character moves to that character's start.
fn utf16_slice(text: &str, range: Range<usize>) -> &str {
    let byte_at = |target: usize| {
        let mut utf16 = 0;
        for (byte, c) in text.char_indices() {
            if utf16 >= target {
                return byte;
            }
            utf16 += c.len_utf16();
            if utf16 > target {
                return byte;
            }
        }
        text.len()
    };
    let start = byte_at(range.start);
    let end = byte_at(range.end).max(start);
    &text[start..end]
}

impl Drop for TerminalView {
    fn drop(&mut self) {
        // Stops the PTY thread, which hangs up on the shell.
        let _ = self.sender.send(Msg::Shutdown);
    }
}

fn login_shell() -> Option<tty::Shell> {
    if cfg!(windows) {
        return None;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "/bin/zsh"
        } else {
            "/bin/bash"
        }
        .into()
    });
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

/// What one frame paints, prepared before painting starts.
struct Frame {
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
        let focused = self.focus_handle.is_focused(window);
        let marked = self.marked_text.clone();
        let focus_handle = self.focus_handle.clone();
        let view = cx.entity();
        // An arrow while the program has the mouse, as in other terminals.
        let cursor_style = if mouse::wanted(*self.term.lock().mode()) {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };

        div()
            .id("terminal")
            .size_full()
            .bg(theme::terminal_bg())
            .track_focus(&self.focus_handle)
            .key_context("Terminal")
            .cursor(cursor_style)
            .on_key_down(cx.listener(Self::on_key_down))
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
                    move |bounds, window, _cx| {
                        prepare_frame(bounds, &term, &sender, &layout, focused, marked, window)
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
    }
}

/// Fits the grid to the space available, resizing the terminal if needed,
/// then turns its cells into backgrounds and shaped text.
fn prepare_frame(
    bounds: Bounds<Pixels>,
    term: &FairMutex<Term<EventProxy>>,
    sender: &EventLoopSender,
    layout_cell: &Cell<Layout>,
    focused: bool,
    marked: Option<String>,
    window: &mut Window,
) -> Frame {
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
    if previous.cols != cols || previous.rows != rows {
        term.resize(GridSize { cols, rows });
        let _ = sender.send(Msg::Resize(window_size(&layout)));
    }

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
        if selection.is_some_and(|range| range.contains(indexed.point)) {
            bg = Some(theme::terminal_selection());
        }
        if block_cursor && cursor_at == Some(at) {
            bg = Some(cursor_color);
            fg = theme::terminal_bg();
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

        // ASCII cells join runs, which is cheaper to shape. Anything else is
        // drawn alone at its own cell, because a fallback font may not match
        // the grid's width and would push later characters out of line.
        if c.is_ascii() && width == 1 && zerowidth.is_none() {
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

    Frame {
        composition,
        backgrounds: backgrounds
            .into_iter()
            .map(|(row, col, n, color)| (snapped(row, col, n), color))
            .collect(),
        shapes,
        lines,
        cursor,
        line_height,
    }
}

fn paint_frame(frame: Frame, window: &mut Window, cx: &mut App) {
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
            theme::terminal_bg(),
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
                    let view = cx.new(|cx| TerminalView::new(spawn(&path).unwrap(), window, cx));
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
        assert_eq!(title(&mut cx).as_deref(), Some("Claude Code"));
        // ...and blank it on the way out.
        view.update(&mut cx, |view, _| {
            view.type_text("printf '\\e]0; \\a'; echo cleared-$((1+1))\r")
        });
        wait_for_screen(&view, &mut cx, "the blank", |s| s.contains("cleared-2"));
        assert_eq!(title(&mut cx), None);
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

        // With Shift the mouse selects, and the program hears nothing.
        let shift = Modifiers::shift();
        cx.simulate_mouse_down(cell(0., 0.5), MouseButton::Left, shift);
        cx.simulate_mouse_move(cell(6., 0.5), MouseButton::Left, shift);
        cx.simulate_mouse_up(cell(6., 0.5), MouseButton::Left, shift);
        let selected = term.lock().selection_to_string();
        assert!(selected.is_some_and(|text| !text.is_empty()));

        cx.deactivate_window();
        let screen = wait_for_screen(&view, &mut cx, "the focus report", |s| s.contains("^[[O"));
        assert_eq!(screen.matches("^[[<").count(), 4, "{screen}");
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

    #[test]
    fn utf16_ranges_respect_characters() {
        let text = "a🙂b";
        assert_eq!(utf16_len(text), 4);
        assert_eq!(utf16_slice(text, 1..3), "🙂");
        // Half a surrogate pair moves to the character's start.
        assert_eq!(utf16_slice(text, 2..4), "🙂b");
        assert_eq!(clamp_utf16(text, 2..9), 1..4);
        assert_eq!(utf16_slice(text, 9..12), "");
    }
}
