//! A file open in a tab. The editing itself (cursor, selection, undo,
//! search, input methods, scrolling, syntax colours) is gpui-component's code
//! editor. This module adds what a file on disk needs around it:
//!
//! - opening only what it can show: no binary files, text that isn't UTF-8,
//!   or files too big to keep in memory;
//! - saving without leaving a half-written file, and through a link rather
//!   than over it, so a shared `.env` stays shared;
//! - following an agent's changes while the file is open: an untouched file
//!   reloads in place; one with edits says so, and nothing is lost.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    KeyBinding, PromptLevel, SharedString, Subscription, Window, actions, div, prelude::*, px,
};
use gpui_component::highlighter::{GrammarConfig, LanguageRegistry};
use gpui_component::input::{Editor, EditorState, InputEvent};
use gpui_component::{Rope, Theme, ThemeConfig};

use crate::highlight::Language;
use crate::theme;

actions!(editor, [Save]);

const CONTEXT: &str = "FileEditor";

/// Captures the grammars use that the editor's highlighter calls something
/// else. It colours only the names it knows, so without these Markdown's
/// headings, emphasis and links, and escapes in strings, would show plain.
const CAPTURE_RENAMES: &[(&str, &str)] = &[
    ("escape", "string.escape"),
    ("text.title", "title"),
    ("text.emphasis", "emphasis"),
    ("text.strong", "emphasis.strong"),
    ("text.uri", "link_uri"),
    ("text.reference", "link_text"),
];

/// A highlight query with its captures renamed by `CAPTURE_RENAMES`.
fn rename_captures(query: &str) -> String {
    let is_name = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..=at]);
        rest = &rest[at + 1..];
        let end = rest.find(|c: char| !is_name(c)).unwrap_or(rest.len());
        let name = &rest[..end];
        match CAPTURE_RENAMES.iter().find(|(from, _)| *from == name) {
            Some((_, to)) => out.push_str(to),
            None => out.push_str(name),
        }
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// Bigger files are left to another app: the editor keeps the whole file in
/// memory and highlights it.
pub const MAX_BYTES: u64 = 10 * 1024 * 1024;

pub fn key_bindings() -> Vec<KeyBinding> {
    // Ctrl-S is free in an editor on Linux and Windows; only terminals need
    // Ctrl keys left alone.
    let save = if cfg!(target_os = "macos") {
        "cmd-s"
    } else {
        "ctrl-s"
    };
    vec![KeyBinding::new(save, Save, Some(CONTEXT))]
}

/// Sets up the editor: gpui-component's own setup, Heatblast's colours, and
/// the grammars the diff view uses, so both colour code the same way.
pub fn init(cx: &mut App) {
    gpui_component::init(cx);
    match serde_json::from_str::<ThemeConfig>(&theme_json()) {
        Ok(config) => Theme::update(cx, |theme| theme.apply_config(&Rc::new(config))),
        Err(error) => log::warn!("the editor's colours didn't load: {error}"),
    }
    let registry = LanguageRegistry::singleton();
    for language in Language::ALL {
        let (grammar, highlights, injections) = language.grammar();
        let config = GrammarConfig::new(
            language.name(),
            grammar,
            Vec::new(),
            &rename_captures(&highlights),
            injections,
            "",
        );
        registry.register(language.name(), &config);
        for alias in language.aliases() {
            registry.register(alias, &config);
        }
    }
}

