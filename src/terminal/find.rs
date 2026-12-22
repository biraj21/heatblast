//! Find in a terminal (Cmd-F): what's typed is looked for in the screen and
//! everything scrolled back, as plain text. Lower case matches either case;
//! a capital letter makes it match case, as in Alacritty and Vim.
//!
//! The search is Alacritty's own (`RegexSearch`, with the text escaped), so
//! a match can run across a wrapped line as the text does. Matches are
//! read again as output arrives, at most every [`RERUN`], keeping the most
//! recent [`MAX_MATCHES`]. That's done on a [`copy`] in the background: a
//! search of a full scrollback takes longer than a frame.

use std::time::Duration;

use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Direction, Point};
pub use alacritty_terminal::term::search::Match;
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::{Config, Term};

use crate::agents::Agent;

/// The most matches kept: the newest ones.
pub const MAX_MATCHES: usize = 1000;
/// How long new output waits before the matches are read again.
pub const RERUN: Duration = Duration::from_millis(150);

/// `text` as a pattern that matches only itself.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.+*?()|[]{}^$#&-~ ".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Where `query` is in `term`, top to bottom, the newest [`MAX_MATCHES`].
pub fn matches<T>(term: &Term<T>, query: &str) -> Vec<Match> {
    if query.is_empty() {
        return Vec::new();
    }
    let Ok(mut regex) = RegexSearch::new(&escape(query)) else {
        return Vec::new();
    };
    let top = Point::new(term.topmost_line(), Column(0));
    let bottom = Point::new(term.bottommost_line(), term.last_column());
    let mut found: Vec<Match> = RegexIter::new(bottom, top, Direction::Left, term, &mut regex)
        .take(MAX_MATCHES)
        .collect();
    found.reverse();
    found
}

/// What was found, and how much was scrolled back then: matches are lines
/// counted from the top of the screen, which move up as output arrives.
pub struct Found {
    pub matches: Vec<Match>,
    pub history: usize,
}

/// Searches `term` for `query`, wherever the caller is.
pub fn search<T>(term: &Term<T>, query: &str) -> Found {
    Found {
        matches: matches(term, query),
        history: term.history_size(),
    }
}

/// `term`'s text on its own, to search without keeping `term` locked: the
/// copy takes a third of the time a search does.
pub fn copy<T>(term: &Term<T>) -> Term<VoidListener> {
    let mut copy = Term::new(Config::default(), term, VoidListener);
    *copy.grid_mut() = term.grid().clone();
    copy
}

/// `found`, moved by `lines`.
pub fn moved(found: &Match, lines: i32) -> Match {
    let by = |point: Point| Point::new(point.line + lines, point.column);
    by(*found.start())..=by(*found.end())
}

/// What the find bar says while a program has the whole screen (Claude
/// Code's fullscreen mode, Codex, vim, less). Such a program keeps its own
/// history and draws only what's shown, so only the screen is in the
/// terminal to search; scrolling asks the program to draw other lines.
pub fn screen_only_note(agent: Option<Agent>) -> &'static str {
    match agent {
        Some(Agent::Claude) => "Claude Code keeps its own history: Ctrl-O, then / to search it",
        Some(Agent::Codex) => "Codex keeps its own history: only the screen is searched",
        Some(Agent::OpenCode) => "OpenCode keeps its own history: only the screen is searched",
        None => "This program keeps its own history: only the screen is searched",
    }
}

/// The match to show first for a new query: the last one that starts on
/// screen or before it, so the newest above the screen's bottom row, or if
/// all are below, the first.
pub fn first_shown(found: &[Match], bottom: i32) -> Option<usize> {
    found
        .iter()
        .rposition(|m| m.start().line.0 <= bottom)
        .or_else(|| (!found.is_empty()).then_some(0))
}

/// The match after `current` going up (older) or down (newer), wrapping.
pub fn step(len: usize, current: Option<usize>, up: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(match current {
        None if up => len - 1,
        None => 0,
        Some(ix) if up => (ix + len - 1) % len,
        Some(ix) => (ix + 1) % len,
    })
}

