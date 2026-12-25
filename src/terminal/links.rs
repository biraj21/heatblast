//! The link under the mouse in a terminal, for Cmd-click (Ctrl-click on
//! Linux and Windows): one a program marked with an escape code (OSC 8), or
//! an address in the text.
//!
//! Only the text around the mouse is looked at, and only while the key is
//! held, so links cost nothing the rest of the time.
//!
//! What a terminal shows isn't to be trusted: any program, or a file `cat`
//! printed, can write a link. So nothing opens but `http` and `https`, and as
//! an OSC 8 link's text can say one thing and lead to another, [`Link::hides`]
//! says when it does, and the view shows where it goes ([`shorten`]).

use std::ops::Range;

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Cell, Flags};

use super::colors;

/// How far from the mouse an address is read, each way, in cells. A longer
/// one isn't a link, rather than open cut short.
const MAX_REACH: usize = 2048;
/// What an address doesn't end with: it's the sentence's around it, or the
/// `%` zsh puts after output that didn't end its line.
const TRAILING: &str = ".,;:!?'*([%";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// What opens: always `http://` or `https://`.
    pub url: String,
    /// The cells it takes, as a line and its columns, top to bottom.
    pub spans: Vec<(Line, Range<usize>)>,
    /// Its text isn't its address, so where it leads has to be said.
    pub hides: bool,
}

/// The link at `point`, if there's one. None off the grid, which would
/// otherwise end the app: the scrollback `point` was in can be gone.
pub fn at<T>(term: &Term<T>, point: Point) -> Option<Link> {
    let lines = term.topmost_line()..=term.bottommost_line();
    if !lines.contains(&point.line) || point.column > term.last_column() {
        return None;
    }
    marked(term, point).or_else(|| written(term, point))
}

/// The link a program marked `point` as, with the cells around it that are
/// the same link, on screen: a program may mark a paragraph it wrapped
/// itself, or the same link again on the next line.
fn marked<T>(term: &Term<T>, point: Point) -> Option<Link> {
    let link = term.grid()[point].hyperlink()?;
    let url = openable(link.uri())?;
    let top = -(term.grid().display_offset() as i32);
    let bottom = top + term.screen_lines() as i32 - 1;
    let mut text = String::new();
    let row = |line: i32| {
        let mut spans: Vec<(Line, Range<usize>)> = Vec::new();
        let mut said = String::new();
        for col in 0..term.columns() {
            let cell = &term.grid()[Line(line)][Column(col)];
            if cell.hyperlink().as_ref() != Some(&link) {
                continue;
            }
            if !is_spacer(cell) {
                // A blank for what isn't seen, or couldn't be the address's.
                said.push(char_of(cell).unwrap_or(' '));
            }
            add(&mut spans, Line(line), col);
        }
        (spans, said)
    };
    let mut first = point.line.0;
    while first > top && !row(first - 1).0.is_empty() {
        first -= 1;
    }
    let mut spans = Vec::new();
    for line in first..=bottom {
        let (more, said) = row(line);
        if more.is_empty() {
            break;
        }
        spans.extend(more);
        text.push_str(said.trim());
    }
    let hides = text.trim_end_matches('/') != url.trim_end_matches('/');
    Some(Link { url, spans, hides })
}

/// `uri`, if it's one to open: `http` or `https`, with a host, and written
/// as OSC 8 asks, in plain ASCII with the rest encoded. That leaves out
/// look-alike letters, and a `\`, which browsers read as a `/`.
fn openable(uri: &str) -> Option<String> {
    let plain = uri.bytes().all(|b| b.is_ascii_graphic() && b != b'\\');
    (plain && uri.len() <= 2 * MAX_REACH && !host(uri)?.is_empty()).then(|| uri.to_string())
}

