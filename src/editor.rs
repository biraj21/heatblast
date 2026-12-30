//! A file open in a tab. The editing itself (cursor, selection, undo,
//! search, input methods, scrolling, syntax colours) is gpui-component's code
//! editor. This module adds what a file on disk needs around it:
//!
//! - opening only what it can show and save back byte for byte: no binary
//!   files, text that isn't UTF-8 or has a stray `\r` before a line break,
//!   or files too big to keep in memory, except images, which open in a
//!   viewer ([`crate::preview`]);
//! - a rendered view of Markdown and SVG, a key away from their text;
//! - saving without leaving a half-written file, and through a link rather
//!   than over it, so a shared `.env` stays shared;
//! - following an agent's changes while the file is open: an untouched file
//!   reloads in place; one with edits says so, and nothing is lost.

use std::borrow::Cow;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use futures::FutureExt as _;
use futures::future::Shared;
use gpui::{
    AnyWindowHandle, App, AppContext as _, AsyncApp, ClipboardItem, Context, Entity, EventEmitter,
    FocusHandle, Focusable, ImageSource, KeyBinding, ObjectFit, PromptLevel, SharedString,
    Subscription, Task, WeakEntity, Window, actions, div, img, prelude::*, px,
};
use gpui_base::ElementExt as _;
use gpui_component::highlighter::{GrammarConfig, LanguageRegistry};
use gpui_component::input::{
    Copy, Editor, EditorState, InputEditsEvent, InputEvent, Point, RangeDecoration,
    RangeDecorationCollection, RangeDecorationStyle, TextDecoration, TextDecorationCollection,
};
use gpui_component::text::{TextView, TextViewState};
use gpui_component::{Rope, RopeExt as _, Theme, ThemeConfig};

use crate::highlight::{self, Language};
use crate::preview::{self, ImageFile};
use crate::{safe_write, text, theme};

actions!(editor, [Save, TogglePreview]);

const CONTEXT: &str = "FileEditor";

/// A highlight query with its captures renamed to what the editor calls
/// them (see [`highlight::Capture`]). It colours only the names it knows, so
/// without this Markdown's headings, emphasis and links, and escapes in
/// strings, would show plain.
fn rename_captures(query: &str) -> String {
    let is_name = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
    let mut out = String::with_capacity(query.len());
    let mut rest = query;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..=at]);
        rest = &rest[at + 1..];
        let end = rest.find(|c: char| !is_name(c)).unwrap_or(rest.len());
        let name = &rest[..end];
        match highlight::CAPTURES
            .iter()
            .find(|capture| capture.name == name)
        {
            Some(capture) => out.push_str(capture.editor),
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
    // As in VS Code and Zed.
    let preview = if cfg!(target_os = "macos") {
        "cmd-shift-v"
    } else {
        "ctrl-shift-v"
    };
    vec![
        KeyBinding::new(save, Save, Some(CONTEXT)),
        KeyBinding::new(preview, TogglePreview, Some(CONTEXT)),
    ]
}

/// What the preview toggle's button says, with its shortcut.
fn preview_shortcut() -> &'static str {
    if cfg!(target_os = "macos") {
        "⇧⌘V"
    } else {
        "Ctrl+Shift+V"
    }
}