/// The match at or nearest `anchor`, a match's start as a row on screen and
/// a column, after the output has moved: a view scrolled back stays where
/// it is as output arrives, so the row on screen holds still.
pub fn nearest(found: &[Match], display_offset: i32, anchor: (i32, usize)) -> Option<usize> {
    found
        .iter()
        .enumerate()
        .min_by_key(|(_, m)| {
            let row = m.start().line.0 + display_offset;
            let col = m.start().column.0;
            ((row - anchor.0).unsigned_abs(), col.abs_diff(anchor.1))
        })
        .map(|(ix, _)| ix)
}

/// The scroll offset that shows `line`, or None if it's on screen already
/// at `offset`. A line off screen goes to the middle, as editors do.
pub fn offset_showing(line: i32, rows: usize, offset: usize, history: usize) -> Option<usize> {
    let top = -(offset as i32);
    let bottom = top + rows as i32 - 1;
    if (top..=bottom).contains(&line) {
        return None;
    }
    let wanted = (rows as i32 / 2 - line).clamp(0, history as i32);
    Some(wanted as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Line;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::Processor;

    fn term(text: &str, rows: usize) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(20, rows), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    #[test]
    fn finds_text_on_screen_and_scrolled_back() {
        // Ten lines on a five-line screen: five are scrolled back.
        let text: String = (0..10).map(|n| format!("line {n} done\n")).collect();
        let term = term(&text, 5);
        let found = matches(&term, "done");
        assert_eq!(found.len(), 10);
        assert!(found.windows(2).all(|w| w[0].start() < w[1].start()));
        assert!(found[0].start().line < Line(0), "scrolled back");
        // Lower case matches either case; a capital matches case.
        assert_eq!(matches(&term, "LINE 3").len(), 0);
        assert_eq!(matches(&term, "line 3").len(), 1);
        // Text, not a pattern.
        assert_eq!(matches(&term, "l.ne").len(), 0);
        assert!(matches(&term, "").is_empty());
    }

    #[test]
    fn a_copy_finds_what_the_terminal_does() {
        let text: String = (0..50).map(|n| format!("line {n} done\n")).collect();
        let mut term = term(&text, 5);
        term.scroll_display(alacritty_terminal::grid::Scroll::Delta(7));
        let here = search(&term, "done");
        let copied = search(&copy(&term), "done");
        assert_eq!(copied.matches, here.matches);
        assert_eq!(copied.matches.len(), 50);
        assert_eq!((copied.history, here.history), (46, 46));
    }

    #[test]
    fn a_match_runs_across_a_wrapped_line() {
        // 20 columns: the word wraps onto the next row.
        let term = term(&format!("{}wrapped", "x".repeat(17)), 5);
        let found = matches(&term, "wrapped");
        assert_eq!(found.len(), 1);
        assert_ne!(found[0].start().line, found[0].end().line);
    }

    #[test]
    fn claude_code_is_told_how_to_search_itself() {
        assert!(screen_only_note(Some(Agent::Claude)).contains("Ctrl-O, then /"));
        assert!(screen_only_note(None).contains("only the screen"));
    }

    #[test]
    fn steps_wrap_both_ways() {
        assert_eq!(step(0, None, true), None);
        assert_eq!(step(3, None, true), Some(2));
        assert_eq!(step(3, None, false), Some(0));
        assert_eq!(step(3, Some(0), true), Some(2));
        assert_eq!(step(3, Some(2), false), Some(0));
        assert_eq!(step(3, Some(1), true), Some(0));
    }

    #[test]
    fn scrolls_only_to_show_a_line_off_screen() {
        // 10 rows, scrolled back 0, 100 lines of history.
        assert_eq!(offset_showing(3, 10, 0, 100), None);
        assert_eq!(offset_showing(-20, 10, 0, 100), Some(25));
        assert_eq!(offset_showing(-200, 10, 0, 100), Some(100));
        // Back at the bottom for a line below the view.
        assert_eq!(offset_showing(5, 10, 30, 100), Some(0));
    }

    #[test]
    fn the_first_shown_is_the_last_on_screen() {
        let text: String = (0..10).map(|n| format!("line {n} done\n")).collect();
        let term = term(&text, 5);
        let found = matches(&term, "done");
        let first = first_shown(&found, 4).unwrap();
        assert_eq!(first, found.len() - 1);
        assert!(found[first].start().line >= Line(0));
        assert_eq!(nearest(&found, 0, (found[3].start().line.0, 7)), Some(3));
    }
}