/// The address written at `point`, however many rows it wraps over.
fn written<T>(term: &Term<T>, point: Point) -> Option<Link> {
    let grid = term.grid();
    let last = term.last_column();
    let wraps = |line: Line| grid[line][last].flags.contains(Flags::WRAPLINE);
    let before = |p: Point| {
        if p.column > Column(0) {
            Some(Point::new(p.line, p.column - 1))
        } else {
            (p.line > term.topmost_line() && wraps(p.line - 1))
                .then(|| Point::new(p.line - 1, last))
        }
    };
    let after = |p: Point| {
        if p.column < last {
            Some(Point::new(p.line, p.column + 1))
        } else {
            (p.line < term.bottommost_line() && wraps(p.line))
                .then(|| Point::new(p.line + 1, Column(0)))
        }
    };
    // The unbroken text around the mouse.
    let part = |p: &Point| is_spacer(&grid[*p]) || char_of(&grid[*p]).is_some();
    if !part(&point) {
        return None;
    }
    let mut points: Vec<Point> = std::iter::successors(before(point), |p| before(*p))
        .take(MAX_REACH)
        .take_while(part)
        .collect();
    points.reverse();
    points.push(point);
    let mut end = point;
    points.extend(
        std::iter::successors(after(point), |p| after(*p))
            .take(MAX_REACH)
            .take_while(part)
            .inspect(|p| end = *p),
    );
    let goes_on = after(end).is_some_and(|p| !ends(&grid[p]));

    // A wide character's second cell is part of it.
    let mut text = Vec::new();
    let mut under = 0;
    let mut starts = Vec::new();
    for (ix, p) in points.iter().enumerate() {
        if let Some(c) = char_of(&grid[*p]).filter(|_| !is_spacer(&grid[*p])) {
            text.push(c);
            starts.push(ix);
        }
        if *p == point {
            under = text.len().checked_sub(1)?;
        }
    }
    let (range, url) = find(&text, under)?;
    // Only the start of an address would open some other page.
    if goes_on && text[range.end..].iter().all(|c| TRAILING.contains(*c)) {
        return None;
    }
    let to = starts.get(range.end).copied().unwrap_or(points.len());
    let mut spans = Vec::new();
    for p in &points[starts[range.start]..to] {
        add(&mut spans, p.line, p.column.0);
    }
    Some(Link {
        url,
        spans,
        hides: false,
    })
}

fn add(spans: &mut Vec<(Line, Range<usize>)>, line: Line, col: usize) {
    match spans.last_mut() {
        Some((l, cols)) if *l == line && cols.end == col => cols.end += 1,
        _ => spans.push((line, col..col + 1)),
    }
}

fn is_spacer(cell: &Cell) -> bool {
    cell.flags
        .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
}

/// Whether a program hid the cell's text, by asking for that or by giving it
/// the colour it's on.
fn is_hidden(cell: &Cell) -> bool {
    cell.flags.contains(Flags::HIDDEN) || colors::hides(cell.fg, cell.bg)
}

/// The cell's character, if it can be in an address: not one that's hidden,
/// or has an accent or an invisible one riding on it.
fn char_of(cell: &Cell) -> Option<char> {
    let alone = cell.zerowidth().is_none_or(<[char]>::is_empty);
    (alone && !is_hidden(cell) && fits(cell.c)).then_some(cell.c)
}

fn fits(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_graphic() && !"<>\"`{}|\\^".contains(c)
    } else {
        c.is_alphanumeric()
    }
}

/// Whether an address before `cell` surely ends there: at a blank, a quote,
/// a frame's edge. An emoji, a dash or an accented letter may be more of it,
/// as may what's past [`MAX_REACH`]; `…` says there was more, and `{` that
/// something goes there, as in `/users/{id}`.
fn ends(cell: &Cell) -> bool {
    if is_hidden(cell) {
        return true;
    }
    let c = cell.c;
    !is_spacer(cell)
        && !fits(c)
        && ((c.is_ascii() && c != '{')
            || c.is_whitespace()
            || matches!(
                c,
                '«' | '»' | '‹' | '›' | '\u{2018}'..='\u{201f}'
                // Boxes and blocks, then the icons of terminal fonts.
                | '\u{2500}'..='\u{259f}' | '\u{e000}'..='\u{f8ff}'
                // Chinese and Japanese punctuation, and full-width forms.
                | '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ffef}'
            ))
}