/// Sets up the editor: gpui-component's own setup, Heatblast's colours, and
/// the grammars the diff view uses, so both colour code the same way.
pub fn init(cx: &mut App) {
    gpui_component::init(cx);
    apply_theme(cx);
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

/// Gives gpui-component's parts, the editor above all, the theme and font
/// that are on.
pub fn apply_theme(cx: &mut App) {
    match serde_json::from_str::<ThemeConfig>(&theme_json()) {
        Ok(config) => Theme::update(cx, |theme| theme.apply_config(&Rc::new(config))),
        Err(error) => log::warn!("the editor's colours didn't load: {error}"),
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
    // The same colours as the review's, from the one table both use.
    let syntax: serde_json::Map<String, serde_json::Value> = highlight::CAPTURES
        .iter()
        .map(|capture| {
            let style = capture.look.style();
            let mut entry = serde_json::Map::new();
            if let Some(color) = style.color {
                entry.insert("color".into(), hex(color).into());
            }
            if style.font_style == Some(gpui::FontStyle::Italic) {
                entry.insert("font_style".into(), "italic".into());
            }
            if let Some(weight) = style.font_weight {
                entry.insert("font_weight".into(), (weight.0 as u32).into());
            }
            (capture.editor.to_string(), entry.into())
        })
        .collect();
    serde_json::json!({
        "name": "Heatblast",
        "mode": if theme::current().is_light() { "light" } else { "dark" },
        "mono_font.family": theme::mono_font(),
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Disk {
    Same,
    /// Changed on disk while there are edits here, to what has this hash.
    Changed(u64),
    Deleted,
    /// It can't be read back, and why: it's grown too big, isn't text
    /// anymore, or can't be opened. Saving asks before replacing it.
    Unreadable(SharedString),
}

enum View {
    Loading,
    Unsupported(SharedString),
    Ready(Box<Text>),
    /// An image, shown, not edited.
    Image(ImageFile),
}

/// A file open as text, to edit.
struct Text {
    state: Entity<EditorState>,
    shown: Shown,
    /// The text as last read or saved, to tell whether it's been edited.
    saved: Rope,
    dirty: bool,
    format: Format,
    /// The file on disk as last read or saved, or as accepted with "Keep
    /// mine", by a hash of its bytes. Saving over anything else asks first.
    known: u64,
    /// The file's permissions when last read, for making it again if it's
    /// deleted.
    permissions: fs::Permissions,
    /// "Use the file on disk" was asked for: the next good read replaces
    /// the edits. Until then they're kept, and still count as edits.
    take_disk: bool,
    /// Find's matches.
    marks: FindMarks,
    /// How many more frames may scroll sideways to the match Find moved to.
    reveal_tries: u8,
    /// What Find was set to when its bar was clicked, while the click is
    /// handled.
    find_clicked: Option<FindSettings>,
    _subscriptions: [Subscription; 4],
}

/// Which side of a file is shown: its text, or what that renders as.
enum Shown {
    Source,
    /// The rendered text, once it's drawn or has the keyboard. It has that
    /// while it's shown, so Select All works before anything in it is
    /// clicked.
    Markdown(Option<Entity<TextViewState>>),
    /// The picture, once drawn, and a hash of the text it's of, so it's
    /// decoded again only when the text changes.
    Svg(Option<(u64, Arc<gpui::Image>)>),
}

pub struct FileEditor {
    path: PathBuf,
    /// Where the file really is, through any links, to match file events.
    real_path: Option<PathBuf>,
    window: AnyWindowHandle,
    view: View,
    disk: Disk,
    /// A save that failed, shown until the next one.
    error: Option<SharedString>,
    /// A check of the disk is under way; another was asked for meanwhile.
    checking: bool,
    check_again: bool,
    /// Saves started, so a read that began before one is known to be stale.
    saves: u64,
    /// Saves under way. The disk isn't read meanwhile.
    saving_now: usize,
    /// The last save started; the next one waits for it.
    saving: Option<Shared<Task<bool>>>,
    moving: bool,
    /// Opened as an image, by its name then: a tab stays what it opened
    /// as, so renaming `draft.txt` to `draft.png` keeps its text and edits.
    image: Option<gpui::ImageFormat>,
    /// A match to select once the text has loaded: its line, and its bytes
    /// in that line.
    go_to: Option<(usize, std::ops::Range<usize>)>,
    focus_handle: FocusHandle,
    /// Lets go of the preview's images when the tab closes.
    _release: Option<Subscription>,
}

impl EventEmitter<EditorEvent> for FileEditor {}

impl Focusable for FileEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        let View::Ready(text) = &self.view else {
            return self.focus_handle.clone();
        };
        match &text.shown {
            Shown::Source => text.state.read(cx).focus_handle(cx),
            Shown::Markdown(Some(markdown)) => markdown.read(cx).focus_handle().clone(),
            Shown::Markdown(None) | Shown::Svg(_) => self.focus_handle.clone(),
        }
    }
}

/// What a save needs from the editor, taken when it starts.
struct SaveJob {
    path: PathBuf,
    name: String,
    text: Rope,
    saved: Rope,
    format: Format,
    known: u64,
    permissions: fs::Permissions,
    window: AnyWindowHandle,
}

impl FileEditor {
    pub fn new(path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let image = preview::image_format(&path);
        let mut editor = Self {
            real_path: fs::canonicalize(&path).ok(),
            path,
            window: window.window_handle(),
            view: View::Loading,
            disk: Disk::Same,
            error: None,
            checking: false,
            check_again: false,
            saves: 0,
            saving_now: 0,
            saving: None,
            moving: false,
            image,
            go_to: None,
            focus_handle: cx.focus_handle(),
            _release: None,
        };
        let owner = cx.entity_id().as_u64();
        editor._release = Some(cx.on_release(move |_, cx| preview::release(owner, cx)));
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
        self.opened().is_some_and(|text| text.dirty)
    }

    pub fn disk(&self) -> &Disk {
        &self.disk
    }

    /// The file's text, unless it's an image, still loading or can't be
    /// shown.
    fn opened(&self) -> Option<&Text> {
        match &self.view {
            View::Ready(text) => Some(text),
            View::Loading | View::Unsupported(_) | View::Image(_) => None,
        }
    }

    fn opened_mut(&mut self) -> Option<&mut Text> {
        match &mut self.view {
            View::Ready(text) => Some(text),
            View::Loading | View::Unsupported(_) | View::Image(_) => None,
        }
    }

    #[cfg(test)]
    pub fn text(&self, cx: &App) -> Option<String> {
        Some(self.opened()?.state.read(cx).text().to_string())
    }

    #[cfg(test)]
    pub fn state(&self) -> Option<Entity<EditorState>> {
        Some(self.opened()?.state.clone())
    }

    /// What the image viewer says about the image, if one is shown.
    #[cfg(test)]
    pub fn image(&self) -> Option<SharedString> {
        match &self.view {
            View::Image(file) => Some(file.describe()),
            _ => None,
        }
    }

    /// The id of the image the viewer shows, if one is.
    #[cfg(test)]
    pub fn image_id(&self) -> Option<u64> {
        match &self.view {
            View::Image(file) => Some(file.image.id),
            _ => None,
        }
    }

    /// Whether rendering its Markdown has begun.
    #[cfg(test)]
    pub fn has_markdown(&self) -> bool {
        self.opened()
            .is_some_and(|text| matches!(text.shown, Shown::Markdown(Some(_))))
    }

    #[cfg(test)]
    pub fn is_previewing(&self) -> bool {
        self.opened()
            .is_some_and(|text| !matches!(text.shown, Shown::Source))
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
        if self.checking || self.saving_now > 0 || self.moving {
            self.check_again = true;
            return;
        }
        self.checking = true;
        let path = self.path.clone();
        let window = self.window;
        if let Some(format) = self.image {
            cx.spawn(async move |this, cx| {
                let read = cx
                    .background_spawn(async move { preview::read_image(&path, format) })
                    .await;
                let _ = window.update(cx, |_, _, cx| {
                    this.update(cx, |this, cx| this.image_read(read, cx))
                });
            })
            .detach();
            return;
        }
        let saves = self.saves;
        cx.spawn(async move |this, cx| {
            let read = cx.background_spawn(async move { read(&path) }).await;
            let _ = window.update(cx, |_, window, cx| {
                this.update(cx, |this, cx| this.disk_read(read, saves, window, cx))
            });
        })
        .detach();
    }

    fn disk_read(
        &mut self,
        read: Result<Option<OnDisk>, SharedString>,
        saves: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.checking = false;
        if saves != self.saves {
            // A save started while this was read, so it may be the file from
            // before the save.
            self.check_disk(cx);
            return;
        }
        match (&mut self.view, read) {
            // A file that vanished while opening.
            (View::Loading, Ok(None)) => {
                self.view = View::Unsupported("It doesn't exist anymore.".into());
            }
            (View::Loading | View::Unsupported(_), Ok(Some(file))) => self.show(file, window, cx),
            (View::Loading | View::Unsupported(_), Err(reason)) => {
                self.view = View::Unsupported(reason)
            }
            (View::Unsupported(_), Ok(None)) => {}
            (View::Ready(text), Ok(None)) => {
                self.disk = Disk::Deleted;
                text.take_disk = false;
            }
            (View::Ready(text), Ok(Some(file))) => {
                self.disk = text.read_again(file, window, cx);
            }
            // It may come back, such as once a write that replaces it is
            // done. Until then, saving asks first.
            (View::Ready(text), Err(reason)) => {
                self.disk = Disk::Unreadable(reason);
                text.take_disk = false;
            }
            // Images are read by `image_read`.
            (View::Image(_), _) => {}
        }
        cx.emit(EditorEvent::Changed);
        cx.notify();
        if std::mem::take(&mut self.check_again) {
            self.check_disk(cx);
        }
    }

    /// An image was read: it's shown, or what happened to it said.
    fn image_read(
        &mut self,
        read: Result<Option<ImageFile>, SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.checking = false;
        let shown = matches!(self.view, View::Image(_));
        match read {
            Ok(Some(file)) => {
                let same = matches!(&self.view, View::Image(old) if old.hash == file.hash);
                if !same {
                    // The old picture isn't shown anymore.
                    preview::release(cx.entity_id().as_u64(), cx);
                    self.view = View::Image(file);
                }
                self.disk = Disk::Same;
            }
            // The last picture stays, with a note, until it's back.
            Ok(None) if shown => self.disk = Disk::Deleted,
            Ok(None) => self.view = View::Unsupported("It doesn't exist anymore.".into()),
            Err(reason) if shown => self.disk = Disk::Unreadable(reason),
            Err(reason) => self.view = View::Unsupported(reason),
        }
        cx.emit(EditorEvent::Changed);
        cx.notify();
        if std::mem::take(&mut self.check_again) {
            self.check_disk(cx);
        }
    }

    /// Switches a Markdown or SVG file between its text and its rendered
    /// view. The text stays open underneath: edits, undo and Save carry on.
    pub fn toggle_preview(
        &mut self,
        _: &TogglePreview,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(kind) = preview::Kind::of(&self.path) else {
            return;
        };
        let View::Ready(text) = &mut self.view else {
            return;
        };
        match text.shown {
            Shown::Source => {
                text.shown = match kind {
                    preview::Kind::Markdown => {
                        let text = text.state.read(cx).text().to_string();
                        Shown::Markdown(Some(cx.new(|cx| TextViewState::markdown(&text, cx))))
                    }
                    preview::Kind::Svg => Shown::Svg(None),
                };
            }
            Shown::Markdown(_) | Shown::Svg(_) => text.show_source(cx),
        }
        let focus = self.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn show(&mut self, file: OnDisk, window: &mut Window, cx: &mut Context<Self>) {
        let language = language_of(&self.path);
        let text = file.contents.text.clone();
        let state = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(language)
                // Lines kept in view past the cursor or Find's match. The
                // library's own choice, but it keeps none in a short window,
                // where the sideways scrollbar then covers the line.
                .cursor_surrounding_lines(Some(3))
                .default_value(text);
            // Code isn't wrapped, as in other editors.
            state.set_soft_wrap(false, window, cx);
            state
        });
        let subscriptions = [
            cx.observe(&state, |this, state, cx| {
                let Some(text) = this.opened_mut() else {
                    return;
                };
                // Next always changes the editor, even with nowhere to go.
                let clicked = text.find_clicked.take();
                if clicked.is_some_and(|was| was == find_settings(state.read(cx))) {
                    text.find_moved();
                    cx.notify();
                }
                text.marks.update(&state, cx);
            }),
            // Marks keep the colour they were made in.
            cx.observe_global::<Theme>({
                let state = state.downgrade();
                move |this, cx| {
                    if let (Some(text), Some(state)) = (this.opened_mut(), state.upgrade()) {
                        text.marks.edited(&state, cx);
                    }
                }
            }),
            cx.subscribe(&state, |this, state, event, cx| {
                if let InputEvent::Change = event
                    && let Some(text) = this.opened_mut()
                {
                    let dirty = text.saved != *state.read(cx).text();
                    if dirty != text.dirty {
                        text.dirty = dirty;
                        cx.emit(EditorEvent::Changed);
                        cx.notify();
                    }
                }
            }),
            // The buffer holds `\n` line breaks only, whatever a paste or a
            // drop brought in: the library's line ends after a `\r`, so one
            // left in would split lines oddly, and saving would double it.
            cx.subscribe_in(
                &state,
                window,
                |this, state, event: &InputEditsEvent, window, cx| {
                    if let Some(text) = this.opened_mut() {
                        text.marks.edited(state, cx);
                    }
                    let brought_crlf = event.edits().iter().any(|(edit, text)| {
                        let start = text.floor_char_boundary(edit.start_byte.saturating_sub(1));
                        let end = text.ceil_char_boundary((edit.new_end_byte + 1).min(text.len()));
                        has_crlf(text.slice(start..end).bytes())
                    });
                    if brought_crlf {
                        state.update(cx, |state, cx| plain_line_breaks(state, window, cx));
                    }
                },
            ),
        ];
        if self.focus_handle.is_focused(window) {
            state.read(cx).focus_handle(cx).focus(window, cx);
        }
        if let Some((line, at)) = self.go_to.take() {
            select_in(&state, line, at, window, cx);
        }
        self.disk = Disk::Same;
        self.view = View::Ready(Box::new(Text {
            shown: Shown::Source,
            saved: state.read(cx).text().clone(),
            dirty: false,
            format: file.contents.format,
            known: file.hash,
            permissions: file.permissions,
            take_disk: false,
            marks: FindMarks::new(&state, cx),
            reveal_tries: 0,
            find_clicked: None,
            _subscriptions: subscriptions,
            state,
        }));
    }

    /// Selects `at`, bytes in the `line`th line (from 0), scrolled into
    /// view, with the keyboard: what Find in Files opens. Before the text
    /// has loaded, it's done once it has. A preview shows the text.
    pub fn go_to(
        &mut self,
        line: usize,
        at: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.opened_mut() {
            Some(text) => {
                text.show_source(cx);
                select_in(&text.state, line, at, window, cx);
            }
            None => self.go_to = Some((line, at)),
        }
        cx.notify();
    }

    fn save_action(&mut self, _: &Save, _window: &mut Window, cx: &mut Context<Self>) {
        self.save(cx).detach();
    }

    /// Saves the file, asking first if it changed on disk since it was read,
    /// or can't be read back. Every save goes through here: Save, and the
    /// close and quit prompts. The disk is checked when the save happens,
    /// not only from the last file event, which may not have arrived yet.
    /// Resolves to whether the file was written; if not, the editor says
    /// why, or the user chose not to.
    pub fn save(&mut self, cx: &mut Context<Self>) -> Task<bool> {
        if self.moving {
            self.error =
                Some("The file is being moved. Save again once the move is finished.".into());
            cx.notify();
            return Task::ready(false);
        }
        if self.opened().is_none() {
            return Task::ready(true);
        }
        let before = self.saving.take();
        let save = cx
            .spawn(async move |this, cx| {
                if let Some(before) = before {
                    before.await;
                }
                Self::save_now(this, cx).await
            })
            .shared();
        self.saving = Some(save.clone());
        cx.spawn(async move |_, _| save.await)
    }

    async fn save_now(this: WeakEntity<Self>, cx: &mut AsyncApp) -> bool {
        let Ok(Some(job)) = this.update(cx, |this, cx| this.start_save(cx)) else {
            return false;
        };
        let result = Self::write_after_asking(&job, cx).await;
        this.update(cx, |this, cx| this.finish_save(job.text, result, cx))
            .unwrap_or(false)
    }

    fn start_save(&mut self, cx: &mut Context<Self>) -> Option<SaveJob> {
        let text = self.opened()?;
        let job = SaveJob {
            path: self.path.clone(),
            name: self.name(),
            text: text.state.read(cx).text().clone(),
            saved: text.saved.clone(),
            format: text.format.clone(),
            known: text.known,
            permissions: text.permissions.clone(),
            window: self.window,
        };
        self.saves += 1;
        self.saving_now += 1;
        Some(job)
    }

    /// Asks about the actual version written over, then checks it again
    /// after staging. This covers edits made while the prompt was open.
    async fn write_after_asking(job: &SaveJob, cx: &mut AsyncApp) -> Option<Result<(u64, Format)>> {
        let path = job.path.clone();
        let checked = cx
            .background_spawn(async move {
                let target = safe_write::resolve_link(&path)?;
                let version = DiskVersion::read(&target);
                anyhow::Ok((target, version))
            })
            .await;
        let (target, version) = match checked {
            Ok(checked) => checked,
            Err(error) => return Some(Err(error)),
        };
        let problem = match &version {
            DiskVersion::Missing => None,
            DiskVersion::Contents(hash) if *hash == job.known => None,
            DiskVersion::Contents(_) => Some((
                format!("{} changed on disk", job.name),
                "Saving replaces what's on disk with your version.".to_string(),
            )),
            DiskVersion::Unreadable { reason, .. } => Some((
                format!("{} can't be read back", job.name),
                format!("{reason} Saving replaces it with your version."),
            )),
        };
        if let Some((title, detail)) = problem {
            let answer = job
                .window
                .update(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        &title,
                        Some(&detail),
                        &["Save Anyway", "Cancel"],
                        cx,
                    )
                })
                .ok()?;
            if answer.await != Ok(0) {
                return None;
            }
        }
        let (path, text, saved, format, permissions) = (
            job.path.clone(),
            job.text.clone(),
            job.saved.clone(),
            job.format.clone(),
            job.permissions.clone(),
        );
        Some(cx.background_spawn(async move {
            let text = text.to_string();
            let saved = format.mixed.as_ref().map(|_| saved.to_string());
            let (bytes, format) = format.encode_since(&text, saved.as_deref());
            safe_write::write_checked(&target, &bytes, Some(&permissions), || {
                anyhow::ensure!(
                    safe_write::resolve_link(&path)? == target && DiskVersion::read(&target) == version,
                    "The file changed again during the save. Save again to review the latest version."
                );
                Ok(())
            })?;
            Ok((hash(&bytes), format))
        }).await)
    }

    fn finish_save(
        &mut self,
        text: Rope,
        result: Option<Result<(u64, Format)>>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.saving_now -= 1;
        let saved = match result {
            None => false,
            Some(Ok((hash, format))) => {
                if let Some(open) = self.opened_mut() {
                    // Typing during the save is still an edit.
                    open.dirty = *open.state.read(cx).text() != text;
                    open.saved = text;
                    open.known = hash;
                    open.format = format;
                }
                self.disk = Disk::Same;
                self.error = None;
                true
            }
            Some(Err(error)) => {
                log::warn!(
                    "couldn't save {}: {error:#}",
                    crate::paths::display(&self.path)
                );
                self.error = Some(format!("Couldn't save: {error:#}").into());
                self.check_again = true;
                false
            }
        };
        cx.emit(EditorEvent::Changed);
        cx.notify();
        if std::mem::take(&mut self.check_again) {
            self.check_disk(cx);
        }
        saved
    }

    /// Throws away the edits for what's on disk, once it's read. If it
    /// can't be, the edits stay, and still count as edits.
    pub(crate) fn take_disk_version(&mut self, cx: &mut Context<Self>) {
        if let Some(text) = self.opened_mut() {
            text.take_disk = true;
        }
        self.check_disk(cx);
    }

    /// Keeps the edits over the newer file on disk; saving then replaces it
    /// without asking again.
    fn keep_mine(&mut self, cx: &mut Context<Self>) {
        if let (Disk::Changed(hash), View::Ready(text)) = (&self.disk, &mut self.view) {
            text.known = *hash;
        }
        self.disk = Disk::Same;
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    pub fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::paths::display(&self.path))
    }

    pub fn can_move(&self) -> bool {
        !self.moving
            && self
                .saving
                .as_ref()
                .is_none_or(|save| save.peek().is_some())
    }

    pub fn set_moving(&mut self, moving: bool, cx: &mut Context<Self>) {
        self.moving = moving;
        if !moving && std::mem::take(&mut self.check_again) {
            self.check_disk(cx);
        }
    }

    /// The file, or a folder above it, was renamed in Heatblast: the tab
    /// follows it, edits and all, coloured for its new name.
    pub fn moved_to(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.real_path = fs::canonicalize(&path).ok();
        self.path = path;
        self.saves += 1;
        if let View::Ready(text) = &mut self.view {
            text.renamed(&self.path, cx);
        }
        // A read of the old name may be under way; this one comes after.
        self.check_disk(cx);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }
}

