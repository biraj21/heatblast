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
    AnyWindowHandle, App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, FocusHandle,
    Focusable, ImageSource, KeyBinding, ObjectFit, PromptLevel, SharedString, Subscription, Task,
    WeakEntity, Window, actions, div, img, prelude::*, px,
};
use gpui_component::highlighter::{GrammarConfig, LanguageRegistry};
use gpui_component::input::{Editor, EditorState, InputEditsEvent, InputEvent, Point};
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
    /// It can't be read back: it's grown too big, isn't text anymore, or
    /// can't be opened. Saving asks before replacing it.
    Unreadable,
}

enum View {
    Loading,
    Unsupported(SharedString),
    Ready(Entity<EditorState>),
    /// An image, shown, not edited.
    Image(ImageFile),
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
    /// The file on disk as last read or saved, or as accepted with "Keep
    /// mine", by a hash of its bytes. Saving over anything else asks first.
    known: Option<u64>,
    /// A newer file on disk that conflicts with the edits here.
    conflict: Option<u64>,
    /// The file's permissions when last read, for making it again if it's
    /// deleted.
    permissions: Option<fs::Permissions>,
    dirty: bool,
    disk: Disk,
    /// Why the file can't be read back, while `disk` is `Unreadable`.
    unreadable: Option<SharedString>,
    /// A save that failed, shown until the next one.
    error: Option<SharedString>,
    /// A check of the disk is under way; another was asked for meanwhile.
    checking: bool,
    check_again: bool,
    /// "Use the file on disk" was asked for: the next good read replaces
    /// the edits. Until then they're kept, and still count as edits.
    take_disk: bool,
    /// Saves started, so a read that began before one is known to be stale.
    saves: u64,
    /// Saves under way. The disk isn't read meanwhile.
    saving_now: usize,
    /// The last save started; the next one waits for it.
    saving: Option<Shared<Task<bool>>>,
    moving: bool,
    /// The rendered view of Markdown or SVG is shown, not the text.
    previewing: bool,
    /// Opened as an image, by its name then: a tab stays what it opened
    /// as, so renaming `draft.txt` to `draft.png` keeps its text and edits.
    image: Option<gpui::ImageFormat>,
    /// The SVG preview's picture, and a hash of the text it's of, so it's
    /// decoded again only when the text changes.
    svg: Option<(u64, Arc<gpui::Image>)>,
    /// A match to select once the text has loaded: its line, and its bytes
    /// in that line.
    go_to: Option<(usize, std::ops::Range<usize>)>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    /// Lets go of the preview's images when the tab closes.
    _release: Option<Subscription>,
}

impl EventEmitter<EditorEvent> for FileEditor {}

impl Focusable for FileEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.view {
            View::Ready(state) if !self.previewing => state.read(cx).focus_handle(cx),
            _ => self.focus_handle.clone(),
        }
    }
}

/// What a save needs from the editor, taken when it starts.
struct SaveJob {
    path: PathBuf,
    name: String,
    text: Rope,
    saved: Option<Rope>,
    format: Format,
    known: Option<u64>,
    permissions: Option<fs::Permissions>,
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
            saved: None,
            format: Format::default(),
            known: None,
            conflict: None,
            permissions: None,
            dirty: false,
            disk: Disk::Same,
            unreadable: None,
            error: None,
            checking: false,
            check_again: false,
            take_disk: false,
            saves: 0,
            saving_now: 0,
            saving: None,
            moving: false,
            previewing: false,
            image,
            svg: None,
            go_to: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: Vec::new(),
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