/// The address around `text[under]`, and what to open for it.
fn find(text: &[char], under: usize) -> Option<(Range<usize>, String)> {
    let mut start = 0;
    while start <= under {
        let Some((end, url)) = starting(text, start) else {
            start += 1;
            continue;
        };
        if end > under {
            return Some((start..end, url));
        }
        start = end;
    }
    None
}

/// The address that starts at `start`: where it ends, and what to open. The
/// host and port are checked before the rest is read: a long run of broken
/// addresses would be read to its end for each.
fn starting(text: &[char], start: usize) -> Option<(usize, String)> {
    let rest = &text[start..];
    let before = start.checked_sub(1).map(|ix| text[ix]);
    let scheme = scheme(rest);
    let inside = |c: char| match scheme {
        Some(_) => c.is_ascii_alphanumeric(),
        // `localhost:3000`, but not in `postgres://localhost:5432`, `me@…`
        // or `my-localhost:3000`.
        None => c.is_alphanumeric() || ".-_/@:%".contains(c),
    };
    if before.is_some_and(inside) {
        return None;
    }
    let host = match scheme {
        Some(from) => from + web_host(&rest[from..])?,
        None => local_host(rest)?,
    };
    let colon = rest.get(host) == Some(&':');
    let number: String = rest[host + usize::from(colon)..]
        .iter()
        .take_while(|c| colon && c.is_ascii_digit())
        .collect();
    // Without a scheme, only the port says it's a server.
    let portless = scheme.is_some() && number.is_empty();
    if !portless && !number.parse::<u16>().is_ok_and(|port| port > 0) {
        return None;
    }
    let port = host + usize::from(colon) + number.len();
    let end = match rest.get(port) {
        Some('/' | '?' | '#') => port + extent(&rest[port..], before),
        // As in `localhost:3000ms`, `http://a.dev:PORT` or `http://a.$TLD`.
        Some(c) if c.is_ascii_alphanumeric() || "_$".contains(*c) => return None,
        Some('%') if rest.get(port + 1).is_some_and(|c| c.is_alphanumeric()) => return None,
        _ => extent(&rest[..port], before),
    };
    let address: String = rest[..end].iter().collect();
    let url = match scheme {
        Some(_) => address,
        None => format!("http://{address}"),
    };
    Some((start + end, url))
}

/// How long the scheme that `text` starts with is, if it's one that opens.
fn scheme(text: &[char]) -> Option<usize> {
    ["http://", "https://"]
        .iter()
        .find(|scheme| begins(text, scheme))
        .map(|scheme| scheme.len())
}

/// How long the host that `text` starts with is, and any name and password
/// before it, if there's one. `text` is what follows a scheme.
fn web_host(text: &[char]) -> Option<usize> {
    let user = text
        .iter()
        .take_while(|c| !"/?#,;()[]'".contains(**c))
        .count();
    let from = text[..user]
        .iter()
        .rposition(|c| *c == '@')
        .map_or(0, |at| at + 1);
    let host = &text[from..];
    if host.first() == Some(&'[') {
        let address: String = host[1..]
            .iter()
            .take_while(|c| c.is_ascii_hexdigit() || ":.".contains(**c))
            .collect();
        address.parse::<std::net::Ipv6Addr>().ok()?;
        let end = address.len() + 1;
        return (host.get(end) == Some(&']')).then_some(from + end + 1);
    }
    let name = host
        .iter()
        .take_while(|c| c.is_alphanumeric() || ".-_".contains(**c))
        .count();
    let named = host[..name].iter().any(|c| c.is_alphanumeric());
    named.then_some(from + name)
}