impl Text {
    /// The file on disk was read again: takes it, unless that would lose
    /// edits. Returns how it compares with what's here now.
    fn read_again(
        &mut self,
        file: OnDisk,
        window: &mut Window,
        cx: &mut Context<FileEditor>,
    ) -> Disk {
        let take = std::mem::take(&mut self.take_disk);
        if self.known == file.hash && !take {
            return Disk::Same;
        }
        if take || !self.dirty {
            self.replace(file.contents.text.clone(), window, cx);
        } else if *self.state.read(cx).text() != file.contents.text {
            return Disk::Changed(file.hash);
        }
        self.saved = self.state.read(cx).text().clone();
        self.dirty = false;
        self.known = file.hash;
        self.format = file.contents.format;
        self.permissions = file.permissions;
        Disk::Same
    }

    /// Takes the text on disk, keeping each cursor's line and column and the
    /// scroll position, as an agent's edit shouldn't throw you elsewhere.
    /// It's one edit, so Undo brings back what was there.
    fn replace(&self, text: String, window: &mut Window, cx: &mut Context<FileEditor>) {
        self.state.update(cx, |state, cx| {
            let old = state.text();
            let selections: Vec<_> = state
                .selections()
                .into_iter()
                .map(|(range, reversed)| {
                    (
                        old.offset_to_point(range.start),
                        old.offset_to_point(range.end),
                        reversed,
                    )
                })
                .collect();
            let scroll = state.scroll_offset();
            state.replace_all(text, window, cx);
            let new = state.text();
            let selections = selections
                .into_iter()
                .map(|(start, end, reversed)| {
                    (offset_at(new, start)..offset_at(new, end), reversed)
                })
                .collect();
            state.set_selections(selections, cx);
            state.set_scroll_offset(scroll, cx);
        });
    }

