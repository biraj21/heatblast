//! Turns a key press into the bytes a terminal program expects.
//!
//! A terminal only carries bytes. Ctrl+letter becomes a control byte, and
//! keys like arrows become "escape sequences": ESC followed by a few
//! characters. This follows the xterm conventions, which nearly every
//! program understands.
//!
//! Plain text is not handled here. It reaches the terminal through GPUI's
//! input handler, the path the system's input methods use, so dead keys and
//! Chinese or Japanese composition work. Handling letters here as well
//! would send them before the input method had a chance to see them.

use alacritty_terminal::term::TermMode;
use gpui::Keystroke;

/// xterm's number for a set of modifiers: 1 plus Shift=1, Alt=2, Ctrl=4.
fn modifier_code(ks: &Keystroke) -> u8 {
    let m = &ks.modifiers;
    1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8
}

/// The bytes for a key press, or `None` when it isn't the terminal's to
/// encode: Cmd shortcuts belong to the app, and text arrives through the
/// input handler.
///
/// Alt (Option on a Mac) is Meta: Alt+key sends ESC+key, which shells and
/// agents use for word movement and shortcuts. On a Mac that means Option
/// can't type characters like `å`. It still types the ASCII characters some
/// layouts need it for, such as `@` on a German keyboard.
pub fn to_bytes(ks: &Keystroke, mode: TermMode) -> Option<Vec<u8>> {
    let m = &ks.modifiers;
    if alt_gr(ks) {
        return None;
    }
    let code = modifier_code(ks);
    let has_mods = code > 1;
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let bytes = |s: &str| Some(s.as_bytes().to_vec());

    // macOS text-editing habits: Cmd+arrows jump to line ends, Cmd+Backspace
    // deletes to the line start.
    if m.platform {
        return match ks.key.as_str() {
            "left" if !m.shift && !m.alt && !m.control => bytes("\x01"),
            "right" if !m.shift && !m.alt && !m.control => bytes("\x05"),
            "backspace" if !m.shift && !m.alt && !m.control => bytes("\x15"),
            _ => None,
        };
    }

    // Arrows, Home and End: ESC [ X, or ESC O X in "application cursor" mode,
    // which programs like vim switch on.
    let cursor_key = |final_char: char| -> Option<Vec<u8>> {
        if has_mods {
            bytes(&format!("\x1b[1;{code}{final_char}"))
        } else if app_cursor {
            bytes(&format!("\x1bO{final_char}"))
        } else {
            bytes(&format!("\x1b[{final_char}"))
        }
    };
    // Keys like Delete and Page Up: ESC [ number ~
    let tilde_key = |number: u8| -> Option<Vec<u8>> {
        if has_mods {
            bytes(&format!("\x1b[{number};{code}~"))
        } else {
            bytes(&format!("\x1b[{number}~"))
        }
    };
    let only_alt = m.alt && !m.control && !m.shift;

    match ks.key.as_str() {
        // Shift+Enter and Option+Enter insert a newline in Claude Code and
        // similar tools, which read ESC+Enter that way.
        "enter" if m.shift || m.alt => return bytes("\x1b\r"),
        "enter" => return bytes("\r"),
        "tab" if m.shift => return bytes("\x1b[Z"),
        "tab" => return bytes("\t"),
        "escape" if m.alt => return bytes("\x1b\x1b"),
        "escape" => return bytes("\x1b"),
        "backspace" if m.control => return bytes("\x08"),
        "backspace" if m.alt => return bytes("\x1b\x7f"),
        "backspace" => return bytes("\x7f"),
        "space" if m.control => return Some(vec![0]),
        "space" if m.alt => return bytes("\x1b "),
        // The macOS habit for moving by word, which shells understand.
        "left" if only_alt && MACOS => return bytes("\x1bb"),
        "right" if only_alt && MACOS => return bytes("\x1bf"),
        "up" => return cursor_key('A'),
        "down" => return cursor_key('B'),
        "right" => return cursor_key('C'),
        "left" => return cursor_key('D'),
        "home" => return cursor_key('H'),
        "end" => return cursor_key('F'),
        "insert" => return tilde_key(2),
        "delete" => return tilde_key(3),
        "pageup" => return tilde_key(5),
        "pagedown" => return tilde_key(6),
        _ => {}
    }

    if let Some(n) = ks.key.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
        return match n {
            1..=4 => {
                let final_char = (b'P' + n - 1) as char;
                if has_mods {
                    bytes(&format!("\x1b[1;{code}{final_char}"))
                } else {
                    bytes(&format!("\x1bO{final_char}"))
                }
            }
            5 => tilde_key(15),
            6..=10 => tilde_key(n + 11),
            11 | 12 => tilde_key(n + 12),
            _ => None,
        };
    }

    let mut chars = ks.key.chars();
    let single = match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    };

    if m.control
        && let Some(c) = single
        && let Some(control) = control_byte(c)
    {
        let mut out = Vec::new();
        if m.alt {
            out.push(0x1b);
        }
        out.push(control);
        return Some(out);
    }

    if m.alt
        && !layout_character(ks)
        && let Some(c) = single
        && c.is_ascii_graphic()
    {
        let c = if m.shift { c.to_ascii_uppercase() } else { c };
        return Some(vec![0x1b, c as u8]);
    }

    None
}