fn begins(text: &[char], with: &str) -> bool {
    text.len() >= with.len()
        && with
            .chars()
            .zip(text)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// How long the name of this computer that `text` starts with is, if it does.
fn local_host(text: &[char]) -> Option<usize> {
    if let Some(name) = ["localhost", "0.0.0.0", "[::1]", "[::]"]
        .iter()
        .find(|name| begins(text, name))
    {
        return Some(name.len());
    }
    let numbers: String = text
        .iter()
        .take_while(|c| c.is_ascii_digit() || **c == '.')
        .collect();
    let address: std::net::Ipv4Addr = numbers.parse().ok()?;
    address.is_loopback().then_some(numbers.len())
}

/// How much of `text` is the address it starts with: up to a bracket closed
/// but not opened in it, the quote it's in, or the next address of a list,
/// without the punctuation of the sentence around it.
fn extent(text: &[char], before: Option<char>) -> usize {
    let mut open = Vec::new();
    let mut end = 0;
    for &c in text {
        match c {
            '(' => open.push(')'),
            '[' => open.push(']'),
            ')' | ']' if open.pop() != Some(c) => break,
            '\'' if before == Some('\'') => break,
            ',' | ';' if scheme(&text[end + 1..]).is_some() => break,
            _ => {}
        }
        end += 1;
    }
    while end > 0 && TRAILING.contains(text[end - 1]) {
        end -= 1;
    }
    end
}

/// The host of an `http` or `https` address, port included; what a browser
/// would go to, so not a name before an `@`.
fn host(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    Some(authority.rsplit('@').next().unwrap_or(authority))
}

/// `url` in at most `room` characters. What's always kept is the end of the
/// host, which says whose site it is: `https://github.com.evil.example/…`
/// must not be cut to `https://github.com…`. For an OSC 8 link's address,
/// which is ASCII.
pub fn shorten(url: &str, room: usize) -> String {
    if url.len() <= room {
        return url.to_string();
    }
    let Some(host) = host(url) else {
        return String::new();
    };
    if host.len() + 2 > room {
        let keep = room.saturating_sub(3).min(host.len());
        return format!("…{}/…", &host[host.len() - keep..]);
    }
    let after = (host.as_ptr() as usize - url.as_ptr() as usize) + host.len();
    let path = room - host.len() - 1;
    format!("{host}{}…", &url[after..(after + path).min(url.len())])
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::grid::Scroll;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::term::test::TermSize;
    use alacritty_terminal::vte::ansi::Processor;

    fn term(text: &str, cols: usize, rows: usize) -> Term<VoidListener> {
        let mut term = Term::new(Config::default(), &TermSize::new(cols, rows), VoidListener);
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, text.replace('\n', "\r\n").as_bytes());
        term
    }

    fn link(term: &Term<VoidListener>, line: i32, col: usize) -> Option<Link> {
        at(term, Point::new(Line(line), Column(col)))
    }

    /// Every address in one line of text, asking at each of its cells.
    fn all(text: &str) -> Vec<String> {
        let term = term(text, 200, 2);
        let mut found: Vec<String> = Vec::new();
        for col in 0..200 {
            if let Some(link) = link(&term, 0, col)
                && found.last() != Some(&link.url)
            {
                found.push(link.url);
            }
        }
        found
    }

    #[test]
    fn finds_addresses_in_text() {
        for (text, want) in [
            ("open http://localhost:3000/ now", "http://localhost:3000/"),
            ("see https://a.dev/b?c=d&e#f.", "https://a.dev/b?c=d&e#f"),
            ("HTTPS://A.DEV/b, then", "HTTPS://A.DEV/b"),
            ("(https://a.dev/b)", "https://a.dev/b"),
            ("https://a.dev/B_(c)", "https://a.dev/B_(c)"),
            ("(https://a.dev/B_(c)).", "https://a.dev/B_(c)"),
            ("[docs](https://a.dev/b), or", "https://a.dev/b"),
            ("'https://a.dev/b','x'", "https://a.dev/b"),
            ("\"https://a.dev/b\"", "https://a.dev/b"),
            ("<https://a.dev/b>", "https://a.dev/b"),
            ("**https://a.dev/b**", "https://a.dev/b"),
            ("url=https://a.dev/b", "https://a.dev/b"),
            ("│https://a.dev/b│", "https://a.dev/b"),
            ("http://[::1]:3000/a", "http://[::1]:3000/a"),
            ("https://a.dev/日本", "https://a.dev/日本"),
            ("https://a.dev/really?!", "https://a.dev/really"),
            ("https://a.dev/@1.2,3z;x=1", "https://a.dev/@1.2,3z;x=1"),
            ("https://me:p@a.dev:80/b", "https://me:p@a.dev:80/b"),
            ("https://a.dev,me@a.dev", "https://a.dev"),
            ("https://a.dev./b", "https://a.dev./b"),
            ("https://a.dev: ok", "https://a.dev"),
            ("**http://a.dev:80**", "http://a.dev:80"),
            ("http://[::]:3000,", "http://[::]:3000"),
            // As zsh ends output that didn't end its line.
            ("https://a.dev/b%", "https://a.dev/b"),
            ("http://a.dev:80%", "http://a.dev:80"),
        ] {
            assert_eq!(all(text), [want], "{text}");
        }
        for text in [
            "http://",
            "https://.",
            "file:///etc/passwd",
            "ftp://a.dev",
            "javascript:alert(1)",
            "nothttp://a.dev",
            "a.dev/b",
            "http://.../b",
            "http://$HOST/b",
            "http://a.$TLD/b",
            "http://a.dev:PORT/b",
            "http://a.dev:%PORT%/b",
            "http://a.dev:80a/b",
            "http://a.dev:99999/b",
            "http://[a.dev]/b",
            "http://[]/b",
        ] {
            assert_eq!(all(text), [""; 0], "{text}");
        }
        assert_eq!(
            all("https://a.dev https://b.dev"),
            ["https://a.dev", "https://b.dev"]
        );
    }

    /// As in a server's allowed origins, or the addresses it listens on.
    #[test]
    fn a_list_is_a_link_for_each_address() {
        for (text, want) in [
            (
                "http://a.dev:80,http://b.dev",
                ["http://a.dev:80", "http://b.dev"],
            ),
            (
                "http://a.dev;https://b.dev",
                ["http://a.dev", "https://b.dev"],
            ),
            (
                "http://a.dev/x,y,http://b.dev/z",
                ["http://a.dev/x,y", "http://b.dev/z"],
            ),
            (
                "http://a.dev/;https://b.dev/",
                ["http://a.dev/", "https://b.dev/"],
            ),
            (
                "http://[::1],http://[::1]:80/",
                ["http://[::1]", "http://[::1]:80/"],
            ),
            (
                "localhost:1/x,http://b.dev",
                ["http://localhost:1/x", "http://b.dev"],
            ),
        ] {
            assert_eq!(all(text), want, "{text}");
        }
        // From any cell of each, and not from between them.
        let list = term("http://localhost:3000,localhost:5173", 40, 2);
        for col in 0..40 {
            let want = [
                ("http://localhost:3000", 0..21),
                ("http://localhost:5173", 22..36),
            ]
            .into_iter()
            .find(|(_, cols)| cols.contains(&col));
            let found = link(&list, 0, col).map(|link| (link.url, link.spans));
            let want = want.map(|(url, cols)| (url.to_string(), vec![(Line(0), cols)]));
            assert_eq!(found, want, "{col}");
        }
    }

    #[test]
    fn finds_servers_on_this_computer_without_a_scheme() {
        for (text, want) in [
            ("on localhost:3000", "http://localhost:3000"),
            ("on localhost:3000.", "http://localhost:3000"),
            ("(127.0.0.1:8000/docs)", "http://127.0.0.1:8000/docs"),
            ("[::1]:3000", "http://[::1]:3000"),
            ("0.0.0.0:3000->80/tcp", "http://0.0.0.0:3000"),
            ("localhost:3000/?a=b,", "http://localhost:3000/?a=b"),
            ("localhost:3000%", "http://localhost:3000"),
        ] {
            assert_eq!(all(text), [want], "{text}");
        }
        for text in [
            "localhost",
            "localhost:",
            "localhost:0",
            "localhost:99999",
            "localhost:3000ms",
            "postgres://localhost:5432/db",
            "me@localhost:22",
            "my-localhost:3000",
            "10.127.0.0.1:80",
            "192.168.1.5:3000",
            "main.rs:12",
        ] {
            assert_eq!(all(text), [""; 0], "{text}");
        }
    }

    #[test]
    fn only_the_address_is_the_link() {
        let term = term("see https://a.dev, ok", 40, 2);
        assert_eq!(link(&term, 0, 3), None);
        let found = link(&term, 0, 4).unwrap();
        assert_eq!(found.spans, [(Line(0), 4..17)]);
        assert!(!found.hides);
        assert_eq!(link(&term, 0, 16), Some(found));
        assert_eq!(link(&term, 0, 17), None);
        assert_eq!(link(&term, 1, 0), None);
    }

    #[test]
    fn an_address_wraps_and_scrolls_back() {
        let text = "at https://example.com/a/long/path.\nnext";
        let mut wrapped = term(text, 12, 6);
        let want = [(Line(0), 3..12), (Line(1), 0..12), (Line(2), 0..10)];
        for (line, col) in [(0, 3), (1, 5), (2, 9)] {
            let found = link(&wrapped, line, col).unwrap();
            assert_eq!(found.url, "https://example.com/a/long/path");
            assert_eq!(found.spans, want);
        }
        assert_eq!(link(&wrapped, 2, 10), None);
        assert_eq!(link(&wrapped, 3, 0), None);

        // Scrolled back, its lines are above the screen's top.
        let mut parser: Processor = Processor::new();
        parser.advance(&mut wrapped, "\r\n".repeat(7).as_bytes());
        wrapped.scroll_display(Scroll::Top);
        let top = wrapped.topmost_line().0;
        assert!(top <= -3);
        let found = link(&wrapped, top + 1, 0).unwrap();
        assert_eq!(found.url, "https://example.com/a/long/path");

        // A line that ended there isn't part of the next.
        let ended = term("https://a.dev/b\nhttps://c.dev/d", 15, 4);
        assert_eq!(link(&ended, 0, 3).unwrap().url, "https://a.dev/b");
        assert_eq!(link(&ended, 1, 3).unwrap().url, "https://c.dev/d");
    }

    #[test]
    fn an_address_too_long_to_read_whole_is_no_link() {
        let long = format!("https://a.dev/{}", "x".repeat(MAX_REACH * 2));
        let whole = term(&long, 100, 60);
        assert_eq!(link(&whole, 0, 3), None);
        assert_eq!(link(&whole, 40, 0), None);
        // Nor is what was read of it, even if that ends like a sentence.
        let long = format!("https://a.dev/{}", ".".repeat(MAX_REACH * 2));
        assert_eq!(link(&term(&long, 100, 60), 0, 3), None);
    }

    /// Where the mouse was can be gone by the time it's asked about: the
    /// scrollback cleared, or a full-screen program started.
    #[test]
    fn a_point_off_the_grid_is_no_link() {
        let mut term = term(&"https://a.dev\n".repeat(20), 20, 5);
        let top = Point::new(term.topmost_line(), Column(0));
        assert!(at(&term, top).is_some());
        let mut parser: Processor = Processor::new();
        parser.advance(&mut term, b"\x1b[?1049h");
        assert_eq!(at(&term, top), None);
        assert_eq!(link(&term, 5, 0), None);
        assert_eq!(link(&term, 0, 20), None);
    }

    /// Opening the first part of an address would open another page.
    #[test]
    fn an_address_that_may_go_on_is_no_link() {
        for text in [
            "https://a.dev/🚀/latest",
            "https://a.dev/latest🚀",
            "https://a.dev/v1.🚀",
            "https://a.dev/cafe\u{301}/menu",
            "https://a.dev/safe\u{200b}/x",
            "https://a.dev/some/lo…",
            "https://a.dev/Michelson–Morley",
            "localhost:3000🚀",
            "https://a.dev/users/{id}/posts",
            "https://a.dev/users/${id}/posts",
            "https://a.dev/v1.{ext}",
            "https://a.dev:{port}/b",
            "http://localhost:3000${path}",
            "localhost:3000${path}",
        ] {
            assert_eq!(all(text), [""; 0], "{text}");
        }
        // These end it, touching it or not.
        for text in [
            "https://a.dev/b 🚀",
            "“https://a.dev/b”",
            "「https://a.dev/b」",
            "https://a.dev/b，",
            "https://a.dev/b│",
            "https://a.dev/b\u{1b}[8m/c",
            "https://a.dev/b\u{e0b0}",
            "{https://a.dev/b}",
            "${API:-https://a.dev/b}",
            "url(https://a.dev/b){",
            "\"https://a.dev/b\"{",
            "https://a.dev/b</a>",
        ] {
            assert_eq!(all(text), ["https://a.dev/b"], "{text}");
        }
    }

    #[test]
    fn wide_characters_are_whole() {
        let term = term("https://a.dev/日本 x", 40, 2);
        let found = link(&term, 0, 17).unwrap();
        assert_eq!(found.url, "https://a.dev/日本");
        assert_eq!(found.spans, [(Line(0), 0..18)]);
        assert_eq!(link(&term, 0, 18), None);
    }

    fn osc8(uri: &str, text: &str) -> String {
        format!("\x1b]8;;{uri}\x1b\\{text}\x1b]8;;\x1b\\")
    }

    #[test]
    fn links_programs_mark_say_where_they_lead() {
        let marked = osc8("https://a.dev/pull/7", "PR #7");
        let term = term(&format!("see {marked} now"), 40, 2);
        let found = link(&term, 0, 6).unwrap();
        assert_eq!(found.url, "https://a.dev/pull/7");
        // The space in it, too.
        assert_eq!(found.spans, [(Line(0), 4..9)]);
        assert!(found.hides);
        assert_eq!(link(&term, 0, 9), None);

        // Text that is the address hides nothing, wrapped or not; text that
        // is another address does.
        let url = "https://a.dev/pull/7";
        let same = super::tests::term(&osc8(url, url), 12, 4);
        let found = link(&same, 0, 0).unwrap();
        assert_eq!(found.spans, [(Line(0), 0..12), (Line(1), 0..8)]);
        assert!(!found.hides);
        assert_eq!(link(&same, 1, 2), Some(found));
        let lie = super::tests::term(&osc8("https://evil.example", "https://a.dev"), 40, 2);
        let found = link(&lie, 0, 0).unwrap();
        assert_eq!(found.url, "https://evil.example");
        assert!(found.hides);
        // Hidden, the start of its address isn't said.
        for hide in ["8", "30;40"] {
            let text = format!("\x1b[{hide}mhttps://evil.example/\x1b[0mhttps://a.dev");
            let url = "https://evil.example/https://a.dev";
            let half = super::tests::term(&osc8(url, &text), 60, 2);
            assert!(link(&half, 0, 30).unwrap().hides, "{hide}");
            // Nor, unmarked, is it part of the address that's seen.
            let bare = super::tests::term(&text, 60, 2);
            assert_eq!(link(&bare, 0, 30).unwrap().url, "https://a.dev");
        }
    }

    #[test]
    fn marked_links_open_only_web_pages() {
        for uri in [
            "file:///Applications/Calculator.app",
            "ssh://host",
            "x-apple.systempreferences:",
            "javascript:alert(1)",
            "https://",
            "https://user@",
            "https://evil.example\\@a.dev",
            "https://\u{430}pple.com",
        ] {
            let term = term(&osc8(uri, "text"), 40, 2);
            assert_eq!(link(&term, 0, 0), None, "{uri}");
        }
        // What's written is then what opens, if it's an address.
        let term = term(&osc8("file:///etc", "https://a.dev"), 40, 2);
        assert_eq!(link(&term, 0, 0).unwrap().url, "https://a.dev");
    }

    #[test]
    fn a_shortened_address_keeps_whose_site_it_is() {
        assert_eq!(shorten("https://a.dev/b", 20), "https://a.dev/b");
        assert_eq!(shorten("https://a.dev/long/path", 12), "a.dev/long/…");
        assert_eq!(
            shorten("https://github.com@evil.example/some/path", 20),
            "evil.example/some/p…"
        );
        let shown = shorten("https://github.com.aaaaaaaaaaaaaaaaaaa.evil.example/x", 20);
        assert_eq!(shown, "…aaaa.evil.example/…");
        assert!(shorten("https://a.dev/b", 0).len() < 12);
    }
}