    /// Shows the text, not what it renders as, whose images are let go.
    fn show_source(&mut self, cx: &mut Context<FileEditor>) {
        if !matches!(self.shown, Shown::Source) {
            preview::release(cx.entity_id().as_u64(), cx);
            self.shown = Shown::Source;
        }
    }

    /// The file is called `path` now: colours it for that, and renders it as
    /// that, once it's next drawn, if it's shown rendered. With nothing to
    /// render, its text again.
    fn renamed(&mut self, path: &Path, cx: &mut Context<FileEditor>) {
        let kind = preview::Kind::of(path);
        let stays = matches!(
            (&self.shown, kind),
            (Shown::Source, _)
                | (Shown::Markdown(_), Some(preview::Kind::Markdown))
                | (Shown::Svg(_), Some(preview::Kind::Svg))
        );
        if !stays {
            self.show_source(cx);
            self.shown = match kind {
                Some(preview::Kind::Markdown) => Shown::Markdown(None),
                Some(preview::Kind::Svg) => Shown::Svg(None),
                None => Shown::Source,
            };
        }
        let language = language_of(path);
        if self.state.read(cx).language_name() != language {
            self.state
                .update(cx, |state, cx| state.set_highlighter(language, cx));
        }
    }

    /// What the text renders as, or `None` while the text itself is shown.
    fn render_preview(
        &mut self,
        path: &Path,
        focus: &FocusHandle,
        window: &mut Window,
        cx: &mut Context<FileEditor>,
    ) -> Option<gpui::AnyElement> {
        let text = || self.state.read(cx).text().to_string();
        let owner = cx.entity_id().as_u64();
        match &mut self.shown {
            Shown::Source => None,
            Shown::Markdown(markdown) => {
                let text = text();
                let folder = path.parent().map(Path::to_path_buf).unwrap_or_default();
                let markdown = match markdown {
                    Some(markdown) => markdown,
                    None => {
                        let drawn = cx.new(|cx| TextViewState::markdown(&text, cx));
                        // It takes the keyboard from the tab, after this
                        // frame: a change during it isn't drawn.
                        if focus.is_focused(window) {
                            let focus = drawn.read(cx).focus_handle().clone();
                            window.defer(cx, move |window, cx| window.focus(&focus, cx));
                        }
                        markdown.insert(drawn)
                    }
                };
                markdown.update(cx, |markdown, cx| markdown.set_text(&text, cx));
                let preview = div()
                    .size_full()
                    .track_focus(focus)
                    .debug_selector(|| "markdown-preview".into())
                    // Before the text view does it, which would trim the
                    // indentation of selected code too.
                    .capture_action(|_: &Copy, window, cx| {
                        let text = gpui_base::TextSelection::selected_text(window, cx);
                        let text = text.trim_start_matches('\n').trim_end();
                        if !text.is_empty() {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
                            cx.stop_propagation();
                        }
                    })
                    // What turns the mouse's presses and drags into a
                    // selection. It belongs before the text it selects.
                    .child(gpui_base::TextSelectionLayer)
                    .child(
                        TextView::new(markdown)
                            .selectable(true)
                            .scrollable(true)
                            .image_source(move |uri| preview::markdown_image(&folder, owner, uri))
                            .size_full()
                            .px_8()
                            .py_6(),
                    )
                    // The layer hears the whole window's mouse: a drag from
                    // elsewhere, such as a sidebar's edge, selects nothing.
                    .contain_text_selection("markdown-selection");
                Some(preview.into_any_element())
            }
            Shown::Svg(drawn) => {
                let text = text();
                let key = hash(text.as_bytes());
                let image = match drawn {
                    Some((hash, image)) if *hash == key => image.clone(),
                    old => {
                        // The picture of the text before isn't shown anymore.
                        if old.is_some() {
                            preview::release(owner, cx);
                        }
                        let image = Arc::new(gpui::Image::from_bytes(
                            gpui::ImageFormat::Svg,
                            text.into_bytes(),
                        ));
                        *old = Some((key, image.clone()));
                        image
                    }
                };
                Some(picture(focus, preview::tracked_image(image, owner)))
            }
        }
    }
}

/// The editor's name for the language `path` is in.
fn language_of(path: &Path) -> &'static str {
    Language::for_path(path)
        .map(Language::name)
        .unwrap_or("text")
}

/// Whether `bytes` hold a Windows line break.
fn has_crlf(bytes: impl Iterator<Item = u8>) -> bool {
    let mut previous = 0;
    for byte in bytes {
        if previous == b'\r' && byte == b'\n' {
            return true;
        }
        previous = byte;
    }
    false
}

/// Turns every `\r\n` in the buffer into `\n`, as one edit, keeping the
/// cursors and the scroll position.
fn plain_line_breaks(state: &mut EditorState, window: &mut Window, cx: &mut Context<EditorState>) {
    let text = state.text().to_string();
    let breaks: Vec<usize> = text.match_indices("\r\n").map(|(ix, _)| ix).collect();
    if breaks.is_empty() {
        return;
    }
    // Each offset moves back by the `\r`s taken out before it.
    let moved = |offset: usize| offset - breaks.partition_point(|&ix| ix < offset);
    let selections = state
        .selections()
        .into_iter()
        .map(|(range, reversed)| (moved(range.start)..moved(range.end), reversed))
        .collect();
    let scroll = state.scroll_offset();
    state.replace_all(text.replace("\r\n", "\n"), window, cx);
    state.set_selections(selections, cx);
    state.set_scroll_offset(scroll, cx);
}