/// The editor's colours, in gpui-component's theme format, from `theme.rs`.
fn theme_json() -> String {
    let hex = |color: gpui::Hsla| {
        let rgba = color.to_rgb();
        let byte = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
        format!(
            "#{:02x}{:02x}{:02x}{:02x}",
            byte(rgba.r),
            byte(rgba.g),
            byte(rgba.b),
            byte(rgba.a)
        )
    };
    let color = |c| serde_json::json!({ "color": hex(c) });
    let syntax = serde_json::json!({
        "attribute": color(theme::red()),
        "boolean": color(theme::syntax_number()),
        "comment": { "color": hex(theme::syntax_comment()), "font_style": "italic" },
        "comment.doc": { "color": hex(theme::syntax_comment()), "font_style": "italic" },
        "constant": color(theme::syntax_number()),
        "constructor": color(theme::yellow()),
        "emphasis": { "font_style": "italic" },
        "emphasis.strong": { "font_weight": 700 },
        "function": color(theme::accent()),
        "keyword": color(theme::syntax_keyword()),
        "label": color(theme::red()),
        "link_text": color(theme::accent()),
        "link_uri": color(theme::syntax_cyan()),
        "number": color(theme::syntax_number()),
        "operator": color(theme::syntax_cyan()),
        "property": color(theme::red()),
        "string": color(theme::green()),
        "string.escape": color(theme::syntax_cyan()),
        "string.regex": color(theme::syntax_cyan()),
        "string.special": color(theme::syntax_cyan()),
        "string.special.symbol": color(theme::syntax_cyan()),
        "tag": color(theme::red()),
        "text.literal": color(theme::green()),
        "title": { "color": hex(theme::accent()), "font_weight": 700 },
        "type": color(theme::yellow()),
        "variable.special": color(theme::red()),
    });
    serde_json::json!({
        "name": "Heatblast",
        "mode": "dark",
        "mono_font.family": theme::MONO_FONT,
        "mono_font.size": 13.0,
        "colors": {
            "background": hex(theme::app_bg()),
            "foreground": hex(theme::text()),
            "border": hex(theme::border()),
            "input.border": hex(theme::border()),
            "caret": hex(theme::text()),
            "selection.background": hex(theme::terminal_selection()),
            "muted.background": hex(theme::panel_bg()),
            "muted.foreground": hex(theme::muted()),
            "accent.background": hex(theme::hover()),
            "accent.foreground": hex(theme::text()),
            "popover.background": hex(theme::panel_bg()),
            "popover.foreground": hex(theme::text()),
            "list.active.background": hex(theme::selected()),
            "ring": hex(theme::accent()),
            "primary.background": hex(theme::accent()),
            "primary.foreground": hex(theme::app_bg()),
        },
        "highlight": {
            "editor.background": hex(theme::app_bg()),
            "editor.foreground": hex(theme::text()),
            "editor.active_line.background": hex(theme::sidebar_bg()),
            "editor.line_number": hex(theme::faint()),
            "editor.active_line_number": hex(theme::muted()),
            "editor.invisible": hex(theme::faint()),
            "syntax": syntax,
        },
    })
    .to_string()
}

pub enum EditorEvent {
    /// Its title, edited state or state on disk changed.
    Changed,
}

/// How the file on disk compares with what's open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disk {
    Same,
    /// Changed on disk while there are edits here.
    Changed,
    Deleted,
}

enum View {
    Loading,
    Unsupported(SharedString),
    Ready(Entity<EditorState>),
}

pub struct FileEditor {
    path: PathBuf,
    /// Where the file really is, through any links, to match file events.
    real_path: Option<PathBuf>,
    window: AnyWindowHandle,
    view: View,
    /// The text as last read or saved, to tell whether it's been edited.
    saved: Option<Rope>,
    format: Format,
    dirty: bool,
    disk: Disk,
    /// A save that failed, shown until the next one.
    error: Option<SharedString>,
    /// A check of the disk is under way; another was asked for meanwhile.
    checking: bool,
    check_again: bool,
    focus_handle: FocusHandle,
    _changes: Option<Subscription>,
}

impl EventEmitter<EditorEvent> for FileEditor {}

