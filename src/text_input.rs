//! A one-line text field for branch names and paths.
//!
//! GPUI has no built-in text field; this follows the pattern of GPUI's own
//! `examples/input.rs`. Editing is split in two:
//!
//! - [`Editor`] is the text, the selection and what composition is under
//!   way, with every edit and movement as a plain method. It knows nothing
//!   about windows, so its tests are ordinary unit tests.
//! - [`TextInput`] is the view: key bindings turn into editor calls, the
//!   system's input methods reach it through `EntityInputHandler`, and
//!   [`TextElement`] draws it, scrolling sideways to keep the cursor in view.
//!
//! Offsets are byte offsets into the text, always on a character boundary.
//! Input methods count in UTF-16, so they're converted at that edge only.

use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable,
    GlobalElementId, KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ShapedLine, SharedString, Style, TextRun, UTF16Selection,
    UnderlineStyle, Window, actions, div, fill, point, prelude::*, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use gpui_component::input as edit;

use crate::text::{byte_to_utf16, utf16_to_byte};
use crate::theme;

actions!(
    text_input,
    [
        Left,
        Right,
        WordLeft,
        WordRight,
        Start,
        End,
        SelectLeft,
        SelectRight,
        SelectWordLeft,
        SelectWordRight,
        SelectToStart,
        SelectToEnd,
        SelectAll,
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteWordRight,
        DeleteToStart,
        Copy,
        Cut,
        Paste,
        Submit,
        Cancel,
        FocusNext,
        FocusPrev,
        ShowCharacterPalette,
    ]
);

const CONTEXT: &str = "TextInput";

/// The platform's usual text-field keys: Option moves by word and Cmd to the
/// ends on a Mac, Ctrl moves by word elsewhere.
pub fn key_bindings() -> Vec<KeyBinding> {
    let ctx = Some(CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("left", Left, ctx),
        KeyBinding::new("right", Right, ctx),
        KeyBinding::new("home", Start, ctx),
        KeyBinding::new("end", End, ctx),
        KeyBinding::new("shift-left", SelectLeft, ctx),
        KeyBinding::new("shift-right", SelectRight, ctx),
        KeyBinding::new("shift-home", SelectToStart, ctx),
        KeyBinding::new("shift-end", SelectToEnd, ctx),
        KeyBinding::new("backspace", Backspace, ctx),
        KeyBinding::new("shift-backspace", Backspace, ctx),
        KeyBinding::new("delete", Delete, ctx),
        KeyBinding::new("enter", Submit, ctx),
        KeyBinding::new("escape", Cancel, ctx),
        KeyBinding::new("tab", FocusNext, ctx),
        KeyBinding::new("shift-tab", FocusPrev, ctx),
    ];
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("alt-left", WordLeft, ctx),
            KeyBinding::new("alt-right", WordRight, ctx),
            KeyBinding::new("cmd-left", Start, ctx),
            KeyBinding::new("cmd-right", End, ctx),
            KeyBinding::new("cmd-up", Start, ctx),
            KeyBinding::new("cmd-down", End, ctx),
            KeyBinding::new("ctrl-a", Start, ctx),
            KeyBinding::new("ctrl-e", End, ctx),
            KeyBinding::new("alt-shift-left", SelectWordLeft, ctx),
            KeyBinding::new("alt-shift-right", SelectWordRight, ctx),
            KeyBinding::new("cmd-shift-left", SelectToStart, ctx),
            KeyBinding::new("cmd-shift-right", SelectToEnd, ctx),
            KeyBinding::new("alt-backspace", DeleteWordLeft, ctx),
            KeyBinding::new("alt-delete", DeleteWordRight, ctx),
            KeyBinding::new("cmd-backspace", DeleteToStart, ctx),
            KeyBinding::new("cmd-a", SelectAll, ctx),
            KeyBinding::new("cmd-c", Copy, ctx),
            KeyBinding::new("cmd-x", Cut, ctx),
            KeyBinding::new("cmd-v", Paste, ctx),
            KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, ctx),
        ]);
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-left", WordLeft, ctx),
            KeyBinding::new("ctrl-right", WordRight, ctx),
            KeyBinding::new("ctrl-shift-left", SelectWordLeft, ctx),
            KeyBinding::new("ctrl-shift-right", SelectWordRight, ctx),
            KeyBinding::new("ctrl-backspace", DeleteWordLeft, ctx),
            KeyBinding::new("ctrl-delete", DeleteWordRight, ctx),
            KeyBinding::new("ctrl-a", SelectAll, ctx),
            KeyBinding::new("ctrl-c", Copy, ctx),
            KeyBinding::new("ctrl-x", Cut, ctx),
            KeyBinding::new("ctrl-v", Paste, ctx),
            KeyBinding::new("shift-insert", Paste, ctx),
        ]);
    }
    bindings
}