impl Render for FileEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
        let disk_banner = match &self.disk {
            Disk::Same => None,
            Disk::Changed(_) => Some(
                banner("This file changed on disk, and you have edits here.".into())
                    .text_color(theme::yellow())
                    .child(
                        link_button("take-disk", "Use the file on disk")
                            .on_click(cx.listener(|this, _, _, cx| this.take_disk_version(cx))),
                    )
                    .child(
                        link_button("keep-mine", "Keep mine")
                            .on_click(cx.listener(|this, _, _, cx| this.keep_mine(cx))),
                    ),
            ),
            Disk::Deleted => Some(
                banner(if matches!(self.view, View::Image(_)) {
                    "This file was deleted.".into()
                } else {
                    "This file was deleted. Saving puts it back.".into()
                })
                .text_color(theme::muted()),
            ),
            Disk::Unreadable(reason) => Some(
                banner(
                    format!(
                        "This file can't be read back. {reason} Saving asks before replacing it."
                    )
                    .into(),
                )
                .text_color(theme::yellow()),
            ),
        };
        let error = self
            .error
            .clone()
            .map(|error| banner(error).text_color(theme::red()));

        // A file with a rendered view says how to get to it, and back.
        let toggle = self
            .opened()
            .filter(|_| preview::Kind::of(&self.path).is_some())
            .map(|text| match text.shown {
                Shown::Source => "Open Preview",
                Shown::Markdown(_) | Shown::Svg(_) => "Show Source",
            });
        let body = match &mut self.view {
            View::Loading => div()
                .size_full()
                .track_focus(&self.focus_handle)
                .into_any_element(),
            View::Unsupported(reason) => {
                let (path, reason) = (self.path.clone(), reason.clone());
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
                    .child(reason)
                    .child(
                        link_button("open-elsewhere", "Open in its default app")
                            .on_click(move |_, _, cx| cx.open_with_system(&path)),
                    )
                    .into_any_element()
            }
            View::Ready(text) => text
                .render_preview(&self.path, &self.focus_handle, window, cx)
                .unwrap_or_else(|| {
                    let state = text.state.clone();
                    div()
                        .relative()
                        .size_full()
                        .capture_action(cx.listener({
                            let state = state.clone();
                            move |this, _: &gpui_component::input::Enter, window, cx| {
                                // In the text, it's a new line.
                                if !state.read(cx).focus_handle(cx).is_focused(window)
                                    && let Some(text) = this.opened_mut()
                                {
                                    text.find_moved();
                                }
                            }
                        }))
                        .child(Editor::new(&state).bordered(false).size_full())
                        // After the editor, which sets its colours when drawn.
                        .when(state.read(cx).search_session().is_active(), |el| {
                            el.child(Self::find_layer(state.clone(), cx))
                        })
                        .into_any_element()
                }),
            View::Image(file) => div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().flex_1().min_h_0().child(picture(
                    &self.focus_handle,
                    preview::tracked_image(file.image.clone(), cx.entity_id().as_u64()),
                )))
                .child(
                    div()
                        .flex_none()
                        .px_4()
                        .py_1()
                        .border_t_1()
                        .border_color(theme::border())
                        .text_xs()
                        .text_color(theme::muted())
                        .child(file.describe()),
                )
                .into_any_element(),
        };
        let toggle = toggle.map(|label| {
            let label = format!("{label}  {}", preview_shortcut());
            div()
                .flex_none()
                .flex()
                .justify_end()
                .px_2()
                .py_0p5()
                .border_b_1()
                .border_color(theme::border())
                .text_xs()
                .child(
                    div()
                        .id("toggle-preview")
                        .px_2()
                        .rounded_md()
                        .cursor_pointer()
                        .text_color(theme::muted())
                        .hover(|s| s.bg(theme::hover()).text_color(theme::text()))
                        .child(label)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_preview(&TogglePreview, window, cx)
                        })),
                )
        });

        div()
            .key_context(CONTEXT)
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::app_bg())
            .text_sm()
            .on_action(cx.listener(Self::save_action))
            .on_action(cx.listener(Self::toggle_preview))
            .children(disk_banner)
            .children(error)
            .children(toggle)
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// An image fitted to the space it has, never enlarged past its own size,
/// on a dark ground, which most icons and screenshots read well on.
fn picture(focus: &FocusHandle, image: ImageSource) -> gpui::AnyElement {
    div()
        .debug_selector(|| "picture-frame".into())
        .relative()
        .size_full()
        .track_focus(focus)
        .child(
            // Both are placed, not laid out: otherwise GPUI gives the
            // image's box the image's shape, as wide as the tab, and a tall
            // one's reaches past the bottom, taking the image with it.
            div().absolute().inset_6().child(
                img(image)
                    .debug_selector(|| "picture".into())
                    .absolute()
                    .size_full()
                    .object_fit(ObjectFit::ScaleDown)
                    // A file named like an image that isn't one, or is cut
                    // short.
                    .with_fallback(|| {
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(theme::muted())
                            .child("Couldn't show this image: it may be damaged.")
                            .into_any_element()
                    }),
            ),
        )
        .into_any_element()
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Format {
    /// The line ending for newly inserted lines.
    crlf: bool,
    bom: bool,
    /// Per-line endings are needed only if the disk has both styles.
    mixed: Option<Arc<[bool]>>,
}

impl Format {
    #[cfg(test)]
    fn encode(&self, text: &str) -> Vec<u8> {
        self.encode_since(text, Some(text)).0
    }

    fn encode_since(&self, text: &str, saved: Option<&str>) -> (Vec<u8>, Self) {
        let normalized: Cow<'_, str> = if text.contains("\r\n") {
            text.replace("\r\n", "\n").into()
        } else {
            text.into()
        };
        let mut bytes = Vec::with_capacity(normalized.len() + 3);
        if self.bom {
            bytes.extend_from_slice("\u{feff}".as_bytes());
        }
        let (Some(old_endings), Some(saved)) = (&self.mixed, saved) else {
            if self.crlf {
                bytes.extend_from_slice(normalized.replace('\n', "\r\n").as_bytes());
            } else {
                bytes.extend_from_slice(normalized.as_bytes());
            }
            return (bytes, self.clone());
        };
        let mut endings = vec![self.crlf; normalized.bytes().filter(|&b| b == b'\n').count()];
        // The endings are of the saved text's lines, but a mismatch can never
        // be a crash: it falls back to matching lines, which checks each.
        if saved == normalized && old_endings.len() == endings.len() {
            endings.copy_from_slice(old_endings);
        } else {
            // Lines are split at `\n` only, as the endings are counted:
            // `similar`'s own line split also breaks at a lone `\r`, which
            // would pair the endings with the wrong lines.
            let old_lines: Vec<&str> = saved.split_inclusive('\n').collect();
            let new_lines: Vec<&str> = normalized.split_inclusive('\n').collect();
            let diff = similar::TextDiff::configure()
                .timeout(Duration::from_millis(75))
                .diff_slices(&old_lines, &new_lines);
            for operation in diff.ops() {
                for (old, new) in operation.old_range().zip(operation.new_range()) {
                    if let (Some(&style), Some(ending)) =
                        (old_endings.get(old), endings.get_mut(new))
                    {
                        *ending = style;
                    }
                }
            }
        }
        for (ix, line) in normalized.split_inclusive('\n').enumerate() {
            if let Some(content) = line.strip_suffix('\n') {
                bytes.extend_from_slice(content.as_bytes());
                let crlf = endings.get(ix).copied().unwrap_or(self.crlf);
                bytes.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
            } else {
                bytes.extend_from_slice(line.as_bytes());
            }
        }
        let crlf = endings.iter().filter(|&&style| style).count();
        let format = Self {
            crlf: if endings.is_empty() {
                self.crlf
            } else {
                crlf > endings.len() - crlf
            },
            bom: self.bom,
            mixed: (crlf > 0 && crlf < endings.len()).then(|| endings.into()),
        };
        (bytes, format)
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
        if text::looks_binary(&bytes) {
            return Err("It's a binary file.".into());
        }
        let mut text = String::from_utf8(bytes).map_err(|_| "It isn't UTF-8 text.")?;
        let bom = text.starts_with('\u{feff}');
        if bom {
            text.drain(..'\u{feff}'.len_utf8());
        }
        let endings: Vec<bool> = text
            .split_inclusive('\n')
            .filter(|line| line.ends_with('\n'))
            .map(|line| line.ends_with("\r\n"))
            .collect();
        let crlf = endings.iter().filter(|&&style| style).count();
        let lf = endings.len() - crlf;
        if crlf > 0 {
            text = text.replace("\r\n", "\n");
        }
        // A `\r` anywhere else is kept as it is, but one just before a
        // Windows line break (`\r\r\n`, from text written through a
        // text-mode stream twice) would leave `\r\n` in a buffer that holds
        // only `\n` breaks, and saving would turn it into a line break and
        // drop a byte. Such files aren't opened, as text that isn't UTF-8
        // isn't, rather than saved changed.
        if text.contains("\r\n") {
            return Err(
                "It has a stray carriage return before a line break, which saving here would change."
                    .into(),
            );
        }
        Ok(Contents {
            text,
            format: Format {
                crlf: crlf > lf,
                bom,
                mixed: (crlf > 0 && lf > 0).then(|| endings.into()),
            },
        })
    }
}

