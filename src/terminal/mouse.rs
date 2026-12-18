//! Mouse reports: how a terminal tells a program about clicks, drags and the
//! wheel.
//!
//! Programs like vim, htop and tmux turn mouse reporting on with escape
//! codes, and from then on the mouse is theirs: a click is sent to the
//! program as an escape sequence instead of starting a selection. Holding
//! Shift gives the mouse back to the terminal for selecting text.
//!
//! What a program receives depends on the modes it set, which
//! `alacritty_terminal` tracks:
//!
//! - `MOUSE_REPORT_CLICK` (mode 1000): presses, releases and the wheel.
//! - `MOUSE_DRAG` (1002): those, plus movement while a button is held.
//! - `MOUSE_MOTION` (1003): those, plus all movement.
//!
//! and how it is encoded:
//!
//! - `SGR_MOUSE` (1006): `ESC [ < button ; column ; row M`, or `m` for a
//!   release. Numbers are decimal, so any screen size works. Nearly every
//!   modern program asks for this one.
//! - `UTF8_MOUSE` (1005): the classic form with coordinates as UTF-8.
//! - Neither: the classic `ESC [ M` followed by three bytes, each value plus
//!   32, which can't describe columns or rows past 223.

use alacritty_terminal::term::TermMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Press,
    Release,
    /// Movement, with the button held if there is one.
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub action: Action,
    pub button: Option<Button>,
    /// The cell, counted from 0 at the top left of the screen.
    pub col: usize,
    pub row: usize,
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}

/// Whether the program wants the mouse, so it reports instead of selecting.
pub fn wanted(mode: TermMode) -> bool {
    mode.intersects(TermMode::MOUSE_MODE)
}

