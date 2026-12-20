//! A terminal's last lines as text, to show again when Heatblast restores it.
//!
//! alacritty_terminal can't save its grid, so this writes the main screen's
//! last lines out as text with SGR codes for colours and bold, italic and
//! underline, the way a program would have printed them. Fed back to a new
//! terminal, they look as they did:
//!
//! - A line the terminal wrapped is written whole, so it wraps again at the
//!   new width.
//! - Wide characters are written once; their second cell is left out.
//! - Hidden (concealed) text, such as a password echoed with SGR 8, is
//!   written as spaces, so it's never saved.
//!
//! What's read back is checked by [`is_safe`] first: only printable text,
//! line breaks and SGR codes. Anything else, such as a sequence that asks
//! the terminal a question, would have the terminal type its answer into the
//! new shell, so a file holding one isn't used at all.

use std::fmt::Write as _;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::{Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor};

/// How many lines are kept, counting a wrapped line as one.
pub const MAX_LINES: usize = 200;
/// Cells kept of one line. A longer line, such as minified JSON printed
/// whole, keeps its start.
const MAX_LINE_CELLS: usize = 4096;
/// The most text kept for one terminal. Lines over it are dropped from the
/// top.
pub const MAX_BYTES: usize = 256 * 1024;
/// The longest SGR code accepted, in bytes between `ESC [` and `m`.
const MAX_SGR: usize = 64;

/// The main screen's last [`MAX_LINES`] lines, as text to feed a terminal.
/// `None` while a full-screen program has the screen: its own screen isn't
/// worth keeping, and the main one is out of reach until it ends.
pub fn capture<T>(term: &Term<T>) -> Option<String> {
    if term.mode().contains(TermMode::ALT_SCREEN) {
        return None;
    }
    let grid = term.grid();
    let top = grid.topmost_line().0;
    let cols = grid.columns();
    let row_cells = |line: i32| {
        let row = &grid[Line(line)];
        (0..cols).map(move |c| &row[Column(c)])
    };
    let blank_row = |line: i32| row_cells(line).all(is_blank);
    let wraps = |line: i32| {
        cols > 0
            && grid[Line(line)][Column(cols - 1)]
                .flags
                .contains(Flags::WRAPLINE)
    };

    // The last row worth keeping: the last with anything on it, and never
    // past the cursor.
    let cursor = grid.cursor.point.line.0;
    let mut last = cursor.min(grid.bottommost_line().0);
    while last >= top && blank_row(last) {
        last -= 1;
    }
    if last < top {
        return Some(String::new());
    }

    // Walk up, one whole line (all the rows a wrapped line takes) at a time.
    let mut lines = Vec::new();
    let mut end = last;
    let mut total = 0;
    while end >= top && lines.len() < MAX_LINES {
        let mut start = end;
        while start > top && wraps(start - 1) {
            start -= 1;
        }
        let cells = (start..=end).flat_map(|line| {
            let row = &grid[Line(line)];
            let mut len = cols;
            if line == end {
                while len > 0 && is_blank(&row[Column(len - 1)]) {
                    len -= 1;
                }
            }
            (0..len).map(move |col| &row[Column(col)])
        });
        let Some(line) = write_line(cells, MAX_BYTES.saturating_sub(total + 2)) else {
            break;
        };
        if total + line.len() + 2 > MAX_BYTES {
            break;
        }
        total += line.len() + 2;
        lines.push(line);
        end = start - 1;
    }
    let mut out = String::with_capacity(total);
    for line in lines.into_iter().rev() {
        out.push_str(&line);
        out.push_str("\r\n");
    }
    Some(out)
}

/// A cell that shows nothing: a space, or hidden text, with nothing drawn
/// behind or under it.
fn is_blank(cell: &Cell) -> bool {
    let empty = cell.c == ' ' || cell.c == '\0' || cell.flags.contains(Flags::HIDDEN);
    empty
        && cell.zerowidth().is_none_or(|z| z.is_empty())
        && cell.bg == Color::Named(NamedColor::Background)
        && !cell
            .flags
            .intersects(Flags::INVERSE | Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
}

/// What a cell looks like, as far as it's saved.
#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: Color,
    bg: Color,
    flags: Flags,
}