/// A file as read from disk.
#[derive(Debug)]
struct OnDisk {
    contents: Contents,
    /// A hash of its bytes, to tell whether it's changed since.
    hash: u64,
    permissions: fs::Permissions,
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[derive(PartialEq, Eq)]
enum DiskVersion {
    Missing,
    Contents(u64),
    Unreadable {
        reason: SharedString,
        metadata: Option<(u64, Option<SystemTime>)>,
    },
}

impl DiskVersion {
    fn read(path: &Path) -> Self {
        match read_bytes(path) {
            Ok(None) => Self::Missing,
            Ok(Some((bytes, _))) => Self::Contents(hash(&bytes)),
            Err(reason) => Self::Unreadable {
                reason,
                metadata: fs::symlink_metadata(path)
                    .ok()
                    .map(|m| (m.len(), m.modified().ok())),
            },
        }
    }
}

/// The file's contents, or `None` if it isn't there.
fn read(path: &Path) -> Result<Option<OnDisk>, SharedString> {
    let Some((bytes, metadata)) = read_bytes(path)? else {
        return Ok(None);
    };
    let hash = hash(&bytes);
    Ok(Some(OnDisk {
        contents: Contents::decode(bytes)?,
        hash,
        permissions: metadata.permissions(),
    }))
}

/// The bytes of the file at `path`, or `None` if there's none. Only a
/// regular file is read, and only up to [`MAX_BYTES`]: a named pipe would
/// hold the read until something wrote to it, and a file that grows while
/// it's read stops at the limit.
fn read_bytes(path: &Path) -> Result<Option<(Vec<u8>, fs::Metadata)>, SharedString> {
    let failed = |error: std::io::Error| SharedString::from(format!("Couldn't read it: {error}."));
    let too_big = |len: u64| -> SharedString {
        format!("At {:.1} MB, it's too big to edit here.", len as f64 / 1e6).into()
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        // Opening a named pipe waits for a writer unless it doesn't block.
        // A regular file reads the same either way.
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) if path.is_dir() => return Err("It's a folder.".into()),
        Err(error) => return Err(failed(error)),
    };
    let metadata = file.metadata().map_err(failed)?;
    if metadata.is_dir() {
        return Err("It's a folder.".into());
    }
    if !metadata.is_file() {
        return Err("It isn't a regular file.".into());
    }
    if metadata.len() > MAX_BYTES {
        return Err(too_big(metadata.len()));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(too_big(bytes.len() as u64));
    }
    Ok(Some((bytes, metadata)))
}

/// Where `point` falls in `text`: kept within its line and off the middle
/// of a character, or the end when the text has fewer lines.
fn offset_at(text: &Rope, point: Point) -> usize {
    if point.row >= text.lines_len() {
        return text.len();
    }
    let start = text.line_start_offset(point.row);
    let end = start + text.line_len(point.row);
    text.floor_char_boundary((start + point.column).min(end))
}

/// Selects `at`, bytes in the `line`th line, in `state`, putting the cursor
/// there first so it scrolls into view. A line or bytes past the end, from a
/// file changed since it was searched, are kept inside it.
fn select_in(
    state: &Entity<EditorState>,
    line: usize,
    at: std::ops::Range<usize>,
    window: &mut Window,
    cx: &mut App,
) {
    state.update(cx, |state, cx| {
        let text = state.text().clone();
        let line = line.min(text.lines_len().saturating_sub(1));
        let start = text.line_start_offset(line);
        let len = text.line_len(line);
        let clamp = |offset: usize| {
            let mut offset = start + offset.min(len);
            while offset > start && !text.is_char_boundary(offset) {
                offset -= 1;
            }
            offset
        };
        let (from, to) = (clamp(at.start), clamp(at.end));
        let column = text.slice(start..from).chars().count() as u32;
        state.set_cursor_position(
            gpui_component::input::Position::new(line as u32, column),
            window,
            cx,
        );
        state.set_selections(vec![(from..to, false)], cx);
    });
}

/// Find's matches in a file, drawn in our colours. The library draws them in
/// the selection's, the current one as it is and the rest a little greyer, so
/// they were hard to see and which one was current couldn't be told. It has
/// no colours for them, so its own are hidden ([`FileEditor::find_layer`])
/// while these are shown.
///
/// Each layer is set only when it changes, as a file can have hundreds of
/// thousands of matches and Next moves only the current one.
struct FindMarks {
    /// Every match. The layers below go over it, in this order.
    matches: RangeDecorationCollection,
    current: RangeDecorationCollection,
    selected: RangeDecorationCollection,
    /// The current match's text, to be read on its bright fill.
    current_text: TextDecorationCollection,
    /// What's marked now, or `None` after an edit, which may have moved or
    /// dropped some.
    shown: Option<Found>,
    /// How many times every match was marked, for tests.
    #[cfg(test)]
    matches_set: usize,
}

/// What Find has to show in a file.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Found {
    pub(crate) matches: Rc<Vec<std::ops::Range<usize>>>,
    pub(crate) current: Option<std::ops::Range<usize>>,
    /// What's selected, but for the current match itself: Find opened on a
    /// selected word starts there, and it should look current.
    pub(crate) selected: Vec<std::ops::Range<usize>>,
}

impl Found {
    pub(crate) fn of(state: &EditorState) -> Self {
        let search = state.search_session();
        if !search.is_active() {
            return Self::default();
        }
        let matches = search.matcher.matched_ranges();
        let current = search.matcher.current();
        let current = current.and_then(|ix| matches.get(ix)).cloned();
        let selected = state
            .selections()
            .into_iter()
            .map(|(range, _)| range)
            .filter(|range| !range.is_empty() && Some(range) != current.as_ref())
            .collect();
        Self {
            matches,
            current,
            selected,
        }
    }
}

impl FindMarks {
    fn new(state: &Entity<EditorState>, cx: &mut App) -> Self {
        state.update(cx, |state, cx| Self {
            matches: state.create_range_decorations_collection(Vec::new(), cx),
            current: state.create_range_decorations_collection(Vec::new(), cx),
            selected: state.create_range_decorations_collection(Vec::new(), cx),
            current_text: state.create_decorations_collection(Vec::new(), cx),
            shown: Some(Found::default()),
            #[cfg(test)]
            matches_set: 0,
        })
    }