impl Focusable for FileEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.view {
            View::Ready(state) => state.read(cx).focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

impl FileEditor {
    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut editor = Self {
            real_path: fs::canonicalize(&path).ok(),
            path,
            window: window.window_handle(),
            view: View::Loading,
            saved: None,
            format: Format::default(),
            dirty: false,
            disk: Disk::Same,
            error: None,
            checking: false,
            check_again: false,
            focus_handle: cx.focus_handle(),
            _changes: None,
        };
        editor.check_disk(cx);
        editor
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The file's path, and where it really is if that's elsewhere.
    pub fn paths(&self) -> Vec<PathBuf> {
        let mut paths = vec![self.path.clone()];
        paths.extend(self.real_path.iter().filter(|p| **p != self.path).cloned());
        paths
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn disk(&self) -> Disk {
        self.disk
    }

    #[cfg(test)]
    pub fn text(&self, cx: &App) -> Option<String> {
        match &self.view {
            View::Ready(state) => Some(state.read(cx).text().to_string()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> Option<Entity<EditorState>> {
        match &self.view {
            View::Ready(state) => Some(state.clone()),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn unsupported(&self) -> Option<SharedString> {
        match &self.view {
            View::Unsupported(reason) => Some(reason.clone()),
            _ => None,
        }
    }

    /// The file may have changed on disk: reads it again, in the background.
    pub fn check_disk(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            self.check_again = true;
            return;
        }
        self.checking = true;
        let path = self.path.clone();
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let read = cx.background_spawn(async move { read(&path) }).await;
            let _ = window.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| this.disk_read(read, window, cx))
            });
        })
        .detach();
    }

    fn disk_read(
        &mut self,
        read: Result<Option<Contents>, SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checking = false;
        match (&self.view, read) {
            // A file that vanished while opening.
            (View::Loading, Ok(None)) => {
                self.view = View::Unsupported("It doesn't exist anymore.".into());
            }
            (View::Loading | View::Unsupported(_), Ok(Some(contents))) => {
                self.show(contents, window, cx)
            }
            (View::Loading | View::Unsupported(_), Err(reason)) => {
                self.view = View::Unsupported(reason)
            }
            (View::Unsupported(_), Ok(None)) => {}
            (View::Ready(_), Ok(None)) => self.disk = Disk::Deleted,
            (View::Ready(state), Ok(Some(contents))) => {
                let same = contents.format == self.format
                    && self.saved.as_ref().is_some_and(|s| *s == contents.text);
                if same {
                    self.disk = Disk::Same;
                } else if !self.dirty {
                    let state = state.clone();
                    self.reload(&state, contents, window, cx);
                } else {
                    self.disk = Disk::Changed;
                }
            }
            // Unreadable for now, such as halfway through being replaced:
            // the next change will tell.
            (View::Ready(_), Err(reason)) => {
                log::debug!(
                    "couldn't reread {}: {reason}",
                    crate::paths::display(&self.path)
                )
            }
        }
        cx.emit(EditorEvent::Changed);
        cx.notify();
        if std::mem::take(&mut self.check_again) {
            self.check_disk(cx);
        }
    }