/// The text of a one-line field and where the cursor and selection are.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Editor {
    text: String,
    /// The selection, start before end. Empty, it's the cursor.
    selection: Range<usize>,
    /// The cursor is at the selection's start rather than its end.
    reversed: bool,
    /// The text an input method is composing, still to be confirmed.
    marked: Option<Range<usize>>,
}

impl Editor {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        if self.reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.clone()]
    }

    /// Replaces everything and puts the cursor at the end.
    pub fn set_text(&mut self, text: &str) {
        self.text = one_line(text);
        self.move_to(self.text.len());
        self.marked = None;
    }

    /// `offset` limited to the text and moved back onto a character
    /// start. Every method that takes an offset goes through this, so the
    /// promise at the top of this file holds whatever a caller passes: a
    /// range worked out from text before `set_text` cleaned it, or one an
    /// input method sends.
    fn clamp(&self, offset: usize) -> usize {
        self.text.floor_char_boundary(offset)
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        self.selection = offset..offset;
        self.reversed = false;
    }

    /// Moves the cursor to `offset`, keeping the other end of the selection.
    pub fn select_to(&mut self, offset: usize) {
        let offset = self.clamp(offset);
        if self.reversed {
            self.selection.start = offset;
        } else {
            self.selection.end = offset;
        }
        if self.selection.end < self.selection.start {
            self.reversed = !self.reversed;
            self.selection = self.selection.end..self.selection.start;
        }
    }

    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.reversed = false;
    }

    pub fn select(&mut self, range: Range<usize>) {
        let (start, end) = (self.clamp(range.start), self.clamp(range.end));
        self.selection = start.min(end)..end.max(start);
        self.reversed = false;
    }

    /// Left or Right: a collapsed cursor moves one character; a selection
    /// collapses to the side moved towards.
    pub fn step(&mut self, forward: bool) {
        let to = match (self.selection.is_empty(), forward) {
            (true, false) => self.previous_char(self.cursor()),
            (true, true) => self.next_char(self.cursor()),
            (false, false) => self.selection.start,
            (false, true) => self.selection.end,
        };
        self.move_to(to);
    }

    /// Removes the selection or, if there is none, from the cursor to
    /// `offset`. Returns whether anything was removed.
    pub fn delete_to(&mut self, offset: usize) -> bool {
        if self.selection.is_empty() {
            if offset == self.cursor() {
                return false;
            }
            self.select_to(offset);
        }
        self.replace(None, "");
        true
    }

    /// The start of the character before `offset`. A character here is
    /// what a person sees as one: `é` written as `e` plus an accent, or a
    /// flag made of two code points, moves as one.
    pub fn previous_char(&self, offset: usize) -> usize {
        self.text[..self.clamp(offset)]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    pub fn next_char(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[offset..]
            .graphemes(true)
            .next()
            .map_or(offset, |g| offset + g.len())
    }

    /// The start of the word before `offset`, skipping punctuation and
    /// spaces: in `feat/my-change` the words are `feat`, `my` and `change`.
    pub fn previous_word(&self, offset: usize) -> usize {
        self.text[..self.clamp(offset)]
            .split_word_bound_indices()
            .rev()
            .find(|(_, word)| is_word(word))
            .map_or(0, |(i, _)| i)
    }

    pub fn next_word(&self, offset: usize) -> usize {
        let offset = self.clamp(offset);
        self.text[offset..]
            .split_word_bound_indices()
            .find(|(_, word)| is_word(word))
            .map_or(self.text.len(), |(i, word)| offset + i + word.len())
    }

    /// The word, or run of spaces or punctuation, under `offset`: what a
    /// double click selects.
    pub fn word_at(&self, offset: usize) -> Range<usize> {
        self.text
            .split_word_bound_indices()
            .map(|(i, word)| i..i + word.len())
            .find(|range| range.contains(&offset))
            .or_else(|| {
                let (i, word) = self.text.split_word_bound_indices().next_back()?;
                Some(i..i + word.len())
            })
            .unwrap_or(offset..offset)
    }

    /// Replaces `range`, or else the text being composed, or else the
    /// selection, with `new_text`, and leaves the cursor after it.
    pub fn replace(&mut self, range: Option<Range<usize>>, new_text: &str) {
        let range = self.range_to_replace(range);
        let new_text = one_line(new_text);
        self.text.replace_range(range.clone(), &new_text);
        self.move_to(range.start + new_text.len());
        self.marked = None;
    }

    /// Like [`Editor::replace`], but marks the new text as still being
    /// composed, and selects `selected` within it (UTF-16 offsets).
    pub fn replace_and_mark(
        &mut self,
        range: Option<Range<usize>>,
        new_text: &str,
        selected: Option<Range<usize>>,
    ) {
        let range = self.range_to_replace(range);
        let new_text = one_line(new_text);
        self.text.replace_range(range.clone(), &new_text);
        let marked = range.start..range.start + new_text.len();
        self.marked = (!marked.is_empty()).then_some(marked);
        match selected {
            Some(selected) => {
                let inside = |utf16| range.start + utf16_to_byte(&new_text, utf16);
                self.select(
                    inside(selected.start)..inside(selected.end).max(inside(selected.start)),
                );
            }
            None => self.move_to(range.start + new_text.len()),
        }
    }

    fn range_to_replace(&self, range: Option<Range<usize>>) -> Range<usize> {
        let range = range
            .or_else(|| self.marked.clone())
            .unwrap_or_else(|| self.selection.clone());
        let end = self.clamp(range.end);
        self.clamp(range.start).min(end)..end
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        byte_to_utf16(&self.text, range.start)..byte_to_utf16(&self.text, range.end)
    }

    pub fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        utf16_to_byte(&self.text, range.start)..utf16_to_byte(&self.text, range.end)
    }
}