    #[cfg(test)]
    pub fn is_previewing(&self) -> bool {
        self.previewing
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
        match (&self.view, read) {
            // A file that vanished while opening.
            (View::Loading, Ok(None)) => {
                self.view = View::Unsupported("It doesn't exist anymore.".into());
            }
            (View::Loading | View::Unsupported(_), Ok(Some(file))) => self.show(file, window, cx),
            (View::Loading | View::Unsupported(_), Err(reason)) => {
                self.view = View::Unsupported(reason)
            }
            (View::Unsupported(_), Ok(None)) => {}
            (View::Ready(_), Ok(None)) => {
                self.disk = Disk::Deleted;
                self.take_disk = false;
            }
            (View::Ready(state), Ok(Some(file))) => {
                let state = state.clone();
                let take = std::mem::take(&mut self.take_disk);
                if self.known == Some(file.hash) && !take {
                    self.disk = Disk::Same;
                    self.unreadable = None;
                } else if take || !self.dirty {
                    self.reload(&state, file, window, cx);
                } else if *state.read(cx).text() == file.contents.text {
                    // Changed on disk to what's here already.
                    self.saved = Some(state.read(cx).text().clone());
                    self.dirty = false;
                    self.accept(&file);
                } else {
                    self.disk = Disk::Changed;
                    self.conflict = Some(file.hash);
                }
            }
            // It may come back, such as once a write that replaces it is
            // done. Until then, saving asks first.
            (View::Ready(_), Err(reason)) => {
                self.disk = Disk::Unreadable;
                self.unreadable = Some(reason);
                self.take_disk = false;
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
                self.unreadable = None;
            }
            // The last picture stays, with a note, until it's back.
            Ok(None) if shown => self.disk = Disk::Deleted,
            Ok(None) => self.view = View::Unsupported("It doesn't exist anymore.".into()),
            Err(reason) if shown => {
                self.disk = Disk::Unreadable;
                self.unreadable = Some(reason);
            }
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
        let View::Ready(state) = &self.view else {
            return;
        };
        if preview::Kind::of(&self.path).is_none() {
            return;
        }
        self.previewing = !self.previewing;
        if !self.previewing {
            // Its images aren't shown anymore.
            preview::release(cx.entity_id().as_u64(), cx);
            self.svg = None;
        }
        if self.previewing {
            window.focus(&self.focus_handle, cx);
        } else {
            let focus = state.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    /// The rendered view of the text in `state`.
    fn render_preview(
        &mut self,
        kind: preview::Kind,
        state: &Entity<EditorState>,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let text = state.read(cx).text().to_string();
        match kind {
            preview::Kind::Markdown => {
                let folder = self
                    .path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                let owner = cx.entity_id().as_u64();
                div()
                    .size_full()
                    .track_focus(&self.focus_handle)
                    .child(
                        gpui_component::text::TextView::markdown("markdown-preview", text)
                            .selectable(true)
                            .scrollable(true)
                            .image_source(move |uri| preview::markdown_image(&folder, owner, uri))
                            .size_full()
                            .px_8()
                            .py_6(),
                    )
                    .into_any_element()
            }
            preview::Kind::Svg => {
                let key = hash(text.as_bytes());
                let image = match &self.svg {
                    Some((hash, image)) if *hash == key => image.clone(),
                    old => {
                        // The picture of the text before isn't shown anymore.
                        if old.is_some() {
                            preview::release(cx.entity_id().as_u64(), cx);
                        }
                        let image = Arc::new(gpui::Image::from_bytes(
                            gpui::ImageFormat::Svg,
                            text.into_bytes(),
                        ));
                        self.svg = Some((key, image.clone()));
                        image
                    }
                };
                let owner = cx.entity_id().as_u64();
                picture(&self.focus_handle, preview::tracked_image(image, owner))
            }
        }
    }

    /// Takes `file` as what's on disk now.
    fn accept(&mut self, file: &OnDisk) {
        self.known = Some(file.hash);
        self.format = file.contents.format.clone();
        self.permissions = Some(file.permissions.clone());
        self.conflict = None;
        self.unreadable = None;
        self.disk = Disk::Same;
    }

    fn show(&mut self, file: OnDisk, window: &mut Window, cx: &mut Context<Self>) {
        let language = language_of(&self.path);
        let text = file.contents.text.clone();
        let state = cx.new(|cx| {
            let mut state = EditorState::new(window, cx)
                .language(language)
                .default_value(text);
            // Code isn't wrapped, as in other editors.
            state.set_soft_wrap(false, window, cx);
            state
        });
        self._subscriptions = vec![
            cx.subscribe(&state, |this, state, event, cx| {
                if let InputEvent::Change = event {
                    let dirty = this.saved.as_ref() != Some(state.read(cx).text());
                    if dirty != this.dirty {
                        this.dirty = dirty;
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
                |_, state, event: &InputEditsEvent, window, cx| {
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
        let focused = self.focus_handle.is_focused(window);
        self.saved = Some(state.read(cx).text().clone());
        self.dirty = false;
        self.accept(&file);
        if focused {
            state.read(cx).focus_handle(cx).focus(window, cx);
        }
        if let Some((line, at)) = self.go_to.take() {
            select_in(&state, line, at, window, cx);
        }
        self.view = View::Ready(state);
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
        self.previewing = false;
        match &self.view {
            View::Ready(state) => select_in(&state.clone(), line, at, window, cx),
            _ => self.go_to = Some((line, at)),
        }
        cx.notify();
    }

    /// Takes the text on disk, keeping each cursor's line and column and the
    /// scroll position, as an agent's edit shouldn't throw you elsewhere.
    /// It's one edit, so Undo brings back what was there.
    fn reload(
        &mut self,
        state: &Entity<EditorState>,
        file: OnDisk,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        state.update(cx, |state, cx| {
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
            state.replace_all(file.contents.text.clone(), window, cx);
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
        self.saved = Some(state.read(cx).text().clone());
        self.dirty = false;
        self.accept(&file);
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
        if !matches!(self.view, View::Ready(_)) {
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
        let View::Ready(state) = &self.view else {
            return None;
        };
        self.saves += 1;
        self.saving_now += 1;
        Some(SaveJob {
            path: self.path.clone(),
            name: self.name(),
            text: state.read(cx).text().clone(),
            saved: self.saved.clone(),
            format: self.format.clone(),
            known: self.known,
            permissions: self.permissions.clone(),
            window: self.window,
        })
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
            DiskVersion::Contents(hash) if Some(*hash) == job.known => None,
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
            let saved = format.mixed.as_ref().and_then(|_| saved.map(|text| text.to_string()));
            let (bytes, format) = format.encode_since(&text, saved.as_deref());
            safe_write::write_checked(&target, &bytes, permissions.as_ref(), || {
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
                // Typing during the save is still an edit.
                self.dirty = match &self.view {
                    View::Ready(state) => *state.read(cx).text() != text,
                    _ => false,
                };
                self.saved = Some(text);
                self.known = Some(hash);
                self.format = format;
                self.conflict = None;
                self.unreadable = None;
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
        self.take_disk = true;
        self.check_disk(cx);
    }

    /// Keeps the edits over the newer file on disk; saving then replaces it
    /// without asking again.
    fn keep_mine(&mut self, cx: &mut Context<Self>) {
        self.known = self.conflict.take().or(self.known);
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
        // Renamed to something with nothing to render: its text again.
        if preview::Kind::of(&self.path).is_none() && self.previewing {
            self.previewing = false;
            preview::release(cx.entity_id().as_u64(), cx);
        }
        if let View::Ready(state) = &self.view {
            let language = language_of(&self.path);
            if state.read(cx).language_name() != language {
                state.update(cx, |state, cx| state.set_highlighter(language, cx));
            }
        }
        // A read of the old name may be under way; this one comes after.
        self.check_disk(cx);
        cx.emit(EditorEvent::Changed);
        cx.notify();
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
            Disk::Unreadable => Some(
                banner(
                    format!(
                        "This file can't be read back. {} Saving asks before replacing it.",
                        self.unreadable.as_deref().unwrap_or_default()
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
            View::Ready(state) => match preview::Kind::of(&self.path) {
                Some(kind) if self.previewing => {
                    let state = state.clone();
                    self.render_preview(kind, &state, cx)
                }
                _ => Editor::new(state)
                    .bordered(false)
                    .size_full()
                    .font_family(theme::MONO_FONT)
                    .text_size(px(13.))
                    .into_any_element(),
            },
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
        // A file with a rendered view says how to get to it, and back.
        let toggle = (matches!(self.view, View::Ready(_))
            && preview::Kind::of(&self.path).is_some())
        .then(|| {
            let label = if self.previewing {
                format!("Show Source  {}", preview_shortcut())
            } else {
                format!("Open Preview  {}", preview_shortcut())
            };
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
        .size_full()
        .track_focus(focus)
        .p_6()
        .child(
            img(image)
                .size_full()
                .object_fit(ObjectFit::ScaleDown)
                // A file named like an image that isn't one, or is cut short.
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