    fn show(&mut self, contents: Contents, window: &mut Window, cx: &mut Context<Self>) {
        let language = Language::for_path(&self.path.to_string_lossy())
            .map(Language::name)
            .unwrap_or("text");
        let state = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(language)
                .default_value(contents.text);
            // Code isn't wrapped, as in other editors.
            state.set_soft_wrap(false, window, cx);
            state
        });
        self._changes = Some(cx.subscribe(&state, |this, state, event, cx| {
            if let InputEvent::Change = event {
                let dirty = this.saved.as_ref() != Some(state.read(cx).text());
                if dirty != this.dirty {
                    this.dirty = dirty;
                    cx.emit(EditorEvent::Changed);
                    cx.notify();
                }
            }
        }));
        let focused = self.focus_handle.is_focused(window);
        self.saved = Some(state.read(cx).text().clone());
        self.format = contents.format;
        self.dirty = false;
        self.disk = Disk::Same;
        if focused {
            state.read(cx).focus_handle(cx).focus(window, cx);
        }
        self.view = View::Ready(state);
    }

    /// Takes the text on disk, keeping the cursor's line and column and the
    /// scroll position, as an agent's edit shouldn't throw you elsewhere.
    fn reload(
        &mut self,
        state: &Entity<EditorState>,
        contents: Contents,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        state.update(cx, |state, cx| {
            let old = state.text().to_string();
            let (line, column) = line_and_column(&old, state.cursor());
            let scroll = state.scroll_offset();
            let offset = offset_at(&contents.text, line, column);
            state.set_value(contents.text, window, cx);
            state.set_selected_range(offset..offset, cx);
            state.set_scroll_offset(scroll, cx);
        });
        self.saved = Some(state.read(cx).text().clone());
        self.format = contents.format;
        self.dirty = false;
        self.disk = Disk::Same;
    }

    /// Writes the file, unless asked first because it changed on disk.
    fn save_action(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        if self.disk != Disk::Changed {
            self.save(cx);
            return;
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("{} changed on disk", self.name()),
            Some("Saving replaces what's on disk with your version."),
            &["Save Anyway", "Cancel"],
            cx,
        );
        cx.spawn(async move |this, cx| {
            if answer.await == Ok(0) {
                let _ = this.update(cx, |this, cx| this.save(cx));
            }
        })
        .detach();
    }

    /// Writes the file now. Returns whether it worked; if not, the editor
    /// says why.
    pub fn save(&mut self, cx: &mut Context<Self>) -> bool {
        let View::Ready(state) = &self.view else {
            return true;
        };
        let text = state.read(cx).text().clone();
        match write(&self.path, &self.format.encode(&text.to_string())) {
            Ok(()) => {
                self.saved = Some(text);
                self.dirty = false;
                self.disk = Disk::Same;
                self.error = None;
            }
            Err(error) => {
                log::warn!(
                    "couldn't save {}: {error:#}",
                    crate::paths::display(&self.path)
                );
                self.error = Some(format!("Couldn't save: {error:#}").into());
            }
        }
        cx.emit(EditorEvent::Changed);
        cx.notify();
        self.error.is_none()
    }

    /// Throws away the edits for what's on disk.
    fn take_disk_version(&mut self, cx: &mut Context<Self>) {
        self.dirty = false;
        self.saved = None;
        self.check_disk(cx);
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::paths::display(&self.path))
    }
}

impl Render for FileEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let banner = |text: SharedString| {
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_4()
                .py_1()
                .border_b_1()
                .border_color(theme::border())
                .bg(theme::panel_bg())
                .child(div().flex_1().min_w_0().child(text))
        };
        let disk_banner = match self.disk {
            Disk::Same => None,
            Disk::Changed => Some(
                banner("This file changed on disk, and you have edits here.".into())
                    .text_color(theme::yellow())
                    .child(
                        link_button("take-disk", "Use the file on disk")
                            .on_click(cx.listener(|this, _, _, cx| this.take_disk_version(cx))),
                    )
                    .child(link_button("keep-mine", "Keep mine").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.disk = Disk::Same;
                            cx.emit(EditorEvent::Changed);
                            cx.notify();
                        },
                    ))),
            ),
            Disk::Deleted => Some(
                banner("This file was deleted. Saving puts it back.".into())
                    .text_color(theme::muted()),
            ),
        };
        let error = self
            .error
            .clone()
            .map(|error| banner(error).text_color(theme::red()));

        let body = match &self.view {
            View::Loading => div()
                .size_full()
                .track_focus(&self.focus_handle)
                .into_any_element(),
            View::Unsupported(reason) => {
                let path = self.path.clone();
                div()
                    .size_full()
                    .track_focus(&self.focus_handle)
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme::muted())
                    .child(format!("{} can't be opened here.", self.name()))
                    .child(reason.clone())
                    .child(
                        link_button("open-elsewhere", "Open in its default app")
                            .on_click(move |_, _, cx| cx.open_with_system(&path)),
                    )
                    .into_any_element()
            }
            View::Ready(state) => Editor::new(state)
                .bordered(false)
                .size_full()
                .font_family(theme::MONO_FONT)
                .text_size(px(13.))
                .into_any_element(),
        };

        div()
            .key_context(CONTEXT)
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::app_bg())
            .text_sm()
            .on_action(cx.listener(Self::save_action))
            .children(disk_banner)
            .children(error)
            .child(div().flex_1().min_h_0().child(body))
    }
}

