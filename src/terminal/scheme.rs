//! Telling programs when the theme turns light or dark. One that adapts, as
//! Claude Code does with its theme on auto, asks for the background colour
//! when it starts, then turns on mode 2031 to be told of changes
//! (<https://contour-terminal.org/vt-extensions/color-palette-update-notifications/>).
//! `alacritty_terminal` ignores that mode, so [`super::watched`] picks it out
//! of the output.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};

/// What a program that asked is sent.
pub fn report(light: bool) -> &'static str {
    if light {
        "\x1b[?997;2n"
    } else {
        "\x1b[?997;1n"
    }
}

/// Which program asked to be told, by its process group, or 0 for none.
/// One that died without turning it off mustn't leave the shell being sent
/// reports, which it would show as typed text.
#[derive(Clone, Default)]
pub struct Asked(Arc<AtomicI32>);

impl Asked {
    /// The program of process group `group` asked, or for 0 none does now.
    pub fn set(&self, group: i32) {
        self.0.store(group, Ordering::Relaxed);
    }

    /// Whether the program in front, of process group `front`, asked.
    pub fn by(&self, front: Option<i32>) -> bool {
        let asked = self.0.load(Ordering::Relaxed);
        asked != 0 && Some(asked) == front
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the program that asked is told, not the shell after it's gone.
    #[test]
    fn only_the_program_that_asked_counts() {
        let asked = Asked::default();
        assert!(!asked.by(None) && !asked.by(Some(7)));
        asked.set(7);
        assert!(asked.by(Some(7)));
        assert!(!asked.by(Some(8)) && !asked.by(None));
    }
}