    /// Marks what's found now. Only what's changed: marking is a change of
    /// `state` too, which this follows, so it would go on forever.
    fn update(&mut self, state: &Entity<EditorState>, cx: &mut App) {
        let now = Found::of(state.read(cx));
        let was = self.shown.replace(now.clone());
        let fill = |ranges: &[std::ops::Range<usize>], color| {
            let fill = |range: &std::ops::Range<usize>| {
                RangeDecoration::new(range.clone())
                    .with_style(RangeDecorationStyle::Fill)
                    .with_color(color)
            };
            ranges.iter().map(fill).collect::<Vec<_>>()
        };
        // The same list, not only an equal one, unless it was searched again.
        let same_matches =
            |was: &Found| Rc::ptr_eq(&was.matches, &now.matches) || was.matches == now.matches;
        if !was.as_ref().is_some_and(same_matches) {
            #[cfg(test)]
            {
                self.matches_set += 1;
            }
            self.matches
                .set(fill(&now.matches, theme::find_match()), cx);
        }
        if was.as_ref().is_none_or(|was| was.current != now.current) {
            let current = now.current.as_slice();
            self.current
                .set(fill(current, theme::editor_find_current()), cx);
            let style = gpui::HighlightStyle {
                color: Some(theme::editor_find_current_text()),
                ..Default::default()
            };
            let text = |range: &std::ops::Range<usize>| TextDecoration::new(range.clone(), style);
            self.current_text
                .set(current.iter().map(text).collect(), cx);
        }
        if was.is_none_or(|was| was.selected != now.selected) {
            self.selected
                .set(fill(&now.selected, theme::editor_find_selection()), cx);
        }
    }

    /// The text or the theme changed: marks again, even if the matches are
    /// where they were.
    fn edited(&mut self, state: &Entity<EditorState>, cx: &mut App) {
        if self.shown != Some(Found::default()) {
            self.shown = None;
        }
        self.update(state, cx);
    }
}

/// How far right to scroll a line, in a view `width` wide scrolled `scrolled`
/// right, to show all of `found` in it, or `None` if it shows already. As far
/// left as can be, for the text before it, with some room after it if it
/// fits with it.
fn reveal_sideways(
    found: std::ops::Range<gpui::Pixels>,
    scrolled: gpui::Pixels,
    width: gpui::Pixels,
) -> Option<gpui::Pixels> {
    if found.start >= scrolled && found.end <= scrolled + width {
        return None;
    }
    let spare = (width - (found.end - found.start)).max(px(0.));
    let room = px(40.).min(spare / 2.);
    let to = found.end + room - width;
    // One wider than the view shows its start.
    Some(to.min(found.start - room).max(px(0.)))
}

/// What Find is set to: the text, Match Case, Whole Word, and whether it's to
/// replace. A click in its bar that changes the editor but none of these was
/// on Next, Previous or Replace; the library doesn't say which button it was.
type FindSettings = (String, bool, bool, bool);

fn find_settings(state: &EditorState) -> FindSettings {
    let search = state.search_session();
    (
        search.query.clone(),
        search.case_insensitive,
        search.is_whole_word(),
        search.replace_mode,
    )
}

impl FileEditor {
    #[cfg(test)]
    pub(crate) fn matches_set(&self) -> usize {
        self.opened().map_or(0, |text| text.marks.matches_set)
    }
}

impl Text {
    /// Find moved to a match, or was asked to by Enter.
    fn find_moved(&mut self) {
        // Once usually. In a very long line, where the match is may only be
        // known near enough until it's in view.
        self.reveal_tries = 3;
    }

    /// How far right to scroll to show the match Find has just moved to. The
    /// library does this only for a line that was on screen before, and then
    /// only for one end of the match.
    fn reveal_match(&mut self, state: &EditorState) -> Option<gpui::Pixels> {
        if self.reveal_tries == 0 {
            return None;
        }
        self.reveal_tries -= 1;
        let to = Found::of(state).current.and_then(|range| {
            let (found, text) = (state.range_to_bounds(&range)?, state.text_bounds()?);
            let numbers = state.line_number_width();
            // `text` has moved with the scrolling, and starts with the numbers.
            let left = text.left() + numbers;
            reveal_sideways(
                found.left() - left..found.right() - left,
                -state.scroll_offset().x,
                text.size.width - numbers,
            )
        });
        if to.is_none() {
            self.reveal_tries = 0;
        }
        to
    }
}