fn link_button(id: &'static str, text: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .text_color(theme::accent())
        .hover(|s| s.bg(theme::hover()))
        .child(text)
}

/// How the file was written, so saving writes it back the same way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Format {
    /// Every line ended in `\r\n`. The editor works with `\n`.
    crlf: bool,
    /// It started with a UTF-8 byte order mark.
    bom: bool,
}

impl Format {
    fn encode(self, text: &str) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(text.len() + 3);
        if self.bom {
            bytes.extend_from_slice("\u{feff}".as_bytes());
        }
        if self.crlf {
            bytes.extend_from_slice(text.replace('\n', "\r\n").as_bytes());
        } else {
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes
    }
}

/// A file's text as the editor holds it.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    text: String,
    format: Format,
}

impl Contents {
    fn decode(bytes: Vec<u8>) -> Result<Self, SharedString> {
        // Git's test for a binary file: a NUL byte near the start.
        if bytes.iter().take(8000).any(|&b| b == 0) {
            return Err("It's a binary file.".into());
        }
        let mut text = String::from_utf8(bytes).map_err(|_| "It isn't UTF-8 text.")?;
        let bom = text.starts_with('\u{feff}');
        if bom {
            text.drain(..'\u{feff}'.len_utf8());
        }
        // Only a file that uses `\r\n` throughout is converted, so a file
        // with mixed endings is written back exactly as it was.
        let breaks = text.matches('\n').count();
        let crlf = breaks > 0 && text.matches("\r\n").count() == breaks;
        if crlf {
            text = text.replace("\r\n", "\n");
        }
        Ok(Contents {
            text,
            format: Format { crlf, bom },
        })
    }
}

/// The file's contents, or `None` if it isn't there.
fn read(path: &Path) -> Result<Option<Contents>, SharedString> {
    let failed = |error: std::io::Error| SharedString::from(format!("Couldn't read it: {error}."));
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(failed(error)),
    };
    if metadata.is_dir() {
        return Err("It's a folder.".into());
    }
    if metadata.len() > MAX_BYTES {
        return Err(format!(
            "At {:.1} MB, it's too big to edit here.",
            metadata.len() as f64 / 1e6
        )
        .into());
    }
    match fs::read(path) {
        Ok(bytes) => Contents::decode(bytes).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(failed(error)),
    }
}

/// Writes a file so that it's never left half-written: into a temporary
/// file beside it, then renamed into place, keeping its permissions. A link
/// is written through, so it stays a link.
fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    let target = match fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A link to a file that's gone writes where it points; a file
            // that's gone is made again, with the usual permissions.
            let target = match fs::read_link(path) {
                Ok(to) => path.parent().map(|dir| dir.join(&to)).unwrap_or(to),
                Err(_) => path.to_path_buf(),
            };
            return fs::write(&target, bytes)
                .with_context(|| format!("couldn't write {}", crate::paths::display(&target)));
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("couldn't find {}", crate::paths::display(path)));
        }
    };
    let dir = target.parent().context("the file has no folder")?;
    let permissions = fs::metadata(&target)?.permissions();
    let mut temp = tempfile::Builder::new()
        .prefix(".heatblast-save-")
        .tempfile_in(dir)
        .with_context(|| format!("couldn't write in {}", crate::paths::display(dir)))?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    fs::set_permissions(temp.path(), permissions)?;
    temp.persist(&target)
        .map_err(|error| error.error)
        .with_context(|| format!("couldn't replace {}", crate::paths::display(&target)))?;
    Ok(())
}

/// The line and byte column of `offset`, counted from 0.
fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &text[..offset];
    let line_start = before.rfind('\n').map_or(0, |ix| ix + 1);
    (before.matches('\n').count(), offset - line_start)
}