/// The bytes that report `report` to a program in `mode`, or `None` if the
/// program didn't ask for this kind of event or it can't be encoded.
pub fn encode(report: &Report, mode: TermMode) -> Option<Vec<u8>> {
    if !wanted(mode) {
        return None;
    }
    let sgr = mode.contains(TermMode::SGR_MOUSE);
    let mut code: u32 = match (report.action, report.button) {
        (Action::Move, button) => {
            let reported = mode.contains(TermMode::MOUSE_MOTION)
                || (mode.contains(TermMode::MOUSE_DRAG) && button.is_some());
            if !reported {
                return None;
            }
            32 + button.map_or(3, button_code)
        }
        // The wheel has no release.
        (Action::Release, Some(Button::WheelUp | Button::WheelDown)) => return None,
        // The classic encoding can't say which button was released.
        (Action::Release, _) if !sgr => 3,
        (_, Some(button)) => button_code(button),
        (_, None) => return None,
    };
    if report.shift {
        code += 4;
    }
    if report.alt {
        code += 8;
    }
    if report.control {
        code += 16;
    }
    let (col, row) = (report.col as u32 + 1, report.row as u32 + 1);

    if sgr {
        let end = if report.action == Action::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{col};{row}{end}").into_bytes());
    }
    let mut out = b"\x1b[M".to_vec();
    out.push((32 + code) as u8);
    if mode.contains(TermMode::UTF8_MOUSE) {
        // Two-byte UTF-8 reaches 2047; xterm stops at 2015.
        for value in [col, row] {
            if value > 2015 {
                return None;
            }
            let c = char::from_u32(32 + value)?;
            let mut buf = [0; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        }
    } else {
        for value in [col, row] {
            if value > 223 {
                return None;
            }
            out.push((32 + value) as u8);
        }
    }
    Some(out)
}

fn button_code(button: Button) -> u32 {
    match button {
        Button::Left => 0,
        Button::Middle => 1,
        Button::Right => 2,
        Button::WheelUp => 64,
        Button::WheelDown => 65,
    }
}

/// What a program that asked for focus reports (mode 1004) is sent when the
/// terminal gains or loses focus.
pub fn focus_report(focused: bool) -> &'static [u8] {
    if focused { b"\x1b[I" } else { b"\x1b[O" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(action: Action, button: Option<Button>, col: usize, row: usize) -> Report {
        Report {
            action,
            button,
            col,
            row,
            shift: false,
            alt: false,
            control: false,
        }
    }

    fn s(text: &str) -> Option<Vec<u8>> {
        Some(text.as_bytes().to_vec())
    }

    const CLICK: TermMode = TermMode::MOUSE_REPORT_CLICK;

    #[test]
    fn nothing_is_reported_unless_asked_for() {
        let press = report(Action::Press, Some(Button::Left), 0, 0);
        assert_eq!(encode(&press, TermMode::empty()), None);
        assert_eq!(encode(&press, TermMode::SGR_MOUSE), None);
        assert!(!wanted(TermMode::SGR_MOUSE));
        assert!(wanted(TermMode::MOUSE_DRAG));
    }

    #[test]
    fn sgr_reports_presses_releases_and_the_wheel() {
        let mode = CLICK | TermMode::SGR_MOUSE;
        let at = |action, button| encode(&report(action, Some(button), 9, 4), mode);
        assert_eq!(at(Action::Press, Button::Left), s("\x1b[<0;10;5M"));
        assert_eq!(at(Action::Release, Button::Left), s("\x1b[<0;10;5m"));
        assert_eq!(at(Action::Press, Button::Right), s("\x1b[<2;10;5M"));
        assert_eq!(at(Action::Release, Button::Middle), s("\x1b[<1;10;5m"));
        assert_eq!(at(Action::Press, Button::WheelUp), s("\x1b[<64;10;5M"));
        assert_eq!(at(Action::Press, Button::WheelDown), s("\x1b[<65;10;5M"));
        assert_eq!(at(Action::Release, Button::WheelUp), None);
        // Columns past 223 are fine in SGR.
        let far = report(Action::Press, Some(Button::Left), 499, 0);
        assert_eq!(encode(&far, mode), s("\x1b[<0;500;1M"));
    }

    #[test]
    fn modifiers_are_added_to_the_button() {
        let mode = CLICK | TermMode::SGR_MOUSE;
        let mut press = report(Action::Press, Some(Button::Left), 0, 0);
        press.control = true;
        assert_eq!(encode(&press, mode), s("\x1b[<16;1;1M"));
        press.alt = true;
        press.shift = true;
        assert_eq!(encode(&press, mode), s("\x1b[<28;1;1M"));
    }

    #[test]
    fn movement_follows_the_mode() {
        let drag = report(Action::Move, Some(Button::Left), 2, 3);
        let hover = report(Action::Move, None, 2, 3);
        let click = CLICK | TermMode::SGR_MOUSE;
        assert_eq!(encode(&drag, click), None);
        assert_eq!(encode(&hover, click), None);

        let drags = TermMode::MOUSE_DRAG | TermMode::SGR_MOUSE;
        assert_eq!(encode(&drag, drags), s("\x1b[<32;3;4M"));
        assert_eq!(encode(&hover, drags), None);

        let motion = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        assert_eq!(encode(&drag, motion), s("\x1b[<32;3;4M"));
        assert_eq!(encode(&hover, motion), s("\x1b[<35;3;4M"));
    }

    #[test]
    fn classic_and_utf8_encodings() {
        let press = report(Action::Press, Some(Button::Left), 9, 4);
        let release = report(Action::Release, Some(Button::Right), 9, 4);
        assert_eq!(encode(&press, CLICK), Some(b"\x1b[M\x20\x2a\x25".to_vec()));
        // A release doesn't say which button.
        assert_eq!(
            encode(&release, CLICK),
            Some(b"\x1b[M\x23\x2a\x25".to_vec())
        );
        // Past column 223 the classic form can't say where.
        let far = report(Action::Press, Some(Button::Left), 300, 0);
        assert_eq!(encode(&far, CLICK), None);
        let utf8 = CLICK | TermMode::UTF8_MOUSE;
        let mut expected = b"\x1b[M\x20".to_vec();
        expected.extend("\u{14d}".as_bytes()); // 32 + 301
        expected.push(33);
        assert_eq!(encode(&far, utf8), Some(expected));
    }

    #[test]
    fn focus_reports() {
        assert_eq!(focus_report(true), b"\x1b[I");
        assert_eq!(focus_report(false), b"\x1b[O");
    }
}