fn is_word(segment: &str) -> bool {
    segment.chars().any(char::is_alphanumeric)
}

/// A field holds one line: line breaks become spaces and other control
/// characters, like a typed Tab, are dropped.
fn one_line(text: &str) -> String {
    text.replace("\r\n", " ")
        .chars()
        .filter_map(|c| match c {
            '\n' | '\r' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect()
}

pub enum TextInputEvent {
    Changed,
    Submit,
    Cancel,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    editor: Editor,
    placeholder: SharedString,
    /// How far the text is scrolled left to keep the cursor in view.
    scroll: Pixels,
    /// The last drawn line and where, for turning clicks into offsets.
    last_line: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    selecting: bool,
    /// Sized to sit in a tree row, in the font around it, rather than as
    /// a dialog's field.
    compact: bool,
    /// What's typed won't do: the border says so.
    invalid: bool,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInput {
    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            // A tab stop, so Tab moves between the fields of a dialog.
            focus_handle: cx.focus_handle().tab_stop(true),
            editor: Editor::default(),
            placeholder: placeholder.into(),
            scroll: px(0.),
            last_line: None,
            last_bounds: None,
            selecting: false,
            compact: false,
            invalid: false,
        }
    }

    /// A field for a tree row, such as a file's name being typed in place.
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    pub fn set_invalid(&mut self, invalid: bool, cx: &mut Context<Self>) {
        if self.invalid != invalid {
            self.invalid = invalid;
            cx.notify();
        }
    }

    pub fn text(&self) -> &str {
        self.editor.text()
    }

    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.editor.set_text(&text.into());
        cx.notify();
    }

    #[cfg(test)]
    pub fn selected_text(&self) -> &str {
        self.editor.selected_text()
    }

    /// Selects `range` of the text, in bytes.
    pub fn select(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        self.editor.select(range);
        cx.notify();
    }

    /// Applies a change to the editor, then tells the input method and
    /// whoever listens what changed.
    fn edit(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Editor)) {
        let before = self.editor.clone();
        f(&mut self.editor);
        if self.editor.text != before.text {
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(TextInputEvent::Changed);
        } else if self.editor.selection != before.selection {
            window.notify_text_selection_changed(&self.focus_handle);
        }
        cx.notify();
    }

    /// The offset nearest `x` in the line last drawn, if that line still
    /// shows the text as it is. Right after an input method changes the
    /// text it doesn't, and its offsets could land inside a character.
    fn shaped_index(&self, x: Pixels) -> Option<usize> {
        let (bounds, line) = (self.last_bounds?, self.last_line.as_ref()?);
        if line.text.as_ref() != self.editor.text {
            return None;
        }
        Some(
            line.closest_index_for_x(x - bounds.left() + self.scroll)
                .min(self.editor.text.len()),
        )
    }

    fn index_at(&self, position: Point<Pixels>) -> usize {
        if self.editor.text.is_empty() {
            return 0;
        }
        self.shaped_index(position.x)
            .unwrap_or_else(|| self.editor.cursor())
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let at = self.index_at(event.position);
        self.selecting = true;
        self.edit(window, cx, |editor| match event.click_count {
            2 => editor.select(editor.word_at(at)),
            n if n >= 3 => editor.select_all(),
            _ if event.modifiers.shift => editor.select_to(at),
            _ => editor.move_to(at),
        });
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            let at = self.index_at(event.position);
            self.edit(window, cx, |editor| editor.select_to(at));
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _cx: &mut Context<Self>) {
        self.selecting = false;
    }

    fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.editor.selected_text();
        if !selected.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_string()));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        self.copy(&Copy, window, cx);
        self.edit(window, cx, |editor| {
            editor.replace(None, "");
        });
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            // Copied names and paths often bring a trailing newline.
            self.edit(window, cx, |editor| editor.replace(None, text.trim()));
        }
    }

    fn delete_to(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        to: impl FnOnce(&Editor) -> usize,
    ) {
        let to = to(&self.editor);
        let mut deleted = false;
        self.edit(window, cx, |editor| deleted = editor.delete_to(to));
        if !deleted {
            window.play_system_bell();
        }
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = crate::focus::has_keyboard(&self.focus_handle, window);
        div()
            .id("text-input")
            .key_context(CONTEXT)
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(
                cx.listener(|this, _: &Left, window, cx| this.edit(window, cx, |e| e.step(false))),
            )
            .on_action(
                cx.listener(|this, _: &Right, window, cx| this.edit(window, cx, |e| e.step(true))),
            )
            .on_action(cx.listener(|this, _: &WordLeft, window, cx| {
                this.edit(window, cx, |e| e.move_to(e.previous_word(e.cursor())))
            }))
            .on_action(cx.listener(|this, _: &WordRight, window, cx| {
                this.edit(window, cx, |e| e.move_to(e.next_word(e.cursor())))
            }))
            .on_action(
                cx.listener(|this, _: &Start, window, cx| this.edit(window, cx, |e| e.move_to(0))),
            )
            .on_action(cx.listener(|this, _: &End, window, cx| {
                this.edit(window, cx, |e| e.move_to(e.text.len()))
            }))
            .on_action(cx.listener(|this, _: &SelectLeft, window, cx| {
                this.edit(window, cx, |e| e.select_to(e.previous_char(e.cursor())))
            }))
            .on_action(cx.listener(|this, _: &SelectRight, window, cx| {
                this.edit(window, cx, |e| e.select_to(e.next_char(e.cursor())))
            }))
            .on_action(cx.listener(|this, _: &SelectWordLeft, window, cx| {
                this.edit(window, cx, |e| e.select_to(e.previous_word(e.cursor())))
            }))
            .on_action(cx.listener(|this, _: &SelectWordRight, window, cx| {
                this.edit(window, cx, |e| e.select_to(e.next_word(e.cursor())))
            }))
            .on_action(cx.listener(|this, _: &SelectToStart, window, cx| {
                this.edit(window, cx, |e| e.select_to(0))
            }))
            .on_action(cx.listener(|this, _: &SelectToEnd, window, cx| {
                this.edit(window, cx, |e| e.select_to(e.text.len()))
            }))
            .on_action(cx.listener(|this, _: &SelectAll, window, cx| {
                this.edit(window, cx, Editor::select_all)
            }))
            .on_action(cx.listener(|this, _: &Backspace, window, cx| {
                this.delete_to(window, cx, |e| e.previous_char(e.cursor()))
            }))
            .on_action(cx.listener(|this, _: &Delete, window, cx| {
                this.delete_to(window, cx, |e| e.next_char(e.cursor()))
            }))
            .on_action(cx.listener(|this, _: &DeleteWordLeft, window, cx| {
                this.delete_to(window, cx, |e| e.previous_word(e.cursor()))
            }))
            .on_action(cx.listener(|this, _: &DeleteWordRight, window, cx| {
                this.delete_to(window, cx, |e| e.next_word(e.cursor()))
            }))
            .on_action(
                cx.listener(|this, _: &DeleteToStart, window, cx| {
                    this.delete_to(window, cx, |_| 0)
                }),
            )
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            // What the Edit menu sends.
            .on_action(cx.listener(|this, _: &edit::Copy, window, cx| this.copy(&Copy, window, cx)))
            .on_action(cx.listener(|this, _: &edit::Cut, window, cx| this.cut(&Cut, window, cx)))
            .on_action(
                cx.listener(|this, _: &edit::Paste, window, cx| this.paste(&Paste, window, cx)),
            )
            .on_action(cx.listener(|this, _: &edit::SelectAll, window, cx| {
                this.edit(window, cx, Editor::select_all)
            }))
            .on_action(cx.listener(|_, _: &Submit, _, cx| cx.emit(TextInputEvent::Submit)))
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrev, window, cx| window.focus_prev(cx))
            .on_action(cx.listener(|_, _: &Cancel, _, cx| cx.emit(TextInputEvent::Cancel)))
            .on_action(
                cx.listener(|_, _: &ShowCharacterPalette, window, _| {
                    window.show_character_palette()
                }),
            )
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .flex()
            .items_center()
            .border_1()
            .border_color(if self.invalid {
                theme::red()
            } else if focused {
                theme::accent()
            } else {
                theme::border()
            })
            .bg(theme::terminal_bg())
            .text_color(theme::text())
            .map(|el| {
                if self.compact {
                    el.flex_1().min_w_0().h(px(20.)).px_1().rounded_sm()
                } else {
                    el.h(px(32.))
                        .px_2()
                        .rounded_md()
                        .font_family(theme::mono_font())
                        .text_sm()
                }
            })
            .child(TextElement { input: cx.entity() })
    }
}