impl Style {
    const SAVED: Flags = Flags::BOLD
        .union(Flags::DIM)
        .union(Flags::ITALIC)
        .union(Flags::ALL_UNDERLINES)
        .union(Flags::INVERSE)
        .union(Flags::STRIKEOUT);

    const DEFAULT: Style = Style {
        fg: Color::Named(NamedColor::Foreground),
        bg: Color::Named(NamedColor::Background),
        flags: Flags::empty(),
    };

    fn of(cell: &Cell) -> Self {
        Style {
            fg: cell.fg,
            bg: cell.bg,
            flags: cell.flags & Self::SAVED,
        }
    }

    /// The SGR code that sets this style from scratch.
    fn sgr(&self, out: &mut String) {
        out.push_str("\x1b[0");
        let f = self.flags;
        if f.contains(Flags::BOLD) {
            out.push_str(";1");
        }
        if f.contains(Flags::DIM) {
            out.push_str(";2");
        }
        if f.contains(Flags::ITALIC) {
            out.push_str(";3");
        }
        if f.contains(Flags::DOUBLE_UNDERLINE) {
            out.push_str(";4:2");
        } else if f.contains(Flags::UNDERCURL) {
            out.push_str(";4:3");
        } else if f.contains(Flags::DOTTED_UNDERLINE) {
            out.push_str(";4:4");
        } else if f.contains(Flags::DASHED_UNDERLINE) {
            out.push_str(";4:5");
        } else if f.contains(Flags::UNDERLINE) {
            out.push_str(";4");
        }
        if f.contains(Flags::INVERSE) {
            out.push_str(";7");
        }
        if f.contains(Flags::STRIKEOUT) {
            out.push_str(";9");
        }
        color(self.fg, true, out);
        color(self.bg, false, out);
        out.push('m');
    }
}

/// A colour's SGR parameters, with the `;` before them. The defaults add
/// nothing, since the code starts with a reset.
fn color(color: Color, fg: bool, out: &mut String) {
    let (base, bright, extended) = if fg { (30, 90, 38) } else { (40, 100, 48) };
    match color {
        Color::Named(named) => {
            let ix = named as usize;
            let index = match named {
                _ if ix < 8 => Some(ix),
                _ if ix < 16 => Some(ix + 8),
                NamedColor::DimBlack
                | NamedColor::DimRed
                | NamedColor::DimGreen
                | NamedColor::DimYellow
                | NamedColor::DimBlue
                | NamedColor::DimMagenta
                | NamedColor::DimCyan
                | NamedColor::DimWhite => Some(ix - NamedColor::DimBlack as usize),
                _ => None,
            };
            match index {
                Some(ix) if ix < 8 => {
                    let _ = write!(out, ";{}", base + ix);
                }
                Some(ix) => {
                    let _ = write!(out, ";{}", bright + ix - 16);
                }
                None => {}
            }
        }
        Color::Indexed(ix) => {
            let _ = write!(out, ";{extended};5;{ix}");
        }
        Color::Spec(rgb) => {
            let _ = write!(out, ";{extended};2;{};{};{}", rgb.r, rgb.g, rgb.b);
        }
    }
}

/// One whole line's cells as text, ending with the style reset.
fn write_line<'a>(cells: impl Iterator<Item = &'a Cell>, limit: usize) -> Option<String> {
    let mut out = String::new();
    let mut style = Style::DEFAULT;
    let mut width = 0;
    for cell in cells {
        if out.len() > limit {
            return None;
        }
        if cell
            .flags
            .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        {
            continue;
        }
        let cell_width = if cell.flags.contains(Flags::WIDE_CHAR) {
            2
        } else {
            1
        };
        if width + cell_width > MAX_LINE_CELLS {
            break;
        }
        width += cell_width;
        let next = Style::of(cell);
        if next != style {
            next.sgr(&mut out);
            style = next;
        }
        let hidden = cell.flags.contains(Flags::HIDDEN);
        if hidden {
            out.push_str(if cell_width == 2 { "  " } else { " " });
            continue;
        }
        out.push(printable(cell.c));
        for &c in cell.zerowidth().unwrap_or_default() {
            if !c.is_control() {
                if out.len() >= limit {
                    return None;
                }
                out.push(c);
            }
        }
    }
    if style != Style::DEFAULT {
        out.push_str("\x1b[0m");
    }
    (out.len() <= limit).then_some(out)
}