/// Where `line` and `column` fall in `text`, kept within the line, or the
/// end when the text has fewer lines.
fn offset_at(text: &str, line: usize, column: usize) -> usize {
    let mut start = 0;
    for _ in 0..line {
        match text[start..].find('\n') {
            Some(ix) => start += ix + 1,
            None => return text.len(),
        }
    }
    let end = text[start..].find('\n').map_or(text.len(), |ix| start + ix);
    let mut offset = (start + column).min(end);
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_get_the_editors_names() {
        assert_eq!(
            rename_captures(
                "(atx_heading) @text.title\n(escape_sequence) @escape\n\"@media\" @keyword"
            ),
            "(atx_heading) @title\n(escape_sequence) @string.escape\n\"@media\" @keyword"
        );
        // Every language's query still compiles after renaming.
        for language in Language::ALL {
            let (grammar, highlights, _) = language.grammar();
            tree_sitter::Query::new(&grammar, &rename_captures(&highlights))
                .unwrap_or_else(|e| panic!("{}: {e}", language.name()));
        }
    }

    #[test]
    fn files_are_written_back_as_they_were() {
        for bytes in [
            &b"plain\nlines\n"[..],
            b"windows\r\nlines\r\n",
            b"\xef\xbb\xbfwith a byte order mark\r\n",
            b"mixed\r\nendings\nstay\r\n",
            b"no newline at the end",
            b"",
        ] {
            let contents = Contents::decode(bytes.to_vec()).unwrap();
            assert!(!contents.text.contains('\u{feff}'));
            assert_eq!(contents.format.encode(&contents.text), bytes);
        }
        let crlf = Contents::decode(b"a\r\nb\r\n".to_vec()).unwrap();
        assert_eq!(crlf.text, "a\nb\n");
        // A line typed in a `\r\n` file gets `\r\n` too.
        assert_eq!(crlf.format.encode("a\nnew\nb\n"), b"a\r\nnew\r\nb\r\n");

        assert!(Contents::decode(b"PNG\0\0data".to_vec()).is_err());
        assert!(Contents::decode(b"caf\xe9".to_vec()).is_err());
    }

    #[test]
    fn saving_keeps_links_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared.env");
        fs::write(&shared, "A=1\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o600)).unwrap();
            let link = dir.path().join(".env");
            std::os::unix::fs::symlink(&shared, &link).unwrap();
            write(&link, b"A=2\n").unwrap();
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&shared).unwrap(), "A=2\n");
            let mode = fs::metadata(&shared).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        write(&shared, b"A=3\n").unwrap();
        assert_eq!(fs::read_to_string(&shared).unwrap(), "A=3\n");
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.to_string_lossy().starts_with(".heatblast"))
        );

        // A file that was deleted is made again.
        let gone = dir.path().join("gone.txt");
        write(&gone, b"back\n").unwrap();
        assert_eq!(fs::read_to_string(&gone).unwrap(), "back\n");
        assert!(write(&dir.path().join("no/such/folder.txt"), b"x").is_err());
    }

    #[test]
    fn only_text_files_of_a_sane_size_open() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(&dir.path().join("missing")), Ok(None));
        assert!(read(dir.path()).is_err());
        let big = dir.path().join("big.log");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        assert!(read(&big).unwrap_err().contains("too big"));
        let text = dir.path().join("main.py");
        fs::write(&text, "print('hi')\n").unwrap();
        assert_eq!(read(&text).unwrap().unwrap().text, "print('hi')\n");
    }

    #[test]
    fn the_cursor_keeps_its_line_and_column() {
        let old = "one\ntwo\nthree\n";
        let (line, column) = line_and_column(old, 6);
        assert_eq!((line, column), (1, 2));
        // A line added above moves the text, but the cursor stays put.
        assert_eq!(offset_at("zero\none\ntwo\n", line, column), 7);
        // Kept within a shorter line, and within the text.
        assert_eq!(offset_at("one\nt\n", 1, 2), 5);
        assert_eq!(offset_at("one", 5, 0), 3);
        // Never inside a character.
        assert_eq!(offset_at("日本\n", 0, 2), 0);
        assert_eq!(line_and_column("日本", 1), (0, 0));
    }

    #[test]
    fn the_theme_parses() {
        let config: ThemeConfig = serde_json::from_str(&theme_json()).unwrap();
        assert!(config.mode.is_dark());
        assert!(config.highlight.is_some());
    }
}
