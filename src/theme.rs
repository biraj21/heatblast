//! Colours for the whole app, in one place.

use gpui::{Hsla, rgb, rgba};

/// A monospace font every platform has.
pub const MONO_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "DejaVu Sans Mono"
};

/// The interface's own font, GPUI's default: for text in a monospace
/// view that isn't code, such as the diff's buttons.
pub const UI_FONT: &str = ".SystemUIFont";

pub const TERMINAL_BG: u32 = 0x0e0f12;
pub const TERMINAL_FG: u32 = 0xd5d7dd;
pub const TERMINAL_CURSOR: u32 = 0xd5d7dd;

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

pub fn app_bg() -> Hsla {
    hex(0x15161a)
}
pub fn sidebar_bg() -> Hsla {
    hex(0x1b1c21)
}
pub fn panel_bg() -> Hsla {
    hex(0x202227)
}
pub fn border() -> Hsla {
    hex(0x2c2e35)
}
pub fn hover() -> Hsla {
    hex(0x25272e)
}
pub fn selected() -> Hsla {
    hex(0x2f333d)
}
pub fn text() -> Hsla {
    hex(0xd5d7dd)
}
pub fn muted() -> Hsla {
    hex(0x8b8f9a)
}
pub fn faint() -> Hsla {
    hex(0x5c606b)
}
pub fn accent() -> Hsla {
    hex(0x61afef)
}
pub fn green() -> Hsla {
    hex(0x98c379)
}
pub fn yellow() -> Hsla {
    hex(0xe5c07b)
}
pub fn red() -> Hsla {
    hex(0xe06c75)
}
/// Behind an owner's initials: one of a few quiet colours, always the same
/// for the same name.
pub fn initials_bg(name: &str) -> Hsla {
    const COLOURS: [u32; 8] = [
        0x3f6796, 0x7a4f8f, 0x3f7a62, 0x96603a, 0x8c4a5a, 0x3b7a86, 0x5b5a9e, 0x6f7238,
    ];
    let hash = crate::text::fnv1a(crate::text::FNV_START, name.as_bytes());
    // Its high half: the low bits alone follow the last letter.
    hex(COLOURS[(hash >> 32) as usize % COLOURS.len()])
}
pub fn added_bg() -> Hsla {
    rgba(0x98c3791f).into()
}
pub fn removed_bg() -> Hsla {
    rgba(0xe06c751f).into()
}
/// Behind the words that changed within a changed line.
pub fn added_word_bg() -> Hsla {
    rgba(0x98c37955).into()
}
pub fn removed_word_bg() -> Hsla {
    rgba(0xe06c7555).into()
}
pub fn syntax_keyword() -> Hsla {
    hex(0xc678dd)
}
pub fn syntax_comment() -> Hsla {
    hex(0x7f848e)
}
pub fn syntax_cyan() -> Hsla {
    hex(0x56b6c2)
}
pub fn syntax_number() -> Hsla {
    hex(0xd19a66)
}
pub fn hunk_bg() -> Hsla {
    rgba(0x61afef14).into()
}
pub fn overlay() -> Hsla {
    rgba(0x000000a0).into()
}
pub fn terminal_bg() -> Hsla {
    hex(TERMINAL_BG)
}
pub fn terminal_cursor() -> Hsla {
    hex(TERMINAL_CURSOR)
}
pub fn terminal_selection() -> Hsla {
    hex(0x3a4250)
}
/// A match of a find, in a terminal, a file or many, and the one the
/// terminal's is on.
pub fn find_match() -> Hsla {
    hex(0x5c4a1e)
}
pub fn terminal_find_current() -> Hsla {
    hex(0xa86b12)
}
/// The match a file's find is on, and its text. Brighter than the
/// terminal's, with dark text, as syntax colours can't be read on it.
pub fn editor_find_current() -> Hsla {
    yellow()
}
pub fn editor_find_current_text() -> Hsla {
    app_bg()
}
/// The selection while a file's find is open: over the matches, so it lets
/// them through. On plain text it looks as [`terminal_selection`] does.
pub fn editor_find_selection() -> Hsla {
    rgba(0x90a9ce4d).into()
}