impl FileEditor {
    /// What goes with the editor while Find is open. It draws nothing, and
    /// goes after the editor: it needs the text just laid out, and the
    /// editor sets its colours from the theme each time it's drawn.
    ///
    /// - Stops the editor painting its selection colour, which it also paints
    ///   over Find's matches: [`FindMarks`] has drawn both.
    /// - Shows all of a match Find moved to, by Enter ([`Text::find_moved`])
    ///   or a click in its bar ([`FindSettings`]).
    fn find_layer(state: Entity<EditorState>, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let editor = cx.entity().downgrade();
        let (this, bar) = (editor.clone(), state.clone());
        gpui::canvas(
            move |_, window, cx| {
                let theme = Theme::global(cx);
                let highlight = &theme.highlight_theme;
                let style = gpui_base::input::InputEditorStyle {
                    foreground: theme.foreground,
                    muted_foreground: theme.muted_foreground,
                    background: theme::app_bg(),
                    border: theme.border,
                    selection: gpui::transparent_black(),
                    caret: theme.caret,
                    highlight_styles: highlight.clone(),
                    editor_invisible: highlight.style.editor_invisible,
                    editor_active_line: highlight.style.editor_active_line,
                    editor_gutter_background: highlight.style.editor_gutter_background,
                    ..Default::default()
                };
                state.update(cx, |state, _| state.set_editor_style(style));
                let to = editor.update(cx, |this, cx| {
                    this.opened_mut()?.reveal_match(state.read(cx))
                });
                if let Ok(Some(x)) = to {
                    // After this frame: a change during it isn't drawn.
                    window.defer(cx, move |_, cx| {
                        state.update(cx, |state, cx| {
                            let y = state.scroll_y_f64();
                            state.set_scroll_offset(gpui::point(-x, px(y as f32)), cx);
                            state.set_scroll_y_f64(y, cx);
                        })
                    });
                }
            },
            // The bar keeps the mouse from what's behind it, so listen to the
            // window. Before the bar's buttons, which then move the match.
            move |bounds, _, window, _| {
                window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                    let in_bar = event.button == gpui::MouseButton::Left
                        && bounds.contains(&event.position)
                        && event.position.y < bar.read(cx).input_bounds().top();
                    if phase == gpui::DispatchPhase::Capture && in_bar {
                        let settings = find_settings(bar.read(cx));
                        this.update(cx, |this, _| {
                            if let Some(text) = this.opened_mut() {
                                text.find_clicked = Some(settings);
                            }
                        })
                        .ok();
                        // Only for what the click itself does, not a later
                        // blink of the cursor. The first runs before the
                        // editor's change is seen, the second after.
                        let this = this.clone();
                        cx.defer(move |cx| {
                            cx.defer(move |cx| {
                                this.update(cx, |this, _| {
                                    if let Some(text) = this.opened_mut() {
                                        text.find_clicked = None;
                                    }
                                })
                                .ok();
                            })
                        });
                    }
                });
            },
        )
        .absolute()
        .inset_0()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_match_is_scrolled_to_whole() {
        let reveal = |found: std::ops::Range<f32>, scrolled: f32| {
            reveal_sideways(px(found.start)..px(found.end), px(scrolled), px(400.))
                .map(|x| x / px(1.))
        };
        assert_eq!(reveal(10.0..50., 0.), None);
        assert_eq!(reveal(500.0..550., 300.), None);
        // Off to the right, and cut off there.
        assert_eq!(reveal(900.0..950., 0.), Some(590.));
        assert_eq!(reveal(380.0..420., 0.), Some(60.));
        // Off to the left: back to the line's start if it shows from there.
        assert_eq!(reveal(100.0..150., 500.), Some(0.));
        assert_eq!(reveal(480.0..520., 500.), Some(160.));
        // It only just fits: the room beside it gives way, not its ends.
        assert_eq!(reveal(1000.0..1390., 0.), Some(995.));
        assert_eq!(reveal(1000.0..1400., 0.), Some(1000.));
        // Too wide to show whole: from its start.
        assert_eq!(reveal(1000.0..1900., 0.), Some(1000.));
    }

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

    /// The editor finds the code inside Astro's markup by itself, apart from
    /// the review's highlighter, from the same queries. In a Markdown file's
    /// code fence it goes only as far as the markup.
    #[gpui::test]
    fn astro_is_coloured_in_the_editor(cx: &mut gpui::TestAppContext) {
        cx.update(init);
        let theme = cx.update(|cx| Theme::global(cx).highlight_theme.clone());
        let astro = crate::highlight::tests::ASTRO;
        for (language, text) in [
            ("astro", astro.to_string()),
            ("markdown", format!("```astro\n{astro}```\n")),
        ] {
            let mut highlighter = gpui_component::highlighter::SyntaxHighlighter::new(language);
            assert!(highlighter.update(None, &Rope::from(text.as_str()), None));
            let styles = highlighter.styles(&(0..text.len()), theme.as_ref());
            let has = |piece: &str, name: &str| {
                let look = highlight::CAPTURES
                    .iter()
                    .find(|capture| capture.name == name)
                    .unwrap()
                    .look;
                let color = look.style().color.unwrap().to_rgb();
                let at = text.find(piece).unwrap();
                let (range, style) = styles
                    .iter()
                    .find(|(range, _)| range.contains(&at))
                    .unwrap();
                let shown = style.color.map(gpui::Hsla::to_rgb);
                assert!(
                    shown.is_some_and(|c| (c.r - color.r).abs() < 0.01
                        && (c.g - color.g).abs() < 0.01
                        && (c.b - color.b).abs() < 0.01),
                    "{piece:?} isn't {name} in {language}: {range:?} is {shown:?}"
                );
            };
            has("<!-- a note", "comment");
            has("Card title", "constructor");
            has("title=", "attribute");
            has("li class", "tag");
            has("br>", "tag");
            if language == "markdown" {
                continue;
            }
            has("import", "keyword");
            has("\"wide\"", "string");
            has("/* a comment */", "comment");
            has("await", "keyword");
            has("\"none\"", "string");
            has("number", "type");
            has("color", "property");
        }
    }

    #[test]
    fn files_are_written_back_as_they_were() {
        for bytes in [
            &b"plain\nlines\n"[..],
            b"windows\r\nlines\r\n",
            b"\xef\xbb\xbfwith a byte order mark\r\n",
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
        // A pasted Windows line break is written once, not as `\r\r\n`.
        assert_eq!(crlf.format.encode("a\r\nb\n"), b"a\r\nb\r\n");

        // Mixed endings: the buffer holds LF, and existing lines retain their endings.
        let mixed = Contents::decode(b"one\r\ntwo\nthree\r\n".to_vec()).unwrap();
        assert_eq!(mixed.text, "one\ntwo\nthree\n");
        assert_eq!(mixed.format.encode(&mixed.text), b"one\r\ntwo\nthree\r\n");
        assert_eq!(
            mixed
                .format
                .encode_since("one\nTWO\nthree\nextra\n", Some(&mixed.text))
                .0,
            b"one\r\nTWO\nthree\r\nextra\r\n"
        );
        // Endings that don't fit the text are never a crash.
        let short = Format {
            mixed: Some(Arc::from([true].as_slice())),
            ..mixed.format.clone()
        };
        assert_eq!(
            short.encode_since("a\nb\n", Some("a\nb\n")).0,
            b"a\r\nb\r\n"
        );
        let mostly_lf = Contents::decode(b"one\ntwo\nthree\r\n".to_vec()).unwrap();
        assert_eq!(
            mostly_lf.format.encode(&mostly_lf.text),
            b"one\ntwo\nthree\r\n"
        );

        assert!(Contents::decode(b"PNG\0\0data".to_vec()).is_err());
        assert!(Contents::decode(b"caf\xe9".to_vec()).is_err());
    }

    /// Every byte string over `a`, `\r` and `\n` up to `len` long, each
    /// also with a byte order mark in front.
    fn line_ending_soup(len: usize) -> Vec<Vec<u8>> {
        let mut all = vec![Vec::new()];
        let mut last = vec![Vec::new()];
        for _ in 0..len {
            last = last
                .iter()
                .flat_map(|prefix: &Vec<u8>| {
                    b"a\r\n".map(|byte| [prefix.as_slice(), &[byte]].concat())
                })
                .collect();
            all.extend(last.iter().cloned());
        }
        let with_bom: Vec<Vec<u8>> = all
            .iter()
            .map(|bytes| ["\u{feff}".as_bytes(), bytes].concat())
            .collect();
        all.extend(with_bom);
        all
    }

    #[test]
    fn every_file_that_opens_saves_back_byte_for_byte() {
        // Was: `a\r\r\nb\r\n` opened, and saved as `a\r\nb\r\n`.
        assert!(Contents::decode(b"a\r\r\nb\r\n".to_vec()).is_err());
        for bytes in line_ending_soup(8) {
            let Ok(contents) = Contents::decode(bytes.clone()) else {
                // Only a `\r` just before a Windows line break is refused.
                assert!(bytes.windows(3).any(|w| w == b"\r\r\n"), "{bytes:?}");
                continue;
            };
            assert!(!contents.text.contains("\r\n"), "{bytes:?}");
            assert_eq!(contents.format.encode(&contents.text), bytes, "{bytes:?}");
            // A line added at the end leaves every other line's bytes alone,
            // lone `\r`s and mixed endings included.
            if bytes.ends_with(b"\n") || contents.text.is_empty() {
                let (added, _) = contents
                    .format
                    .encode_since(&format!("{}new\n", contents.text), Some(&contents.text));
                assert!(added.starts_with(&bytes), "{bytes:?} became {added:?}");
            }
        }
    }

    #[test]
    fn editing_a_line_keeps_the_others_endings_around_a_lone_cr() {
        // `similar` splits lines at a lone `\r` too; the endings must still
        // pair with the lines they came from.
        let file = b"p\rx\nq\r\nr\n";
        let contents = Contents::decode(file.to_vec()).unwrap();
        assert_eq!(contents.text, "p\rx\nq\nr\n");
        // Taking the `\r` out of the first line leaves `q`'s `\r\n` alone.
        let (bytes, _) = contents
            .format
            .encode_since("px\nq\nr\n", Some(&contents.text));
        assert_eq!(bytes, b"px\nq\r\nr\n");
    }

    #[test]
    fn only_text_files_of_a_sane_size_open() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&dir.path().join("missing")).unwrap().is_none());
        assert!(read(dir.path()).is_err());
        let big = dir.path().join("big.log");
        let file = fs::File::create(&big).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        assert!(read(&big).unwrap_err().contains("too big"));
        let text = dir.path().join("main.py");
        fs::write(&text, "print('hi')\n").unwrap();
        assert_eq!(read(&text).unwrap().unwrap().contents.text, "print('hi')\n");
        // A named pipe would hold the read until something wrote to it.
        #[cfg(unix)]
        {
            let pipe = dir.path().join("pipe");
            let made = std::process::Command::new("mkfifo").arg(&pipe).status();
            if made.is_ok_and(|status| status.success()) {
                assert!(read(&pipe).unwrap_err().contains("regular file"));
            }
        }
    }

    #[test]
    fn the_cursor_keeps_its_line_and_column() {
        let rope = |text: &str| Rope::from(text);
        let point = rope("one\ntwo\nthree\n").offset_to_point(6);
        assert_eq!((point.row, point.column), (1, 2));
        // A line added above moves the text, but the cursor stays put.
        assert_eq!(offset_at(&rope("zero\none\ntwo\n"), point), 7);
        // Kept within a shorter line, and within the text.
        assert_eq!(offset_at(&rope("one\nt\n"), Point::new(1, 2)), 5);
        assert_eq!(offset_at(&rope("one"), Point::new(5, 0)), 3);
        // Never inside a character.
        assert_eq!(offset_at(&rope("日本\n"), Point::new(0, 2)), 0);
        assert_eq!(rope("日本").offset_to_point(1), Point::new(0, 0));
    }

    #[test]
    fn the_theme_parses() {
        let config: ThemeConfig = serde_json::from_str(&theme_json()).unwrap();
        assert!(config.mode.is_dark());
        assert!(config.highlight.is_some());
    }
}