/// Run after releasing the grid lock. Strip styling for matching so a
/// colour change inside an option cannot hide a credential.
pub fn redact(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        let mut sgr = false;
        let plain = line
            .chars()
            .filter(|&c| {
                if c == '\x1b' {
                    sgr = true;
                }
                if !sgr {
                    return true;
                }
                if c == 'm' {
                    sgr = false;
                }
                false
            })
            .collect::<String>();
        if crate::agents::sensitive(&plain) {
            // Never grow a snapshot past its validated byte budget.
            if line.len() >= "[redacted]\r\n".len() {
                result.push_str("[redacted]\r\n");
            } else if line.len() >= 2 {
                result.push_str("\r\n");
            }
        } else {
            result.push_str(line);
        }
    }
    result
}

/// A cell's character, never a control character: an empty cell holds NUL.
fn printable(c: char) -> char {
    if c.is_control() { ' ' } else { c }
}

/// Whether saved text holds only what [`capture`] writes: printable text,
/// line breaks and SGR codes. Anything else could make the terminal reply
/// to a question nobody asked, typing into the shell, so text that isn't
/// safe isn't used.
pub fn is_safe(text: &str) -> bool {
    if text.len() > MAX_BYTES + MAX_LINES * 2 {
        return false;
    }
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\r' | '\n' => {}
            '\x1b' => {
                if chars.next() != Some('[') {
                    return false;
                }
                let mut len = 0;
                loop {
                    match chars.next() {
                        Some('m') => break,
                        Some('0'..='9' | ';' | ':') if len < MAX_SGR => len += 1,
                        _ => return false,
                    }
                }
            }
            // C0, DEL and C1. A C1 such as U+009B is a CSI to some parsers.
            c if c.is_control() => return false,
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct Size(usize, usize);

    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn term(cols: usize, rows: usize, output: &str) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &Size(cols, rows), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, output.as_bytes());
        term
    }

    /// Every row, scrollback included, as plain text.
    fn rows(term: &Term<VoidListener>) -> Vec<String> {
        let grid = term.grid();
        (grid.topmost_line().0..=grid.bottommost_line().0)
            .map(|line| {
                let row = &grid[Line(line)];
                (0..grid.columns())
                    .map(|c| &row[Column(c)])
                    .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
                    .map(|cell| cell.c)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    fn cell(term: &Term<VoidListener>, line: i32, col: usize) -> &Cell {
        &term.grid()[Line(line)][Column(col)]
    }

    #[test]
    fn coloured_credentials_and_oversized_lines_are_bounded() {
        assert!(!redact("run --to\x1b[31mken=hidden\r\n").contains("hidden"));
        let t = term(40, 4, "x".repeat(30).as_str());
        assert!(write_line((0..30).map(|c| cell(&t, 0, c)), 12).is_none());
    }

    #[test]
    fn plain_lines_round_trip() {
        let saved = capture(&term(20, 5, "one\r\ntwo\r\n\r\nthree")).unwrap();
        assert_eq!(saved, "one\r\ntwo\r\n\r\nthree\r\n");
        assert!(is_safe(&saved));
    }

    #[test]
    fn an_empty_terminal_saves_nothing() {
        assert_eq!(capture(&term(20, 5, "")).unwrap(), "");
        assert_eq!(capture(&term(20, 5, "\r\n\r\n   ")).unwrap(), "");
    }

    #[test]
    fn styles_come_back() {
        let output = "\x1b[1;31mred\x1b[0m plain \x1b[3;4;38;5;123mix\x1b[0m \
                      \x1b[38;2;1;2;3;48;5;4mrgb\x1b[0m \x1b[7;9;2mx\x1b[0m \x1b[4:3mcurl";
        let saved = capture(&term(60, 3, output)).unwrap();
        assert!(is_safe(&saved), "{saved:?}");
        let back = term(60, 3, &saved);
        assert_eq!(rows(&back)[0], "red plain ix rgb x curl");
        let c = cell(&back, 0, 0);
        assert!(c.flags.contains(Flags::BOLD));
        assert_eq!(c.fg, Color::Named(NamedColor::Red));
        let c = cell(&back, 0, 4);
        assert_eq!(c.flags & Style::SAVED, Flags::empty());
        let c = cell(&back, 0, 10);
        assert!(c.flags.contains(Flags::ITALIC | Flags::UNDERLINE));
        assert_eq!(c.fg, Color::Indexed(123));
        let c = cell(&back, 0, 13);
        assert_eq!(c.bg, Color::Indexed(4));
        assert!(matches!(c.fg, Color::Spec(rgb) if (rgb.r, rgb.g, rgb.b) == (1, 2, 3)));
        let c = cell(&back, 0, 17);
        assert!(
            c.flags
                .contains(Flags::INVERSE | Flags::STRIKEOUT | Flags::DIM)
        );
        assert!(cell(&back, 0, 19).flags.contains(Flags::UNDERCURL));
    }

    #[test]
    fn bright_colors_stay_bright() {
        let saved = capture(&term(20, 3, "\x1b[92;105mhi")).unwrap();
        let back = term(20, 3, &saved);
        assert_eq!(cell(&back, 0, 0).fg, Color::Named(NamedColor::BrightGreen));
        assert_eq!(
            cell(&back, 0, 0).bg,
            Color::Named(NamedColor::BrightMagenta)
        );
    }

    #[test]
    fn wrapped_lines_are_kept_whole_and_rewrap() {
        let long = "abcdefghijklmnopqrstuvwxyz";
        let saved = capture(&term(10, 5, &format!("{long}\r\nnext"))).unwrap();
        assert_eq!(saved, format!("{long}\r\nnext\r\n"));
        let back = term(13, 5, &saved);
        assert_eq!(rows(&back)[..3], ["abcdefghijklm", "nopqrstuvwxyz", "next"]);
    }

    #[test]
    fn wide_characters_are_written_once() {
        // The third character doesn't fit on the first row, so the row ends
        // with a filler cell.
        let saved = capture(&term(5, 3, "日本語x")).unwrap();
        assert_eq!(saved, "日本語x\r\n");
        let back = term(8, 3, &saved);
        assert_eq!(rows(&back)[0], "日本語x");
    }

    #[test]
    fn hidden_text_is_saved_as_spaces() {
        let saved = capture(&term(30, 3, "pw: \x1b[8mhunter2\x1b[28m ok")).unwrap();
        assert!(!saved.contains("hunter2"), "{saved:?}");
        let back = term(30, 3, &saved);
        assert_eq!(rows(&back)[0], "pw:         ok");
    }

    #[test]
    fn keeps_the_last_lines_only() {
        let output: String = (0..500).map(|n| format!("line {n}\r\n")).collect();
        let term = term(20, 10, &output);
        let saved = capture(&term).unwrap();
        let lines: Vec<&str> = saved.lines().collect();
        assert_eq!(lines.len(), MAX_LINES);
        assert_eq!(lines[0].trim_end(), "line 300");
        assert_eq!(lines.last().unwrap().trim_end(), "line 499");
    }

    #[test]
    fn full_screen_programs_are_not_saved() {
        let term = term(20, 5, "shell\r\n\x1b[?1049hvim");
        assert_eq!(capture(&term), None);
    }

    #[test]
    fn rejects_anything_but_text_and_sgr() {
        assert!(is_safe("plain \x1b[0;1;38;2;1;2;3mbold\x1b[0m\r\n日本"));
        assert!(is_safe("\x1b[4:3mx"));
        for bad in [
            "\x1b[6n",         // asks where the cursor is
            "\x1b]52;c;?\x07", // asks for the clipboard
            "\x1b[21t",        // asks for the title
            "\x1bP$q m\x1b\\", // DECRQSS
            "\x1b[0",          // cut short
            "a\x07b",          // bell
            "a\x08b",          // backspace
            "a\u{9b}6n",       // C1 CSI
            "a\u{7f}",         // DEL
            "\x1b[?25h",       // private mode
        ] {
            assert!(!is_safe(bad), "{bad:?}");
        }
        let long_sgr = format!("\x1b[{}m", "1;".repeat(40));
        assert!(!is_safe(&long_sgr));
    }
}