/// Draws the field's text, selection and cursor, and registers the field
/// with the system's input methods while it has focus.
struct TextElement {
    input: Entity<TextInput>,
}

struct Prepainted {
    line: ShapedLine,
    origin: Point<Pixels>,
    selection: Option<Bounds<Pixels>>,
    cursor: Option<Bounds<Pixels>>,
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepainted;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let editor = &input.editor;
        let style = window.text_style();
        let empty = editor.text.is_empty();
        let (shown, color) = if empty {
            (input.placeholder.clone(), theme::faint())
        } else {
            (SharedString::from(editor.text.clone()), style.color)
        };
        let run = TextRun {
            len: shown.len(),
            font: style.font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        // Text still being composed is underlined, as everywhere on the Mac.
        let runs = match editor.marked.clone() {
            Some(marked) if !empty => [
                (0..marked.start, None),
                (marked.clone(), Some(color)),
                (marked.end..shown.len(), None),
            ]
            .into_iter()
            .filter(|(range, _)| !range.is_empty())
            .map(|(range, underline)| TextRun {
                len: range.len(),
                underline: underline.map(|color| UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..run.clone()
            })
            .collect(),
            _ => vec![run],
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(shown, font_size, &runs, None);

        // Scroll just enough to keep the cursor inside the field.
        let cursor_width = px(1.5);
        let cursor_x = if empty {
            px(0.)
        } else {
            line.x_for_index(editor.cursor())
        };
        let room = (bounds.size.width - cursor_width).max(px(0.));
        let mut scroll = input.scroll;
        if cursor_x - scroll > room {
            scroll = cursor_x - room;
        }
        if cursor_x < scroll {
            scroll = cursor_x;
        }
        scroll = scroll.min((line.width - room).max(px(0.))).max(px(0.));
        let origin = point(bounds.left() - scroll, bounds.top());

        let height = bounds.size.height;
        let selection = (!editor.selection.is_empty()).then(|| {
            let start = line.x_for_index(editor.selection.start);
            let end = line.x_for_index(editor.selection.end);
            Bounds::new(point(origin.x + start, origin.y), size(end - start, height))
        });
        let focused = crate::focus::has_keyboard(&input.focus_handle, window);
        let cursor = (focused && editor.selection.is_empty()).then(|| {
            Bounds::new(
                point(origin.x + cursor_x, origin.y),
                size(cursor_width, height),
            )
        });
        self.input.update(cx, |input, _| input.scroll = scroll);

        Prepainted {
            line,
            origin,
            selection,
            cursor,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepainted: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            if let Some(selection) = prepainted.selection {
                window.paint_quad(fill(selection, theme::terminal_selection()));
            }
            let _ = prepainted.line.paint(
                prepainted.origin,
                window.line_height(),
                gpui::TextAlign::Left,
                None,
                window,
                cx,
            );
            if let Some(cursor) = prepainted.cursor {
                window.paint_quad(fill(cursor, theme::accent()));
            }
        });
        let line = prepainted.line.clone();
        self.input.update(cx, |input, _| {
            input.last_line = Some(line);
            input.last_bounds = Some(bounds);
        });
    }
}

/// How input methods see and edit the field.
impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.editor.range_from_utf16(&range);
        *actual_range = Some(self.editor.range_to_utf16(&range));
        Some(self.editor.text[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.editor.range_to_utf16(&self.editor.selection),
            reversed: self.editor.reversed,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.editor.range_from_utf16(&range);
        self.edit(window, cx, |editor| editor.select(range));
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(byte_to_utf16(&self.editor.text, self.editor.text.len()))
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.editor
            .marked
            .as_ref()
            .map(|range| self.editor.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(window, cx, |editor| editor.marked = None);
    }

    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range.map(|range| self.editor.range_from_utf16(&range));
        self.edit(window, cx, |editor| editor.replace(range, text));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range.map(|range| self.editor.range_from_utf16(&range));
        self.edit(window, cx, |editor| {
            editor.replace_and_mark(range, text, selected)
        });
    }

    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_line.as_ref()?;
        if line.text.as_ref() != self.editor.text {
            return None;
        }
        let range = self.editor.range_from_utf16(&range);
        let left = bounds.left() - self.scroll;
        Some(Bounds::from_corners(
            point(left + line.x_for_index(range.start), bounds.top()),
            point(left + line.x_for_index(range.end), bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.shaped_index(point.x)?;
        Some(byte_to_utf16(&self.editor.text, index))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    /// A window holding one focused field, with the app's key bindings.
    fn field(cx: &mut TestAppContext) -> (Entity<TextInput>, VisualTestContext) {
        cx.update(|cx| cx.bind_keys(crate::key_bindings()));
        let window = cx.add_window(|window, cx| {
            let input = cx.new(|cx| TextInput::new("branch", cx));
            window.focus(&input.read(cx).focus_handle.clone(), cx);
            Wrapper(input)
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let root = window.root(&mut cx).unwrap();
        let input = root.read_with(&cx, |root, _| root.0.clone());
        cx.run_until_parked();
        (input, cx)
    }

    struct Wrapper(Entity<TextInput>);

    impl Render for Wrapper {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div().w(px(400.)).child(self.0.clone())
        }
    }

    #[gpui::test]
    fn edits_like_a_text_field(cx: &mut TestAppContext) {
        let (input, mut cx) = field(cx);
        let text =
            |cx: &mut VisualTestContext| input.read_with(cx, |input, _| input.text().to_string());
        let (word, line, all) = if cfg!(target_os = "macos") {
            ("alt", "cmd", "cmd")
        } else {
            ("ctrl", "ctrl", "ctrl")
        };
        let keys = |keys: String| -> &'static str { Box::leak(keys.into_boxed_str()) };

        cx.simulate_keystrokes("f e a t / x");
        assert_eq!(text(&mut cx), "feat/x");
        // Into the middle, then type there.
        cx.simulate_keystrokes("left");
        cx.simulate_input("my-");
        assert_eq!(text(&mut cx), "feat/my-x");
        cx.simulate_keystrokes(keys(format!("{word}-left {word}-left")));
        cx.simulate_keystrokes("delete");
        assert_eq!(text(&mut cx), "eat/my-x");

        // Select the first word and cut it, then paste it at the end.
        cx.simulate_keystrokes("home");
        cx.simulate_keystrokes(keys(format!("shift-{word}-right {all}-x")));
        assert_eq!(text(&mut cx), "/my-x");
        cx.simulate_keystrokes(keys(format!("end {all}-v")));
        assert_eq!(text(&mut cx), "/my-xeat");
        cx.simulate_keystrokes(keys(format!("{word}-backspace")));
        assert_eq!(text(&mut cx), "/my-");
        cx.simulate_keystrokes(keys(format!("{all}-a backspace")));
        assert_eq!(text(&mut cx), "");
        if line == "cmd" {
            cx.simulate_input("abc");
            cx.simulate_keystrokes("cmd-backspace");
            assert_eq!(text(&mut cx), "");
        }

        // A click puts the cursor between the characters it's nearest.
        cx.simulate_input("feat/x");
        let at = input.read_with(&cx, |input, _| {
            let bounds = input.last_bounds.unwrap();
            let line = input.last_line.as_ref().unwrap();
            point(bounds.left() + line.x_for_index(4), bounds.center().y)
        });
        cx.simulate_click(at, Modifiers::default());
        cx.simulate_input("!");
        assert_eq!(text(&mut cx), "feat!/x");

        // Composition replaces itself until it's committed.
        input.update_in(&mut cx, |input, window, cx| {
            input.replace_and_mark_text_in_range(None, "に", None, window, cx);
            input.replace_and_mark_text_in_range(None, "にほ", None, window, cx);
            assert_eq!(input.marked_text_range(window, cx), Some(5..7));
            input.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(input.marked_text_range(window, cx), None);
        });
        assert_eq!(text(&mut cx), "feat!日本/x");
    }

    #[gpui::test]
    fn enter_and_escape_are_reported(cx: &mut TestAppContext) {
        let (input, mut cx) = field(cx);
        let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = events.clone();
        cx.update(|_, cx| {
            cx.subscribe(&input, move |_, event: &TextInputEvent, _| {
                seen.borrow_mut().push(match event {
                    TextInputEvent::Changed => "changed",
                    TextInputEvent::Submit => "submit",
                    TextInputEvent::Cancel => "cancel",
                })
            })
            .detach()
        });
        cx.simulate_keystrokes("a enter escape");
        assert_eq!(*events.borrow(), ["changed", "submit", "cancel"]);
        assert_eq!(
            input.read_with(&cx, |input, _| input.text().to_string()),
            "a"
        );
    }

    fn editor(text: &str) -> Editor {
        let mut editor = Editor::default();
        editor.set_text(text);
        editor
    }

    #[test]
    fn moves_by_character_word_and_end() {
        let mut e = editor("feat/my-change");
        assert_eq!(e.cursor(), 14);
        e.step(false);
        assert_eq!(e.cursor(), 13);
        e.move_to(e.previous_word(e.cursor()));
        assert_eq!(e.cursor(), 8, "start of `change`");
        e.move_to(e.previous_word(e.cursor()));
        assert_eq!(e.cursor(), 5, "start of `my`, skipping the dash");
        e.move_to(e.next_word(e.cursor()));
        assert_eq!(e.cursor(), 7, "end of `my`");
        e.move_to(e.next_word(e.cursor()));
        assert_eq!(e.cursor(), 14);
        e.move_to(e.next_word(e.cursor()));
        assert_eq!(e.cursor(), 14, "stays at the end");
        e.move_to(0);
        e.move_to(e.previous_word(0));
        assert_eq!(e.cursor(), 0);
    }

    #[test]
    fn characters_are_what_a_person_sees() {
        // `é` as `e` plus a combining accent, then a two-code-point flag.
        let mut e = editor("ae\u{301}🇯🇵");
        let end = e.text().len();
        assert_eq!(e.previous_char(end), end - "🇯🇵".len());
        e.step(false);
        e.step(false);
        assert_eq!(e.cursor(), 1);
        assert!(e.delete_to(e.next_char(e.cursor())));
        assert_eq!(e.text(), "a🇯🇵");
    }

    #[test]
    fn selecting_and_replacing() {
        let mut e = editor("feat/x");
        e.select_to(e.previous_word(e.cursor()));
        assert_eq!(e.selected_text(), "x");
        // Moving back past where it started flips the selection.
        e.move_to(2);
        e.select_to(4);
        e.select_to(0);
        assert_eq!(e.selected_text(), "fe");
        assert_eq!(e.cursor(), 0);
        // Left with a selection collapses it to its start.
        e.step(true);
        assert_eq!(e.cursor(), 2);

        e.select_all();
        e.replace(None, "fix/a\nb\tc");
        assert_eq!(e.text(), "fix/a bc", "one line, no control characters");
        assert_eq!(e.cursor(), e.text().len());

        // Backspace at the start does nothing.
        e.move_to(0);
        assert!(!e.delete_to(e.previous_char(0)));
        e.move_to(e.text().len());
        assert!(e.delete_to(e.previous_word(e.cursor())));
        assert_eq!(e.text(), "fix/a ");
    }

    #[test]
    fn double_click_selects_a_word() {
        let e = editor("feat/my-change");
        assert_eq!(e.word_at(9), 8..14);
        assert_eq!(e.word_at(4), 4..5);
        assert_eq!(e.word_at(14), 8..14);
        assert_eq!(editor("").word_at(0), 0..0);
    }

    #[test]
    fn composition_replaces_itself_until_committed() {
        let mut e = editor("fix/");
        // Japanese input shows the reading first, then the chosen word.
        e.replace_and_mark(None, "に", None);
        assert_eq!(e.marked, Some(4..7));
        e.replace_and_mark(None, "にほ", Some(2..2));
        assert_eq!(e.text(), "fix/にほ");
        assert_eq!(e.cursor(), e.text().len());
        e.replace(None, "日本");
        assert_eq!(e.text(), "fix/日本");
        assert_eq!(e.marked, None);
        // Input methods count in UTF-16.
        assert_eq!(e.range_to_utf16(&(0..e.text().len())), 0..6);
        assert_eq!(e.range_from_utf16(&(4..5)), 4..7);
        assert_eq!(e.range_from_utf16(&(0..99)), 0..e.text().len());
    }

    /// From the review of 21 December: a rename's selection worked out
    /// from the raw name, before `set_text` dropped its Tabs, ended inside
    /// `日`, and the first key typed panicked in `replace_range`.
    #[test]
    fn a_rename_selection_from_the_raw_name_never_panics() {
        let raw = "\t\ta.日本";
        let end = raw.rfind('.').unwrap(); // what start_rename computed: 3
        let mut e = editor(raw);
        e.select(0..end);
        e.replace(None, "x"); // typing a letter
        assert_eq!(e.text(), "x日本");
    }

    #[test]
    fn offsets_from_outside_are_kept_on_character_starts() {
        let mut e = editor("a日本");
        // Inside `日`, past the end, and backwards.
        e.move_to(2);
        assert_eq!(e.cursor(), 1);
        e.move_to(99);
        assert_eq!(e.cursor(), e.text().len());
        e.select(std::ops::Range { start: 5, end: 2 });
        assert_eq!(e.selected_text(), "日");
        e.move_to(1);
        e.select_to(6);
        assert_eq!(e.selected_text(), "日");
        assert_eq!(e.previous_char(5), 1);
        assert_eq!(e.next_char(2), 4);
        assert!(e.previous_word(99) <= e.text().len());
        assert!(e.next_word(2) <= e.text().len());
        e.replace(Some(2..99), "x");
        assert_eq!(e.text(), "ax");
    }
}