/// The text a key types, if it types any: what the input handler would
/// receive for it.
pub fn typed_text(ks: &Keystroke) -> Option<&str> {
    let m = &ks.modifiers;
    if alt_gr(ks) {
        return ks.key_char.as_deref();
    }
    if m.control || m.platform || m.function {
        return None;
    }
    if m.alt && !layout_character(ks) {
        return None;
    }
    ks.key_char
        .as_deref()
        .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// Whether this is AltGr typing a character, such as AltGr+Q typing `@` on
/// a German keyboard. Windows reports AltGr as Ctrl+Alt; a real Ctrl+Alt
/// combination types nothing, so a printable character tells them apart.
fn alt_gr(ks: &Keystroke) -> bool {
    let m = &ks.modifiers;
    m.control
        && m.alt
        && !m.platform
        && ks
            .key_char
            .as_deref()
            .is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control))
}

/// Whether Alt+key types a plain ASCII character that isn't the key itself,
/// such as Option+L typing `@` on a German Mac keyboard. Those characters
/// are part of the layout, so they are typed rather than sent as Meta.
fn layout_character(ks: &Keystroke) -> bool {
    let Some(text) = ks.key_char.as_deref() else {
        return false;
    };
    let mut chars = text.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    c.is_ascii_graphic() && !ks.key.eq_ignore_ascii_case(text)
}

const MACOS: bool = cfg!(target_os = "macos");

/// Ctrl+key as the control byte terminals have always used.
fn control_byte(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => Some(c as u8 - b'a' + 1),
        '@' | '2' | ' ' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '-' | '/' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(keystroke: &'static str) -> Option<Vec<u8>> {
        send_in(keystroke, TermMode::default())
    }

    fn send_in(keystroke: &'static str, mode: TermMode) -> Option<Vec<u8>> {
        to_bytes(&key(keystroke), mode)
    }

    /// A key press as a real keyboard reports it: `parse` leaves `key_char`
    /// empty, and the platform fills it in.
    fn key(keystroke: &'static str) -> Keystroke {
        Keystroke::parse(keystroke).unwrap().with_simulated_ime()
    }

    /// Option+`key` on a layout where it types `typed`.
    fn option(key: &str, typed: &str) -> Keystroke {
        Keystroke {
            modifiers: gpui::Modifiers {
                alt: true,
                ..Default::default()
            },
            key: key.into(),
            key_char: Some(typed.into()),
        }
    }

    fn s(bytes: &str) -> Option<Vec<u8>> {
        Some(bytes.as_bytes().to_vec())
    }

    #[test]
    fn text_is_left_to_the_input_handler() {
        assert_eq!(send("a"), None);
        assert_eq!(send("shift-a"), None);
        assert_eq!(send("space"), None);
        assert_eq!(typed_text(&key("a")), Some("a"));
        assert_eq!(typed_text(&key("shift-a")), Some("A"));
        assert_eq!(typed_text(&key("space")), Some(" "));
        assert_eq!(typed_text(&key("ctrl-a")), None);
        assert_eq!(typed_text(&key("cmd-a")), None);
        assert_eq!(typed_text(&key("enter")), None);
    }

    #[test]
    fn keys_with_their_own_bytes() {
        assert_eq!(send("enter"), s("\r"));
        assert_eq!(send("shift-enter"), s("\x1b\r"));
        assert_eq!(send("backspace"), s("\x7f"));
        assert_eq!(send("shift-tab"), s("\x1b[Z"));
    }

    #[test]
    fn control_and_option() {
        assert_eq!(send("ctrl-c"), s("\x03"));
        assert_eq!(send("ctrl-d"), s("\x04"));
        assert_eq!(send("ctrl-["), s("\x1b"));
        assert_eq!(send("ctrl-space"), Some(vec![0]));
        assert_eq!(send("alt-backspace"), s("\x1b\x7f"));
    }

    #[test]
    fn option_is_meta_except_for_characters_the_layout_needs() {
        // On a US layout Option+B would type ∫; as Meta it moves by word.
        assert_eq!(to_bytes(&option("b", "∫"), TermMode::default()), s("\x1bb"));
        assert_eq!(typed_text(&option("b", "∫")), None);
        // A German layout types @ with Option+L, so that still types.
        assert_eq!(to_bytes(&option("l", "@"), TermMode::default()), None);
        assert_eq!(typed_text(&option("l", "@")), Some("@"));
        // Linux reports Alt+B as typing b: that is Meta too.
        assert_eq!(to_bytes(&option("b", "b"), TermMode::default()), s("\x1bb"));
        // AltGr arrives as Ctrl+Alt with the character it types.
        let mut alt_gr = option("q", "@");
        alt_gr.modifiers.control = true;
        assert_eq!(to_bytes(&alt_gr, TermMode::default()), None);
        assert_eq!(typed_text(&alt_gr), Some("@"));
        assert_eq!(send("ctrl-alt-q"), s("\x1b\x11"));
        if MACOS {
            assert_eq!(send("alt-left"), s("\x1bb"));
        } else {
            assert_eq!(send("alt-left"), s("\x1b[1;3D"));
        }
    }

    #[test]
    fn arrows_follow_cursor_mode_and_modifiers() {
        assert_eq!(send("up"), s("\x1b[A"));
        assert_eq!(send_in("up", TermMode::APP_CURSOR), s("\x1bOA"));
        assert_eq!(send("shift-up"), s("\x1b[1;2A"));
        assert_eq!(send("ctrl-right"), s("\x1b[1;5C"));
        assert_eq!(send("delete"), s("\x1b[3~"));
        assert_eq!(send("f1"), s("\x1bOP"));
        assert_eq!(send("f5"), s("\x1b[15~"));
        assert_eq!(send("f12"), s("\x1b[24~"));
    }

    #[test]
    fn cmd_shortcuts_stay_with_the_app() {
        assert_eq!(send("cmd-c"), None);
        assert_eq!(send("cmd-left"), s("\x01"));
        assert_eq!(send("cmd-backspace"), s("\x15"));
    }
}
