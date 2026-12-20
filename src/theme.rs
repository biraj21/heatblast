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
/// A match of the terminal's find, and the one it's on.
pub fn terminal_find_match() -> Hsla {
    hex(0x5c4a1e)
}
pub fn terminal_find_current() -> Hsla {
    hex(0xa86b12)
}
